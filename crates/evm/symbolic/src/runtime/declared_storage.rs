//! Bits of a storage slot that the variables of a Solidity storage layout occupy.
//!
//! Compiled code only ever writes zero to the bits of a slot that no variable occupies, but may
//! either keep or clear them when it writes the slot's variables. Arbitrary storage has to leave
//! those bits zero for the two to agree. Slots that the layout does not resolve, such as those
//! assembly computes, have no known occupied bits.

use super::*;
use foundry_common::slot_identifier::{
    ENCODING_BYTES, ENCODING_DYN_ARRAY, ENCODING_INPLACE, ENCODING_MAPPING,
};
use foundry_compilers::artifacts::StorageType;

/// Records the hashes that the elements of the dynamic state variables of `layout` start at, which
/// the optimizer folds into constants.
pub(crate) fn record_declared_array_slots(cx: &mut SymCx, layout: &StorageLayout) {
    for entry in &layout.storage {
        if let Some(ty) = layout.types.get(&entry.storage_type)
            && ty.encoding == ENCODING_DYN_ARRAY
            && let Ok(slot) = entry.slot.parse::<U256>()
        {
            let bytes = slot.to_be_bytes::<32>();
            record_preimage_bytes(cx, keccak256(bytes).into(), &bytes);
        }
    }
}

/// Returns the bits of the slot at `key` that the variables of `layout` may set, or `None` when
/// the layout does not tell what the slot holds.
pub(crate) fn occupied_storage_bits(
    cx: &mut SymCx,
    layout: &StorageLayout,
    key: &SymExpr,
) -> Option<U256> {
    if let Some(slot) = key.as_const()
        && let Some(bits) = declared_bits(layout, slot)
    {
        return Some(bits);
    }
    let (base, offset) = key.storage_layout_key(cx)?;
    match hashed_value(cx, layout, &base)? {
        HashedValue::Mapping(value) => type_bits(layout, value, offset.as_const()?),
        HashedValue::Array(element) => array_bits(layout, element, offset.as_const()),
    }
}

/// What a storage hash is the first slot of, by type ID.
enum HashedValue<'a> {
    /// The value of a mapping entry.
    Mapping(&'a str),
    /// The elements of a dynamic array.
    Array(&'a str),
}

/// Returns what the layout stores from the slot `hash` on.
fn hashed_value<'a>(
    cx: &mut SymCx,
    layout: &'a StorageLayout,
    hash: &SymExpr,
) -> Option<HashedValue<'a>> {
    if let Some(bytes) = hash.keccak_preimage(cx, 64) {
        let slot = SymExpr::from_bytes(cx, bytes[32..64].iter().cloned());
        let ty = container_at(cx, layout, &slot)?;
        return (ty.encoding == ENCODING_MAPPING)
            .then_some(ty.value.as_deref())
            .flatten()
            .map(HashedValue::Mapping);
    }
    let bytes = hash.keccak_preimage(cx, 32)?;
    let slot = SymExpr::from_bytes(cx, bytes[..32].iter().cloned());
    let ty = container_at(cx, layout, &slot)?;
    if ty.encoding == ENCODING_DYN_ARRAY { array_base(ty).map(HashedValue::Array) } else { None }
}

/// Returns the type of the mapping or dynamic array whose head slot is `slot`.
fn container_at<'a>(
    cx: &mut SymCx,
    layout: &'a StorageLayout,
    slot: &SymExpr,
) -> Option<&'a StorageType> {
    if let Some(slot) = slot.as_const()
        && let Some(ty) = declared_variables(layout, slot)
            .find_map(|(entry, word)| type_container(layout, &entry.storage_type, word))
    {
        return Some(ty);
    }
    let (base, offset) = slot.storage_layout_key(cx)?;
    match hashed_value(cx, layout, &base)? {
        HashedValue::Mapping(value) => type_container(layout, value, offset.as_const()?),
        HashedValue::Array(element) => {
            let words = type_words(layout.types.get(element)?)?;
            let word = if words == U256::ONE { U256::ZERO } else { offset.as_const()? % words };
            type_container(layout, element, word)
        }
    }
}

/// Returns the variables declared at or before `slot`, with the distance to it in slots.
fn declared_variables(
    layout: &StorageLayout,
    slot: U256,
) -> impl Iterator<Item = (&Storage, U256)> {
    layout.storage.iter().filter_map(move |entry| {
        let word = slot.checked_sub(entry.slot.parse::<U256>().ok()?)?;
        Some((entry, word))
    })
}

/// Returns the bits of the constant `slot` that declared variables occupy.
fn declared_bits(layout: &StorageLayout, slot: U256) -> Option<U256> {
    union_bits(
        declared_variables(layout, slot)
            .map(|(entry, word)| variable_bits(layout, entry, word))
            .collect::<Vec<_>>(),
    )
}

/// Returns the bits that `variable` occupies `word` slots after its first one.
fn variable_bits(layout: &StorageLayout, variable: &Storage, word: U256) -> Option<U256> {
    let offset = usize::try_from(variable.offset).ok()?;
    Some(type_bits(layout, &variable.storage_type, word)? << (offset * 8))
}

fn union_bits(bits: impl IntoIterator<Item = Option<U256>>) -> Option<U256> {
    bits.into_iter().flatten().reduce(|left, right| left | right)
}

/// Returns the bits that a value of type `type_id` occupies `word` slots after its first one, or
/// `None` past its end.
fn type_bits(layout: &StorageLayout, type_id: &str, word: U256) -> Option<U256> {
    let ty = layout.types.get(type_id)?;
    if word >= type_words(ty)? {
        return None;
    }
    if ty.encoding != ENCODING_INPLACE {
        // The head slot of a mapping is unused, and those of the others hold a length.
        return [ENCODING_MAPPING, ENCODING_DYN_ARRAY, ENCODING_BYTES]
            .contains(&ty.encoding.as_str())
            .then_some(U256::MAX);
    }
    if let Some(members) = struct_members(ty) {
        return union_bits(members.iter().map(|member| {
            let word = word.checked_sub(member.slot.parse::<U256>().ok()?)?;
            variable_bits(layout, member, word)
        }));
    }
    if let Some(element) = array_base(ty) {
        return array_bits(layout, element, Some(word));
    }
    if ty.label == "bool" {
        return Some(U256::ONE);
    }
    let bits = ty.number_of_bytes.parse::<usize>().ok()? * 8;
    Some(U256::MAX >> 256usize.checked_sub(bits)?)
}

/// Returns the bits that elements of type `element` occupy `word` slots after the first slot of
/// their array, or in each of its slots without `word`.
fn array_bits(layout: &StorageLayout, element: &str, word: Option<U256>) -> Option<U256> {
    let ty = layout.types.get(element)?;
    let words = type_words(ty)?;
    if words > U256::ONE {
        return type_bits(layout, element, word? % words);
    }
    let bits = type_bits(layout, element, U256::ZERO)?;
    let bytes = ty.number_of_bytes.parse::<usize>().ok()?;
    union_bits((0..32 / bytes).map(|index| Some(bits << (index * bytes * 8))))
}

/// Returns the mapping or dynamic array that a value of type `type_id` holds `word` slots after
/// its first one.
fn type_container<'a>(
    layout: &'a StorageLayout,
    type_id: &str,
    word: U256,
) -> Option<&'a StorageType> {
    let ty = layout.types.get(type_id)?;
    if word >= type_words(ty)? {
        return None;
    }
    if ty.encoding != ENCODING_INPLACE {
        return Some(ty);
    }
    if let Some(members) = struct_members(ty) {
        return members.iter().find_map(|member| {
            let word = word.checked_sub(member.slot.parse::<U256>().ok()?)?;
            type_container(layout, &member.storage_type, word)
        });
    }
    let element = array_base(ty)?;
    type_container(layout, element, word % type_words(layout.types.get(element)?)?)
}

/// Returns the number of slots a value of type `ty` takes, which is at least one.
fn type_words(ty: &StorageType) -> Option<U256> {
    let bytes = ty.number_of_bytes.parse::<U256>().ok()?;
    (!bytes.is_zero()).then(|| bytes.div_ceil(U256::from(32)))
}

/// Returns the element type ID of the array type `ty`.
fn array_base(ty: &StorageType) -> Option<&str> {
    ty.other.get("base")?.as_str()
}
