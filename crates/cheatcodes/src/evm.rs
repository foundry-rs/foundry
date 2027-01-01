//! Implementations of [`Evm`](spec::Group::Evm) cheatcodes.

use crate::{
    BroadcastableTransaction, Cheatcode, Cheatcodes, CheatcodesCore, CheatcodesExecutor,
    CheatsCtxt, Error, Result,
    Vm::*,
    env::FORGE_CONTEXT,
    inspector::{CreatedAccountsFrameKind, RecordDebugStepInfo},
};
use alloy_consensus::{Transaction as _, Typed2718, transaction::SignerRecoverable};
use alloy_genesis::{Genesis, GenesisAccount};
use alloy_primitives::{
    Address, B256, Bytes, U256, b256, hex, keccak256,
    map::{AddressMap, AddressSet, B256Map, HashMap},
};
use alloy_rlp::decode_exact;
use alloy_sol_types::{SolCall, SolValue};
use evm2::{
    EvmFeatures, SpecId,
    bytecode::Bytecode,
    evm::{AccountHandle, DbResult, State, StorageSlotHandle},
    interpreter::Host,
    registry::HandlerError,
    utils::num_words,
};
use foundry_common::{
    EIP1967_IMPLEMENTATION_SLOT, TransactionMaybeSigned,
    fs::{read_json_file, write_json_file},
    slot_identifier::{
        ENCODING_BYTES, ENCODING_DYN_ARRAY, ENCODING_INPLACE, ENCODING_MAPPING, SlotIdentifier,
        SlotInfo, identify_eip1967_slot,
    },
    tempo::{TIP20_MAX_LOGO_URI_BYTES, Tip20LogoUriValidationError, validate_tip20_logo_uri},
};
use foundry_compilers::artifacts::{Storage, StorageLayout, StorageType};
use foundry_evm_core::{
    backend::{GLOBAL_FAIL_SLOT, RevertStateSnapshotAction, transaction_error},
    constants::{CALLER, CHEATCODE_ADDRESS, HARDHAT_CONSOLE_ADDRESS, TEST_CONTRACT_ADDRESS},
    decode::RevertDecoder,
    eip2935::{
        HISTORY_SERVE_WINDOW, HISTORY_STORAGE_ADDRESS, HISTORY_STORAGE_CODE, forward_fill_start,
        history_storage_slot, history_storage_value, history_window_start,
    },
    evm::{
        EvmEnvFor, EvmFactoryFor, ExecutionPhase, FoundryEvmFactory, FoundryEvmNetwork,
        FoundryExecutionHooks, FoundryTxConversion, PersistentWrite, Replay, TxEnvelopeFor,
        TxPayload, TypesFor, evm_env,
    },
};
use foundry_evm_traces::TraceRequirements;
use itertools::Itertools;
use std::{
    collections::{BTreeMap, btree_map::Entry},
    fmt::Display,
    mem,
    path::{Component, Path},
    str::FromStr,
    sync::Arc,
};
use tempo_precompiles::tip20;

mod record_debug_step;
use foundry_common::fmt::format_token_raw;
use foundry_config::{ExecutionSpec, evm_spec_id_from_str};
use record_debug_step::{convert_call_trace_ctx_to_debug_step, flatten_call_trace};
use serde::{Serialize, Serializer};

mod fork;
pub(crate) mod mapping;
pub(crate) mod mock;
pub(crate) mod prank;

/// JSON-serializable log entry for `getRecordedLogsJson`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LogJson {
    /// The topics of the log, including the signature, if any.
    topics: Vec<String>,
    /// The raw data of the log, hex-encoded with 0x prefix.
    data: String,
    /// The address of the log's emitter.
    emitter: String,
}

struct StateDump<'a>(&'a [(Address, GenesisAccount)]);

impl Serialize for StateDump<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_map(self.0.iter().map(|(address, account)| (address, account)))
    }
}

/// Records storage slots reads and writes.
///
/// Each EVM call clones the cheatcode state, and `vm.record` can stay on for a whole test, so the
/// accesses that earlier calls recorded are shared between clones instead of copied.
#[derive(Clone, Debug, Default)]
pub struct RecordAccess {
    /// Accesses of earlier calls, oldest first, see [`Self::seal`].
    sealed: Vec<Arc<AccessLog>>,
    /// Accesses recorded since.
    live: AccessLog,
}

impl RecordAccess {
    /// Records a read access to a storage slot.
    pub fn record_read(&mut self, target: Address, slot: U256) {
        self.live.reads.entry(target).or_default().push(slot);
        self.live.len += 1;
    }

    /// Records a write access to a storage slot.
    ///
    /// This also records a read internally as `SSTORE` does an implicit `SLOAD`.
    pub fn record_write(&mut self, target: Address, slot: U256) {
        self.record_read(target, slot);
        self.live.writes.entry(target).or_default().push(slot);
    }

    /// Returns the slots of `target` that were read, in order.
    pub fn reads(&self, target: Address) -> Vec<U256> {
        self.logs().filter_map(|log| log.reads.get(&target)).flatten().copied().collect()
    }

    /// Returns the slots of `target` that were written, in order.
    pub fn writes(&self, target: Address) -> Vec<U256> {
        self.logs().filter_map(|log| log.writes.get(&target)).flatten().copied().collect()
    }

    /// Returns the addresses with recorded accesses. A write also records a read.
    pub fn targets(&self) -> AddressSet {
        self.logs().flat_map(|log| log.reads.keys()).copied().collect()
    }

    /// Returns whether no access is recorded.
    pub fn is_empty(&self) -> bool {
        self.logs().all(|log| log.len == 0)
    }

    /// Makes later clones share the accesses recorded so far.
    ///
    /// Logs of similar size are merged, so their number is logarithmic in the number of accesses
    /// and each access is copied a logarithmic number of times.
    pub fn seal(&mut self) {
        if self.live.len == 0 {
            return;
        }
        let mut last = mem::take(&mut self.live);
        while let Some(previous) = self.sealed.pop_if(|log| log.len <= 2 * last.len) {
            let mut merged = Arc::unwrap_or_clone(previous);
            merged.append(last);
            last = merged;
        }
        self.sealed.push(Arc::new(last));
    }

    /// Gives this record its own copies of the logs that its clones share.
    pub fn unshare(&mut self) {
        for log in &mut self.sealed {
            Arc::make_mut(log);
        }
    }

    /// Clears the recorded reads and writes.
    pub fn clear(&mut self) {
        // Also frees memory.
        *self = Default::default();
    }

    /// Iterates over the recorded logs, oldest first.
    fn logs(&self) -> impl Iterator<Item = &AccessLog> {
        self.sealed.iter().map(|log| &**log).chain([&self.live])
    }
}

/// A part of the accesses in a [`RecordAccess`].
#[derive(Clone, Debug, Default)]
struct AccessLog {
    /// Storage slots reads.
    reads: AddressMap<Vec<U256>>,
    /// Storage slots writes.
    writes: AddressMap<Vec<U256>>,
    /// Number of recorded reads.
    len: usize,
}

impl AccessLog {
    /// Appends the accesses of `later`.
    fn append(&mut self, later: Self) {
        for (target, slots) in later.reads {
            self.reads.entry(target).or_default().extend(slots);
        }
        for (target, slots) in later.writes {
            self.writes.entry(target).or_default().extend(slots);
        }
        self.len += later.len;
    }
}

/// Records the `snapshotGas*` cheatcodes.
#[derive(Clone, Debug)]
pub struct GasRecord {
    /// The group name of the gas snapshot.
    pub group: String,
    /// The name of the gas snapshot.
    pub name: String,
    /// The total gas used in the gas snapshot.
    pub gas_used: u64,
    /// Depth at which the gas snapshot was taken.
    pub depth: usize,
}

/// Storage slot diff info.
#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
struct SlotStateDiff {
    /// Initial storage value.
    previous_value: B256,
    /// Current storage value.
    new_value: B256,
    /// Storage layout metadata (variable name, type, offset).
    /// Only present when contract has storage layout output, or for the EIP-1967 proxy slots.
    /// This includes decoded values when available.
    #[serde(skip_serializing_if = "Option::is_none", flatten)]
    slot_info: Option<SlotInfo>,
}

/// Balance diff info.
#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
struct BalanceDiff {
    /// Initial storage value.
    previous_value: U256,
    /// Current storage value.
    new_value: U256,
}

/// Nonce diff info.
#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
struct NonceDiff {
    /// Initial nonce value.
    previous_value: u64,
    /// Current nonce value.
    new_value: u64,
}

/// Account state diff info.
#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
struct AccountStateDiffs {
    /// Address label, if any set.
    label: Option<String>,
    /// Contract identifier from artifact. e.g "src/Counter.sol:Counter"
    contract: Option<String>,
    /// Account balance changes.
    balance_diff: Option<BalanceDiff>,
    /// Account nonce changes.
    nonce_diff: Option<NonceDiff>,
    /// State changes, per slot.
    state_diff: BTreeMap<B256, SlotStateDiff>,
}

impl Display for AccountStateDiffs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> eyre::Result<(), std::fmt::Error> {
        // Print changed account.
        if let Some(label) = &self.label {
            writeln!(f, "label: {label}")?;
        }
        if let Some(contract) = &self.contract {
            writeln!(f, "contract: {contract}")?;
        }
        // Print balance diff if changed.
        if let Some(balance_diff) = &self.balance_diff
            && balance_diff.previous_value != balance_diff.new_value
        {
            writeln!(
                f,
                "- balance diff: {} → {}",
                balance_diff.previous_value, balance_diff.new_value
            )?;
        }
        // Print nonce diff if changed.
        if let Some(nonce_diff) = &self.nonce_diff
            && nonce_diff.previous_value != nonce_diff.new_value
        {
            writeln!(f, "- nonce diff: {} → {}", nonce_diff.previous_value, nonce_diff.new_value)?;
        }
        // Print state diff if any.
        if !&self.state_diff.is_empty() {
            writeln!(f, "- state diff:")?;
            for (slot, slot_changes) in &self.state_diff {
                match &slot_changes.slot_info {
                    Some(slot_info) => {
                        let has_decoded_members = slot_info
                            .members
                            .iter()
                            .flatten()
                            .any(|member| member.decoded.is_some());
                        if let Some(decoded) = &slot_info.decoded
                            && !has_decoded_members
                        {
                            // Have slot info with decoded values - show decoded values
                            writeln!(
                                f,
                                "@ {slot} ({}, {}): {} → {}",
                                slot_info.label,
                                slot_info.slot_type,
                                format_token_raw(&decoded.previous_value),
                                format_token_raw(&decoded.new_value)
                            )?;
                        } else {
                            // Show raw hex values: decoded members may omit unsupported fields.
                            writeln!(
                                f,
                                "@ {slot} ({}, {}): {} → {}",
                                slot_info.label,
                                slot_info.slot_type,
                                slot_changes.previous_value,
                                slot_changes.new_value
                            )?;
                        }
                        for member in slot_info.members.iter().flatten() {
                            let Some(decoded) = &member.decoded else { continue };
                            writeln!(
                                f,
                                "    {} ({}): {} → {}",
                                member.label,
                                member.slot_type,
                                format_token_raw(&decoded.previous_value),
                                format_token_raw(&decoded.new_value)
                            )?;
                        }
                    }
                    None => {
                        // No slot info - show raw hex values
                        writeln!(
                            f,
                            "@ {slot}: {} → {}",
                            slot_changes.previous_value, slot_changes.new_value
                        )?;
                    }
                }
            }
        }

        Ok(())
    }
}

/// Storage writes to one account during a state-diff recording.
#[derive(Default)]
struct StorageWriters {
    /// Chain id and fork id of the first write.
    context: Option<(u64, U256)>,
    /// Whether a later write happened on a different chain or fork.
    mixed_contexts: bool,
    /// Code address whose layout describes the latest write to each slot: the account itself, or
    /// the implementation that wrote through a delegatecall. Unknown when a library's caller
    /// was not recorded.
    slots: B256Map<Option<Address>>,
}

impl StorageWriters {
    /// Records a write to `slot` executed by the code at `writer`.
    fn record(&mut self, context: (u64, U256), slot: B256, writer: Option<Address>) {
        if *self.context.get_or_insert(context) != context {
            self.mixed_contexts = true;
        }
        self.slots.insert(slot, writer);
    }

    /// Returns the chain id and fork id shared by every write, if any.
    fn context(&self) -> Option<(u64, U256)> {
        self.context.filter(|_| !self.mixed_contexts)
    }
}

impl Cheatcode for addrCall {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { privateKey } = self;
        super::crypto::with_private_key_signer(state, privateKey, |wallet| {
            Ok(wallet.address().abi_encode())
        })
    }
}

impl Cheatcode for getNonce_0Call {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { account } = self;
        get_nonce(ccx, account)
    }
}

impl Cheatcode for getNonce_1Call {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { wallet } = self;
        get_nonce(ccx, &wallet.addr)
    }
}

impl Cheatcode for loadCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { target, slot } = *self;

        ccx.evm.state_mut().account(&target)?.warm();
        let (is_cold, mut value) = {
            let mut slot = ccx.evm.state_mut().storage_slot(&target, slot.into()).map_err(|e| {
                fmt_err!("failed to load storage slot: {e}").with_rpc_failure_of(&e)
            })?;
            (slot.warm(), slot.current())
        };

        // An untouched slot of a target with arbitrary storage loads a random value, and one of a
        // target that copies storage loads the source's arbitrary value, or a new one saved to
        // both.
        if is_cold
            && value.is_zero()
            && !ccx.state.is_arbitrary_storage_slot_explicit(target, slot.into())
            && let Some(arbitrary) =
                ccx.state.write_arbitrary_storage_value(ccx.evm.state_mut(), target, slot.into())?
        {
            value = arbitrary;
        }

        Ok(value.abi_encode())
    }
}

impl Cheatcode for loadTransientCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { target, slot } = *self;
        let value = ccx.evm.state_mut().tload(&target, &slot.into());
        Ok(B256::from(value).abi_encode())
    }
}

impl Cheatcode for loadAllocsCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { pathToAllocsJson } = self;

        let path = Path::new(pathToAllocsJson);
        ensure!(path.exists(), "allocs file does not exist: {pathToAllocsJson}");

        // Let's first assume we're reading a file with only the allocs.
        let allocs: BTreeMap<Address, GenesisAccount> = match read_json_file(path) {
            Ok(allocs) => allocs,
            // Let's try and read from a genesis file, and extract allocs.
            Err(_) => read_json_file::<Genesis>(path)?.alloc,
        };

        // Then, load the allocs into the database.
        TypesFor::<FEN>::sync_transaction(ccx.evm);
        let (evm, db) = ccx.evm_db_mut();
        db.load_allocs(&allocs, evm)
            .map_err(|e| fmt_err!("failed to load allocs: {e}").with_rpc_failure_of(&e))?;
        TypesFor::<FEN>::refresh_transaction(ccx.evm);
        Ok(Default::default())
    }
}

impl Cheatcode for cloneAccountCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { source, target } = self;

        ccx.evm.state_mut().account(source)?.warm();
        let slots = ccx.loaded_storage(source);
        let genesis = genesis_account(ccx.evm.state_mut(), source, slots)?;
        TypesFor::<FEN>::sync_transaction(ccx.evm);
        let (evm, db) = ccx.evm_db_mut();
        db.clone_account(&genesis, target, evm)?;
        TypesFor::<FEN>::refresh_transaction(ccx.evm);
        // Cloned account should persist in forked envs.
        ccx.db_mut().add_persistent_account(*target);
        Ok(Default::default())
    }
}

impl Cheatcode for dumpStateCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { pathToStateJson } = self;
        let path = ccx.state.core.config.ensure_path_writable(pathToStateJson)?;

        let fork_id = ccx.active_fork_id();
        let state = ccx.evm.state_mut();
        let created_accounts = ccx.state.created_accounts(fork_id);

        // Do not include system account or empty accounts in the dump.
        let skip = |key: &Address| {
            key == &CHEATCODE_ADDRESS
                || key == &CALLER
                || key == &HARDHAT_CONSOLE_ADDRESS
                || key == &TEST_CONTRACT_ADDRESS
                || key == &ccx.caller
                || key == &ccx.state.core.config.evm_opts.sender
        };

        let mut accounts = ccx.backend.backend().lifecycle().loaded_state(state);
        for (address, slots) in &ccx.state.isolation_loaded {
            accounts.entry(*address).or_default().extend(slots);
        }
        let mut alloc = BTreeMap::new();
        for (address, slots) in accounts {
            if skip(&address)
                || state.account_info_untracked(&address)?.is_none_or(|info| info.is_empty())
            {
                continue;
            }
            alloc.insert(address, genesis_account(state, &address, slots)?);
        }

        let mut ordered_alloc = Vec::with_capacity(alloc.len());
        for address in created_accounts {
            if let Some(account) = alloc.remove(&address) {
                ordered_alloc.push((address, account));
            }
        }
        ordered_alloc.extend(alloc);

        write_json_file(&path, &StateDump(&ordered_alloc))?;
        Ok(Default::default())
    }
}

impl Cheatcode for recordCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self {} = self;
        ccx.state.recording_accesses = true;
        ccx.state.accesses.clear();
        Ok(Default::default())
    }
}

impl Cheatcode for stopRecordCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        ccx.state.recording_accesses = false;
        Ok(Default::default())
    }
}

impl Cheatcode for accessesCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { target } = *self;
        let accesses = &ccx.state.accesses;
        Ok((accesses.reads(target), accesses.writes(target)).abi_encode_params())
    }
}

impl Cheatcode for registerSloadHookCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { target, callback } = *self;
        ccx.state.register_storage_load_hook(target, ccx.caller, callback.0);
        Ok(Default::default())
    }
}

impl Cheatcode for registerSstoreHookCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { target, callback } = *self;
        if ccx.state.has_mapping_storage_store_hooks(target) {
            bail!("cannot register raw SSTORE hook: mapping SSTORE hooks already exist for target");
        }
        ccx.state.register_storage_store_hook(target, ccx.caller, callback.0);
        Ok(Default::default())
    }
}

impl Cheatcode for registerMappingSstoreHookCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { target, rootSlot, callback } = *self;
        if !ccx.state.register_mapping_storage_store_hook(target, rootSlot, ccx.caller, callback.0)
        {
            bail!("cannot register mapping SSTORE hook: raw SSTORE hook already exists for target");
        }
        Ok(Default::default())
    }
}

impl Cheatcode for recordLogsCall {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self {} = self;
        state.recorded_logs = Some(Default::default());
        state.recorded_logs_generation += 1;
        Ok(Default::default())
    }
}

impl Cheatcode for getRecordedLogsCall {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self {} = self;
        state.recorded_logs_generation += 1;
        Ok(state.recorded_logs.replace(Default::default()).unwrap_or_default().abi_encode())
    }
}

impl Cheatcode for getRecordedLogsJsonCall {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self {} = self;
        state.recorded_logs_generation += 1;
        let logs = state.recorded_logs.replace(Default::default()).unwrap_or_default();
        let json_logs: Vec<_> = logs
            .into_iter()
            .map(|log| LogJson {
                topics: log.topics.iter().map(|t| format!("{t}")).collect(),
                data: hex::encode_prefixed(&log.data),
                emitter: format!("{}", log.emitter),
            })
            .collect();
        Ok(serde_json::to_string(&json_logs)?.abi_encode())
    }
}

impl Cheatcode for pauseGasMeteringCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self {} = self;
        ccx.state.gas_metering.paused = true;
        Ok(Default::default())
    }
}

impl Cheatcode for resumeGasMeteringCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self {} = self;
        ccx.state.gas_metering.resume();
        Ok(Default::default())
    }
}

impl Cheatcode for resetGasMeteringCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self {} = self;
        ccx.state.gas_metering.reset();
        Ok(Default::default())
    }
}

impl Cheatcode for lastCallGasCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self {} = self;
        let Some(last_call_gas) = &ccx.state.gas_metering.last_call_gas else {
            bail!("no external call was made yet");
        };
        Ok(last_call_gas.abi_encode())
    }
}

impl Cheatcode for lastFrameGasCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self {} = self;
        let Some(last_frame_gas) = &ccx.state.gas_metering.last_frame_gas else {
            bail!("no external call or create was made yet");
        };
        Ok(last_frame_gas.abi_encode())
    }
}

impl Cheatcode for getChainIdCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self {} = self;
        Ok(U256::from(ccx.chain_id()).abi_encode())
    }
}

impl Cheatcode for chainIdCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { newChainId } = self;
        ensure!(*newChainId <= U256::from(u64::MAX), "chain ID must be less than 2^64");
        let chain_id = newChainId.to();
        // `CHAINID` reads the new chain ID right away; transaction validation uses it from the
        // next transaction on.
        let fork_id = ccx.active_fork_id();
        ccx.state.env_overrides.update(fork_id, |o| o.chain_id = Some(chain_id));
        let mut env = evm_env(ccx.evm);
        env.set_chain_id(chain_id);
        let (evm, db) = ccx.evm_db_mut();
        // A chain ID change is deferred to the next transaction while one is in flight.
        db.set_env(evm, env, ExecutionPhase::InFlight);
        Ok(Default::default())
    }
}

impl Cheatcode for coinbaseCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { newCoinbase } = self;
        ccx.update_block(|block| block.beneficiary = *newCoinbase);
        Ok(Default::default())
    }
}

impl Cheatcode for difficultyCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { newDifficulty } = self;
        ensure!(
            ccx.spec().into() < SpecId::MERGE,
            "`difficulty` is not supported after the Paris hard fork, use `prevrandao` instead; \
             see EIP-4399: https://eips.ethereum.org/EIPS/eip-4399"
        );
        ccx.update_block(|block| block.difficulty = *newDifficulty);
        Ok(Default::default())
    }
}

impl Cheatcode for feeCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { newBasefee } = self;
        ensure!(*newBasefee <= U256::from(u64::MAX), "base fee must be less than 2^64");
        let basefee: u64 = newBasefee.saturating_to();
        // Always record the override so `BASEFEE` reads the cheatcode value
        // even inside the synthetic isolation transaction (which zeroes
        // `block.basefee` for fee-accounting). See `EnvOverrides`.
        let fork_id = ccx.active_fork_id();
        ccx.state.env_overrides.update(fork_id, |o| o.basefee = Some(basefee));
        // Outside isolation, also mutate the real env to preserve the
        // historical behavior other code paths rely on.
        if !ccx.state.in_isolation_context {
            ccx.update_block(|block| block.basefee = U256::from(basefee));
        }
        Ok(Default::default())
    }
}

impl Cheatcode for prevrandao_0Call {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { newPrevrandao } = self;
        set_prevrandao(ccx, (*newPrevrandao).into())
    }
}

impl Cheatcode for prevrandao_1Call {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { newPrevrandao } = self;
        set_prevrandao(ccx, *newPrevrandao)
    }
}

impl Cheatcode for blobhashesCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { hashes } = self;
        ensure!(
            ccx.spec().into() >= SpecId::CANCUN,
            "`blobhashes` is not supported before the Cancun hard fork; \
             see EIP-4844: https://eips.ethereum.org/EIPS/eip-4844"
        );
        // The transaction environment is fixed for the running transaction, so `BLOBHASH` reads
        // the cheatcode value through an override. See `EnvOverrides`.
        let fork_id = ccx.active_fork_id();
        ccx.state.env_overrides.update(fork_id, |o| o.blob_hashes = Some(hashes.clone()));
        Ok(Default::default())
    }
}

impl Cheatcode for getBlobhashesCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self {} = self;
        ensure!(
            ccx.spec().into() >= SpecId::CANCUN,
            "`getBlobhashes` is not supported before the Cancun hard fork; \
             see EIP-4844: https://eips.ethereum.org/EIPS/eip-4844"
        );
        let fork_id = ccx.active_fork_id();
        let hashes = ccx
            .state
            .env_overrides
            .get(fork_id)
            .and_then(|o| o.blob_hashes.clone())
            .unwrap_or_else(|| ccx.tx_blob_hashes());
        Ok(hashes.abi_encode())
    }
}

impl Cheatcode for rollCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { newHeight } = self;
        let current_height = ccx.block_number();
        if ccx.spec().into() >= SpecId::PRAGUE
            && *newHeight > current_height
            && has_eip2935_history(ccx.evm.state_mut())?
        {
            let mut block_number = forward_fill_start(current_height, *newHeight);
            while block_number < *newHeight {
                let block_hash = Host::block_hash(ccx.evm, &block_number).unwrap_or_default();
                write_eip2935_blockhash(ccx.evm.state_mut(), block_number, block_hash)?;
                block_number += U256::ONE;
            }
        }
        ccx.update_block(|block| block.number = *newHeight);
        Ok(Default::default())
    }
}

impl Cheatcode for getBlockNumberCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self {} = self;
        Ok(ccx.block_number().abi_encode())
    }
}

impl Cheatcode for rollSlotCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        ensure!(
            ccx.spec().into() >= SpecId::AMSTERDAM,
            "`rollSlot` is not supported before the Amsterdam hard fork; \
             see EIP-7843: https://eips.ethereum.org/EIPS/eip-7843"
        );
        ccx.update_block(|block| block.slot_num = U256::from(self.newSlotNumber));
        Ok(Default::default())
    }
}

impl Cheatcode for getSlotNumberCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        ensure!(
            ccx.spec().into() >= SpecId::AMSTERDAM,
            "`getSlotNumber` is not supported before the Amsterdam hard fork; \
             see EIP-7843: https://eips.ethereum.org/EIPS/eip-7843"
        );
        Ok(ccx.slot_num().abi_encode())
    }
}

impl Cheatcode for txGasPriceCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { newGasPrice } = self;
        ensure!(*newGasPrice <= U256::from(u64::MAX), "gas price must be less than 2^64");
        let gas_price: u128 = newGasPrice.saturating_to();
        // The transaction environment is fixed for the running transaction, so `GASPRICE` reads
        // the cheatcode value through an override; fee accounting keeps the transaction's gas
        // price. See `EnvOverrides`.
        let fork_id = ccx.active_fork_id();
        ccx.state.env_overrides.update(fork_id, |o| o.gas_price = Some(gas_price));
        Ok(Default::default())
    }
}

impl Cheatcode for nextCallGasPriceCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { newGasPrice } = self;
        ensure!(*newGasPrice <= U256::from(u64::MAX), "gas price must be less than 2^64");
        // The call sets the gas price that a configured `gas_price` sets, as invariant campaigns
        // do for their fuzzed gas prices, so `vm.txGasPrice` overrides still take precedence.
        ccx.state.set_next_call_gas_price(ccx.depth(), newGasPrice.saturating_to());
        Ok(Default::default())
    }
}

impl Cheatcode for warpCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { newTimestamp } = self;
        ccx.update_block(|block| block.timestamp = *newTimestamp);
        Ok(Default::default())
    }
}

impl Cheatcode for getBlockTimestampCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self {} = self;
        Ok(ccx.timestamp().abi_encode())
    }
}

impl Cheatcode for blobBaseFeeCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { newBlobBaseFee } = self;
        ensure!(
            ccx.spec().into() >= SpecId::CANCUN,
            "`blobBaseFee` is not supported before the Cancun hard fork; \
             see EIP-4844: https://eips.ethereum.org/EIPS/eip-4844"
        );

        ensure!(*newBlobBaseFee <= U256::from(u128::MAX), "blob base fee must be less than 2^128");
        ccx.update_block(|block| block.blob_basefee = *newBlobBaseFee);
        Ok(Default::default())
    }
}

impl Cheatcode for getBlobBaseFeeCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self {} = self;
        Ok(ccx.evm.block().blob_basefee.abi_encode())
    }
}

impl Cheatcode for dealCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { account: address, newBalance: new_balance } = *self;
        TypesFor::<FEN>::sync_transaction(ccx.evm);
        let old_balance = {
            let mut account = ccx.evm.state_mut().account(&address)?;
            let old_balance = account.balance();
            account.warm();
            account.set_balance(new_balance);
            old_balance
        };
        if !new_balance.is_zero()
            && let Some((message, once)) = &ccx.state.core.config.evm_opts.deal_warning
        {
            once.call_once(|| {
                let _ = sh_warn!("{message}");
            });
        }
        // The balance survives reverts of the enclosing calls.
        let write =
            PersistentWrite::balance(address, old_balance, new_balance).with_replay(Replay::Set);
        ccx.state.record_persistent(ccx.caller_depth(), ccx.evm.state(), [write]);
        TypesFor::<FEN>::refresh_transaction(ccx.evm);
        Ok(Default::default())
    }
}

impl Cheatcode for etchCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { target, newRuntimeBytecode } = self;
        ccx.ensure_etchable(target)?;
        let bytecode = Bytecode::new_raw_checked(newRuntimeBytecode.clone())
            .map_err(|e| fmt_err!("failed to create bytecode: {e}"))?;
        let is_forked = ccx.is_forked_mode();
        let features = ccx.evm.version().features;
        let state = ccx.evm.state_mut();
        // Clear synthetic history only in local mode. On forks, preserve storage as for other
        // etched accounts; clearing the ring can require one synchronous RPC read per uncached
        // slot.
        if *target == HISTORY_STORAGE_ADDRESS
            && !is_forked
            && bytecode.hash_slow() != keccak256(&HISTORY_STORAGE_CODE)
            && has_eip2935_history(state)?
        {
            clear_eip2935_history_storage(state, features)?;
        }
        let mut account = state.account(target)?;
        account.warm();
        account.set_code_slow(bytecode);
        Ok(Default::default())
    }
}

impl Cheatcode for resetNonceCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { account: address } = *self;
        let mut account = ccx.evm.state_mut().account(&address)?;
        // Per EIP-161, contract nonces start at 1. EOAs, including EIP-7702 delegated ones, start
        // at 0.
        let is_eoa = account.is_empty_code_hash()
            || account.code_hash().is_zero()
            || account.load_code()?.is_eip7702();
        drop(account);
        let nonce = if is_eoa { 0 } else { 1 };
        debug!(target: "cheatcodes", nonce, "reset");
        set_persistent_nonce(ccx, address, nonce)
    }
}

impl Cheatcode for setNonceCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { account, newNonce } = *self;
        // nonce must increment only
        let current = ccx.evm.state_mut().account(&account)?.nonce();
        ensure!(
            newNonce >= current,
            "new nonce ({newNonce}) must be strictly equal to or higher than the \
             account's current nonce ({current})"
        );
        set_persistent_nonce(ccx, account, newNonce)
    }
}

impl Cheatcode for setNonceUnsafeCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { account, newNonce } = *self;
        set_persistent_nonce(ccx, account, newNonce)
    }
}

impl Cheatcode for storeCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { target, slot, value } = *self;
        ccx.ensure_not_precompile(&target)?;
        let state = ccx.evm.state_mut();
        touch_account(state, target)?;
        warm_storage_slot(state, &target, slot.into())
            .map_err(|e| fmt_err!("failed to store storage slot: {e}").with_rpc_failure_of(&e))?
            .set(value.into());
        ccx.state.mark_arbitrary_storage_slot_explicit(target, slot.into());
        // A `fail()` fails the call where it is made, like an assertion.
        if target == CHEATCODE_ADDRESS && slot == B256::from(GLOBAL_FAIL_SLOT) && !value.is_zero() {
            if let Some(trace) = &mut ccx.state.failure_trace {
                trace.record_assertion(Self::SELECTOR, "", None);
            }
            if let Some(provenance) = &mut ccx.state.failure_provenance {
                provenance.pending_assertion = Some(keccak256(Self::SELECTOR));
            }
        }
        Ok(Default::default())
    }
}

impl Cheatcode for storeTransientCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { target, slot, value } = *self;
        ccx.ensure_not_precompile(&target)?;
        ccx.evm.state_mut().tstore(&target, &slot.into(), &value.into());
        Ok(Default::default())
    }
}

impl Cheatcode for setTip20LogoURICall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { token, newLogoURI } = self;
        set_tip20_logo_uri(ccx, token, newLogoURI)
    }
}

impl Cheatcode for setLogoURICall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { token, newLogoURI } = self;
        set_tip20_logo_uri(ccx, token, newLogoURI)
    }
}

impl Cheatcode for coolCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { target } = self;
        let slots = ccx.db().lifecycle().loaded_storage(ccx.evm.state(), target);
        // Precompiles and the addresses the transaction warmed for its coinbase, access list and
        // chain stay warm. The rest of the transaction-base
        // warmth, such as the recipient, is cooled.
        let keep = ccx.is_precompile(target) || ccx.state.tx_warm_addresses.contains(target);
        if !keep {
            let (evm, db) = ccx.evm_db_mut();
            db.remove_prewarm(evm.state_mut(), target);
        }
        let state = ccx.evm.state_mut();
        state.set_account_warm(target, false);
        for slot in slots {
            state.set_storage_warm(target, slot, false);
        }
        Ok(Default::default())
    }
}

impl Cheatcode for accessListCall {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self { access } = self;
        let access_list = access
            .iter()
            .map(|item| alloy_rpc_types::AccessListItem {
                address: item.target,
                storage_keys: item.storageKeys.clone(),
            })
            .collect_vec();
        state.access_list = Some(alloy_rpc_types::AccessList::from(access_list));
        Ok(Default::default())
    }
}

impl Cheatcode for noAccessListCall {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self {} = self;
        // Set to empty option in order to override previous applied access list.
        if state.access_list.is_some() {
            state.access_list = Some(alloy_rpc_types::AccessList::default());
        }
        Ok(Default::default())
    }
}

impl Cheatcode for warmSlotCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { target, slot } = *self;
        ccx.evm.state_mut().set_storage_warm(&target, slot.into(), true);
        Ok(Default::default())
    }
}

impl Cheatcode for coolSlotCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { target, slot } = *self;
        ccx.evm.state_mut().set_storage_warm(&target, slot.into(), false);
        Ok(Default::default())
    }
}

impl Cheatcode for isIsolateModeCall {
    fn apply_context(&self, state: &mut CheatcodesCore) -> Result {
        let Self {} = self;
        Ok(state.config.isolate.abi_encode())
    }
}

impl Cheatcode for readCallersCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self {} = self;
        read_callers(ccx.state, &ccx.tx_caller(), ccx.depth())
    }
}

impl Cheatcode for snapshotValue_0Call {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { name, value } = self;
        inner_value_snapshot(ccx, None, name, value.to_string())
    }
}

impl Cheatcode for snapshotValue_1Call {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { group, name, value } = self;
        inner_value_snapshot(ccx, Some(group), name, value.to_string())
    }
}

impl Cheatcode for snapshotGasLastCall_0Call {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { name } = self;
        inner_last_gas_snapshot(ccx, None, name, false)
    }
}

impl Cheatcode for snapshotGasLastCall_1Call {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { name, group } = self;
        inner_last_gas_snapshot(ccx, Some(group), name, false)
    }
}

impl Cheatcode for snapshotGasLastFrame_0Call {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { name } = self;
        inner_last_gas_snapshot(ccx, None, name, true)
    }
}

impl Cheatcode for snapshotGasLastFrame_1Call {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { name, group } = self;
        inner_last_gas_snapshot(ccx, Some(group), name, true)
    }
}

impl Cheatcode for startSnapshotGas_0Call {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { name } = self;
        inner_start_gas_snapshot(ccx, None, name)
    }
}

impl Cheatcode for startSnapshotGas_1Call {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { group, name } = self;
        inner_start_gas_snapshot(ccx, Some(group), name)
    }
}

impl Cheatcode for stopSnapshotGas_0Call {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self {} = self;
        inner_stop_gas_snapshot(ccx, None, None)
    }
}

impl Cheatcode for stopSnapshotGas_1Call {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { name } = self;
        inner_stop_gas_snapshot(ccx, None, Some(name))
    }
}

impl Cheatcode for stopSnapshotGas_2Call {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { group, name } = self;
        inner_stop_gas_snapshot(ccx, Some(group), Some(name))
    }
}

// Deprecated in favor of `snapshotStateCall`
impl Cheatcode for snapshotCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self {} = self;
        inner_snapshot_state(ccx)
    }
}

impl Cheatcode for snapshotStateCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self {} = self;
        inner_snapshot_state(ccx)
    }
}

// Deprecated in favor of `revertToStateCall`
impl Cheatcode for revertToCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { snapshotId } = self;
        inner_revert_to_state(ccx, *snapshotId, false)
    }
}

impl Cheatcode for revertToStateCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { snapshotId } = self;
        inner_revert_to_state(ccx, *snapshotId, false)
    }
}

// Deprecated in favor of `revertToStateAndDeleteCall`
impl Cheatcode for revertToAndDeleteCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { snapshotId } = self;
        inner_revert_to_state(ccx, *snapshotId, true)
    }
}

impl Cheatcode for revertToStateAndDeleteCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { snapshotId } = self;
        inner_revert_to_state(ccx, *snapshotId, true)
    }
}

// Deprecated in favor of `deleteStateSnapshotCall`
impl Cheatcode for deleteSnapshotCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { snapshotId } = self;
        inner_delete_state_snapshot(ccx, *snapshotId)
    }
}

impl Cheatcode for deleteStateSnapshotCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { snapshotId } = self;
        inner_delete_state_snapshot(ccx, *snapshotId)
    }
}

// Deprecated in favor of `deleteStateSnapshotsCall`
impl Cheatcode for deleteSnapshotsCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self {} = self;
        inner_delete_state_snapshots(ccx)
    }
}

impl Cheatcode for deleteStateSnapshotsCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self {} = self;
        inner_delete_state_snapshots(ccx)
    }
}

impl Cheatcode for startStateDiffRecordingCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self {} = self;
        ccx.state.start_state_diff_recording();
        // Enable mapping recording to track mapping slot accesses
        ccx.state.core.mapping_slots.get_or_insert_default();
        Ok(Default::default())
    }
}

impl Cheatcode for stopAndReturnStateDiffCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self {} = self;
        get_state_diff(ccx.state)
    }
}

impl Cheatcode for getStateDiffCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let diffs = get_recorded_state_diffs(ccx)
            .into_iter()
            .map(|(address, state_diffs)| format!("{address}\n{state_diffs}\n"))
            .collect::<String>();
        Ok(diffs.abi_encode())
    }
}

impl Cheatcode for getStateDiffJsonCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let state_diffs = get_recorded_state_diffs(ccx);
        Ok(serde_json::to_string(&state_diffs)?.abi_encode())
    }
}

impl Cheatcode for getStorageSlotsCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { target, variableName } = self;

        let storage_layout = contract_storage_layout(ccx, *target)?;
        let (storage, storage_type) = find_storage_variable(&storage_layout, variableName)?;

        if matches!(storage_type.encoding.as_str(), ENCODING_MAPPING | ENCODING_DYN_ARRAY) {
            bail!("cannot get storage slots for variables with mapping or dynamic array types");
        }

        let slot = U256::from_str(&storage.slot).map_err(|_| {
            fmt_err!("invalid slot {} format for variable {variableName}", storage.slot)
        })?;

        // Always push the base slot
        let mut slots = vec![slot];

        if storage_type.encoding == ENCODING_INPLACE {
            // For inplace encoding, calculate the number of slots needed
            let num_bytes = U256::from_str(&storage_type.number_of_bytes).map_err(|_| {
                fmt_err!(
                    "invalid number_of_bytes {} for variable {variableName}",
                    storage_type.number_of_bytes
                )
            })?;
            let num_slots = num_bytes.div_ceil(U256::from(32));
            let num_slots = usize::try_from(num_slots).map_err(|_| {
                fmt_err!("number_of_bytes {} exceeds host usize", storage_type.number_of_bytes)
            })?;

            // Start from 1 since base slot is already added
            slots.extend((1..num_slots).map(|i| slot + U256::from(i)));
        }

        // Try to check if it's a long bytes/string (LSB is 1) by reading the current storage value
        if storage_type.encoding == ENCODING_BYTES
            && let Ok(value) =
                warm_storage_slot(ccx.evm.state_mut(), target, slot).map(|s| s.current())
            && is_long_string(value)
        {
            // Calculate data slots for long bytes/string
            let length: U256 = value >> 1;
            let length = usize::try_from(length)
                .map_err(|_| fmt_err!("long bytes/string length exceeds host usize"))?;
            let data_start = solidity_dynamic_data_slot(slot);

            slots.extend((0..num_words(length)).map(|i| data_start + U256::from(i)));
        }

        Ok(slots.abi_encode())
    }
}

impl Cheatcode for getStorageSlotCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { target, variableName } = self;

        let storage_layout = contract_storage_layout(ccx, *target)?;
        let (storage, storage_type) = find_storage_variable(&storage_layout, variableName)?;

        let slot = U256::from_str(&storage.slot).map_err(|_| {
            fmt_err!("invalid slot {} format for variable {variableName}", storage.slot)
        })?;
        let offset = U256::try_from(storage.offset).map_err(|_| {
            fmt_err!("invalid offset {} for variable {variableName}", storage.offset)
        })?;
        let number_of_bytes = U256::from_str(&storage_type.number_of_bytes).map_err(|_| {
            fmt_err!(
                "invalid number_of_bytes {} for variable {variableName}",
                storage_type.number_of_bytes
            )
        })?;

        Ok((slot, offset, number_of_bytes).abi_encode_params())
    }
}

impl Cheatcode for getStorageAccessesCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let storage_accesses = ccx
            .state
            .recorded_account_diffs()
            .flat_map(|account_access| account_access.storageAccesses.iter().cloned())
            .collect::<Vec<_>>();
        Ok(storage_accesses.abi_encode())
    }
}

impl Cheatcode for broadcastRawTransactionCall {
    fn apply_full<FEN: FoundryEvmNetwork>(
        &self,
        ccx: &mut CheatsCtxt<'_, '_, FEN>,
        executor: &mut dyn CheatcodesExecutor<FEN>,
    ) -> Result {
        let tx = decode_exact::<TxEnvelopeFor<FEN>>(&self.data)
            .map_err(|err| fmt_err!("failed to decode RLP-encoded transaction: {err}"))?;

        let sender =
            tx.recover_signer().map_err(|err| fmt_err!("failed to recover signer: {err}"))?;
        let contract_address = if tx.kind().is_create() {
            Some(sender.create(warm_account_nonce(ccx.evm.state_mut(), sender)?))
        } else {
            None
        };

        let evm_tx = TypesFor::<FEN>::evm_tx(tx.clone(), sender, TxPayload::Signed)?;
        let overrides = ccx.state.env_overrides.get(ccx.active_fork_id());
        let chain_id = overrides.and_then(|o| o.chain_id);
        let custom_env = chain_id.is_some()
            || ccx.state.isolation_env.is_some()
            || ccx.spec() != ccx.evm.config_spec_id();
        let env = custom_env.then(|| {
            let mut env = ccx.evm_env();
            // Inside an isolated call, the transaction pays fees as in the transaction the call
            // runs in, with the requested spec's gas schedule and validation rules.
            if let Some(outer) = &ccx.state.isolation_env {
                env.version =
                    EvmFactoryFor::<FEN>::default().env_with_spec(*outer, env.spec).version;
                env.block.basefee = overrides
                    .and_then(|o| o.basefee_override())
                    .map_or(outer.block.basefee, U256::from);
            }
            // The transaction validates with a chain ID `vm.chainId` set in the running one.
            if let Some(chain_id) = chain_id {
                env.set_chain_id(chain_id);
            }
            env
        });
        let previous = enter_tx_warm_addresses(
            ccx.state,
            &env.unwrap_or_else(|| ccx.evm_env()),
            tx.access_list(),
        );
        let result = executor.transact_from_tx(
            ccx.state,
            ccx.backend,
            ccx.evm,
            ccx.depth as u16,
            &evm_tx,
            env,
        );
        ccx.state.tx_warm_addresses = previous;
        let _ = result?;
        ccx.state.state_epoch += 1;

        if ccx.state.broadcast.is_some() {
            ccx.state.broadcastable_transactions.push_back(BroadcastableTransaction {
                rpc: ccx.active_fork_url(),
                transaction: TransactionMaybeSigned::Signed { tx, from: sender },
                contract_address,
            });
        }

        Ok(Default::default())
    }
}

impl Cheatcode for setBlockhashCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { blockNumber, blockHash } = *self;
        ensure!(blockNumber <= U256::from(u64::MAX), "blockNumber must be less than 2^64");
        ensure!(
            blockNumber <= ccx.block_number(),
            "block number must be less than or equal to the current block number"
        );

        let (evm, db) = ccx.evm_db_mut();
        db.set_blockhash(blockNumber, blockHash, evm);
        ccx.state.block_hashes_set = true;
        let current_block = ccx.block_number();
        if ccx.spec().into() >= SpecId::PRAGUE
            && (history_window_start(current_block)..current_block).contains(&blockNumber)
            && has_eip2935_history(ccx.evm.state_mut())?
        {
            write_eip2935_blockhash(ccx.evm.state_mut(), blockNumber, blockHash)?;
        }

        Ok(Default::default())
    }
}

impl Cheatcode for executeTransactionCall {
    fn apply_full<FEN: FoundryEvmNetwork>(
        &self,
        ccx: &mut CheatsCtxt<'_, '_, FEN>,
        executor: &mut dyn CheatcodesExecutor<FEN>,
    ) -> Result {
        match execute_raw_transaction("executeTransaction", &self.rawTx, ccx, executor)? {
            Ok(output) => Ok(output.abi_encode()),
            Err(output) => {
                let mut msg = format!("transaction reverted: {}", hex::encode_prefixed(&output));
                if let Some(decoded) = decode_custom_error(ccx, &output) {
                    msg.push_str(&format!(" ({decoded})"));
                }
                Err(Error::display(msg))
            }
        }
    }
}

impl Cheatcode for tryExecuteTransactionCall {
    fn apply_full<FEN: FoundryEvmNetwork>(
        &self,
        ccx: &mut CheatsCtxt<'_, '_, FEN>,
        executor: &mut dyn CheatcodesExecutor<FEN>,
    ) -> Result {
        Ok(match execute_raw_transaction("tryExecuteTransaction", &self.rawTx, ccx, executor)? {
            Ok(output) => (true, output).abi_encode_params(),
            Err(output) => (false, output).abi_encode_params(),
        })
    }
}

/// Executes an RLP-encoded signed transaction in the running environment.
///
/// Returns the transaction's output on success and its revert data on revert. Malformed
/// transactions, validation failures, and halts are cheatcode errors.
fn execute_raw_transaction<FEN: FoundryEvmNetwork>(
    cheatcode: &str,
    raw_tx: &[u8],
    ccx: &mut CheatsCtxt<'_, '_, FEN>,
    executor: &mut dyn CheatcodesExecutor<FEN>,
) -> Result<std::result::Result<Bytes, Bytes>> {
    // Block in script contexts.
    if FORGE_CONTEXT.get() == Some(&ForgeContext::ScriptGroup) {
        bail!("{cheatcode} is not allowed in forge script");
    }

    // Decode the RLP-encoded signed transaction.
    let tx = decode_exact::<TxEnvelopeFor<FEN>>(raw_tx)
        .map_err(|err| fmt_err!("failed to decode RLP-encoded transaction: {err}"))?;

    ensure!(tx.ty() != 0x79, "EIP-8130 transactions are not supported by vm.{cheatcode}");

    let sender = tx.recover_signer().map_err(|err| fmt_err!("failed to recover signer: {err}"))?;
    let created_address = tx.kind().is_create().then(|| sender.create(tx.nonce()));
    let access_list = tx.access_list().cloned();
    let value = tx.value();
    let tx = TypesFor::<FEN>::evm_tx(tx, sender, TxPayload::Signed)?;

    // Execute in the running environment with realistic validation: no base fee or fee
    // payment, nonce checks, the spec's transaction gas limit cap, and an initcode limit
    // derived from the configured code size limit rather than the unlimited one used for
    // test contracts.
    let mut env = ccx.evm_env();
    env.block.basefee = U256::ZERO;
    env.set_feature(EvmFeatures::FEE_CHARGE, false);
    env.set_feature(EvmFeatures::NONCE_CHECK, true);
    // The transaction pays no fees, so the sender only needs to afford the value.
    env.set_feature(EvmFeatures::BALANCE_CHECK, false);
    env.set_feature(EvmFeatures::BALANCE_TOP_UP, false);
    let balance = ccx
        .evm
        .state_mut()
        .account_info_untracked(&sender)?
        .map_or(U256::ZERO, |account| account.balance);
    if balance < value {
        let err = transaction_error(HandlerError::InsufficientFunds { fee: value, balance });
        bail!("transaction execution failed: {err}");
    }
    // The nested transaction validates with a chain ID `vm.chainId` set in the running one.
    if let Some(chain_id) = ccx.state.env_overrides.chain_id(ccx.active_fork_id()) {
        env.set_chain_id(chain_id);
    }
    let default_version = EvmFactoryFor::<FEN>::default().version(env.spec, env.chain_id());
    env.version.tx_gas_limit_cap = default_version.tx_gas_limit_cap;
    env.version.tx_total_gas_cap = default_version.tx_total_gas_cap;
    env.version.max_initcode_size = match ccx.state.core.config.evm_opts.env.code_size_limit {
        Some(code_size_limit) => code_size_limit.saturating_mul(2),
        None => default_version.max_initcode_size,
    };

    if let Some(address) = created_address {
        let fork_id = ccx.active_fork_id();
        ccx.state.record_created_account(fork_id, address);
    }

    let previous = enter_tx_warm_addresses(ccx.state, &env, access_list.as_ref());
    // The nested transaction's root frame skips the cheatcode hooks, which roll back a failed
    // frame's logs, native value flag, and created accounts, so its frame is tracked here.
    let depth = ccx.depth;
    ccx.state.start_created_accounts_frame(false, CreatedAccountsFrameKind::Transaction, depth);
    let res = executor.nested_transaction(
        ccx.state,
        ccx.backend,
        ccx.evm,
        ccx.depth as u16,
        &tx,
        Some(env),
    );
    ccx.state.tx_warm_addresses = previous;
    let success = res.as_ref().is_ok_and(|res| res.status);
    ccx.state.finish_created_accounts_frame(success, CreatedAccountsFrameKind::Transaction, depth);
    let res = res.map_err(|e| {
        fmt_err!("transaction execution failed: {e}").with_rpc_failure_of(e.as_ref())
    })?;

    if res.status {
        Ok(Ok(res.output))
    } else if res.stop.is_revert() {
        Ok(Err(res.output))
    } else {
        bail!("transaction halted: {:?}", res.stop);
    }
}

/// Decodes revert data as a custom error declared in the project's artifacts.
///
/// Returns `None` for errors that decode without the project's ABIs, such as `Error(string)`,
/// so their messages keep only the raw data.
fn decode_custom_error<FEN: FoundryEvmNetwork>(
    ccx: &CheatsCtxt<'_, '_, FEN>,
    output: &[u8],
) -> Option<String> {
    if <&RevertDecoder>::default().maybe_decode_known(output).is_some() {
        return None;
    }
    let artifacts = ccx.state.core.config.artifact_lookup.as_ref()?;
    RevertDecoder::new().with_abis(artifacts.values().map(|c| &c.abi)).maybe_decode_known(output)
}

impl Cheatcode for startDebugTraceRecordingCall {
    fn apply_full<FEN: FoundryEvmNetwork>(
        &self,
        ccx: &mut CheatsCtxt<'_, '_, FEN>,
        executor: &mut dyn CheatcodesExecutor<FEN>,
    ) -> Result {
        let Some(tracer) = executor.tracing_inspector() else {
            return Err(Error::from("no tracer initiated, consider adding -vvv flag"));
        };

        if ccx.state.record_debug_steps_info.is_some() {
            bail!("debug trace recording was already started");
        }

        let info = RecordDebugStepInfo {
            // track where the recording starts
            start_node_idx: tracer.traces().nodes().last().map_or(0, |n| n.idx),
            // keep the original config to revert back later
            original_tracer_config: *tracer.config(),
        };

        // turn on tracer debug configuration for recording
        *tracer.config_mut() =
            TraceRequirements::none().with_debug(true).into_config().expect("cannot be None");

        ccx.state.record_debug_steps_info = Some(info);
        Ok(Default::default())
    }
}

impl Cheatcode for stopAndReturnDebugTraceRecordingCall {
    fn apply_full<FEN: FoundryEvmNetwork>(
        &self,
        ccx: &mut CheatsCtxt<'_, '_, FEN>,
        executor: &mut dyn CheatcodesExecutor<FEN>,
    ) -> Result {
        let Some(tracer) = executor.tracing_inspector() else {
            return Err(Error::from("no tracer initiated, consider adding -vvv flag"));
        };

        let Some(record_info) = ccx.state.record_debug_steps_info else {
            return Err(Error::from("nothing recorded"));
        };

        // Use the trace nodes to flatten the call trace
        let steps = flatten_call_trace(tracer.traces(), record_info.start_node_idx);

        let debug_steps: Vec<DebugStep> =
            steps.iter().map(|step| convert_call_trace_ctx_to_debug_step(step)).collect();
        // Free up memory by clearing the steps if they are not recorded outside of cheatcode usage.
        if !record_info.original_tracer_config.record_steps {
            tracer.traces_mut().nodes_mut().iter_mut().for_each(|node| {
                node.trace.steps = Vec::new();
                node.logs = Vec::new();
                node.ordering = Vec::new();
            });
        }

        // Revert the tracer config to the one before recording
        tracer.update_config(|_config| record_info.original_tracer_config);

        // Clean up the recording info
        ccx.state.record_debug_steps_info = None;

        Ok(debug_steps.abi_encode())
    }
}

impl Cheatcode for setEvmVersionCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let Self { evm } = self;
        let spec_id = evm_spec_id_from_str(evm)
            .ok_or_else(|| Error::from(format!("invalid evm version {evm}")))?;
        ccx.state.execution_evm_version = Some(spec_id);
        Ok(Default::default())
    }
}

impl Cheatcode for getEvmVersionCall {
    fn apply_stateful<FEN: FoundryEvmNetwork>(&self, ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
        let spec = ccx.spec();
        Ok(spec.evm_version_name().to_lowercase().abi_encode())
    }
}

pub(super) fn get_nonce<FEN: FoundryEvmNetwork>(
    ccx: &mut CheatsCtxt<'_, '_, FEN>,
    address: &Address,
) -> Result {
    Ok(warm_account_nonce(ccx.evm.state_mut(), *address)?.abi_encode())
}

fn set_prevrandao<FEN: FoundryEvmNetwork>(
    ccx: &mut CheatsCtxt<'_, '_, FEN>,
    prevrandao: U256,
) -> Result {
    ensure!(
        ccx.spec().into() >= SpecId::MERGE,
        "`prevrandao` is not supported before the Paris hard fork, use `difficulty` instead; \
         see EIP-4399: https://eips.ethereum.org/EIPS/eip-4399"
    );
    ccx.update_block(|block| block.prevrandao = prevrandao);
    Ok(Default::default())
}

fn inner_snapshot_state<FEN: FoundryEvmNetwork>(ccx: &mut CheatsCtxt<'_, '_, FEN>) -> Result {
    ccx.record_isolation_loaded();
    let (evm, db) = ccx.evm_db_mut();
    let id = db.snapshot_state(evm);
    let fork_id = ccx.active_fork_id();
    ccx.state.env_overrides.save_snapshot(id);
    ccx.state.fork_block_number_override_snapshots.insert(id, ccx.state.fork_block_number_override);
    ccx.state.snapshot_created_accounts(id, fork_id);
    ccx.state.persistent_write_snapshots.insert(id, ccx.state.persistent_writes.len());
    Ok(id.abi_encode())
}

/// Zeroes the restored base fee again inside an isolated call, whose fee accounting runs without
/// one, and keeps the restored value visible to `BASEFEE`.
fn restore_isolation_fee_accounting<FEN: FoundryEvmNetwork>(ccx: &mut CheatsCtxt<'_, '_, FEN>) {
    if !ccx.state.in_isolation_context {
        return;
    }

    let basefee = ccx.basefee();
    if basefee != 0 {
        let fork_id = ccx.active_fork_id();
        ccx.state.env_overrides.update(fork_id, |o| {
            o.implicit_basefee.get_or_insert(basefee);
        });
        ccx.update_block(|block| block.basefee = U256::ZERO);
    }
}

/// Reverts to the state snapshot `snapshot_id`, deleting it if `delete`.
fn inner_revert_to_state<FEN: FoundryEvmNetwork>(
    ccx: &mut CheatsCtxt<'_, '_, FEN>,
    snapshot_id: U256,
    delete: bool,
) -> Result {
    ccx.record_isolation_loaded();
    let fork_id = ccx.active_fork_id();
    let action = if delete {
        RevertStateSnapshotAction::RevertRemove
    } else {
        RevertStateSnapshotAction::RevertKeep
    };
    let capture = ccx.state.snapshot_restores.retains_next();
    let (evm, db) = ccx.evm_db_mut();
    let Some(replaced) =
        db.revert_state(snapshot_id, evm, action, ExecutionPhase::InFlight, capture)
    else {
        return Ok(false.abi_encode());
    };
    let switched = ccx.active_fork_id() != fork_id;
    ccx.state.restore_persistent_writes(snapshot_id, replaced, delete, switched);
    // A restore can make a different path look like the recorded one, so its identity is
    // unknown.
    if let Some(trace) = &mut ccx.state.failure_trace {
        trace.unidentified = true;
    }
    // `RevertKeep` keeps the backend snapshot alive for further reverts, so keep our matching
    // copies too; `RevertRemove` deletes them with it.
    ccx.state.env_overrides.restore_snapshot(snapshot_id, delete);
    let snapshots = &mut ccx.state.fork_block_number_override_snapshots;
    let fork_block_number =
        if delete { snapshots.remove(&snapshot_id) } else { snapshots.get(&snapshot_id).copied() };
    if let Some(fork_block_number) = fork_block_number {
        ccx.state.fork_block_number_override = fork_block_number;
    }
    ccx.state.revert_created_accounts(snapshot_id, delete);
    restore_isolation_fee_accounting(ccx);
    Ok(true.abi_encode())
}

fn inner_delete_state_snapshot<FEN: FoundryEvmNetwork>(
    ccx: &mut CheatsCtxt<'_, '_, FEN>,
    snapshot_id: U256,
) -> Result {
    let result = ccx.db_mut().delete_state_snapshot(snapshot_id);
    ccx.state.env_overrides.delete_snapshot(snapshot_id);
    ccx.state.fork_block_number_override_snapshots.remove(&snapshot_id);
    ccx.state.delete_created_accounts_snapshot(snapshot_id);
    Ok(result.abi_encode())
}

fn inner_delete_state_snapshots<FEN: FoundryEvmNetwork>(
    ccx: &mut CheatsCtxt<'_, '_, FEN>,
) -> Result {
    ccx.db_mut().delete_state_snapshots();
    ccx.state.env_overrides.clear_snapshots();
    ccx.state.fork_block_number_override_snapshots.clear();
    ccx.state.clear_created_accounts_snapshots();
    Ok(Default::default())
}

fn inner_value_snapshot<FEN: FoundryEvmNetwork>(
    ccx: &mut CheatsCtxt<'_, '_, FEN>,
    group: Option<&str>,
    name: &str,
    value: String,
) -> Result {
    let (group, name) = derive_snapshot_name(ccx, group, name)?;

    ccx.state.gas_snapshots.entry(group).or_default().insert(name, value);

    Ok(Default::default())
}

/// Snapshots the gas used by the last call, or by the last call or create frame if `frame`.
fn inner_last_gas_snapshot<FEN: FoundryEvmNetwork>(
    ccx: &mut CheatsCtxt<'_, '_, FEN>,
    group: Option<&str>,
    name: &str,
    frame: bool,
) -> Result {
    let metering = &ccx.state.gas_metering;
    let value = if frame {
        ensure!(metering.last_frame_gas.is_some(), "no external call or create was made yet");
        metering.last_frame_snapshot_gas_used
    } else {
        ensure!(metering.last_call_gas.is_some(), "no external call was made yet");
        metering.last_call_snapshot_gas_used
    };
    inner_value_snapshot(ccx, group, name, value.to_string())?;
    Ok(value.abi_encode())
}

fn inner_start_gas_snapshot<FEN: FoundryEvmNetwork>(
    ccx: &mut CheatsCtxt<'_, '_, FEN>,
    group: Option<&str>,
    name: &str,
) -> Result {
    // Revert if there is an active gas snapshot as we can only have one active snapshot at a time.
    if let Some((group, name)) = &ccx.state.gas_metering.active_gas_snapshot {
        bail!("gas snapshot was already started with group: {group} and name: {name}");
    }

    let (group, name) = derive_snapshot_name(ccx, group, name)?;

    ccx.state.gas_metering.gas_records.push(GasRecord {
        group: group.clone(),
        name: name.clone(),
        gas_used: 0,
        depth: ccx.depth(),
    });

    ccx.state.gas_metering.active_gas_snapshot = Some((group, name));

    ccx.state.gas_metering.start();

    Ok(Default::default())
}

fn inner_stop_gas_snapshot<FEN: FoundryEvmNetwork>(
    ccx: &mut CheatsCtxt<'_, '_, FEN>,
    group: Option<&str>,
    name: Option<&str>,
) -> Result {
    // If group and name are not provided, use the last snapshot group and name.
    let (group, name) = group
        .zip(name)
        .map(|(group, name)| (group.to_owned(), name.to_owned()))
        .or_else(|| ccx.state.gas_metering.active_gas_snapshot.clone())
        .ok_or_else(|| fmt_err!("no active gas snapshot; call `startGasSnapshot` first"))?;

    if let Some(record) = ccx
        .state
        .gas_metering
        .gas_records
        .iter_mut()
        .find(|record| record.group == group && record.name == name)
    {
        // Calculate the gas used since the snapshot was started.
        // We subtract 171 from the gas used to account for gas used by the snapshot itself.
        let value = record.gas_used.saturating_sub(171);

        ccx.state
            .gas_snapshots
            .entry(group.clone())
            .or_default()
            .insert(name.clone(), value.to_string());

        // Stop the gas metering.
        ccx.state.gas_metering.stop();

        // Remove the gas record.
        ccx.state
            .gas_metering
            .gas_records
            .retain(|record| record.group != group && record.name != name);

        // Clear last snapshot cache if we have an exact match.
        if let Some((snapshot_group, snapshot_name)) = &ccx.state.gas_metering.active_gas_snapshot
            && snapshot_group == &group
            && snapshot_name == &name
        {
            ccx.state.gas_metering.active_gas_snapshot = None;
        }

        Ok(value.abi_encode())
    } else {
        bail!("no gas snapshot was started with the name: {name} in group: {group}");
    }
}

// Derives the snapshot group and name from the provided group and name or the running contract.
fn derive_snapshot_name<FEN: FoundryEvmNetwork>(
    ccx: &CheatsCtxt<'_, '_, FEN>,
    group: Option<&str>,
    name: &str,
) -> Result<(String, String)> {
    let group = match group {
        Some(group) => {
            ensure!(
                is_valid_snapshot_group(group),
                "invalid snapshot group name `{group}`: expected a relative path without empty, `.` or `..` components"
            );
            group.to_owned()
        }
        None => ccx
            .state
            .core
            .config
            .running_artifact
            .as_ref()
            .expect("expected running contract")
            .name
            .clone(),
    };
    Ok((group, name.to_owned()))
}

/// Returns whether `group` is a relative path without empty or dot components.
fn is_valid_snapshot_group(group: &str) -> bool {
    // Check the original components because `Path::components` normalizes dots and separators.
    group.split(std::path::is_separator).all(|component| {
        matches!(Path::new(component).components().next(), Some(Component::Normal(name)) if name == component)
    })
}

/// Reads the current caller information and returns the current [CallerMode], `msg.sender` and
/// `tx.origin`.
///
/// Depending on the current caller mode, one of the following results will be returned:
/// - If there is an active prank:
///     - caller_mode will be equal to:
///         - [CallerMode::Prank] if the prank has been set with `vm.prank(..)`.
///         - [CallerMode::RecurrentPrank] if the prank has been set with `vm.startPrank(..)`.
///     - `msg.sender` will be equal to the address set for the prank.
///     - `tx.origin` will be equal to the default sender address unless an alternative one has been
///       set when configuring the prank.
///
/// - If there is an active broadcast:
///     - caller_mode will be equal to:
///         - [CallerMode::Broadcast] if the broadcast has been set with `vm.broadcast(..)`.
///         - [CallerMode::RecurrentBroadcast] if the broadcast has been set with
///           `vm.startBroadcast(..)`.
///     - `msg.sender` and `tx.origin` will be equal to the address provided when setting the
///       broadcast.
///
/// - If no caller modification is active:
///     - caller_mode will be equal to [CallerMode::None],
///     - `msg.sender` and `tx.origin` will be equal to the default sender address.
fn read_callers<FEN: FoundryEvmNetwork>(
    state: &Cheatcodes<FEN>,
    default_sender: &Address,
    call_depth: usize,
) -> Result {
    let mut mode = CallerMode::None;
    let mut new_caller = default_sender;
    let mut new_origin = default_sender;
    if let Some(prank) = state.get_prank(call_depth) {
        mode = if prank.single_call { CallerMode::Prank } else { CallerMode::RecurrentPrank };
        new_caller = &prank.new_caller;
        if let Some(new) = &prank.new_origin {
            new_origin = new;
        }
    } else if let Some(broadcast) = &state.broadcast {
        mode = if broadcast.single_call {
            CallerMode::Broadcast
        } else {
            CallerMode::RecurrentBroadcast
        };
        new_caller = &broadcast.new_origin;
        new_origin = &broadcast.new_origin;
    }

    Ok((mode, new_caller, new_origin).abi_encode_params())
}

/// Ensures the account is loaded, warm and touched, and returns its handle.
pub(super) fn touch_account<'a, 'db>(
    state: &'a mut State<'db>,
    addr: Address,
) -> Result<AccountHandle<'a, 'db>> {
    let mut account = state.account(&addr)?;
    account.touch();
    account.warm();
    Ok(account)
}

/// Loads the account, marks it warm and returns its nonce.
pub(super) fn warm_account_nonce(state: &mut State<'_>, address: Address) -> Result<u64> {
    let mut account = state.account(&address)?;
    account.warm();
    Ok(account.nonce())
}

/// Sets the nonce of `address`, as a write that survives reverts of the enclosing calls.
fn set_persistent_nonce<FEN: FoundryEvmNetwork>(
    ccx: &mut CheatsCtxt<'_, '_, FEN>,
    address: Address,
    nonce: u64,
) -> Result {
    let mut account = touch_account(ccx.evm.state_mut(), address)?;
    let previous = account.nonce();
    account.set_nonce(nonce);
    let write = PersistentWrite::nonce(&account, previous).with_replay(Replay::Set);
    drop(account);
    ccx.state.record_persistent(ccx.caller_depth(), ccx.evm.state(), [write]);
    Ok(Default::default())
}

/// Loads the storage slot and marks it warm, as an `SLOAD` or `SSTORE` of it would.
fn warm_storage_slot<'s, 'db>(
    state: &'s mut State<'db>,
    address: &'s Address,
    key: U256,
) -> DbResult<StorageSlotHandle<'s, 'db>> {
    let mut slot = state.storage_slot(address, key)?;
    slot.warm();
    Ok(slot)
}

/// Returns whether the EIP-2935 history contract is deployed.
fn has_eip2935_history(state: &mut State<'_>) -> Result<bool> {
    Ok(state.account(&HISTORY_STORAGE_ADDRESS)?.code_hash() == keccak256(&HISTORY_STORAGE_CODE))
}

/// Writes `block_hash` to the EIP-2935 history storage without checking that the history contract
/// is deployed.
///
/// Writes do not warm the history account or slot.
fn write_eip2935_blockhash(
    state: &mut State<'_>,
    block_number: U256,
    block_hash: B256,
) -> Result<()> {
    state
        .storage_slot(&HISTORY_STORAGE_ADDRESS, history_storage_slot(block_number))
        .map_err(|e| {
            fmt_err!("failed to store EIP-2935 history slot: {e}").with_rpc_failure_of(&e)
        })?
        .set(history_storage_value(block_hash));
    Ok(())
}

/// Installs the addresses a nested transaction in `env` with `access_list` warms when it starts
/// and that `vm.cool` keeps warm, returning the running transaction's.
fn enter_tx_warm_addresses<FEN: FoundryEvmNetwork>(
    state: &mut Cheatcodes<FEN>,
    env: &EvmEnvFor<FEN>,
    access_list: Option<&alloy_rpc_types::AccessList>,
) -> Vec<Address> {
    std::mem::replace(
        &mut state.tx_warm_addresses,
        foundry_evm_core::utils::tx_warm_addresses(env, access_list),
    )
}

/// Clears the EIP-2935 history ring buffer with journaled writes, so that reverting the enclosing
/// frame restores the previous history storage.
///
/// Warmth is preserved: slots that were cold stay cold. A database error reverts any partial
/// clearing.
fn clear_eip2935_history_storage(state: &mut State<'_>, features: EvmFeatures) -> Result<()> {
    let checkpoint = state.checkpoint();
    for slot in 0..HISTORY_SERVE_WINDOW {
        match state.storage_slot(&HISTORY_STORAGE_ADDRESS, U256::from(slot)) {
            Ok(mut slot) => slot.set(U256::ZERO),
            Err(e) => {
                state.rollback(checkpoint, features);
                return Err(
                    fmt_err!("failed to clear EIP-2935 history slot: {e}").with_rpc_failure_of(&e)
                );
            }
        }
    }
    Ok(())
}

fn set_tip20_logo_uri<FEN: FoundryEvmNetwork>(
    ccx: &mut CheatsCtxt<'_, '_, FEN>,
    token: &Address,
    new_logo_uri: &str,
) -> Result {
    validate_tip20_logo_uri(new_logo_uri).map_err(|err| match err {
        Tip20LogoUriValidationError::LogoURITooLong => fmt_err!("LogoURITooLong"),
        Tip20LogoUriValidationError::InvalidLogoURI => fmt_err!("InvalidLogoURI"),
    })?;
    ccx.ensure_not_precompile(token)?;
    let state = ccx.evm.state_mut();
    touch_account(state, *token)?;
    store_solidity_string(state, *token, tip20::slots::LOGO_URI, new_logo_uri.as_bytes())
}

fn store_solidity_string(
    state: &mut State<'_>,
    target: Address,
    base_slot: U256,
    bytes: &[u8],
) -> Result {
    cleanup_long_string_tail(state, target, base_slot, bytes.len())?;

    if bytes.len() <= 31 {
        warm_storage_slot(state, &target, base_slot)
            .map_err(|e| fmt_err!("failed to store TIP-20 logo URI: {e}").with_rpc_failure_of(&e))?
            .set(encode_short_string(bytes));
        return Ok(Default::default());
    }

    warm_storage_slot(state, &target, base_slot)
        .map_err(|e| {
            fmt_err!("failed to store TIP-20 logo URI length: {e}").with_rpc_failure_of(&e)
        })?
        .set(U256::from(bytes.len() * 2 + 1));

    let slot_start = solidity_dynamic_data_slot(base_slot);
    for (index, chunk) in bytes.chunks(32).enumerate() {
        warm_storage_slot(state, &target, slot_start + U256::from(index))
            .map_err(|e| {
                fmt_err!("failed to store TIP-20 logo URI data: {e}").with_rpc_failure_of(&e)
            })?
            .set(B256::right_padding_from(chunk).into());
    }

    Ok(Default::default())
}

fn cleanup_long_string_tail(
    state: &mut State<'_>,
    target: Address,
    base_slot: U256,
    new_len: usize,
) -> Result<()> {
    let previous = warm_storage_slot(state, &target, base_slot)
        .map_err(|e| {
            fmt_err!("failed to load previous TIP-20 logo URI: {e}").with_rpc_failure_of(&e)
        })?
        .current();
    if !is_long_string(previous) {
        return Ok(());
    }

    let Some(previous_len) = long_string_length(previous) else {
        return Ok(());
    };
    let previous_chunks = num_words(previous_len);
    let new_chunks = if new_len > 31 { num_words(new_len) } else { 0 };
    if previous_chunks <= new_chunks {
        return Ok(());
    }

    let slot_start = solidity_dynamic_data_slot(base_slot);
    for index in new_chunks..previous_chunks {
        warm_storage_slot(state, &target, slot_start + U256::from(index))
            .map_err(|e| {
                fmt_err!("failed to clear previous TIP-20 logo URI data: {e}")
                    .with_rpc_failure_of(&e)
            })?
            .set(U256::ZERO);
    }

    Ok(())
}

fn encode_short_string(bytes: &[u8]) -> U256 {
    let mut storage_bytes = B256::right_padding_from(bytes);
    storage_bytes[31] =
        u8::try_from(bytes.len() * 2).expect("short Solidity string length tag fits in u8");
    storage_bytes.into()
}

fn solidity_dynamic_data_slot(base_slot: U256) -> U256 {
    Into::<U256>::into(keccak256(base_slot.to_be_bytes::<32>()))
}

const fn is_long_string(slot_value: U256) -> bool {
    (slot_value.to_be_bytes::<32>()[31] & 1) != 0
}

fn long_string_length(slot_value: U256) -> Option<usize> {
    let length: U256 = (slot_value - U256::ONE) >> 1;
    usize::try_from(length).ok().filter(|length| *length <= TIP20_MAX_LOGO_URI_BYTES)
}

/// Consumes recorded account accesses and returns them as an abi encoded
/// array of [AccountAccess]. If there are no accounts were
/// recorded as accessed, an abi encoded empty array is returned.
///
/// In the case where `stopAndReturnStateDiff` is called at a lower
/// depth than `startStateDiffRecording`, multiple `Vec<RecordedAccountAccesses>`
/// will be flattened, preserving the order of the accesses.
fn get_state_diff<FEN: FoundryEvmNetwork>(state: &mut Cheatcodes<FEN>) -> Result {
    let mut res = state.take_recorded_account_diffs_prefix();
    res.extend(
        state
            .recorded_account_diffs_stack
            .replace(Default::default())
            .unwrap_or_default()
            .into_iter()
            .flatten(),
    );
    Ok(res.abi_encode())
}

/// Marks a reverted frame's account accesses, including their storage accesses, as reverted.
pub(crate) fn mark_account_accesses_reverted(accesses: &mut [AccountAccess]) {
    for access in accesses {
        access.reverted = true;
        for storage_access in &mut access.storageAccesses {
            storage_access.reverted = true;
        }
    }
}

/// Moves a finished frame's account accesses into the enclosing recorded frame, or back onto the
/// stack when no enclosing frame was recorded, preserving the order of the accesses.
pub(crate) fn merge_recorded_frame(
    stack: &mut Vec<Vec<AccountAccess>>,
    mut accesses: Vec<AccountAccess>,
) {
    if let Some(parent) = stack.last_mut() {
        parent.append(&mut accesses);
    } else {
        stack.push(accesses);
    }
}

/// Appends an AccountAccess that resumes the recording of the current context.
pub(crate) fn append_storage_access(
    last: &mut Vec<AccountAccess>,
    storage_access: crate::Vm::StorageAccess,
    storage_depth: u64,
) {
    // Assert that there's an existing record for the current context.
    if !last.is_empty() && last.first().unwrap().depth < storage_depth {
        // Three cases to consider:
        // 1. If there hasn't been a context switch since the start of this context, then add the
        //    storage access to the current context record.
        // 2. If there's an existing Resume record for this context, then add the storage access to
        //    it. A deeper Resume record belongs to a subcall that already returned.
        // 3. Otherwise, create a new Resume record based on the current context.
        if last.len() == 1 {
            last.first_mut().unwrap().storageAccesses.push(storage_access);
        } else {
            let depth = last.first().unwrap().depth;
            let last_record = last.last_mut().unwrap();
            if matches!(last_record.kind, crate::Vm::AccountAccessKind::Resume)
                && last_record.depth == depth
            {
                last_record.storageAccesses.push(storage_access);
            } else {
                let entry = last.first().unwrap();
                let resume_record = crate::Vm::AccountAccess {
                    chainInfo: entry.chainInfo.clone(),
                    accessor: entry.accessor,
                    account: entry.account,
                    kind: crate::Vm::AccountAccessKind::Resume,
                    initialized: entry.initialized,
                    storageAccesses: vec![storage_access],
                    reverted: entry.reverted,
                    // The remaining fields are defaults
                    oldBalance: U256::ZERO,
                    newBalance: U256::ZERO,
                    oldNonce: 0,
                    newNonce: 0,
                    value: U256::ZERO,
                    data: Bytes::new(),
                    deployedCode: Bytes::new(),
                    depth: entry.depth,
                };
                last.push(resume_record);
            }
        }
    }
}

/// Creates a `GenesisAccount` from the account at `address` and its known storage.
fn genesis_account(
    state: &mut State<'_>,
    address: &Address,
    slots: impl IntoIterator<Item = U256>,
) -> Result<GenesisAccount> {
    let (nonce, balance, code) = {
        let mut account = state.account(address)?;
        (account.nonce(), account.balance(), account.load_code()?)
    };
    let mut storage = BTreeMap::new();
    for slot in slots {
        storage.insert(B256::from(slot), B256::from(state.storage_slot_untracked(address, &slot)?));
    }
    Ok(GenesisAccount {
        nonce: Some(nonce),
        balance,
        code: Some(code.original_bytes()),
        storage: Some(storage),
        ..Default::default()
    })
}

/// Helper function to returns state diffs recorded for each changed account.
fn get_recorded_state_diffs<FEN: FoundryEvmNetwork>(
    ccx: &mut CheatsCtxt<'_, '_, FEN>,
) -> BTreeMap<Address, AccountStateDiffs> {
    let mut state_diffs: BTreeMap<Address, AccountStateDiffs> = BTreeMap::default();
    let current_context = (ccx.chain_id(), ccx.active_fork_id().unwrap_or_default());

    // A delegatecall into a library writes with its caller's layout. Identify libraries from their
    // artifacts in the current context; other code retains its recorded address.
    let delegated_code = ccx
        .state
        .recorded_account_diffs()
        .filter(|access| {
            matches!(access.kind, AccountAccessKind::DelegateCall | AccountAccessKind::CallCode)
                && (access.chainInfo.chainId.to::<u64>(), access.chainInfo.forkId)
                    == current_context
        })
        .map(|access| access.account)
        .collect::<AddressSet>();
    let libraries = delegated_code
        .into_iter()
        .filter(|&address| {
            get_contract_data(ccx, address, false).is_some_and(|(_, data)| data.is_library())
        })
        .collect::<AddressSet>();

    // First, collect all unique addresses we need to look up, and attribute every storage write to
    // the code whose layout describes it.
    let mut addresses_to_lookup = AddressSet::default();
    let mut writers = AddressMap::<StorageWriters>::default();
    // Open call frames, innermost last, with their recorded context and layout writer.
    let mut frames = Vec::<(u64, (u64, U256), Option<Address>)>::new();
    for account_access in ccx.state.recorded_account_diffs_with_boundaries() {
        let Some(account_access) = account_access else {
            frames.clear();
            continue;
        };
        let depth = account_access.depth;
        let context =
            (account_access.chainInfo.chainId.to::<u64>(), account_access.chainInfo.forkId);
        match account_access.kind {
            AccountAccessKind::Resume => {
                while frames.last().is_some_and(|&(frame_depth, _, _)| frame_depth > depth) {
                    frames.pop();
                }
            }
            AccountAccessKind::Call
            | AccountAccessKind::StaticCall
            | AccountAccessKind::Create
            | AccountAccessKind::DelegateCall
            | AccountAccessKind::CallCode => {
                while frames.last().is_some_and(|&(frame_depth, _, _)| frame_depth >= depth) {
                    frames.pop();
                }
                let code = account_access.account;
                let writer = if context == current_context && libraries.contains(&code) {
                    // Recording can start inside a call, leaving its code identity unknown.
                    // The delegatecall's accessor is msg.sender, not the executing caller.
                    frames
                        .last()
                        .filter(|&&(frame_depth, frame_context, _)| {
                            frame_depth + 1 == depth && frame_context == context
                        })
                        .and_then(|&(_, _, writer)| writer)
                } else {
                    Some(code)
                };
                frames.push((depth, context, writer));
            }
            _ => {}
        }

        if !account_access.storageAccesses.is_empty()
            || account_access.oldBalance != account_access.newBalance
        {
            addresses_to_lookup.insert(account_access.account);
            let writer = frames.last().and_then(|&(_, _, writer)| writer);
            for storage_access in &account_access.storageAccesses {
                if storage_access.isWrite && !storage_access.reverted {
                    addresses_to_lookup.insert(storage_access.account);
                    writers.entry(storage_access.account).or_default().record(
                        context,
                        storage_access.slot,
                        writer,
                    );
                }
            }
        }
    }

    // Look up contract names and storage layouts for all addresses
    let mut contract_names = AddressMap::default();
    let mut storage_layouts = AddressMap::default();
    for address in addresses_to_lookup {
        if let Some((artifact_id, contract_data)) = get_contract_data(ccx, address, false) {
            contract_names.insert(address, artifact_id.identifier());

            // Also get storage layout if available
            if let Some(storage_layout) = &contract_data.storage_layout {
                storage_layouts.insert(address, storage_layout.clone());
            }
        }
    }

    // A delegatecall writes the caller's storage with the callee's layout, so each slot is decoded
    // with the layout of the code that wrote it last. Local artifacts identify code only in the
    // journal that recorded the writes; otherwise fetch the exact code on the chain where they
    // occurred, if enabled. This remains correct for historical forks and upgraded proxies.
    let decode_external_storage = ccx.state.core.config.decode_external_storage;
    // Storage owner and delegated writer to the writer's layout.
    let mut delegated_layouts = HashMap::<(Address, Address), _>::default();
    let mut external_requests = BTreeMap::<u64, AddressSet>::new();
    let mut external_targets = Vec::new();
    for (&storage_address, writers) in &writers {
        let context = writers.context();
        let recorded_context_is_current = context == Some(current_context);
        if !recorded_context_is_current {
            contract_names.remove(&storage_address);
            storage_layouts.remove(&storage_address);
        }
        // The state-diff output has no chain dimension. If writes to one address came from
        // different chains, decoding it with any layout would be misleading.
        let Some((chain_id, _)) = context else { continue };

        for writer in writers.slots.values().flatten().copied().collect::<AddressSet>() {
            if writer == storage_address {
                if storage_layouts.contains_key(&storage_address) {
                    continue;
                }
            } else if recorded_context_is_current
                && let Some((_, contract_data)) = get_contract_data(ccx, writer, false)
                && let Some(layout) = &contract_data.storage_layout
            {
                delegated_layouts.insert((storage_address, writer), layout.clone());
                continue;
            }
            if decode_external_storage {
                external_requests.entry(chain_id).or_default().insert(writer);
                external_targets.push((storage_address, chain_id, writer));
            }
        }
    }

    for (chain_id, addresses) in external_requests {
        let external = crate::external_storage::storage_layouts(
            &ccx.state.core.config.external_sources,
            foundry_config::Chain::from(chain_id),
            addresses.into_iter().collect(),
        );
        for &(storage_address, target_chain_id, writer) in &external_targets {
            if target_chain_id == chain_id
                && let Some((name, layout)) = external.get(&writer)
            {
                if writer == storage_address {
                    contract_names.insert(storage_address, name.clone());
                    storage_layouts.insert(storage_address, layout.clone());
                } else {
                    delegated_layouts.insert((storage_address, writer), layout.clone());
                }
            }
        }
    }

    let new_account_diff = |address: &Address| AccountStateDiffs {
        label: ccx.state.core.labels.get(address).cloned(),
        contract: contract_names.get(address).cloned(),
        ..Default::default()
    };

    // Creating an identifier resolves every type of its layout, so each layout keeps one.
    let mut identifiers = HashMap::<_, SlotIdentifier>::default();

    // Now process the records
    ccx.state.recorded_account_diffs().for_each(|account_access| {
        // Record account balance diffs.
        if account_access.oldBalance != account_access.newBalance {
            let account_diff = state_diffs
                .entry(account_access.account)
                .or_insert_with(|| new_account_diff(&account_access.account));
            // Update balance diff. Do not overwrite the initial balance if already set.
            account_diff
                .balance_diff
                .get_or_insert(BalanceDiff {
                    previous_value: account_access.oldBalance,
                    new_value: account_access.newBalance,
                })
                .new_value = account_access.newBalance;
        }

        // Record account nonce diffs.
        if account_access.oldNonce != account_access.newNonce && !account_access.reverted {
            let account_diff = state_diffs
                .entry(account_access.account)
                .or_insert_with(|| new_account_diff(&account_access.account));
            // Update nonce diff. Do not overwrite the initial nonce if already set.
            account_diff
                .nonce_diff
                .get_or_insert(NonceDiff {
                    previous_value: account_access.oldNonce,
                    new_value: account_access.newNonce,
                })
                .new_value = account_access.newNonce;
        }

        // Collect all storage accesses for this account
        let raw_changes_by_slot = account_access
            .storageAccesses
            .iter()
            .filter_map(|access| {
                (access.isWrite && !access.reverted)
                    .then_some((access.slot, (access.previousValue, access.newValue)))
            })
            .collect::<BTreeMap<_, _>>();

        // Reuse the same base slot values for all bytes and string data slots in this access.
        let mut current_values = None;

        // Record account state diffs.
        for storage_access in &account_access.storageAccesses {
            if storage_access.isWrite && !storage_access.reverted {
                let account_diff = state_diffs
                    .entry(storage_access.account)
                    .or_insert_with(|| new_account_diff(&storage_access.account));
                let layout = match writers
                    .get(&storage_access.account)
                    .and_then(|writers| writers.slots.get(&storage_access.slot))
                {
                    Some(&Some(writer)) if writer != storage_access.account => {
                        delegated_layouts.get(&(storage_access.account, writer))
                    }
                    Some(Some(_)) => storage_layouts.get(&storage_access.account),
                    _ => None,
                };
                // Update state diff. Do not overwrite the initial value if already set.
                let entry = match account_diff.state_diff.entry(storage_access.slot) {
                    Entry::Vacant(slot_state_diff) => {
                        // Get storage layout info for this slot
                        // Include mapping slots if available for the account
                        let mapping_slots = ccx
                            .state
                            .core
                            .mapping_slots
                            .as_ref()
                            .and_then(|slots| slots.get(&storage_access.account));

                        let slot_info = layout.and_then(|layout| {
                            let decoder = identifiers
                                .entry(Arc::as_ptr(layout))
                                .or_insert_with(|| SlotIdentifier::new(layout.clone()));
                            decoder.identify(&storage_access.slot, mapping_slots).or_else(|| {
                                let values = current_values.get_or_insert_with(|| {
                                    raw_changes_by_slot
                                        .iter()
                                        .map(|(slot, (_, new_val))| (*slot, *new_val))
                                        .collect::<B256Map<_>>()
                                });
                                decoder.identify_bytes_or_string(&storage_access.slot, values)
                            })
                        });
                        // Proxies write the EIP-1967 slots from assembly constants, which no
                        // layout covers.
                        let slot_info =
                            slot_info.or_else(|| identify_eip1967_slot(&storage_access.slot));

                        slot_state_diff.insert(SlotStateDiff {
                            previous_value: storage_access.previousValue,
                            new_value: storage_access.newValue,
                            slot_info,
                        })
                    }
                    Entry::Occupied(slot_state_diff) => {
                        let entry = slot_state_diff.into_mut();
                        entry.new_value = storage_access.newValue;
                        entry
                    }
                };

                // Update decoded values if we have slot info
                if let Some(slot_info) = &mut entry.slot_info {
                    slot_info.decode_values(entry.previous_value, storage_access.newValue);
                    if slot_info.is_bytes_or_string() {
                        slot_info.decode_bytes_or_string_values(
                            &storage_access.slot,
                            &raw_changes_by_slot,
                        );
                    }
                }
            }
        }
    });
    state_diffs
}

/// EIP-1822 UUPS implementation storage slot: keccak256("PROXIABLE")
const EIP1822_PROXIABLE_SLOT: B256 =
    b256!("0xc5f16f0fcc639fa48a6947836d9850f504798523bf8c9a3a87d5876cf622bcf7");

/// Helper function to get the contract data from the deployed code at an address.
fn get_contract_data<'a, FEN: FoundryEvmNetwork>(
    ccx: &'a mut CheatsCtxt<'_, '_, FEN>,
    address: Address,
    detect_proxy: bool,
) -> Option<(&'a foundry_compilers::ArtifactId, &'a foundry_common::contracts::ContractData)> {
    // Check if we have available artifacts to match against
    let artifacts = ccx.state.core.config.available_artifacts.as_ref()?;

    // Try to load the account and get its code
    let mut account = ccx.evm.state_mut().account(&address).ok()?;
    account.warm();
    let code = account.load_code().ok()?;

    // Skip if code is empty
    if code.is_empty() {
        return None;
    }

    // Try to find the artifact by deployed code
    let code_bytes = code.original_byte_slice();
    if let Some(result) = artifacts.find_by_deployed_code_exact(code_bytes) {
        return Some(result);
    }

    // Fall back to known proxy artifacts when exact matching is impossible.
    let contains_slot = |slot: B256| code_bytes.windows(32).any(|word| word == slot.as_slice());
    let find_by_suffix =
        |suffix: &str| artifacts.iter().find(|(a, _)| a.identifier().ends_with(suffix));
    if detect_proxy
        && contains_slot(EIP1967_IMPLEMENTATION_SLOT)
        && let Some(result) = find_by_suffix(":TransparentUpgradeableProxy")
    {
        return Some(result);
    } else if detect_proxy
        && contains_slot(EIP1822_PROXIABLE_SLOT)
        && let Some(result) = find_by_suffix(":UUPSUpgradeable")
    {
        return Some(result);
    }

    // Fallback to fuzzy matching if exact match fails
    artifacts.find_by_deployed_code(code_bytes)
}

/// Returns the storage layout of the contract at `target`.
fn contract_storage_layout<FEN: FoundryEvmNetwork>(
    ccx: &mut CheatsCtxt<'_, '_, FEN>,
    target: Address,
) -> Result<Arc<StorageLayout>> {
    let storage_layout = get_contract_data(ccx, target, true)
        .and_then(|(_, data)| data.storage_layout.clone())
        .ok_or_else(|| fmt_err!("Storage layout not available for contract at {target}. Try compiling contracts with `--extra-output storageLayout`"))?;

    trace!(storage = ?storage_layout.storage, "fetched storage");

    Ok(storage_layout)
}

/// Finds a variable by its label in `storage_layout`, returning its storage entry and type.
///
/// An exact match takes precedence, since Solidity names are case-sensitive; otherwise the label
/// is matched case-insensitively.
fn find_storage_variable<'a>(
    storage_layout: &'a StorageLayout,
    variable_name: &str,
) -> Result<(&'a Storage, &'a StorageType)> {
    let storage = storage_layout
        .storage
        .iter()
        .find(|s| s.label == variable_name)
        .or_else(|| {
            let variable_name_lower = variable_name.to_lowercase();
            storage_layout.storage.iter().find(|s| s.label.to_lowercase() == variable_name_lower)
        })
        .ok_or_else(|| fmt_err!("variable '{variable_name}' not found in storage layout"))?;

    let storage_type = storage_layout
        .types
        .get(&storage.storage_type)
        .ok_or_else(|| fmt_err!("storage type not found for variable {variable_name}"))?;

    Ok((storage, storage_type))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_diff_preserves_raw_values_with_partial_decoding() {
        let layout = serde_json::from_value::<StorageLayout>(serde_json::json!({
            "storage": [
                { "astId": 1, "contract": "C", "label": "data", "offset": 0, "slot": "0", "type": "t_struct" }
            ],
            "types": {
                "t_struct": {
                    "encoding": "inplace", "label": "struct C.Data", "numberOfBytes": "32",
                    "members": [
                        { "astId": 2, "contract": "C", "label": "amount", "offset": 0, "slot": "0", "type": "t_amount" },
                        { "astId": 3, "contract": "C", "label": "paused", "offset": 16, "slot": "0", "type": "t_bool" }
                    ]
                },
                "t_amount": { "encoding": "inplace", "label": "Amount", "numberOfBytes": "16" },
                "t_bool": { "encoding": "inplace", "label": "bool", "numberOfBytes": "1" }
            }
        }))
        .unwrap();
        let identifier = SlotIdentifier::new(Arc::new(layout));
        let mut slot_info = identifier.identify(&B256::ZERO, None).unwrap();
        let new_value = B256::from(U256::from(1));
        slot_info.decode_values(B256::ZERO, new_value);
        let diffs = AccountStateDiffs {
            state_diff: BTreeMap::from([(
                B256::ZERO,
                SlotStateDiff { previous_value: B256::ZERO, new_value, slot_info: Some(slot_info) },
            )]),
            ..Default::default()
        };

        assert_eq!(
            diffs.to_string(),
            "- state diff:\n\
@ 0x0000000000000000000000000000000000000000000000000000000000000000 (data, (bool,)): 0x0000000000000000000000000000000000000000000000000000000000000000 → 0x0000000000000000000000000000000000000000000000000000000000000001\n    paused (bool): false → false\n"
        );
    }

    #[test]
    fn validates_snapshot_groups() {
        for group in [
            "Group",
            "a.b",
            "group with spaces",
            "..hidden",
            "core/someContract",
            "periphery/someContract.v1",
        ] {
            assert!(is_valid_snapshot_group(group), "expected `{group}` to be valid");
        }
        for group in [
            "",
            ".",
            "..",
            "../settings",
            "./a",
            "/tmp/settings",
            "a/",
            "a/.",
            "a/./b",
            "a/../b",
            "a//b",
        ] {
            assert!(!is_valid_snapshot_group(group), "expected `{group}` to be invalid");
        }

        #[cfg(unix)]
        assert!(is_valid_snapshot_group(r"core\someContract"));

        #[cfg(windows)]
        {
            assert!(is_valid_snapshot_group(r"core\someContract"));
            for group in [r"C:\settings", r"C:settings", r"\settings", r"core\..\settings", "a:b"] {
                assert!(!is_valid_snapshot_group(group), "expected `{group}` to be invalid");
            }
        }
    }

    #[test]
    fn sealed_accesses_keep_order_and_duplicates() {
        let targets = [Address::ZERO, CALLER];
        let mut accesses = RecordAccess::default();
        let mut expected = [const { (Vec::new(), Vec::new()) }; 2];
        accesses.seal();
        assert!(accesses.is_empty());

        for call in 0..200 {
            let before = accesses.clone();
            for access in 0..call % 7 {
                let (index, slot) = ((call + access) % 2, U256::from(access % 3));
                expected[index].0.push(slot);
                if access % 2 == 0 {
                    accesses.record_read(targets[index], slot);
                } else {
                    accesses.record_write(targets[index], slot);
                    expected[index].1.push(slot);
                }
            }
            accesses.seal();
            // Recording on top of shared logs leaves the clones alone.
            for (index, target) in targets.into_iter().enumerate() {
                assert!(expected[index].0.starts_with(&before.reads(target)));
                assert!(expected[index].1.starts_with(&before.writes(target)));
            }
            assert!(before.sealed.len() < 10);
            for (index, target) in targets.into_iter().enumerate() {
                assert_eq!(accesses.reads(target), expected[index].0);
                assert_eq!(accesses.writes(target), expected[index].1);
            }
        }
        assert_eq!(accesses.targets(), AddressSet::from_iter(targets));

        accesses.clear();
        assert!(accesses.is_empty() && accesses.targets().is_empty());
    }
}
