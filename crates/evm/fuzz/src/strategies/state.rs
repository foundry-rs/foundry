use crate::{
    BasicTxDetails,
    invariant::{
        FuzzRunIdentifiedContracts, TargetedContract, TargetedContractEvent, TargetedContracts,
    },
    strategies::literals::LiteralsDictionary,
};
use alloy_dyn_abi::{DynSolType, DynSolValue, EventExt, FunctionExt};
use alloy_json_abi::Function;
use alloy_primitives::{
    Address, B256, Bytes, Log, U256, keccak256,
    map::{AddressIndexSet, B256IndexSet, HashMap, HashSet, IndexMap, IndexSet},
};
use evm2::{
    bytecode::Bytecode,
    evm::{AccountChanges, AccountInfo, CacheDB, DbResult},
};
use foundry_common::{
    ignore_metadata_hash,
    slot_identifier::{SlotIdentifier, SlotInfo},
};
use foundry_config::FuzzDictionaryConfig;
use foundry_evm_core::{bytecode::InstIter, eip2935::is_history_storage_address};
use std::{cell::RefCell, fmt, rc::Rc, sync::Arc};

#[cfg(test)]
use evm2::evm::InMemoryDB;

/// The maximum number of bytes we will look at in bytecodes to find push bytes (24 KiB).
///
/// This is to limit the performance impact of fuzz tests that might deploy arbitrarily sized
/// bytecode (as is the case with Solmate).
const PUSH_BYTE_ANALYSIS_LIMIT: usize = 24 * 1024;

/// The maximum length in bytes of a `bytes` or `string` value recorded whole on its own in the
/// composite dictionary. Longer values are not recorded, since they have no word leaves; composites
/// containing them are still recorded whole.
const MAX_COMPOSITE_BYTES_LEN: usize = 1024;

/// Immutable fuzz dictionary seed used by parallel stateless fuzz workers.
#[derive(Clone, Debug)]
pub struct EvmFuzzState {
    inner: Arc<FuzzDictionary>,
    /// Addresses of external libraries deployed in test setup, excluded from fuzz test inputs.
    pub deployed_libs: Vec<Address>,
}

/// Worker-local fuzz state.
///
/// Stateless workers share the immutable campaign seed, while invariant workers own an isolated
/// mutable dictionary. The latter deliberately uses `Rc<RefCell<_>>`: worker state is not shared
/// across threads.
#[derive(Clone, Debug)]
pub struct FuzzState {
    inner: FuzzStateInner,
    /// Addresses of external libraries deployed in test setup, excluded from fuzz test inputs.
    pub deployed_libs: Vec<Address>,
}

#[derive(Clone, Debug)]
enum FuzzStateInner {
    Stateless(Arc<FuzzDictionary>),
    Invariant(Rc<RefCell<FuzzDictionary>>),
}

pub(crate) trait DictionaryRead: Clone + 'static {
    fn deployed_libs(&self) -> &[Address];
    fn with_dictionary<R>(&self, f: impl FnOnce(&FuzzDictionary) -> R) -> R;
}

impl EvmFuzzState {
    #[cfg(test)]
    pub(crate) fn test() -> Self {
        Self::new(&[], &InMemoryDB::default(), FuzzDictionaryConfig::default(), None)
    }

    /// Creates the dictionary seed from the accounts, code and storage accepted into `db`, such as
    /// the overlay of an EVM's state after `setUp`.
    pub fn new<DB>(
        deployed_libs: &[Address],
        db: &CacheDB<DB>,
        config: FuzzDictionaryConfig,
        literals: Option<&LiteralsDictionary>,
    ) -> Self {
        // Create fuzz dictionary and insert values from db state. Literals go in first: the db
        // values seed the typed samples, which merges the literals in at that point.
        let mut dictionary = FuzzDictionary::new(config);
        if let Some(literals) = literals {
            dictionary.literal_values = literals.clone();
        }
        dictionary.insert_db_values(db);

        Self { inner: Arc::new(dictionary), deployed_libs: deployed_libs.to_vec() }
    }

    pub fn stateless_worker(&self) -> FuzzState {
        FuzzState {
            inner: FuzzStateInner::Stateless(Arc::clone(&self.inner)),
            deployed_libs: self.deployed_libs.clone(),
        }
    }

    pub fn into_invariant(self) -> FuzzState {
        FuzzState {
            inner: FuzzStateInner::Invariant(Rc::new(RefCell::new((*self.inner).clone()))),
            deployed_libs: self.deployed_libs,
        }
    }

    pub fn fork(&self) -> Self {
        Self { inner: Arc::clone(&self.inner), deployed_libs: self.deployed_libs.clone() }
    }

    #[cfg(test)]
    pub(crate) fn collect_sample_values(
        &mut self,
        values: impl IntoIterator<Item = DynSolValue>,
        limit: u32,
    ) {
        Arc::make_mut(&mut self.inner).insert_sample_values(values, limit);
    }

    pub fn collect_values(&mut self, values: impl IntoIterator<Item = B256>) {
        let dict = Arc::make_mut(&mut self.inner);
        for value in values {
            dict.insert_value(value);
        }
    }

    /// Logs stats about the current state.
    pub fn log_stats(&self) {
        self.inner.log_stats();
    }

    /// Test-only helper to seed the dictionary with literal values.
    #[cfg(test)]
    pub(crate) fn seed_literals(&mut self, map: super::LiteralMaps) {
        Arc::make_mut(&mut self.inner).seed_literals(map);
    }
}

impl FuzzState {
    pub fn snapshot(&self) -> EvmFuzzState {
        EvmFuzzState {
            inner: Arc::new(self.with_dictionary(Clone::clone)),
            deployed_libs: self.deployed_libs.clone(),
        }
    }

    pub fn collect_values(&self, values: impl IntoIterator<Item = B256>) {
        let FuzzStateInner::Invariant(inner) = &self.inner else { return };
        let mut dict = inner.borrow_mut();
        for value in values {
            dict.insert_value(value);
        }
    }

    /// Collects the accounts and storage a call loaded, its output and its logs into a worker
    /// state according to the given [FuzzDictionaryConfig].
    ///
    /// `state_changes` are the call's [`AccountChanges`], as returned by
    /// `ExecutedTx::account_changes` or `PendingState::account_changes`. They hold only new code,
    /// so `load_code` returns the code that a loaded contract had before, by its hash.
    #[allow(clippy::too_many_arguments)]
    pub fn collect_values_from_call<'a>(
        &self,
        fuzzed_contracts: &FuzzRunIdentifiedContracts,
        tx: &BasicTxDetails,
        result: &Bytes,
        logs: &[Log],
        state_changes: impl IntoIterator<Item = AccountChanges<'a>>,
        load_code: impl Fn(B256) -> DbResult<Bytecode>,
        run_depth: u32,
    ) {
        let mut state_changes = state_changes.into_iter().peekable();
        if logs.is_empty() && result.is_empty() && state_changes.peek().is_none() {
            return;
        }

        let FuzzStateInner::Invariant(inner) = &self.inner else { return };
        let mut dict = inner.borrow_mut();
        let targets = fuzzed_contracts.targets();
        let (target_contract, target_function) = if logs.is_empty() && result.is_empty() {
            (None, None)
        } else {
            targets.fuzzed_artifacts(tx)
        };
        if !logs.is_empty() {
            dict.insert_logs_values(target_contract, &targets, logs, run_depth);
        }
        if !result.is_empty() {
            dict.insert_result_values(target_function, result, run_depth);
        }
        dict.insert_new_state_values(state_changes, load_code, &targets);
    }

    /// Collects the decoded result of a view call into the fuzz dictionary.
    pub fn collect_values_from_view(&self, function: &Function, result: &Bytes, run_depth: u32) {
        let FuzzStateInner::Invariant(inner) = &self.inner else { return };
        inner.borrow_mut().insert_result_values(Some(function), result, run_depth);
    }

    /// Collects typed trace-cmp operands from sancov-instrumented code.
    /// Values are inserted into both persistent state values (survive reverts) and typed
    /// sample buckets (for ABI-aware mutation).
    pub fn collect_typed_cmp_values(&self, values: impl IntoIterator<Item = (u8, B256)>) {
        let FuzzStateInner::Invariant(inner) = &self.inner else { return };
        let mut dict = inner.borrow_mut();
        for (width, value) in values {
            dict.insert_persistent_value(value);
            dict.insert_typed_cmp_value(width, value);
        }
    }

    /// Removes all newly added entries from the dictionary.
    ///
    /// Should be called between fuzz/invariant runs to avoid accumulating data derived from fuzz
    /// inputs.
    pub fn revert(&self) {
        if let FuzzStateInner::Invariant(inner) = &self.inner {
            inner.borrow_mut().revert();
        }
    }

    /// Logs stats about the current state.
    pub fn log_stats(&self) {
        self.with_dictionary(FuzzDictionary::log_stats);
    }

    pub fn deployed_libs(&self) -> &[Address] {
        &self.deployed_libs
    }

    pub fn with_dictionary<R>(&self, f: impl FnOnce(&FuzzDictionary) -> R) -> R {
        match &self.inner {
            FuzzStateInner::Stateless(inner) => f(inner),
            FuzzStateInner::Invariant(inner) => f(&inner.borrow()),
        }
    }
}

impl DictionaryRead for FuzzState {
    fn deployed_libs(&self) -> &[Address] {
        self.deployed_libs()
    }

    fn with_dictionary<R>(&self, f: impl FnOnce(&FuzzDictionary) -> R) -> R {
        self.with_dictionary(f)
    }
}

impl DictionaryRead for EvmFuzzState {
    fn deployed_libs(&self) -> &[Address] {
        &self.deployed_libs
    }

    fn with_dictionary<R>(&self, f: impl FnOnce(&FuzzDictionary) -> R) -> R {
        f(&self.inner)
    }
}

impl From<EvmFuzzState> for FuzzState {
    fn from(state: EvmFuzzState) -> Self {
        state.into_invariant()
    }
}

// We're using `IndexSet` to have a stable element order when restoring persisted state, as well as
// for performance when iterating over the sets.
/// Maximum number of persistent values from sancov trace-cmp.
const MAX_PERSISTENT_VALUES: usize = 2048;
/// Maximum cached storage slot layout lookups per fuzz dictionary.
const MAX_SLOT_INFO_CACHE_ENTRIES: usize = 4096;
/// Maximum number of account addresses kept as typed `address` samples.
const MAX_ADDRESS_SAMPLES: usize = 1024;

#[derive(Clone)]
pub struct FuzzDictionary {
    /// Collected state values.
    state_values: B256IndexSet,
    /// Addresses that already had their PUSH bytes collected.
    addresses: AddressIndexSet,
    /// Code hashes that already had their PUSH bytes collected.
    push_bytecode_hashes: B256IndexSet,
    /// Configuration for the dictionary.
    config: FuzzDictionaryConfig,
    /// Number of state values initially collected from db.
    /// Used to revert new collected values at the end of each run.
    db_state_values: usize,
    /// Number of address values initially collected from db.
    /// Used to revert new collected addresses at the end of each run.
    db_addresses: usize,
    /// Number of bytecode hashes initially collected from db.
    /// Used to revert new collected bytecode hashes at the end of each run.
    db_push_bytecode_hashes: usize,
    /// Typed runtime sample values persisted across invariant runs.
    /// Initially seeded with literal values collected from the source code.
    sample_values: HashMap<DynSolType, B256IndexSet>,
    /// Number of runtime samples persisted per type, capped at the run depth separately from the
    /// literal, storage, and trace-cmp values that share `sample_values`.
    learned_samples: HashMap<DynSolType, usize>,
    /// Lazily initialized dictionary of literal values collected from the source code.
    literal_values: LiteralsDictionary,
    /// Tracks whether literals from `literal_values` have been merged into `sample_values`.
    ///
    /// Set to `true` on first call to `seed_samples()`. Before seeding, `samples()` checks both
    /// maps separately. After seeding, literals are merged in, so only `sample_values` is checked.
    samples_seeded: bool,
    /// Whole composite ABI values (structs, tuples, arrays, `bytes` and `string`) observed in call
    /// results and logs, keyed by canonical ABI type and deduplicated by encoding hash.
    ///
    /// Reusing a value whole keeps related fields consistent: a struct returned by a getter or
    /// emitted in an event can be passed back verbatim, which field-by-field generation almost
    /// never reconstructs. Persisted across invariant runs and bounded per type like
    /// `sample_values`, evicting the oldest entry when full. Values whose type depends on an empty
    /// dynamic array, such as a struct with an empty array field, have no derivable type and are
    /// not recorded whole; their leaves still are.
    composite_values: HashMap<DynSolType, IndexMap<B256, DynSolValue>>,
    /// Persistent values from sancov trace-cmp that survive `revert()` across runs.
    persistent_values: B256IndexSet,
    /// Parsed storage layout identifiers keyed by the layout allocation.
    slot_identifiers: HashMap<usize, SlotIdentifier>,
    /// Cached non-mapping storage slot identification keyed by layout allocation and slot.
    slot_info_cache: HashMap<(usize, B256), Option<Arc<SlotInfo>>>,

    misses: usize,
    hits: usize,
}

impl fmt::Debug for FuzzDictionary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FuzzDictionary")
            .field("state_values", &self.state_values.len())
            .field("addresses", &self.addresses)
            .field("persistent_values", &self.persistent_values.len())
            .finish()
    }
}

impl Default for FuzzDictionary {
    fn default() -> Self {
        Self::new(Default::default())
    }
}

impl FuzzDictionary {
    pub fn new(mut config: FuzzDictionaryConfig) -> Self {
        config.max_fuzz_dictionary_values = config.max_fuzz_dictionary_values.max(1);
        let mut dictionary = Self {
            config,
            samples_seeded: false,

            state_values: Default::default(),
            addresses: Default::default(),
            push_bytecode_hashes: Default::default(),
            db_state_values: Default::default(),
            db_addresses: Default::default(),
            db_push_bytecode_hashes: Default::default(),
            sample_values: Default::default(),
            learned_samples: Default::default(),
            composite_values: Default::default(),
            literal_values: Default::default(),
            persistent_values: Default::default(),
            slot_identifiers: Default::default(),
            slot_info_cache: Default::default(),
            misses: Default::default(),
            hits: Default::default(),
        };
        // Zero is a useful default seed even before state or literals populate the dictionary.
        dictionary.insert_value(B256::ZERO);
        dictionary
    }

    /// Seeds `sample_values` with all words from the [`LiteralsDictionary`].
    /// Should only be called once per dictionary lifetime.
    #[cold]
    fn seed_samples(&mut self) {
        trace!("seeding `sample_values` from literal dictionary");
        self.sample_values
            .extend(self.literal_values.get().words.iter().map(|(k, v)| (k.clone(), v.clone())));
        self.samples_seeded = true;
    }

    /// Insert values from initial db state into fuzz dictionary.
    /// These values are persisted across invariant runs.
    fn insert_db_values<DB>(&mut self, db: &CacheDB<DB>) {
        let cache = &db.cache;
        // Accounts whose storage changed without changing their info only have a storage entry.
        // Sort addresses to ensure deterministic dictionary generation from the same setUp state.
        let mut addresses =
            cache.accounts.keys().chain(cache.storage.keys()).copied().collect::<Vec<_>>();
        addresses.sort_unstable();
        addresses.dedup();
        for address in addresses {
            if is_history_storage_address(&address) {
                continue;
            }

            // Insert basic account information
            self.insert_value(address.into_word());
            self.insert_address_sample(address);
            // Insert push bytes. The cache stores code separately, keyed by code hash.
            if let Some(Some(info)) = cache.accounts.get(&address) {
                self.insert_push_bytes_values(&address, info, || {
                    info.code.as_ref().or_else(|| cache.contracts.get(&info.code_hash)).cloned()
                });
            }
            // Insert storage values.
            if self.config.include_storage
                && let Some(storage) = cache.storage.get(&address)
            {
                // Sort storage values before inserting to ensure deterministic dictionary.
                let mut values = storage.slots.iter().collect::<Vec<_>>();
                values.sort_unstable_by_key(|(slot, _)| **slot);
                for (slot, value) in values {
                    self.insert_storage_value(slot, value, None);
                }
            }
        }

        // We need at least some state data if DB is empty,
        // otherwise we can't select random data for state fuzzing.
        if self.values().is_empty() {
            // Prefill with a random address.
            self.insert_value(Address::random().into_word());
        }

        // Record number of values and addresses inserted from db to be used for reverting at the
        // end of each run.
        self.db_state_values = self.state_values.len();
        self.db_addresses = self.addresses.len();
        self.db_push_bytecode_hashes = self.push_bytecode_hashes.len();
    }

    /// Insert values collected from call result into fuzz dictionary.
    fn insert_result_values(
        &mut self,
        function: Option<&Function>,
        result: &Bytes,
        run_depth: u32,
    ) {
        if let Some(function) = function
            && !function.outputs.is_empty()
        {
            // Decode result and collect samples to be used in subsequent fuzz runs.
            if let Ok(decoded_result) = function.abi_decode_output(result) {
                self.insert_sample_values(decoded_result, run_depth);
            }
        }
    }

    /// Insert values from call log topics and data into fuzz dictionary.
    ///
    /// Each log is decoded with the ABI of the targeted contract that emitted it, then with the
    /// called contract's, then with any other targeted contract's, so typed values (including
    /// whole structs) from events emitted by nested calls are not lost to raw-word fallback.
    fn insert_logs_values(
        &mut self,
        target_contract: Option<&TargetedContract>,
        targets: &TargetedContracts,
        logs: &[Log],
        run_depth: u32,
    ) {
        let mut samples = Vec::new();
        // Decode logs with known events and collect samples from indexed fields and event body.
        for log in logs {
            let emitter = targets.get(&log.address);
            let log_decoded = emitter
                .into_iter()
                .chain(target_contract)
                .chain(targets.values())
                .any(|contract| Self::decode_log_with_contract(contract, log, &mut samples));

            // If we weren't able to decode event then we insert raw data in fuzz dictionary.
            if !log_decoded {
                for &topic in log.topics() {
                    self.insert_value(topic);
                }
                let (chunks, rem) = log.data.data.as_chunks::<32>();
                for chunk in chunks {
                    self.insert_value((*chunk).into());
                }
                if !rem.is_empty() {
                    self.insert_value(B256::right_padding_from(rem));
                }
            }
        }

        // Insert samples collected from current call in fuzz dictionary.
        if !samples.is_empty() {
            self.insert_sample_values(samples, run_depth);
        }
    }

    fn decode_log_with_contract(
        contract: &TargetedContract,
        log: &Log,
        samples: &mut Vec<DynSolValue>,
    ) -> bool {
        let matched_events = log
            .topics()
            .first()
            .and_then(|selector| {
                contract.event_lookup.by_topic(selector, log.topics().len().saturating_sub(1))
            })
            .unwrap_or(&[]);
        Self::decode_log_events(matched_events, contract.event_lookup.anonymous(), log, samples)
    }

    fn decode_log_events(
        matched_events: &[TargetedContractEvent],
        anonymous_events: &[TargetedContractEvent],
        log: &Log,
        samples: &mut Vec<DynSolValue>,
    ) -> bool {
        let mut matched = matched_events.iter().peekable();
        let mut anonymous = anonymous_events.iter().peekable();
        while matched.peek().is_some() || anonymous.peek().is_some() {
            let event = match (matched.peek(), anonymous.peek()) {
                (Some(matched_event), Some(anonymous_event)) => {
                    if matched_event.order() < anonymous_event.order() {
                        matched.next().unwrap()
                    } else {
                        anonymous.next().unwrap()
                    }
                }
                (Some(_), None) => matched.next().unwrap(),
                (None, Some(_)) => anonymous.next().unwrap(),
                (None, None) => unreachable!(),
            };
            if let Ok(decoded_event) = event.event().decode_log(log) {
                samples.extend(decoded_event.indexed);
                samples.extend(decoded_event.body);
                return true;
            }
        }
        false
    }

    /// Insert values from the accounts and storage loaded by a call into fuzz dictionary.
    /// These values are removed at the end of current run.
    fn insert_new_state_values<'a>(
        &mut self,
        state_changes: impl IntoIterator<Item = AccountChanges<'a>>,
        load_code: impl Fn(B256) -> DbResult<Bytecode>,
        targets: &TargetedContracts,
    ) {
        // Sort accounts before inserting to ensure deterministic dictionary.
        let mut accounts = state_changes.into_iter().collect::<Vec<_>>();
        accounts.sort_unstable_by_key(|changes| changes.address);
        for changes in accounts {
            let address = &changes.address;
            if is_history_storage_address(address) {
                continue;
            }

            // Insert basic account information.
            self.insert_value(address.into_word());
            self.insert_address_sample(*address);
            // Insert push bytes.
            if let Some(info) = changes.current {
                self.insert_push_bytes_values(address, info, || match changes.code {
                    Some((_, code)) => Some(code.clone()),
                    None => load_code(info.code_hash)
                        .inspect_err(|error| warn!(%address, %error, "failed to load code"))
                        .ok(),
                });
            }
            // Insert storage values.
            let storage = &changes.storage.slots;
            if self.config.include_storage && !storage.is_empty() {
                let slot_identifier_key = targets.get(address).and_then(|contract| {
                    contract.storage_layout.as_ref().map(|layout| {
                        let key = Arc::as_ptr(layout) as usize;
                        self.slot_identifiers
                            .entry(key)
                            .or_insert_with(|| SlotIdentifier::new(Arc::clone(layout)));
                        key
                    })
                });
                // Sort storage values before inserting to ensure deterministic dictionary.
                let mut storage = storage.iter().collect::<Vec<_>>();
                storage.sort_unstable_by_key(|(slot, _)| **slot);
                for (slot, value) in storage {
                    let value = value.value.current;
                    let slot_info = slot_identifier_key.and_then(|key| {
                        let slot = B256::from(*slot);
                        let value_word = B256::from(value);
                        // A dynamic array's slot, also as an element of a fixed array, holds its
                        // length, which no parameter samples by the array type, so keep it untyped.
                        // So is a slot packing several array elements, which decodes as an array of
                        // them and is no sample of one.
                        self.identify_storage_slot(key, slot).filter(|slot_info| {
                            let mut ty = &slot_info.slot_type.dyn_sol_type;
                            while let DynSolType::FixedArray(inner, _) = ty {
                                ty = inner;
                            }
                            !matches!(ty, DynSolType::Array(_))
                                && slot_info.decode(value_word).is_some_and(|value| {
                                    !matches!(value, DynSolValue::FixedArray(_))
                                })
                        })
                    });
                    self.insert_storage_value(slot, &value, slot_info.as_deref());
                }
            }
        }
    }

    fn identify_storage_slot(&mut self, key: usize, slot: B256) -> Option<Arc<SlotInfo>> {
        let cache_key = (key, slot);
        if let Some(slot_info) = self.slot_info_cache.get(&cache_key) {
            return slot_info.clone();
        }

        let slot_info = self
            .slot_identifiers
            .get(&key)
            .and_then(|identifier| identifier.identify(&slot, None))
            .map(Arc::new);
        if self.slot_info_cache.len() < MAX_SLOT_INFO_CACHE_ENTRIES {
            self.slot_info_cache.insert(cache_key, slot_info.clone());
        }
        slot_info
    }

    /// Insert values from push bytes into fuzz dictionary.
    /// Values are collected only once for a given bytecode, and `code` is not called again for it.
    /// If values are newly collected then they are removed at the end of current run.
    fn insert_push_bytes_values(
        &mut self,
        address: &Address,
        account_info: &AccountInfo,
        code: impl FnOnce() -> Option<Bytecode>,
    ) {
        if !self.config.include_push_bytes || account_info.is_empty_code_hash() {
            return;
        }

        self.insert_address(*address);
        if self.values_full() || self.push_bytecode_hashes.contains(&account_info.code_hash) {
            return;
        }
        if let Some(code) = code() {
            self.push_bytecode_hashes.insert(account_info.code_hash);
            self.collect_push_bytes(ignore_metadata_hash(code.original_byte_slice()));
        }
    }

    fn collect_push_bytes(&mut self, code: &[u8]) {
        let len = code.len().min(PUSH_BYTE_ANALYSIS_LIMIT);
        let code = &code[..len];
        let mut seen = HashSet::default();
        for inst in InstIter::new(code) {
            if self.values_full() {
                break;
            }
            // Don't add 0 to the dictionary as it's already present.
            if !inst.immediate.is_empty()
                && let Some(push_value) = U256::try_from_be_slice(inst.immediate)
                && !push_value.is_zero()
            {
                self.insert_push_value_u256(push_value, &mut seen);
            }
        }
    }

    /// Insert values from single storage slot and storage value into fuzz dictionary.
    /// Uses [`SlotIdentifier`] to identify storage slots types.
    fn insert_storage_value(&mut self, slot: &U256, value: &U256, slot_info: Option<&SlotInfo>) {
        let slot = B256::from(*slot);
        let value_word = B256::from(*value);

        // Always insert the slot itself
        self.insert_value(slot);

        if let Some(slot_info) = slot_info {
            trace!(?slot_info, "inserting typed storage value");
            if !self.samples_seeded {
                self.seed_samples();
            }
            self.sample_values
                .entry(slot_info.slot_type.dyn_sol_type.clone())
                .or_default()
                .insert(value_word);
        } else {
            self.insert_value_u256(*value);
        }
    }

    /// Insert address into fuzz dictionary.
    /// If address is newly collected then it is removed by index at the end of current run.
    fn insert_address(&mut self, address: Address) {
        if self.addresses.len() < self.config.max_fuzz_dictionary_addresses {
            self.addresses.insert(address);
        }
    }

    /// Insert raw value into fuzz dictionary.
    ///
    /// If value is newly collected then it is removed by index at the end of current run.
    ///
    /// Returns true if the value was inserted.
    fn insert_value(&mut self, value: B256) -> bool {
        let insert = !self.values_full();
        if insert {
            let new_value = self.state_values.insert(value);
            let counter = if new_value { &mut self.misses } else { &mut self.hits };
            *counter += 1;
        }
        insert
    }

    /// Insert a persistent value that survives `revert()` across invariant runs.
    /// Used for trace-cmp operands that should compound over time.
    fn insert_persistent_value(&mut self, value: B256) {
        if self.persistent_values.len() >= MAX_PERSISTENT_VALUES {
            return;
        }
        if !self.persistent_values.insert(value) {
            return;
        }
        // `revert()` truncates `state_values` down to the first `db_state_values` entries, so the
        // value must be placed inside that prefix; a plain `insert` appends past it and would be
        // truncated at the end of the run.
        match self.state_values.get_index_of(&value) {
            // Already inside the persisted prefix.
            Some(index) if index < self.db_state_values => {}
            // Collected as an ephemeral value earlier in this run: move it into the prefix.
            Some(index) => {
                self.state_values.move_index(index, self.db_state_values);
                self.db_state_values += 1;
            }
            None => {
                self.state_values.shift_insert(self.db_state_values, value);
                self.db_state_values += 1;
            }
        }
    }

    /// Insert a typed trace-cmp value into the `sample_values` map.
    /// Maps sancov width to `DynSolType` buckets and promotes to larger types.
    fn insert_typed_cmp_value(&mut self, width: u8, value: B256) {
        if !self.samples_seeded {
            self.seed_samples();
        }

        const MAX_TYPED_CMP_PER_BUCKET: usize = 1024;

        let native_type = match width {
            8 => DynSolType::Uint(8),
            16 => DynSolType::Uint(16),
            32 => DynSolType::Uint(32),
            64 => DynSolType::Uint(64),
            _ => DynSolType::Uint(256),
        };

        let insert = |map: &mut HashMap<DynSolType, B256IndexSet>, ty: DynSolType, val: B256| {
            let bucket = map.entry(ty).or_default();
            if bucket.len() < MAX_TYPED_CMP_PER_BUCKET {
                bucket.insert(val);
            }
        };

        insert(&mut self.sample_values, native_type, value);

        if width <= 64 {
            insert(&mut self.sample_values, DynSolType::Uint(128), value);
            insert(&mut self.sample_values, DynSolType::Uint(256), value);
            insert(&mut self.sample_values, DynSolType::Int(256), value);
        }
    }

    /// Insert the address of an account the campaign touched as a typed `address` sample.
    ///
    /// The address also lives in the untyped value pool, but `address` parameters only reach it
    /// there in the share of picks that falls on the untyped pool. Samples are not reverted at the
    /// end of a run, so addresses that a reverted call created stay available.
    fn insert_address_sample(&mut self, address: Address) {
        if !self.samples_seeded {
            self.seed_samples();
        }
        let bucket = self.sample_values.entry(DynSolType::Address).or_default();
        if bucket.len() < MAX_ADDRESS_SAMPLES {
            bucket.insert(address.into_word());
        }
    }

    fn insert_value_u256(&mut self, value: U256) -> bool {
        // Also add the value below and above the push value to the dictionary.
        let one = U256::ONE;
        let mut inserted = self.insert_value(value.into());
        if !self.values_full() {
            inserted |= self.insert_value((value.wrapping_sub(one)).into());
        }
        if !self.values_full() {
            inserted |= self.insert_value((value.wrapping_add(one)).into());
        }
        inserted
    }

    fn insert_push_value_u256(&mut self, value: U256, seen: &mut HashSet<B256>) -> bool {
        // Also add the value below and above the push value to the dictionary.
        let one = U256::ONE;
        let mut inserted = false;
        for value in [value, value.wrapping_sub(one), value.wrapping_add(one)] {
            if self.values_full() {
                break;
            }
            let value = value.into();
            if seen.insert(value) {
                inserted |= self.insert_value(value);
            }
        }
        inserted
    }

    fn values_full(&self) -> bool {
        self.state_values.len() >= self.config.max_fuzz_dictionary_values
    }

    /// Insert sample values that are reused across multiple runs.
    /// The number of samples is limited to invariant run depth.
    /// If collected samples limit is reached then values are inserted as regular values.
    pub fn insert_sample_values(
        &mut self,
        sample_values: impl IntoIterator<Item = DynSolValue>,
        limit: u32,
    ) {
        if !self.samples_seeded {
            self.seed_samples();
        }
        for sample in sample_values {
            self.insert_sample_value(&sample, limit);
        }
    }

    /// Inserts one decoded value. Composite values are recorded whole under their canonical type
    /// and their nested values are recorded recursively, so every leaf also feeds its own typed
    /// bucket instead of being dropped.
    fn insert_sample_value(&mut self, sample: &DynSolValue, limit: u32) {
        match sample {
            DynSolValue::Tuple(inner)
            | DynSolValue::Array(inner)
            | DynSolValue::FixedArray(inner)
            | DynSolValue::CustomStruct { tuple: inner, .. } => {
                for value in inner {
                    self.insert_sample_value(value, limit);
                }
                self.insert_composite_value(sample, limit);
            }
            DynSolValue::Bytes(bytes) => {
                if bytes.len() <= MAX_COMPOSITE_BYTES_LEN {
                    self.insert_composite_value(sample, limit);
                }
            }
            DynSolValue::String(string) => {
                if string.len() <= MAX_COMPOSITE_BYTES_LEN {
                    self.insert_composite_value(sample, limit);
                }
            }
            _ => {
                let (Some(sample_type), Some(sample_value)) = (sample.as_type(), sample.as_word())
                else {
                    return;
                };
                let learned = self.learned_samples.entry(sample_type.clone()).or_default();
                if *learned < limit as usize {
                    if self.sample_values.entry(sample_type).or_default().insert(sample_value) {
                        *learned += 1;
                    }
                } else {
                    // Insert as state value (will be removed at the end of the run).
                    self.insert_value(sample_value);
                }
            }
        }
    }

    /// Records a whole composite value under its canonical ABI type, evicting the oldest entry
    /// of that type once `limit` entries are stored.
    fn insert_composite_value(&mut self, value: &DynSolValue, limit: u32) {
        // A value whose type depends on an empty dynamic array has no element type to key on.
        let Some(ty) = value.as_type().map(canonical_type) else { return };
        let key = keccak256(value.abi_encode());
        let values = self.composite_values.entry(ty).or_default();
        if values.contains_key(&key) {
            return;
        }
        if values.len() >= (limit as usize).max(1) {
            values.shift_remove_index(0);
        }
        values.insert(key, value.clone());
    }

    /// Returns whole composite values previously observed for the given type.
    #[inline]
    pub fn composite_samples(
        &self,
        param_type: &DynSolType,
    ) -> Option<&IndexMap<B256, DynSolValue>> {
        self.composite_values.get(param_type).filter(|values| !values.is_empty())
    }

    pub const fn values(&self) -> &B256IndexSet {
        &self.state_values
    }

    pub fn len(&self) -> usize {
        self.state_values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.state_values.is_empty()
    }

    /// Returns sample values for a given type, checking both runtime samples and literals.
    ///
    /// Before `seed_samples()` is called, checks both `literal_values` and `sample_values`
    /// separately. After seeding, all literal values are merged into `sample_values`.
    #[inline]
    pub fn samples(&self, param_type: &DynSolType) -> Option<&B256IndexSet> {
        // If not seeded yet, return literals
        if !self.samples_seeded {
            return self.literal_values.get().words.get(param_type);
        }

        self.sample_values.get(param_type)
    }

    /// Returns the collected literal strings, triggering initialization if needed.
    #[inline]
    pub fn ast_strings(&self) -> &IndexSet<String> {
        &self.literal_values.get().strings
    }

    /// Returns the collected literal bytes (hex strings), triggering initialization if needed.
    #[inline]
    pub fn ast_bytes(&self) -> &IndexSet<Bytes> {
        &self.literal_values.get().bytes
    }

    #[inline]
    pub const fn addresses(&self) -> &AddressIndexSet {
        &self.addresses
    }

    /// Revert values and addresses collected during the run by truncating to initial db len.
    pub fn revert(&mut self) {
        self.state_values.truncate(self.db_state_values);
        self.addresses.truncate(self.db_addresses);
        self.push_bytecode_hashes.truncate(self.db_push_bytecode_hashes);
    }

    pub fn log_stats(&self) {
        trace!(
            addresses.len = self.addresses.len(),
            sample.len = self.sample_values.len(),
            state.len = self.state_values.len(),
            state.misses = self.misses,
            state.hits = self.hits,
            "FuzzDictionary stats",
        );
    }

    #[cfg(test)]
    /// Test-only helper to seed the dictionary with literal values.
    pub(crate) fn seed_literals(&mut self, map: super::LiteralMaps) {
        self.literal_values.set(map);
    }
}

/// Returns the type with every struct replaced by its plain tuple, which is how ABI function
/// parameters resolve, so values decoded with struct names still match parameter types.
fn canonical_type(ty: DynSolType) -> DynSolType {
    match ty {
        DynSolType::CustomStruct { tuple, .. } | DynSolType::Tuple(tuple) => {
            DynSolType::Tuple(tuple.into_iter().map(canonical_type).collect())
        }
        DynSolType::Array(inner) => DynSolType::Array(Box::new(canonical_type(*inner))),
        DynSolType::FixedArray(inner, size) => {
            DynSolType::FixedArray(Box::new(canonical_type(*inner)), size)
        }
        ty => ty,
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::strategies::LiteralMaps;
    use alloy_json_abi::{Event, JsonAbi};
    use foundry_compilers::artifacts::{Storage, StorageLayout, StorageType};
    use foundry_evm_core::eip2935::HISTORY_STORAGE_ADDRESS;

    fn account_with_code(raw: &'static [u8]) -> AccountInfo {
        AccountInfo::default().with_code(Bytecode::new_raw(Bytes::from_static(raw)))
    }

    #[test]
    fn log_decoding_preserves_anonymous_event_priority() {
        let mut abi = JsonAbi::new();
        let anonymous_event =
            Event::parse("event AEvent(bytes32 indexed topic, uint256 value) anonymous").unwrap();
        let matched_event = Event::parse("event ZEvent(uint256 value)").unwrap();
        let selector = matched_event.selector();
        abi.events.entry(anonymous_event.name.clone()).or_default().push(anonymous_event);
        abi.events.entry(matched_event.name.clone()).or_default().push(matched_event);
        let contract = TargetedContract::new("Target".to_string(), abi);
        let matched_events = contract.event_lookup.by_topic(&selector, 0).unwrap();
        let word: B256 = U256::from(42).into();
        let log = Log::new_unchecked(Address::ZERO, vec![selector], Bytes::from(word));
        let mut samples = Vec::new();

        assert!(FuzzDictionary::decode_log_events(
            matched_events,
            contract.event_lookup.anonymous(),
            &log,
            &mut samples,
        ));

        assert_eq!(samples.len(), 2);
        assert_eq!(samples[0], DynSolValue::FixedBytes(selector, 32));
        assert_eq!(samples[1], DynSolValue::Uint(U256::from(42), 256));
    }

    #[test]
    fn push_byte_collection_stops_when_dictionary_is_full() {
        let mut dictionary = FuzzDictionary::new(FuzzDictionaryConfig {
            max_fuzz_dictionary_values: 3,
            ..Default::default()
        });

        dictionary.collect_push_bytes(&[0x60, 0x01, 0x60, 0x03]);

        assert_eq!(dictionary.len(), 3);
        assert!(dictionary.state_values.contains(&B256::ZERO));
        assert!(dictionary.state_values.contains(&B256::with_last_byte(1)));
        assert!(dictionary.state_values.contains(&B256::with_last_byte(2)));
        assert!(!dictionary.state_values.contains(&B256::with_last_byte(3)));
    }

    #[test]
    fn zero_value_capacity_keeps_only_required_seed() {
        let mut dictionary = FuzzDictionary::new(FuzzDictionaryConfig {
            max_fuzz_dictionary_values: 0,
            ..Default::default()
        });

        assert_eq!(dictionary.config.max_fuzz_dictionary_values, 1);
        assert_eq!(dictionary.state_values.as_slice(), &[B256::ZERO]);
        assert!(!dictionary.insert_value(B256::with_last_byte(1)));
        assert_eq!(dictionary.state_values.as_slice(), &[B256::ZERO]);
    }

    #[test]
    fn duplicate_push_values_in_same_bytecode_are_collected_once() {
        let mut dictionary = FuzzDictionary::default();

        dictionary.collect_push_bytes(&[0x60, 0x01, 0x60, 0x01]);

        assert!(dictionary.state_values.contains(&B256::ZERO));
        assert!(dictionary.state_values.contains(&B256::with_last_byte(1)));
        assert!(dictionary.state_values.contains(&B256::with_last_byte(2)));
        assert_eq!(dictionary.hits, 1);
    }

    #[test]
    fn duplicate_bytecode_push_bytes_are_collected_once() {
        let mut dictionary = FuzzDictionary::default();
        let account = account_with_code(&[0x60, 0x01]);

        dictionary.insert_push_bytes_values(&Address::repeat_byte(0x11), &account, || {
            account.code.clone()
        });
        let hits_after_first_scan = dictionary.hits;

        dictionary.insert_push_bytes_values(&Address::repeat_byte(0x22), &account, || {
            account.code.clone()
        });

        assert_eq!(dictionary.push_bytecode_hashes.len(), 1);
        assert_eq!(dictionary.addresses.len(), 2);
        assert_eq!(dictionary.hits, hits_after_first_scan);
    }

    #[test]
    fn same_address_with_new_bytecode_is_scanned_again() {
        let mut dictionary = FuzzDictionary::default();
        let address = Address::repeat_byte(0x22);

        for account in [account_with_code(&[0x60, 0x01]), account_with_code(&[0x60, 0x04])] {
            dictionary.insert_push_bytes_values(&address, &account, || account.code.clone());
        }

        assert_eq!(dictionary.addresses.len(), 1);
        assert_eq!(dictionary.push_bytecode_hashes.len(), 2);
        assert!(dictionary.state_values.contains(&B256::with_last_byte(1)));
        assert!(dictionary.state_values.contains(&B256::with_last_byte(4)));
    }

    #[test]
    fn no_code_account_does_not_block_later_push_byte_scan() {
        let mut dictionary = FuzzDictionary::default();
        let address = Address::repeat_byte(0x33);
        let account_without_code = AccountInfo { code: None, ..Default::default() };

        dictionary.insert_push_bytes_values(&address, &account_without_code, || None);

        assert!(!dictionary.addresses.contains(&address));
        assert_eq!(dictionary.push_bytecode_hashes.len(), 0);

        let account = account_with_code(&[0x60, 0x04]);
        dictionary.insert_push_bytes_values(&address, &account, || account.code.clone());

        assert!(dictionary.addresses.contains(&address));
        assert_eq!(dictionary.push_bytecode_hashes.len(), 1);
        assert!(dictionary.state_values.contains(&B256::with_last_byte(4)));
    }

    #[test]
    fn revert_removes_runtime_bytecode_scan_cache() {
        let mut dictionary = FuzzDictionary::default();
        dictionary.db_state_values = dictionary.state_values.len();
        dictionary.db_addresses = dictionary.addresses.len();
        dictionary.db_push_bytecode_hashes = dictionary.push_bytecode_hashes.len();

        let account = account_with_code(&[0x60, 0x01]);
        dictionary.insert_push_bytes_values(&Address::repeat_byte(0x11), &account, || {
            account.code.clone()
        });
        assert_eq!(dictionary.push_bytecode_hashes.len(), 1);

        dictionary.revert();
        assert_eq!(dictionary.push_bytecode_hashes.len(), 0);

        dictionary.insert_push_bytes_values(&Address::repeat_byte(0x22), &account, || {
            account.code.clone()
        });
        assert_eq!(dictionary.push_bytecode_hashes.len(), 1);
        assert!(dictionary.state_values.contains(&B256::with_last_byte(1)));
    }

    #[test]
    fn persistent_value_survives_revert() {
        let mut dictionary = FuzzDictionary::default();
        dictionary.db_state_values = dictionary.state_values.len();

        let ephemeral = B256::from(U256::from(0xbeef_u64));
        let persistent = B256::from(U256::from(0xcafe_u64));
        dictionary.insert_value(ephemeral);
        dictionary.insert_persistent_value(persistent);

        dictionary.revert();

        assert!(dictionary.state_values.contains(&persistent));
        assert!(!dictionary.state_values.contains(&ephemeral));
        assert!(dictionary.db_state_values <= dictionary.state_values.len());

        // Values already inside the persisted prefix are left untouched.
        let watermark = dictionary.db_state_values;
        let len = dictionary.state_values.len();
        dictionary.insert_persistent_value(B256::ZERO);
        assert_eq!(dictionary.db_state_values, watermark);
        assert_eq!(dictionary.state_values.len(), len);
    }

    #[test]
    fn persistent_value_promotes_existing_ephemeral() {
        let mut dictionary = FuzzDictionary::default();
        dictionary.db_state_values = dictionary.state_values.len();

        let ephemeral = B256::from(U256::from(0xbeef_u64));
        let value = B256::from(U256::from(0xdead_u64));
        dictionary.insert_value(ephemeral);
        dictionary.insert_value(value);
        dictionary.insert_persistent_value(value);

        dictionary.revert();

        assert!(dictionary.state_values.contains(&value));
        assert!(!dictionary.state_values.contains(&ephemeral));
        assert!(dictionary.db_state_values <= dictionary.state_values.len());
    }

    #[test]
    fn history_storage_account_is_excluded_from_initial_dictionary() {
        let mut db = InMemoryDB::default();
        let code = Bytecode::new_raw(Bytes::from_static(&[0x61, 0x01, 0x23, 0x00]));
        db.insert_account_info(&HISTORY_STORAGE_ADDRESS, AccountInfo::default().with_code(code));
        db.insert_account_storage(
            &HISTORY_STORAGE_ADDRESS,
            &U256::from(7),
            &U256::from(0xdead_u64),
        );

        let state = EvmFuzzState::new(&[], &db, FuzzDictionaryConfig::default(), None);

        state.with_dictionary(|dict| {
            assert!(!dict.values().contains(&HISTORY_STORAGE_ADDRESS.into_word()));
            assert!(!dict.values().contains(&B256::from(U256::from(0x123))));
            assert!(!dict.values().contains(&B256::with_last_byte(7)));
            assert!(!dict.values().contains(&B256::from(U256::from(0xdead_u64))));
        });
    }

    #[test]
    fn db_seed_reads_cached_code_and_storage_only_accounts() {
        let (contract, storage_only) = (Address::repeat_byte(0x11), Address::repeat_byte(0x22));
        let mut db = InMemoryDB::default();
        // The cache moves the code into its contracts map.
        db.insert_account_info(&contract, account_with_code(&[0x61, 0x01, 0x23, 0x00]));
        db.insert_account_storage(&storage_only, &U256::from(7), &U256::from(0xdead_u64));

        let state = EvmFuzzState::new(&[], &db, FuzzDictionaryConfig::default(), None);

        state.with_dictionary(|dict| {
            for value in [
                contract.into_word(),
                B256::from(U256::from(0x123)),
                storage_only.into_word(),
                B256::with_last_byte(7),
                B256::from(U256::from(0xdead_u64)),
            ] {
                assert!(dict.values().contains(&value), "{value}");
            }
            assert_eq!(dict.addresses().iter().copied().collect::<Vec<_>>(), [contract]);
        });
    }

    #[test]
    fn call_values_come_from_loaded_accounts_and_storage() {
        let address = Address::repeat_byte(0x11);
        let mut state = evm2::evm::PendingState::default();
        let account = account_with_code(&[0x61, 0x01, 0x23, 0x00]);
        // The changes of a loaded account hold its code only by hash.
        let info = AccountInfo { code: None, ..account.clone() };
        state.insert_account(address, Some(info.clone()), Some(info));
        state.insert_storage(address, U256::from(7), U256::ZERO, U256::from(0xbeef_u64));
        let mut dictionary = FuzzDictionary::default();

        dictionary.insert_new_state_values(
            state.account_changes(),
            |code_hash| {
                assert_eq!(code_hash, account.code_hash);
                Ok(account.code.clone().unwrap())
            },
            &TargetedContracts::new(),
        );

        for value in [
            address.into_word(),
            B256::from(U256::from(0x123)),
            B256::with_last_byte(7),
            B256::from(U256::from(0xbeef_u64)),
        ] {
            assert!(dictionary.values().contains(&value), "{value}");
        }
        assert!(dictionary.addresses().contains(&address));
    }

    #[test]
    fn worker_modes_share_seed_but_isolate_feedback() {
        let seed = EvmFuzzState::test();
        let readonly = seed.stateless_worker();
        let first = seed.clone().into_invariant();
        let second = seed.into_invariant();
        let transient = B256::from(U256::from(0xdead_u64));
        let persistent = B256::from(U256::from(0xbeef_u64));

        readonly.collect_values([transient]);
        assert!(!readonly.with_dictionary(|dict| dict.state_values.contains(&transient)));

        first.collect_values([transient]);
        first.collect_typed_cmp_values([(8, persistent)]);
        assert!(first.with_dictionary(|dict| dict.state_values.contains(&transient)));
        assert!(!second.with_dictionary(|dict| dict.state_values.contains(&transient)));

        first.revert();
        assert!(!first.with_dictionary(|dict| dict.state_values.contains(&transient)));
        first.with_dictionary(|dict| {
            assert!(dict.state_values.contains(&persistent));
            assert!(dict.persistent_values.contains(&persistent));
            assert!(dict.sample_values[&DynSolType::Uint(8)].contains(&persistent));
        });
    }

    #[test]
    fn new_state_values_are_inserted_in_sorted_order() {
        // Account `i` holds slots `i * 0x100 + j` with values `i * 0x10000 + j * 0x10`, so no
        // address, slot, or value (+/- 1) collides with another.
        let entry =
            |i: u64, j: u64| (U256::from(i * 0x100 + j), U256::from(i * 0x10000 + j * 0x10));
        let address = |i: u64| Address::repeat_byte(i as u8 * 0x11);

        let mut state = evm2::evm::PendingState::default();
        for i in [3, 1, 4, 2] {
            state.insert_account(address(i), None, Some(AccountInfo::default()));
            for j in [3, 1, 2] {
                let (slot, value) = entry(i, j);
                state.insert_storage(address(i), slot, U256::ZERO, value);
            }
        }

        let mut dictionary = FuzzDictionary::default();
        dictionary.insert_new_state_values(
            state.account_changes(),
            |_| unreachable!(),
            &TargetedContracts::new(),
        );

        let mut expected = vec![B256::ZERO];
        for i in 1..=4 {
            expected.push(address(i).into_word());
            for j in 1..=3 {
                let (slot, value) = entry(i, j);
                expected
                    .extend([slot, value, value - U256::ONE, value + U256::ONE].map(B256::from));
            }
        }
        assert_eq!(dictionary.state_values.as_slice(), expected.as_slice());
    }

    #[test]
    fn touched_account_addresses_become_typed_address_samples() {
        let mut state = evm2::evm::PendingState::default();
        for i in 1..=3u8 {
            state.insert_account(Address::repeat_byte(i), None, Some(AccountInfo::default()));
        }

        let mut dictionary = FuzzDictionary::default();
        dictionary.insert_new_state_values(
            state.account_changes(),
            |_| unreachable!(),
            &TargetedContracts::new(),
        );

        let samples = dictionary.samples(&DynSolType::Address).unwrap();
        for i in 1..=3u8 {
            assert!(samples.contains(&Address::repeat_byte(i).into_word()));
        }
        assert!(dictionary.samples(&DynSolType::Uint(256)).is_none_or(|s| s.is_empty()));
    }

    #[test]
    fn dynamic_array_lengths_stay_untyped_storage_values() {
        let storage = |label: &str, slot: &str, ty: &str| Storage {
            ast_id: 1,
            contract: "C".into(),
            label: label.into(),
            offset: 0,
            slot: slot.into(),
            storage_type: ty.into(),
        };
        let ty = |encoding: &str, label: &str, bytes: &str, base: Option<&str>| StorageType {
            encoding: encoding.into(),
            key: None,
            label: label.into(),
            number_of_bytes: bytes.into(),
            value: None,
            other: base.map(|base| ("base".to_string(), base.into())).into_iter().collect(),
        };
        let layout = StorageLayout {
            storage: vec![
                storage("nums", "0", "t_array(t_uint256)dyn_storage"),
                storage("x", "1", "t_uint256"),
                storage("pairs", "2", "t_array(t_array(t_uint256)dyn_storage)2_storage"),
                storage("grid", "4", "t_array(t_array(t_struct(Item))dyn_storage)dyn_storage"),
                storage("packed", "5", "t_array(t_uint128)dyn_storage"),
            ],
            types: [
                (
                    "t_array(t_uint256)dyn_storage".into(),
                    ty("dynamic_array", "uint256[]", "32", Some("t_uint256")),
                ),
                ("t_uint256".into(), ty("inplace", "uint256", "32", None)),
                (
                    "t_array(t_array(t_uint256)dyn_storage)2_storage".into(),
                    ty("inplace", "uint256[][2]", "64", Some("t_array(t_uint256)dyn_storage")),
                ),
                (
                    "t_array(t_array(t_struct(Item))dyn_storage)dyn_storage".into(),
                    ty(
                        "dynamic_array",
                        "struct C.Item[][]",
                        "32",
                        Some("t_array(t_struct(Item))dyn_storage"),
                    ),
                ),
                (
                    "t_array(t_struct(Item))dyn_storage".into(),
                    ty("dynamic_array", "struct C.Item[]", "32", Some("t_struct(Item)")),
                ),
                (
                    "t_array(t_uint128)dyn_storage".into(),
                    ty("dynamic_array", "uint128[]", "32", Some("t_uint128")),
                ),
                ("t_uint128".into(), ty("inplace", "uint128", "16", None)),
            ]
            .into(),
        };
        let address = Address::repeat_byte(0x42);
        let mut contract = TargetedContract::new("C".into(), JsonAbi::default());
        contract.storage_layout = Some(Arc::new(layout));
        let mut targets = TargetedContracts::new();
        targets.insert(address, contract);

        // `nums`, `x`, `pairs[1]`, `grid`, `grid[0]` and `packed[0..1]`.
        let data_start = |slot: u64| Into::<U256>::into(keccak256(B256::from(U256::from(slot))));
        let packed = (U256::from(6) << 128) | U256::from(5);
        let mut state = evm2::evm::PendingState::default();
        state.insert_account(address, None, Some(AccountInfo::default()));
        for (slot, value) in [
            (U256::ZERO, U256::from(5)),
            (U256::ONE, U256::from(7)),
            (U256::from(3), U256::from(9)),
            (U256::from(4), U256::from(15)),
            (data_start(4), U256::from(12)),
            (data_start(5), packed),
        ] {
            state.insert_storage(address, slot, U256::ZERO, value);
        }
        let mut dictionary = FuzzDictionary::default();
        dictionary.insert_new_state_values(state.account_changes(), |_| unreachable!(), &targets);

        // Lengths and their neighbours are sampled for any parameter, like other words.
        for length in [4, 5, 6, 8, 9, 10, 11, 12, 13, 14, 15, 16] {
            assert!(dictionary.values().contains(&B256::from(U256::from(length))), "{length}");
        }
        // So is a slot of packed array elements, which is no sample of one element.
        assert!(dictionary.values().contains(&B256::from(packed)));
        assert!(dictionary.samples(&DynSolType::Uint(128)).is_none_or(|s| s.is_empty()));
        // The account itself is an address sample; storage adds only `x`.
        assert!(
            dictionary
                .sample_values
                .keys()
                .all(|ty| matches!(ty, DynSolType::Address | DynSolType::Uint(256)))
        );
        let uints = dictionary.samples(&DynSolType::Uint(256)).unwrap();
        assert_eq!(uints.iter().copied().collect::<Vec<_>>(), [B256::from(U256::from(7))]);
    }

    #[test]
    fn literals_survive_db_seeding() {
        let word = B256::from(U256::from(154));
        let mut maps = LiteralMaps::default();
        maps.words.entry(DynSolType::Uint(256)).or_default().insert(word);
        let mut literals = LiteralsDictionary::default();
        literals.set(maps);

        let mut db = InMemoryDB::default();
        let account = Address::repeat_byte(0x42);
        db.insert_account_info(&account, AccountInfo::default());

        let state = EvmFuzzState::new(&[], &db, FuzzDictionaryConfig::default(), Some(&literals));
        state.with_dictionary(|dict| {
            assert!(dict.samples(&DynSolType::Uint(256)).unwrap().contains(&word));
            assert!(dict.samples(&DynSolType::Address).unwrap().contains(&account.into_word()));
        });
    }

    fn withdrawal(staker: u8, nonce: u64) -> DynSolValue {
        DynSolValue::Tuple(vec![
            DynSolValue::Address(Address::repeat_byte(staker)),
            DynSolValue::Uint(U256::from(nonce), 256),
            DynSolValue::Tuple(vec![DynSolValue::Uint(U256::from(7), 32), DynSolValue::Bool(true)]),
        ])
    }

    #[test]
    fn struct_samples_are_kept_whole_and_flattened() {
        let mut dictionary = FuzzDictionary::default();
        let value = withdrawal(0x11, 42);
        dictionary.insert_sample_values([value.clone()], 8);

        let ty = value.as_type().unwrap();
        let whole = dictionary.composite_samples(&ty).expect("struct kept whole");
        assert_eq!(whole.values().collect::<Vec<_>>(), vec![&value]);

        let inner_ty = DynSolType::Tuple(vec![DynSolType::Uint(32), DynSolType::Bool]);
        assert!(dictionary.composite_samples(&inner_ty).is_some());

        let addresses = dictionary.samples(&DynSolType::Address).unwrap();
        assert!(addresses.contains(&Address::repeat_byte(0x11).into_word()));
        let uints = dictionary.samples(&DynSolType::Uint(256)).unwrap();
        assert!(uints.contains(&B256::from(U256::from(42))));
    }

    #[test]
    fn named_struct_samples_match_tuple_parameters() {
        let mut dictionary = FuzzDictionary::default();
        let DynSolValue::Tuple(tuple) = withdrawal(0x22, 1) else { unreachable!() };
        let named = DynSolValue::CustomStruct {
            name: "Withdrawal".into(),
            prop_names: vec!["staker".into(), "nonce".into(), "meta".into()],
            tuple,
        };
        dictionary.insert_sample_values([named], 8);

        assert!(dictionary.composite_samples(&withdrawal(0, 0).as_type().unwrap()).is_some());
    }

    #[test]
    fn composite_samples_evict_oldest_when_full() {
        let mut dictionary = FuzzDictionary::default();
        dictionary.insert_sample_values([withdrawal(1, 1), withdrawal(2, 2)], 2);
        dictionary.insert_sample_values([withdrawal(2, 2), withdrawal(3, 3)], 2);

        let ty = withdrawal(0, 0).as_type().unwrap();
        let values = dictionary.composite_samples(&ty).unwrap();
        assert_eq!(
            values.values().cloned().collect::<Vec<_>>(),
            vec![withdrawal(2, 2), withdrawal(3, 3)]
        );
    }

    #[test]
    fn literals_do_not_fill_runtime_sample_cap() {
        let word = |value: u64| B256::from(U256::from(value));
        let mut literals = LiteralMaps::default();
        literals.words.entry(DynSolType::Uint(256)).or_default().extend([1, 2].map(word));
        let mut dictionary = FuzzDictionary::default();
        dictionary.seed_literals(literals);

        dictionary.insert_sample_values(
            [42, 43, 44].map(|value| DynSolValue::Uint(U256::from(value), 256)),
            2,
        );

        let uints = dictionary.samples(&DynSolType::Uint(256)).unwrap();
        assert_eq!(uints.iter().copied().collect::<Vec<_>>(), [1, 2, 42, 43].map(word));
        assert!(dictionary.values().contains(&word(44)));
    }

    #[test]
    fn logs_from_other_targets_decode_with_emitter_abi() {
        let emitter_abi =
            JsonAbi::parse(["event Queued(bytes32 root, (address,uint256,(uint32,bool)) w)"])
                .unwrap();
        let event = emitter_abi.events().next().unwrap().clone();
        let emitter = Address::repeat_byte(0xe0);
        let called = Address::repeat_byte(0xca);

        let mut targets = TargetedContracts::new();
        targets.insert(emitter, TargetedContract::new("Emitter".into(), emitter_abi));
        targets.insert(called, TargetedContract::new("Handler".into(), JsonAbi::default()));

        let value = withdrawal(0x33, 9);
        let data = DynSolValue::Tuple(vec![
            DynSolValue::FixedBytes(B256::repeat_byte(0xaa), 32),
            value.clone(),
        ])
        .abi_encode_params();
        let log = Log::new_unchecked(emitter, vec![event.selector()], data.into());

        let mut dictionary = FuzzDictionary::default();
        dictionary.insert_logs_values(targets.get(&called), &targets, &[log], 8);

        let values = dictionary.composite_samples(&value.as_type().unwrap()).unwrap();
        assert!(values.values().any(|v| *v == value));
    }
}
