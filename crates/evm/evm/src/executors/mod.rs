//! EVM executor abstractions, which can execute calls.
//!
//! Used for running tests, scripts, and interacting with the inner backend which holds the state.

use crate::inspectors::{
    Cheatcodes, CmpOperands, EdgeCoverage, EdgeIndexMap, InspectorData, InspectorStack,
    cheatcodes::BroadcastableTransactions,
};
use alloy_consensus::transaction::Recovered;
use alloy_dyn_abi::{DynSolValue, FunctionExt, JsonAbiExt};
use alloy_eips::{Typed2718, eip4788::BEACON_ROOTS_ADDRESS, eip7702::SignedAuthorization};
use alloy_json_abi::Function;
use alloy_network::TransactionBuilder;
use alloy_primitives::{
    Address, B256, Bytes, Log, TxKind, U256, keccak256,
    map::{AddressHashMap, HashMap},
};
use alloy_sol_types::{SolCall, sol};
use evm2::{
    Evm, TxResultWithState,
    bytecode::Bytecode,
    evm::{AccountInfo, PendingState, SystemTx},
    interpreter::InstrStop,
};
use foundry_cheatcodes::CheatcodesBackend;
use foundry_common::FoundryTransactionBuilder;
use foundry_evm_core::{
    backend::{Backend, BackendResult, CowBackend, GLOBAL_FAIL_SLOT, handler_error},
    constants::{
        CALLER, CHEATCODE_ADDRESS, CHEATCODE_CONTRACT_HASH, DEFAULT_CREATE2_DEPLOYER,
        DEFAULT_CREATE2_DEPLOYER_CODE, DEFAULT_CREATE2_DEPLOYER_DEPLOYER,
    },
    decode::{RevertDecoder, SkipReason},
    edgecov::{self, EdgeCovGuard},
    eip2935::{
        HISTORY_STORAGE_ADDRESS, HISTORY_STORAGE_CODE, history_storage_slot, history_storage_value,
        history_window_start,
    },
    evm::{
        ChainFor, EthEvmNetwork, EvmEnv, EvmEnvFor, EvmFactoryFor, FoundryEvmExt,
        FoundryEvmFactory, FoundryEvmFor, FoundryEvmNetwork, FoundryTxConversion, SpecFor,
        TransactionRequestFor, TxFor, TxResultFor, TypesFor, evm_env, release_inspector,
    },
};
use foundry_evm_coverage::{HitMap, HitMaps};
use foundry_evm_fuzz::ObservedCall;
use foundry_evm_networks::NetworkConfigs;
use foundry_evm_traces::{SparsedTraceArena, TraceRequirements};
use sancov::SancovGuard;
use std::{
    borrow::Cow,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[cfg(feature = "monad")]
use foundry_evm_core::evm::{BlockContext, MonadEvmNetwork};

mod builder;
pub use builder::ExecutorBuilder;

mod campaign;

pub mod fuzz;
pub use fuzz::FuzzedExecutor;

pub mod invariant;
pub use invariant::InvariantExecutor;

mod corpus;
mod corpus_io;
mod sancov;
mod showmap;
mod trace;

pub use corpus::{DynamicTargetCtx, StatelessReplayTarget, persist_corpus_seed};
pub use corpus_io::{
    CorpusDirEntry, canonical_replay_dirs, parse_corpus_filename, read_corpus_dir, read_corpus_tree,
};
pub use showmap::{
    InvariantReplayOptions, MinimizationReplayInput, ReplayFailure, ReplayObservation,
    ShowmapDomain, ShowmapOpts, ShowmapReplayTarget, ShowmapStats, replay_corpus_to_showmap,
    replay_sequence_for_minimization,
};
pub use trace::{TracingExecutor, TracingFork};

const DURATION_BETWEEN_METRICS_REPORT: Duration = Duration::from_secs(5);

/// EIP-8130 transaction type.
const EIP8130_TX_TYPE: u8 = 0x79;

sol! {
    interface ITest {
        function setUp() external;
        function failed() external view returns (bool failed);

        #[derive(Default)]
        function beforeTestSetup(bytes4 testSelector) public view returns (bytes[] memory beforeTestCalldata);
    }
}

/// EVM executor.
///
/// The executor can be configured with various evm2 inspectors, like `Cheatcodes`.
///
/// There are multiple ways of interacting the EVM:
/// - `call`: executes a transaction, but does not persist any state changes; similar to `eth_call`,
///   where the EVM state is unchanged after the call.
/// - `transact`: executes a transaction and persists the state changes
/// - `deploy`: a special case of `transact`, specialized for persisting the state of a contract
///   deployment
/// - `setup`: a special case of `transact`, used to set up the environment for a test
///
/// Every execution builds an EVM from the backend, installs the inspector stack, which holds the
/// backend for the run, and then parks the EVM into the backend to commit or drops it to discard.
#[derive(Clone, Debug)]
pub struct Executor<FEN: FoundryEvmNetwork> {
    /// The backend holding the accepted state.
    ///
    /// Wrapped in `Arc` for efficient cloning during parallel fuzzing. Use [`Arc::make_mut`]
    /// for copy-on-write semantics when mutation is needed.
    backend: Arc<Backend<FEN>>,
    /// The EVM environment (spec, runtime version and block).
    evm_env: EvmEnvFor<FEN>,
    /// The transaction defaults of the executor's calls, such as the sender and gas price.
    tx: TransactionRequestFor<FEN>,
    /// The inspector stack.
    inspector: InspectorStack<FEN>,
    /// The gas limit for calls and deployments.
    gas_limit: u64,
    /// Whether `failed()` should be called on the test contract to determine if the test failed.
    legacy_assertions: bool,
    /// Whether committing setup calls should return retained storage observations for guidance.
    collect_setup_storage: bool,
}

impl<FEN: FoundryEvmNetwork> Executor<FEN> {
    /// Creates a new `Executor` with the given arguments.
    #[inline]
    pub fn new(
        mut backend: Backend<FEN>,
        evm_env: EvmEnvFor<FEN>,
        tx: TransactionRequestFor<FEN>,
        inspector: InspectorStack<FEN>,
        networks: NetworkConfigs,
        gas_limit: u64,
        legacy_assertions: bool,
    ) -> Self {
        backend.set_networks(networks);
        let extra_cheatcode_addresses = inspector.extra_cheatcode_addresses();
        backend.extend_persistent_accounts(extra_cheatcode_addresses.iter().copied());

        // Need to create a non-empty contract on the cheatcodes address so `extcodesize` checks
        // do not fail. The code hash is fixed, so each account gets its own stub code seeded with
        // it: clones share the cached hash.
        for (address, code_hash) in std::iter::once((CHEATCODE_ADDRESS, CHEATCODE_CONTRACT_HASH))
            .chain(extra_cheatcode_addresses.iter().map(|&address| (address, keccak256(address))))
        {
            let stub = Bytecode::new_raw(Bytes::from_static(&[0]));
            stub.seed_hash(code_hash);
            backend.insert_account_info(
                address,
                AccountInfo::new(U256::ZERO, 0, code_hash, Some(stub)),
            );
        }

        // Foundry enables `EIP7702` on every spec, so the EIP-2935 predeploy keys off the spec.
        if !backend.is_forked_mode() && evm_env.spec.into() >= evm2::SpecId::PRAGUE {
            let account = backend.basic(HISTORY_STORAGE_ADDRESS).ok().flatten().unwrap_or_default();
            backend.insert_account_info(
                HISTORY_STORAGE_ADDRESS,
                account.with_code(Bytecode::new_raw(HISTORY_STORAGE_CODE.clone())),
            );

            let current_block = evm_env.block.number;
            let mut block_number = history_window_start(current_block);
            while block_number < current_block {
                let block_hash = backend.block_hash(block_number).unwrap_or_default();
                let slot = history_storage_slot(block_number);
                let value = history_storage_value(block_hash);
                backend.insert_account_storage(HISTORY_STORAGE_ADDRESS, slot, value);
                block_number += U256::ONE;
            }
        }

        Self {
            backend: Arc::new(backend),
            evm_env,
            tx,
            inspector,
            gas_limit,
            legacy_assertions,
            collect_setup_storage: false,
        }
    }

    fn clone_with_backend(&self, backend: Backend<FEN>) -> Self {
        Self {
            backend: Arc::new(backend),
            evm_env: self.evm_env,
            tx: self.tx.clone(),
            inspector: self.inspector().clone(),
            gas_limit: self.gas_limit,
            legacy_assertions: self.legacy_assertions,
            collect_setup_storage: self.collect_setup_storage,
        }
    }

    /// Returns a reference to the EVM backend.
    pub fn backend(&self) -> &Backend<FEN> {
        &self.backend
    }

    /// Returns a mutable reference to the EVM backend.
    ///
    /// Uses copy-on-write semantics: if other clones of this executor share the backend,
    /// this will clone the backend first.
    pub fn backend_mut(&mut self) -> &mut Backend<FEN> {
        Arc::make_mut(&mut self.backend)
    }

    /// Returns a reference to the EVM environment.
    pub const fn evm_env(&self) -> &EvmEnvFor<FEN> {
        &self.evm_env
    }

    /// Returns a mutable reference to the EVM environment.
    pub const fn evm_env_mut(&mut self) -> &mut EvmEnvFor<FEN> {
        &mut self.evm_env
    }

    /// Returns the transaction defaults of the executor's calls.
    pub const fn tx(&self) -> &TransactionRequestFor<FEN> {
        &self.tx
    }

    /// Returns the transaction defaults of the executor's calls mutably.
    pub const fn tx_mut(&mut self) -> &mut TransactionRequestFor<FEN> {
        &mut self.tx
    }

    /// Returns a reference to the EVM inspector.
    pub const fn inspector(&self) -> &InspectorStack<FEN> {
        &self.inspector
    }

    /// Returns a mutable reference to the EVM inspector.
    pub const fn inspector_mut(&mut self) -> &mut InspectorStack<FEN> {
        &mut self.inspector
    }

    /// Returns the EVM spec.
    pub const fn spec_id(&self) -> SpecFor<FEN> {
        self.evm_env.spec
    }

    /// Sets the EVM spec and updates spec-dependent gas parameters.
    pub fn set_spec_id(&mut self, spec_id: SpecFor<FEN>) {
        self.evm_env = EvmFactoryFor::<FEN>::default().env_with_spec(self.evm_env, spec_id);
    }

    /// Returns the gas limit for calls and deployments.
    ///
    /// This is different from the gas limit imposed by the passed in environment, as those limits
    /// are used by the EVM for certain opcodes like `gaslimit`.
    pub const fn gas_limit(&self) -> u64 {
        self.gas_limit
    }

    /// Sets the gas limit for calls and deployments.
    pub const fn set_gas_limit(&mut self, gas_limit: u64) {
        self.gas_limit = gas_limit;
    }

    /// Returns whether `failed()` should be called on the test contract to determine if the test
    /// failed.
    pub const fn legacy_assertions(&self) -> bool {
        self.legacy_assertions
    }

    /// Sets whether `failed()` should be called on the test contract to determine if the test
    /// failed.
    pub const fn set_legacy_assertions(&mut self, legacy_assertions: bool) {
        self.legacy_assertions = legacy_assertions;
    }

    /// Creates the default CREATE2 Contract Deployer for local tests and scripts.
    pub fn deploy_create2_deployer(&mut self) -> eyre::Result<()> {
        trace!("deploying local create2 deployer");
        // evm2's local database reports unknown accounts as absent.
        let create2_deployer_account = self.account(DEFAULT_CREATE2_DEPLOYER)?;

        // If the deployer is not currently deployed, deploy the default one.
        if create2_deployer_account.code.is_none_or(|code| code.is_empty()) {
            let creator = DEFAULT_CREATE2_DEPLOYER_DEPLOYER;

            // Probably 0, but just in case.
            let initial_balance = self.get_balance(creator)?;
            self.set_balance(creator, U256::MAX)?;

            // The deployer is test harness state, so the debugger does not step through it.
            let recorder = self.inspector_mut().debug_recorder.take();
            let res = self.deploy(creator, DEFAULT_CREATE2_DEPLOYER_CODE.into(), U256::ZERO, None);
            self.inspector_mut().debug_recorder = recorder;
            let res = res?;
            trace!(create2=?res.address, "deployed local create2 deployer");

            self.set_balance(creator, initial_balance)?;
        }
        Ok(())
    }

    /// Returns the accepted account at `address`, or an empty account.
    fn account(&self, address: Address) -> BackendResult<AccountInfo> {
        Ok(self.backend().basic(address)?.unwrap_or_default())
    }

    /// Set the balance of an account.
    pub fn set_balance(&mut self, address: Address, amount: U256) -> BackendResult<()> {
        trace!(?address, ?amount, "setting account balance");
        let account = self.account(address)?.with_balance(amount);
        self.backend_mut().insert_account_info(address, account);
        Ok(())
    }

    /// Gets the balance of an account
    pub fn get_balance(&self, address: Address) -> BackendResult<U256> {
        Ok(self.account(address)?.balance)
    }

    /// Sets the nonce of an account without modifying the transaction defaults.
    pub fn set_account_nonce(&mut self, address: Address, nonce: u64) -> BackendResult<()> {
        let account = self.account(address)?.with_nonce(nonce);
        self.backend_mut().insert_account_info(address, account);
        Ok(())
    }

    /// Sets the nonce of an account and the transaction defaults.
    pub fn set_nonce(&mut self, address: Address, nonce: u64) -> BackendResult<()> {
        self.set_account_nonce(address, nonce)?;
        self.tx_mut().set_nonce(nonce);
        Ok(())
    }

    /// Returns the nonce of an account.
    pub fn get_nonce(&self, address: Address) -> BackendResult<u64> {
        Ok(self.account(address)?.nonce)
    }

    /// Set the code of an account.
    pub fn set_code(&mut self, address: Address, code: Bytecode) -> BackendResult<()> {
        let account = self.account(address)?.with_code(code);
        self.backend_mut().insert_account_info(address, account);
        Ok(())
    }

    /// Set the storage of an account.
    pub fn set_storage(
        &mut self,
        address: Address,
        storage: HashMap<U256, U256>,
    ) -> BackendResult<()> {
        self.backend_mut().replace_account_storage(address, storage);
        Ok(())
    }

    /// Set a storage slot of an account.
    pub fn set_storage_slot(
        &mut self,
        address: Address,
        slot: U256,
        value: U256,
    ) -> BackendResult<()> {
        self.backend_mut().insert_account_storage(address, slot, value);
        Ok(())
    }

    /// Apply prestate trace data to the executor's backend.
    ///
    /// This is used to set up the EVM state based on the prestate trace from
    /// `debug_traceTransaction`, which provides all accounts and storage slots
    /// that will be accessed during transaction execution.
    pub fn apply_prestate_trace(
        &mut self,
        prestate: std::collections::BTreeMap<Address, alloy_rpc_types::trace::geth::AccountState>,
    ) -> eyre::Result<()> {
        let backend = self.backend_mut();
        for (address, account_state) in prestate {
            let code = account_state.code.map(Bytecode::new_raw).unwrap_or_default();
            let info = AccountInfo::default()
                .with_balance(account_state.balance.unwrap_or_default())
                .with_nonce(account_state.nonce.unwrap_or_default())
                .with_code(code);
            backend.insert_account_info(address, info);

            for (slot, value) in account_state.storage {
                backend.insert_account_storage(address, slot.into(), value.into());
            }
        }
        Ok(())
    }

    /// Returns `true` if the account has no code.
    pub fn is_empty_code(&self, address: Address) -> BackendResult<bool> {
        Ok(self.backend().basic(address)?.is_none_or(|acc| acc.is_empty_code_hash()))
    }

    #[inline]
    pub fn set_trace_requirements(&mut self, requirements: TraceRequirements) -> &mut Self {
        self.inspector_mut().tracing_requirements(requirements);
        self
    }

    #[inline]
    pub fn set_script_execution(&mut self, script_address: Address) {
        self.inspector_mut().script(script_address);
    }

    #[inline]
    pub fn set_trace_printer(&mut self, trace_printer: bool) -> &mut Self {
        self.inspector_mut().print(trace_printer);
        self
    }

    #[inline]
    pub fn create2_deployer(&self) -> Address {
        self.inspector().create2_deployer
    }

    /// Deploys a contract and commits the new state to the underlying database.
    ///
    /// Executes a CREATE transaction with the contract `code` and persistent database state
    /// modifications.
    pub fn deploy(
        &mut self,
        from: Address,
        code: Bytes,
        value: U256,
        rd: Option<&RevertDecoder>,
    ) -> Result<DeployResult<FEN>, EvmError<FEN>> {
        let (evm_env, tx) = self.prepare_call_env(from, TxKind::Create, code, value);
        self.deploy_with_env(evm_env, tx, rd)
    }

    /// Deploys a contract using the given environment and transaction and commits the new state to
    /// the underlying database.
    ///
    /// # Panics
    ///
    /// Panics if `tx` is not a create transaction.
    #[instrument(name = "deploy", level = "debug", skip_all)]
    pub fn deploy_with_env(
        &mut self,
        evm_env: EvmEnvFor<FEN>,
        tx: TransactionRequestFor<FEN>,
        rd: Option<&RevertDecoder>,
    ) -> Result<DeployResult<FEN>, EvmError<FEN>> {
        assert!(
            tx.kind().is_some_and(|kind| kind.is_create()),
            "Expected create transaction, got {:?}",
            tx.kind()
        );
        trace!(sender=?tx.from(), "deploying contract");

        let result = self.transact_with_env(evm_env, tx)?;
        self.persist_deployment(result, rd)
    }

    /// Turns the committed result of a creation into a deployment, marking the created contract
    /// persistent so that its state survives fork switches.
    ///
    /// # Panics
    ///
    /// Panics if a successful creation returned no address.
    pub fn persist_deployment(
        &mut self,
        result: RawCallResult<FEN>,
        rd: Option<&RevertDecoder>,
    ) -> Result<DeployResult<FEN>, EvmError<FEN>> {
        let result = result.into_result(rd)?;
        let Some(address) = result.created_address else {
            panic!("Deployment succeeded, but no address was returned: {result:#?}");
        };
        self.backend_mut().add_persistent_account(address);
        trace!(%address, "deployed contract");
        Ok(DeployResult { raw: result, address })
    }

    /// Calls the `setUp()` function on a contract.
    ///
    /// This will commit any state changes to the underlying database.
    ///
    /// Ayn changes made during the setup call to env's block environment are persistent, for
    /// example `vm.chainId()` will change the `block.chainId` for all subsequent test calls.
    #[instrument(name = "setup", level = "debug", skip_all)]
    pub fn setup(
        &mut self,
        from: Option<Address>,
        to: Address,
        rd: Option<&RevertDecoder>,
    ) -> Result<RawCallResult<FEN>, EvmError<FEN>> {
        trace!(?from, ?to, "setting up contract");

        let from = from.unwrap_or(CALLER);
        self.backend_mut().set_test_contract(to).set_caller(from);
        let calldata = Bytes::from_static(&ITest::setUpCall::SELECTOR);
        let mut res = self.transact_raw(from, to, calldata, U256::ZERO)?;
        res = res.into_result(rd)?;

        // record any changes made to the block's environment during setup
        self.evm_env_mut().block = res.evm_env.block;
        // and also the spec and chain ID, which can be set manually.
        if res.evm_env.spec != self.spec_id() {
            self.set_spec_id(res.evm_env.spec);
        }
        self.evm_env_mut().set_chain_id(res.evm_env.chain_id());

        let success = self.is_raw_call_success(to, Cow::Borrowed(&res.state_changeset), &res);
        if !success {
            return Err(res.into_execution_error("execution error".to_string()).into());
        }

        Ok(res)
    }

    /// Performs a call to an account on the current state of the VM.
    pub fn call(
        &self,
        from: Address,
        to: Address,
        func: &Function,
        args: &[DynSolValue],
        value: U256,
        rd: Option<&RevertDecoder>,
    ) -> Result<CallResult<DynSolValue, FEN>, EvmError<FEN>> {
        let calldata = Bytes::from(func.abi_encode_input(args)?);
        let result = self.call_raw(from, to, calldata, value)?;
        result.into_decoded_result(func, rd)
    }

    /// Performs a call to an account on the current state of the VM.
    pub fn call_sol<C: SolCall>(
        &self,
        from: Address,
        to: Address,
        args: &C,
        value: U256,
        rd: Option<&RevertDecoder>,
    ) -> Result<CallResult<C::Return, FEN>, EvmError<FEN>> {
        let calldata = Bytes::from(args.abi_encode());
        let mut raw = self.call_raw(from, to, calldata, value)?;
        raw = raw.into_result(rd)?;
        Ok(CallResult { decoded_result: C::abi_decode_returns(&raw.result)?, raw })
    }

    /// Performs a call to an account on the current state of the VM.
    pub fn transact(
        &mut self,
        from: Address,
        to: Address,
        func: &Function,
        args: &[DynSolValue],
        value: U256,
        rd: Option<&RevertDecoder>,
    ) -> Result<CallResult<DynSolValue, FEN>, EvmError<FEN>> {
        let calldata = Bytes::from(func.abi_encode_input(args)?);
        let result = self.transact_raw(from, to, calldata, value)?;
        result.into_decoded_result(func, rd)
    }

    /// Performs a raw call to an account on the current state of the VM.
    pub fn call_raw(
        &self,
        from: Address,
        to: Address,
        calldata: Bytes,
        value: U256,
    ) -> eyre::Result<RawCallResult<FEN>> {
        let (evm_env, tx) = self.prepare_call_env(from, TxKind::Call(to), calldata, value);
        self.call_with_env(evm_env, tx)
    }

    /// Performs a raw call to an account on the current state of the VM with an EIP-7702
    /// authorization list.
    pub fn call_raw_with_authorization(
        &mut self,
        from: Address,
        to: Address,
        calldata: Bytes,
        value: U256,
        authorization_list: Vec<SignedAuthorization>,
    ) -> eyre::Result<RawCallResult<FEN>> {
        let (evm_env, mut tx) = self.prepare_call_env(from, to.into(), calldata, value);
        with_authorization_list(&mut tx, authorization_list);
        self.call_with_env(evm_env, tx)
    }

    /// Performs a raw call to an account on the current state of the VM.
    pub fn transact_raw(
        &mut self,
        from: Address,
        to: Address,
        calldata: Bytes,
        value: U256,
    ) -> eyre::Result<RawCallResult<FEN>> {
        let (evm_env, tx) = self.prepare_call_env(from, TxKind::Call(to), calldata, value);
        self.transact_with_env(evm_env, tx)
    }

    /// Performs a raw call to an account on the current state of the VM with an EIP-7702
    /// authorization last.
    pub fn transact_raw_with_authorization(
        &mut self,
        from: Address,
        to: Address,
        calldata: Bytes,
        value: U256,
        authorization_list: Vec<SignedAuthorization>,
    ) -> eyre::Result<RawCallResult<FEN>> {
        let (evm_env, mut tx) = self.prepare_call_env(from, TxKind::Call(to), calldata, value);
        with_authorization_list(&mut tx, authorization_list);
        self.transact_with_env(evm_env, tx)
    }

    /// Applies the EIP-4788 beacon roots system call (Cancun+).
    /// <https://eips.ethereum.org/EIPS/eip-4788>
    pub fn apply_beacon_root(&mut self, parent_beacon_block_root: B256) -> eyre::Result<()> {
        let mut evm = self.backend().create_evm();
        install_env::<FEN>(self.backend(), &mut evm, self.evm_env);
        let pending = evm
            .system_call(SystemTx::new(BEACON_ROOTS_ADDRESS, parent_beacon_block_root.into()))?
            .detach()
            .pending_state;
        drop(evm);

        // Only the beacon roots contract keeps the changes, not the system caller.
        let mut state = PendingState::default();
        for change in pending.account_changes().filter(|c| c.address == BEACON_ROOTS_ADDRESS) {
            state.insert_account(change.address, change.original.cloned(), change.current.cloned());
            for (key, slot) in change.storage.changed_slots() {
                state.insert_storage(change.address, *key, slot.original, slot.current);
            }
        }
        self.backend_mut().commit_pending(&state);
        Ok(())
    }

    /// Executes the transaction `tx` with `evm_env`.
    ///
    /// The state after the call is **not** persisted.
    #[instrument(name = "call", level = "debug", skip_all)]
    pub fn call_with_env(
        &self,
        evm_env: EvmEnvFor<FEN>,
        tx: TransactionRequestFor<FEN>,
    ) -> eyre::Result<RawCallResult<FEN>> {
        let init = tx.from().zip(tx.kind());
        let tx_env = TypesFor::<FEN>::tx_from_request(tx.clone())?;
        let mut result =
            self.call_tx_with_init(evm_env, &tx_env, None, init, self.inspector().clone())?;
        result.set_stipend(&evm_env, tx);
        Ok(result)
    }

    /// Executes the converted transaction `tx` with `evm_env`, and `ext` or extension state
    /// prepared for `tx`, without persisting its state.
    ///
    /// The result's `stipend` is zero, since `tx` is opaque; see [`calculate_stipend`].
    #[instrument(name = "call", level = "debug", skip_all)]
    pub fn call_tx(
        &self,
        evm_env: EvmEnvFor<FEN>,
        tx: &Recovered<TxFor<FEN>>,
        ext: Option<ChainFor<FEN>>,
    ) -> eyre::Result<RawCallResult<FEN>> {
        self.call_tx_with_init(evm_env, tx, ext, None, self.inspector().clone())
    }

    /// Performs a raw call like [`Self::call_raw`], but without the fuzz guidance inspectors.
    ///
    /// The call collects no edge coverage, comparison operands, or dictionary values, so use it
    /// for calls whose instrumentation output is discarded, such as invariant predicate checks.
    pub fn call_raw_without_fuzz_instrumentation(
        &self,
        from: Address,
        to: Address,
        calldata: Bytes,
        value: U256,
    ) -> eyre::Result<RawCallResult<FEN>> {
        let (evm_env, tx) = self.prepare_call_env(from, TxKind::Call(to), calldata, value);
        let init = tx.from().zip(tx.kind());
        let tx_env = TypesFor::<FEN>::tx_from_request(tx.clone())?;
        let mut stack = self.inspector().clone();
        stack.disable_fuzz_instrumentation();
        let mut result = self.call_tx_with_init(evm_env, &tx_env, None, init, stack)?;
        result.set_stipend(&evm_env, tx);
        Ok(result)
    }

    /// Like [`Self::call_tx`] with the inspector `stack`, recording `init`'s caller and test
    /// contract, if the call modifies the backend.
    fn call_tx_with_init(
        &self,
        evm_env: EvmEnvFor<FEN>,
        tx: &Recovered<TxFor<FEN>>,
        ext: Option<ChainFor<FEN>>,
        init: Option<(Address, TxKind)>,
        mut stack: InspectorStack<FEN>,
    ) -> eyre::Result<RawCallResult<FEN>> {
        let mut backend = CowBackend::new_borrowed(self.backend());
        if let Some((caller, kind)) = init {
            backend.initialize(caller, kind);
        }
        let (execution, evm) = execute(&mut backend, evm_env, tx, ext, &mut stack)?;
        // Retain lifecycle changes; defer pending writes until commit.
        backend.park_detached(evm);
        let mut result = convert_executed_result(execution, stack, &backend)?;
        if let Cow::Owned(backend) = backend.backend {
            result.post_execution_backend = Some(Box::new(backend));
        }
        Ok(result)
    }

    /// Executes the transaction `tx` with `evm_env` and persists its state.
    #[instrument(name = "transact", level = "debug", skip_all)]
    pub fn transact_with_env(
        &mut self,
        evm_env: EvmEnvFor<FEN>,
        tx: TransactionRequestFor<FEN>,
    ) -> eyre::Result<RawCallResult<FEN>> {
        // Every transaction records its caller and test contract.
        if let (Some(caller), Some(kind)) = (tx.from(), tx.kind()) {
            self.backend_mut().initialize(caller, kind);
        }
        let mut result =
            self.transact_tx(evm_env, &TypesFor::<FEN>::tx_from_request(tx.clone())?, None)?;
        result.set_stipend(&evm_env, tx);
        Ok(result)
    }

    /// Executes the converted transaction `tx` with `evm_env`, and `ext` or extension state
    /// prepared for `tx`, and persists its state.
    #[instrument(name = "transact", level = "debug", skip_all)]
    pub fn transact_tx(
        &mut self,
        evm_env: EvmEnvFor<FEN>,
        tx: &Recovered<TxFor<FEN>>,
        ext: Option<ChainFor<FEN>>,
    ) -> eyre::Result<RawCallResult<FEN>> {
        let mut stack = self.inspector().clone();
        let collect_setup_storage = self.collect_setup_storage;
        let backend = self.backend_mut();
        let (execution, mut evm) = execute(backend, evm_env, tx, ext, &mut stack)?;
        let suspended_storage = if collect_setup_storage {
            backend.lifecycle().suspended_storage().collect()
        } else {
            Vec::new()
        };
        // Later transactions read the slots an account created here never wrote as zero.
        evm.overlay_db_mut().commit_pending(&execution.state);
        backend.park(evm);
        let mut result = convert_executed_result(execution, stack, &*backend)?;
        result.suspended_storage = suspended_storage;
        // The execution already committed its state into the backend.
        self.persist_inspector_state(&mut result);
        Ok(result)
    }

    /// Replays the transactions preceding `target` in its block, then executes `target` with the
    /// inspectors and persists the state of all of them.
    ///
    /// The caller selects which prefix transactions replay. `target_kind` is the target's kind,
    /// which decides the test contract.
    #[instrument(name = "transact_block_replay", level = "debug", skip_all)]
    pub fn transact_with_block_replay(
        &mut self,
        mut evm_env: EvmEnvFor<FEN>,
        target: &Recovered<TxFor<FEN>>,
        target_kind: TxKind,
        replay: &[(B256, Recovered<TxFor<FEN>>)],
    ) -> eyre::Result<RawCallResult<FEN>> {
        self.replay_block_prefix(&mut evm_env, target, target_kind, replay, |evm, tx| {
            evm.ext_mut().for_next_transaction(tx);
        })?;
        self.transact_tx(evm_env, target, None)
    }

    /// Commits the transactions preceding `target` in its block, each with the network extension
    /// state `prepare` sets up for it, and initializes the target's caller and test contract.
    fn replay_block_prefix(
        &mut self,
        evm_env: &mut EvmEnvFor<FEN>,
        target: &Recovered<TxFor<FEN>>,
        target_kind: TxKind,
        replay: &[(B256, Recovered<TxFor<FEN>>)],
        mut prepare: impl FnMut(&mut FoundryEvmFor<'_, FEN>, &Recovered<TxFor<FEN>>),
    ) -> eyre::Result<()> {
        // EIP-8130 requires phase-aware execution and has no ordinary call/create kind.
        // Check the entire prefix before executing anything.
        eyre::ensure!(
            target.ty() != EIP8130_TX_TYPE,
            "EIP-8130 target transactions are not supported by tooling replay"
        );
        for (hash, tx) in replay {
            eyre::ensure!(
                tx.ty() != EIP8130_TX_TYPE,
                "EIP-8130 prefix transaction {hash} is not supported by tooling replay"
            );
        }
        let block_number = evm_env.block.number;
        let caller = target.signer();
        self.backend_mut().set_caller(caller).set_spec_id(evm_env.spec);
        if !replay.is_empty() {
            evm_env.set_feature(evm2::EvmFeatures::BALANCE_CHECK, false);
        }

        for (tx_hash, tx) in replay {
            let backend = self.backend_mut();
            let mut evm = backend.create_evm();
            install_env::<FEN>(backend, &mut evm, *evm_env);
            prepare(&mut evm, tx);
            let result = evm.transact(tx).map(|executed| executed.commit()).map_err(|err| {
                eyre::eyre!(
                    "Failed to execute transaction: {tx_hash:?} in block {block_number}: {err:?}"
                )
            })?;
            backend.park(evm);
            if result.status
                && let Some(address) = result.created_address
            {
                backend.add_persistent_account(address);
            }
        }

        // The prefix has run, so the caller's nonce is the target's canonical nonce.
        self.backend_mut().initialize(caller, target_kind);
        Ok(())
    }

    /// Commits a call's state and inspector. Detached backends replace the executor's backend,
    /// so commit before unrelated backend mutations.
    #[instrument(name = "commit", level = "debug", skip_all)]
    fn commit(&mut self, result: &mut RawCallResult<FEN>) {
        if let Some(mut backend) = result.post_execution_backend.take() {
            // Snapshot failures are call-local.
            backend.set_state_snapshot_failure(self.backend().has_state_snapshot_failure());
            self.backend = Arc::new(*backend);
        }
        self.backend_mut().commit_pending(&result.state_changeset);
        self.persist_inspector_state(result);
    }

    /// Persists the cheatcode state and block of an executed call into the inspector stack.
    fn persist_inspector_state(&mut self, result: &mut RawCallResult<FEN>) {
        // Persist cheatcode state.
        self.inspector_mut().cheatcodes = result.cheatcodes.take();
        if let Some(cheats) = self.inspector_mut().cheatcodes.as_mut() {
            // Clear broadcastable transactions
            cheats.broadcastable_transactions.clear();
            cheats.ignored_traces.ignored.clear();
            // if tracing was paused but never unpaused, we should begin next frame with tracing
            // still paused
            if let Some(last_pause_call) = cheats.ignored_traces.last_pause_call.as_mut() {
                *last_pause_call = (0, 0);
            }
        }

        // Persist the changed environment.
        self.inspector_mut().set_block(result.evm_env.block);
    }

    /// Returns `true` if a test can be considered successful.
    ///
    /// This is the same as [`Self::is_success`], but will consume the `state_changeset` map to use
    /// internally when calling `failed()`.
    pub fn is_raw_call_mut_success(
        &self,
        address: Address,
        call_result: &mut RawCallResult<FEN>,
    ) -> bool {
        self.is_raw_call_success(
            address,
            Cow::Owned(std::mem::take(&mut call_result.state_changeset)),
            call_result,
        )
    }

    /// Returns `true` if a test can be considered successful.
    ///
    /// This is the same as [`Self::is_success`], but intended for outcomes of [`Self::call_raw`].
    pub fn is_raw_call_success(
        &self,
        address: Address,
        state_changeset: Cow<'_, PendingState>,
        call_result: &RawCallResult<FEN>,
    ) -> bool {
        if call_result.has_state_snapshot_failure {
            // a failure occurred in a reverted snapshot, which is considered a failed test
            return false;
        }
        self.is_success_raw(
            address,
            call_result.reverted,
            state_changeset,
            false,
            call_result.post_execution_backend.as_deref().unwrap_or_else(|| self.backend()),
        )
    }

    /// Like [`Self::is_raw_call_mut_success`] but uses [`Self::is_success_handler_gate`] under
    /// the hood. Intended for invariant view-call success checks during a campaign where the
    /// committed `GLOBAL_FAIL_SLOT` may be stale poison from a previously-recorded handler bug.
    pub fn is_raw_call_mut_success_handler_gate(
        &self,
        address: Address,
        call_result: &mut RawCallResult<FEN>,
    ) -> bool {
        if call_result.has_state_snapshot_failure {
            return false;
        }
        let state_changeset = std::mem::take(&mut call_result.state_changeset);
        self.is_success_raw(
            address,
            call_result.reverted,
            Cow::Owned(state_changeset),
            true,
            call_result.post_execution_backend.as_deref().unwrap_or_else(|| self.backend()),
        )
    }

    /// Returns `true` if a test can be considered successful.
    ///
    /// If the call succeeded, we also have to check the global and local failure flags.
    ///
    /// These are set by the test contract itself when an assertion fails, using the internal `fail`
    /// function. The global flag is located in [`CHEATCODE_ADDRESS`] at slot [`GLOBAL_FAIL_SLOT`],
    /// and the local flag is located in the test contract at an unspecified slot.
    ///
    /// This behavior is inherited from Dapptools, where initially only a public
    /// `failed` variable was used to track test failures, and later, a global failure flag was
    /// introduced to track failures across multiple contracts in
    /// [ds-test#30](https://github.com/dapphub/ds-test/pull/30).
    ///
    /// The assumption is that the test runner calls `failed` on the test contract to determine if
    /// it failed. However, we want to avoid this as much as possible, as it is relatively
    /// expensive to set up an EVM call just for checking a single boolean flag.
    ///
    /// See:
    /// - Newer DSTest: <https://github.com/dapphub/ds-test/blob/e282159d5170298eb2455a6c05280ab5a73a4ef0/src/test.sol#L47-L63>
    /// - Older DSTest: <https://github.com/dapphub/ds-test/blob/9ca4ecd48862b40d7b0197b600713f64d337af12/src/test.sol#L38-L49>
    /// - forge-std: <https://github.com/foundry-rs/forge-std/blob/19891e6a0b5474b9ea6827ddb90bb9388f7acfc0/src/StdAssertions.sol#L38-L44>
    pub fn is_success(
        &self,
        address: Address,
        reverted: bool,
        state_changeset: Cow<'_, PendingState>,
    ) -> bool {
        self.is_success_raw(address, reverted, state_changeset, false, self.backend())
    }

    /// Like [`Self::is_success`] but ignores the *committed* `GLOBAL_FAIL_SLOT` and only treats
    /// the slot as failed when this call's in-flight changeset writes it. Used by the invariant
    /// runner's per-call handler-success gate, where a `1` already in committed storage is just
    /// stale poison from a previously-recorded handler bug (separately tracked) and must not
    /// suppress later `assert_invariants` / `afterInvariant` evaluations.
    pub fn is_success_handler_gate(
        &self,
        address: Address,
        reverted: bool,
        state_changeset: Cow<'_, PendingState>,
    ) -> bool {
        self.is_success_raw(address, reverted, state_changeset, true, self.backend())
    }

    #[instrument(name = "is_success", level = "debug", skip_all)]
    fn is_success_raw(
        &self,
        address: Address,
        reverted: bool,
        state_changeset: Cow<'_, PendingState>,
        pending_global_failure_only: bool,
        source: &Backend<FEN>,
    ) -> bool {
        // The call reverted.
        if reverted {
            return false;
        }

        // A failure occurred in a reverted snapshot, which is considered a failed test.
        if source.has_state_snapshot_failure() {
            return false;
        }

        // Check the global failure slot. Callers that already track recorded handler bugs
        // out-of-band can pass `pending_global_failure_only = true` to ignore the committed
        // slot (which would otherwise stay `1` for the rest of the run after a non-reverting
        // `vm.assert*` under `assertions_revert = false`).
        let global_failed = Self::has_pending_global_failure(&state_changeset)
            || (!pending_global_failure_only
                && source
                    .storage(CHEATCODE_ADDRESS, GLOBAL_FAIL_SLOT)
                    .is_ok_and(|slot| !slot.is_zero()));
        if global_failed {
            return false;
        }

        if !self.legacy_assertions {
            return true;
        }

        // Finally, resort to calling `DSTest::failed`.
        {
            // Construct a new bare-bones backend to evaluate success.
            let mut backend = source.clone_empty();

            // We only clone the test contract and cheatcode accounts,
            // that's all we need to evaluate success.
            for address in [address, CHEATCODE_ADDRESS] {
                let Ok(acc) = source.basic(address) else { return false };
                backend.insert_account_info(address, acc.unwrap_or_default());
            }

            // If this test failed any asserts, then this changeset will contain changes
            // `false -> true` for the contract's `failed` variable and the `globalFailure` flag
            // in the state of the cheatcode address,
            // which are both read when we call `"failed()(bool)"` in the next step.
            backend.commit_pending(&state_changeset);

            // Check if a DSTest assertion failed
            let executor = self.clone_with_backend(backend);
            let call = executor.call_sol(CALLER, address, &ITest::failedCall {}, U256::ZERO, None);
            match call {
                Ok(CallResult { raw: _, decoded_result: failed }) => {
                    trace!(failed, "DSTest::failed()");
                    !failed
                }
                Err(err) => {
                    trace!(%err, "failed to call DSTest::failed()");
                    true
                }
            }
        }
    }

    /// Returns whether the in-flight state changeset for the current call sets the global
    /// assertion failure flag.
    pub fn has_pending_global_failure(state_changeset: &PendingState) -> bool {
        state_changeset.account_changes_for(&CHEATCODE_ADDRESS).is_some_and(|change| {
            change
                .storage
                .slots
                .get(&GLOBAL_FAIL_SLOT)
                .is_some_and(|slot| !slot.value.current.is_zero())
        })
    }

    /// Returns whether the global assertion failure flag is set either in the in-flight state
    /// changeset or in the committed backend state.
    pub fn has_global_failure(&self, state_changeset: &PendingState) -> bool {
        if Self::has_pending_global_failure(state_changeset) {
            return true;
        }

        self.backend()
            .storage(CHEATCODE_ADDRESS, GLOBAL_FAIL_SLOT)
            .is_ok_and(|failed_slot| !failed_slot.is_zero())
    }

    /// Creates the environment and transaction to use when executing a call in a test context.
    ///
    /// The transaction executes with no fees and the executor's gas limit, from `caller`'s current
    /// nonce. If using a backend with cheatcodes, the gas price and block are overwritten by the
    /// cheatcode state in between calls.
    pub fn prepare_call_env(
        &self,
        caller: Address,
        kind: TxKind,
        data: Bytes,
        value: U256,
    ) -> (EvmEnvFor<FEN>, TransactionRequestFor<FEN>) {
        // We always set the gas price to 0 so we can execute the transaction regardless of
        // network conditions - the actual gas price is kept in the cheatcode state and is applied
        // by the cheatcode handler if it is enabled.
        let mut evm_env = self.evm_env;
        evm_env.block.basefee = U256::ZERO;
        evm_env.block.gas_limit = U256::from(self.gas_limit);

        let mut tx = self.tx.clone();
        tx.set_from(caller);
        tx.set_kind(kind);
        tx.set_input(data);
        tx.set_value(value);
        tx.set_gas_limit(self.gas_limit);
        tx.set_chain_id(evm_env.chain_id());
        tx.set_nonce(self.get_nonce(caller).unwrap_or_default());
        if tx.max_fee_per_gas().is_some() {
            tx.set_max_fee_per_gas(0);
            tx.set_max_priority_fee_per_gas(0);
        } else {
            tx.set_gas_price(0);
        }

        (evm_env, tx)
    }

    pub fn call_sol_default<C: SolCall>(&self, to: Address, args: &C) -> C::Return
    where
        C::Return: Default,
    {
        self.call_sol(CALLER, to, args, U256::ZERO, None)
            .map(|c| c.decoded_result)
            .inspect_err(|e| warn!(target: "forge::test", "failed calling {:?}: {e}", C::SIGNATURE))
            .unwrap_or_default()
    }

    /// Enables returning retained storage observations from committing setup calls.
    /// Disable this before running tests so campaigns do not copy setup-only metadata.
    pub const fn set_collect_setup_storage(&mut self, enabled: bool) {
        self.collect_setup_storage = enabled;
    }
}

/// Attaches an EIP-7702 authorization list to `tx`, which then executes as a fee-less EIP-7702
/// transaction.
fn with_authorization_list<B: FoundryTransactionBuilder<N> + TransactionBuilder, N>(
    tx: &mut B,
    authorization_list: Vec<SignedAuthorization>,
) where
    N: alloy_network::Network<TransactionRequest = B>,
{
    tx.set_authorization_list(authorization_list);
    tx.set_max_fee_per_gas(0);
    tx.set_max_priority_fee_per_gas(0);
}

/// Installs `env` on `evm`, freshly created over `backend`, which starts with the backend's
/// environment.
fn install_env<FEN: FoundryEvmNetwork>(
    backend: &Backend<FEN>,
    evm: &mut FoundryEvmFor<'_, FEN>,
    env: EvmEnvFor<FEN>,
) {
    evm.set_initial_call_depth(env.initial_call_depth);
    if same_execution_config::<FEN>(&evm_env(evm), &env) {
        evm.set_block(env.block);
        backend.lifecycle().sync_database_policy(evm);
        return;
    }
    // The backend's factory carries network configuration, such as Base's activation admin.
    let lifecycle = backend.lifecycle();
    let factory = lifecycle.factory().configure_for(&lifecycle.forks().active_db(), &env);
    let precompiles = factory.precompiles(&env, evm.ext());
    let EvmEnv { spec, version, block, .. } = env;
    evm.set_block_and_execution_config(
        block,
        factory.execution_config(spec, version),
        spec,
        factory.tx_registry(spec),
        precompiles,
    );
    backend.lifecycle().sync_database_policy(evm);
}

/// Returns whether `current` and `next` build the same execution config: the same spec and every
/// field of their runtime [`Version`](evm2::Version), so only the block differs.
fn same_execution_config<FEN: FoundryEvmNetwork>(
    current: &EvmEnvFor<FEN>,
    next: &EvmEnvFor<FEN>,
) -> bool {
    // `Version` has no `PartialEq`; destructure it so a new field fails to compile here.
    let evm2::Version {
        gas_params,
        features,
        chain_id,
        tx_gas_limit_cap,
        tx_total_gas_cap,
        memory_limit,
        max_code_size,
        max_initcode_size,
        max_blobs_per_tx,
        _non_exhaustive: (),
    } = next.version;
    let version = &current.version;
    current.spec == next.spec
        && version.gas_params == gas_params
        && version.features == features
        && version.chain_id == chain_id
        && version.tx_gas_limit_cap == tx_gas_limit_cap
        && version.tx_total_gas_cap == tx_total_gas_cap
        && version.memory_limit == memory_limit
        && version.max_code_size == max_code_size
        && version.max_initcode_size == max_initcode_size
        && version.max_blobs_per_tx == max_blobs_per_tx
}

#[cfg(feature = "monad")]
impl Executor<MonadEvmNetwork> {
    /// Like [`Executor::transact_with_block_replay`], positioning the prefix and target in the
    /// Monad block `context`. The block is trusted history: its canonical protocol transactions
    /// replay as protocol system calls, and a non-canonical envelope from the protocol sender is
    /// rejected.
    #[instrument(name = "transact_monad_block_replay", level = "debug", skip_all)]
    pub fn transact_with_monad_block_replay(
        &mut self,
        mut env: EvmEnvFor<MonadEvmNetwork>,
        target: &Recovered<TxFor<MonadEvmNetwork>>,
        target_kind: TxKind,
        replay: &[(B256, Recovered<TxFor<MonadEvmNetwork>>)],
        mut context: BlockContext<MonadEvmNetwork>,
    ) -> eyre::Result<RawCallResult<MonadEvmNetwork>> {
        let factory = EvmFactoryFor::<MonadEvmNetwork>::default();
        self.replay_block_prefix(&mut env, target, target_kind, replay, |evm, tx| {
            let mut ext = factory.evm_ext(&evm_env(evm));
            context.prepare_next(&mut ext, tx);
            ext.set_protocol_replay(ChainFor::<MonadEvmNetwork>::is_protocol_transaction(tx));
            *evm.ext_mut() = ext;
            context.record_transaction(tx.clone());
        })?;
        let mut ext = factory.evm_ext(&env);
        context.prepare_next(&mut ext, target);
        ext.set_protocol_replay(true);
        self.transact_tx(env, target, Some(ext))
    }
}

/// A transaction executed by the [`Executor`].
struct Execution<FEN: FoundryEvmNetwork> {
    /// The transaction result.
    result: TxResultFor<FEN>,
    /// The transaction's state changes.
    state: PendingState,
    /// The environment after the transaction.
    env: EvmEnvFor<FEN>,
    /// Whether the inspectors halted the execution due to cancellation.
    cancelled: bool,
}

/// Executes `tx` and returns its result and EVM for the caller to commit, park or discard.
fn execute<FEN: FoundryEvmNetwork>(
    backend: &mut dyn CheatcodesBackend<FEN>,
    env: EvmEnvFor<FEN>,
    tx: &Recovered<TxFor<FEN>>,
    ext: Option<ChainFor<FEN>>,
    stack: &mut InspectorStack<FEN>,
) -> eyre::Result<(Execution<FEN>, FoundryEvmFor<'static, FEN>)> {
    let sancov_edges = stack.inner.sancov_edges;
    let sancov_trace_cmp = stack.inner.sancov_trace_cmp;
    let edgecov_opcode = stack.inner.edgecov_opcode;
    let instrumented_edges = stack.inner.instrumented_edges;
    let instrumented_cmp_log = stack.inner.instrumented_cmp_log;
    let coverage_counters = stack.inner.coverage_counters;
    let instrumented_code = stack.inner.instrumented_code.clone();
    let mut evm = backend.backend().create_evm();
    install_env::<FEN>(backend.backend(), &mut evm, env);
    match ext {
        Some(ext) => *evm.ext_mut() = ext,
        None => evm.ext_mut().for_next_transaction(tx),
    }
    let executed = {
        let _guard = (sancov_edges || sancov_trace_cmp)
            .then(|| SancovGuard::new(sancov_edges, sancov_trace_cmp));
        let _edgecov = edgecov_opcode.then(|| {
            EdgeCovGuard::new(
                instrumented_edges,
                instrumented_cmp_log,
                coverage_counters,
                instrumented_code,
            )
        });
        evm.set_inspector(stack.as_inspector(&mut *backend));
        evm.transact(tx).map(|executed| executed.detach())
    };
    // SAFETY: The EVM was created by the backend's lifecycle over its owned databases.
    let evm: Evm<'_, _> = unsafe { release_inspector(evm) };
    let TxResultWithState { result, pending_state, .. } = executed.map_err(handler_error)?;

    // A spec or chain ID change deferred by a cheatcode applies from the next transaction.
    let mut env = evm_env(&evm);
    if let Some(pending) = backend.backend().lifecycle().pending_env() {
        env = EvmEnv { spec: pending.spec, version: pending.version, ..env };
    }
    if let Some(spec) = stack.cheatcodes.as_deref().and_then(|cheats| cheats.execution_evm_version)
        && spec != env.spec
    {
        env = EvmFactoryFor::<FEN>::default().env_with_spec(env, spec);
    }
    Ok((
        Execution { result, state: pending_state, env, cancelled: stack.execution_cancelled() },
        evm,
    ))
}

/// Returns the default environment of `FEN`.
#[cfg(test)]
pub(crate) fn default_env<FEN: FoundryEvmNetwork>() -> EvmEnvFor<FEN> {
    let spec = SpecFor::<FEN>::default();
    let chain_id = foundry_common::DEV_CHAIN_ID;
    EvmEnv::new(spec, EvmFactoryFor::<FEN>::default().version(spec, chain_id), Default::default())
}

/// Builds an executor over an empty local backend with the default environment of `FEN`.
#[cfg(test)]
pub(crate) fn test_executor<FEN: FoundryEvmNetwork>(
    builder: ExecutorBuilder<FEN>,
    networks: NetworkConfigs,
) -> Executor<FEN> {
    let env = default_env::<FEN>();
    builder.build(env, Default::default(), Backend::spawn(None, env).unwrap(), networks)
}

/// Represents the context after an execution error occurred.
#[derive(Debug, thiserror::Error)]
#[error("execution reverted: {reason} (gas: {})", raw.gas_used)]
pub struct ExecutionErr<FEN: FoundryEvmNetwork = EthEvmNetwork> {
    /// The raw result of the call.
    pub raw: RawCallResult<FEN>,
    /// The revert reason.
    pub reason: String,
}

impl<FEN: FoundryEvmNetwork> std::ops::Deref for ExecutionErr<FEN> {
    type Target = RawCallResult<FEN>;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.raw
    }
}

impl<FEN: FoundryEvmNetwork> std::ops::DerefMut for ExecutionErr<FEN> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.raw
    }
}

#[derive(Debug, thiserror::Error)]
pub enum EvmError<FEN: FoundryEvmNetwork = EthEvmNetwork> {
    /// Error which occurred during execution of a transaction.
    #[error(transparent)]
    Execution(Box<ExecutionErr<FEN>>),
    /// Error which occurred during ABI encoding/decoding.
    #[error(transparent)]
    Abi(#[from] alloy_dyn_abi::Error),
    /// Error caused which occurred due to calling the `skip` cheatcode.
    #[error("{0}")]
    Skip(SkipReason),
    /// Any other error.
    #[error("{0}")]
    Eyre(
        #[from]
        #[source]
        eyre::Report,
    ),
}

impl<FEN: FoundryEvmNetwork> From<ExecutionErr<FEN>> for EvmError<FEN> {
    fn from(err: ExecutionErr<FEN>) -> Self {
        Self::Execution(Box::new(err))
    }
}

impl<FEN: FoundryEvmNetwork> From<alloy_sol_types::Error> for EvmError<FEN> {
    fn from(err: alloy_sol_types::Error) -> Self {
        Self::Abi(err.into())
    }
}

/// The result of a deployment.
#[derive(Debug)]
pub struct DeployResult<FEN: FoundryEvmNetwork = EthEvmNetwork> {
    /// The raw result of the deployment.
    pub raw: RawCallResult<FEN>,
    /// The address of the deployed contract
    pub address: Address,
}

impl<FEN: FoundryEvmNetwork> std::ops::Deref for DeployResult<FEN> {
    type Target = RawCallResult<FEN>;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.raw
    }
}

impl<FEN: FoundryEvmNetwork> std::ops::DerefMut for DeployResult<FEN> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.raw
    }
}

impl<FEN: FoundryEvmNetwork> From<DeployResult<FEN>> for RawCallResult<FEN> {
    fn from(d: DeployResult<FEN>) -> Self {
        d.raw
    }
}

/// The result of a raw call.
#[derive(Debug)]
pub struct RawCallResult<FEN: FoundryEvmNetwork = EthEvmNetwork> {
    /// The status of the call
    pub exit_reason: Option<InstrStop>,
    /// Whether the call was halted by the execution cancellation inspector.
    pub execution_cancelled: bool,
    /// Whether the call reverted or not
    pub reverted: bool,
    /// Whether the call includes a snapshot failure
    ///
    /// This is tracked separately from revert because a snapshot failure can occur without a
    /// revert, since assert failures are stored in a global variable (ds-test legacy)
    pub has_state_snapshot_failure: bool,
    /// The raw result of the call.
    pub result: Bytes,
    /// Gas consumed by the call, including intrinsic gas, calldata floors and refunds.
    /// Excludes unused gas a network may charge.
    pub gas_used: u64,
    /// Refunded gas
    pub gas_refunded: u64,
    /// The initial gas stipend for the transaction
    pub stipend: u64,
    /// The logs emitted during the call
    pub logs: Vec<Log>,
    /// The labels assigned to addresses during the call
    pub labels: AddressHashMap<String>,
    /// The traces of the call
    pub traces: Option<SparsedTraceArena>,
    /// Runtime bytecodes for contracts seen in the trace, used by debug source mapping.
    pub debug_bytecodes: AddressHashMap<Bytes>,
    /// The line coverage info collected during the call
    pub line_coverage: Option<HitMaps>,
    /// The edge coverage info collected during the call
    pub edge_coverage: Option<EdgeCoverage>,
    /// EVM comparison operands collected during the call.
    pub evm_cmp_values: Option<Vec<CmpOperands>>,
    /// Observed sub-calls collected during the call.
    pub observed_calls: Vec<ObservedCall>,
    /// Sancov edge coverage from instrumented native Rust crates (e.g. precompiles).
    /// Tracked separately from EVM edge coverage to avoid ID-space collisions.
    pub sancov_coverage: Option<Vec<u8>>,
    /// Comparison operands captured via sancov trace-cmp callbacks.
    pub sancov_cmp_values: Option<Vec<foundry_evm_sancov::CmpSample>>,
    /// Scripted transactions generated from this call
    pub transactions: Option<BroadcastableTransactions<FEN::Network>>,
    /// The state changes of the call: every account and storage slot it loaded, with their
    /// original and present values.
    pub state_changeset: PendingState,
    /// Storage keys retained across context switches, with their originating forks. These are
    /// observations for setup dictionary guidance, not additional execution state changes.
    /// Populated only when setup storage collection is enabled for a committing call.
    pub suspended_storage: Vec<(Option<U256>, Address, U256)>,
    /// The environment after the call.
    pub evm_env: EvmEnvFor<FEN>,
    /// The cheatcode states after execution
    pub cheatcodes: Option<Box<Cheatcodes<FEN>>>,
    /// The address of the contract a successful create deployed.
    pub created_address: Option<Address>,
    /// The active fork's block number after execution, if any.
    pub fork_block_number: Option<u64>,
    /// The chisel state
    pub chisel_state: Option<(Vec<U256>, Vec<u8>)>,
    pub reverter: Option<Address>,
    /// Revert payloads minted by the `skip` cheatcode during this call.
    ///
    /// Moved out of the cheatcode state on conversion since `commit` moves that state back into
    /// the executor before results are classified.
    pub skip_payloads: Vec<Bytes>,
    /// Owned post-call backend, excluding `state_changeset`. Adopted only on commit.
    pub(crate) post_execution_backend: Option<Box<Backend<FEN>>>,
    /// Message of the first `vm.assert*` cheatcode that failed during this call, even if the call
    /// reverted later.
    ///
    /// Moved out of the cheatcode state on conversion, like `skip_payloads`, so it resets per
    /// call.
    pub failed_assertion: Option<String>,
    /// Value-independent identity of how this call failed, recorded only while
    /// [`InspectorStack::collect_failure_identity`] is set: its failed assertions and failed
    /// frames, by the sites that failed, in order. Calls with the same identity failed the same
    /// way, even if their messages report different values.
    ///
    /// `None` when not recorded or unknown.
    pub failure_identity: Option<B256>,
    /// Pc of the instruction that halted this call's frame and the end of the memory that
    /// instruction accessed, or zero, recorded only while
    /// [`InspectorStack::collect_failure_identity`] is set.
    ///
    /// `None` when not recorded, when the call succeeded, or when the failure identity is unknown.
    pub failure_halt: Option<(usize, U256)>,
    /// Where this call failed, recorded only while
    /// [`InspectorStack::collect_failure_provenance`] is set: its failed assertions, by the calls
    /// that led to them, and its failed frames, by the sites that failed, in order, with their
    /// revert data. Unlike
    /// `failure_identity`, it depends on values, so only runs of the same input are comparable.
    ///
    /// `None` when not recorded, or when a frame halted, such as on an invalid jump, at an
    /// instruction that is not recorded.
    pub failure_provenance: Option<B256>,
}

#[cfg(test)]
impl<FEN: FoundryEvmNetwork> Default for RawCallResult<FEN> {
    fn default() -> Self {
        Self {
            exit_reason: None,
            execution_cancelled: false,
            reverted: false,
            has_state_snapshot_failure: false,
            result: Bytes::new(),
            gas_used: 0,
            gas_refunded: 0,
            stipend: 0,
            logs: Vec::new(),
            labels: HashMap::default(),
            traces: None,
            debug_bytecodes: HashMap::default(),
            line_coverage: None,
            edge_coverage: None,
            evm_cmp_values: None,
            observed_calls: Vec::new(),
            sancov_coverage: None,
            sancov_cmp_values: None,
            transactions: None,
            state_changeset: PendingState::default(),
            suspended_storage: Vec::new(),
            evm_env: default_env::<FEN>(),
            cheatcodes: Default::default(),
            created_address: None,
            fork_block_number: None,
            chisel_state: None,
            reverter: None,
            skip_payloads: Vec::new(),
            post_execution_backend: None,
            failed_assertion: None,
            failure_identity: None,
            failure_halt: None,
            failure_provenance: None,
        }
    }
}

impl<FEN: FoundryEvmNetwork> RawCallResult<FEN> {
    /// Unpacks an EVM result.
    pub fn from_evm_result(r: Result<Self, EvmError<FEN>>) -> eyre::Result<(Self, Option<String>)> {
        match r {
            Ok(r) => Ok((r, None)),
            Err(EvmError::Execution(e)) => Ok((e.raw, Some(e.reason))),
            Err(e) => Err(e.into()),
        }
    }

    /// Returns the skip reason if this call reverted with a genuine `vm.skip` payload.
    ///
    /// The revert data must byte-equal a payload recorded by the skip cheatcode during this call;
    /// a matching `FOUNDRY::SKIP` prefix alone (user-crafted revert data) does not count.
    pub fn skip_reason(&self) -> Option<SkipReason> {
        if !self.reverted || !self.skip_payloads.contains(&self.result) {
            return None;
        }
        SkipReason::decode(&self.result)
    }

    /// Converts the result of the call into an `EvmError`.
    pub fn into_evm_error(self, rd: Option<&RevertDecoder>) -> EvmError<FEN> {
        if let Some(reason) = self.skip_reason() {
            return EvmError::Skip(reason);
        }
        let reason = rd.unwrap_or_default().decode(&self.result, self.exit_reason);
        EvmError::Execution(Box::new(self.into_execution_error(reason)))
    }

    /// Converts the result of the call into an `ExecutionErr`.
    pub const fn into_execution_error(self, reason: String) -> ExecutionErr<FEN> {
        ExecutionErr { raw: self, reason }
    }

    /// Returns an `EvmError` if the call failed, otherwise returns `self`.
    pub fn into_result(self, rd: Option<&RevertDecoder>) -> Result<Self, EvmError<FEN>> {
        if let Some(reason) = self.exit_reason
            && reason.is_success()
        {
            Ok(self)
        } else {
            Err(self.into_evm_error(rd))
        }
    }

    /// Decodes the result of the call with the given function.
    pub fn into_decoded_result(
        mut self,
        func: &Function,
        rd: Option<&RevertDecoder>,
    ) -> Result<CallResult<DynSolValue, FEN>, EvmError<FEN>> {
        self = self.into_result(rd)?;
        let mut result = func.abi_decode_output(&self.result)?;
        let decoded_result =
            if result.len() == 1 { result.pop().unwrap() } else { DynSolValue::Tuple(result) };
        Ok(CallResult { raw: self, decoded_result })
    }

    /// Returns the transactions generated from this call.
    pub fn transactions(&self) -> Option<&BroadcastableTransactions<FEN::Network>> {
        self.cheatcodes.as_ref().map(|c| &c.broadcastable_transactions)
    }

    /// Update provided history map with edge coverage info collected during this call.
    pub fn merge_edge_coverage(
        &mut self,
        history_map: &mut Vec<u8>,
        edge_indices: &mut EdgeIndexMap,
    ) -> (bool, bool) {
        let mut new_coverage = false;
        let mut is_edge = false;
        if let Some(x) = &mut self.edge_coverage {
            match x {
                EdgeCoverage::Hash(x) => {
                    if history_map.len() < x.len() {
                        history_map.resize(x.len(), 0);
                    }
                    // Iterate over the current map and the history map together and update
                    // the history map, if we discover some new coverage, report true
                    for (curr, hist) in std::iter::zip(x.iter_mut(), history_map.iter_mut()) {
                        Self::merge_edge_count(*curr, hist, &mut new_coverage, &mut is_edge);

                        // Hash reuses its map; collision-free drains hits.
                        *curr = 0;
                    }
                }
                EdgeCoverage::Instrumented(hits) => {
                    // Instrumented edge IDs are dense, so they index the history map directly.
                    for hit in hits.drain(..) {
                        let index = hit.id as usize;
                        if history_map.len() <= index {
                            history_map.resize(index + 1, 0);
                        }
                        Self::merge_edge_count(
                            hit.count,
                            &mut history_map[index],
                            &mut new_coverage,
                            &mut is_edge,
                        );
                    }
                }
                EdgeCoverage::CollisionFree(hits) => {
                    for hit in hits.drain(..) {
                        let edge_index = edge_indices.edge_index(hit.edge);
                        if history_map.len() <= edge_index {
                            history_map.resize(edge_index + 1, 0);
                        }
                        Self::merge_edge_count(
                            hit.count,
                            &mut history_map[edge_index],
                            &mut new_coverage,
                            &mut is_edge,
                        );
                    }
                }
            }
        }
        (new_coverage, is_edge)
    }

    const fn merge_edge_count(
        curr: u8,
        hist: &mut u8,
        new_coverage: &mut bool,
        is_edge: &mut bool,
    ) {
        let Some(bucket) = Self::bin_count(curr) else {
            return;
        };

        // If the old record for this edge pair is lower, update
        if *hist < bucket {
            if *hist == 0 {
                // Counts as an edge the first time we see it, otherwise it's a feature.
                *is_edge = true;
            }
            *hist = bucket;
            *new_coverage = true;
        }
    }

    /// Convert a hitcount into an AFL-style bucket.
    /// <https://github.com/h0mbre/Lucid/blob/3026e7323c52b30b3cf12563954ac1eaa9c6981e/src/coverage.rs#L57-L85>
    const fn bin_count(count: u8) -> Option<u8> {
        match count {
            0 => None,
            1 => Some(1),
            2 => Some(2),
            3 => Some(4),
            4..=7 => Some(8),
            8..=15 => Some(16),
            16..=31 => Some(32),
            32..=127 => Some(64),
            128..=255 => Some(128),
        }
    }

    /// Sets the stipend to the intrinsic gas of `tx` in `evm_env`, with the access list cheatcodes
    /// applied to it.
    fn set_stipend(&mut self, evm_env: &EvmEnvFor<FEN>, mut tx: TransactionRequestFor<FEN>) {
        if let Some(access_list) =
            self.cheatcodes.as_ref().and_then(|cheats| cheats.applied_access_list.clone())
        {
            tx.set_access_list(access_list);
        }
        self.stipend = calculate_stipend::<FEN>(evm_env, &tx);
    }

    /// Update provided history map with sancov coverage info collected during this call.
    /// Uses AFL-style hitcount binning.
    pub fn merge_sancov_coverage(&mut self, history_map: &mut Vec<u8>) -> (bool, bool) {
        let mut new_coverage = false;
        let mut is_edge = false;
        if let Some(x) = &mut self.sancov_coverage {
            if history_map.len() < x.len() {
                history_map.resize(x.len(), 0);
            }
            for (curr, hist) in std::iter::zip(x.iter_mut(), history_map.iter_mut()) {
                if *curr > 0 {
                    if let Some(bucket) = Self::bin_count(*curr)
                        && *hist < bucket
                    {
                        if *hist == 0 {
                            is_edge = true;
                        }
                        *hist = bucket;
                        new_coverage = true;
                    }
                    *curr = 0;
                }
            }
        }
        (new_coverage, is_edge)
    }

    /// Merge both EVM and sancov coverage into their respective history maps.
    /// Returns `(new_coverage, is_edge)` — true if either domain produced new coverage.
    pub fn merge_all_coverage(
        &mut self,
        evm_history: &mut Vec<u8>,
        evm_edge_indices: &mut EdgeIndexMap,
        sancov_history: &mut Vec<u8>,
    ) -> (bool, bool) {
        let (new_evm, edge_evm) = self.merge_edge_coverage(evm_history, evm_edge_indices);
        let (new_san, edge_san) = self.merge_sancov_coverage(sancov_history);
        (new_evm || new_san, edge_evm || edge_san)
    }

    /// Returns the outcome of this call, to check that a replay of the same input reproduced it.
    ///
    /// `None` when its failure provenance was not recorded.
    pub fn raw_failure(&self) -> Option<RawFailure> {
        Some(RawFailure {
            exit_reason: self.exit_reason,
            result: self.result.clone(),
            reverter: self.reverter,
            gas_used: self.gas_used,
            provenance: self.failure_provenance?,
        })
    }
}

/// The outcome of a call, see [`RawCallResult::raw_failure`].
///
/// A replay that took a different path can return identical data with the same gas, such as when
/// two `REVERT`s of the same data cost the same, or two instances of a contract fail the same
/// assertion, so the provenance tells where it failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawFailure {
    /// See [`RawCallResult::exit_reason`].
    pub exit_reason: Option<InstrStop>,
    /// See [`RawCallResult::result`].
    pub result: Bytes,
    /// See [`RawCallResult::reverter`].
    pub reverter: Option<Address>,
    /// See [`RawCallResult::gas_used`].
    pub gas_used: u64,
    /// See [`RawCallResult::failure_provenance`].
    pub provenance: B256,
}

/// The result of a call.
pub struct CallResult<T = DynSolValue, FEN: FoundryEvmNetwork = EthEvmNetwork> {
    /// The raw result of the call.
    pub raw: RawCallResult<FEN>,
    /// The decoded result of the call.
    pub decoded_result: T,
}

impl<T, FEN: FoundryEvmNetwork> std::ops::Deref for CallResult<T, FEN> {
    type Target = RawCallResult<FEN>;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.raw
    }
}

impl<T, FEN: FoundryEvmNetwork> std::ops::DerefMut for CallResult<T, FEN> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.raw
    }
}

/// Returns the intrinsic gas `tx` pays before execution in `evm_env`.
pub fn calculate_stipend<FEN: FoundryEvmNetwork>(
    evm_env: &EvmEnvFor<FEN>,
    tx: &TransactionRequestFor<FEN>,
) -> u64 {
    let access_list = tx.access_list();
    evm2::ethereum::intrinsic_and_floor_gas(
        &evm_env.version,
        tx.from().unwrap_or_default(),
        tx.kind().unwrap_or(TxKind::Create),
        tx.input().unwrap_or_default(),
        access_list.map_or(0, |list| list.len() as u64),
        access_list.map_or(0, |list| list.iter().map(|item| item.storage_keys.len() as u64).sum()),
        tx.value().unwrap_or_default(),
    )
    .0
}

/// Converts the data aggregated in the `inspector` and `execution` to a `RawCallResult`.
fn convert_executed_result<FEN: FoundryEvmNetwork>(
    execution: Execution<FEN>,
    mut inspector: InspectorStack<FEN>,
    backend: &Backend<FEN>,
) -> eyre::Result<RawCallResult<FEN>> {
    let Execution { result: tx_result, state: state_changeset, env: evm_env, cancelled } =
        execution;
    let exit_reason = tx_result.stop;
    let gas_refunded = if tx_result.status { tx_result.refunded } else { 0 };
    let gas_used = tx_result.tx_gas_used();
    let created_address = tx_result.created_address.filter(|_| tx_result.status);
    let result = if created_address.is_some() { Bytes::new() } else { tx_result.output };

    let sancov_edges = inspector.inner.sancov_edges;
    let sancov_trace_cmp = inspector.inner.sancov_trace_cmp;
    let instrumented_edges = inspector.inner.instrumented_edges;
    let instrumented_cmp_log = inspector.inner.instrumented_cmp_log;
    let coverage_counters = inspector.inner.coverage_counters;
    let observed_calls = inspector
        .inner
        .fuzzer
        .as_mut()
        .map(|fuzzer| fuzzer.take_observed_calls())
        .unwrap_or_default();

    let InspectorData {
        mut logs,
        labels,
        traces,
        mut line_coverage,
        mut edge_coverage,
        mut evm_cmp_values,
        mut cheatcodes,
        chisel_state,
        reverter,
    } = inspector.collect();
    let fork_block_number = cheatcodes
        .as_ref()
        .and_then(|cheats| cheats.fork_block_number_override)
        .or_else(|| backend.active_fork_block_number());
    let debug_bytecodes = collect_debug_bytecodes(traces.as_ref(), backend, &state_changeset);

    if logs.is_empty() {
        logs = tx_result.logs;
    }
    // Compiler instrumentation replaces the edge and cmp-log inspectors, which are then off.
    if instrumented_edges {
        edge_coverage = Some(EdgeCoverage::Instrumented(edgecov::take_edges()));
    }
    if instrumented_cmp_log {
        evm_cmp_values = Some(edgecov::take_cmp_log()).filter(|cmps| !cmps.is_empty());
    }
    // The probes count the hits of each code object themselves, so no inspector steps the code.
    if coverage_counters {
        let hit_maps = edgecov::take_coverage().into_iter().map(|(code_hash, code)| {
            (code_hash, HitMap::from_counters(code.bytecode, code.counters, code.mcdc))
        });
        line_coverage = Some(HitMaps(hit_maps.collect()));
    }

    let transactions = cheatcodes
        .as_ref()
        .map(|c| c.broadcastable_transactions.clone())
        .filter(|txs| !txs.is_empty());
    let skip_payloads =
        cheatcodes.as_mut().map(|c| std::mem::take(&mut c.skip_payloads)).unwrap_or_default();
    let failed_assertion = cheatcodes.as_mut().and_then(|c| c.failed_assertion.take());
    let failure_halt =
        cheatcodes.as_ref().and_then(|c| c.failure_trace.as_ref()).and_then(|trace| trace.halt());
    let failure_identity = cheatcodes
        .as_mut()
        .and_then(|c| c.failure_trace.as_mut())
        .and_then(|trace| trace.take_identity(exit_reason, &result));
    let failure_provenance =
        cheatcodes.as_mut().and_then(|c| c.failure_provenance.as_mut()).and_then(|p| p.take());

    let mut raw = RawCallResult {
        exit_reason: Some(exit_reason),
        execution_cancelled: cancelled,
        reverted: !exit_reason.is_success(),
        has_state_snapshot_failure: backend.has_state_snapshot_failure(),
        result,
        gas_used,
        gas_refunded,
        stipend: 0,
        logs,
        labels,
        traces,
        debug_bytecodes,
        line_coverage,
        edge_coverage,
        evm_cmp_values,
        observed_calls,
        sancov_coverage: None,
        sancov_cmp_values: None,
        transactions,
        state_changeset,
        suspended_storage: Vec::new(),
        evm_env,
        cheatcodes,
        created_address,
        fork_block_number,
        chisel_state,
        reverter,
        skip_payloads,
        post_execution_backend: None,
        failed_assertion,
        failure_identity,
        failure_halt,
        failure_provenance,
    };
    if sancov_edges {
        SancovGuard::append_edges_into(&mut raw);
    }
    if sancov_trace_cmp {
        SancovGuard::drain_cmp_into(&mut raw);
    }
    Ok(raw)
}

/// Returns the runtime bytecode of every traced account, as of after the call.
fn collect_debug_bytecodes<FEN: FoundryEvmNetwork>(
    traces: Option<&SparsedTraceArena>,
    backend: &Backend<FEN>,
    state: &PendingState,
) -> AddressHashMap<Bytes> {
    let mut bytecodes = HashMap::default();
    let Some(traces) = traces else { return bytecodes };

    for node in traces.arena.nodes() {
        let address = node.trace.address;
        if bytecodes.contains_key(&address) {
            continue;
        }

        let account = match state.account_info(&address) {
            Some(account) => account.clone(),
            None => {
                let Ok(Some(account)) = backend.basic(address) else { continue };
                account
            }
        };
        let code = match account.code {
            Some(code) if !code.is_empty() => Some(code),
            _ => backend.code_by_hash(account.code_hash).ok(),
        };
        let code = code.map(|code| code.original_bytes()).unwrap_or_default();
        if !code.is_empty() {
            bytecodes.insert(address, code);
        }
    }

    bytecodes
}

/// Timer for a fuzz test.
pub struct FuzzTestTimer {
    /// Inner fuzz test timer - (test start time, test duration).
    inner: Option<(Instant, Duration)>,
}

impl FuzzTestTimer {
    pub fn new(timeout: Option<u32>) -> Self {
        Self { inner: timeout.map(|timeout| (Instant::now(), Duration::from_secs(timeout.into()))) }
    }

    /// Whether the fuzz test timer is enabled.
    pub const fn is_enabled(&self) -> bool {
        self.inner.is_some()
    }

    /// Whether the current fuzz test timed out and should be stopped.
    pub fn is_timed_out(&self) -> bool {
        self.inner.is_some_and(|(start, duration)| start.elapsed() > duration)
    }
}

/// Helper struct to enable early exit behavior: when one test fails or run is interrupted,
/// all other tests stop early.
#[derive(Clone, Debug)]
pub struct EarlyExit {
    /// Shared atomic flag set to `true` when a failure occurs or ctrl-c received.
    inner: Arc<AtomicBool>,
    /// Whether to exit early on test failure (fail-fast mode).
    fail_fast: bool,
}

impl EarlyExit {
    pub fn new(fail_fast: bool) -> Self {
        Self { inner: Arc::new(AtomicBool::new(false)), fail_fast }
    }

    /// Records a test failure. Only triggers early exit if fail-fast mode is enabled.
    pub fn record_failure(&self) {
        if self.fail_fast {
            self.inner.store(true, Ordering::Relaxed);
        }
    }

    /// Records a Ctrl-C interrupt. Always triggers early exit.
    pub fn record_ctrl_c(&self) {
        self.inner.store(true, Ordering::Relaxed);
    }

    /// Whether tests should stop and exit early.
    pub fn should_stop(&self) -> bool {
        self.inner.load(Ordering::Relaxed)
    }
}

/// Shared cancellation state for an active EVM execution.
#[derive(Clone, Debug)]
pub(crate) enum EvmExecutionCancellation {
    /// Cancellation driven only by the process-wide early-exit signal.
    EarlyExit(EarlyExit),
    /// Cancellation driven by the complete invariant campaign stop condition.
    Campaign { early_exit: EarlyExit, stop: Arc<AtomicBool>, deadline: Option<Instant> },
}

impl EvmExecutionCancellation {
    pub(crate) const fn early_exit(early_exit: EarlyExit) -> Self {
        Self::EarlyExit(early_exit)
    }

    pub(crate) const fn campaign(
        early_exit: EarlyExit,
        stop: Arc<AtomicBool>,
        deadline: Option<Instant>,
    ) -> Self {
        Self::Campaign { early_exit, stop, deadline }
    }

    /// Returns whether execution should stop, optionally polling a campaign deadline.
    pub(crate) fn should_stop(&self, poll_deadline: bool) -> bool {
        match self {
            Self::EarlyExit(early_exit) => early_exit.should_stop(),
            Self::Campaign { early_exit, stop, deadline } => {
                if early_exit.should_stop() || stop.load(Ordering::Relaxed) {
                    return true;
                }
                if poll_deadline && deadline.is_some_and(|deadline| Instant::now() > deadline) {
                    stop.store(true, Ordering::Relaxed);
                    return true;
                }
                false
            }
        }
    }

    pub(crate) fn request_stop(&self) {
        if let Self::Campaign { stop, .. } = self {
            stop.store(true, Ordering::Relaxed);
        }
    }

    /// Returns whether a campaign stop was requested or its deadline was observed.
    pub(crate) fn stop_requested(&self) -> bool {
        matches!(self, Self::Campaign { stop, .. } if stop.load(Ordering::Relaxed))
    }

    pub(crate) const fn early_exit_ref(&self) -> &EarlyExit {
        match self {
            Self::EarlyExit(early_exit) | Self::Campaign { early_exit, .. } => early_exit,
        }
    }
}

/// Returns whether a nested revert can be ignored when fail-on-revert is disabled.
#[inline]
pub fn should_ignore_revert(
    fail_on_revert: bool,
    target: Address,
    reverter: Option<Address>,
    extra_cheatcode_addresses: &[Address],
) -> bool {
    !fail_on_revert
        && reverter.is_some_and(|reverter| {
            reverter != target
                && reverter != CHEATCODE_ADDRESS
                && !extra_cheatcode_addresses.contains(&reverter)
        })
}

/// Derives the deterministic RNG seed for a fuzz or invariant worker.
///
/// Worker 0 keeps the configured seed, so a single worker replays the same sequence.
pub(crate) fn worker_seed(seed: U256, worker_id: u32) -> U256 {
    if worker_id == 0 {
        seed
    } else {
        let seed_data = [&seed.to_be_bytes::<32>()[..], &worker_id.to_be_bytes()[..]].concat();
        keccak256(seed_data).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inspectors::{EdgeCovHit, EdgeKey};
    use alloy_eips::eip4788::SYSTEM_ADDRESS;
    use alloy_primitives::{address, bytes};
    use alloy_rpc_types::TransactionRequest;
    use evm2::{OpcodeSet, SpecId, interpreter::opcode::OpCode};
    use foundry_cheatcodes::{
        CheatsConfig,
        Vm::{
            assertEq_1Call, assertGt_0Call, assertLt_0Call, assertTrue_1Call,
            broadcastRawTransactionCall, loadCall, mockCallRevert_1Call,
            revertToStateAndDeleteCall, revertToStateCall, snapshotStateCall, storeCall,
        },
    };
    use foundry_config::Config;
    use foundry_evm_core::{
        constants::MAGIC_SKIP,
        edgecov::{InstrumentedCode, InstrumentedEdgeHit, MAX_CMP_OBSERVATIONS_PER_SITE},
        evm::TempoEvmNetwork,
        opts::EvmOpts,
    };
    use foundry_evm_traces::{
        InternalTraceMode, StackSnapshotType, TracingInspector, TracingInspectorConfig,
    };
    use std::{sync::mpsc, thread};

    #[cfg(feature = "monad")]
    use foundry_evm_core::constants::MONAD_CHEATCODE_ADDRESS;

    fn eth_executor(builder: ExecutorBuilder<EthEvmNetwork>) -> Executor<EthEvmNetwork> {
        test_executor(builder, NetworkConfigs::default())
    }

    fn cheats_config() -> Arc<CheatsConfig> {
        Arc::new(CheatsConfig::new(&Config::default(), EvmOpts::default(), None, None, false))
    }

    /// Returns a fee-less legacy transaction from [`CALLER`].
    fn replay_tx(
        nonce: u64,
        kind: TxKind,
        input: &'static [u8],
    ) -> Recovered<TxFor<EthEvmNetwork>> {
        let mut request = TransactionRequest::default()
            .from(CALLER)
            .nonce(nonce)
            .gas_limit(100_000)
            .gas_price(0)
            .input(Bytes::from_static(input).into());
        request.set_kind(kind);
        TypesFor::<EthEvmNetwork>::tx_from_request(request).unwrap()
    }

    fn dense_call(edge: EdgeKey) -> RawCallResult {
        RawCallResult {
            edge_coverage: Some(EdgeCoverage::CollisionFree(vec![EdgeCovHit { edge, count: 1 }])),
            ..Default::default()
        }
    }

    #[test]
    fn nested_revert_is_ignored_only_when_allowed() {
        let target = Address::repeat_byte(0x11);
        let nested = Address::repeat_byte(0x22);

        assert!(should_ignore_revert(false, target, Some(nested), &[]));
        assert!(!should_ignore_revert(true, target, Some(nested), &[]));
        assert!(!should_ignore_revert(false, target, Some(target), &[]));
        assert!(!should_ignore_revert(false, target, Some(CHEATCODE_ADDRESS), &[]));
        assert!(!should_ignore_revert(false, target, None, &[]));
    }

    #[cfg(feature = "monad")]
    #[test]
    fn network_cheatcode_revert_handling_is_monad_specific() {
        let target = Address::repeat_byte(0x11);

        assert!(should_ignore_revert(false, target, Some(MONAD_CHEATCODE_ADDRESS), &[]));
        assert!(!should_ignore_revert(
            false,
            target,
            Some(MONAD_CHEATCODE_ADDRESS),
            &[MONAD_CHEATCODE_ADDRESS],
        ));
    }

    #[cfg(feature = "monad")]
    #[test]
    fn executor_tooling_follows_concrete_builder() {
        let ethereum =
            test_executor(ExecutorBuilder::<EthEvmNetwork>::new(), NetworkConfigs::with_monad());
        assert!(ethereum.backend().networks().is_monad());
        assert!(!ethereum.backend().is_persistent(&MONAD_CHEATCODE_ADDRESS));

        let monad =
            test_executor(ExecutorBuilder::<MonadEvmNetwork>::new(), NetworkConfigs::with_monad());
        assert!(monad.backend().networks().is_monad());
        assert!(monad.backend().is_persistent(&MONAD_CHEATCODE_ADDRESS));
        // Each cheatcode account keeps its fixed code hash.
        let code_hash = |address| monad.account(address).unwrap().code_hash;
        assert_eq!(code_hash(CHEATCODE_ADDRESS), CHEATCODE_CONTRACT_HASH);
        assert_eq!(code_hash(MONAD_CHEATCODE_ADDRESS), keccak256(MONAD_CHEATCODE_ADDRESS));
    }

    #[test]
    fn tempo_labels_follow_concrete_builder() {
        let ethereum =
            test_executor(ExecutorBuilder::<EthEvmNetwork>::new(), NetworkConfigs::with_tempo());
        assert!(ethereum.inspector().tempo_labels.is_none());

        let tempo =
            test_executor(ExecutorBuilder::<TempoEvmNetwork>::new(), NetworkConfigs::default());
        assert!(tempo.inspector().tempo_labels.is_some());
    }

    #[test]
    fn collision_free_edge_merge_uses_stable_indices() {
        let first =
            EdgeKey { address: Address::ZERO, depth: None, pc: 0, jump_dest: U256::from(10) };
        let second =
            EdgeKey { address: Address::ZERO, depth: None, pc: 0, jump_dest: U256::from(20) };
        let mut history = Vec::new();
        let mut edge_indices = EdgeIndexMap::default();

        assert_eq!(
            dense_call(first).merge_edge_coverage(&mut history, &mut edge_indices),
            (true, true)
        );
        assert_eq!(history, [1]);

        assert_eq!(
            dense_call(second).merge_edge_coverage(&mut history, &mut edge_indices),
            (true, true)
        );
        assert_eq!(history, [1, 1]);

        assert_eq!(
            dense_call(first).merge_edge_coverage(&mut history, &mut edge_indices),
            (false, false)
        );
        assert_eq!(history, [1, 1]);
    }

    #[test]
    fn collision_free_edge_merge_handles_sparse_observation_indices() {
        let first =
            EdgeKey { address: Address::ZERO, depth: None, pc: 0, jump_dest: U256::from(10) };
        let second =
            EdgeKey { address: Address::ZERO, depth: None, pc: 0, jump_dest: U256::from(20) };
        let mut edge_indices = EdgeIndexMap::default();
        edge_indices.edge_index(first);
        edge_indices.edge_index(second);
        let mut history = Vec::new();

        assert_eq!(
            dense_call(second).merge_edge_coverage(&mut history, &mut edge_indices),
            (true, true)
        );
        assert_eq!(history, [0, 1]);
    }

    #[test]
    fn instrumented_edge_merge_indexes_history_by_id() {
        let mut history = Vec::new();
        let mut edge_indices = EdgeIndexMap::default();
        let mut merge = |hits: &[(u32, u8)]| {
            let hits = hits.iter().map(|&(id, count)| InstrumentedEdgeHit { id, count }).collect();
            RawCallResult::<EthEvmNetwork> {
                edge_coverage: Some(EdgeCoverage::Instrumented(hits)),
                ..Default::default()
            }
            .merge_edge_coverage(&mut history, &mut edge_indices)
        };

        // First hit of an ID is a new edge, a higher hit-count bucket only a new feature.
        assert_eq!(merge(&[(3, 1)]), (true, true));
        assert_eq!(merge(&[(3, 1)]), (false, false));
        assert_eq!(merge(&[(3, 2)]), (true, false));
        assert_eq!(merge(&[(1, 1), (3, 1)]), (true, true));
        assert_eq!(history, [0, 1, 0, 2]);
        // The ID space is independent of the inspector's edge indices.
        assert_eq!(edge_indices.edge_count(), 0);
    }

    /// Runtime code that hits edge 5 twice and edge 7 once, then stops.
    const EDGECOV_CODE: &[u8] = &[
        0x61, 0x00, 0x05, 0xc0, // PUSH2 5; EDGECOV
        0x61, 0x00, 0x07, 0xc0, // PUSH2 7; EDGECOV
        0x61, 0x00, 0x05, 0xc0, // PUSH2 5; EDGECOV
        0x00, // STOP
    ];

    /// An executor that runs the instrumentation opcodes when `opcode` is set, and collects their
    /// edges like a campaign with `instrumented_edges` when `collect` is set.
    fn edgecov_executor(opcode: bool, collect: bool) -> Executor<EthEvmNetwork> {
        let mut executor = eth_executor(ExecutorBuilder::default().gas_limit(1 << 20));
        let corpus = foundry_config::FuzzCorpusConfig {
            corpus_dir: Some("corpus".into()),
            instrumented_edges: collect,
            ..Default::default()
        };
        executor.inspector_mut().collect_edge_coverage_with_config(&corpus);
        executor.inspector_mut().enable_edgecov_opcode(opcode);
        executor
    }

    fn instrumented_hits(result: &RawCallResult) -> Vec<(u32, u8)> {
        match &result.edge_coverage {
            Some(EdgeCoverage::Instrumented(hits)) => {
                hits.iter().map(|hit| (hit.id, hit.count)).collect()
            }
            other => panic!("expected instrumented edges, got {other:?}"),
        }
    }

    #[test]
    fn edgecov_opcode_collects_instrumented_edges() {
        let mut executor = edgecov_executor(true, true);
        let target = Address::repeat_byte(0x11);
        executor.set_code(target, Bytecode::new_raw(Bytes::from_static(EDGECOV_CODE))).unwrap();
        let stop = Address::repeat_byte(0x12);
        executor.set_code(stop, Bytecode::new_raw(Bytes::from_static(&[0x00]))).unwrap();

        let result = executor.call_raw(CALLER, target, Bytes::new(), U256::ZERO).unwrap();
        assert_eq!(result.exit_reason, Some(InstrStop::Stop));
        assert_eq!(instrumented_hits(&result), [(5, 2), (7, 1)]);

        // Instrumentation is gas-neutral: the same as a bare STOP.
        let bare = executor.call_raw(CALLER, stop, Bytes::new(), U256::ZERO).unwrap();
        assert_eq!(result.gas_used, bare.gas_used);
        // Hits are reset between calls.
        assert!(instrumented_hits(&bare).is_empty());
        let again = executor.call_raw(CALLER, target, Bytes::new(), U256::ZERO).unwrap();
        assert_eq!(instrumented_hits(&again), [(5, 2), (7, 1)]);
    }

    #[test]
    fn edgecov_opcode_is_undefined_unless_enabled() {
        let target = Address::repeat_byte(0x11);

        let mut executor = edgecov_executor(false, false);
        executor.set_code(target, Bytecode::new_raw(Bytes::from_static(EDGECOV_CODE))).unwrap();
        let result = executor.call_raw(CALLER, target, Bytes::new(), U256::ZERO).unwrap();
        assert!(result.reverted);
        assert_eq!(result.exit_reason, Some(InstrStop::OpcodeNotFound));

        // Executing without collecting runs the code and reports no instrumented coverage.
        let mut executor = edgecov_executor(true, false);
        executor.set_code(target, Bytecode::new_raw(Bytes::from_static(EDGECOV_CODE))).unwrap();
        let result = executor.call_raw(CALLER, target, Bytes::new(), U256::ZERO).unwrap();
        assert_eq!(result.exit_reason, Some(InstrStop::Stop));
        assert!(!matches!(result.edge_coverage, Some(EdgeCoverage::Instrumented(_))));
    }

    /// Runtime code that hits coverage counter 5 twice and counter 7 once, then stops.
    const COVERAGE_CODE: &[u8] = &[
        0xc2, 0x61, 0x00, 0x05, // COVERAGE; PUSH2 5
        0xc2, 0x60, 0x07, // COVERAGE; PUSH1 7
        0xc2, 0x61, 0x00, 0x05, // COVERAGE; PUSH2 5
        0x00, // STOP
    ];

    /// An executor that counts the hits of `COVERAGE` probes as line coverage.
    fn coverage_executor(gas_limit: u64) -> Executor<EthEvmNetwork> {
        let mut executor = eth_executor(ExecutorBuilder::default().gas_limit(gas_limit));
        executor.inspector_mut().collect_coverage_counters(true);
        executor
    }

    /// The counter hits and MC/DC vectors of a code object.
    type CodeHits = (Vec<(u32, u32)>, Vec<(u32, u32)>);

    /// The counter hits and MC/DC vectors that the call recorded for the code `code`.
    fn coverage_of(result: &RawCallResult, code: &[u8]) -> CodeHits {
        let hits = result.line_coverage.as_ref().unwrap();
        let map = hits.get(&alloy_primitives::keccak256(code)).expect("code ran");
        assert_eq!(map.bytecode().as_ref(), code);
        let (mut counters, mut vectors) =
            (map.counters().collect::<Vec<_>>(), map.mcdc_vectors().collect::<Vec<_>>());
        counters.sort_unstable();
        vectors.sort_unstable();
        (counters, vectors)
    }

    #[test]
    fn coverage_probes_count_hits_and_cost_no_gas() {
        // No gas is left after the intrinsic cost, so a probe that ran its push would run out.
        let mut executor = coverage_executor(21_000);
        let target = Address::repeat_byte(0x41);
        executor.set_code(target, Bytecode::new_raw(Bytes::from_static(COVERAGE_CODE))).unwrap();

        let result = executor.call_raw(CALLER, target, Bytes::new(), U256::ZERO).unwrap();
        assert_eq!(result.exit_reason, Some(InstrStop::Stop));
        assert_eq!(coverage_of(&result, COVERAGE_CODE), ([(5, 2), (7, 1)].to_vec(), Vec::new()));

        // The hits of a call are not the hits of the next one.
        let again = executor.call_raw(CALLER, target, Bytes::new(), U256::ZERO).unwrap();
        assert_eq!(coverage_of(&again, COVERAGE_CODE).0, [(5, 2), (7, 1)]);
    }

    #[test]
    fn coverage_probes_run_only_in_the_code_the_filter_accepts() {
        let mut executor = coverage_executor(1 << 20);
        let only = |accepted: &'static [u8]| InstrumentedCode::new(move |code| code == accepted);
        executor.inspector_mut().set_instrumented_code(Some(only(COVERAGE_CODE)));
        let target = Address::repeat_byte(0x41);
        executor.set_code(target, Bytecode::new_raw(Bytes::from_static(COVERAGE_CODE))).unwrap();
        let result = executor.call_raw(CALLER, target, Bytes::new(), U256::ZERO).unwrap();
        assert_eq!(result.exit_reason, Some(InstrStop::Stop));
        assert_eq!(coverage_of(&result, COVERAGE_CODE).0, [(5, 2), (7, 1)]);

        // Other code, such as a fork's that gives the byte another meaning, fails on it as on an
        // undefined opcode, also once the filter's verdict is cached.
        let foreign: &[u8] = &[0xc2, 0x60, 0x07, 0x00];
        let other = Address::repeat_byte(0x42);
        executor.set_code(other, Bytecode::new_raw(Bytes::from_static(foreign))).unwrap();
        for _ in 0..2 {
            let result = executor.call_raw(CALLER, other, Bytes::new(), U256::ZERO).unwrap();
            assert_eq!(result.exit_reason, Some(InstrStop::OpcodeNotFound));
        }

        // Another filter judges the code again.
        executor.inspector_mut().set_instrumented_code(Some(only(foreign)));
        let result = executor.call_raw(CALLER, other, Bytes::new(), U256::ZERO).unwrap();
        assert_eq!(result.exit_reason, Some(InstrStop::Stop));
        assert_eq!(coverage_of(&result, foreign).0, [(7, 1)]);
    }

    #[test]
    fn coverage_probes_count_the_same_under_an_inspector_that_steps() {
        let mut executor = coverage_executor(21_000);
        let target = Address::repeat_byte(0x41);
        executor.set_code(target, Bytecode::new_raw(Bytes::from_static(COVERAGE_CODE))).unwrap();
        let plain = executor.call_raw(CALLER, target, Bytes::new(), U256::ZERO).unwrap();

        // The debug tracer records every step, so the interpreter runs the inspecting handlers.
        executor.set_trace_requirements(TraceRequirements::none().with_debug(true));
        let stepped = executor.call_raw(CALLER, target, Bytes::new(), U256::ZERO).unwrap();
        let steps = &stepped.traces.as_ref().unwrap().nodes()[0].trace.steps;
        assert_eq!(steps.len(), 4);
        assert_eq!(stepped.exit_reason, Some(InstrStop::Stop));
        assert_eq!(coverage_of(&stepped, COVERAGE_CODE), ([(5, 2), (7, 1)].to_vec(), Vec::new()));
        assert_eq!(stepped.gas_used, plain.gas_used);
    }

    #[test]
    fn coverage_probes_keep_the_hits_of_each_code_object_apart() {
        // `a` runs counter 3, calls `b`, which runs counter 3 twice, and runs counter 3 again.
        let b_code: &[u8] = &[0xc2, 0x60, 0x03, 0xc2, 0x60, 0x03, 0x00];
        let b = Address::repeat_byte(0x43);
        let mut a_code = vec![0xc2, 0x60, 0x03];
        a_code.extend([0x60, 0, 0x60, 0, 0x60, 0, 0x60, 0, 0x60, 0, 0x73]);
        a_code.extend(b);
        a_code.extend([0x5a, 0xf1, 0x50, 0xc2, 0x60, 0x03, 0x00]);
        let mut executor = coverage_executor(1 << 20);
        let a = Address::repeat_byte(0x42);
        executor.set_code(a, Bytecode::new_raw(Bytes::from(a_code.clone()))).unwrap();
        executor.set_code(b, Bytecode::new_raw(Bytes::from_static(b_code))).unwrap();

        let result = executor.call_raw(CALLER, a, Bytes::new(), U256::ZERO).unwrap();
        assert_eq!(result.exit_reason, Some(InstrStop::Stop));
        assert_eq!(coverage_of(&result, &a_code).0, [(3, 2)]);
        assert_eq!(coverage_of(&result, b_code).0, [(3, 2)]);
    }

    /// An MC/DC probe: `op` is 0 for begin, 1 for add, and 2 for end.
    fn mcdc(op: u32, decision: u32, increment: u32) -> [u8; 6] {
        let value = 1 << 31 | op << 29 | decision << 8 | increment;
        let [a, b, c, d] = value.to_be_bytes();
        [0xc2, 0x63, a, b, c, d]
    }

    #[test]
    fn mcdc_probes_record_the_vectors_of_completed_decisions() {
        // Decision 3 completes with index 1 + 2, decision 4 never ends, and decision 5 ends twice
        // with different indices.
        let code = [
            mcdc(0, 3, 0).as_slice(),
            &mcdc(1, 3, 1),
            &mcdc(1, 3, 2),
            &mcdc(2, 3, 0),
            &mcdc(0, 4, 0),
            &mcdc(1, 4, 1),
            &mcdc(0, 5, 0),
            &mcdc(2, 5, 0),
            &mcdc(0, 5, 0),
            &mcdc(1, 5, 7),
            &mcdc(2, 5, 0),
            &[0x00],
        ]
        .concat();
        let mut executor = coverage_executor(1 << 20);
        let target = Address::repeat_byte(0x44);
        executor.set_code(target, Bytecode::new_raw(Bytes::from(code.clone()))).unwrap();

        let result = executor.call_raw(CALLER, target, Bytes::new(), U256::ZERO).unwrap();
        assert_eq!(result.exit_reason, Some(InstrStop::Stop));
        let (counters, vectors) = coverage_of(&result, &code);
        assert!(counters.is_empty());
        assert_eq!(vectors, [(3, 3), (5, 0), (5, 7)]);
    }

    #[test]
    fn mcdc_probes_drop_the_decisions_of_frames_that_reverted() {
        // `b` starts decision 8 and reverts. The decision that `a` runs, with the same ID, must
        // not add to `b`'s unfinished one.
        let b_code = [mcdc(0, 8, 0).as_slice(), &mcdc(1, 8, 1), &[0x60, 0, 0x60, 0, 0xfd]].concat();
        let b = Address::repeat_byte(0x46);
        let mut a_code = [mcdc(0, 8, 0).as_slice(), &mcdc(1, 8, 4)].concat();
        a_code.extend([0x60, 0, 0x60, 0, 0x60, 0, 0x60, 0, 0x60, 0, 0x73]);
        a_code.extend(b);
        a_code.extend([0x5a, 0xf1, 0x50]);
        a_code.extend(mcdc(1, 8, 2));
        a_code.extend(mcdc(2, 8, 0));
        a_code.push(0x00);
        let mut executor = coverage_executor(1 << 20);
        let a = Address::repeat_byte(0x45);
        executor.set_code(a, Bytecode::new_raw(Bytes::from(a_code.clone()))).unwrap();
        executor.set_code(b, Bytecode::new_raw(Bytes::from(b_code.clone()))).unwrap();

        let result = executor.call_raw(CALLER, a, Bytes::new(), U256::ZERO).unwrap();
        assert_eq!(result.exit_reason, Some(InstrStop::Stop));
        assert_eq!(coverage_of(&result, &a_code).1, [(8, 6)]);
        // The reverted decision recorded nothing.
        let hits = result.line_coverage.as_ref().unwrap();
        assert!(!hits.contains_key(&alloy_primitives::keccak256(&b_code)));
    }

    #[test]
    fn coverage_probes_feed_the_fuzzer_edges_instead_of_edgecov() {
        // Edge 9 is in code that ran a probe, so its `EDGECOV` is ignored. A probe pair is an
        // edge: probe 4 after nothing, and probe 4 after probe 4. The IDs are mixed first, with
        // `id * 0x9E3779B1` rotated left by 16, and the edge is the low 16 bits of the mixed probe
        // xor half of the mixed previous one.
        let probed: &[u8] = &[
            0xc2, 0x60, 0x04, // COVERAGE; PUSH1 4
            0x60, 0x09, 0xc0, // PUSH1 9; EDGECOV
            0xc2, 0x60, 0x04, // COVERAGE; PUSH1 4
            0x00,
        ];
        // A `COVERAGE` byte in data, as in metadata or constructor arguments, is no probe.
        let plain: &[u8] = &[0x60, 0x09, 0xc0, 0x00, 0xc2];
        let mut executor = edgecov_executor(true, true);
        let (probed_target, plain_target) =
            (Address::repeat_byte(0x47), Address::repeat_byte(0x48));
        executor.set_code(probed_target, Bytecode::new_raw(Bytes::from_static(probed))).unwrap();
        executor.set_code(plain_target, Bytecode::new_raw(Bytes::from_static(plain))).unwrap();

        let result = executor.call_raw(CALLER, probed_target, Bytes::new(), U256::ZERO).unwrap();
        assert_eq!(result.exit_reason, Some(InstrStop::Stop));
        assert_eq!(instrumented_hits(&result), [(30941, 1), (17587, 1)]);
        // Code that ran no probe keeps its `EDGECOV` hits.
        let result = executor.call_raw(CALLER, plain_target, Bytes::new(), U256::ZERO).unwrap();
        assert_eq!(instrumented_hits(&result), [(9, 1)]);
    }

    #[test]
    fn probe_edges_see_the_order_of_probes_and_restart_in_each_frame() {
        let probes = |ids: &[u8]| ids.iter().flat_map(|&id| [0xc2, 0x60, id]).collect::<Vec<_>>();
        let (first, second) = (Address::repeat_byte(0x49), Address::repeat_byte(0x4a));
        let mut executor = edgecov_executor(true, true);
        // Both orders of probes 5 and 7 reach the same probes, but by different edges.
        for (target, ids) in [(first, [5, 7]), (second, [7, 5])] {
            let code = [probes(&ids), vec![0x00]].concat();
            executor.set_code(target, Bytecode::new_raw(Bytes::from(code))).unwrap();
        }
        let hits = |executor: &mut Executor<EthEvmNetwork>, target| {
            let result = executor.call_raw(CALLER, target, Bytes::new(), U256::ZERO).unwrap();
            instrumented_hits(&result)
        };
        assert_eq!(hits(&mut executor, first), [(5909, 1), (55310, 1)]);
        assert_eq!(hits(&mut executor, second), [(21380, 1), (48855, 1)]);

        // A call starts a new frame without a previous probe: `caller` runs probe 5, calls
        // `first`, which runs 5 then 7, and runs probe 7. The callee's edges are those of a
        // call on its own, and the caller's second probe continues from its first.
        let mut caller = probes(&[5]);
        caller.extend([0x60, 0, 0x60, 0, 0x60, 0, 0x60, 0, 0x60, 0, 0x73]);
        caller.extend(first);
        caller.extend([0x5a, 0xf1, 0x50]);
        caller.extend(probes(&[7]));
        caller.push(0x00);
        let target = Address::repeat_byte(0x4b);
        executor.set_code(target, Bytecode::new_raw(Bytes::from(caller))).unwrap();
        // The caller and the callee both go from probe 5, then to probe 7: the callee's first
        // edge is that of a call on its own, not the edge from the caller's probe 5.
        assert_eq!(hits(&mut executor, target), [(5909, 2), (55310, 2)]);
    }

    #[test]
    fn sibling_calls_start_frames_without_a_previous_probe() {
        // `callee` runs probes 5 and 7. The parent calls it twice and runs no probe between the
        // calls, so only the start of each frame tells the second call from a continuation of the
        // first.
        let probes = |ids: &[u8]| ids.iter().flat_map(|&id| [0xc2, 0x60, id]).collect::<Vec<_>>();
        let callee = Address::repeat_byte(0x4c);
        let call = |code: &mut Vec<u8>| {
            code.extend([0x60, 0, 0x60, 0, 0x60, 0, 0x60, 0, 0x60, 0, 0x73]);
            code.extend(callee);
            code.extend([0x5a, 0xf1, 0x50]);
        };
        let mut parent = Vec::new();
        call(&mut parent);
        call(&mut parent);
        parent.push(0x00);
        let mut executor = edgecov_executor(true, true);
        let target = Address::repeat_byte(0x4d);
        executor
            .set_code(callee, Bytecode::new_raw(Bytes::from([probes(&[5, 7]), vec![0]].concat())))
            .unwrap();
        executor.set_code(target, Bytecode::new_raw(Bytes::from(parent))).unwrap();
        let result = executor.call_raw(CALLER, target, Bytes::new(), U256::ZERO).unwrap();
        assert_eq!(instrumented_hits(&result), [(5909, 2), (55310, 2)]);
    }

    #[test]
    fn sequential_probe_ids_do_not_share_edges() {
        // Unmixed, the edges into probe 5 from probes 2 and 3 would be the same ID.
        let probes = |ids: &[u8]| ids.iter().flat_map(|&id| [0xc2, 0x60, id]).collect::<Vec<_>>();
        let mut executor = edgecov_executor(true, true);
        let mut edges = Vec::new();
        for (index, ids) in [[2, 5], [3, 5], [5, 5]].iter().enumerate() {
            let target = Address::repeat_byte(0x50 + index as u8);
            let code = [probes(ids), vec![0]].concat();
            executor.set_code(target, Bytecode::new_raw(Bytes::from(code))).unwrap();
            let result = executor.call_raw(CALLER, target, Bytes::new(), U256::ZERO).unwrap();
            edges.extend(instrumented_hits(&result).into_iter().map(|(id, _)| id));
        }
        // Each frame has an edge for its first probe and one into probe 5, six in all.
        let mut unique = edges.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), 6, "{edges:?}");
        // Edges reach above the next power of two over the highest probe.
        assert!(edges.iter().any(|&id| id > 8), "{edges:?}");
    }

    /// Runtime code with each comparison opcode once, then a loop whose `EQ` site runs 11 times.
    const CMP_CODE: &[u8] = &[
        0x60, 0x02, 0x60, 0x01, 0x14, 0x50, // EQ(1, 2)
        0x60, 0x02, 0x60, 0x01, 0x10, 0x50, // LT(1, 2)
        0x60, 0x02, 0x60, 0x01, 0x11, 0x50, // GT(1, 2)
        0x60, 0x02, 0x60, 0x01, 0x12, 0x50, // SLT(1, 2)
        0x60, 0x02, 0x60, 0x01, 0x13, 0x50, // SGT(1, 2)
        0x60, 0x00, 0x15, 0x50, // ISZERO(0)
        0x60, 0x00, // i = 0
        0x5b, // 36: JUMPDEST
        0x80, 0x60, 0x0a, 0x14, // EQ(10, i)
        0x60, 0x32, 0x57, // JUMPI to 50 when i == 10
        0x60, 0x01, 0x01, // i += 1
        0x60, 0x24, 0x56, // JUMP to 36
        0x5b, 0x50, 0x00, // 50: JUMPDEST; POP; STOP
    ];

    /// [`CMP_CODE`] as a coverage build instruments it: `PUSH2 <site << 8 | opcode>; CMPLOG` before
    /// each comparison but `ISZERO`, with sites 1 to 6.
    const CMP_PROBED_CODE: &[u8] = &[
        0x60, 0x02, 0x60, 0x01, 0x61, 0x01, 0x14, 0xc1, 0x14, 0x50, // EQ(1, 2)
        0x60, 0x02, 0x60, 0x01, 0x61, 0x02, 0x10, 0xc1, 0x10, 0x50, // LT(1, 2)
        0x60, 0x02, 0x60, 0x01, 0x61, 0x03, 0x11, 0xc1, 0x11, 0x50, // GT(1, 2)
        0x60, 0x02, 0x60, 0x01, 0x61, 0x04, 0x12, 0xc1, 0x12, 0x50, // SLT(1, 2)
        0x60, 0x02, 0x60, 0x01, 0x61, 0x05, 0x13, 0xc1, 0x13, 0x50, // SGT(1, 2)
        0x60, 0x00, 0x15, 0x50, // ISZERO(0)
        0x60, 0x00, // i = 0
        0x5b, // 56: JUMPDEST
        0x80, 0x60, 0x0a, 0x61, 0x06, 0x14, 0xc1, 0x14, // EQ(10, i)
        0x60, 0x4a, 0x57, // JUMPI to 74 when i == 10
        0x60, 0x01, 0x01, // i += 1
        0x60, 0x38, 0x56, // JUMP to 56
        0x5b, 0x50, 0x00, // 74: JUMPDEST; POP; STOP
    ];

    fn cmp_values(executor: &Executor<EthEvmNetwork>, target: Address) -> Vec<CmpOperands> {
        let result = executor.call_raw(CALLER, target, Bytes::new(), U256::ZERO).unwrap();
        assert_eq!(result.exit_reason, Some(InstrStop::Stop));
        result.evm_cmp_values.unwrap_or_default()
    }

    #[test]
    fn instrumented_cmp_log_matches_inspector() {
        let target = Address::repeat_byte(0x31);
        let mut inspected = edgecov_executor(false, false);
        inspected.inspector_mut().collect_evm_cmp_log(true);
        inspected.set_code(target, Bytecode::new_raw(Bytes::from_static(CMP_CODE))).unwrap();
        let expected = cmp_values(&inspected, target);
        // Each opcode once, and the loop site capped at its observation limit.
        assert_eq!(expected.len(), 6 + usize::from(MAX_CMP_OBSERVATIONS_PER_SITE));
        assert_eq!(
            expected[..6].iter().map(|cmp| cmp.opcode).collect::<Vec<_>>(),
            [0x14, 0x10, 0x11, 0x12, 0x13, 0x15]
        );
        assert_eq!((expected[0].op1, expected[0].op2), (U256::from(1), U256::from(2)));
        assert_eq!(expected[0].address, target);

        // Instrumented code reports the same operands from its `CMPLOG` probes, with each site ID
        // in place of the comparison's program counter. `ISZERO` is not probed. No inspector steps
        // opcodes for them.
        let mut instrumented = edgecov_executor(true, true);
        instrumented.inspector_mut().collect_evm_cmp_log(true);
        assert!(instrumented.inspector().edge_coverage.is_none());
        instrumented
            .set_code(target, Bytecode::new_raw(Bytes::from_static(CMP_PROBED_CODE)))
            .unwrap();
        let sites =
            (1..=5).chain(std::iter::repeat_n(6, usize::from(MAX_CMP_OBSERVATIONS_PER_SITE)));
        let probed = expected
            .iter()
            .filter(|cmp| cmp.opcode != 0x15)
            .zip(sites)
            .map(|(cmp, site)| CmpOperands { pc: site, ..*cmp })
            .collect::<Vec<_>>();
        assert_eq!(cmp_values(&instrumented, target), probed);

        // Without cmp-log, the probes still run and record nothing.
        instrumented.inspector_mut().collect_evm_cmp_log(false);
        assert!(cmp_values(&instrumented, target).is_empty());
    }

    #[test]
    fn cheatcode_skip_payload_is_classified_as_skip() {
        let raw = RawCallResult::<EthEvmNetwork> {
            reverted: true,
            result: Bytes::from_static(b"FOUNDRY::SKIPwith reason"),
            skip_payloads: vec![Bytes::from_static(b"FOUNDRY::SKIPwith reason")],
            ..Default::default()
        };

        let err = raw.into_evm_error(None);
        assert!(matches!(err, EvmError::Skip(_)));
    }

    #[test]
    fn forged_skip_payload_is_execution_error() {
        let raw = RawCallResult::<EthEvmNetwork> {
            reverted: true,
            result: Bytes::from_static(MAGIC_SKIP),
            reverter: Some(CHEATCODE_ADDRESS),
            ..Default::default()
        };

        let err = raw.into_evm_error(None);
        assert!(matches!(err, EvmError::Execution(_)));
    }

    #[test]
    fn mismatched_skip_payload_is_execution_error() {
        let raw = RawCallResult::<EthEvmNetwork> {
            reverted: true,
            result: Bytes::from_static(b"FOUNDRY::SKIPforged"),
            skip_payloads: vec![Bytes::from_static(b"FOUNDRY::SKIPgenuine")],
            ..Default::default()
        };

        let err = raw.into_evm_error(None);
        assert!(matches!(err, EvmError::Execution(_)));
    }

    #[test]
    fn block_replay_commits_prefix_and_traces_only_target() {
        let mut executor = eth_executor(ExecutorBuilder::default().gas_limit(1 << 20));
        executor.set_balance(CALLER, U256::MAX).unwrap();
        executor.set_trace_requirements(TraceRequirements::none().with_calls(true));

        let address = Address::repeat_byte(0x11);
        // Increment slot zero and return its new value.
        executor
            .set_code(
                address,
                Bytecode::new_raw(Bytes::from_static(&[
                    0x60, 0x00, 0x54, 0x60, 0x01, 0x01, 0x80, 0x60, 0x00, 0x55, 0x60, 0x00, 0x52,
                    0x60, 0x20, 0x60, 0x00, 0xf3,
                ])),
            )
            .unwrap();
        let prefix = replay_tx(0, TxKind::Call(address), &[]);
        let reverted_create = replay_tx(1, TxKind::Create, &[0x5f, 0x5f, 0xfd]);
        let target = replay_tx(2, TxKind::Call(address), &[]);

        let env = *executor.evm_env();
        let result = executor
            .transact_with_block_replay(
                env,
                &target,
                TxKind::Call(address),
                &[(B256::repeat_byte(1), prefix), (B256::repeat_byte(2), reverted_create)],
            )
            .unwrap();

        assert_eq!(result.result, Bytes::from(B256::with_last_byte(2).0));
        assert_eq!(executor.get_nonce(CALLER).unwrap(), 3);
        assert_eq!(executor.backend().storage(address, U256::ZERO).unwrap(), U256::from(2));
        assert_eq!(result.traces.unwrap().arena.nodes().len(), 1);
    }

    #[test]
    fn block_replay_initializes_create_target_from_canonical_nonce() {
        let mut executor = eth_executor(ExecutorBuilder::default().gas_limit(1 << 20));
        executor.set_balance(CALLER, U256::MAX).unwrap();

        let prefix = replay_tx(0, TxKind::Call(Address::repeat_byte(0x11)), &[]);
        let target = replay_tx(1, TxKind::Create, &[0x00]);
        let expected = CALLER.create(1);

        let env = *executor.evm_env();
        let result = executor
            .transact_with_block_replay(
                env,
                &target,
                TxKind::Create,
                &[(B256::repeat_byte(1), prefix)],
            )
            .unwrap();

        assert_eq!(result.created_address, Some(expected));
        assert!(executor.backend().is_persistent(&expected));
        assert!(executor.backend().has_cheatcode_access(&expected));
    }

    #[test]
    fn block_replay_preserves_successful_prefix_deployment() {
        let mut executor = eth_executor(ExecutorBuilder::default().gas_limit(1 << 20));
        executor.set_balance(CALLER, U256::MAX).unwrap();

        let deployed = CALLER.create(0);
        let prefix = replay_tx(0, TxKind::Create, &[0x00]);
        let target = replay_tx(1, TxKind::Call(deployed), &[]);

        let env = *executor.evm_env();
        executor
            .transact_with_block_replay(
                env,
                &target,
                TxKind::Call(deployed),
                &[(B256::repeat_byte(1), prefix)],
            )
            .unwrap();

        assert!(executor.backend().is_persistent(&deployed));
    }

    #[cfg(feature = "monad")]
    #[test]
    fn monad_block_replay_executes_canonical_protocol_transactions() {
        const STAKING: Address =
            alloy_primitives::address!("0x0000000000000000000000000000000000001000");
        let system = foundry_common::MONAD_SYSTEM_ADDRESS;
        let system_tx = |nonce, gas_limit, input: Vec<u8>| {
            Recovered::new_unchecked(
                evm2::ethereum::TxEnvelope::Legacy(alloy_consensus::TxLegacy {
                    nonce,
                    gas_limit,
                    to: TxKind::Call(STAKING),
                    input: input.into(),
                    ..Default::default()
                }),
                system,
            )
        };
        let snapshot = system_tx(0, 0, keccak256("syscallSnapshot()")[..4].to_vec());
        let gas_paying = system_tx(1, 100_000, keccak256("syscallSnapshot()")[..4].to_vec());
        let epoch_change = system_tx(
            2,
            0,
            [&keccak256("syscallOnEpochChange(uint64)")[..4], &B256::with_last_byte(1)[..]]
                .concat(),
        );
        let mut executor = test_executor(
            ExecutorBuilder::<MonadEvmNetwork>::new().gas_limit(1 << 20),
            NetworkConfigs::with_monad(),
        );
        // Historical staking state is funded; EIP-161 prunes a touched empty account's storage.
        executor.set_balance(STAKING, U256::ONE).unwrap();
        let env = *executor.evm_env();
        let context = || BlockContext::new(Vec::new(), Vec::new(), Vec::new());

        // The canonical prefix syscall replays as a protocol call, the gas-paying system envelope
        // the caller selected runs as an ordinary transaction, and the canonical target replays
        // at the prefix's nonce.
        let result = executor
            .transact_with_monad_block_replay(
                env,
                &epoch_change,
                TxKind::Call(STAKING),
                &[(B256::repeat_byte(1), snapshot), (B256::repeat_byte(2), gas_paying.clone())],
                context(),
            )
            .unwrap();
        assert!(!result.reverted);
        assert_eq!(result.gas_used, 0);
        assert_eq!(executor.get_nonce(system).unwrap(), 3);
        assert_eq!(executor.get_balance(system).unwrap(), U256::ZERO);
        assert_eq!(executor.get_balance(STAKING).unwrap(), U256::ONE);
        let epoch = U256::from(1) << 192;
        assert_eq!(executor.backend().storage(STAKING, U256::from(1)).unwrap(), epoch);
        assert_eq!(executor.backend().storage(STAKING, U256::from(2)).unwrap(), U256::ZERO);

        // Reusing the accepted backend must not retain permission to replay protocol envelopes.
        let mut evm = executor.backend().create_evm();
        let next_snapshot = system_tx(3, 0, keccak256("syscallSnapshot()")[..4].to_vec());
        assert!(matches!(
            evm.transact(&next_snapshot),
            Err(evm2::registry::HandlerError::IntrinsicGasTooLow { .. })
        ));

        // A non-canonical target from the system sender is rejected without effects.
        let error = executor
            .transact_with_monad_block_replay(
                env,
                &gas_paying,
                TxKind::Call(STAKING),
                &[],
                context(),
            )
            .unwrap_err();
        assert_eq!(
            error.root_cause().to_string(),
            "invalid Monad protocol transaction: gas limit must be zero, got 100000"
        );
        assert_eq!(executor.get_nonce(system).unwrap(), 3);
    }

    #[test]
    fn set_spec_id_updates_spec_dependent_cfg_state() {
        let mut executor = eth_executor(ExecutorBuilder::default().spec_id(SpecId::HOMESTEAD));
        assert_eq!(
            executor.evm_env().version.gas_params,
            evm2::Version::new(SpecId::HOMESTEAD).gas_params
        );
        assert!(!executor.evm_env().version.feature(evm2::EvmFeatures::EIP8037));

        executor.set_spec_id(SpecId::AMSTERDAM);

        assert_eq!(executor.spec_id(), SpecId::AMSTERDAM);
        assert_eq!(
            executor.evm_env().version.gas_params,
            evm2::Version::new(SpecId::AMSTERDAM).gas_params
        );
        assert!(executor.evm_env().version.feature(evm2::EvmFeatures::EIP8037));
    }

    #[test]
    fn calculate_stipend_uses_eip2780_transaction_context() {
        let caller = Address::repeat_byte(0x11);
        let recipient = Address::repeat_byte(0x22);
        let mut env = EvmFactoryFor::<EthEvmNetwork>::default()
            .env_with_spec(default_env::<EthEvmNetwork>(), SpecId::AMSTERDAM);
        let tx = TransactionRequest::default().from(caller).to(recipient);

        // EIP-2780 base cost plus the EIP-8038 cold recipient access.
        assert_eq!(calculate_stipend::<EthEvmNetwork>(&env, &tx), 15_000);
        // A self-transfer pays no recipient access.
        let self_transfer = tx.clone().to(caller);
        assert_eq!(calculate_stipend::<EthEvmNetwork>(&env, &self_transfer), 12_000);

        env = EvmFactoryFor::<EthEvmNetwork>::default().env_with_spec(env, SpecId::OSAKA);
        assert_eq!(calculate_stipend::<EthEvmNetwork>(&env, &tx), 21_000);
    }

    #[test]
    fn amsterdam_intercepted_create_refunds_state_gas() {
        let mut executor = eth_executor(
            ExecutorBuilder::default()
                .inspectors(|stack| stack.cheatcodes(cheats_config()))
                .spec_id(SpecId::AMSTERDAM)
                .gas_limit(1_000_000),
        );

        let target = Address::repeat_byte(0x11);
        // PUSH0; PUSH0; PUSH0; CREATE; POP; STOP.
        executor
            .set_code(
                target,
                Bytecode::new_raw(Bytes::from_static(&[0x5f, 0x5f, 0x5f, 0xf0, 0x50, 0x00])),
            )
            .unwrap();
        executor.inspector_mut().cheatcodes.as_mut().unwrap().core.intercept_next_create_call =
            true;

        let result = executor.transact_raw(CALLER, target, Bytes::new(), U256::ZERO).unwrap();

        assert!(!result.reverted);
        // EIP-8037 account creation costs 183600 state gas.
        assert!(
            result.gas_used < 183_600,
            "failed CREATE retained its conditional state-gas charge"
        );
    }

    #[test]
    fn amsterdam_mocked_call_revert_refunds_state_gas() {
        let mut executor = eth_executor(
            ExecutorBuilder::default()
                .inspectors(|stack| stack.cheatcodes(cheats_config()))
                .spec_id(SpecId::AMSTERDAM)
                .gas_limit(1_000_000),
        );

        let target = Address::repeat_byte(0x11);
        let mocked = Address::repeat_byte(0x22);
        let mock = executor
            .transact_raw(
                CALLER,
                CHEATCODE_ADDRESS,
                mockCallRevert_1Call {
                    callee: mocked,
                    msgValue: U256::ONE,
                    data: Bytes::new(),
                    revertData: Bytes::new(),
                }
                .abi_encode()
                .into(),
                U256::ZERO,
            )
            .unwrap();
        assert!(!mock.reverted);
        executor.set_code(mocked, Bytecode::default()).unwrap();
        executor.set_balance(target, U256::ONE).unwrap();

        // PUSH0 x4; PUSH1 1; PUSH20 <mocked>; GAS; CALL; POP; STOP.
        let mut code = vec![0x5f, 0x5f, 0x5f, 0x5f, 0x60, 0x01, 0x73];
        code.extend_from_slice(mocked.as_slice());
        code.extend_from_slice(&[0x5a, 0xf1, 0x50, 0x00]);
        executor.set_code(target, Bytecode::new_raw(code.into())).unwrap();

        let result = executor.transact_raw(CALLER, target, Bytes::new(), U256::ZERO).unwrap();

        assert!(!result.reverted);
        // EIP-8037 account creation costs 183600 state gas.
        assert!(
            result.gas_used < 183_600,
            "reverted mocked CALL retained its conditional state-gas charge"
        );
    }

    #[test]
    fn amsterdam_deploy_charges_create_state_gas_at_caller_nonce() {
        let mut executor = eth_executor(
            ExecutorBuilder::default().spec_id(SpecId::AMSTERDAM).gas_limit(1_000_000),
        );
        let sender = Address::repeat_byte(0x33);
        executor.set_account_nonce(sender, 5).unwrap();
        // A non-empty address for nonce 0 must not hide the charge for the address for nonce 5.
        executor.set_balance(sender.create(0), U256::ONE).unwrap();

        let result = executor.deploy(sender, Bytes::new(), U256::ZERO, None).unwrap();

        assert_eq!(result.address, sender.create(5));
        // An empty creation pays 24000 regular gas plus 183600 EIP-8037 account-creation gas.
        assert_eq!(result.raw.gas_used, 207_600);
    }

    #[test]
    fn set_trace_requirements_replaces_trace_mode_between_transactions() {
        let mut executor = eth_executor(ExecutorBuilder::default().gas_limit(1 << 20));
        let target = Address::repeat_byte(0x11);
        // PUSH1 4; JUMP; STOP; JUMPDEST; PUSH1 1; PUSH1 0; SSTORE; STOP.
        executor
            .set_code(
                target,
                Bytecode::new_raw(Bytes::from_static(&[
                    0x60, 0x04, 0x56, 0x00, 0x5b, 0x60, 0x01, 0x60, 0x00, 0x55, 0x00,
                ])),
            )
            .unwrap();

        let untraced = executor.transact_raw(CALLER, target, Bytes::new(), U256::ZERO).unwrap();
        assert!(untraced.traces.is_none());

        executor.set_trace_requirements(TraceRequirements::none().with_debug(true));
        let debug = executor.transact_raw(CALLER, target, Bytes::new(), U256::ZERO).unwrap();
        let debug_steps = &debug.traces.as_ref().unwrap().nodes()[0].trace.steps;
        assert_eq!(debug_steps.len(), 7);
        assert!(debug_steps.iter().all(|step| step.stack.is_some() && step.memory.is_some()));

        executor.set_trace_requirements(
            TraceRequirements::none().with_decode_internal(InternalTraceMode::Full),
        );
        let internal = executor.transact_raw(CALLER, target, Bytes::new(), U256::ZERO).unwrap();
        let internal_steps = &internal.traces.as_ref().unwrap().nodes()[0].trace.steps;
        assert_eq!(internal_steps.len(), 2);
        assert!(internal_steps.iter().all(|step| step.stack.is_some() && step.memory.is_some()));

        executor.set_trace_requirements(TraceRequirements::none());
        let untraced = executor.transact_raw(CALLER, target, Bytes::new(), U256::ZERO).unwrap();
        assert!(untraced.traces.is_none());
    }

    #[test]
    fn early_exit_interrupts_active_evm_execution() {
        const GAS_LIMIT: u64 = 1 << 24;
        let mut executor = eth_executor(ExecutorBuilder::default().gas_limit(GAS_LIMIT));
        let early_exit = EarlyExit::new(false);
        executor.inspector_mut().set_early_exit(early_exit.clone());

        let target = Address::repeat_byte(0x11);
        // JUMPDEST; PUSH1 0; JUMP loops until the inspector observes the interrupt.
        executor
            .set_code(target, Bytecode::new_raw(Bytes::from_static(&[0x5b, 0x60, 0x00, 0x56])))
            .unwrap();

        let (started_tx, started_rx) = mpsc::channel();
        let (result_tx, result_rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            started_tx.send(()).unwrap();
            let result = executor.transact_raw(CALLER, target, Bytes::new(), U256::ZERO);
            let _ = result_tx.send(result);
        });

        started_rx.recv().unwrap();
        thread::sleep(Duration::from_millis(1));
        early_exit.record_ctrl_c();

        let result = result_rx.recv_timeout(Duration::from_secs(1));
        handle.join().unwrap();
        let result = result.expect("active EVM execution did not observe early exit").unwrap();
        assert!(result.execution_cancelled);
        assert!(!result.reverted);
        assert_eq!(result.exit_reason, Some(InstrStop::Stop));
        assert!(result.gas_used > 21_000, "interrupt fired before EVM execution started");
        assert!(result.gas_used < GAS_LIMIT, "execution ran out of gas instead of exiting");
    }

    #[test]
    fn completed_execution_is_not_retroactively_cancelled() {
        let mut executor = eth_executor(ExecutorBuilder::default().gas_limit(1 << 24));
        let early_exit = EarlyExit::new(false);
        executor.inspector_mut().set_early_exit(early_exit.clone());

        let target = Address::repeat_byte(0x11);
        executor.set_code(target, Bytecode::new_raw(Bytes::from_static(&[0x00]))).unwrap();
        let result = executor.transact_raw(CALLER, target, Bytes::new(), U256::ZERO).unwrap();
        early_exit.record_ctrl_c();

        assert!(!result.execution_cancelled);
        assert!(!result.reverted);
    }

    #[test]
    fn campaign_deadline_interrupts_active_evm_execution() {
        const GAS_LIMIT: u64 = 1 << 24;
        let mut executor = eth_executor(ExecutorBuilder::default().gas_limit(GAS_LIMIT));
        let cancellation = EvmExecutionCancellation::campaign(
            EarlyExit::new(false),
            Arc::new(AtomicBool::new(false)),
            Some(Instant::now()),
        );
        executor.inspector_mut().set_execution_cancellation(cancellation);

        let target = Address::repeat_byte(0x11);
        executor
            .set_code(target, Bytecode::new_raw(Bytes::from_static(&[0x5b, 0x60, 0x00, 0x56])))
            .unwrap();

        let result = executor.transact_raw(CALLER, target, Bytes::new(), U256::ZERO).unwrap();
        assert!(result.execution_cancelled);
        assert!(!result.reverted);
        assert_eq!(result.exit_reason, Some(InstrStop::Stop));
        assert!(result.gas_used < GAS_LIMIT, "execution ran out of gas instead of timing out");
    }

    #[test]
    fn campaign_deadline_is_polled_at_calls() {
        let mut executor = eth_executor(ExecutorBuilder::default().gas_limit(1 << 24));
        let cancellation = EvmExecutionCancellation::campaign(
            EarlyExit::new(false),
            Arc::new(AtomicBool::new(false)),
            Some(Instant::now()),
        );
        executor.inspector_mut().set_execution_cancellation(cancellation);

        let target = Address::repeat_byte(0x11);
        // PUSH0 x5; ADDRESS; GAS; CALL; STOP calls itself without a jump until the call stops.
        executor
            .set_code(
                target,
                Bytecode::new_raw(Bytes::from_static(&[
                    0x5f, 0x5f, 0x5f, 0x5f, 0x5f, 0x30, 0x5a, 0xf1, 0x00,
                ])),
            )
            .unwrap();

        let result = executor.transact_raw(CALLER, target, Bytes::new(), U256::ZERO).unwrap();
        assert!(result.execution_cancelled);
        assert!(!result.reverted);
        assert_eq!(result.exit_reason, Some(InstrStop::Stop));
    }

    #[test]
    fn filtered_tracer_pairs_steps_across_nested_calls_stepped_by_other_hooks() {
        let env = default_env::<EthEvmNetwork>();
        let mut executor = ExecutorBuilder::<EthEvmNetwork>::default()
            .inspectors(|stack| stack.cheatcodes(cheats_config()))
            .gas_limit(1 << 20)
            .build(
                env,
                TransactionRequest::default(),
                Backend::spawn(None, env).unwrap(),
                NetworkConfigs::default(),
            );
        let (outer, middle, inner) =
            (Address::repeat_byte(0x11), Address::repeat_byte(0x22), Address::repeat_byte(0x33));
        // The outer contract calls the middle one: PUSH0 x5; PUSH20 middle; GAS; CALL; STOP.
        let mut outer_code = vec![0x5f, 0x5f, 0x5f, 0x5f, 0x5f, 0x73];
        outer_code.extend_from_slice(middle.as_slice());
        outer_code.extend_from_slice(&[0x5a, 0xf1, 0x00]);
        // The middle contract skips a jump, makes a successful static call, then reverts:
        // PUSH0; PUSH0; JUMPI; PUSH0 x4; PUSH20 inner; GAS; STATICCALL; PUSH0; PUSH0; REVERT.
        let mut middle_code = vec![0x5f, 0x5f, 0x57, 0x5f, 0x5f, 0x5f, 0x5f, 0x73];
        middle_code.extend_from_slice(inner.as_slice());
        middle_code.extend_from_slice(&[0x5a, 0xfa, 0x5f, 0x5f, 0xfd]);
        executor.set_code(outer, Bytecode::new_raw(outer_code.into())).unwrap();
        executor.set_code(middle, Bytecode::new_raw(middle_code.into())).unwrap();
        executor.set_code(inner, Bytecode::new_raw(Bytes::from_static(&[0x00]))).unwrap();

        // The tracer steps only CALL, while the failure identity makes the cheatcodes step
        // everything and the edge coverage steps JUMPI. So the STATICCALL is stepped by the
        // cheatcodes alone, and the JUMPI by the cheatcodes and the edge coverage.
        let mut config =
            TracingInspectorConfig::none().steps().set_stack_snapshots(StackSnapshotType::Pushes);
        config.record_opcodes_filter =
            Some([OpCode::CALL.get()].into_iter().collect::<OpcodeSet>());
        executor.inspector_mut().set_tracer(Some(Box::new(TracingInspector::new(config))));
        executor.inspector_mut().collect_failure_identity(true);
        executor.inspector_mut().collect_edge_coverage(true);

        let result = executor.call_raw(CALLER, outer, Bytes::new(), U256::ZERO).unwrap();
        let arena = result.traces.unwrap().arena;
        let steps = arena
            .nodes()
            .iter()
            .flat_map(|node| node.trace.steps.iter().map(move |step| (node.trace.address, step)))
            .collect::<Vec<_>>();
        assert_eq!(steps.len(), 1);
        let (address, call) = steps[0];
        assert_eq!(address, outer);
        assert_eq!(call.op, OpCode::CALL);
        // The outer CALL pushes 0, since the middle contract reverted.
        assert_eq!(call.push_stack.as_deref(), Some(&[U256::ZERO][..]));
    }

    #[test]
    fn gas_price_opcode_reads_configured_gas_price() {
        let mut env = default_env::<EthEvmNetwork>();
        env.set_chain_id(1);
        let mut executor = ExecutorBuilder::<EthEvmNetwork>::default()
            .inspectors(|stack| stack.cheatcodes(cheats_config()))
            .gas_limit(1 << 20)
            .build(
                env,
                TransactionRequest::default().gas_price(7),
                Backend::spawn(None, env).unwrap(),
                NetworkConfigs::default(),
            );
        let target = Address::repeat_byte(0x11);
        // GASPRICE; PUSH0; MSTORE; PUSH1 32; PUSH0; RETURN.
        executor
            .set_code(
                target,
                Bytecode::new_raw(Bytes::from_static(&[0x3a, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3])),
            )
            .unwrap();

        // Executions are fee-less, but the opcode reads the configured price.
        let result = executor.call_raw(CALLER, target, Bytes::new(), U256::ZERO).unwrap();
        assert_eq!(result.result, Bytes::from(B256::with_last_byte(7).0));

        let sender = address!("5316812db67073c4d4af8bb3000c5b86c2877e94");
        let replay_target = address!("6fd0a0cff9a87adf51695b40b4fa267855a8f4c6");
        executor.set_balance(sender, U256::from(10u64.pow(18))).unwrap();
        // GASPRICE; PUSH0; SSTORE; STOP.
        executor.set_code(replay_target, Bytecode::new_raw(bytes!("3a5f5500"))).unwrap();
        // The signed transaction pays 100 wei per gas, independently of the configured price.
        let input = broadcastRawTransactionCall {
            data: bytes!("f860806483030d40946fd0a0cff9a87adf51695b40b4fa267855a8f4c6118025a03ebeabbcfe43c2c982e99b376b5fb6e765059d7f215533c8751218cac99bbd80a00a56cf5c382442466770a756e81272d06005c9e90fb8dbc5b53af499d5aca856"),
        }
        .abi_encode()
        .into();
        let result = executor.transact_raw(CALLER, CHEATCODE_ADDRESS, input, U256::ZERO).unwrap();
        assert!(!result.reverted, "{result:?}");
        assert_eq!(executor.backend().storage(replay_target, U256::ZERO).unwrap(), U256::from(100));

        // The replay does not consume the outer transaction's configured price.
        let result = executor.call_raw(CALLER, target, Bytes::new(), U256::ZERO).unwrap();
        assert_eq!(result.result, Bytes::from(B256::with_last_byte(7).0));
    }

    #[test]
    fn beacon_root_system_call_does_not_persist_system_address() {
        let mut executor = eth_executor(ExecutorBuilder::default().spec_id(SpecId::CANCUN));
        let before = executor.backend().basic(SYSTEM_ADDRESS).unwrap();
        let root = B256::repeat_byte(0x11);

        executor.apply_beacon_root(root).unwrap();

        assert_eq!(
            executor.backend().basic(SYSTEM_ADDRESS).unwrap(),
            before,
            "EIP-4788 system calls must not persist the system caller account",
        );
    }

    #[test]
    fn storage_stored_on_absent_account_survives_commit() {
        let mut executor = eth_executor(
            ExecutorBuilder::default()
                .inspectors(|stack| stack.cheatcodes(cheats_config()))
                .gas_limit(1_000_000),
        );
        let target = Address::with_last_byte(0x31);
        let value = B256::with_last_byte(1);
        let store = storeCall { target, slot: B256::ZERO, value }.abi_encode();
        let stored = executor.transact_raw(CALLER, CHEATCODE_ADDRESS, store.into(), U256::ZERO);
        assert!(!stored.unwrap().reverted);

        let load = loadCall { target, slot: B256::ZERO }.abi_encode();
        let loaded = executor.call_raw(CALLER, CHEATCODE_ADDRESS, load.into(), U256::ZERO).unwrap();
        assert_eq!(loaded.result, Bytes::from(value.0));
    }

    #[test]
    fn worker_seed_preserves_master_seed_and_derives_workers() {
        let seed = U256::from(0x1234);

        assert_eq!(worker_seed(seed, 0), seed);
        assert_ne!(worker_seed(seed, 1), seed);
        assert_ne!(worker_seed(seed, 1), worker_seed(seed, 2));
        assert_ne!(worker_seed(seed, 1), worker_seed(U256::from(0x5678), 1));
    }

    #[test]
    fn call_commit_preserves_lifecycle_state() {
        let mut executor = eth_executor(
            ExecutorBuilder::default()
                .inspectors(|stack| stack.cheatcodes(cheats_config()))
                .gas_limit(1_000_000),
        );
        let target = Address::with_last_byte(0x31);
        executor.set_balance(target, U256::ONE).unwrap();
        // The cheatcode inspector cancels root-call nonce increments.
        executor.set_account_nonce(CALLER, 5).unwrap();
        let snapshot = snapshotStateCall {}.abi_encode();
        let restore = revertToStateCall { snapshotId: U256::ZERO }.abi_encode();

        // Discarded calls must not retain snapshots.
        executor.call_raw(CALLER, CHEATCODE_ADDRESS, snapshot.clone().into(), U256::ZERO).unwrap();
        let missing = executor
            .call_raw(CALLER, CHEATCODE_ADDRESS, restore.clone().into(), U256::ZERO)
            .unwrap();
        assert_eq!(U256::from_be_slice(&missing.result), U256::ZERO);

        let mut captured =
            executor.call_raw(CALLER, CHEATCODE_ADDRESS, snapshot.into(), U256::ZERO).unwrap();
        executor.commit(&mut captured);
        let store = storeCall { target, slot: B256::ZERO, value: B256::with_last_byte(7) };
        let mut written = executor
            .call_raw(CALLER, CHEATCODE_ADDRESS, store.abi_encode().into(), U256::ZERO)
            .unwrap();
        executor.commit(&mut written);
        assert_eq!(executor.backend().storage(target, U256::ZERO).unwrap(), U256::from(7));

        let mut restored =
            executor.call_raw(CALLER, CHEATCODE_ADDRESS, restore.into(), U256::ZERO).unwrap();
        assert_eq!(U256::from_be_slice(&restored.result), U256::ONE);
        // Restored state stays detached until commit.
        assert_eq!(executor.backend().storage(target, U256::ZERO).unwrap(), U256::from(7));
        executor.commit(&mut restored);
        assert_eq!(executor.backend().storage(target, U256::ZERO).unwrap(), U256::ZERO);
        assert_eq!(executor.get_nonce(CALLER).unwrap(), 5);
    }

    #[test]
    fn call_success_checks_restored_assertion_state() {
        for legacy in [false, true] {
            let mut executor = eth_executor(
                ExecutorBuilder::default()
                    .inspectors(|stack| stack.cheatcodes(cheats_config()))
                    .legacy_assertions(legacy)
                    .gas_limit(1_000_000),
            );
            let target = Address::with_last_byte(0x31);
            // DSTest-style failed(): return storage slot zero.
            let code = Bytes::from_static(&[0x5f, 0x54, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3]);
            executor.set_code(target, Bytecode::new_raw(code)).unwrap();
            let (account, slot) =
                if legacy { (target, U256::ZERO) } else { (CHEATCODE_ADDRESS, GLOBAL_FAIL_SLOT) };
            executor.backend_mut().insert_account_storage(account, slot, U256::ONE);
            let snapshot = snapshotStateCall {}.abi_encode();
            let captured = executor
                .transact_raw(CALLER, CHEATCODE_ADDRESS, snapshot.into(), U256::ZERO)
                .unwrap();
            let restore = revertToStateCall { snapshotId: U256::from_be_slice(&captured.result) }
                .abi_encode();
            executor.backend_mut().insert_account_storage(account, slot, U256::ZERO);

            let mut restored =
                executor.call_raw(CALLER, CHEATCODE_ADDRESS, restore.into(), U256::ZERO).unwrap();
            assert!(!restored.reverted);
            // Legacy failed() ignores committed flags; the global check includes them.
            let pending = Cow::Borrowed(&restored.state_changeset);
            assert_eq!(executor.is_raw_call_success(target, pending, &restored), legacy);
            executor.commit(&mut restored);
            assert_eq!(executor.is_raw_call_mut_success(target, &mut restored), legacy);
        }
    }

    #[cfg(feature = "monad")]
    #[test]
    fn monad_simulation_reports_consumption_for_success_revert_and_halt() {
        let target = Address::repeat_byte(0x11);
        for limit in [100_000, 1_000_000] {
            let mut executor = test_executor::<MonadEvmNetwork>(
                ExecutorBuilder::default().gas_limit(limit),
                NetworkConfigs::with_monad(),
            );
            for (code, stop, gas_used) in [
                (bytes!("00"), InstrStop::Stop, 21_000),
                (bytes!("5f5ffd"), InstrStop::Revert, 21_004),
                (bytes!("fe"), InstrStop::InvalidFEOpcode, limit),
            ] {
                executor.set_code(target, Bytecode::new_raw(code)).unwrap();
                let result = executor.call_raw(CALLER, target, Bytes::new(), U256::ZERO).unwrap();
                assert_eq!(result.exit_reason, Some(stop));
                assert_eq!(result.gas_used, gas_used);
                assert_eq!(result.gas_refunded, 0);
            }
        }
    }

    #[test]
    fn simulation_retains_enabled_calldata_floor() {
        let executor =
            eth_executor(ExecutorBuilder::default().spec_id(SpecId::PRAGUE).gas_limit(100_000));
        let result = executor
            .call_raw(CALLER, Address::repeat_byte(0x11), vec![1; 1_000].into(), U256::ZERO)
            .unwrap();
        assert!(!result.reverted);
        assert_eq!(result.gas_used, 61_000);
    }

    /// Returns code that forwards its calldata to `target` `calls` times and bubbles the error of
    /// the last call.
    fn forwarder(target: Address, calls: usize) -> Bytes {
        // Copy calldata to memory.
        let mut code = vec![0x36, 0x5f, 0x5f, 0x37];
        for i in 0..calls {
            if i > 0 {
                code.push(0x50);
            }
            code.extend_from_slice(&[0x5f, 0x5f, 0x36, 0x5f, 0x5f, 0x73]);
            code.extend_from_slice(target.as_slice());
            code.extend_from_slice(&[0x5a, 0xf1]);
        }
        // Stop on success, otherwise revert with the returned data.
        let stop = u8::try_from(code.len() + 10).unwrap();
        code.extend_from_slice(&[
            0x60, stop, 0x57, 0x3d, 0x5f, 0x5f, 0x3e, 0x3d, 0x5f, 0xfd, 0x5b, 0x00,
        ]);
        code.into()
    }

    /// Returns code that makes each of `calls` to the cheatcode address, ignoring their results,
    /// then runs `end`.
    fn vm_script(calls: &[Vec<u8>], end: &[u8]) -> Bytes {
        const CALL_LEN: usize = 37;
        let mut code = Vec::new();
        let mut data_offset = CALL_LEN * calls.len() + end.len();
        for call in calls {
            let len = u8::try_from(call.len()).unwrap();
            // Copy the embedded calldata to memory, call with it and pop the success flag.
            code.extend_from_slice(&[0x60, len, 0x61]);
            code.extend_from_slice(&u16::try_from(data_offset).unwrap().to_be_bytes());
            code.extend_from_slice(&[0x5f, 0x39, 0x5f, 0x5f, 0x60, len, 0x5f, 0x5f, 0x73]);
            code.extend_from_slice(CHEATCODE_ADDRESS.as_slice());
            code.extend_from_slice(&[0x5a, 0xf1, 0x50]);
            data_offset += call.len();
        }
        code.extend_from_slice(end);
        code.extend(calls.iter().flatten());
        code.into()
    }

    fn failure_identity_executor(assertions_revert: bool) -> Executor<EthEvmNetwork> {
        let config = Config { assertions_revert, ..Default::default() };
        let cheats_config =
            Arc::new(CheatsConfig::new(&config, EvmOpts::default(), None, None, false));
        let mut executor = eth_executor(
            ExecutorBuilder::default()
                .inspectors(|stack| stack.cheatcodes(cheats_config))
                .gas_limit(1_000_000),
        );
        executor.inspector_mut().collect_failure_identity(true);
        executor
    }

    #[test]
    fn failure_identity_ignores_only_assertion_values() {
        let mut executor = failure_identity_executor(true);
        let [once, twice] = [0x31, 0x32].map(Address::with_last_byte);
        for (target, calls) in [(once, 1), (twice, 2)] {
            executor
                .set_code(target, Bytecode::new_raw(forwarder(CHEATCODE_ADDRESS, calls)))
                .unwrap();
        }
        let identity = |target, call: Vec<u8>| {
            let result = executor.call_raw(CALLER, target, call.into(), U256::ZERO).unwrap();
            assert!(result.reverted);
            result.failure_identity
        };
        let gt = |left: u64, right: u64| {
            assertGt_0Call { left: U256::from(left), right: U256::from(right) }.abi_encode()
        };
        let eq = |err: &str| {
            assertEq_1Call { left: true, right: false, err: err.to_string() }.abi_encode()
        };

        // The same assertion reporting other values fails the same way.
        let expected = identity(once, gt(0, 1)).unwrap();
        assert_eq!(identity(once, gt(2, 3)), Some(expected));
        // Another assertion from the same site does not.
        let lt = assertLt_0Call { left: U256::ONE, right: U256::ONE }.abi_encode();
        assert_ne!(identity(once, lt).unwrap(), expected);
        // Custom messages are compared in full, even when they look like formatted values.
        assert_ne!(
            identity(once, eq("assertion failed: early")).unwrap(),
            identity(once, eq("assertion failed: intended")).unwrap()
        );
        // Either of two identical failures could have produced the revert data.
        assert_eq!(identity(twice, gt(0, 1)), None);
    }

    #[test]
    fn failure_identity_tracks_non_reverting_assertions() {
        let mut executor = failure_identity_executor(false);
        let [first, second, parent, a] = [0x31, 0x32, 0x33, 0x34].map(Address::with_last_byte);
        let assertion = assertTrue_1Call { condition: false, err: "failed".to_string() };

        // The same assertion from another call site fails another way.
        let identities = [first, second].map(|target| {
            executor.set_code(target, Bytecode::new_raw(forwarder(CHEATCODE_ADDRESS, 1))).unwrap();
            let call = assertion.abi_encode().into();
            let result = executor.call_raw(CALLER, target, call, U256::ZERO).unwrap();
            assert_eq!(result.exit_reason, Some(InstrStop::Stop));
            result.failure_identity.unwrap()
        });
        assert_ne!(identities[0], identities[1]);

        // Call `a` with 2, then 1, and stop.
        let mut code = vec![0x60, 0x02, 0x5b, 0x80, 0x5f, 0x52, 0x5f, 0x5f, 0x60, 0x20, 0x5f, 0x5f];
        code.push(0x73);
        code.extend_from_slice(a.as_slice());
        code.extend_from_slice(&[0x5a, 0xf1, 0x50, 0x60, 0x01, 0x90, 0x03, 0x80, 0x60, 0x02]);
        code.extend_from_slice(&[0x57, 0x00]);
        executor.set_code(parent, Bytecode::new_raw(code.into())).unwrap();
        // Assert when called with storage slot zero, then revert when called with slot one.
        let mut child = vec![0x5f, 0x35, 0x80, 0x5f, 0x54, 0x14, 0x60, 0x16, 0x57, 0x5b, 0x60];
        child.extend_from_slice(&[0x01, 0x54, 0x14, 0x60, 0x12, 0x57, 0x00, 0x5b, 0x5f, 0x5f]);
        child.extend_from_slice(&[0xfd, 0x5b]);
        let mut assert = vm_script(&[assertion.abi_encode()], &[])[..37].to_vec();
        // Point the calldata copy at the end of the child.
        assert[4] = 0x3f;
        child.extend(assert);
        child.extend_from_slice(&[0x60, 0x09, 0x56]);
        assert_eq!([child[0x09], child[0x12], child[0x16]], [0x5b; 3]);
        assert_eq!(child.len(), 0x3f);
        child.extend(assertion.abi_encode());
        executor.set_code(a, Bytecode::new_raw(child.into())).unwrap();
        let identities = [1, 2].map(|reverting| {
            let account = |slot: u64, value: u64| (a, U256::from(slot), U256::from(value));
            for (account, slot, value) in [account(0, 2), account(1, reverting)] {
                executor.backend_mut().insert_account_storage(account, slot, value);
            }
            let result = executor.call_raw(CALLER, parent, Bytes::new(), U256::ZERO).unwrap();
            assert_eq!(result.exit_reason, Some(InstrStop::Stop));
            result.failure_identity.unwrap()
        });
        // The same assertion survives and a later call reverts, or the call that asserted reverts.
        assert_ne!(identities[0], identities[1]);
    }

    #[test]
    fn failure_identity_tells_apart_failure_sites() {
        let mut executor = failure_identity_executor(true);
        let [target, reverts, invalid_jump, out_of_gas] =
            [0x31, 0x32, 0x33, 0x34].map(Address::with_last_byte);
        for (callee, code) in [
            (reverts, &[0x5f, 0x5f, 0xfd][..]),
            (invalid_jump, &[0x5f, 0x56]),
            (out_of_gas, &[0x5b, 0x5f, 0x56]),
        ] {
            executor.set_code(callee, Bytecode::new_raw(Bytes::copy_from_slice(code))).unwrap();
        }
        let mut identity = |code: &[u8], calldata: U256| {
            executor.set_code(target, Bytecode::new_raw(Bytes::copy_from_slice(code))).unwrap();
            let calldata = Bytes::from(calldata.to_be_bytes_vec());
            let result = executor.call_raw(CALLER, target, calldata, U256::ZERO).unwrap();
            assert!(result.reverted);
            result.failure_identity.unwrap()
        };
        let gt = |left: u64, right: u64| {
            assertGt_0Call { left: U256::from(left), right: U256::from(right) }.abi_encode()
        };

        // Two `REVERT`s of the same data in one frame.
        let two_reverts = [0x5f, 0x35, 0x60, 0x08, 0x57, 0x5f, 0x5f, 0xfd, 0x5b, 0x5f, 0x5f, 0xfd];
        assert_ne!(identity(&two_reverts, U256::ZERO), identity(&two_reverts, U256::ONE));
        // Two checks that branch to one shared `REVERT`, as optimized code does.
        let mut shared = vec![0x5f, 0x35, 0x80, 0x60, 0x01, 0x14, 0x60, 0x10, 0x57, 0x60, 0x02];
        shared.extend_from_slice(&[0x14, 0x60, 0x10, 0x57, 0x00, 0x5b, 0x5f, 0x5f, 0xfd]);
        assert_eq!(shared[0x10], 0x5b);
        assert_ne!(identity(&shared, U256::ONE), identity(&shared, U256::from(2)));

        // The same `CALL` reaching contracts that halt for different reasons, then reverting.
        let forward = [0x5f, 0x5f, 0x5f, 0x5f, 0x5f, 0x5f, 0x35, 0x5a, 0xf1, 0x5f, 0x5f, 0xfd];
        let [invalid_jump, out_of_gas] =
            [invalid_jump, out_of_gas].map(|callee| U256::from_be_slice(callee.as_slice()));
        assert_ne!(identity(&forward, invalid_jump), identity(&forward, out_of_gas));

        // Two invalid `JUMP`s, which halt with the same reason and data.
        let jumps = [0x5f, 0x35, 0x60, 0x07, 0x57, 0x5f, 0x56, 0x5b, 0x5f, 0x56];
        assert_ne!(identity(&jumps, U256::ZERO), identity(&jumps, U256::ONE));

        // Initcode reverting at either of two sites, whose failure the creator then replaces.
        let create = [0x36, 0x5f, 0x5f, 0x37, 0x36, 0x5f, 0x5f, 0xf0, 0x50, 0x5f, 0x5f, 0xfd];
        let [first, second] = [&[0x5f, 0x5f, 0xfd][..], &[0x60, 0x01, 0x50, 0x5f, 0x5f, 0xfd]]
            .map(|initcode| U256::from_be_bytes(B256::right_padding_from(initcode).0));
        assert_ne!(identity(&create, first), identity(&create, second));
        // Constructor arguments past the executed code are ignored.
        let args = U256::from_be_bytes(B256::right_padding_from(&[0x5f, 0x5f, 0xfd, 0x01]).0);
        assert_eq!(identity(&create, first), identity(&create, args));
        // Even when they change the `CREATE2` address.
        let create2 =
            [0x36, 0x5f, 0x5f, 0x37, 0x5f, 0x36, 0x5f, 0x5f, 0xf5, 0x50, 0x5f, 0x5f, 0xfd];
        assert_eq!(identity(&create2, first), identity(&create2, args));

        // The same contract reverting from two calls, whose failure the caller then replaces.
        let mut caught = vec![0x5f, 0x35, 0x60, 0x25, 0x57];
        for jump in [true, false] {
            caught.extend_from_slice(&[0x5f, 0x5f, 0x5f, 0x5f, 0x5f, 0x73]);
            caught.extend_from_slice(reverts.as_slice());
            caught.extend_from_slice(&[0x5a, 0xf1, 0x50]);
            if jump {
                caught.extend_from_slice(&[0x60, 0x43, 0x56, 0x5b]);
            }
        }
        caught.extend_from_slice(&[0x5b, 0x5f, 0x5f, 0xfd]);
        assert_eq!([caught[0x25], caught[0x43]], [0x5b, 0x5b]);
        assert_ne!(identity(&caught, U256::ZERO), identity(&caught, U256::ONE));

        // An internal function asserting for two callers, told apart by their return labels. It
        // copies the asserting calldata at the end of the code to memory, calls the cheatcode
        // address with it and reverts with its error.
        let mut wrapper = vec![0x5f, 0x35, 0x60, 0x0c, 0x57];
        wrapper.extend_from_slice(&[0x60, 0x0a, 0x60, 0x14, 0x56, 0x5b, 0x00]);
        wrapper.extend_from_slice(&[0x5b, 0x60, 0x12, 0x60, 0x14, 0x56, 0x5b, 0x00, 0x5b]);
        wrapper.extend_from_slice(&[0x60, 0x44, 0x60, 0x3f, 0x5f, 0x39, 0x5f, 0x5f, 0x60, 0x44]);
        wrapper.extend_from_slice(&[0x5f, 0x5f, 0x73]);
        wrapper.extend_from_slice(CHEATCODE_ADDRESS.as_slice());
        wrapper.extend_from_slice(&[0x5a, 0xf1, 0x3d, 0x5f, 0x5f, 0x3e, 0x3d, 0x5f, 0xfd]);
        assert_eq!([wrapper[0x0a], wrapper[0x0c], wrapper[0x12], wrapper[0x14]], [0x5b; 4]);
        assert_eq!(wrapper.len(), 0x3f);
        wrapper.extend(gt(0, 1));
        assert_ne!(identity(&wrapper, U256::ZERO), identity(&wrapper, U256::ONE));

        // Rethrowing either of two caught assertions.
        let mut rethrow = Vec::new();
        for (offset, ret) in [(0x00, 0x02), (0x44, 0x03)] {
            // Copy the calldata, then call with it, keeping its error at `ret * 0x100`.
            rethrow.extend_from_slice(&[0x60, 0x44, 0x60, 0x5f + offset, 0x60, offset, 0x39]);
            rethrow.extend_from_slice(&[0x60, 0x64, 0x61, ret, 0x00, 0x60, 0x44, 0x60, offset]);
            rethrow.extend_from_slice(&[0x5f, 0x73]);
            rethrow.extend_from_slice(CHEATCODE_ADDRESS.as_slice());
            rethrow.extend_from_slice(&[0x5a, 0xf1, 0x50]);
        }
        // Revert with the error at `0x200 + calldata * 0x100`.
        rethrow.extend_from_slice(&[0x60, 0x64, 0x5f, 0x35, 0x61, 0x01, 0x00, 0x02]);
        rethrow.extend_from_slice(&[0x61, 0x02, 0x00, 0x01, 0xfd]);
        assert_eq!(rethrow.len(), 0x5f);
        rethrow.extend(gt(0, 1));
        rethrow.extend(gt(2, 3));
        assert_ne!(identity(&rethrow, U256::ZERO), identity(&rethrow, U256::ONE));
    }

    #[test]
    fn failure_identity_needs_a_recorded_origin() {
        let target = Address::with_last_byte(0x31);
        let identity = |executor: &mut Executor<EthEvmNetwork>, calls: &[Vec<u8>]| {
            let code = Bytecode::new_raw(vm_script(calls, &[0x00]));
            executor.set_code(target, code).unwrap();
            let mut result = executor.call_raw(CALLER, target, Bytes::new(), U256::ZERO).unwrap();
            assert!(!executor.is_raw_call_mut_success(target, &mut result));
            result.failure_identity
        };
        let assertion = assertTrue_1Call { condition: false, err: "failed".to_string() };
        let snapshot = snapshotStateCall {}.abi_encode();

        // A restore can make another path look like this one. The first snapshot of a new
        // executor has id zero.
        for restore in [
            revertToStateCall { snapshotId: U256::ZERO }.abi_encode(),
            revertToStateAndDeleteCall { snapshotId: U256::ZERO }.abi_encode(),
        ] {
            let calls = [snapshot.clone(), restore, assertion.abi_encode()];
            assert_eq!(identity(&mut failure_identity_executor(false), &calls), None);
        }
        let mut executor = failure_identity_executor(false);
        assert!(identity(&mut executor, &[snapshot, assertion.abi_encode()]).is_some());

        // A `fail()` is identified by its call site, even after a caught assertion that reverted
        // and so did not fail the call.
        let mut executor = failure_identity_executor(true);
        let fail = storeCall {
            target: CHEATCODE_ADDRESS,
            slot: GLOBAL_FAIL_SLOT.into(),
            value: B256::with_last_byte(1),
        }
        .abi_encode();
        // Catch the assertion, then call `fail()` at either of two sites chosen by the calldata.
        let assertion = assertion.abi_encode();
        let data = 119;
        let block = |call: &[u8], offset: usize| {
            let mut block = vm_script(&[call.to_vec()], &[])[..37].to_vec();
            block[3..5].copy_from_slice(&u16::try_from(offset).unwrap().to_be_bytes());
            block
        };
        let mut code = block(&assertion, data);
        code.extend_from_slice(&[0x5f, 0x35, 0x60, 0x50, 0x57]);
        code.extend(block(&fail, data + assertion.len()));
        code.extend_from_slice(&[0x00, 0x5b]);
        code.extend(block(&fail, data + assertion.len()));
        code.push(0x00);
        assert_eq!((code[0x50], code.len()), (0x5b, data));
        code.extend_from_slice(&assertion);
        code.extend(fail);
        executor.set_code(target, Bytecode::new_raw(code.into())).unwrap();
        executor.inspector_mut().collect_failure_provenance(true);
        let [first, second] = [U256::ZERO, U256::ONE].map(|site| {
            let calldata = site.to_be_bytes_vec().into();
            let mut result = executor.call_raw(CALLER, target, calldata, U256::ZERO).unwrap();
            assert!(!executor.is_raw_call_mut_success(target, &mut result));
            (result.failure_identity.unwrap(), result.failure_provenance.unwrap())
        });
        assert_ne!(first.0, second.0);
        // A replay can check which `fail()` it reached too.
        assert_ne!(first.1, second.1);
        // The caught assertion alone is identified too, as it fails invariant handlers.
        let code = Bytecode::new_raw(vm_script(&[assertion], &[0x00]));
        executor.set_code(target, code).unwrap();
        let result = executor.call_raw(CALLER, target, Bytes::new(), U256::ZERO).unwrap();
        assert!(result.failed_assertion.is_some() && result.failure_identity.is_some());
    }

    #[test]
    fn failure_provenance_tells_apart_equal_raw_failures() {
        let mut executor = failure_identity_executor(false);
        let [
            check,
            forward,
            first,
            second,
            halt,
            wrapper,
            other_wrapper,
            callee,
            sites,
            branch,
            checks,
        ] = [0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x3b]
            .map(Address::with_last_byte);
        // Jump to the calldata and revert empty at pc 6 from 3, or at pc 10 from 7.
        let code =
            Bytes::from_static(&[0x5f, 0x35, 0x56, 0x5b, 0x5f, 0x5f, 0xfd, 0x5b, 0x5f, 0x5f, 0xfd]);
        executor.set_code(check, Bytecode::new_raw(code)).unwrap();
        executor.set_code(forward, Bytecode::new_raw(forwarder(check, 1))).unwrap();
        // Jump to the calldata, call a reverting callee from pc 0x1f from 3, or from pc 0x3f from
        // 0x23, at equal cost, then revert empty at a shared pc.
        executor
            .set_code(callee, Bytecode::new_raw(Bytes::from_static(&[0x5f, 0x5f, 0xfd])))
            .unwrap();
        let mut code = vec![0x5f, 0x35, 0x56];
        for _ in 0..2 {
            code.extend_from_slice(&[0x5b, 0x5f, 0x5f, 0x5f, 0x5f, 0x5f, 0x73]);
            code.extend_from_slice(callee.as_slice());
            code.extend_from_slice(&[0x5a, 0xf1, 0x60, 0x43, 0x56]);
        }
        code.extend_from_slice(&[0x5b, 0x5f, 0x5f, 0xfd]);
        executor.set_code(sites, Bytecode::new_raw(code.into())).unwrap();
        // Jump to the calldata and branch from pc 8 from 3, or from pc 0xf from 0xa, to a shared
        // block that calls a contract that branches and returns, then reverts empty.
        let code = Bytes::from_static(&[0x60, 0x01, 0x60, 0x05, 0x57, 0x5b, 0x00]);
        executor.set_code(branch, Bytecode::new_raw(code)).unwrap();
        let mut code = vec![0x5f, 0x35, 0x56];
        for _ in 0..2 {
            code.extend_from_slice(&[0x5b, 0x60, 0x01, 0x60, 0x11, 0x57, 0x00]);
        }
        code.extend_from_slice(&[0x5b, 0x5f, 0x5f, 0x5f, 0x5f, 0x5f, 0x73]);
        code.extend_from_slice(branch.as_slice());
        code.extend_from_slice(&[0x5a, 0xf1, 0x5f, 0x5f, 0xfd]);
        executor.set_code(checks, Bytecode::new_raw(code.into())).unwrap();
        // Two instances of a contract failing an assertion that does not revert.
        for target in [first, second] {
            executor.set_code(target, Bytecode::new_raw(forwarder(CHEATCODE_ADDRESS, 1))).unwrap();
        }
        // Two wrappers making the same assertion through the first contract.
        for target in [wrapper, other_wrapper] {
            executor.set_code(target, Bytecode::new_raw(forwarder(first, 1))).unwrap();
        }
        let assertion =
            assertTrue_1Call { condition: false, err: "failed".to_string() }.abi_encode();
        let runs = [
            (forward, U256::from(3).to_be_bytes_vec()),
            (forward, U256::from(7).to_be_bytes_vec()),
            (sites, U256::from(0x03).to_be_bytes_vec()),
            (sites, U256::from(0x23).to_be_bytes_vec()),
            (checks, U256::from(0x03).to_be_bytes_vec()),
            (checks, U256::from(0x0a).to_be_bytes_vec()),
            (first, assertion.clone()),
            (second, assertion.clone()),
            (wrapper, assertion.clone()),
            (other_wrapper, assertion),
        ];
        let raw_failures = |executor: &mut Executor<EthEvmNetwork>| {
            runs.clone().map(|(target, calldata)| {
                let result =
                    executor.call_raw(CALLER, target, calldata.into(), U256::ZERO).unwrap();
                result.raw_failure()
            })
        };

        // Without provenance, a replay cannot be checked.
        assert!(raw_failures(&mut executor).iter().all(Option::is_none));

        executor.inspector_mut().collect_failure_provenance(true);
        let anchors = raw_failures(&mut executor).map(Option::unwrap);
        let exits = anchors.each_ref().map(|failure| failure.exit_reason.unwrap());
        assert_eq!(
            exits,
            [
                InstrStop::Revert,
                InstrStop::Revert,
                InstrStop::Revert,
                InstrStop::Revert,
                InstrStop::Revert,
                InstrStop::Revert,
                InstrStop::Stop,
                InstrStop::Stop,
                InstrStop::Stop,
                InstrStop::Stop
            ]
        );
        // Campaigns, which do not record failure identities, record the same provenance as
        // replays that do.
        executor.inspector_mut().collect_failure_identity(false);
        assert_eq!(raw_failures(&mut executor).map(Option::unwrap), anchors);

        // A halt's instruction is not recorded, so replays of a call that halted cannot be
        // checked.
        executor.set_code(halt, Bytecode::new_raw(Bytes::from_static(&[0x5f, 0x56]))).unwrap();
        executor.set_code(forward, Bytecode::new_raw(forwarder(halt, 1))).unwrap();
        let result = executor.call_raw(CALLER, forward, Bytes::new(), U256::ZERO).unwrap();
        assert_eq!(result.exit_reason, Some(InstrStop::Revert));
        assert_eq!(result.raw_failure(), None);

        // Each pair differs only in where it failed.
        for [a, b] in anchors.as_chunks::<2>().0 {
            assert_ne!(a.provenance, b.provenance);
            assert_eq!(
                RawFailure { provenance: B256::ZERO, ..a.clone() },
                RawFailure { provenance: B256::ZERO, ..b.clone() }
            );
        }
    }
}
