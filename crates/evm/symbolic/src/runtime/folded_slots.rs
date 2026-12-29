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
//! match is recorded. A registered preimage is a real one, so this adds no unsoundness; constants
//! that no candidate produces, such as ERC-1967 and ERC-7201 roots, stay fixed slots. The EIP-1967
//! proxy slots, the slot of OpenZeppelin's `ReentrancyGuard`, and registered ERC-7201 namespace
//! members are never searched, even when another contract's bytecode also pushes the constant.
//! These slots, and slots whose top 128 bits are all zeros or all ones, are also treated as fixed
//! slots in mapping-preimage comparisons and in the zero-init selection of cached slots, where an
//! unresolved constant otherwise stays a possible alias of a symbolic key. An explicit
//! Solidity layout base can be chosen to coincide with a folded mapping entry and must still be
//! searched.
//!
//! Solc also folds `keccak256` of a string or hex literal, so the hashes of the source's string and
//! hex literals are recorded too. The source literals come from the fuzz dictionary, which only
//! collects those of the `src` and `test` directories, up to `max_fuzz_dictionary_literals`.

use super::*;
use alloy_primitives::b256;
use foundry_common::{
    constants::{EIP1967_ADMIN_SLOT, EIP1967_BEACON_SLOT, EIP1967_IMPLEMENTATION_SLOT},
    namespaced_storage::unscoped_type_id,
    slot_identifier::{ENCODING_INPLACE, ENCODING_MAPPING},
};
use foundry_compilers::artifacts::{Storage, StorageLayout, StorageType};
use foundry_evm::fuzz::strategies::LiteralMaps;
use std::collections::BTreeSet;

const MAX_NESTED_MAPPING_HASHES: usize = 1 << 18;

/// Maximum number of hashes spent per run on the constant roots of compared mapping chains, kept
/// apart from [`MAX_NESTED_MAPPING_HASHES`] so that a root cannot exhaust the search of constant
/// slots. A walk hashes every pair of candidate keys, so this covers one walk over about 1400 keys,
/// such as those of an optimized OpenZeppelin Governor; the roots compared in a run share it.
const MAX_ROOT_MAPPING_HASHES: usize = 1 << 21;

/// Maximum number of slots recorded for one in-place namespace member. The remaining slots of a
/// larger variable, such as a large fixed-size array, are still searched.
const MAX_NAMESPACE_SLOTS_PER_VARIABLE: u64 = 1 << 10;

/// The root of the ERC-7201 namespace `openzeppelin.storage.ReentrancyGuard`, which OpenZeppelin's
/// `ReentrancyGuard` hard-codes without an annotation.
const OPENZEPPELIN_REENTRANCY_GUARD_SLOT: B256 =
    b256!("0x9b779b17422d0df92223018b32b4d1fa46e071723d6817e2486d003becc55f00");

/// Candidate keys and storage layouts of the deployed contracts, kept to resolve the nested level
/// of a folded mapping slot on demand.
#[derive(Clone, Default)]
pub(crate) struct FoldedSlots {
    contracts: Vec<FoldedContract>,
    /// Slots already searched for a nested preimage.
    searched: HashSet<U256>,
    /// Constant slots accessed before any key that may name a nested mapping entry.
    pending: BTreeSet<U256>,
    /// Whether the run accessed a key that may name a nested mapping entry.
    nested_access: bool,
    /// Mapping roots already searched for a nested preimage.
    searched_roots: HashSet<U256>,
    nested_hashes: usize,
    /// Hashes spent on compared mapping roots in this run.
    root_hashes: usize,
    /// Whether a registered contract declares a mapping nested three levels deep, the only kind
    /// whose entries can be rooted at a folded nested mapping root.
    has_three_level_mapping: bool,
}

#[derive(Clone)]
struct FoldedContract {
    layout: Arc<StorageLayout>,
    keys: Vec<U256>,
    constants: HashSet<U256>,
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
        let Some(known_contracts) = executor.known_contracts else { return folded };
        let literals = executor
            .literals
            .map(|literals| {
                literals
                    .get()
                    .words
                    .values()
                    .flatten()
                    .map(|word| (*word).into())
                    .collect::<HashSet<U256>>()
            })
            .unwrap_or_default();
        for &address in &executor.account_addresses {
            if let Ok(Some(account)) = executor.backend.basic(address)
                && let Some(code) = &account.code
                && !code.is_empty()
                && let Some((_, contract)) =
                    known_contracts.find_by_deployed_code_exact(code.original_byte_slice())
                && let Some(layout) = &contract.storage_layout
            {
                let constants = push_immediates(code.original_byte_slice()).collect::<HashSet<_>>();
                let mut keys = literals.iter().chain(&constants).copied().collect::<Vec<_>>();
                keys.sort_unstable();
                keys.dedup();
                // `setUp` often keys entries by deployed accounts, such as the test contract. A
                // folded nested slot only has constant keys, so the nested search skips them.
                let mut first_level_keys = keys.clone();
                first_level_keys.extend(
                    executor.account_addresses.iter().map(|&address| address_word(address)),
                );
                first_level_keys.sort_unstable();
                first_level_keys.dedup();
                let namespace_slots = namespace_slots(layout);
                cx.record_namespace_slots(namespace_slots.iter().copied());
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
                                    record_preimage_bytes(cx, hash, &bytes);
                                    hash
                                })
                            },
                        )
                    {
                        return folded;
                    }
                }
                folded.has_three_level_mapping |= layout
                    .storage
                    .iter()
                    .any(|entry| has_nested_mapping(layout, &entry.storage_type, 3));
                folded.contracts.push(FoldedContract { layout: layout.clone(), keys, constants });
            }
        }
        folded
    }

    /// Returns whether a registered contract declares a mapping nested three levels deep.
    pub(crate) const fn has_three_level_mapping(&self) -> bool {
        self.has_three_level_mapping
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
            if !is_fixed_slot(cx, slot) && !self.searched.contains(&slot) {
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
    /// whose code pushes `slot`. The code, not the storage account, decides the layout, so this
    /// also covers a proxy that delegates to the contract. Each constant slot is searched once, so
    /// a run that never accesses such a slot pays nothing for the key product. A `mapping_root`
    /// slot, the constant root of a compared mapping chain, is only searched in variables whose
    /// nested level holds a mapping.
    pub(crate) fn resolve_nested(
        &mut self,
        cx: &mut SymCx,
        slot: U256,
        mapping_root: bool,
        deadline: Option<Instant>,
    ) -> bool {
        let max_offset = U256::ONE << STORAGE_LAYOUT_OFFSET_BITS;
        if is_fixed_slot(cx, slot)
            || self.searched.contains(&slot)
            || (mapping_root && self.searched_roots.contains(&slot))
            || cx.concrete_keccak_base(slot, STORAGE_LAYOUT_OFFSET_BITS).is_some()
        {
            return true;
        }
        let (hashes, max_hashes) = if mapping_root {
            (&mut self.root_hashes, MAX_ROOT_MAPPING_HASHES)
        } else {
            (&mut self.nested_hashes, MAX_NESTED_MAPPING_HASHES)
        };
        let mut found = false;
        'search: for contract in self.contracts.iter().filter(|c| c.constants.contains(&slot)) {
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
                        if *hashes >= max_hashes || past_deadline(deadline) {
                            return None;
                        }
                        *hashes += 1;
                        let (hash, bytes) = mapping_preimage(key, base);
                        if slot.wrapping_sub(hash) < max_offset {
                            record_preimage_bytes(cx, hash, &bytes);
                            found = true;
                            return None;
                        }
                        Some(hash)
                    },
                );
                if found {
                    break 'search;
                }
                if !completed {
                    return false;
                }
            }
        }
        if mapping_root { &mut self.searched_roots } else { &mut self.searched }.insert(slot);
        true
    }
}

/// Returns whether `slot` is a constant slot that no folded mapping entry `keccak(..) + offset`
/// with an offset below `2^64` reaches. A slot whose top 128 bits are all zeros or all ones, such
/// as solady's `_TOTAL_SUPPLY_SLOT` or `_OWNER_SLOT`, is such an entry only for a hash with at
/// least 127 leading zero or one bits. EIP-1967 proxy slots and registered ERC-7201 namespace
/// members derive from a hash of a label, so an entry landing on one would need a near-collision
/// with that hash, which the hash assumptions already exclude.
pub(crate) fn is_fixed_slot(cx: &SymCx, slot: U256) -> bool {
    let high = slot >> 128usize;
    high.is_zero()
        || high == U256::MAX >> 128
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

/// Returns the slots occupied by ERC-7201 namespace members: every slot of an in-place variable, up
/// to [`MAX_NAMESPACE_SLOTS_PER_VARIABLE`], and the head slot of a mapping, dynamic array, `bytes`
/// or `string`. Entries hashed off a head slot are not declared slots.
fn namespace_slots(layout: &StorageLayout) -> HashSet<U256> {
    let mut slots = HashSet::default();
    for entry in &layout.storage {
        // Foundry scopes the type IDs of entries added from an ERC-7201 storage annotation.
        if unscoped_type_id(&entry.storage_type) == entry.storage_type {
            continue;
        }
        let Ok(slot) = entry.slot.parse::<U256>() else { continue };
        let words = layout
            .types
            .get(&entry.storage_type)
            .filter(|ty| ty.encoding == ENCODING_INPLACE)
            .and_then(|ty| ty.number_of_bytes.parse::<u64>().ok())
            .map_or(1, |bytes| bytes.div_ceil(32).clamp(1, MAX_NAMESPACE_SLOTS_PER_VARIABLE));
        for word in 0..words {
            slots.insert(slot.wrapping_add(U256::from(word)));
        }
    }
    slots
}

fn past_deadline(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|deadline| Instant::now() >= deadline)
}

/// Returns the right-aligned values of the `PUSH` immediates in `code`.
fn push_immediates(code: &[u8]) -> impl Iterator<Item = U256> {
    let mut pc = 0;
    std::iter::from_fn(move || {
        while let Some(&op) = code.get(pc) {
            pc += 1;
            if let opcode::PUSH1..=opcode::PUSH32 = op {
                let len = usize::from(op - opcode::PUSH1 + 1);
                let data = &code[pc..code.len().min(pc + len)];
                pc += len;
                return Some(U256::from_be_slice(data));
            }
        }
        None
    })
}

/// Calls `hash` for every candidate key that fits the key type of the mapping at `slot`, descending
/// into struct members and `levels - 1` nested mapping levels through the returned hash. Returns
/// `false` when `hash` stopped the walk.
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

fn record_preimage_bytes(cx: &mut SymCx, hash: U256, bytes: &[u8]) {
    let preimage = bytes.iter().map(|&byte| SymExpr::constant(cx, U256::from(byte))).collect();
    cx.record_concrete_keccak_preimage(hash, preimage);
}

/// Returns whether `type_id` holds a mapping `depth` mapping levels deep, through struct members.
fn has_nested_mapping(layout: &StorageLayout, type_id: &str, depth: usize) -> bool {
    let Some(ty) = layout.types.get(type_id) else { return false };
    if ty.encoding == ENCODING_MAPPING {
        depth <= 1
            || ty.value.as_deref().is_some_and(|value| has_nested_mapping(layout, value, depth - 1))
    } else if let Some(members) = struct_members(ty) {
        members.iter().any(|member| has_nested_mapping(layout, &member.storage_type, depth))
    } else {
        false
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
        record_preimage_bytes(cx, keccak256(bytes).into(), bytes);
    }
}

/// Returns the members of the in-place struct type `ty`.
fn struct_members(ty: &StorageType) -> Option<Vec<Storage>> {
    let members = ty.other.get("members").filter(|_| ty.encoding == ENCODING_INPLACE)?;
    serde_json::from_value(members.clone()).ok()
}
