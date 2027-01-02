//! Cheatcode state shared by both execution engines.

use crate::{
    CheatcodeAnalysis, CheatsConfig, ExpectedCallTracker, Result, Wallets, evm::mock::MockedCalls,
    inspector::ArbitraryStorage,
};
use alloy_primitives::{
    Address, B256, Bytes, U256,
    map::{AddressHashMap, B256HashMap, HashMap, HashSet},
};
use alloy_rpc_types::AccessList;
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::{SolType, SolValue};
use foundry_common::{fmt::StructDefinitions, mapping_slots::MappingSlots};
use foundry_wallets::wallet_multi::MultiWallet;
use proptest::test_runner::{RngAlgorithm, TestRng, TestRunner};
use rand::Rng;
use serde_json::Value;
use std::{
    collections::{BTreeMap, VecDeque},
    fs::File,
    io::BufReader,
    path::PathBuf,
    sync::Arc,
};

/// Cheatcode state that does not depend on the execution engine.
#[derive(Clone, Debug)]
pub struct CheatcodesCore {
    /// Additional, user configurable context this Inspector has access to when inspecting a call.
    pub config: Arc<CheatsConfig>,
    /// Solar compiler instance, to grant syntactic and semantic analysis capabilities
    pub analysis: Option<CheatcodeAnalysis>,
    /// Field names of the structs of the running script, which has no analysis.
    pub script_struct_defs: Arc<StructDefinitions>,
    /// Address labels. Shared, so cloning the state per call is cheap.
    pub labels: Arc<AddressHashMap<String>>,
    /// Test-scoped context holding data that needs to be reset every test run
    pub test_context: TestContext,
    /// Whether to commit FS changes such as file creations, writes and deletes.
    /// Used to prevent duplicate changes file executing non-committing calls.
    pub fs_commit: bool,
    /// Serialized JSON values.
    // **Note**: both must a BTreeMap to ensure the order of the keys is deterministic.
    pub serialized_jsons: BTreeMap<String, BTreeMap<String, Value>>,
    /// Optional cheatcodes `TestRunner`. Used for generating random values from uint and int
    /// strategies.
    test_runner: Option<TestRunner>,
    /// Unlocked wallets used in scripts and testing of scripts.
    pub wallets: Option<Wallets>,
    /// Parsed secp256k1 private-key signers for repeated `vm.addr` / `vm.sign` calls. Symbolic
    /// execution also reads the signers cached by setUp for the public keys their addresses hash.
    /// Shared, so cloning the state per call is cheap.
    pub private_key_signers: Arc<HashMap<U256, PrivateKeySigner>>,
    /// Mocked calls. Shared, so cloning the state per call is cheap.
    pub mocked_calls: Arc<MockedCalls>,
    /// Mocked functions. Maps target address to be mocked to pair of (calldata, mock address).
    /// Shared, so cloning the state per call is cheap.
    pub mocked_functions: Arc<HashMap<Address, HashMap<Bytes, Address>>>,
    /// The address of the symbolic `svm.*` helpers, their selectors, and the data a `CALL` or
    /// `STATICCALL` with one of these selectors reverts with while the address has no code,
    /// unless a mock answers it.
    pub symbolic_helper_revert: Option<(Address, Vec<[u8; 4]>, Bytes)>,
    /// Whether CREATE2 deployments and Keccak preimages are recorded in `create2_deployments` and
    /// `setup_keccak_preimages`, which Forge turns on while it sets up a test contract that may
    /// run symbolically.
    pub record_symbolic_setup: bool,
    /// Recorded CREATE2 deployments, which symbolic tests compare later CREATE2 addresses with.
    /// Shared, so cloning the state per call is cheap.
    pub create2_deployments: Arc<Create2Deployments>,
    /// Inputs of the hashes recorded with `record_symbolic_setup`, by hash: those of `KECCAK256`,
    /// such as the slots of the mapping entries and arrays a test contract's setup wrote, and of
    /// the address cheatcodes. Shared, so cloning the state per call is cheap.
    pub setup_keccak_preimages: Arc<B256HashMap<Bytes>>,
    /// The total size of the inputs in `setup_keccak_preimages`.
    pub setup_keccak_bytes: usize,
    /// Expected calls
    pub expected_calls: ExpectedCallTracker,
    /// Mapping slots.
    pub mapping_slots: Option<AddressHashMap<MappingSlots>>,
    /// Recorded logs
    pub recorded_logs: Option<Vec<crate::Vm::Log>>,
    /// Filter of the last `recordLogs` call, which selects the logs in `recorded_logs`.
    pub recorded_logs_filter: RecordedLogsFilter,
    /// Bumped by `recordLogs` and `getRecordedLogs*` so open frame checkpoints know the buffer
    /// was reset.
    pub recorded_logs_generation: u64,
    /// Current EIP-2930 access lists.
    pub access_list: Option<AccessList>,
    /// Whether the next contract creation should be intercepted to return its initcode.
    pub intercept_next_create_call: bool,
    /// Addresses with arbitrary storage.
    pub arbitrary_storage: Option<ArbitraryStorage>,
    /// Answers to cheatcodes while Forge replays a symbolic counterexample.
    pub symbolic_replay: Option<SymbolicReplay>,
}

impl Default for CheatcodesCore {
    fn default() -> Self {
        Self::new(Default::default())
    }
}

impl CheatcodesCore {
    /// Creates a new `CheatcodesCore` with the given settings.
    pub fn new(config: Arc<CheatsConfig>) -> Self {
        Self {
            analysis: None,
            script_struct_defs: Default::default(),
            labels: Arc::new(config.labels.clone()),
            config,
            test_context: Default::default(),
            fs_commit: true,
            serialized_jsons: Default::default(),
            test_runner: Default::default(),
            wallets: Default::default(),
            private_key_signers: Default::default(),
            mocked_calls: Default::default(),
            mocked_functions: Default::default(),
            symbolic_helper_revert: Default::default(),
            record_symbolic_setup: Default::default(),
            create2_deployments: Default::default(),
            setup_keccak_preimages: Default::default(),
            setup_keccak_bytes: Default::default(),
            expected_calls: Default::default(),
            mapping_slots: Default::default(),
            recorded_logs: Default::default(),
            recorded_logs_filter: Default::default(),
            recorded_logs_generation: Default::default(),
            access_list: Default::default(),
            intercept_next_create_call: Default::default(),
            arbitrary_storage: Default::default(),
            symbolic_replay: Default::default(),
        }
    }

    /// Enables cheatcode analysis capabilities by providing a solar compiler instance.
    pub fn set_analysis(&mut self, analysis: CheatcodeAnalysis) {
        self.analysis = Some(analysis);
    }

    /// Records `input` as the one that the setup of a test contract hashed to `hash`, if symbolic
    /// tests may need it. A hash left out only leaves its input unknown, so the recording is
    /// bounded.
    pub(crate) fn record_setup_keccak(&mut self, hash: B256, input: &[u8]) {
        if self.record_symbolic_setup
            && self.setup_keccak_bytes + input.len() <= MAX_SETUP_KECCAK_BYTES
            && !self.setup_keccak_preimages.contains_key(&hash)
        {
            self.setup_keccak_bytes += input.len();
            Arc::make_mut(&mut self.setup_keccak_preimages)
                .insert(hash, Bytes::copy_from_slice(input));
        }
    }

    /// Gives this state its own copies of the maps that its clones share.
    ///
    /// Each EVM call clones the state, so states that run calls on different threads would
    /// otherwise contend for the reference counts of these maps.
    pub fn unshare(&mut self) {
        Arc::make_mut(&mut self.script_struct_defs);
        Arc::make_mut(&mut self.labels);
        Arc::make_mut(&mut self.private_key_signers);
        Arc::make_mut(&mut self.mocked_calls);
        Arc::make_mut(&mut self.mocked_functions);
        Arc::make_mut(&mut self.create2_deployments);
        Arc::make_mut(&mut self.setup_keccak_preimages);
    }

    /// Returns the configured wallets if available, else creates a new instance.
    pub fn wallets(&mut self) -> &Wallets {
        self.wallets.get_or_insert_with(|| Wallets::new(MultiWallet::default(), None))
    }

    /// Sets the unlocked wallets.
    pub fn set_wallets(&mut self, wallets: Wallets) {
        self.wallets = Some(wallets);
    }

    pub fn rng(&mut self) -> &mut impl Rng {
        self.test_runner().rng()
    }

    pub fn test_runner(&mut self) -> &mut TestRunner {
        self.test_runner.get_or_insert_with(|| match self.config.seed {
            Some(seed) => TestRunner::new_with_rng(
                proptest::test_runner::Config::default(),
                TestRng::from_seed(RngAlgorithm::ChaCha, &seed.to_be_bytes::<32>()),
            ),
            None => TestRunner::new(proptest::test_runner::Config::default()),
        })
    }

    pub fn set_seed(&mut self, seed: U256) {
        self.test_runner = Some(TestRunner::new_with_rng(
            proptest::test_runner::Config::default(),
            TestRng::from_seed(RngAlgorithm::ChaCha, &seed.to_be_bytes::<32>()),
        ));
    }

    /// Returns whether random values differ when a call runs again from the same state: no seed is
    /// configured, and a cheatcode drew a value or storage with arbitrary values can.
    pub fn draws_unseeded_values(&self) -> bool {
        self.config.seed.is_none()
            && (self.test_runner.is_some() || self.arbitrary_storage.is_some())
    }

    /// Returns struct definitions from the analysis, if available.
    pub fn struct_defs(&self) -> Option<&foundry_common::fmt::StructDefinitions> {
        self.analysis.as_ref().and_then(|analysis| analysis.struct_defs().ok())
    }

    /// Returns the struct definitions for JSON and TOML that is parsed without a type description.
    /// Only these cheatcodes use those of a script, which hold the field names without their types.
    pub fn untyped_struct_defs(&self) -> Option<&StructDefinitions> {
        self.struct_defs().or(Some(&self.script_struct_defs))
    }

    /// Returns existing or set a default `ArbitraryStorage` option.
    /// Used by `setArbitraryStorage` cheatcode to track addresses with arbitrary storage.
    pub fn arbitrary_storage(&mut self) -> &mut ArbitraryStorage {
        self.arbitrary_storage.get_or_insert_with(ArbitraryStorage::default)
    }

    /// Returns the value that a symbolic replay gives to a `vm.random*` call, or `None` outside of
    /// a replay. A value that the call could not draw belongs to another call, so it ends the
    /// replay like a missing one.
    pub(crate) fn replayed_random<T>(&mut self, can_draw: impl FnOnce(&T) -> bool) -> Option<Result>
    where
        T: SolValue + From<<T::SolType as SolType>::RustType>,
    {
        let replay = self.symbolic_replay.as_mut()?;
        let value = replay
            .random_returns
            .pop_front()
            .and_then(|data| T::abi_decode_validate(&data).ok())
            .filter(can_draw);
        replay.diverged |= value.is_none();
        Some(
            value
                .map(|value| value.abi_encode())
                .ok_or_else(|| fmt_err!("symbolic replay has no value for this call")),
        )
    }

    /// Starts recording the logs that `filter` matches, dropping the ones recorded so far.
    pub(crate) fn record_logs(&mut self, filter: RecordedLogsFilter) {
        self.recorded_logs = Some(Default::default());
        self.recorded_logs_filter = filter;
        self.recorded_logs_generation += 1;
    }

    /// Returns whether earlier cheatcodes leave the next call alone. See
    /// [`Cheatcodes::is_inert`](crate::Cheatcodes::is_inert).
    pub(crate) fn is_inert(&self) -> bool {
        let Self {
            // Change how the next call executes.
            mocked_calls,
            mocked_functions,
            expected_calls,
            access_list,
            intercept_next_create_call,
            arbitrary_storage,
            symbolic_replay,
            // Only record what executed, or are read only by cheatcodes that are not repeatable.
            analysis: _,
            labels: _,
            test_context: _,
            fs_commit: _,
            serialized_jsons: _,
            test_runner: _,
            wallets: _,
            private_key_signers: _,
            record_symbolic_setup: _,
            create2_deployments: _,
            setup_keccak_preimages: _,
            setup_keccak_bytes: _,
            mapping_slots: _,
            recorded_logs: _,
            recorded_logs_filter: _,
            recorded_logs_generation: _,
            // Fixed for all calls of an executor.
            config: _,
            script_struct_defs: _,
            symbolic_helper_revert: _,
        } = self;
        mocked_calls.is_empty()
            && mocked_functions.is_empty()
            && expected_calls.is_empty()
            && access_list.is_none()
            && !intercept_next_create_call
            && arbitrary_storage.is_none()
            && symbolic_replay.is_none()
    }
}

/// Answers to the cheatcodes whose results a symbolic test treats as arbitrary values, with which
/// Forge replays a counterexample.
#[derive(Clone, Debug)]
pub struct SymbolicReplay {
    helper_address: Address,
    helper_selectors: Vec<[u8; 4]>,
    storage_snapshot_selector: [u8; 4],
    helper_returns: VecDeque<Bytes>,
    random_returns: VecDeque<Bytes>,
    /// The account, the returned id, and the changed slots of each storage snapshot.
    storage_snapshots: Vec<(Address, Bytes, BTreeMap<U256, U256>)>,
    /// Whether a call found no answer that fits, so the replay left the path of the
    /// counterexample.
    pub diverged: bool,
    /// Whether the last call was a helper call, which ends like a cheatcode call.
    pub(crate) answered_helper: bool,
}

impl SymbolicReplay {
    /// Returns a replay that answers the helpers with `helper_selectors` at `helper_address` with
    /// `helper_returns` and `vm.random*` calls with `random_returns`, both in call order. The
    /// helper with `storage_snapshot_selector` takes an account and returns an id of its storage.
    pub fn new(
        helper_address: Address,
        helper_selectors: impl IntoIterator<Item = [u8; 4]>,
        storage_snapshot_selector: [u8; 4],
        helper_returns: &[Bytes],
        random_returns: &[Bytes],
    ) -> Self {
        Self {
            helper_address,
            helper_selectors: helper_selectors.into_iter().collect(),
            storage_snapshot_selector,
            helper_returns: helper_returns.iter().cloned().collect(),
            random_returns: random_returns.iter().cloned().collect(),
            storage_snapshots: Vec::new(),
            diverged: false,
            answered_helper: false,
        }
    }

    /// Returns whether a `CALL` or `STATICCALL` to `target` with `input` calls a helper.
    pub(crate) fn is_helper_call(&self, target: Address, input: &[u8]) -> bool {
        target == self.helper_address
            && input.first_chunk().is_some_and(|selector| self.helper_selectors.contains(selector))
    }

    /// Returns the answer to a helper call with `input`, or `None` where the replay left the path
    /// of the counterexample. `changed_storage` returns the slots of an account that differ from
    /// their values before the replay.
    pub(crate) fn answer_helper(
        &mut self,
        input: &[u8],
        changed_storage: impl FnOnce(Address) -> Option<BTreeMap<U256, U256>>,
    ) -> Option<Bytes> {
        self.answered_helper = true;
        let answer = self.helper_returns.pop_front().filter(|id| {
            let Some(args) = input.strip_prefix(&self.storage_snapshot_selector) else {
                return true;
            };
            // Two ids are equal exactly when they name the same storage of the same account.
            let Some((account, storage)) = Address::abi_decode(args)
                .ok()
                .and_then(|account| Some((account, changed_storage(account)?)))
            else {
                return false;
            };
            let fits =
                self.storage_snapshots.iter().all(|(earlier, earlier_id, earlier_storage)| {
                    (earlier_id == id) == (*earlier == account && *earlier_storage == storage)
                });
            self.storage_snapshots.push((account, id.clone(), storage));
            fits
        });
        self.diverged |= answer.is_none();
        answer
    }
}

/// Contains additional, test specific resources that should be kept for the duration of the test
#[derive(Debug, Default)]
pub struct TestContext {
    /// Buffered readers for files opened for reading (path => BufReader mapping)
    pub opened_read_files: HashMap<PathBuf, BufReader<File>>,
}

/// Every time we clone `Context`, we want it to be empty
impl Clone for TestContext {
    fn clone(&self) -> Self {
        Default::default()
    }
}

/// CREATE2 deployments recorded while Forge sets up a test contract.
#[derive(Clone, Debug, Default)]
pub struct Create2Deployments {
    /// Address, deployer, salt, and initcode of each deployment.
    pub deployments: Vec<(Address, Address, B256, Bytes)>,
    /// Distinct initcodes, so deployments of the same code share one allocation.
    initcodes: HashSet<Bytes>,
}

impl Create2Deployments {
    /// Records a deployment, copying `initcode` only the first time it is seen.
    pub fn push(&mut self, address: Address, deployer: Address, salt: B256, initcode: &[u8]) {
        let initcode = if let Some(initcode) = self.initcodes.get(initcode) {
            initcode.clone()
        } else {
            let initcode = Bytes::copy_from_slice(initcode);
            self.initcodes.insert(initcode.clone());
            initcode
        };
        self.deployments.push((address, deployer, salt, initcode));
    }
}

/// Selects the logs that `recordLogs` records.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecordedLogsFilter {
    /// Accepted emitters. Empty accepts every emitter.
    pub emitters: Vec<Address>,
    /// Accepted first topics, which are event selectors unless the event is anonymous. Empty
    /// accepts every log, also one without topics.
    pub selectors: Vec<B256>,
}

impl RecordedLogsFilter {
    /// Returns whether a log of `emitter` with the first topic `topic` is recorded.
    pub fn matches(&self, emitter: &Address, topic: Option<&B256>) -> bool {
        (self.emitters.is_empty() || self.emitters.contains(emitter))
            && (self.selectors.is_empty()
                || topic.is_some_and(|topic| self.selectors.contains(topic)))
    }
}

/// Most bytes of Keccak inputs recorded for the setup of one test contract.
const MAX_SETUP_KECCAK_BYTES: usize = 1 << 22;
