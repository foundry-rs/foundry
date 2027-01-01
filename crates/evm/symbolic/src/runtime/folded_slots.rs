//! Registration of constant-folded mapping slots and literal hashes as concrete Keccak preimages.
//!
//! With the optimizer on, solc folds the slot of a mapping entry at a constant key,
//! `keccak256(abi.encode(key, slot))`, into one `PUSH32`. The engine treats a constant slot as a
//! hash only when it knows a preimage, so the folded slot would otherwise count as a fixed slot
//! that a write through a symbolic key never reaches. A mapping entry that `setUp` wrote is such a
//! constant slot in the backend, and a read through a symbolic key only selects it with a known
//! preimage, which the hashes recorded during setup usually give. Before a run, the mapping roots
//! in the storage layout of each deployed contract are hashed with every candidate key: the source
//! literals, the addresses of the backend's accounts, and the contract's `PUSH` immediates. The
//! nested level of a nested mapping is a product over the literals and immediates, so it is
//! searched only when the run accesses a large constant slot that the contract's code pushes and a
//! symbolic key that may name a nested entry, or compares a mapping entry rooted at such a slot, as
//! `values[7][9][id]` is at the folded `values[7][9]`, with a write two levels deeper, and only the
//! match is recorded.
//!
//! No layout declares the mappings of diamond storage, transient storage, or assembly, and that of
//! a contract the run creates is not known up front. So the run also hashes the root of every
//! mapping that a symbolic key goes through with the candidate keys, once it accesses a constant
//! that no recorded hash explains, and searches that constant among the entries. For a nested
//! mapping, it searches the constants that the code pushes, unless the product of the keys is too
//! large. A struct without a layout may hold more mappings than those, so before such a constant
//! makes the run incomplete, the slots next to the roots are searched too.
//!
//! A registered preimage is a real one, so this adds no unsoundness. A constant that no candidate
//! produces is a fixed slot, such as an ERC-1967 or ERC-7201 root, if a source spells it, a layout
//! declares it, or no bytecode of the project holds it, as for the XOR of two hashes that the code
//! computes. Otherwise solc folded it for a key that is no candidate, such as an address that only
//! a dependency names or the value of an enum, so the constants of all sources are tried as keys of
//! one mapping level, see [`SourceConstants`]. Without a match, a symbolic key that may name the
//! constant in the same storage makes the run incomplete. With zero-init storage, such a constant
//! that `setUp` wrote stays a possible alias of a symbolic key, as does an entry of a mapping whose
//! own slot is one.
//!
//! The codes of an equivalence check come without layouts and literals, and once the optimizer
//! folded an entry they need not push its key, so there such a constant stays a possible alias of a
//! symbolic key. Code may also use the folded data slot of a dynamic array, `keccak256(slot)`,
//! without ever hashing it, so the small slots and the constant slots that the run accesses are
//! hashed. The EIP-1967 proxy slots, the slot of OpenZeppelin's `ReentrancyGuard`, and registered
//! ERC-7201 namespace members are never searched, even when another contract's bytecode also pushes
//! the constant. These slots, and slots whose top 128 bits are all zeros or all ones or whose low
//! 128 bits are all zeros, are also treated as fixed slots in mapping-preimage comparisons and in
//! the zero-init selection of cached slots, where an unresolved constant otherwise stays a possible
//! alias of a symbolic key. An explicit Solidity layout base can be chosen to coincide with a
//! folded mapping entry and must still be searched.
//!
//! Solc also folds `keccak256` of a string or hex literal, so the hashes of the source's string and
//! hex literals are recorded too. The source literals come from the fuzz dictionary, which only
//! collects those of the `src` and `test` directories, up to `max_fuzz_dictionary_literals`.

use super::*;
use alloy_primitives::{Selector, b256};
use alloy_sol_types::SolValue;
use foundry_common::{
    constants::{EIP1967_ADMIN_SLOT, EIP1967_BEACON_SLOT, EIP1967_IMPLEMENTATION_SLOT},
    contracts::ContractsByArtifact,
    erc7201,
    namespaced_storage::unscoped_type_id,
    slot_identifier::{ENCODING_INPLACE, ENCODING_MAPPING},
};
use foundry_compilers::artifacts::{Storage, StorageLayout, StorageType};
use foundry_evm::fuzz::strategies::LiteralMaps;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::OnceLock,
};

/// Maximum number of hashes per run to search the nested mappings of one contract for the constants
/// in its code, and the same for those that no layout declares. A walk hashes every pair of
/// candidate keys, so this covers one over about 1000 keys.
const MAX_NESTED_MAPPING_HASHES: usize = 1 << 20;

/// Maximum number of entries hashed per run for the mappings that its symbolic keys go through.
const MAX_ACCESSED_MAPPING_HASHES: usize = 1 << 20;

/// Maximum number of elements searched in a fixed-size array that holds mappings.
const MAX_MAPPING_ARRAY_ELEMENTS: u64 = 1 << 4;

/// Maximum distance between the slots of two members of a struct that no layout declares.
const MAX_MEMBER_DISTANCE: u64 = 1 << 5;

/// Maximum number of hashes per run and contract for the constant roots of compared mapping
/// chains, kept apart from [`MAX_NESTED_MAPPING_HASHES`] so that a root cannot exhaust the search
/// of constant slots. This covers one walk over about 1400 keys, such as those of an optimized
/// OpenZeppelin Governor.
const MAX_ROOT_MAPPING_HASHES: usize = 1 << 21;

/// Maximum number of slots recorded for one in-place namespace member. The remaining slots of a
/// larger variable, such as a large fixed-size array, are still searched.
const MAX_NAMESPACE_SLOTS_PER_VARIABLE: u64 = 1 << 10;

/// Largest number that is a candidate slot of a dynamic array, and a candidate key where the source
/// literals are not enough, as an enum value is none of them.
const MAX_SMALL_KEY: u64 = 255;

/// The root of the ERC-7201 namespace `openzeppelin.storage.ReentrancyGuard`, which OpenZeppelin's
/// `ReentrancyGuard` hard-codes without an annotation.
const OPENZEPPELIN_REENTRANCY_GUARD_SLOT: B256 =
    b256!("0x9b779b17422d0df92223018b32b4d1fa46e071723d6817e2486d003becc55f00");

/// Candidate keys and storage layouts of the deployed contracts, kept to resolve the nested level
/// of a folded mapping slot on demand.
#[derive(Clone, Default)]
pub(crate) struct FoldedSlots {
    contracts: Vec<FoldedContract>,
    /// Constant slots accessed before any key that may name a nested mapping entry.
    pending: BTreeSet<U256>,
    /// Whether the run accessed a key that may name a nested mapping entry.
    nested_access: bool,
    /// Whether a registered contract declares a mapping nested three levels deep, the only kind
    /// whose entries can be rooted at a folded nested mapping root.
    has_three_level_mapping: bool,
    /// Large slots of the variables of registered layouts, which a custom base moves there.
    declared: HashSet<U256>,
    accessed: AccessedMappings,
    /// Accounts whose storage from `setUp` was searched for the slots of folded mappings.
    searched_accounts: HashSet<Address>,
}

/// The constants that the sources of a project and its dependencies spell or name, and those that
/// solc put into the bytecode, each read once a run needs them.
#[derive(Clone, Debug)]
pub struct SourceConstants {
    paths: Arc<[PathBuf]>,
    spelled: Arc<OnceLock<SpelledConstants>>,
    /// Constants above `2^128`.
    compiled: Arc<OnceLock<BTreeSet<U256>>>,
}

impl SourceConstants {
    /// Creates the constants of the sources at `paths`, which have to include the dependencies.
    pub fn new(paths: impl IntoIterator<Item = PathBuf>) -> Self {
        Self {
            paths: paths.into_iter().collect(),
            spelled: Default::default(),
            compiled: Default::default(),
        }
    }

    fn spelled(&self, contracts: &ContractsByArtifact) -> &SpelledConstants {
        self.spelled.get_or_init(|| {
            let sources = self.paths.iter().filter_map(|path| fs::read_to_string(path).ok());
            let mut constants = SpelledConstants::new(sources);
            constants.keys.extend((0..=MAX_SMALL_KEY).map(U256::from));
            constants.keys.extend(interface_keys(contracts));
            constants
        })
    }

    fn compiled(&self, contracts: &ContractsByArtifact) -> &BTreeSet<U256> {
        self.compiled.get_or_init(|| {
            let codes = contracts
                .values()
                .flat_map(|contract| [contract.bytecode(), contract.deployed_bytecode()]);
            codes
                .flatten()
                .flat_map(|code| push_immediates(code))
                .filter(|constant| constant.bit_len() > 128)
                .collect()
        })
    }
}

#[derive(Debug, Default)]
struct SpelledConstants {
    /// Numbers above `2^128`, labels, and their hashes, which are no slots that solc folded.
    slots: BTreeSet<U256>,
    /// Numbers, labels, and the hashes of labels, which may key a mapping, and the values that a
    /// source only names: those of enums, function selectors, and interface ids.
    keys: BTreeSet<U256>,
}

impl SpelledConstants {
    fn new(sources: impl Iterator<Item = String>) -> Self {
        let mut constants = Self::default();
        for source in sources {
            for token in source.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
                let digits = token.trim_start_matches("0x").replace('_', "");
                let radices: &[_] = if token.starts_with("0x") {
                    &[16]
                } else if digits.len() > 32 {
                    // A decimal number, or the digits of a `hex"..."` literal.
                    &[10, 16]
                } else {
                    &[10]
                };
                for &radix in radices {
                    let Ok(number) = U256::from_str_radix(&digits, radix) else { continue };
                    constants.keys.insert(number);
                    if radix == 16 {
                        // A `bytesN` key is left-aligned.
                        constants.keys.insert(number << 256usize.saturating_sub(4 * digits.len()));
                    }
                    // A number below `2^128` is a fixed slot anyway.
                    if number.bit_len() > 128 {
                        constants.slots.insert(number);
                    }
                }
            }
            // The text between two quotes of a line, whether it is a label or not.
            let labels = source
                .lines()
                .flat_map(|line| line.split('"').skip(1).chain(line.split('\'').skip(1)));
            for label in labels {
                let hash = keccak256(label);
                constants.slots.insert(hash.into());
                constants.slots.insert(erc7201(label).into());
                constants.slots.insert(keccak256(label.abi_encode()).into());
                constants.keys.insert(hash.into());
                constants.keys.insert(B256::right_padding_from(&hash[..4]).into());
                if label.len() <= 32 {
                    let word = B256::right_padding_from(label.as_bytes()).into();
                    constants.slots.insert(word);
                    constants.keys.insert(word);
                }
            }
        }
        constants
    }
}

#[derive(Clone)]
struct FoldedContract {
    layout: Arc<StorageLayout>,
    keys: Vec<U256>,
    /// `PUSH` immediates in ascending order.
    constants: Vec<U256>,
    /// Whether the constants were searched among the entries at the keys of all sources.
    has_source_keys: bool,
    /// The search of the nested mappings for the constants.
    slots: NestedSearch,
    /// The search of those that hold another mapping, for the constant roots of its entries.
    roots: NestedSearch,
}

/// The state of a walk through the nested mappings of a contract.
#[derive(Clone, Default)]
struct NestedSearch {
    hashes: usize,
    is_complete: bool,
}

/// The mappings that the symbolic keys of a run go through, and the constants that may be their
/// folded entries.
#[derive(Clone, Default)]
struct AccessedMappings {
    /// Candidate keys: the source literals, the backend's accounts, and the constants of `codes`.
    keys: Arc<IndexSet<U256>>,
    /// Number of source literals at the start of `keys`.
    literals: usize,
    /// Codes that accessed storage.
    codes: IndexMap<SymBytes, AccessingCode>,
    /// Whether `keys` holds the constants of all sources too.
    has_source_keys: bool,
    /// Number of `keys` hashed with each constant root of the mappings.
    roots: IndexMap<U256, usize>,
    /// Roots of the mappings that hold another mapping, with the offset of that mapping's slot in
    /// their entries.
    nested: IndexSet<(U256, U256)>,
    /// Keys and roots of the hashed entries, by their slot.
    entries: Arc<BTreeMap<U256, (U256, U256)>>,
    /// Accessed constant slots, whose hashes are the data slots of dynamic arrays.
    slots: IndexSet<U256>,
    /// Number of `slots` hashed.
    hashed_slots: usize,
    /// Constant slots and mapping roots that no recorded hash explains.
    unexplained: BTreeSet<U256>,
    /// What the keys that the run accessed in each storage name, or in one that may be that of any
    /// account.
    storages: HashMap<Option<AccountStorage>, AccessedKeys>,
    /// Sizes of the collections after the last search.
    searched: [usize; 6],
    /// Number of `roots`, `codes`, and `folded` constants at the last search of the slots next to
    /// the roots.
    searched_members: [usize; 3],
    /// Hashes spent on nested mappings and on the slots next to the roots.
    nested_hashes: usize,
}

/// The storage that a run accesses in an account.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum AccountStorage {
    Persistent(Address),
    Transient(Address),
}

/// What the keys that a run accessed in a storage name.
#[derive(Clone, Default)]
struct AccessedKeys {
    /// The most mapping levels of a symbolic key that ends in each constant root.
    roots: HashMap<U256, usize>,
    /// The most mapping levels of a symbolic key that is a hash without a constant root.
    unknown_root: Option<usize>,
    /// Constants that the optimizer folded, see [`FoldedSlots::record_access`], with the fewest
    /// mapping levels of a key that ends in the constant.
    folded: BTreeMap<U256, usize>,
}

impl AccessedKeys {
    /// Returns whether a symbolic key may name the `folded` constant `slot` of `levels` levels.
    /// When the slot is only the root of other entries, a symbolic key names one of them only if it
    /// has more mapping levels, so that a hash takes the place of the slot.
    fn may_name(&self, slot: U256, levels: usize) -> bool {
        self.unknown_root.is_some_and(|unknown| unknown >= levels)
            || self.roots.iter().any(|(root, &deepest)| {
                deepest > levels && root.abs_diff(slot) >= U256::ONE << STORAGE_LAYOUT_OFFSET_BITS
            })
    }
}

#[derive(Clone)]
struct AccessingCode {
    /// Whether the layout of its contract is registered, if a contract of the project has the
    /// code.
    is_registered: bool,
    /// `PUSH` immediates in ascending order, without jump destinations.
    constants: Vec<U256>,
    /// Number of `nested` mappings searched for the constants.
    searched: usize,
}

impl FoldedSlots {
    /// Records the first-level mapping slots of every deployed contract with a known storage
    /// layout and keeps the layouts and candidate keys for the nested level.
    pub(crate) fn register(
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        deadline: Option<Instant>,
    ) -> Self {
        let mut folded = Self::default();
        if let Some(literals) = executor.literals {
            record_literal_hashes(cx, literals.get(), deadline);
        }
        folded.accessed = AccessedMappings::new(
            executor
                .literals
                .iter()
                .flat_map(|literals| literals.get().words.values().flatten())
                .map(|word| (*word).into()),
            executor.account_addresses.iter().map(|&address| address_word(address)),
        );
        let Some(known_contracts) = executor.known_contracts else { return folded };
        for &address in &executor.account_addresses {
            if let Ok(Some(account)) = executor.backend.basic(address)
                && let Some(code) = &account.code
                && !code.is_empty()
                && let Some((_, contract)) =
                    known_contracts.find_by_deployed_code_exact(code.original_byte_slice())
                && let Some(layout) = &contract.storage_layout
                && !folded.register_layout(
                    cx,
                    executor,
                    layout,
                    code.original_byte_slice(),
                    deadline,
                )
            {
                return folded;
            }
        }
        folded
    }

    /// Records the first-level mapping slots of a contract with `layout` and `code`, and keeps the
    /// layout and the candidate keys for the nested level. Returns `false` past the deadline.
    fn register_layout(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        layout: &Arc<StorageLayout>,
        code: &[u8],
        deadline: Option<Instant>,
    ) -> bool {
        let mut constants = push_immediates(code).collect::<Vec<_>>();
        constants.sort_unstable();
        constants.dedup();
        let literals = &self.accessed.keys[..self.accessed.literals];
        let mut keys = literals.iter().chain(&constants).copied().collect::<Vec<_>>();
        keys.sort_unstable();
        keys.dedup();
        // `setUp` often keys entries by deployed accounts, such as the test contract. A folded
        // nested slot only has constant keys, so the nested search skips them.
        let mut first_level_keys = keys.clone();
        first_level_keys
            .extend(executor.account_addresses.iter().map(|&address| address_word(address)));
        first_level_keys.sort_unstable();
        first_level_keys.dedup();
        cx.record_namespace_slots(declared_slots(layout, true));
        self.declared.extend(declared_slots(layout, false).filter(|slot| slot.bit_len() > 128));
        for entry in &layout.storage {
            if let Ok(slot) = entry.slot.parse::<U256>()
                && !walk_mapping_slots(
                    cx,
                    layout,
                    slot,
                    &entry.storage_type,
                    &first_level_keys,
                    1,
                    &mut |cx, key, slot| {
                        (!past_deadline(deadline)).then(|| {
                            let (hash, bytes) = mapping_preimage(key, slot);
                            cx.record_slot_preimage(hash, &bytes);
                            hash
                        })
                    },
                )
            {
                return false;
            }
        }
        self.has_three_level_mapping |=
            layout.storage.iter().any(|entry| has_nested_mapping(layout, &entry.storage_type, 3));
        self.contracts.push(FoldedContract {
            layout: layout.clone(),
            keys,
            constants,
            has_source_keys: false,
            slots: Default::default(),
            roots: Default::default(),
        });
        true
    }

    /// Registers the two codes of an equivalence check.
    pub(crate) fn for_equivalence(cx: &mut SymCx, codes: [&SymCode; 2]) -> Self {
        let small_keys = (0..=MAX_SMALL_KEY).map(U256::from);
        let mut accessed = AccessedMappings::new(small_keys, []);
        for code in codes {
            accessed.register_code(cx, code);
        }
        Self { accessed, ..Default::default() }
    }

    /// Returns whether a registered contract declares a mapping nested three levels deep.
    pub(crate) const fn has_three_level_mapping(&self) -> bool {
        self.has_three_level_mapping
    }

    /// Records the preimages of the constants accessed so far that are folded entries of a mapping
    /// that a symbolic key went through, or folded data slots of an array, now that a frame with
    /// `code` and `memory` accesses `key` in `storage`, or in that of any account.
    ///
    /// A constant that stays without a preimage counts as a folded slot with an unknown key if
    /// [`is_folded_slot`] accepts it and no layout declares it, see [`Self::may_miss_alias`]. Any
    /// other constant, such as a slot of a forked contract, counts as a fixed slot.
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn record_access(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        code: &SymCode,
        memory: &SymMemory,
        storage: Option<AccountStorage>,
        key: &SymExpr,
        deadline: Option<Instant>,
    ) {
        // The optimizer folds the hash of an entry, but often still writes its key and the slot of
        // its mapping to the scratch space.
        if let Some(slot) = key.as_const()
            && is_unknown_slot(cx, slot)
            && let Ok(preimage) = memory.read_concrete(cx, 0, 64)
        {
            let hash = keccak256(&preimage).into();
            if is_entry_member(hash, slot) {
                cx.record_slot_preimage(hash, &preimage);
            }
        }
        self.accessed.register_code(cx, code);
        let constant = self.accessed.record_key(cx, storage, key);
        self.accessed.search(cx, deadline);
        let Some((constant, levels)) = constant else { return };
        let accessed = self.accessed.storages.entry(storage).or_default();
        if let Some(fewest) = accessed.folded.get_mut(&constant) {
            *fewest = levels.min(*fewest);
        } else if is_folded_slot(cx, executor, constant) {
            self.register_created(cx, executor, code, deadline);
            if !self.declared.contains(&constant) {
                self.search_spelled_keys(cx, executor, code, constant, deadline);
                let accessed = self.accessed.storages.entry(storage).or_default();
                accessed.folded.insert(constant, levels);
            }
        }
    }

    /// Records the preimages of the constants in the storage that `setUp` left in `account` which
    /// are folded slots of a mapping or its entries, now that a frame with `code` accesses a
    /// symbolic key. The run knows the hash of an entry that `setUp` computed, but not that of the
    /// mapping in another one if solc folded it, as for a role in `roles[MINTER][account]`.
    pub(crate) fn record_stored_entries(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        code: &SymCode,
        account: Address,
        deadline: Option<Instant>,
    ) {
        if !self.searched_accounts.insert(account) {
            return;
        }
        let mut constants = BTreeSet::new();
        for (slot, value) in executor.backend.storage_slots(account) {
            let root = SymExpr::constant(cx, slot).storage_mapping_root(cx);
            let constant = root.map_or(slot, |(root, _)| root);
            if !value.is_zero() && is_unknown_slot(cx, constant) {
                constants.insert(constant);
            }
        }
        self.accessed.unexplained.extend(&constants);
        self.accessed.search(cx, deadline);
        for constant in constants {
            if is_folded_slot(cx, executor, constant) {
                self.search_spelled_keys(cx, executor, code, constant, deadline);
            }
        }
    }

    /// Searches the folded constant `slot` that `code` accesses, and the other constants of each
    /// contract that holds it, among the entries of the declared mappings, and of those that a
    /// symbolic key goes through, at the keys of all sources and the selectors that the code
    /// pushes.
    fn search_spelled_keys(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        code: &SymCode,
        slot: U256,
        deadline: Option<Instant>,
    ) {
        let Some((constants, contracts)) = executor.source_constants.zip(executor.known_contracts)
        else {
            return;
        };
        let spelled = &constants.spelled(contracts).keys;
        let accessed = &mut self.accessed;
        let candidates = Arc::make_mut(&mut accessed.keys);
        if let Some(code) = accessed.codes.get(code.bytes()) {
            candidates.extend(pushed_selectors(&code.constants));
        }
        if !accessed.has_source_keys {
            candidates.extend(spelled);
            accessed.has_source_keys = true;
        }
        accessed.search(cx, deadline);

        for contract in &mut self.contracts {
            if contract.has_source_keys || !holds_entry_of(&contract.constants, slot) {
                continue;
            }
            let keys = pushed_selectors(&contract.constants).chain(spelled.iter().copied());
            let keys = keys.collect::<Vec<_>>();
            for entry in &contract.layout.storage {
                let Ok(root) = entry.slot.parse::<U256>() else { continue };
                let completed = walk_mapping_slots(
                    cx,
                    &contract.layout,
                    root,
                    &entry.storage_type,
                    &keys,
                    1,
                    &mut |cx, key, base| {
                        let (hash, bytes) = mapping_preimage(key, base);
                        if holds_entry_member(&contract.constants, hash) {
                            cx.record_slot_preimage(hash, &bytes);
                        }
                        (!past_deadline(deadline)).then_some(hash)
                    },
                );
                if !completed {
                    return;
                }
            }
            contract.has_source_keys = true;
        }
    }

    /// Registers the layout of the contract with the recorded `code`, which the run may have
    /// created.
    fn register_created(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        code: &SymCode,
        deadline: Option<Instant>,
    ) {
        let Some(accessing) = self.accessed.codes.get_mut(code.bytes()) else { return };
        if std::mem::replace(&mut accessing.is_registered, true) {
            return;
        }
        let bytes = concrete_code(cx, code);
        let contract = executor.known_contracts.and_then(|contracts| {
            contracts
                .find_by_deployed_code_exact(&bytes)
                .or_else(|| contracts.find_by_creation_code_prefix(&bytes))
        });
        if let Some((_, contract)) = contract
            && let Some(layout) = &contract.storage_layout
            && !self.contracts.iter().any(|contract| Arc::ptr_eq(&contract.layout, layout))
        {
            self.register_layout(cx, executor, layout, &bytes, deadline);
        }
    }

    /// Returns whether a symbolic key of the run may name a slot in the same storage that the
    /// optimizer folded from keys that no search found. An entry rooted at such a slot is not the
    /// slot itself.
    pub(crate) fn may_miss_alias(&self, cx: &SymCx) -> bool {
        let storages = &self.accessed.storages;
        storages.iter().any(|(storage, accessed)| {
            accessed.folded.iter().any(|(&slot, &levels)| {
                let may_name = |keys: &AccessedKeys| keys.may_name(slot, levels);
                is_unknown_slot(cx, slot)
                    && if storage.is_some() {
                        [storage, &None]
                            .iter()
                            .any(|other| storages.get(other).is_some_and(may_name))
                    } else {
                        storages.values().any(may_name)
                    }
            })
        })
    }

    /// Returns [`Self::may_miss_alias`] after a search of the mappings next to those that symbolic
    /// keys go through. It is the last one, as it guesses where a struct that no layout declares
    /// holds other mappings.
    pub(crate) fn misses_alias(&mut self, cx: &mut SymCx, deadline: Option<Instant>) -> bool {
        self.may_miss_alias(cx) && {
            self.accessed.search_members(cx, deadline);
            self.may_miss_alias(cx)
        }
    }

    /// Searches the constant slots accessed so far, now that the run accesses `key`, and returns
    /// whether all searches completed. A constant slot needs its preimage only to compare with a
    /// symbolic key, and an entry `values[x]` of a mapping at a fixed slot is never a nested entry.
    /// The slots accessed before the first other symbolic key wait for it, unless `eager` is set.
    pub(crate) fn resolve_accessed(
        &mut self,
        cx: &mut SymCx,
        key: &SymExpr,
        eager: bool,
        deadline: Option<Instant>,
    ) -> bool {
        if let Some(slot) = key.as_const() {
            if is_unknown_slot(cx, slot) {
                self.pending.insert(slot);
            }
        } else if !self.nested_access {
            let entry = key.storage_mapping_root(cx);
            self.nested_access =
                !entry.is_some_and(|(root, depth)| depth == 1 && is_fixed_slot(cx, root));
        }
        if !eager && !self.nested_access {
            return true;
        }
        // A slot stays pending until its search completes: a cheatcode call that forks repeats and
        // discards the incomplete result of its first attempt.
        while let Some(&slot) = self.pending.first() {
            if !self.resolve_nested(cx, slot, false, deadline) {
                return false;
            }
            self.pending.remove(&slot);
        }
        true
    }

    /// Records the preimage of `slot` when it is a folded entry of a nested mapping,
    /// `keccak(inner . keccak(outer . root))` plus a struct offset below `2^64`, of a contract
    /// whose code pushes `slot` or its entry. The code, not the storage account, decides the
    /// layout, so this also covers a proxy that delegates to the contract. A contract is searched
    /// once for all the constants that its code pushes, so a run that never accesses such a slot
    /// pays nothing for the key product. A `mapping_root` slot, the constant root of a compared
    /// mapping chain, is only searched in variables whose nested level holds a mapping. Returns
    /// `false` when the search ended before it found `slot`.
    pub(crate) fn resolve_nested(
        &mut self,
        cx: &mut SymCx,
        slot: U256,
        mapping_root: bool,
        deadline: Option<Instant>,
    ) -> bool {
        if !is_unknown_slot(cx, slot) {
            return true;
        }
        for contract in &mut self.contracts {
            let (search, max_hashes) = if mapping_root {
                (&mut contract.roots, MAX_ROOT_MAPPING_HASHES)
            } else {
                (&mut contract.slots, MAX_NESTED_MAPPING_HASHES)
            };
            if search.is_complete || !holds_entry_of(&contract.constants, slot) {
                continue;
            }
            for entry in &contract.layout.storage {
                let Ok(root) = entry.slot.parse::<U256>() else { continue };
                if mapping_root && !has_nested_mapping(&contract.layout, &entry.storage_type, 3) {
                    continue;
                }
                let completed = walk_mapping_slots(
                    cx,
                    &contract.layout,
                    root,
                    &entry.storage_type,
                    &contract.keys,
                    2,
                    &mut |cx, key, base| {
                        if search.hashes >= max_hashes || past_deadline(deadline) {
                            return None;
                        }
                        search.hashes += 1;
                        let (hash, bytes) = mapping_preimage(key, base);
                        if holds_entry_member(&contract.constants, hash) {
                            cx.record_slot_preimage(hash, &bytes);
                        }
                        Some(hash)
                    },
                );
                if !completed {
                    return !is_unknown_slot(cx, slot);
                }
            }
            search.is_complete = true;
        }
        true
    }
}

impl AccessedMappings {
    fn new(
        literals: impl IntoIterator<Item = U256>,
        accounts: impl IntoIterator<Item = U256>,
    ) -> Self {
        let mut keys = literals.into_iter().collect::<IndexSet<_>>();
        let literals = keys.len();
        keys.extend(accounts);
        // Slots of dynamic arrays whose length the run need not read.
        let slots = (0..=MAX_SMALL_KEY).map(U256::from).collect();
        Self { keys: Arc::new(keys), literals, slots, ..Default::default() }
    }

    /// Makes the constants that `code` pushes candidate keys.
    fn register_code(&mut self, cx: &mut SymCx, code: &SymCode) {
        if self.codes.contains_key(code.bytes()) {
            return;
        }
        let bytes = concrete_code(cx, code);
        let mut constants = push_immediates(&bytes).collect::<Vec<_>>();
        if constants.iter().any(|constant| !self.keys.contains(constant)) {
            Arc::make_mut(&mut self.keys).extend(constants.iter().copied());
        }
        constants.retain(|value| {
            usize::try_from(value).ok().and_then(|pc| bytes.get(pc)) != Some(&opcode::JUMPDEST)
        });
        constants.sort_unstable();
        constants.dedup();
        self.codes.insert(
            code.bytes().clone(),
            AccessingCode { is_registered: false, constants, searched: 0 },
        );
    }

    /// Records the mapping in `storage` that a symbolic `key` goes through, and returns the
    /// constant slot, mapping root or array base of `key`, which may be a folded entry, with the
    /// number of mapping levels of `key`.
    fn record_key(
        &mut self,
        cx: &mut SymCx,
        storage: Option<AccountStorage>,
        key: &SymExpr,
    ) -> Option<(U256, usize)> {
        let slots = storage_mapping_slot_words(cx, key);
        let root = slots.last().and_then(SymExpr::as_const);
        if key.as_const().is_none() {
            let accessed = self.storages.entry(storage).or_default();
            if let Some(root) = root {
                let deepest = accessed.roots.entry(root).or_default();
                *deepest = slots.len().max(*deepest);
                self.roots.entry(root).or_default();
                if let [.., nested, _] = &slots[..]
                    && let Some((_, offset)) = nested.storage_layout_key(cx)
                    && let Some(offset) = offset.as_const()
                {
                    self.nested.insert((root, offset));
                }
            } else if let Some((base, _)) = key.storage_layout_key(cx)
                && base.as_const().is_none()
            {
                accessed.unknown_root = accessed.unknown_root.max(Some(slots.len()));
            }
        }
        self.slots.extend(key.as_const());
        let constant = root.or_else(|| key.constant_term())?;
        if is_unknown_slot(cx, constant) {
            self.unexplained.insert(constant);
        }
        Some((constant, slots.len()))
    }

    /// Searches the unexplained constants among the entries of the recorded mappings, see
    /// [`FoldedSlots::record_access`].
    fn search(&mut self, cx: &mut SymCx, deadline: Option<Instant>) {
        if self.unexplained.is_empty() || self.sizes() == self.searched {
            return;
        }
        for &slot in &self.slots[self.hashed_slots..] {
            let slot = B256::from(slot);
            cx.record_slot_preimage(keccak256(slot).into(), slot.as_slice());
        }
        self.hashed_slots = self.slots.len();
        for (&root, hashed) in &mut self.roots {
            let keys = &self.keys[*hashed..];
            if keys.is_empty() {
                continue;
            }
            if self.entries.len() + keys.len() > MAX_ACCESSED_MAPPING_HASHES
                || past_deadline(deadline)
            {
                break;
            }
            Arc::make_mut(&mut self.entries)
                .extend(keys.iter().map(|&key| (mapping_preimage(key, root).0, (key, root))));
            *hashed = self.keys.len();
        }
        for &slot in &self.unexplained {
            if let Some((&hash, &(key, root))) = self.entries.range(..=slot).next_back()
                && is_entry_member(hash, slot)
            {
                cx.record_slot_preimage(hash, &mapping_preimage(key, root).1);
            }
        }
        self.search_nested(cx, deadline);
        self.unexplained.retain(|&slot| is_unknown_slot(cx, slot));
        self.searched = self.sizes();
    }

    fn sizes(&self) -> [usize; 6] {
        [
            self.keys.len(),
            self.codes.len(),
            self.roots.len(),
            self.nested.len(),
            self.slots.len(),
            self.unexplained.len(),
        ]
    }

    /// Searches the constants of the codes that push an unexplained one among the entries of the
    /// recorded nested mappings, at the literals and the constants of that code.
    fn search_nested(&mut self, cx: &mut SymCx, deadline: Option<Instant>) {
        for code in self.codes.values_mut() {
            if code.searched == self.nested.len()
                || !self.unexplained.iter().any(|&slot| holds_entry_of(&code.constants, slot))
            {
                continue;
            }
            let keys = self.keys[..self.literals].iter().chain(&code.constants);
            let keys = keys.copied().collect::<HashSet<_>>();
            for &(root, offset) in &self.nested[code.searched..] {
                let hashes = keys.len().pow(2);
                if self.nested_hashes + hashes > MAX_NESTED_MAPPING_HASHES {
                    break;
                }
                self.nested_hashes += hashes;
                if !search_pairs(cx, root, offset, &keys, &code.constants, deadline) {
                    return;
                }
                code.searched += 1;
            }
        }
    }

    /// Searches the constants of the codes that push a folded one with an unknown key among the
    /// entries of the mappings next to the recorded ones, such as those of other members of a
    /// diamond storage struct, the nearest first.
    fn search_members(&mut self, cx: &mut SymCx, deadline: Option<Instant>) {
        let folded = || self.storages.values().flat_map(|accessed| accessed.folded.keys());
        let sizes = [self.roots.len(), self.codes.len(), folded().count()];
        if self.searched_members == sizes {
            return;
        }
        self.searched_members = sizes;
        let has_unknown_key = |cx: &SymCx, code: &AccessingCode| {
            folded().any(|&slot| is_unknown_slot(cx, slot) && holds_entry_of(&code.constants, slot))
        };
        let codes = self.codes.values().filter(|code| has_unknown_key(cx, code));
        let mut constants = codes.flat_map(|code| &code.constants).copied().collect::<Vec<_>>();
        constants.sort_unstable();
        let pairs = self.keys[..self.literals].iter().chain(&constants);
        let pairs = pairs.copied().collect::<HashSet<_>>();
        for distance in (1..=MAX_MEMBER_DISTANCE).map(U256::from) {
            for root in self.roots.keys().filter(|root| root.bit_len() > 128) {
                for slot in [root.wrapping_sub(distance), root.wrapping_add(distance)] {
                    let hashes = self.keys.len() + pairs.len().pow(2);
                    if self.nested_hashes + hashes > MAX_NESTED_MAPPING_HASHES {
                        return;
                    }
                    self.nested_hashes += hashes;
                    for &key in self.keys.iter() {
                        let (hash, preimage) = mapping_preimage(key, slot);
                        if holds_entry_member(&constants, hash) {
                            cx.record_slot_preimage(hash, &preimage);
                        }
                    }
                    if !search_pairs(cx, slot, U256::ZERO, &pairs, &constants, deadline) {
                        return;
                    }
                }
            }
            if !self.codes.values().any(|code| has_unknown_key(cx, code)) {
                return;
            }
        }
    }
}

/// Records the preimages of the `constants` that are entries of a nested mapping, at `offset` in
/// the entries of the one at `root`, for two of the `keys`. Returns `false` past the deadline.
fn search_pairs(
    cx: &mut SymCx,
    root: U256,
    offset: U256,
    keys: &HashSet<U256>,
    constants: &[U256],
    deadline: Option<Instant>,
) -> bool {
    for &key in keys {
        if past_deadline(deadline) {
            return false;
        }
        let (hash, preimage) = mapping_preimage(key, root);
        let slot = hash.wrapping_add(offset);
        for &nested_key in keys {
            let (nested_hash, nested_preimage) = mapping_preimage(nested_key, slot);
            if holds_entry_member(constants, nested_hash) {
                cx.record_slot_preimage(hash, &preimage);
                cx.record_slot_preimage(nested_hash, &nested_preimage);
            }
        }
    }
    true
}

/// Returns whether the ascending `constants` hold the slot of a word of the mapping entry at
/// `entry`.
fn holds_entry_member(constants: &[U256], entry: U256) -> bool {
    let next = constants.partition_point(|&constant| constant < entry);
    constants.get(next).is_some_and(|&constant| is_entry_member(entry, constant))
}

/// Returns whether the ascending `constants` hold `slot` or the mapping entry that it is a word of.
fn holds_entry_of(constants: &[U256], slot: U256) -> bool {
    let end = constants.partition_point(|&constant| constant <= slot);
    end > 0 && is_entry_member(constants[end - 1], slot)
}

/// Returns whether `slot` is the slot of a word of the mapping entry at `entry`.
fn is_entry_member(entry: U256, slot: U256) -> bool {
    slot.wrapping_sub(entry) < U256::ONE << STORAGE_LAYOUT_OFFSET_BITS
}

/// Returns whether solc folded the constant `slot` for a key that the run does not know, as the
/// bytecode of a contract of the project holds it, but no source spells it, as a number or as the
/// string that it hashes, such as the label of an ERC-1967 slot or of an ERC-7201 namespace.
pub(crate) fn is_folded_slot(cx: &SymCx, executor: &ExecutorView<'_>, slot: U256) -> bool {
    is_unknown_slot(cx, slot)
        && executor.source_constants.zip(executor.known_contracts).is_some_and(
            |(constants, contracts)| {
                has_constant_near(constants.compiled(contracts), slot)
                    && !has_constant_near(&constants.spelled(contracts).slots, slot)
            },
        )
}

/// Returns whether one of the `constants` is at most `2^64` away from `slot`.
fn has_constant_near(constants: &BTreeSet<U256>, slot: U256) -> bool {
    let distance = U256::ONE << STORAGE_LAYOUT_OFFSET_BITS;
    constants.range(slot.saturating_sub(distance)..=slot.saturating_add(distance)).next().is_some()
}

/// Returns whether `slot` is a constant slot that no folded mapping entry `keccak(..) + offset`
/// with an offset below `2^64` reaches. A slot whose top 128 bits are all zeros or all ones, such
/// as solady's `_TOTAL_SUPPLY_SLOT` or `_OWNER_SLOT`, is such an entry only for a hash with at
/// least 127 leading zero or one bits, and one whose low 128 bits are all zeros, such as a
/// left-aligned selector, only for a hash with 64 zero or one bits above the offset. EIP-1967 proxy
/// slots and registered ERC-7201 namespace members derive from a hash of a label, so an entry
/// landing on one would need a near-collision with that hash, which the hash assumptions already
/// exclude.
pub(crate) fn is_fixed_slot(cx: &SymCx, slot: U256) -> bool {
    let high = slot >> 128usize;
    high.is_zero()
        || high == U256::MAX >> 128
        || slot.trailing_zeros() >= 128
        || is_library_slot(slot)
        || cx.is_namespace_slot(slot)
}

/// Returns whether `slot` is an EIP-1967 proxy slot, `keccak256(label) - 1`, or the ERC-7201 root
/// of OpenZeppelin's `ReentrancyGuard`. No storage layout declares them, since contracts access
/// them through a constant. A folded nested mapping entry equal to one would need a near-preimage
/// of the label's hash, which the preimage-resistance assumption already excludes. Every call
/// through a proxy reads the implementation slot, UUPS implementations push it, and guarded
/// functions read the guard, so searching them would spend the nested budget on the contracts with
/// the most constants.
fn is_library_slot(slot: U256) -> bool {
    [
        EIP1967_IMPLEMENTATION_SLOT,
        EIP1967_ADMIN_SLOT,
        EIP1967_BEACON_SLOT,
        OPENZEPPELIN_REENTRANCY_GUARD_SLOT,
    ]
    .iter()
    .any(|known| U256::from_be_bytes(known.0) == slot)
}

/// Returns the slots occupied by ERC-7201 namespace members, or by the other variables of `layout`:
/// every slot of an in-place variable, up to [`MAX_NAMESPACE_SLOTS_PER_VARIABLE`], and the head
/// slot of a mapping, dynamic array, `bytes` or `string`. Entries hashed off a head slot are not
/// declared slots.
fn declared_slots(layout: &StorageLayout, namespaced: bool) -> impl Iterator<Item = U256> {
    let entries = layout.storage.iter().filter(move |entry| {
        // Foundry scopes the type IDs of entries added from an ERC-7201 storage annotation.
        (unscoped_type_id(&entry.storage_type) != entry.storage_type) == namespaced
    });
    entries.filter_map(|entry| Some((entry, entry.slot.parse::<U256>().ok()?))).flat_map(
        |(entry, slot)| {
            let words = layout
                .types
                .get(&entry.storage_type)
                .filter(|ty| ty.encoding == ENCODING_INPLACE)
                .and_then(|ty| ty.number_of_bytes.parse::<u64>().ok())
                .map_or(1, |bytes| bytes.div_ceil(32).clamp(1, MAX_NAMESPACE_SLOTS_PER_VARIABLE));
            (0..words).map(move |word| slot.wrapping_add(U256::from(word)))
        },
    )
}

/// Returns the bytes of `code`, with zeros for the symbolic ones.
fn concrete_code(cx: &mut SymCx, code: &SymCode) -> Vec<u8> {
    code.bytes().as_concrete_slice().map_or_else(
        || {
            (0..code.len())
                .map(|idx| code.bytes().byte(cx, idx).as_const().map_or(0, |byte| byte.to()))
                .collect()
        },
        <[u8]>::to_vec,
    )
}

fn past_deadline(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|deadline| Instant::now() >= deadline)
}

/// Returns the right-aligned values of the `PUSH` immediates in `code`, and the constants that it
/// makes of them: the words that it copies from its own data, where solc keeps constants that the
/// code uses several times, and the inverses, which are shorter for a constant that starts with two
/// bytes of ones.
fn push_immediates(code: &[u8]) -> impl Iterator<Item = U256> {
    let push_size = |op: u8| match op {
        opcode::PUSH0..=opcode::PUSH32 => Some(usize::from(op - opcode::PUSH0)),
        _ => None,
    };
    let mut pc = 0;
    let mut made = None;
    std::iter::from_fn(move || {
        if made.is_some() {
            return made.take();
        }
        while let Some(&op) = code.get(pc) {
            pc += 1;
            let Some(len) = push_size(op) else { continue };
            let value = U256::from_be_slice(&code[pc..code.len().min(pc + len)]);
            pc += len;
            // One instruction between the offset and the `CODECOPY` gives the destination.
            let size = code.get(pc).map_or(0, |&op| push_size(op).unwrap_or_default());
            if code.get(pc + 1 + size) == Some(&opcode::CODECOPY)
                && let Ok(offset) = usize::try_from(value)
                && let Some(word) = code.get(offset..).and_then(<[u8]>::first_chunk::<32>)
            {
                made = Some(U256::from_be_bytes(*word));
            } else if code.get(pc) == Some(&opcode::NOT) {
                made = Some(!value);
            }
            return Some(value);
        }
        None
    })
}

/// Returns the function selectors among the ascending `constants` of a code, as left-aligned keys.
fn pushed_selectors(constants: &[U256]) -> impl Iterator<Item = U256> {
    constants.iter().take_while(|constant| constant.bit_len() <= 32).map(|&key| key << 224usize)
}

/// Returns the selectors of the functions and errors of `contracts` and the ids of the interfaces
/// among them as left-aligned keys.
fn interface_keys(contracts: &ContractsByArtifact) -> BTreeSet<U256> {
    let key = |selector: Selector| U256::from_be_bytes(B256::right_padding_from(&selector[..]).0);
    let mut keys = BTreeSet::new();
    let mut interfaces = BTreeSet::new();
    for contract in contracts.values() {
        let functions = contract.abi.functions().map(|function| key(function.selector()));
        let functions = functions.collect::<BTreeSet<_>>();
        keys.extend(&functions);
        keys.extend(contract.abi.errors().map(|error| key(error.selector())));
        if contract.bytecode().is_none() {
            interfaces.insert(functions);
        }
    }
    // The id of an interface is the XOR of the selectors that it declares itself, without those of
    // the ones that it extends: one, two, or all whose functions it has.
    for interface in &interfaces {
        let bases = interfaces.iter().filter(|base| base.is_subset(interface)).collect::<Vec<_>>();
        let mut insert = |inherited: BTreeSet<&U256>| {
            let own = interface.iter().filter(|selector| !inherited.contains(selector));
            keys.insert(own.fold(U256::ZERO, |id, selector| id ^ *selector));
        };
        insert(BTreeSet::new());
        for (index, base) in bases.iter().enumerate() {
            bases[..=index].iter().for_each(|other| insert(base.union(other).collect()));
        }
        insert(
            bases.iter().filter(|base| **base != interface).flat_map(|base| base.iter()).collect(),
        );
    }
    keys
}

/// Calls `hash` for every candidate key that fits the key type of the mapping at `slot`, descending
/// into struct members, the first [`MAX_MAPPING_ARRAY_ELEMENTS`] elements of a fixed-size array,
/// and `levels - 1` nested mapping levels through the returned hash. Returns `false` when `hash`
/// stopped the walk.
fn walk_mapping_slots(
    cx: &mut SymCx,
    layout: &StorageLayout,
    slot: U256,
    type_id: &str,
    keys: &[U256],
    levels: usize,
    hash: &mut impl FnMut(&mut SymCx, U256, U256) -> Option<U256>,
) -> bool {
    let Some(ty) = layout.types.get(type_id) else { return true };
    if levels == 0 {
        return true;
    }
    if ty.encoding == ENCODING_MAPPING {
        let Some((key_ty, value_id)) =
            ty.key.as_deref().and_then(|key| layout.types.get(key)).zip(ty.value.as_deref())
        else {
            return true;
        };
        for &key in keys.iter().filter(|&&key| key_fits(key_ty, key)) {
            let Some(value_slot) = hash(cx, key, slot) else { return false };
            if !walk_mapping_slots(cx, layout, value_slot, value_id, keys, levels - 1, hash) {
                return false;
            }
        }
    } else if let Some(members) = struct_members(ty) {
        for member in &members {
            if let Ok(offset) = member.slot.parse::<U256>() {
                let slot = slot.wrapping_add(offset);
                if !walk_mapping_slots(cx, layout, slot, &member.storage_type, keys, levels, hash) {
                    return false;
                }
            }
        }
    } else if let Some((element_id, words, len)) = array_elements(layout, ty)
        && has_nested_mapping(layout, element_id, 1)
    {
        for index in 0..len.min(MAX_MAPPING_ARRAY_ELEMENTS) {
            let slot = slot.wrapping_add(U256::from(index) * U256::from(words));
            if !walk_mapping_slots(cx, layout, slot, element_id, keys, levels, hash) {
                return false;
            }
        }
    }
    true
}

/// Returns whether `key` is a value of the mapping key type `ty` as `abi.encode` pads it.
fn key_fits(ty: &StorageType, key: U256) -> bool {
    let Ok(bytes) = ty.number_of_bytes.parse::<usize>() else { return false };
    let bits = bytes * 8;
    if bits == 0 || bits > 256 || ty.label == "string" || ty.label == "bytes" {
        // Dynamic keys are hashed from their bytes, not from a padded word.
        false
    } else if ty.label.starts_with("int") {
        let magnitude = U256::ONE << (bits - 1);
        key < magnitude || key >= U256::ZERO.wrapping_sub(magnitude)
    } else if ty.label.starts_with("bytes") {
        key.trailing_zeros() >= 256 - bits
    } else {
        bits == 256 || key < U256::ONE << bits
    }
}

/// Returns `keccak(key . slot)` and its 64-byte preimage.
fn mapping_preimage(key: U256, slot: U256) -> (U256, [u8; 64]) {
    let mut bytes = [0u8; 64];
    bytes[..32].copy_from_slice(B256::from(key).as_slice());
    bytes[32..].copy_from_slice(B256::from(slot).as_slice());
    (keccak256(bytes).into(), bytes)
}

/// Returns whether `type_id` holds a mapping `depth` mapping levels deep, through struct members
/// and the elements of fixed-size arrays.
fn has_nested_mapping(layout: &StorageLayout, type_id: &str, depth: usize) -> bool {
    let Some(ty) = layout.types.get(type_id) else { return false };
    if ty.encoding == ENCODING_MAPPING {
        depth <= 1
            || ty.value.as_deref().is_some_and(|value| has_nested_mapping(layout, value, depth - 1))
    } else if let Some(members) = struct_members(ty) {
        members.iter().any(|member| has_nested_mapping(layout, &member.storage_type, depth))
    } else {
        array_elements(layout, ty)
            .is_some_and(|(element_id, ..)| has_nested_mapping(layout, element_id, depth))
    }
}

/// Records the hashes of the source's string and hex literals, which solc folds into constants for
/// `keccak256("...")`, so a symbolic hash compares with them by its input.
fn record_literal_hashes(cx: &mut SymCx, literals: &LiteralMaps, deadline: Option<Instant>) {
    let strings = literals.strings.iter().map(String::as_bytes);
    for bytes in strings.chain(literals.bytes.iter().map(|bytes| bytes.as_ref())) {
        if past_deadline(deadline) {
            return;
        }
        cx.record_concrete_keccak_preimage_bytes(keccak256(bytes).into(), bytes);
    }
}

/// Returns the members of the in-place struct type `ty`.
fn struct_members(ty: &StorageType) -> Option<Vec<Storage>> {
    let members = ty.other.get("members").filter(|_| ty.encoding == ENCODING_INPLACE)?;
    serde_json::from_value(members.clone()).ok()
}

/// Returns the type of the elements of the fixed-size array type `ty`, the number of slots of
/// each, and their number, if they fill whole slots.
fn array_elements<'a>(layout: &StorageLayout, ty: &'a StorageType) -> Option<(&'a str, u64, u64)> {
    let element_id = ty.other.get("base").filter(|_| ty.encoding == ENCODING_INPLACE)?.as_str()?;
    let words = layout.types.get(element_id)?.number_of_bytes.parse::<u64>().ok()?.div_ceil(32);
    let len = ty.number_of_bytes.parse::<U256>().ok()?.div_ceil(U256::from(32))
        / U256::from(words.max(1));
    Some((element_id, words, len.saturating_to()))
}
