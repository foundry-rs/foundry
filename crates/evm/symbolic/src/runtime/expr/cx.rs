use super::{hashcons::HashCons, *};
use alloy_primitives::map::DefaultHashBuilder;
use std::{collections::BTreeMap, num::NonZeroU32};

/// Producer symbols occupy IDs `1..WORKER_SYMBOL_ID_BASE`; each parallel predicate worker `idx`
/// interns its own local symbols in a disjoint deterministic range so symbol IDs (and therefore
/// commutative operand ordering and emitted SMT text) never depend on thread scheduling.
const WORKER_SYMBOL_ID_BASE: u32 = 1 << 24;
const EXHAUSTED_SYMBOL_FALLBACK_NAME: &str = "__foundry_sym_exhausted__";

enum SymbolTable {
    Local(inturn::unsync::Interner<Symbol, DefaultHashBuilder>),
    SharedProducer {
        interner: Arc<inturn::sync::Interner<Symbol, DefaultHashBuilder>>,
        count: u32,
        fallback: Symbol,
        exhausted: bool,
    },
    SharedWorker {
        producer: Arc<inturn::sync::Interner<Symbol, DefaultHashBuilder>>,
        local: inturn::unsync::Interner<Symbol, DefaultHashBuilder>,
        id_base: u32,
        id_limit: u32,
        local_count: u32,
        fallback: Symbol,
        exhausted: bool,
    },
}

impl SymbolTable {
    const fn is_exhausted(&self) -> bool {
        match self {
            Self::Local(_) => false,
            Self::SharedProducer { exhausted, .. } | Self::SharedWorker { exhausted, .. } => {
                *exhausted
            }
        }
    }

    fn max_symbol_id(&self) -> u32 {
        match self {
            Self::Local(interner) => interner.len() as u32,
            Self::SharedProducer { count, .. } => *count,
            Self::SharedWorker { id_base, local_count, .. } => id_base.saturating_add(*local_count),
        }
    }

    fn intern(&mut self, name: &str) -> Symbol {
        match self {
            Self::Local(interner) => interner.intern_mut(name),
            Self::SharedProducer { interner, count, fallback, exhausted } => {
                if *exhausted {
                    return *fallback;
                }
                if let Some(sym) = interner.get(name) {
                    return sym;
                }
                if *count >= WORKER_SYMBOL_ID_BASE - 1 {
                    *exhausted = true;
                    return *fallback;
                }
                let sym = interner.intern(name);
                *count += 1;
                debug_assert!(sym.id().get() < WORKER_SYMBOL_ID_BASE);
                sym
            }
            Self::SharedWorker {
                producer,
                local,
                id_base,
                id_limit,
                local_count,
                fallback,
                exhausted,
            } => {
                if *exhausted {
                    return *fallback;
                }
                if let Some(sym) = producer.get(name) {
                    return sym;
                }
                if let Some(local_sym) = local.get(name) {
                    let raw = *id_base + (local_sym.id().get() - 1);
                    return Symbol::from_raw(
                        NonZeroU32::new(raw).expect("worker symbol id is non-zero"),
                    );
                }
                let Some(raw) = id_base.checked_add(*local_count).filter(|&id| id < *id_limit)
                else {
                    *exhausted = true;
                    return *fallback;
                };
                let local_sym = local.intern_mut(name);
                *local_count += 1;
                debug_assert_eq!(local_sym.id().get(), *local_count);
                Symbol::from_raw(NonZeroU32::new(raw).expect("worker symbol id is non-zero"))
            }
        }
    }

    fn resolve(&self, symbol: Symbol) -> &str {
        match self {
            Self::Local(interner) => interner.resolve(symbol),
            Self::SharedProducer { interner, .. } => interner.resolve(symbol),
            Self::SharedWorker { producer, local, id_base, id_limit, .. } => {
                let raw = symbol.id().get();
                if raw < WORKER_SYMBOL_ID_BASE {
                    producer.resolve(symbol)
                } else {
                    assert!(
                        raw >= *id_base && raw < *id_limit,
                        "worker symbol {raw} outside range [{id_base}, {id_limit})"
                    );
                    let local_id =
                        NonZeroU32::new(raw - *id_base + 1).expect("local symbol id is non-zero");
                    local.resolve(Symbol::from_raw(local_id))
                }
            }
        }
    }
}

/// Shareable metadata snapshot of a shared [`SymCx`] produced by a handler-exploration thread and
/// synchronized into parallel predicate worker contexts.
///
/// The underlying hash-cons tables and symbol interner are shared directly via `Arc`, so workers
/// only need additive updates to recorded preimages, storage metadata, and length keys.
pub(crate) struct SymCxMetaSnapshot {
    replayable_inputs: SymbolicVars,
    used_default_length: bool,
    concrete_keccak_preimages: BTreeMap<U256, KeccakPreimage>,
    concrete_keccak_addresses: HashMap<U256, U256>,
    derived_addresses: HashMap<U256, U256>,
    slot_addresses: HashMap<U256, U256>,
    unequal_addresses: HashMap<U256, HashSet<SymExpr>>,
    used_hashed_addresses: HashMap<SymExpr, HashSet<U256>>,
    concrete_sha256_preimages: HashMap<U256, Arc<[SymExpr]>>,
    namespace_slots: HashSet<U256>,
    storage_read_keys: HashMap<Symbol, (Address, SymExpr)>,
    unloaded_storage_symbols: SymbolicVars,
    used_length_keys: HashSet<String>,
}

pub(crate) struct SymCx {
    words: HashCons<SymExprKind, SymExprMemo>,
    bools: HashCons<SymBoolExprKind, SymBoolExprMemo>,
    bytes: HashCons<SymBytesKind>,
    symbols: SymbolTable,
    replayable_inputs: SymbolicVars,
    /// Whether a `bytes`, `string` or array value only got the default length.
    pub(crate) used_default_length: bool,
    /// Ordered so that the closest hash below a constant is a range lookup.
    concrete_keccak_preimages: BTreeMap<U256, KeccakPreimage>,
    /// Recorded concrete hashes by their low 160 bits, the address a CREATE2 preimage hashes to,
    /// without those of slots that the run only looked for.
    concrete_keccak_addresses: HashMap<U256, U256>,
    /// Concrete hashes of the addresses the engine derived, such as those of CREATEs, by those
    /// addresses. The test did not hash them itself, so a collision check takes them for addresses
    /// of unknown origin.
    derived_addresses: HashMap<U256, U256>,
    /// The hashes of slots that the run only looked for, by their low 160 bits. No account is
    /// assumed to be at these.
    slot_addresses: HashMap<U256, U256>,
    /// Constant addresses that the current pass took for others than those of the contracts it
    /// created at symbolic ones, as it did not know their hashes, with those of these contracts.
    unequal_addresses: HashMap<U256, HashSet<SymExpr>>,
    /// The addresses of such contracts, each with a constant one at which the current pass found
    /// out too late that the contract may be.
    missed_created_addresses: HashSet<(SymExpr, U256)>,
    /// The constant addresses that earlier passes missed, which the current one knows from its
    /// start, with the contract that may be there. `None` stands for each contract.
    created_addresses: HashMap<U256, Option<SymExpr>>,
    /// The hashed addresses that completed paths of the current pass used on a fork, with the ones
    /// behind known hashes that these paths compared them with.
    used_hashed_addresses: HashMap<SymExpr, HashSet<U256>>,
    /// Inputs of the SHA256 precompile calls the run made with concrete input, by their output.
    concrete_sha256_preimages: HashMap<U256, Arc<[SymExpr]>>,
    /// How many byte comparisons compare words of a preimage by their own preimages, nested.
    pub(in crate::runtime::expr) word_eq_depth: usize,
    /// The conditions of the word comparisons that the byte comparison in progress already made.
    pub(in crate::runtime::expr) word_eqs: HashMap<(SymExpr, SymExpr), SymBoolExpr>,
    /// Slots of ERC-7201 namespace members. Their roots derive from a hash, so no folded mapping
    /// entry lands on one.
    namespace_slots: HashSet<U256>,
    /// Whether a constant slot that no recorded hash explains may still be a mapping entry,
    /// because the candidate keys of the folded entries are not known.
    pub(crate) unknown_slots_may_alias: bool,
    /// Storage-read `(address, key)` recorded for each initial symbolic storage symbol.
    storage_read_keys: HashMap<Symbol, (Address, SymExpr)>,
    /// Initial storage symbols of slots the backend has not loaded where, without a fork, it holds
    /// all storage, so their concrete value is zero.
    unloaded_storage_symbols: SymbolicVars,
    cache: SymCxCache,
    /// Whether the solver normalization splits the zero check of an `ite` into one part for each
    /// arm. Conditions have another normal form then, so this only changes for a whole group of
    /// them that shares no symbol with the others.
    pub(in crate::runtime) split_zero_checks: bool,
    /// Solver normalization results for `ite`-containing words, keyed by the input word, for both
    /// values of `split_zero_checks`.
    ///
    /// Keys are strong hash-consed handles, so the map is bounded like the SAT cache.
    solver_normalized_words: [HashMap<SymExpr, SymExpr>; 2],
    /// Solver normalization results of conditions, keyed by the input condition.
    ///
    /// Bounded like `solver_normalized_words`.
    solver_normalized_bools: [HashMap<SymBoolExpr, SymBoolExpr>; 2],
    /// Zero checks of `ite` words that the solver normalization distributed over the arms, or
    /// `None` where they stay whole.
    ///
    /// Bounded like `solver_normalized_words`.
    solver_zero_checks: [HashMap<SymExpr, Option<SymBoolExpr>>; 2],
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
    /// existing symbolic address aliases for a new address word.
    pending_address_alias_split: Option<Option<(SymExpr, Vec<SymExpr>)>>,
    /// Keys of `symbolic.dynamic_lengths` that set the length of an input.
    used_length_keys: HashSet<String>,
    /// The constraints whose facts a path query built last, with those facts.
    pub(in crate::runtime) constraint_facts: Option<(Box<[SymBoolExpr]>, Arc<ConstraintFacts>)>,
    /// Set once `deadline` is observed expired during a memory-folding pass.
    timed_out: bool,
    /// Sample counter so `Instant::now()` is polled periodically inside tight byte-folding loops.
    deadline_checks: u32,
    /// Memoized `SymBytes::byte_at_expr` results for symbolic-length byte trees (`MemorySlice`,
    /// `SymbolicSlice`, `SymbolicConcat`, `Zeroed`), avoiding repeated exponential traversals.
    bytes_at_expr_cache: HashMap<(SymBytes, SymExpr), SymExpr>,
}

/// The input of a recorded concrete Keccak hash.
///
/// A run records the inputs of every mapping entry and literal the compiler may have folded, and
/// compares with few of them.
#[derive(Clone)]
enum KeccakPreimage {
    /// One word per byte.
    Words(Arc<[SymExpr]>),
    Bytes(Arc<[u8]>),
}

impl KeccakPreimage {
    fn len(&self) -> usize {
        match self {
            Self::Words(words) => words.len(),
            Self::Bytes(bytes) => bytes.len(),
        }
    }
}

pub(crate) struct SavedConcreteSplitRecorder {
    ite: Option<Option<SymBoolExpr>>,
    alias: Option<Option<(SymExpr, Vec<SymExpr>)>>,
}

#[derive(Clone)]
struct SymCxCache {
    zero: SymExpr,
    one: SymExpr,
    bool_true: SymBoolExpr,
    bool_false: SymBoolExpr,
    bytes_empty: SymBytes,
}

impl SymCx {
    pub(crate) fn new() -> Self {
        Self::with_tables(
            HashCons::new(),
            HashCons::new(),
            HashCons::new(),
            SymbolTable::Local(
                inturn::unsync::Interner::with_hasher(DefaultHashBuilder::default()),
            ),
        )
    }

    /// Creates a symbolic context backed by thread-safe sharded hash-cons tables and a shared
    /// symbol interner so parallel predicate workers share canonical expression and symbol
    /// identities with a handler producer.
    pub(crate) fn new_shared() -> Self {
        let interner = Arc::new(inturn::sync::Interner::<Symbol, _>::with_hasher(
            DefaultHashBuilder::default(),
        ));
        let fallback = interner.intern(EXHAUSTED_SYMBOL_FALLBACK_NAME);
        debug_assert!(fallback.id().get() < WORKER_SYMBOL_ID_BASE);
        Self::with_tables(
            HashCons::new_shared(),
            HashCons::new_shared(),
            HashCons::new_shared(),
            SymbolTable::SharedProducer { interner, count: 1, fallback, exhausted: false },
        )
    }

    fn with_tables(
        mut words: HashCons<SymExprKind, SymExprMemo>,
        mut bools: HashCons<SymBoolExprKind, SymBoolExprMemo>,
        mut bytes: HashCons<SymBytesKind>,
        symbols: SymbolTable,
    ) -> Self {
        let zero = SymExpr { kind: words.make(SymExprKind::Const(U256::ZERO)) };
        let one = SymExpr { kind: words.make(SymExprKind::Const(U256::ONE)) };

        let bool_true = SymBoolExpr { kind: bools.make(SymBoolExprKind::Const(true)) };
        let bool_false = SymBoolExpr { kind: bools.make(SymBoolExprKind::Const(false)) };

        let bytes_empty = SymBytes { kind: bytes.make(SymBytesKind::Concrete(Vec::new())) };

        Self {
            words,
            bools,
            bytes,
            symbols,
            replayable_inputs: SymbolicVars::default(),
            used_default_length: false,
            concrete_keccak_preimages: BTreeMap::new(),
            concrete_keccak_addresses: HashMap::default(),
            derived_addresses: HashMap::default(),
            slot_addresses: HashMap::default(),
            unequal_addresses: HashMap::default(),
            missed_created_addresses: HashSet::default(),
            created_addresses: HashMap::default(),
            used_hashed_addresses: HashMap::default(),
            concrete_sha256_preimages: HashMap::default(),
            word_eq_depth: 0,
            word_eqs: HashMap::default(),
            namespace_slots: HashSet::default(),
            unknown_slots_may_alias: false,
            storage_read_keys: HashMap::default(),
            unloaded_storage_symbols: SymbolicVars::default(),
            cache: SymCxCache { zero, one, bool_true, bool_false, bytes_empty },
            split_zero_checks: false,
            solver_normalized_words: Default::default(),
            solver_normalized_bools: Default::default(),
            solver_zero_checks: Default::default(),
            bitwise_bool_word_conditions: HashMap::default(),
            deadline: None,
            pending_concrete_ite_split: None,
            pending_address_alias_split: None,
            used_length_keys: HashSet::default(),
            constraint_facts: None,
            timed_out: false,
            deadline_checks: 0,
            bytes_at_expr_cache: HashMap::default(),
        }
    }

    /// Creates a worker context sharing this producer's hash-cons tables and read-only producer
    /// symbol table while allocating worker-local symbols from a deterministic per-worker ID range.
    pub(crate) fn fork_shared(&self, worker_idx: usize, worker_count: usize) -> Self {
        let SymbolTable::SharedProducer { interner: producer, fallback, exhausted, .. } =
            &self.symbols
        else {
            panic!("SymCx::fork_shared requires SymCx::new_shared");
        };
        let available = u32::MAX - WORKER_SYMBOL_ID_BASE;
        let stride = u32::try_from(worker_count.max(1)).ok().map_or(0, |n| available / n);
        let id_base = (worker_idx < worker_count && stride > 0)
            .then(|| {
                u32::try_from(worker_idx)
                    .ok()
                    .and_then(|idx| idx.checked_mul(stride))
                    .and_then(|offset| WORKER_SYMBOL_ID_BASE.checked_add(offset))
            })
            .flatten();
        let (id_base, id_limit, worker_exhausted) = match id_base {
            Some(base) => (base, base.saturating_add(stride), *exhausted),
            None => (WORKER_SYMBOL_ID_BASE, WORKER_SYMBOL_ID_BASE, true),
        };
        Self {
            words: self.words.clone_shared(),
            bools: self.bools.clone_shared(),
            bytes: self.bytes.clone_shared(),
            symbols: SymbolTable::SharedWorker {
                producer: Arc::clone(producer),
                local: inturn::unsync::Interner::with_hasher(DefaultHashBuilder::default()),
                id_base,
                id_limit,
                local_count: 0,
                fallback: *fallback,
                exhausted: worker_exhausted,
            },
            replayable_inputs: self.replayable_inputs.clone(),
            used_default_length: self.used_default_length,
            concrete_keccak_preimages: self.concrete_keccak_preimages.clone(),
            concrete_keccak_addresses: self.concrete_keccak_addresses.clone(),
            derived_addresses: self.derived_addresses.clone(),
            slot_addresses: self.slot_addresses.clone(),
            unequal_addresses: self.unequal_addresses.clone(),
            missed_created_addresses: HashSet::default(),
            created_addresses: self.created_addresses.clone(),
            used_hashed_addresses: HashMap::default(),
            concrete_sha256_preimages: self.concrete_sha256_preimages.clone(),
            word_eq_depth: 0,
            word_eqs: HashMap::default(),
            namespace_slots: self.namespace_slots.clone(),
            unknown_slots_may_alias: self.unknown_slots_may_alias,
            storage_read_keys: self.storage_read_keys.clone(),
            unloaded_storage_symbols: self.unloaded_storage_symbols.clone(),
            cache: self.cache.clone(),
            split_zero_checks: false,
            solver_normalized_words: Default::default(),
            solver_normalized_bools: Default::default(),
            solver_zero_checks: Default::default(),
            bitwise_bool_word_conditions: HashMap::default(),
            deadline: None,
            pending_concrete_ite_split: None,
            pending_address_alias_split: None,
            used_length_keys: self.used_length_keys.clone(),
            constraint_facts: None,
            timed_out: false,
            deadline_checks: 0,
            bytes_at_expr_cache: HashMap::default(),
        }
    }

    /// Captures a shareable metadata snapshot of a shared symbolic context for parallel workers.
    pub(crate) fn meta_snapshot(&self) -> SymCxMetaSnapshot {
        debug_assert!(matches!(self.symbols, SymbolTable::SharedProducer { .. }));
        SymCxMetaSnapshot {
            replayable_inputs: self.replayable_inputs.clone(),
            used_default_length: self.used_default_length,
            concrete_keccak_preimages: self.concrete_keccak_preimages.clone(),
            concrete_keccak_addresses: self.concrete_keccak_addresses.clone(),
            derived_addresses: self.derived_addresses.clone(),
            slot_addresses: self.slot_addresses.clone(),
            unequal_addresses: self.unequal_addresses.clone(),
            used_hashed_addresses: self.used_hashed_addresses.clone(),
            concrete_sha256_preimages: self.concrete_sha256_preimages.clone(),
            namespace_slots: self.namespace_slots.clone(),
            storage_read_keys: self.storage_read_keys.clone(),
            unloaded_storage_symbols: self.unloaded_storage_symbols.clone(),
            used_length_keys: self.used_length_keys.clone(),
        }
    }

    /// Synchronizes a worker context with the latest producer metadata snapshot while preserving
    /// the worker's own recorded metadata, caches, and deadline.
    pub(crate) fn sync_meta_from(&mut self, snapshot: &SymCxMetaSnapshot) {
        self.replayable_inputs.extend(snapshot.replayable_inputs.iter().copied());
        self.used_default_length |= snapshot.used_default_length;
        for (&hash, preimage) in &snapshot.concrete_keccak_preimages {
            self.concrete_keccak_preimages.entry(hash).or_insert_with(|| preimage.clone());
        }
        for (&addr, &hash) in &snapshot.concrete_keccak_addresses {
            self.concrete_keccak_addresses.entry(addr).or_insert(hash);
        }
        for (&addr, &hash) in &snapshot.derived_addresses {
            self.derived_addresses.insert(addr, hash);
        }
        for (&addr, &hash) in &snapshot.slot_addresses {
            self.slot_addresses.entry(addr).or_insert(hash);
        }
        for (&addr, created) in &snapshot.unequal_addresses {
            self.unequal_addresses.entry(addr).or_default().extend(created.iter().cloned());
        }
        let assumed = self.unequal_addresses.keys().copied().collect::<Vec<_>>();
        for addr in assumed {
            self.check_unequal_address(addr);
        }
        for (word, known) in &snapshot.used_hashed_addresses {
            self.used_hashed_addresses
                .entry(word.clone())
                .and_modify(|own| own.retain(|address| known.contains(address)))
                .or_insert_with(|| known.clone());
        }
        for (&hash, preimage) in &snapshot.concrete_sha256_preimages {
            self.concrete_sha256_preimages.entry(hash).or_insert_with(|| Arc::clone(preimage));
        }
        self.namespace_slots.extend(snapshot.namespace_slots.iter().copied());
        for (&sym, (addr, key)) in &snapshot.storage_read_keys {
            self.storage_read_keys.entry(sym).or_insert_with(|| (*addr, key.clone()));
        }
        self.unloaded_storage_symbols.extend(snapshot.unloaded_storage_symbols.iter().copied());
        for key in &snapshot.used_length_keys {
            self.mark_used_length_key(key);
        }
    }

    pub(crate) const fn used_length_keys(&self) -> &HashSet<String> {
        &self.used_length_keys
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
        self.symbols.intern(name)
    }

    /// Returns whether a partitioned shared symbol table ran out of IDs and returned the fallback
    /// sentinel instead of interning a new symbol.
    pub(crate) const fn symbols_exhausted(&self) -> bool {
        self.symbols.is_exhausted()
    }

    pub(crate) fn symbol_name(&self, symbol: Symbol) -> &str {
        self.symbols.resolve(symbol)
    }

    /// Returns the highest symbol ID interned so far in this context.
    pub(crate) fn max_symbol_id(&self) -> u32 {
        self.symbols.max_symbol_id()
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
        self.concrete_keccak_preimages.entry(hash).or_insert(KeccakPreimage::Words(bytes));
        self.record_concrete_keccak_address(hash);
    }

    /// Like [`Self::record_concrete_keccak_preimage`] for an input without symbolic bytes, whose
    /// words are only built once a comparison reads them.
    pub(crate) fn record_concrete_keccak_preimage_bytes(&mut self, hash: U256, bytes: &[u8]) {
        self.concrete_keccak_preimages
            .entry(hash)
            .or_insert_with(|| KeccakPreimage::Bytes(bytes.into()));
        self.record_concrete_keccak_address(hash);
    }

    /// Records the preimage of the storage slot `hash` for comparisons. No account is assumed to
    /// be at its low 160 bits, as a fork would otherwise ask its node for an account at each slot
    /// that the run looks for.
    pub(in crate::runtime) fn record_slot_preimage(&mut self, hash: U256, bytes: &[u8]) {
        self.concrete_keccak_preimages
            .entry(hash)
            .or_insert_with(|| KeccakPreimage::Bytes(bytes.into()));
        let address = hash & ((U256::ONE << 160) - U256::ONE);
        self.slot_addresses.entry(address).or_insert(hash);
    }

    fn record_concrete_keccak_address(&mut self, hash: U256) {
        let address = hash & ((U256::ONE << 160) - U256::ONE);
        self.concrete_keccak_addresses.entry(address).or_insert(hash);
        self.check_unequal_address(address);
    }

    /// Records the preimage of a concrete address the engine derived, `hash` cut to its low 160
    /// bits.
    pub(crate) fn record_derived_address_preimage(&mut self, hash: U256, bytes: Arc<[SymExpr]>) {
        self.concrete_keccak_preimages.entry(hash).or_insert(KeccakPreimage::Words(bytes));
        let address = hash & ((U256::ONE << 160) - U256::ONE);
        self.derived_addresses.insert(address, hash);
        self.check_unequal_address(address);
    }

    /// Returns whether the contract that the run created at the symbolic address `created` may be
    /// at the constant `address`, which it does not rule out itself. A hash is assumed to name no
    /// constant address whose own hash the run does not know, unless its input gives this address
    /// if all unknown values are zero, as salts often are, or an earlier pass found the contract
    /// there.
    pub(in crate::runtime) fn may_be_created_address(
        &mut self,
        created: &SymExpr,
        address: U256,
    ) -> bool {
        if self.concrete_address_hash(address).is_some()
            || self.is_created_address(created, address)
        {
            return true;
        }
        let zeros = SymbolicModel::default();
        if created.eval_model(&zeros).is_ok_and(|zero| zero == address) {
            return created.eval_model_recording_keccak_preimages(self, &zeros).is_ok();
        }
        self.unequal_addresses.entry(address).or_default().insert(created.clone());
        false
    }

    /// Returns whether an earlier pass found that the contract at the symbolic address `created`
    /// may be at the constant `address`.
    fn is_created_address(&self, created: &SymExpr, address: U256) -> bool {
        self.created_addresses
            .get(&address)
            .is_some_and(|known| known.as_ref().is_none_or(|known| known == created))
    }

    /// Returns the addresses of created contracts that the current pass assumed to differ from
    /// constant ones.
    pub(crate) fn assumed_created_addresses(&self) -> HashSet<SymExpr> {
        self.unequal_addresses.values().flatten().cloned().collect()
    }

    /// Checks what the current pass assumed of `created`, the address of a contract, which a path
    /// fixes to the constant `address`.
    pub(crate) fn check_created_address(&mut self, created: &SymExpr, address: U256) {
        if self.unequal_addresses.get(&address).is_some_and(|assumed| assumed.contains(created)) {
            self.miss_created_address(created.clone(), address);
        }
    }

    /// Checks what the current pass assumed of `created`, the address of a contract, for the one
    /// that it has in `model`. The run knows the hash of an address that it finds this way.
    pub(crate) fn check_modeled_address(&mut self, created: &SymExpr, model: &SymbolicModel) {
        if let Ok(address) = created.eval_model(model)
            && self.unequal_addresses.get(&address).is_some_and(|assumed| assumed.contains(created))
            && created.eval_model_recording_keccak_preimages(self, model).is_ok()
        {
            self.miss_created_address(created.clone(), address);
        }
    }

    /// Checks what the current pass assumed of the constant `address` once it knows the hash of
    /// that.
    fn check_unequal_address(&mut self, address: U256) {
        if !self.unequal_addresses.contains_key(&address)
            || self.concrete_address_hash(address).is_none()
        {
            return;
        }
        for created in self.unequal_addresses.remove(&address).unwrap_or_default() {
            if SymBoolExpr::eq_word_const(self, &created, address).as_const() != Some(false) {
                self.miss_created_address(created, address);
            }
        }
    }

    /// Records that the contract at the symbolic address `created` may be at the constant
    /// `address`, of which the current pass did not know this in time.
    pub(in crate::runtime) fn miss_created_address(&mut self, created: SymExpr, address: U256) {
        self.missed_created_addresses.insert((created, address));
    }

    /// Returns whether the current pass missed that a contract may be at a constant address.
    pub(crate) fn missed_created_address(&self) -> bool {
        !self.missed_created_addresses.is_empty()
    }

    /// Starts another pass if it would know more than the last one of the constant addresses at
    /// which contracts may be. Returns whether it does.
    pub(crate) fn repeat_pass(&mut self) -> bool {
        if self
            .missed_created_addresses
            .iter()
            .all(|(created, address)| self.is_created_address(created, *address))
        {
            return false;
        }
        for (created, address) in self.missed_created_addresses.drain() {
            // After a second contract, each one may be there, which limits the number of passes.
            self.created_addresses
                .entry(address)
                .and_modify(|known| *known = known.take().filter(|known| *known == created))
                .or_insert(Some(created));
        }
        self.unequal_addresses.clear();
        self.used_hashed_addresses.clear();
        true
    }

    /// Returns the constant addresses at which a contract created at `word` may be: those of the
    /// known hashes of as many bytes as this one is of, and those that earlier passes missed for
    /// it.
    pub(in crate::runtime) fn created_address_candidates(&self, word: &SymExpr) -> Vec<U256> {
        let Some(SymExprKind::Keccak { len, .. }) = word.address_keccak().map(SymExpr::kind) else {
            return Vec::new();
        };
        let has_len = |hash| {
            let input = self.concrete_keccak_preimages.get(hash);
            input.is_some_and(|input| Some(U256::from(input.len())) == len.as_const())
        };
        let mut addresses = self
            .concrete_keccak_addresses
            .iter()
            .chain(&self.derived_addresses)
            .filter(|(_, hash)| has_len(*hash))
            .map(|(&address, _)| address)
            .chain(
                self.created_addresses
                    .keys()
                    .copied()
                    .filter(|&address| self.is_created_address(word, address)),
            )
            .collect::<Vec<_>>();
        addresses.sort_unstable();
        addresses.dedup();
        addresses
    }

    /// Records the hashed addresses that a completed path `used`. Returns those that earlier paths
    /// used, each with a constant one that it may be, whose hash the run only learned since.
    pub(in crate::runtime) fn use_hashed_addresses(
        &mut self,
        used: Vec<SymExpr>,
    ) -> Vec<(SymExpr, U256)> {
        let mut late = Vec::new();
        let mut words = std::mem::take(&mut self.used_hashed_addresses);
        for (word, known) in &mut words {
            for address in self.created_address_candidates(word) {
                if known.insert(address)
                    && SymBoolExpr::eq_word_const(self, word, address).as_const() != Some(false)
                {
                    late.push((word.clone(), address));
                }
            }
        }
        for word in used {
            words.entry(word).or_insert_with_key(|word| {
                self.created_address_candidates(word).into_iter().collect()
            });
        }
        self.used_hashed_addresses = words;
        late
    }

    pub(in crate::runtime::expr) fn concrete_keccak_preimage(
        &mut self,
        hash: U256,
    ) -> Option<Arc<[SymExpr]>> {
        let bytes = match self.concrete_keccak_preimages.get(&hash)? {
            KeccakPreimage::Words(words) => return Some(Arc::clone(words)),
            KeccakPreimage::Bytes(bytes) => Arc::clone(bytes),
        };
        let words = bytes
            .iter()
            .map(|&byte| SymExpr::constant(self, U256::from(byte)))
            .collect::<Arc<[_]>>();
        self.concrete_keccak_preimages.insert(hash, KeccakPreimage::Words(Arc::clone(&words)));
        Some(words)
    }

    pub(in crate::runtime::expr) fn has_concrete_keccak_preimage(&self, hash: U256) -> bool {
        self.concrete_keccak_preimages.contains_key(&hash)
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

    /// Returns the hash that `address` is the low 160 bits of, if the run hashed the address, the
    /// engine derived it, or the hash is that of a slot.
    pub(in crate::runtime) fn concrete_address_hash(&self, address: U256) -> Option<U256> {
        self.concrete_keccak_with_address(address)
            .or_else(|| self.derived_addresses.get(&address).copied())
            .or_else(|| self.slot_addresses.get(&address).copied())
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

    /// Returns whether a recorded concrete hash lies less than `2^offset_bits` below or above
    /// `value`.
    pub(in crate::runtime) fn is_near_concrete_keccak(
        &self,
        value: U256,
        offset_bits: usize,
    ) -> bool {
        let above = self.concrete_keccak_preimages.range(value..).next();
        above.is_some_and(|(&hash, _)| hash - value < U256::ONE << offset_bits)
            || self.concrete_keccak_base(value, offset_bits).is_some()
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
        self.solver_normalized_words[self.split_zero_checks as usize].get(expr).cloned()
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
        let results = &mut self.solver_normalized_words[self.split_zero_checks as usize];
        if results.len() >= SYMBOLIC_SOLVER_SAT_CACHE_MAX_ENTRIES {
            results.clear();
        }
        results.insert(expr, normalized);
    }

    /// Returns the memoized solver normalization of the condition `expr`.
    pub(in crate::runtime) fn solver_normalized_bool(
        &self,
        expr: &SymBoolExpr,
    ) -> Option<SymBoolExpr> {
        self.solver_normalized_bools[self.split_zero_checks as usize].get(expr).cloned()
    }

    /// Memoizes the solver normalization of the condition `expr`, like
    /// [`Self::record_solver_normalized_word`].
    pub(in crate::runtime) fn record_solver_normalized_bool(
        &mut self,
        expr: SymBoolExpr,
        normalized: SymBoolExpr,
    ) {
        if self.timed_out() {
            return;
        }
        let results = &mut self.solver_normalized_bools[self.split_zero_checks as usize];
        if results.len() >= SYMBOLIC_SOLVER_SAT_CACHE_MAX_ENTRIES {
            results.clear();
        }
        results.insert(expr, normalized);
    }

    /// Returns the memoized distribution of a zero check over the arms of `expr`.
    pub(in crate::runtime) fn solver_zero_check(
        &self,
        expr: &SymExpr,
    ) -> Option<Option<SymBoolExpr>> {
        self.solver_zero_checks[self.split_zero_checks as usize].get(expr).cloned()
    }

    /// Memoizes the distribution of a zero check over the arms of `expr`, like
    /// [`Self::record_solver_normalized_word`].
    pub(in crate::runtime) fn record_solver_zero_check(
        &mut self,
        expr: SymExpr,
        check: Option<SymBoolExpr>,
    ) {
        if self.timed_out() {
            return;
        }
        let results = &mut self.solver_zero_checks[self.split_zero_checks as usize];
        if results.len() >= SYMBOLIC_SOLVER_SAT_CACHE_MAX_ENTRIES {
            results.clear();
        }
        results.insert(expr, check);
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
    pub(crate) fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
        self.timed_out = self.timed_out();
        self.deadline_checks = 0;
    }

    /// Returns when the current run times out, or `None` for no wall-clock limit.
    pub(crate) const fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// Returns whether the current run has timed out.
    pub(in crate::runtime) fn timed_out(&self) -> bool {
        self.deadline.is_some_and(|deadline| Instant::now() >= deadline)
    }

    /// Returns whether a memory-folding pass observed the deadline and gave up, which leaves its
    /// result incomplete.
    pub(crate) const fn is_timed_out(&self) -> bool {
        self.timed_out
    }

    /// Periodically checks whether the deadline has expired during tight memory-folding loops.
    pub(crate) fn poll_timed_out(&mut self) -> bool {
        if self.timed_out {
            return true;
        }
        if self.deadline.is_none() {
            return false;
        }
        self.deadline_checks = self.deadline_checks.wrapping_add(1);
        if (self.deadline_checks & 63) == 0 && self.timed_out() {
            self.timed_out = true;
        }
        self.timed_out
    }

    pub(in crate::runtime) fn cached_byte_at_expr(
        &self,
        bytes: &SymBytes,
        offset: &SymExpr,
    ) -> Option<SymExpr> {
        self.bytes_at_expr_cache.get(&(bytes.clone(), offset.clone())).cloned()
    }

    pub(in crate::runtime) fn cache_byte_at_expr(
        &mut self,
        bytes: SymBytes,
        offset: SymExpr,
        value: SymExpr,
    ) {
        if !self.timed_out {
            self.bytes_at_expr_cache.insert((bytes, offset), value);
        }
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
