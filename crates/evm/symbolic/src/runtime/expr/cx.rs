use super::{hashcons::HashCons, *};
use alloy_primitives::map::DefaultHashBuilder;
use inturn::unsync::Interner;
use std::collections::BTreeMap;

pub(crate) struct SymCx {
    words: HashCons<SymExprKind, SymExprMemo>,
    bools: HashCons<SymBoolExprKind, SymBoolExprMemo>,
    bytes: HashCons<SymBytesKind>,
    symbols: Interner<Symbol, DefaultHashBuilder>,
    replayable_inputs: SymbolicVars,
    /// Whether a `bytes`, `string` or array value only got the default length.
    pub(crate) used_default_length: bool,
    /// Ordered so that the closest hash below a constant is a range lookup.
    concrete_keccak_preimages: BTreeMap<U256, Arc<[SymExpr]>>,
    /// Recorded concrete hashes by their low 160 bits, the address a CREATE2 preimage hashes to.
    concrete_keccak_addresses: HashMap<U256, U256>,
    /// Concrete hashes of the addresses the engine derived, such as those of CREATEs, by those
    /// addresses. The test did not hash them itself, so a collision check takes them for addresses
    /// of unknown origin.
    derived_addresses: HashMap<U256, U256>,
    /// Inputs of the SHA256 precompile calls the run made with concrete input, by their output.
    concrete_sha256_preimages: HashMap<U256, Arc<[SymExpr]>>,
    /// How many byte comparisons compare words of a preimage by their own preimages, nested.
    pub(in crate::runtime::expr) word_eq_depth: usize,
    /// How many more words of preimages the byte comparison in progress may compare as words.
    pub(in crate::runtime::expr) word_eq_budget: usize,
    /// Slots of ERC-7201 namespace members. Their roots derive from a hash, so no folded mapping
    /// entry lands on one.
    namespace_slots: HashSet<U256>,
    /// Storage-read `(address, key)` recorded for each initial symbolic storage symbol.
    storage_read_keys: HashMap<Symbol, (Address, SymExpr)>,
    /// Initial storage symbols of slots the backend has not loaded where, without a fork, it holds
    /// all storage, so their concrete value is zero.
    unloaded_storage_symbols: SymbolicVars,
    cache: SymCxCache,
    /// Solver normalization results for `ite`-containing words, keyed by the input word.
    ///
    /// Keys are strong hash-consed handles, so the map is bounded like the SAT cache.
    solver_normalized_words: HashMap<SymExpr, SymExpr>,
    /// Zero checks of `ite` words that the solver normalization distributed over the arms, or
    /// `None` where it cannot. The flag is set for `!= 0`.
    ///
    /// Bounded like `solver_normalized_words`.
    solver_zero_checks: HashMap<(SymExpr, bool), Option<SymBoolExpr>>,
    /// Results of [`SymExpr::bitwise_bool_word_condition`], keyed by the word.
    ///
    /// Bounded like `solver_normalized_words`.
    bitwise_bool_word_conditions: HashMap<SymExpr, Option<SymBoolExpr>>,
    /// When the current run times out. Solver queries then stop, the time left caps each one, and
    /// the solver normalization leaves the rest of the constraints as they are.
    deadline: Option<Instant>,
    /// Scoped recorder used during cheatcode dispatch to capture the first splittable `Ite`
    /// condition encountered by `PathState::constrained_word`.
    pending_concrete_ite_split: Option<Option<SymBoolExpr>>,
    /// Scoped recorder used during call, create, and cheatcode dispatch to capture all undecided
    /// existing non-created symbolic address aliases for a new address word.
    pending_address_alias_split: Option<Option<(SymExpr, Vec<SymExpr>)>>,
    /// Keys of `symbolic.dynamic_lengths` that set the length of an input.
    used_length_keys: HashSet<String>,
    /// The constraints whose facts a path query built last, with those facts.
    pub(in crate::runtime) constraint_facts: Option<(Box<[SymBoolExpr]>, Arc<ConstraintFacts>)>,
}

pub(crate) struct SavedConcreteSplitRecorder {
    ite: Option<Option<SymBoolExpr>>,
    alias: Option<Option<(SymExpr, Vec<SymExpr>)>>,
}

struct SymCxCache {
    zero: SymExpr,
    one: SymExpr,
    bool_true: SymBoolExpr,
    bool_false: SymBoolExpr,
    bytes_empty: SymBytes,
}

impl SymCx {
    pub(crate) fn new() -> Self {
        let mut words = HashCons::new();
        let zero = SymExpr { kind: words.make(SymExprKind::Const(U256::ZERO)) };
        let one = SymExpr { kind: words.make(SymExprKind::Const(U256::ONE)) };

        let mut bools = HashCons::new();
        let bool_true = SymBoolExpr { kind: bools.make(SymBoolExprKind::Const(true)) };
        let bool_false = SymBoolExpr { kind: bools.make(SymBoolExprKind::Const(false)) };

        let mut bytes = HashCons::new();
        let bytes_empty = SymBytes { kind: bytes.make(SymBytesKind::Concrete(Vec::new())) };

        Self {
            words,
            bools,
            bytes,
            symbols: Interner::with_hasher(DefaultHashBuilder::default()),
            replayable_inputs: SymbolicVars::default(),
            used_default_length: false,
            concrete_keccak_preimages: BTreeMap::new(),
            concrete_keccak_addresses: HashMap::default(),
            derived_addresses: HashMap::default(),
            concrete_sha256_preimages: HashMap::default(),
            word_eq_depth: 0,
            word_eq_budget: 0,
            namespace_slots: HashSet::default(),
            storage_read_keys: HashMap::default(),
            unloaded_storage_symbols: SymbolicVars::default(),
            cache: SymCxCache { zero, one, bool_true, bool_false, bytes_empty },
            solver_normalized_words: HashMap::default(),
            solver_zero_checks: HashMap::default(),
            bitwise_bool_word_conditions: HashMap::default(),
            deadline: None,
            pending_concrete_ite_split: None,
            pending_address_alias_split: None,
            used_length_keys: HashSet::default(),
            constraint_facts: None,
        }
    }

    pub(in crate::runtime) fn mk_expr_kind(&mut self, expr: SymExprKind) -> SymExpr {
        SymExpr { kind: self.words.make_with(expr, SymExprMemo::new) }
    }

    pub(in crate::runtime) fn mk_bool_kind(&mut self, expr: SymBoolExprKind) -> SymBoolExpr {
        SymBoolExpr { kind: self.bools.make_with(expr, SymBoolExprMemo::new) }
    }

    pub(in crate::runtime) fn mk_bytes_kind(&mut self, bytes: SymBytesKind) -> SymBytes {
        if matches!(&bytes, SymBytesKind::Concrete(bytes) if bytes.is_empty()) {
            return self.cache.bytes_empty.clone();
        }
        SymBytes { kind: self.bytes.make(bytes) }
    }

    pub(in crate::runtime::expr) fn cached_zero(&self) -> SymExpr {
        self.cache.zero.clone()
    }

    pub(in crate::runtime::expr) fn cached_one(&self) -> SymExpr {
        self.cache.one.clone()
    }

    pub(in crate::runtime::expr) fn cached_bool(&self, value: bool) -> SymBoolExpr {
        if value { self.cache.bool_true.clone() } else { self.cache.bool_false.clone() }
    }

    pub(crate) fn intern(&mut self, name: &str) -> Symbol {
        self.symbols.intern_mut(name)
    }

    pub(crate) fn symbol_name(&self, symbol: Symbol) -> &str {
        self.symbols.resolve(symbol)
    }

    pub(crate) fn mark_replayable_input(&mut self, symbol: Symbol) {
        self.replayable_inputs.insert(symbol);
    }

    pub(crate) fn is_replayable_input(&self, symbol: Symbol) -> bool {
        self.replayable_inputs.contains(&symbol)
    }

    pub(crate) fn mark_used_length_key(&mut self, key: &str) {
        if !self.used_length_keys.contains(key) {
            self.used_length_keys.insert(key.to_string());
        }
    }

    pub(crate) fn is_used_length_key(&self, key: &str) -> bool {
        self.used_length_keys.contains(key)
    }

    pub(in crate::runtime) fn record_concrete_keccak_preimage(
        &mut self,
        hash: U256,
        bytes: Arc<[SymExpr]>,
    ) {
        self.concrete_keccak_preimages.entry(hash).or_insert(bytes);
        let address = hash & ((U256::ONE << 160) - U256::ONE);
        self.concrete_keccak_addresses.entry(address).or_insert(hash);
    }

    /// Records the preimage of a concrete address the engine derived, `hash` cut to its low 160
    /// bits.
    pub(crate) fn record_derived_address_preimage(&mut self, hash: U256, bytes: Arc<[SymExpr]>) {
        self.concrete_keccak_preimages.entry(hash).or_insert(bytes);
        self.derived_addresses.insert(hash & ((U256::ONE << 160) - U256::ONE), hash);
    }

    pub(in crate::runtime::expr) fn concrete_keccak_preimage(
        &self,
        hash: U256,
    ) -> Option<Arc<[SymExpr]>> {
        self.concrete_keccak_preimages.get(&hash).cloned()
    }

    pub(crate) fn record_concrete_sha256_preimage(&mut self, hash: U256, bytes: Arc<[SymExpr]>) {
        self.concrete_sha256_preimages.entry(hash).or_insert(bytes);
    }

    pub(crate) fn has_concrete_sha256_preimage(&self, hash: U256) -> bool {
        self.concrete_sha256_preimages.contains_key(&hash)
    }

    pub(in crate::runtime::expr) fn concrete_sha256_preimage(
        &self,
        hash: U256,
    ) -> Option<Arc<[SymExpr]>> {
        self.concrete_sha256_preimages.get(&hash).cloned()
    }

    /// Returns a recorded concrete hash whose low 160 bits are `address`.
    pub(in crate::runtime) fn concrete_keccak_with_address(&self, address: U256) -> Option<U256> {
        self.concrete_keccak_addresses.get(&address).copied()
    }

    /// Returns the hash that `address` is the low 160 bits of, if the run hashed the address or
    /// the engine derived it.
    pub(in crate::runtime::expr) fn concrete_address_hash(&self, address: U256) -> Option<U256> {
        self.concrete_keccak_with_address(address)
            .or_else(|| self.derived_addresses.get(&address).copied())
    }

    /// Returns the closest recorded concrete hash below `value` that `value` is a storage layout
    /// offset from, so a folded `keccak(..) + offset` constant keeps its hash base.
    pub(in crate::runtime) fn concrete_keccak_base(
        &self,
        value: U256,
        offset_bits: usize,
    ) -> Option<U256> {
        let (&hash, _) = self.concrete_keccak_preimages.range(..=value).next_back()?;
        (value - hash < U256::ONE << offset_bits).then_some(hash)
    }

    pub(in crate::runtime) fn record_namespace_slots(
        &mut self,
        slots: impl IntoIterator<Item = U256>,
    ) {
        self.namespace_slots.extend(slots);
    }

    /// Returns whether `slot` is the slot of an ERC-7201 namespace member of a deployed contract.
    pub(in crate::runtime) fn is_namespace_slot(&self, slot: U256) -> bool {
        self.namespace_slots.contains(&slot)
    }

    pub(in crate::runtime) fn record_storage_read(
        &mut self,
        symbol: Symbol,
        address: Address,
        key: SymExpr,
    ) {
        self.storage_read_keys.entry(symbol).or_insert((address, key));
    }

    pub(in crate::runtime) fn storage_read(&self, symbol: Symbol) -> Option<(Address, &SymExpr)> {
        self.storage_read_keys.get(&symbol).map(|(address, key)| (*address, key))
    }

    pub(in crate::runtime) fn has_storage_reads(&self) -> bool {
        !self.storage_read_keys.is_empty()
    }

    /// Returns whether any path read storage of `address` at an arbitrary value.
    pub(in crate::runtime) fn has_storage_reads_of(&self, address: Address) -> bool {
        self.storage_read_keys.values().any(|(read, _)| *read == address)
    }

    /// Records that `symbol` names a slot the backend has not loaded, without a fork.
    pub(in crate::runtime) fn record_unloaded_storage(&mut self, symbol: Symbol) {
        self.unloaded_storage_symbols.insert(symbol);
    }

    /// Returns the symbols of slots the backend has not loaded, without a fork, whose concrete
    /// value is zero.
    pub(crate) const fn unloaded_storage_symbols(&self) -> &SymbolicVars {
        &self.unloaded_storage_symbols
    }

    /// Returns the memoized solver normalization of `expr`.
    pub(in crate::runtime) fn solver_normalized_word(&self, expr: &SymExpr) -> Option<SymExpr> {
        self.solver_normalized_words.get(expr).cloned()
    }

    /// Memoizes the solver normalization of `expr`.
    ///
    /// A full map is cleared rather than frozen: a miss on a nested `ite` chain re-traverses it
    /// once per nesting level, so later words must stay cacheable. Nothing is kept once the run
    /// has timed out, because the normalization may be unfinished.
    pub(in crate::runtime) fn record_solver_normalized_word(
        &mut self,
        expr: SymExpr,
        normalized: SymExpr,
    ) {
        if self.timed_out() {
            return;
        }
        if self.solver_normalized_words.len() >= SYMBOLIC_SOLVER_SAT_CACHE_MAX_ENTRIES {
            self.solver_normalized_words.clear();
        }
        self.solver_normalized_words.insert(expr, normalized);
    }

    /// Returns the memoized distribution of a zero check over the arms of `expr`.
    pub(in crate::runtime) fn solver_zero_check(
        &self,
        expr: &SymExpr,
        nonzero: bool,
    ) -> Option<Option<SymBoolExpr>> {
        self.solver_zero_checks.get(&(expr.clone(), nonzero)).cloned()
    }

    /// Memoizes the distribution of a zero check over the arms of `expr`, like
    /// [`Self::record_solver_normalized_word`].
    pub(in crate::runtime) fn record_solver_zero_check(
        &mut self,
        expr: SymExpr,
        nonzero: bool,
        check: Option<SymBoolExpr>,
    ) {
        if self.timed_out() {
            return;
        }
        if self.solver_zero_checks.len() >= SYMBOLIC_SOLVER_SAT_CACHE_MAX_ENTRIES {
            self.solver_zero_checks.clear();
        }
        self.solver_zero_checks.insert((expr, nonzero), check);
    }

    /// Returns the memoized boolean condition of the bitwise word `expr`.
    pub(in crate::runtime) fn bitwise_bool_word_condition(
        &self,
        expr: &SymExpr,
    ) -> Option<Option<SymBoolExpr>> {
        self.bitwise_bool_word_conditions.get(expr).cloned()
    }

    /// Memoizes the boolean condition of the bitwise word `expr`. The condition depends only on
    /// the word, so unlike [`Self::record_solver_normalized_word`] it is kept after a timeout.
    pub(in crate::runtime) fn record_bitwise_bool_word_condition(
        &mut self,
        expr: SymExpr,
        condition: Option<SymBoolExpr>,
    ) {
        if self.bitwise_bool_word_conditions.len() >= SYMBOLIC_SOLVER_SAT_CACHE_MAX_ENTRIES {
            self.bitwise_bool_word_conditions.clear();
        }
        self.bitwise_bool_word_conditions.insert(expr, condition);
    }

    /// Sets when the current run times out, or `None` for no wall-clock limit.
    pub(crate) const fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
    }

    /// Returns when the current run times out, or `None` for no wall-clock limit.
    pub(crate) const fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// Returns whether the current run has timed out.
    pub(in crate::runtime) fn timed_out(&self) -> bool {
        self.deadline.is_some_and(|deadline| Instant::now() >= deadline)
    }

    /// Starts recording the first splittable `Ite` condition hit by `PathState::constrained_word`
    /// or undecided symbolic address alias set hit by `PathState::symbolic_address_slot`.
    pub(crate) fn start_recording_concrete_ite_split(&mut self) {
        self.pending_concrete_ite_split = Some(None);
        self.pending_address_alias_split = Some(None);
    }

    /// Stops recording and returns any captured multi-way symbolic address alias split.
    pub(crate) const fn finish_recording_address_alias_split(
        &mut self,
    ) -> Option<(SymExpr, Vec<SymExpr>)> {
        self.pending_address_alias_split.take().flatten()
    }

    /// Stops recording and returns any captured `Ite` split condition.
    pub(crate) fn finish_recording_concrete_ite_split(&mut self) -> Option<SymBoolExpr> {
        self.pending_address_alias_split = None;
        self.pending_concrete_ite_split.take().flatten()
    }

    /// Suspends recording while a nested frame executes, returning the saved recorder state.
    pub(crate) const fn suspend_recording_concrete_ite_split(
        &mut self,
    ) -> SavedConcreteSplitRecorder {
        SavedConcreteSplitRecorder {
            ite: self.pending_concrete_ite_split.take(),
            alias: self.pending_address_alias_split.take(),
        }
    }

    /// Restores a recorder state previously returned by
    /// [`Self::suspend_recording_concrete_ite_split`].
    pub(crate) fn restore_recording_concrete_ite_split(
        &mut self,
        saved: SavedConcreteSplitRecorder,
    ) {
        self.pending_concrete_ite_split = saved.ite;
        self.pending_address_alias_split = saved.alias;
    }

    /// Returns whether recording is active and has not captured a split condition yet.
    pub(in crate::runtime) const fn is_recording_concrete_ite_split(&self) -> bool {
        matches!(self.pending_concrete_ite_split, Some(None))
            && matches!(self.pending_address_alias_split, None | Some(None))
    }

    /// Returns whether address-alias split recording is active and has not captured a split yet.
    pub(in crate::runtime) const fn is_recording_address_alias_split(&self) -> bool {
        matches!(self.pending_address_alias_split, Some(None))
            && matches!(self.pending_concrete_ite_split, None | Some(None))
    }

    /// Records the first splittable `Ite` condition encountered in the current scope.
    pub(crate) fn record_concrete_ite_split(&mut self, cond: SymBoolExpr) {
        if self.is_recording_concrete_ite_split()
            && let Some(slot @ None) = &mut self.pending_concrete_ite_split
        {
            *slot = Some(cond);
        }
    }

    /// Records all undecided existing symbolic address aliases for `canonical` in the current
    /// scope.
    pub(in crate::runtime) fn record_address_alias_split(
        &mut self,
        canonical: SymExpr,
        existing_words: Vec<SymExpr>,
    ) {
        if self.is_recording_address_alias_split()
            && let Some(slot @ None) = &mut self.pending_address_alias_split
        {
            *slot = Some((canonical, existing_words));
        }
    }
}

impl fmt::Debug for SymCx {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SymCx").finish_non_exhaustive()
    }
}

impl Default for SymCx {
    fn default() -> Self {
        Self::new()
    }
}
