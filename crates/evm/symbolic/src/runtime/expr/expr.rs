use super::{hashcons::HashConsed, *};
use evm2::interpreter::i256::{i256_div, i256_mod};
use std::sync::OnceLock;

// Boolean selector recovery is an optional expression rewrite. Bound it to one word's worth of
// unique nodes so adversarial expression trees cannot make construction unbounded.
const MAX_BITWISE_BOOL_WORD_VISITS: usize = 256;
const MAX_CONSTANT_DIFFERENCE_VISITS: usize = 256;
// Storage layout keys `keccak(..) + offset` are assumed not to alias fixed slots or other hash
// bases only while the offset stays below `2^64`, the bound Solidity's `push` enforces on
// dynamic array lengths.
pub(crate) const STORAGE_LAYOUT_OFFSET_BITS: usize = 64;

impl SymExpr {
    pub(crate) fn select_storage_write(
        self,
        cx: &mut SymCx,
        write_key: Self,
        write_value: Self,
        base: Self,
    ) -> Self {
        if write_value == base {
            return base;
        }
        let condition = self.storage_key_eq(cx, &write_key);
        match condition.as_const() {
            Some(true) => write_value,
            Some(false) => base,
            None => Self::ite(cx, condition, write_value, base),
        }
    }

    /// Like [`Self::select_storage_write`] for a slot the backend cached, but a slot that may be
    /// a mapping entry folded from a key the run did not recognize stays a possible alias, as
    /// zero-init storage needs to keep the entries `setUp` wrote. For a key built on a symbolic
    /// hash, adds to `unaliased` the condition that the key does not name the slot, which a
    /// counterexample that replays usually meets, while a raw key naming the slot is a real alias.
    pub(crate) fn select_cached_storage_slot(
        self,
        cx: &mut SymCx,
        slot: Self,
        value: Self,
        base: Self,
        unaliased: &mut Vec<SymBoolExpr>,
    ) -> Self {
        if value != base && is_unresolved_slot(cx, &slot, &self) {
            let hashed = self.contains_keccak();
            let condition = SymBoolExpr::eq(cx, self, slot);
            if hashed {
                unaliased.push(condition.clone().not(cx));
            }
            return Self::ite(cx, condition, value, base);
        }
        self.select_storage_write(cx, slot, value, base)
    }

    pub(crate) fn storage_key_eq(&self, cx: &mut SymCx, write_key: &Self) -> SymBoolExpr {
        if let (Some(read), Some(write)) = (self.as_const(), write_key.as_const()) {
            return SymBoolExpr::constant(cx, read == write);
        }
        if let (Some(read_root), Some(write_root)) =
            (self.storage_mapping_root_slot(cx), write_key.storage_mapping_root_slot(cx))
            && read_root != write_root
        {
            return SymBoolExpr::constant(cx, false);
        }
        // The hash assumption only rules out aliasing for small offsets: an offset chosen as
        // `slot - keccak(..)` reaches any slot, so large offsets keep real word equality.
        match (self.storage_layout_key(cx), write_key.storage_layout_key(cx)) {
            (Some((read_base, read_offset)), Some((write_base, write_offset))) => {
                // On one base, `base + i == base + j` iff `i == j`, so only distinct bases alias.
                if read_base == write_base {
                    return SymBoolExpr::eq(cx, read_offset, write_offset);
                }
                let large_read_offset = storage_offset_is_large(cx, &read_offset);
                let large_write_offset = storage_offset_is_large(cx, &write_offset);
                let large_offset = SymBoolExpr::or(cx, vec![large_read_offset, large_write_offset]);
                // Large offsets on two concrete hash bases are compared exactly.
                if large_offset.as_const() != Some(false)
                    && read_base.as_const().is_some()
                    && write_base.as_const().is_some()
                {
                    return SymBoolExpr::eq(cx, self.clone(), write_key.clone());
                }
                let read_base = read_base.storage_base_eq(cx, &write_base);
                let read_offset = SymBoolExpr::eq(cx, read_offset, write_offset);
                let same_layout_slot = SymBoolExpr::and(cx, vec![read_base, read_offset]);
                if large_offset.as_const() == Some(false) {
                    return same_layout_slot;
                }
                let words_eq = SymBoolExpr::eq(cx, self.clone(), write_key.clone());
                let aliased = SymBoolExpr::and(cx, vec![large_offset, words_eq]);
                SymBoolExpr::or(cx, vec![same_layout_slot, aliased])
            }
            // A constant that is not a hash base or near one is a fixed slot, which a symbolic
            // hash base only reaches through a large offset.
            (Some((base, offset)), None) | (None, Some((base, offset)))
                if base.as_const().is_none()
                    && (self.as_const().is_some() || write_key.as_const().is_some()) =>
            {
                let large_offset = storage_offset_is_large(cx, &offset);
                if large_offset.as_const() == Some(false) {
                    return SymBoolExpr::constant(cx, false);
                }
                let words_eq = SymBoolExpr::eq(cx, self.clone(), write_key.clone());
                SymBoolExpr::and(cx, vec![large_offset, words_eq])
            }
            _ => SymBoolExpr::eq(cx, self.clone(), write_key.clone()),
        }
    }

    /// Compares two storage hash bases, assuming different Keccak preimages never collide.
    fn storage_base_eq(&self, cx: &mut SymCx, other: &Self) -> SymBoolExpr {
        // Dynamic array data slots `keccak(slot)` are equal when their slots are.
        if let (Some(read), Some(write)) =
            (self.keccak_preimage(cx, 32), other.keccak_preimage(cx, 32))
        {
            let read = Self::from_bytes(cx, read[..32].iter().cloned());
            let write = Self::from_bytes(cx, write[..32].iter().cloned());
            return read.storage_base_eq(cx, &write);
        }
        let (Some(read), Some(write)) =
            (self.storage_mapping_key(cx), other.storage_mapping_key(cx))
        else {
            // Nested slots such as struct members `keccak(..) + i` or fixed mapping roots compare
            // as storage keys. Two bare hash bases, or a large constant that may be a folded entry
            // with no recorded hash base, stay a word equality.
            let is_base = |key: Option<(Self, Self)>| {
                key.is_some_and(|(_, offset)| offset.as_const() == Some(U256::ZERO))
            };
            if !(is_base(self.storage_layout_key(cx)) && is_base(other.storage_layout_key(cx)))
                && !is_unresolved_slot(cx, self, other)
                && !is_unresolved_slot(cx, other, self)
            {
                return self.storage_key_eq(cx, other);
            }
            return SymBoolExpr::eq(cx, self.clone(), other.clone());
        };

        let key_eq = storage_mapping_key_eq(cx, &read, &write);
        let slot_eq = read.slot.storage_base_eq(cx, &write.slot);
        SymBoolExpr::and(cx, vec![key_eq, slot_eq])
    }

    pub(crate) fn storage_mapping_key(&self, cx: &mut SymCx) -> Option<StorageMappingKey> {
        let bytes = self.keccak_preimage(cx, 64)?;
        let key_bytes = &bytes[..32];
        let preserve_key_bytes = (!key_bytes.iter().all(|byte| byte.as_const().is_some())
            && word_from_extracted_bytes(key_bytes).is_none())
        .then(|| key_bytes.to_vec());
        let key = Self::from_bytes(cx, key_bytes.iter().cloned());
        let slot = Self::from_bytes(cx, bytes[32..64].iter().cloned());
        Some(StorageMappingKey { key, key_bytes: preserve_key_bytes, slot })
    }

    pub(crate) fn storage_mapping_provenance_observed_with(
        &self,
        cx: &mut SymCx,
        mut observed_preimage: impl FnMut(&Self) -> Option<Arc<[Self]>>,
    ) -> Option<SymbolicMappingProvenance> {
        let mut current = self.clone();
        let mut keys = Vec::new();
        let mut visited = Vec::new();
        loop {
            if visited.contains(&current) {
                return None;
            }
            visited.push(current.clone());
            let bytes = observed_preimage(&current)?;
            if bytes.len() != 64 {
                return None;
            }
            let key = Self::from_bytes(cx, bytes[..32].iter().cloned());
            keys.push(key);
            current = Self::from_bytes(cx, bytes[32..64].iter().cloned());
            match current.kind() {
                SymExprKind::Const(root_slot) if observed_preimage(&current).is_none() => {
                    keys.reverse();
                    return Some(SymbolicMappingProvenance { root_slot: *root_slot, keys });
                }
                SymExprKind::Const(_) | SymExprKind::Keccak { .. } => {}
                _ => return None,
            }
        }
    }

    fn storage_mapping_root_slot(&self, cx: &mut SymCx) -> Option<U256> {
        let bytes = self.keccak_preimage(cx, 64)?;
        let slot = Self::from_bytes(cx, bytes[32..64].iter().cloned());
        match slot.kind() {
            SymExprKind::Const(_) if slot.keccak_preimage(cx, 64).is_some() => {
                slot.storage_mapping_root_slot(cx)
            }
            SymExprKind::Const(slot) => Some(*slot),
            SymExprKind::Keccak { .. } => slot.storage_mapping_root_slot(cx),
            _ => None,
        }
    }

    fn keccak_preimage(&self, cx: &SymCx, len: usize) -> Option<Arc<[Self]>> {
        match self.kind() {
            SymExprKind::Keccak { len: hashed, bytes, .. }
                if hashed.as_const() == Some(U256::from(len)) && bytes.len() >= len =>
            {
                Some(bytes.clone())
            }
            SymExprKind::Const(hash) => {
                cx.concrete_keccak_preimage(*hash).filter(|bytes| bytes.len() == len)
            }
            _ => None,
        }
    }

    fn storage_layout_key(&self, cx: &mut SymCx) -> Option<(Self, Self)> {
        match self.kind() {
            SymExprKind::Keccak { .. } => Some((self.clone(), Self::zero(cx))),
            // Constant folding turns `keccak(7, s) + 1` into an unrecorded constant.
            SymExprKind::Const(value) => {
                let hash = cx.concrete_keccak_base(*value, STORAGE_LAYOUT_OFFSET_BITS)?;
                Some((Self::constant(cx, hash), Self::constant(cx, *value - hash)))
            }
            SymExprKind::BinOp(SymBinOp::Add, left, right) => {
                if let Some((base, offset)) = left.storage_layout_key(cx)
                    && !right.contains_keccak()
                {
                    let offset = Self::binop(cx, SymBinOp::Add, offset, right.clone());
                    return Some((base, offset));
                }
                if let Some((base, offset)) = right.storage_layout_key(cx)
                    && !left.contains_keccak()
                {
                    let offset = Self::binop(cx, SymBinOp::Add, offset, left.clone());
                    return Some((base, offset));
                }
                None
            }
            _ => None,
        }
    }

    /// Returns the constant root slot of the mapping chain of a storage key and the chain's number
    /// of mapping levels, such as `C` and one for `keccak(id . C) + 1`.
    pub(crate) fn storage_mapping_root(&self, cx: &mut SymCx) -> Option<(U256, usize)> {
        let words = storage_mapping_slot_words(cx, self);
        Some((words.last()?.as_const()?, words.len()))
    }
}

pub(crate) struct StorageMappingKey {
    key: SymExpr,
    key_bytes: Option<Vec<SymExpr>>,
    slot: SymExpr,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SymbolicMappingProvenance {
    pub(crate) root_slot: U256,
    pub(crate) keys: Vec<SymExpr>,
}

fn storage_mapping_key_eq(
    cx: &mut SymCx,
    read: &StorageMappingKey,
    write: &StorageMappingKey,
) -> SymBoolExpr {
    if read.key_bytes.is_some() || write.key_bytes.is_some() {
        let read_owned;
        let read_bytes = if let Some(bytes) = read.key_bytes.as_deref() {
            bytes
        } else {
            read_owned = read.key.clone().into_byte_exprs(cx);
            &read_owned
        };
        let write_owned;
        let write_bytes = if let Some(bytes) = write.key_bytes.as_deref() {
            bytes
        } else {
            write_owned = write.key.clone().into_byte_exprs(cx);
            &write_owned
        };
        let byte_equalities = read_bytes
            .iter()
            .zip(write_bytes)
            .map(|(read, write)| {
                let read = read.byte_term(cx, 31).unwrap_or_else(|| read.clone().low_byte(cx));
                let write = write.byte_term(cx, 31).unwrap_or_else(|| write.clone().low_byte(cx));
                SymBoolExpr::eq(cx, read, write)
            })
            .collect();
        SymBoolExpr::and(cx, byte_equalities)
    } else {
        SymBoolExpr::eq(cx, read.key.clone(), write.key.clone())
    }
}

/// Returns the slot word of every level of the mapping chain of `key`, outermost first.
fn storage_mapping_slot_words(cx: &mut SymCx, key: &SymExpr) -> Vec<SymExpr> {
    let mut words = Vec::new();
    let Some((mut current, _)) = key.storage_layout_key(cx) else { return words };
    while let Some(bytes) = current.keccak_preimage(cx, 64) {
        let slot = SymExpr::from_bytes(cx, bytes[32..64].iter().cloned());
        words.push(slot.clone());
        let Some((base, _)) = slot.storage_layout_key(cx) else { break };
        current = base;
    }
    words
}

/// Returns whether `slot` is within `2^64` of the root of the mapping chain of `entry`, a range no
/// entry of that chain reaches.
fn is_near_chain_root(cx: &mut SymCx, slot: U256, entry: &SymExpr) -> bool {
    entry
        .storage_mapping_root(cx)
        .is_some_and(|(root, _)| slot.abs_diff(root) < U256::ONE << STORAGE_LAYOUT_OFFSET_BITS)
}

/// Returns whether `slot` is a constant that may be a folded mapping entry `keccak(..) + offset`
/// with no recorded hash base, other than near the root of the chain of `entry`. Below `2^128`
/// that needs a hash with 128 leading zero or one bits. An ERC-7201 namespace member is a fixed
/// slot: its root derives from `keccak(keccak(id) - 1)`, so a folded `keccak(key . slot)` entry
/// landing on it would require a near-collision with the namespace hash, which the hash
/// assumptions already exclude.
fn is_unresolved_slot(cx: &mut SymCx, slot: &SymExpr, entry: &SymExpr) -> bool {
    let Some(slot) = slot.as_const() else { return false };
    slot >= U256::ONE << 128
        && !cx.is_namespace_slot(slot)
        && cx.concrete_keccak_base(slot, STORAGE_LAYOUT_OFFSET_BITS).is_none()
        && !is_near_chain_root(cx, slot, entry)
}

/// Returns the condition under which a storage layout offset is too large to assume no aliasing.
fn storage_offset_is_large(cx: &mut SymCx, offset: &SymExpr) -> SymBoolExpr {
    if offset.unsigned_bits() <= STORAGE_LAYOUT_OFFSET_BITS {
        return SymBoolExpr::constant(cx, false);
    }
    SymBoolExpr::cmp_word_const(cx, SymCmpOp::Uge, offset, U256::ONE << STORAGE_LAYOUT_OFFSET_BITS)
}

fn masked_expr_matches(candidate: &SymExprKind, target: &SymExpr) -> Option<U256> {
    match candidate {
        SymExprKind::BinOp(SymBinOp::And, left, right) if left == target => right.eval(),
        SymExprKind::BinOp(SymBinOp::And, left, right) if right == target => left.eval(),
        _ => None,
    }
}

fn context_forces_masked_expr(context: &[SymBoolExpr], target: &SymExpr, mask: U256) -> bool {
    context.iter().any(|condition| match condition.kind() {
        SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right) => {
            (left == target && masked_expr_matches(right.kind(), target) == Some(mask))
                || (right == target && masked_expr_matches(left.kind(), target) == Some(mask))
        }
        SymBoolExprKind::And(values) => context_forces_masked_expr(values, target, mask),
        _ => false,
    })
}

pub(crate) fn concrete_expr_bytes(
    bytes: &[SymExpr],
    reason: &'static str,
) -> Result<Vec<u8>, SymbolicError> {
    bytes
        .iter()
        .map(|byte| match byte.as_const() {
            Some(value) => Ok(value.to::<u8>()),
            None => Err(SymbolicError::Unsupported(reason)),
        })
        .collect()
}

pub(crate) fn mask_low_bits(mask: U256) -> Option<usize> {
    let bits = mask.bit_len();
    (mask == mask_bits(U256::MAX, bits)).then_some(bits)
}

pub(crate) fn power_of_two_shift(value: U256) -> Option<usize> {
    if value <= U256::ONE || !value.is_power_of_two() {
        return None;
    }
    Some(value.bit_len() - 1)
}

pub(in crate::runtime::expr) fn low_masked_source(expr: &SymExpr, bits: usize) -> Option<&SymExpr> {
    match expr.kind() {
        // `a & low_mask => a`.
        SymExprKind::BinOp(SymBinOp::And, left, right)
            if right.as_const().and_then(mask_low_bits) == Some(bits) =>
        {
            Some(left)
        }
        _ => None,
    }
}

pub(in crate::runtime::expr) fn low_masked_source_any(expr: &SymExpr) -> Option<&SymExpr> {
    match expr.kind() {
        // `a & low_mask => a`.
        SymExprKind::BinOp(SymBinOp::And, left, right)
            if right.as_const().and_then(mask_low_bits).is_some() =>
        {
            Some(left)
        }
        _ => None,
    }
}

/// Returns `(a, d)` for the rounded product `(a / d) * d` in either operand order.
pub(crate) fn rounded_product_operands<'a>(
    left: &'a SymExpr,
    right: &'a SymExpr,
) -> Option<(&'a SymExpr, &'a SymExpr)> {
    [(left, right), (right, left)].into_iter().find_map(|(quotient, factor)| {
        let (dividend, divisor) = quotient.udiv_operands()?;
        (divisor == factor).then_some((dividend, divisor))
    })
}

/// Returns `a` for the Euclidean sum `(a / d) * d + a % d` in either operand order.
pub(in crate::runtime) fn euclidean_sum_dividend<'a>(
    left: &'a SymExpr,
    right: &'a SymExpr,
) -> Option<&'a SymExpr> {
    [(left, right), (right, left)].into_iter().find_map(|(product, remainder)| {
        let SymExprKind::BinOp(SymBinOp::URem, dividend, divisor) = remainder.kind() else {
            return None;
        };
        let SymExprKind::BinOp(SymBinOp::Mul, left, right) = product.kind() else { return None };
        (rounded_product_operands(left, right) == Some((dividend, divisor))).then_some(dividend)
    })
}

/// Returns `a` for the sum `(a - b) + b` in either operand order.
///
/// Word addition and subtraction wrap modulo 2^256, so the terms cancel for every operand.
fn cancelled_difference_minuend<'a>(left: &'a SymExpr, right: &'a SymExpr) -> Option<&'a SymExpr> {
    [(left, right), (right, left)].into_iter().find_map(|(difference, term)| {
        match difference.kind() {
            SymExprKind::BinOp(SymBinOp::Sub, minuend, subtrahend) if subtrahend == term => {
                Some(minuend)
            }
            _ => None,
        }
    })
}

fn word_from_extracted_bytes(bytes: &[SymExpr]) -> Option<SymExpr> {
    if bytes.len() < 32 {
        return None;
    }

    let source = bytes
        .iter()
        .take(32)
        .enumerate()
        .find_map(|(idx, byte)| byte.extracted_byte_source(idx))?;

    for (idx, byte) in bytes.iter().take(32).enumerate() {
        if let Some(byte_source) = byte.extracted_byte_source(idx) {
            if byte_source != source {
                return None;
            }
            continue;
        }

        let byte = byte.as_const()?;
        if source.known_byte(idx) != Some(byte.to::<u8>()) {
            return None;
        }
    }
    Some(source)
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct SymExpr {
    pub(in crate::runtime::expr) kind: HashConsed<SymExprKind, SymExprMemo>,
}

impl fmt::Debug for SymExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.kind().fmt(f)
    }
}

/// Facts computed once per expression node, which walks over shared subexpressions would
/// otherwise repeat.
#[derive(Default)]
pub(in crate::runtime) struct SymExprMemo {
    /// The bytes of the word and a mask of the ones that are known.
    known_bytes: OnceLock<([u8; 32], u32)>,
    /// The result of [`SymExpr::unsigned_bits`].
    unsigned_bits: OnceLock<u16>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(in crate::runtime) enum SymExprKind {
    Const(U256),
    Var(Symbol),
    GasLeft(Symbol),
    Keccak { name: Symbol, len: SymExpr, bytes: Arc<[SymExpr]> },
    Hash { name: Symbol, algorithm: &'static str, bytes: Arc<[SymExpr]> },
    Not(SymExpr),
    BinOp(SymBinOp, SymExpr, SymExpr),
    TernOp(SymTernOp, SymExpr, SymExpr, SymExpr),
    Ite(SymBoolExpr, SymExpr, SymExpr),
}

/// Formats an expression as a tree.
///
/// A hash node prints only its name, because the name is a digest of the preimage. Printing the
/// preimage again would repeat every nested preimage, so a chain of hashes over the previous hash
/// would grow exponentially.
impl fmt::Debug for SymExprKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Const(value) => f.debug_tuple("Const").field(value).finish(),
            Self::Var(symbol) => f.debug_tuple("Var").field(symbol).finish(),
            Self::GasLeft(symbol) => f.debug_tuple("GasLeft").field(symbol).finish(),
            Self::Keccak { name, len, .. } => f
                .debug_struct("Keccak")
                .field("name", name)
                .field("len", len)
                .finish_non_exhaustive(),
            Self::Hash { name, algorithm, .. } => f
                .debug_struct("Hash")
                .field("name", name)
                .field("algorithm", algorithm)
                .finish_non_exhaustive(),
            Self::Not(expr) => f.debug_tuple("Not").field(expr).finish(),
            Self::BinOp(op, left, right) => {
                f.debug_tuple("BinOp").field(op).field(left).field(right).finish()
            }
            Self::TernOp(op, first, second, third) => {
                f.debug_tuple("TernOp").field(op).field(first).field(second).field(third).finish()
            }
            Self::Ite(condition, then, otherwise) => {
                f.debug_tuple("Ite").field(condition).field(then).field(otherwise).finish()
            }
        }
    }
}

impl SymExprKind {
    pub(in crate::runtime) const fn get_var(&self) -> Option<Symbol> {
        match self {
            Self::Var(symbol)
            | Self::GasLeft(symbol)
            | Self::Keccak { name: symbol, .. }
            | Self::Hash { name: symbol, .. } => Some(*symbol),
            _ => None,
        }
    }

    pub(in crate::runtime) const fn get_eval_var(&self) -> Option<Symbol> {
        match self {
            Self::Var(symbol) | Self::GasLeft(symbol) | Self::Hash { name: symbol, .. } => {
                Some(*symbol)
            }
            _ => None,
        }
    }
}

impl SymExpr {
    pub(in crate::runtime) fn kind(&self) -> &SymExprKind {
        self.kind.value()
    }

    pub(in crate::runtime) fn from_kind(cx: &mut SymCx, kind: SymExprKind) -> Self {
        cx.mk_expr_kind(kind)
    }

    pub(crate) fn zero(cx: &mut SymCx) -> Self {
        Self::constant(cx, U256::ZERO)
    }

    pub(crate) fn one(cx: &mut SymCx) -> Self {
        Self::constant(cx, U256::ONE)
    }

    pub(crate) fn constant(cx: &mut SymCx, value: U256) -> Self {
        if value.is_zero() {
            return cx.cached_zero();
        }
        if value == U256::ONE {
            return cx.cached_one();
        }
        Self::from_kind(cx, SymExprKind::Const(value))
    }

    pub(crate) fn var(cx: &mut SymCx, name: &str) -> Self {
        let symbol = cx.intern(name);
        Self::get_var(cx, symbol)
    }

    pub(crate) fn get_var(cx: &mut SymCx, symbol: Symbol) -> Self {
        Self::from_kind(cx, SymExprKind::Var(symbol))
    }

    pub(crate) fn gas_left(cx: &mut SymCx, id: usize) -> Self {
        let symbol = cx.intern(&format!("gasleft_{id}"));
        Self::from_kind(cx, SymExprKind::GasLeft(symbol))
    }

    pub(crate) fn not(cx: &mut SymCx, value: Self) -> Self {
        match value.kind() {
            SymExprKind::Const(value) => Self::constant(cx, !*value),
            SymExprKind::Not(value) => value.clone(),
            _ => Self::from_kind(cx, SymExprKind::Not(value)),
        }
    }

    pub(crate) fn binop(cx: &mut SymCx, binop: SymBinOp, left: Self, right: Self) -> Self {
        match binop {
            SymBinOp::Add => match (left.kind(), right.kind()) {
                (SymExprKind::Const(left_value), SymExprKind::Const(right_value)) => {
                    // `const + const => const`.
                    Self::constant(cx, binop.eval(*left_value, *right_value))
                }
                // `0 + a => a`.
                (SymExprKind::Const(value), _) if value.is_zero() => right,
                // `a + 0 => a`.
                (_, SymExprKind::Const(value)) if value.is_zero() => left,
                // `bool_word(c) + MAX => ite(c, 0, MAX)`.
                (SymExprKind::Const(value), _) | (_, SymExprKind::Const(value))
                    if *value == U256::MAX
                        && let Some(condition) = if left.as_const() == Some(U256::MAX) {
                            right.bitwise_bool_word_condition(cx)
                        } else {
                            left.bitwise_bool_word_condition(cx)
                        } =>
                {
                    let zero = Self::zero(cx);
                    let max = Self::constant(cx, U256::MAX);
                    Self::ite(cx, condition, zero, max)
                }
                // `one_bit_word(c) + k => ite(c, k + 1, k)`.
                (SymExprKind::Const(value), _)
                    if let Some(condition) = right.bitwise_bool_word_condition(cx) =>
                {
                    let incremented = Self::constant(cx, value.wrapping_add(U256::ONE));
                    let value = Self::constant(cx, *value);
                    Self::ite(cx, condition, incremented, value)
                }
                (_, SymExprKind::Const(value))
                    if let Some(condition) = left.bitwise_bool_word_condition(cx) =>
                {
                    let incremented = Self::constant(cx, value.wrapping_add(U256::ONE));
                    let value = Self::constant(cx, *value);
                    Self::ite(cx, condition, incremented, value)
                }
                _ => {
                    let (left, right) = Self::ordered_commutative_operands(left, right);
                    if let Some(value) = Self::add_with_const_ite(cx, &left, &right) {
                        value
                    } else if let Some(value) = Self::add_with_const_ite(cx, &right, &left) {
                        value
                    } else if let Some(dividend) = euclidean_sum_dividend(&left, &right) {
                        // `(a / d) * d + a % d => a`.
                        dividend.clone()
                    } else if let Some(minuend) = cancelled_difference_minuend(&left, &right) {
                        // `(a - b) + b => a`.
                        minuend.clone()
                    } else {
                        Self::from_kind(cx, SymExprKind::BinOp(binop, left, right))
                    }
                }
            },
            SymBinOp::Sub => match (left.kind(), right.kind()) {
                (SymExprKind::Const(left_value), SymExprKind::Const(right_value)) => {
                    // `const - const => const`.
                    Self::constant(cx, binop.eval(*left_value, *right_value))
                }
                // `a - 0 => a`.
                (_, SymExprKind::Const(value)) if value.is_zero() => left,
                // `a - a => 0`.
                _ if left == right => Self::zero(cx),
                // `(a + b) - a => b` and `(a + b) - b => a`.
                (SymExprKind::BinOp(SymBinOp::Add, augend, addend), _) if *augend == right => {
                    addend.clone()
                }
                (SymExprKind::BinOp(SymBinOp::Add, augend, addend), _) if *addend == right => {
                    augend.clone()
                }
                // `a - (a - b) => b`.
                (_, SymExprKind::BinOp(SymBinOp::Sub, minuend, subtrahend)) if *minuend == left => {
                    subtrahend.clone()
                }
                // `a - (a / d) * d => a % d`, the inverse of the rule below. Both sides are `a`
                // under SMT `bvudiv` and `bvurem` for a zero `d`, and a bare division only appears
                // once `d != 0` is known, so concrete evaluation never sees a zero divisor.
                (_, SymExprKind::BinOp(SymBinOp::Mul, x, y))
                    if let Some((dividend, divisor)) = rounded_product_operands(x, y)
                        && *dividend == left =>
                {
                    Self::binop(cx, SymBinOp::URem, left, divisor.clone())
                }
                // `a - a % d => (a / d) * d`.
                (_, SymExprKind::BinOp(SymBinOp::URem, dividend, divisor)) if *dividend == left => {
                    let quotient = Self::binop(cx, SymBinOp::UDiv, left, divisor.clone());
                    Self::binop(cx, SymBinOp::Mul, quotient, divisor.clone())
                }
                // `bool_word(c) - 1 => ite(c, 0, MAX)`.
                (_, SymExprKind::Const(value))
                    if *value == U256::ONE
                        && let Some(condition) = left.bitwise_bool_word_condition(cx) =>
                {
                    let zero = Self::zero(cx);
                    let max = Self::constant(cx, U256::MAX);
                    Self::ite(cx, condition, zero, max)
                }
                // `k - bool_word(c) => ite(c, k - 1, k)`.
                (SymExprKind::Const(value), _)
                    if let Some(condition) = right.bitwise_bool_word_condition(cx) =>
                {
                    let decremented = Self::constant(cx, value.wrapping_sub(U256::ONE));
                    let value = Self::constant(cx, *value);
                    Self::ite(cx, condition, decremented, value)
                }
                _ => Self::from_kind(cx, SymExprKind::BinOp(binop, left, right)),
            },
            SymBinOp::Mul => match (left.kind(), right.kind()) {
                (SymExprKind::Const(left_value), SymExprKind::Const(right_value)) => {
                    // `const * const => const`.
                    Self::constant(cx, binop.eval(*left_value, *right_value))
                }
                // `0 * a => 0`.
                (SymExprKind::Const(value), _) | (_, SymExprKind::Const(value))
                    if value.is_zero() =>
                {
                    Self::zero(cx)
                }
                // `1 * a => a`.
                (SymExprKind::Const(value), _) if *value == U256::ONE => right,
                // `a * 1 => a`.
                (_, SymExprKind::Const(value)) if *value == U256::ONE => left,
                _ => {
                    let (left, right) = Self::ordered_commutative_operands(left, right);
                    if let Some(condition) = left.direct_bool_word_condition(cx) {
                        // `bool_word(c) * a => ite(c, a, 0)`.
                        let zero = Self::zero(cx);
                        Self::ite(cx, condition, right, zero)
                    } else if let Some(condition) = right.direct_bool_word_condition(cx) {
                        // `a * bool_word(c) => ite(c, a, 0)`.
                        let zero = Self::zero(cx);
                        Self::ite(cx, condition, left, zero)
                    } else if let Some(shift) = right.as_const().and_then(power_of_two_shift) {
                        // `a * 2**n => a << n`.
                        let shift = Self::constant(cx, U256::from(shift));
                        Self::binop(cx, SymBinOp::Shl, left, shift)
                    } else {
                        Self::from_kind(cx, SymExprKind::BinOp(binop, left, right))
                    }
                }
            },
            SymBinOp::UDiv | SymBinOp::SDiv => match (left.kind(), right.kind()) {
                (SymExprKind::Const(left_value), SymExprKind::Const(right_value)) => {
                    // `const / const => const`.
                    Self::constant(cx, binop.eval(*left_value, *right_value))
                }
                // `0 / a => 0`.
                (SymExprKind::Const(value), _) if value.is_zero() => Self::zero(cx),
                // `a / 0 => 0`.
                (_, SymExprKind::Const(value)) if value.is_zero() => Self::zero(cx),
                // `a / 1 => a`.
                (_, SymExprKind::Const(value)) if *value == U256::ONE => left,
                // `(a - (a & (2**n - 1))) u/ 2**n => a >> n`.
                (
                    SymExprKind::BinOp(SymBinOp::Sub, value, low_bits),
                    SymExprKind::Const(divisor),
                ) if binop == SymBinOp::UDiv
                    && let Some(shift) = power_of_two_shift(*divisor)
                    && low_masked_source(low_bits, shift) == Some(value) =>
                {
                    let shift = Self::constant(cx, U256::from(shift));
                    Self::binop(cx, SymBinOp::Shr, value.clone(), shift)
                }
                // `a u/ 2**n => a >> n`.
                (_, SymExprKind::Const(divisor))
                    if binop == SymBinOp::UDiv
                        && let Some(shift) = power_of_two_shift(*divisor) =>
                {
                    let shift = Self::constant(cx, U256::from(shift));
                    Self::binop(cx, SymBinOp::Shr, left, shift)
                }
                _ => Self::from_kind(cx, SymExprKind::BinOp(binop, left, right)),
            },
            SymBinOp::URem | SymBinOp::SRem => match (left.kind(), right.kind()) {
                (SymExprKind::Const(left_value), SymExprKind::Const(right_value)) => {
                    // `const % const => const`.
                    Self::constant(cx, binop.eval(*left_value, *right_value))
                }
                // `0 % a => 0`.
                (SymExprKind::Const(value), _) if value.is_zero() => Self::zero(cx),
                // `a % 0 => 0`.
                (_, SymExprKind::Const(value)) if value.is_zero() => Self::zero(cx),
                // `a % 1 => 0`.
                (_, SymExprKind::Const(value)) if *value == U256::ONE => Self::zero(cx),
                // `a u% 2**n => a & (2**n - 1)`.
                (_, SymExprKind::Const(divisor))
                    if binop == SymBinOp::URem
                        && let Some(bits) = power_of_two_shift(*divisor) =>
                {
                    Self::and_const(cx, left, mask_bits(U256::MAX, bits))
                }
                _ => Self::from_kind(cx, SymExprKind::BinOp(binop, left, right)),
            },
            SymBinOp::And => match (left.kind(), right.kind()) {
                (SymExprKind::Const(left_value), SymExprKind::Const(right_value)) => {
                    // `const & const => const`.
                    Self::constant(cx, binop.eval(*left_value, *right_value))
                }
                // `0 & a => 0`.
                (SymExprKind::Const(value), _) | (_, SymExprKind::Const(value))
                    if value.is_zero() =>
                {
                    Self::zero(cx)
                }
                // `MAX & a => a`.
                (SymExprKind::Const(value), _) if *value == U256::MAX => right,
                // `a & MAX => a`.
                (_, SymExprKind::Const(value)) if *value == U256::MAX => left,
                // `a & a => a`.
                _ if left == right => left,
                (SymExprKind::Const(mask), _) => Self::and_const(cx, right, *mask),
                (_, SymExprKind::Const(mask)) => Self::and_const(cx, left, *mask),
                _ => Self::commutative_binop(cx, binop, left, right),
            },
            SymBinOp::Or => match (left.kind(), right.kind()) {
                (SymExprKind::Const(left_value), SymExprKind::Const(right_value)) => {
                    // `const | const => const`.
                    Self::constant(cx, binop.eval(*left_value, *right_value))
                }
                // `0 | a => a`.
                (SymExprKind::Const(value), _) if value.is_zero() => right,
                // `a | 0 => a`.
                (_, SymExprKind::Const(value)) if value.is_zero() => left,
                // `a | a => a`.
                _ if left == right => left,
                _ if let Some(value) = Self::or_with_absorbing_ite(cx, &left, right.clone()) => {
                    value
                }
                _ if let Some(value) = Self::or_with_absorbing_ite(cx, &right, left.clone()) => {
                    value
                }
                _ => Self::or(cx, left, right),
            },
            SymBinOp::Xor => match (left.kind(), right.kind()) {
                (SymExprKind::Const(left_value), SymExprKind::Const(right_value)) => {
                    // `const ^ const => const`.
                    Self::constant(cx, binop.eval(*left_value, *right_value))
                }
                // `0 ^ a => a`.
                (SymExprKind::Const(value), _) if value.is_zero() => right,
                // `a ^ 0 => a`.
                (_, SymExprKind::Const(value)) if value.is_zero() => left,
                // `a ^ a => 0`.
                _ if left == right => Self::zero(cx),
                _ => {
                    let (left, right) = Self::ordered_commutative_operands(left, right);
                    // `a ^ (a ^ b) => b`.
                    if let Some(value) = Self::xor_with_shared_operand(&left, &right)
                        .or_else(|| Self::xor_with_shared_operand(&right, &left))
                    {
                        value
                    // `a ^ ((a ^ b) * bool_word(c)) => ite(c, b, a)`.
                    } else if let Some(value) = Self::xor_with_bool_select(cx, &left, &right) {
                        value
                    } else if let Some(value) = Self::xor_with_bool_select(cx, &right, &left) {
                        value
                    // `a ^ ite(c, b, 0) => ite(c, a ^ b, a)`.
                    } else if let Some(value) = Self::xor_with_zero_ite(cx, &left, &right) {
                        value
                    } else if let Some(value) = Self::xor_with_zero_ite(cx, &right, &left) {
                        value
                    } else {
                        Self::from_kind(cx, SymExprKind::BinOp(binop, left, right))
                    }
                }
            },
            SymBinOp::Shl => match (left.kind(), right.kind()) {
                (SymExprKind::Const(left_value), SymExprKind::Const(right_value)) => {
                    // `const << const => const`.
                    Self::constant(cx, binop.eval(*left_value, *right_value))
                }
                // `a << 0 => a`.
                (_, SymExprKind::Const(value)) if value.is_zero() => left,
                // `0 << a => 0`.
                (SymExprKind::Const(value), _) if value.is_zero() => Self::zero(cx),
                // `a << 256 => 0`.
                (_, SymExprKind::Const(value)) if *value >= U256::from(256) => Self::zero(cx),
                _ => Self::from_kind(cx, SymExprKind::BinOp(binop, left, right)),
            },
            SymBinOp::Shr => match (left.kind(), right.kind()) {
                (SymExprKind::Const(left_value), SymExprKind::Const(right_value)) => {
                    // `const >> const => const`.
                    Self::constant(cx, binop.eval(*left_value, *right_value))
                }
                // `a >> 0 => a`.
                (_, SymExprKind::Const(value)) if value.is_zero() => left,
                // `0 >> a => 0`.
                (SymExprKind::Const(value), _) if value.is_zero() => Self::zero(cx),
                (_, SymExprKind::Const(value)) => Self::shr_const(cx, left, *value),
                _ => Self::from_kind(cx, SymExprKind::BinOp(binop, left, right)),
            },
            SymBinOp::Sar => match (left.kind(), right.kind()) {
                (SymExprKind::Const(left_value), SymExprKind::Const(right_value)) => {
                    // `const >>s const => const`.
                    Self::constant(cx, binop.eval(*left_value, *right_value))
                }
                // `a >>s 0 => a`.
                (_, SymExprKind::Const(value)) if value.is_zero() => left,
                _ => Self::from_kind(cx, SymExprKind::BinOp(binop, left, right)),
            },
            SymBinOp::MulHigh => match (left.kind(), right.kind()) {
                (SymExprKind::Const(left_value), SymExprKind::Const(right_value)) => {
                    // `mul_high(const, const) => const`.
                    Self::constant(cx, binop.eval(*left_value, *right_value))
                }
                // `mul_high(a, 0 | 1) => 0`.
                (SymExprKind::Const(value), _) | (_, SymExprKind::Const(value))
                    if *value <= U256::ONE =>
                {
                    Self::zero(cx)
                }
                _ => Self::commutative_binop(cx, binop, left, right),
            },
        }
    }

    /// Folds the constant operand of a word into the constant operand of its operand, so a word
    /// that a loop steps by a constant stays one operation deep: `(a ± c1) ± c2` becomes
    /// `a ± c`, and `(a u/ c1) u/ c2` becomes `a u/ (c1 * c2)`, or `0` when the product exceeds
    /// every word. Divisions fold only by nonzero divisors and keep a product dividend, whose
    /// mul-div shape other rewrites match. Only the outermost operation folds, so a word whose
    /// operands were folded the same way is fully folded.
    pub(crate) fn fold_constant_operands(self, cx: &mut SymCx) -> Self {
        let SymExprKind::BinOp(outer, inner, outer_operand) = self.kind() else { return self };
        let (outer, inner) = (*outer, inner.clone());
        let Some(outer_operand) = outer_operand.as_const() else { return self };
        let SymExprKind::BinOp(inner_op, value, inner_operand) = inner.kind() else { return self };
        let Some(inner_operand) = inner_operand.as_const() else { return self };
        match (*inner_op, outer) {
            (SymBinOp::Add | SymBinOp::Sub, SymBinOp::Add | SymBinOp::Sub) => {
                let offset = |op, operand: U256| {
                    if op == SymBinOp::Add { operand } else { operand.wrapping_neg() }
                };
                let offset =
                    offset(*inner_op, inner_operand).wrapping_add(offset(outer, outer_operand));
                // Keep the smaller constant, `a - 1` rather than `a + (2**256 - 1)`.
                let (op, operand) = if offset.wrapping_neg() < offset {
                    (SymBinOp::Sub, offset.wrapping_neg())
                } else {
                    (SymBinOp::Add, offset)
                };
                let operand = Self::constant(cx, operand);
                Self::binop(cx, op, value.clone(), operand)
            }
            (SymBinOp::UDiv, SymBinOp::UDiv)
                if !inner_operand.is_zero()
                    && !outer_operand.is_zero()
                    && !matches!(value.kind(), SymExprKind::BinOp(SymBinOp::Mul, ..)) =>
            {
                match inner_operand.checked_mul(outer_operand) {
                    Some(divisor) => {
                        let divisor = Self::constant(cx, divisor);
                        Self::binop(cx, SymBinOp::UDiv, value.clone(), divisor)
                    }
                    None => Self::zero(cx),
                }
            }
            _ => self,
        }
    }

    pub(crate) fn ternop(
        cx: &mut SymCx,
        ternop: SymTernOp,
        left: Self,
        right: Self,
        modulus: Self,
    ) -> Self {
        if ternop == SymTernOp::MulDiv {
            return Self::mul_div(cx, left, right, modulus);
        }
        match (left.kind(), right.kind(), modulus.kind()) {
            (_, _, SymExprKind::Const(modulus)) if modulus.is_zero() || *modulus == U256::ONE => {
                // `addmod/mulmod(a, b, 0) => 0`.
                Self::zero(cx)
            }
            // `mulmod(a, m, m) => 0`, also for `m == 0`.
            _ if ternop == SymTernOp::MulMod && (left == modulus || right == modulus) => {
                Self::zero(cx)
            }
            (SymExprKind::Const(left), SymExprKind::Const(right), SymExprKind::Const(modulus)) => {
                // `addmod/mulmod(const, const, const) => const`.
                Self::constant(cx, ternop.eval(*left, *right, *modulus))
            }
            // `addmod/mulmod(a, b, 2**n) => op(a, b) & (2**n - 1)`.
            (_, _, SymExprKind::Const(modulus))
                if let Some(bits) = power_of_two_shift(*modulus) =>
            {
                let binop = match ternop {
                    SymTernOp::AddMod => SymBinOp::Add,
                    SymTernOp::MulMod => SymBinOp::Mul,
                    SymTernOp::MulDiv => unreachable!("mul_div is built before modular rewrites"),
                };
                let value = Self::binop(cx, binop, left, right);
                Self::and_const(cx, value, mask_bits(U256::MAX, bits))
            }
            _ => {
                // `addmod/mulmod(a, b, m) => addmod/mulmod(ordered(a, b), m)`.
                let (left, right) = Self::ordered_commutative_operands(left, right);
                Self::from_kind(cx, SymExprKind::TernOp(ternop, left, right, modulus))
            }
        }
    }

    fn mul_div(cx: &mut SymCx, left: Self, right: Self, denominator: Self) -> Self {
        match (left.kind(), right.kind(), denominator.kind()) {
            (
                SymExprKind::Const(left),
                SymExprKind::Const(right),
                SymExprKind::Const(denominator),
            ) => {
                // `mul_div(const, const, const) => const`.
                Self::constant(cx, SymTernOp::MulDiv.eval(*left, *right, *denominator))
            }
            // `mul_div(0, b, d) => 0`, `mul_div(a, 0, d) => 0`, `mul_div(a, b, 0) => 0`.
            (SymExprKind::Const(value), _, _)
            | (_, SymExprKind::Const(value), _)
            | (_, _, SymExprKind::Const(value))
                if value.is_zero() =>
            {
                Self::zero(cx)
            }
            // `mul_div(a, d, d) => ite(d == 0, 0, a)`.
            _ if left == denominator || right == denominator => {
                let other = if left == denominator { right } else { left };
                let zero = Self::zero(cx);
                let condition = SymBoolExpr::eq(cx, denominator, zero.clone());
                Self::ite(cx, condition, zero, other)
            }
            _ => {
                let (left, right) = Self::ordered_commutative_operands(left, right);
                Self::from_kind(
                    cx,
                    SymExprKind::TernOp(SymTernOp::MulDiv, left, right, denominator),
                )
            }
        }
    }

    pub(crate) fn ite(
        cx: &mut SymCx,
        condition: SymBoolExpr,
        then_expr: Self,
        else_expr: Self,
    ) -> Self {
        match condition.as_const() {
            // `ite(true, a, b) => a`.
            Some(true) => then_expr,
            // `ite(false, a, b) => b`.
            Some(false) => else_expr,
            // `ite(c, a, a) => a`.
            None if then_expr == else_expr => then_expr,
            // `ite(a == 0, 0, a / a) => a != 0`.
            None if then_expr.as_const().is_some_and(|value| value.is_zero())
                && Self::self_div_expr_matches_zero_check(&condition, &else_expr) =>
            {
                let condition = condition.not(cx);
                Self::bool_word(cx, condition)
            }
            // `ite(c, 1, bool_word(c)) => bool_word(c)`.
            None if then_expr.as_const() == Some(U256::ONE)
                && else_expr.bool_word_condition().as_ref() == Some(&condition) =>
            {
                else_expr
            }
            // `ite(c, bool_word(c), 0) => bool_word(c)`.
            None if else_expr.as_const().is_some_and(|value| value.is_zero())
                && then_expr.bool_word_condition().as_ref() == Some(&condition) =>
            {
                then_expr
            }
            None => Self::from_kind(cx, SymExprKind::Ite(condition, then_expr, else_expr)),
        }
    }

    pub(crate) fn bool_word(cx: &mut SymCx, value: SymBoolExpr) -> Self {
        let one = Self::one(cx);
        let zero = Self::zero(cx);
        Self::ite(cx, value, one, zero)
    }

    fn self_div_expr_matches_zero_check(cond: &SymBoolExpr, expr: &Self) -> bool {
        let Some(zero_operand) = cond.zero_check_operand() else { return false };
        let Some((numerator, denominator)) = expr.udiv_operands() else { return false };
        numerator == zero_operand && denominator == zero_operand
    }

    pub(crate) fn keccak_symbol(cx: &mut SymCx, name: Symbol, len: Self, bytes: Vec<Self>) -> Self {
        Self::from_kind(cx, SymExprKind::Keccak { name, len, bytes: bytes.into() })
    }

    pub(crate) fn hash_symbol(
        cx: &mut SymCx,
        name: Symbol,
        algorithm: &'static str,
        bytes: Vec<Self>,
    ) -> Self {
        Self::from_kind(cx, SymExprKind::Hash { name, algorithm, bytes: bytes.into() })
    }

    fn or(cx: &mut SymCx, left: Self, right: Self) -> Self {
        if let Some(rebuilt) = Self::rebuild_from_or_terms(&left, &right) {
            // `byte_parts(a) | byte_parts(a) => a`.
            return rebuilt;
        }
        for (shifted, value) in [(&left, &right), (&right, &left)] {
            // `((a >> k) << k) | a => a`, since the shifted term only keeps bits of `a`.
            if let SymExprKind::BinOp(SymBinOp::Shl, high, shift) = shifted.kind()
                && let SymExprKind::BinOp(SymBinOp::Shr, source, source_shift) = high.kind()
                && shift == source_shift
                && source == value
            {
                return value.clone();
            }
        }
        Self::commutative_binop(cx, SymBinOp::Or, left, right)
    }

    fn or_with_absorbing_ite(cx: &mut SymCx, conditional: &Self, other: Self) -> Option<Self> {
        let SymExprKind::Ite(condition, then_expr, else_expr) = conditional.kind() else {
            return None;
        };
        if then_expr.as_const().is_some_and(|value| value.is_zero())
            && else_expr.as_const() == Some(U256::MAX)
        {
            return Some(Self::ite(cx, condition.clone(), other, else_expr.clone()));
        }
        if then_expr.as_const() == Some(U256::MAX)
            && else_expr.as_const().is_some_and(|value| value.is_zero())
        {
            return Some(Self::ite(cx, condition.clone(), then_expr.clone(), other));
        }
        None
    }

    fn add_with_const_ite(cx: &mut SymCx, other: &Self, conditional: &Self) -> Option<Self> {
        if other.as_const().is_some() {
            return None;
        }
        let SymExprKind::Ite(condition, then_expr, else_expr) = conditional.kind() else {
            return None;
        };
        if then_expr.as_const().is_none() || else_expr.as_const().is_none() {
            return None;
        }
        if !Self::duplicating_branchless_rewrite_fits(other, conditional) {
            return None;
        }
        let then_expr = Self::binop(cx, SymBinOp::Add, other.clone(), then_expr.clone());
        let else_expr = Self::binop(cx, SymBinOp::Add, other.clone(), else_expr.clone());
        Some(Self::ite(cx, condition.clone(), then_expr, else_expr))
    }

    fn xor_with_bool_select(cx: &mut SymCx, base: &Self, selector: &Self) -> Option<Self> {
        let SymExprKind::BinOp(SymBinOp::Mul, left, right) = selector.kind() else { return None };
        let (condition_word, selected) = match left.kind() {
            SymExprKind::BinOp(SymBinOp::Xor, delta_left, delta_right) if delta_left == base => {
                (right, delta_right.clone())
            }
            SymExprKind::BinOp(SymBinOp::Xor, delta_left, delta_right) if delta_right == base => {
                (right, delta_left.clone())
            }
            _ => match right.kind() {
                SymExprKind::BinOp(SymBinOp::Xor, delta_left, delta_right)
                    if delta_left == base =>
                {
                    (left, delta_right.clone())
                }
                SymExprKind::BinOp(SymBinOp::Xor, delta_left, delta_right)
                    if delta_right == base =>
                {
                    (left, delta_left.clone())
                }
                _ => return None,
            },
        };
        let condition = condition_word.bitwise_bool_word_condition(cx)?;
        Some(Self::ite(cx, condition, selected, base.clone()))
    }

    fn xor_with_shared_operand(base: &Self, nested: &Self) -> Option<Self> {
        let SymExprKind::BinOp(SymBinOp::Xor, left, right) = nested.kind() else { return None };
        if left == base {
            Some(right.clone())
        } else if right == base {
            Some(left.clone())
        } else {
            None
        }
    }

    fn xor_with_zero_ite(cx: &mut SymCx, base: &Self, conditional: &Self) -> Option<Self> {
        let SymExprKind::Ite(condition, then_expr, else_expr) = conditional.kind() else {
            return None;
        };
        if then_expr.as_const().is_some_and(|value| value.is_zero()) {
            if !Self::duplicating_branchless_rewrite_fits(base, conditional) {
                return None;
            }
            let selected = Self::binop(cx, SymBinOp::Xor, base.clone(), else_expr.clone());
            return Some(Self::ite(cx, condition.clone(), base.clone(), selected));
        }
        if else_expr.as_const().is_some_and(|value| value.is_zero()) {
            if !Self::duplicating_branchless_rewrite_fits(base, conditional) {
                return None;
            }
            let selected = Self::binop(cx, SymBinOp::Xor, base.clone(), then_expr.clone());
            return Some(Self::ite(cx, condition.clone(), selected, base.clone()));
        }
        None
    }

    /// Folds a branchless select `a ^ ite(c, a ^ b, 0)` to `ite(c, b, a)` when `arm` is `a` or `b`.
    ///
    /// [`Self::xor_with_zero_ite`] leaves the select in XOR form when its operands exceed the
    /// rewrite budget, which keeps a mask shared with other XORs visible to XOR cancellation. An
    /// order comparison with one of the arms is decided by the ITE form instead, so the fold is
    /// deferred to that comparison. The ITE is smaller than its input and needs no budget.
    pub(in crate::runtime::expr) fn branchless_select_with_arm(
        &self,
        cx: &mut SymCx,
        arm: &Self,
    ) -> Option<Self> {
        let SymExprKind::BinOp(SymBinOp::Xor, left, right) = self.kind() else { return None };
        [(left, right), (right, left)].into_iter().find_map(|(base, conditional)| {
            let SymExprKind::Ite(condition, then_expr, else_expr) = conditional.kind() else {
                return None;
            };
            let (then_expr, else_expr) =
                if then_expr.as_const().is_some_and(|value| value.is_zero()) {
                    (base.clone(), Self::xor_with_shared_operand(base, else_expr)?)
                } else if else_expr.as_const().is_some_and(|value| value.is_zero()) {
                    (Self::xor_with_shared_operand(base, then_expr)?, base.clone())
                } else {
                    return None;
                };
            (then_expr == *arm || else_expr == *arm)
                .then(|| Self::ite(cx, condition.clone(), then_expr, else_expr))
        })
    }

    /// Checks the occurrence cost of a rewrite that places one operand in both ITE arms.
    ///
    /// Hash-consing keeps the stored DAG compact, but the rewrite still places a shared operand in
    /// both arms for downstream consumers. Count that unfolded result before constructing it so a
    /// linear series of branchless operations cannot become exponential.
    fn duplicating_branchless_rewrite_fits(operand: &Self, conditional: &Self) -> bool {
        let mut counter = UnfoldedNodeCounter::new();
        let Some(operand_nodes) = counter.expr_nodes(operand) else {
            return false;
        };
        let Some(conditional_nodes) = counter.expr_nodes(conditional) else {
            return false;
        };

        operand_nodes
            .checked_mul(2)
            .and_then(|duplicated| conditional_nodes.checked_add(duplicated))
            // The rewritten ITE adds at most two operation wrappers around the original arms.
            .and_then(|nodes| nodes.checked_add(2))
            .is_some_and(|nodes| nodes <= MAX_BRANCHLESS_REWRITE_UNFOLDED_NODES)
    }

    /// Returns whether this word, unfolded as a tree, stays within the size a branchless rewrite
    /// may produce, so passes that walk it occurrence by occurrence stay bounded.
    pub(crate) fn fits_unfolded_rewrite_size(&self) -> bool {
        UnfoldedNodeCounter::new().expr_nodes(self).is_some()
    }

    fn commutative_binop(cx: &mut SymCx, op: SymBinOp, left: Self, right: Self) -> Self {
        // `a + b => b + a`.
        let (left, right) = Self::ordered_commutative_operands(left, right);
        Self::from_kind(cx, SymExprKind::BinOp(op, left, right))
    }

    pub(in crate::runtime) fn ordered_commutative_operands(
        left: Self,
        right: Self,
    ) -> (Self, Self) {
        match left.complexity().cmp(&right.complexity()) {
            // Put less complex operands, like constants, on the RHS.
            std::cmp::Ordering::Less => (right, left),
            std::cmp::Ordering::Greater => (left, right),
            std::cmp::Ordering::Equal if right.kind.stable_hash_cmp(&left.kind).is_lt() => {
                (right, left)
            }
            std::cmp::Ordering::Equal => (left, right),
        }
    }

    /// Canonically orders factors that belong to the same symbolic context.
    ///
    /// Polynomial normalization only needs a stable order within one context, where hash-consed
    /// identity is both total and substantially cheaper than rendering structural string keys.
    pub(in crate::runtime) fn sort_interned_factors(factors: &mut [Self]) {
        factors.sort_unstable_by(|left, right| left.kind.identity_cmp(&right.kind));
    }

    fn complexity(&self) -> usize {
        match self.kind() {
            SymExprKind::Const(_) => 0,
            SymExprKind::Not(_) => 1,
            SymExprKind::BinOp(..) => 2,
            SymExprKind::TernOp(..) => 3,
            _ => 4,
        }
    }

    fn and_const(cx: &mut SymCx, expr: Self, mask: U256) -> Self {
        Self::and_const_probing(cx, expr, mask, true)
    }

    /// Like [`Self::and_const`]. With `probe_shr` off, a shift inside `expr` is not probed for a
    /// constant, which keeps a shift probe from probing every shift nested under it.
    fn and_const_probing(cx: &mut SymCx, expr: Self, mask: U256, probe_shr: bool) -> Self {
        if mask.is_zero() {
            // `a & 0 => 0`.
            return Self::zero(cx);
        }
        if mask == U256::MAX {
            // `a & MAX => a`.
            return expr;
        }

        match expr.kind() {
            // `const & mask => const`.
            SymExprKind::Const(value) => Self::constant(cx, *value & mask),
            SymExprKind::BinOp(SymBinOp::Or, left, right) => {
                // `(a | b) & mask => (a & mask) | (b & mask)`.
                let left = Self::and_const_probing(cx, left.clone(), mask, probe_shr);
                let right = Self::and_const_probing(cx, right.clone(), mask, probe_shr);
                Self::binop(cx, SymBinOp::Or, left, right)
            }
            SymExprKind::BinOp(SymBinOp::Shl, _, shift)
                if mask_low_bits(mask).is_some_and(|bits| {
                    shift
                        .as_const()
                        .and_then(|shift| usize::try_from(shift).ok())
                        .is_some_and(|shift| bits <= shift)
                }) =>
            {
                // `(a << n) & low_mask(n) => 0`.
                Self::zero(cx)
            }
            SymExprKind::BinOp(SymBinOp::Shr, value, shift)
                if probe_shr
                    && let Some(shift) =
                        shift.as_const().and_then(|shift| usize::try_from(shift).ok())
                    && shift < 256
                    && let Some(bits) =
                        Self::and_const_probing(cx, value.clone(), mask << shift, false)
                            .as_const() =>
            {
                // `(a >> n) & mask => c >> n` when `a & (mask << n)` is the constant `c`, as when
                // reading the length of a short `bytes` that shares its slot with symbolic data.
                Self::constant(cx, bits >> shift)
            }
            SymExprKind::BinOp(SymBinOp::And, left, right) => {
                let inner = right.as_const();
                if inner.is_some_and(|inner| (inner & mask).is_zero()) {
                    // `(a & c1) & c2 => 0` for disjoint masks, as when reading one half of a
                    // packed slot after writing the other.
                    Self::zero(cx)
                } else if inner.is_some_and(|inner| inner & mask == inner) {
                    // `(a & c1) & c2 => a & c1` when `c2` keeps every bit of `c1`. Any other `c2`
                    // keeps the nested form: folding it to `a & (c1 & c2)` would hide the
                    // `a & c1` operand that `low_masked_source_any` matches in `v >= v & low_mask`.
                    expr
                } else if left == right {
                    // `(a & a) & mask => a & mask`.
                    Self::and_const_probing(cx, left.clone(), mask, probe_shr)
                } else {
                    let mask = Self::constant(cx, mask);
                    Self::from_kind(cx, SymExprKind::BinOp(SymBinOp::And, expr, mask))
                }
            }
            _ => {
                let mask = Self::constant(cx, mask);
                Self::from_kind(cx, SymExprKind::BinOp(SymBinOp::And, expr, mask))
            }
        }
    }

    fn shr_const(cx: &mut SymCx, expr: Self, shift: U256) -> Self {
        if shift.is_zero() {
            // `a >> 0 => a`.
            return expr;
        }
        if shift >= U256::from(256) {
            // `a >> 256 => 0`.
            return Self::zero(cx);
        }

        let shift = usize::try_from(shift).expect("shift is less than 256");
        if expr.unsigned_bits() <= shift {
            // `small(a) >> bits(a) => 0`.
            return Self::zero(cx);
        }

        if let SymExprKind::BinOp(SymBinOp::Shl, inner, left_shift) = expr.kind()
            && left_shift.as_const() == Some(U256::from(shift))
        {
            if inner.unsigned_bits() <= 256 - shift {
                // `(a << n) >> n => a`.
                return inner.clone();
            }
            // `(a << n) >> n => a & low_mask(256 - n)`.
            return Self::and_const(cx, inner.clone(), mask_bits(U256::MAX, 256 - shift));
        }

        if let SymExprKind::BinOp(SymBinOp::Or, left, right) = expr.kind() {
            // Distribute only when it collapses part of the OR; expanding broad
            // bit-smearing chains eagerly makes SMT CSE much larger.
            let left = Self::shr_const(cx, left.clone(), U256::from(shift));
            let right = Self::shr_const(cx, right.clone(), U256::from(shift));
            if left.as_const().is_some_and(|value| value.is_zero()) {
                return right;
            }
            if right.as_const().is_some_and(|value| value.is_zero()) {
                return left;
            }
        }

        let shift = Self::constant(cx, U256::from(shift));
        Self::from_kind(cx, SymExprKind::BinOp(SymBinOp::Shr, expr, shift))
    }

    fn rebuild_from_or_terms(left: &Self, right: &Self) -> Option<Self> {
        let mut terms = Vec::new();
        left.push_or_terms(&mut terms);
        right.push_or_terms(&mut terms);
        Self::rebuild_from_extracted_byte_terms(&terms)
            .or_else(|| Self::rebuild_from_shifted_word_fragments(&terms))
    }

    pub(in crate::runtime) fn push_or_terms<'a>(&'a self, terms: &mut Vec<&'a Self>) {
        match self.kind() {
            SymExprKind::BinOp(SymBinOp::Or, left, right) => {
                left.push_or_terms(terms);
                right.push_or_terms(terms);
            }
            _ => terms.push(self),
        }
    }

    fn rebuild_from_extracted_byte_terms(terms: &[&Self]) -> Option<Self> {
        if terms.len() <= 1 {
            return None;
        }

        let mut source = None;
        let mut seen = [false; 32];
        for term in terms {
            if term.as_const().is_some_and(|value| value.is_zero()) {
                continue;
            }
            let (term_source, index) = term.extracted_shifted_byte_term()?;
            match &source {
                Some(source) if source != &term_source => return None,
                Some(_) => {}
                None => source = Some(term_source),
            }
            seen[index] = true;
        }

        let source = source?;
        for (index, seen) in seen.into_iter().enumerate() {
            if !seen && source.known_byte(index) != Some(0) {
                return None;
            }
        }
        Some(source)
    }

    fn extracted_shifted_byte_term(&self) -> Option<(Self, usize)> {
        match self.kind() {
            SymExprKind::BinOp(SymBinOp::Shl, byte, shift) => {
                let shift = shift.as_const()?;
                let Ok(shift) = usize::try_from(shift) else { return None };
                if shift % 8 != 0 || shift > 248 {
                    return None;
                }
                let index = 31 - shift / 8;
                let source = byte.extracted_byte_source(index)?;
                Some((source, index))
            }
            _ => self.extracted_byte_source(31).map(|source| (source, 31)),
        }
    }

    fn rebuild_from_shifted_word_fragments(terms: &[&Self]) -> Option<Self> {
        if terms.len() != 2 {
            return None;
        }

        let left_low = terms[0].low_word_fragment();
        let right_low = terms[1].low_word_fragment();
        let left_high = terms[0].shifted_high_word_fragment();
        let right_high = terms[1].shifted_high_word_fragment();
        match (left_low, right_low, left_high, right_high) {
            (Some((low_source, low_bits)), None, None, Some((high_source, high_bits)))
            | (None, Some((low_source, low_bits)), Some((high_source, high_bits)), None)
                if low_source == high_source && low_bits == high_bits =>
            {
                Some(low_source)
            }
            _ => None,
        }
    }

    fn low_word_fragment(&self) -> Option<(Self, usize)> {
        let SymExprKind::BinOp(SymBinOp::And, left, right) = self.kind() else { return None };
        let mask = right.as_const()?;
        mask_low_bits(mask).map(|bits| (left.clone(), bits))
    }

    fn shifted_high_word_fragment(&self) -> Option<(Self, usize)> {
        let SymExprKind::BinOp(SymBinOp::Shl, value, shift) = self.kind() else { return None };
        let bits = shift.as_const().and_then(|shift| usize::try_from(shift).ok())?;
        if bits == 0 || bits >= 256 {
            return None;
        }

        let (source, source_shift, width) = value.shifted_low_fragment_source()?;
        (source_shift == bits && width == 256 - bits).then_some((source, bits))
    }

    fn shifted_low_fragment_source(&self) -> Option<(Self, usize, usize)> {
        let SymExprKind::BinOp(SymBinOp::And, left, right) = self.kind() else { return None };
        let mask = right.as_const()?;
        Self::shifted_low_fragment_source_with_mask(left, mask)
    }

    fn shifted_low_fragment_source_with_mask(
        value: &Self,
        mask: U256,
    ) -> Option<(Self, usize, usize)> {
        let width = mask_low_bits(mask)?;
        match value.kind() {
            SymExprKind::BinOp(SymBinOp::Shr, source, shift) => {
                let shift = shift.as_const().and_then(|shift| usize::try_from(shift).ok())?;
                Some((source.clone(), shift, width))
            }
            _ => Some((value.clone(), 0, width)),
        }
    }

    pub(crate) fn low_byte(self, cx: &mut SymCx) -> Self {
        if let Some(word) = self.as_const() {
            return Self::constant(cx, U256::from(word.byte(0)));
        }
        let mask = Self::constant(cx, U256::from(0xff));
        Self::binop(cx, SymBinOp::And, self, mask)
    }

    pub(crate) fn into_byte_exprs(self, cx: &mut SymCx) -> Vec<Self> {
        SymBytes::word(cx, self).materialize(cx)
    }

    pub(crate) fn into_bytes(self, cx: &mut SymCx) -> SymBytes {
        SymBytes::word(cx, self)
    }

    pub(crate) fn from_bytes(cx: &mut SymCx, bytes: impl IntoIterator<Item = Self>) -> Self {
        let bytes = bytes.into_iter().collect::<Vec<_>>();
        if let Ok(concrete) = concrete_expr_bytes(&bytes, "symbolic word bytes") {
            let mut word = [0u8; 32];
            for (idx, byte) in concrete.into_iter().take(32).enumerate() {
                word[idx] = byte;
            }
            return Self::constant(cx, U256::from_be_bytes(word));
        }

        if let Some(expr) = word_from_extracted_bytes(&bytes) {
            return expr;
        }

        let mut expr = Self::zero(cx);
        for (idx, byte) in bytes.into_iter().take(32).enumerate() {
            let shift = (31 - idx) * 8;
            let byte = byte.low_byte(cx);
            let byte = if shift == 0 {
                byte
            } else {
                let shift = Self::constant(cx, U256::from(shift));
                Self::binop(cx, SymBinOp::Shl, byte, shift)
            };
            expr = Self::binop(cx, SymBinOp::Or, expr, byte);
        }
        expr
    }

    pub(crate) fn as_const(&self) -> Option<U256> {
        match self.kind() {
            SymExprKind::Const(value) => Some(*value),
            _ => None,
        }
    }

    pub(crate) fn eval(&self) -> Option<U256> {
        self.eval_model_if_complete(&NoopModel).ok().flatten()
    }

    pub(crate) fn eval_model<M: SymbolicModelLookup + ?Sized>(
        &self,
        model: &M,
    ) -> Result<U256, SymbolicError> {
        ModelEvaluator::new(model).eval_word(self)
    }

    pub(crate) fn eval_model_if_complete<M: SymbolicModelLookup + ?Sized>(
        &self,
        model: &M,
    ) -> Result<Option<U256>, SymbolicError> {
        let mut vars = SymbolicVars::default();
        self.collect_eval_vars(&mut vars);
        if vars.iter().copied().all(|var| model.contains_name(var)) {
            self.eval_model(model).map(Some)
        } else {
            Ok(None)
        }
    }

    /// Evaluates `self` under `model` and records the concrete preimage of every Keccak node it
    /// folds, so a hash key pinned by path constraints still compares as a hash base.
    pub(crate) fn eval_model_recording_keccak_preimages<M: SymbolicModelLookup + ?Sized>(
        &self,
        cx: &mut SymCx,
        model: &M,
    ) -> Result<U256, SymbolicError> {
        let mut evaluator = ModelEvaluator::new(model);
        let value = evaluator.eval_word(self)?;
        let hashes = evaluator
            .words
            .iter()
            .filter(|(expr, _)| matches!(expr.kind(), SymExprKind::Keccak { .. }))
            .map(|(expr, hash)| (expr.clone(), *hash))
            .collect::<Vec<_>>();
        for (expr, hash) in hashes {
            let SymExprKind::Keccak { len, bytes, .. } = expr.kind() else {
                unreachable!("filtered keccak node")
            };
            let len = usize::try_from(evaluator.eval_word(len)?).expect("checked keccak length");
            let bytes = bytes[..len]
                .iter()
                .map(|byte| {
                    let byte = evaluator.eval_word(byte)? & U256::from(0xff);
                    Ok(Self::constant(cx, byte))
                })
                .collect::<Result<Arc<[Self]>, SymbolicError>>()?;
            cx.record_concrete_keccak_preimage(hash, bytes);
        }
        Ok(value)
    }

    pub(crate) fn assign_model_value(&self, model: &mut SymbolicModel, value: U256) -> bool {
        match self.kind() {
            SymExprKind::Const(existing) => *existing == value,
            SymExprKind::Var(var) => {
                if let Some(existing) = model.get(var) {
                    *existing == value
                } else {
                    model.insert(*var, value);
                    true
                }
            }
            SymExprKind::GasLeft(symbol) => {
                if let Some(existing) = model.get(symbol) {
                    *existing == value
                } else {
                    model.insert(*symbol, value);
                    true
                }
            }
            _ => false,
        }
    }

    pub(crate) fn bool_word_condition(&self) -> Option<SymBoolExpr> {
        let SymExprKind::Ite(condition, then_expr, else_expr) = self.kind() else {
            return None;
        };
        Self::bool_word_condition_from_parts(condition, then_expr, else_expr)
    }

    pub(in crate::runtime) fn bitwise_bool_word_condition(
        &self,
        cx: &mut SymCx,
    ) -> Option<SymBoolExpr> {
        let mut pending = vec![self.clone()];
        let mut seen_words = HashSet::<Self>::default();
        let mut leaf_conditions = IndexSet::<SymBoolExpr>::default();
        let mut bit_widths = HashMap::default();
        let mut remaining = MAX_BITWISE_BOOL_WORD_VISITS;
        while let Some(word) = pending.pop() {
            if !seen_words.insert(word.clone()) {
                continue;
            }
            if remaining == 0 {
                return None;
            }
            remaining -= 1;

            if let Some(condition) = word.direct_bool_word_condition(cx) {
                leaf_conditions.insert(condition);
                continue;
            }
            if let SymExprKind::BinOp(SymBinOp::Or, left, right) = word.kind() {
                pending.push(right.clone());
                pending.push(left.clone());
                continue;
            }

            if word.unsigned_bits_cached(&mut bit_widths, &mut remaining) == Some(1) {
                let zero = Self::zero(cx);
                let (word, zero) = Self::ordered_commutative_operands(word, zero);
                let zero_check =
                    SymBoolExpr::from_kind(cx, SymBoolExprKind::Cmp(SymCmpOp::Eq, word, zero));
                leaf_conditions.insert(zero_check.not(cx));
                continue;
            }
            return None;
        }

        Some(SymBoolExpr::or(cx, leaf_conditions.into_iter().collect()))
    }

    /// Returns the condition represented by a direct `0`/`1` ITE, preserving its polarity.
    ///
    /// Unlike [`Self::bitwise_bool_word_condition`], this deliberately does not infer a boolean
    /// word from arbitrary one-bit expressions. Callers that run during expression construction
    /// use this bounded structural check to avoid recursively sizing a shared expression DAG.
    fn direct_bool_word_condition(&self, cx: &mut SymCx) -> Option<SymBoolExpr> {
        let SymExprKind::Ite(condition, then_expr, else_expr) = self.kind() else {
            return None;
        };
        match (then_expr.as_const(), else_expr.as_const()) {
            (Some(then_value), Some(else_value))
                if then_value == U256::ONE && else_value.is_zero() =>
            {
                Some(condition.clone())
            }
            (Some(then_value), Some(else_value))
                if then_value.is_zero() && else_value == U256::ONE =>
            {
                Some(condition.clone().not(cx))
            }
            _ => None,
        }
    }

    fn bool_word_condition_from_parts(
        condition: &SymBoolExpr,
        then_expr: &Self,
        else_expr: &Self,
    ) -> Option<SymBoolExpr> {
        match (then_expr.as_const(), else_expr.as_const()) {
            (Some(then_value), Some(else_value))
                if then_value == U256::ONE && else_value.is_zero() =>
            {
                Some(condition.clone())
            }
            (Some(then_value), Some(else_value))
                if then_value.is_zero() && else_value == U256::ONE =>
            {
                None
            }
            _ => None,
        }
    }

    pub(crate) fn into_zero_bool(self, cx: &mut SymCx) -> SymBoolExpr {
        match self.kind() {
            SymExprKind::Const(value) => SymBoolExpr::constant(cx, value.is_zero()),
            SymExprKind::Ite(condition, then_expr, else_expr) => {
                match Self::bool_word_condition_from_parts(condition, then_expr, else_expr) {
                    Some(condition) => SymBoolExpr::not_bool(cx, condition),
                    None => {
                        let zero = Self::zero(cx);
                        SymBoolExpr::eq(cx, self, zero)
                    }
                }
            }
            _ => {
                let zero = Self::zero(cx);
                SymBoolExpr::eq(cx, self, zero)
            }
        }
    }

    pub(crate) fn nonzero_bool(self, cx: &mut SymCx) -> SymBoolExpr {
        let zero = self.into_zero_bool(cx);
        SymBoolExpr::not_bool(cx, zero)
    }

    pub(crate) fn as_const_or(&self, reason: &'static str) -> Result<U256, SymbolicError> {
        self.as_const().ok_or(SymbolicError::Unsupported(reason))
    }

    pub(crate) fn as_usize_or(&self, reason: &'static str) -> Result<usize, SymbolicError> {
        let value = self.as_const_or(reason)?;
        usize::try_from(value).map_err(|_| SymbolicError::Unsupported(reason))
    }

    pub(crate) fn contains_keccak(&self) -> bool {
        self.visit_bool(|expr| matches!(expr.kind(), SymExprKind::Keccak { .. }))
    }

    pub(crate) fn contains_gasleft(&self) -> bool {
        self.visit_bool(|expr| expr.is_raw_gasleft())
    }

    pub(crate) fn contains_udiv(&self) -> bool {
        self.visit_bool(|expr| matches!(expr.kind(), SymExprKind::BinOp(SymBinOp::UDiv, _, _)))
    }

    pub(crate) fn contains_ite(&self) -> bool {
        let mut visited = HashSet::<&Self>::default();
        self.contains_ite_cached(&mut visited, false)
    }

    fn contains_ite_cached<'a>(&'a self, visited: &mut HashSet<&'a Self>, memoize: bool) -> bool {
        match self.kind() {
            SymExprKind::Const(_) | SymExprKind::Var(_) | SymExprKind::GasLeft(_) => return false,
            SymExprKind::Ite(_, _, _) => return true,
            _ => {}
        }
        if memoize && !visited.insert(self) {
            return false;
        }

        match self.kind() {
            SymExprKind::Keccak { len, bytes, .. } => {
                len.contains_ite_cached(visited, true)
                    || bytes.iter().any(|byte| byte.contains_ite_cached(visited, true))
            }
            SymExprKind::Hash { bytes, .. } => {
                bytes.iter().any(|byte| byte.contains_ite_cached(visited, true))
            }
            SymExprKind::Not(value) => value.contains_ite_cached(visited, true),
            SymExprKind::BinOp(_, left, right) => {
                left.contains_ite_cached(visited, true) || right.contains_ite_cached(visited, true)
            }
            SymExprKind::TernOp(_, left, right, modulus) => {
                left.contains_ite_cached(visited, true)
                    || right.contains_ite_cached(visited, true)
                    || modulus.contains_ite_cached(visited, true)
            }
            SymExprKind::Const(_)
            | SymExprKind::Var(_)
            | SymExprKind::GasLeft(_)
            | SymExprKind::Ite(_, _, _) => unreachable!("leaf expression handled before descent"),
        }
    }

    pub(in crate::runtime) fn udiv_operands(&self) -> Option<(&Self, &Self)> {
        match self.kind() {
            SymExprKind::BinOp(SymBinOp::UDiv, numerator, denominator) => {
                Some((numerator, denominator))
            }
            _ => None,
        }
    }

    pub(crate) fn collect_eval_vars(&self, vars: &mut SymbolicVars) {
        let _ = self.visit::<()>(&mut |expr| {
            vars.extend(expr.kind().get_eval_var());
            ControlFlow::Continue(())
        });
    }

    /// Returns whether evaluating this expression depends on any symbolic variable.
    pub(crate) fn has_eval_vars(&self) -> bool {
        self.visit_bool(|expr| expr.kind().get_eval_var().is_some())
    }

    /// Returns the condition of the outermost `Ite` node in this expression, if any.
    pub(crate) fn first_ite_condition(&self) -> Option<SymBoolExpr> {
        match self.visit(&mut |expr| match expr.kind() {
            SymExprKind::Ite(condition, _, _) => ControlFlow::Break(condition.clone()),
            _ => ControlFlow::Continue(()),
        }) {
            ControlFlow::Break(condition) => Some(condition),
            ControlFlow::Continue(()) => None,
        }
    }

    pub(crate) fn known_byte(&self, index: usize) -> Option<u8> {
        debug_assert!(index < 32);
        self.known_bytes()[index]
    }

    pub(crate) fn known_word(&self) -> Option<U256> {
        let mut word = [0u8; 32];
        for (byte, known) in word.iter_mut().zip(self.known_bytes()) {
            *byte = known?;
        }
        Some(U256::from_be_bytes(word))
    }

    /// Returns the bytes of this word that are the same under every assignment. Each node
    /// computes them once, so walks over shared subexpressions do not repeat.
    fn known_bytes(&self) -> [Option<u8>; 32] {
        if let Some((bytes, known)) = self.kind.memo().known_bytes.get() {
            return std::array::from_fn(|index| (known >> index & 1 == 1).then_some(bytes[index]));
        }
        let combine = |left: [Option<u8>; 32], right: &Self, f: fn(u8, u8) -> u8| {
            if left == [None; 32] {
                return [None; 32];
            }
            let right = right.known_bytes();
            std::array::from_fn(|index| Some(f(left[index]?, right[index]?)))
        };
        let bytes = match self.kind() {
            SymExprKind::Const(value) => value.to_be_bytes::<32>().map(Some),
            SymExprKind::Var(_)
            | SymExprKind::GasLeft(_)
            | SymExprKind::Keccak { .. }
            | SymExprKind::Hash { .. } => [None; 32],
            SymExprKind::Not(value) => value.known_bytes().map(|byte| byte.map(|b| !b)),
            SymExprKind::Ite(_, then_expr, else_expr) => {
                let then_bytes = then_expr.known_bytes();
                // Like the bytes themselves, the walk stops where nothing is known.
                let else_bytes =
                    if then_bytes == [None; 32] { [None; 32] } else { else_expr.known_bytes() };
                std::array::from_fn(|index| {
                    then_bytes[index].filter(|byte| else_bytes[index] == Some(*byte))
                })
            }
            SymExprKind::BinOp(op, left, right) => match op {
                SymBinOp::And => {
                    let left = left.known_bytes();
                    let right = right.known_bytes();
                    std::array::from_fn(|index| match (left[index], right[index]) {
                        (Some(left), Some(right)) => Some(left & right),
                        (Some(0), _) | (_, Some(0)) => Some(0),
                        _ => None,
                    })
                }
                SymBinOp::Or => combine(left.known_bytes(), right, |l, r| l | r),
                SymBinOp::Xor => combine(left.known_bytes(), right, |l, r| l ^ r),
                SymBinOp::Shl | SymBinOp::Shr => match right.as_const() {
                    Some(shift) if shift >= U256::from(256) => [Some(0); 32],
                    Some(shift) if shift % U256::from(8) == U256::ZERO => {
                        let byte_shift = usize::try_from(shift).expect("checked byte shift") / 8;
                        let left = left.known_bytes();
                        std::array::from_fn(|index| {
                            let source = if *op == SymBinOp::Shl {
                                index.checked_add(byte_shift).filter(|source| *source < 32)
                            } else {
                                index.checked_sub(byte_shift)
                            };
                            source.map_or(Some(0), |source| left[source])
                        })
                    }
                    _ => [None; 32],
                },
                SymBinOp::Add
                | SymBinOp::Sub
                | SymBinOp::Mul
                | SymBinOp::UDiv
                | SymBinOp::URem
                | SymBinOp::SDiv
                | SymBinOp::SRem
                | SymBinOp::Sar
                | SymBinOp::MulHigh => [None; 32],
            },
            SymExprKind::TernOp(_, _, _, _) => [None; 32],
        };
        let known = (0..32)
            .filter(|&index| bytes[index].is_some())
            .fold(0, |mask, index| mask | 1 << index);
        let _ = self.kind.memo().known_bytes.set((bytes.map(Option::unwrap_or_default), known));
        bytes
    }

    /// Extracts a bounded affine jump table `base + index * stride` whose `index` ranges over at
    /// most `max_entries` concrete values. Returns `(index, [(index_value, dest_word)])`.
    pub(crate) fn bounded_jump_table(
        &self,
        max_entries: usize,
    ) -> Option<(Self, Vec<(U256, U256)>)> {
        let (base, scaled) = match self.kind() {
            SymExprKind::BinOp(SymBinOp::Add, left, right) => {
                if let Some(c) = right.as_const() {
                    (c, left)
                } else if let Some(c) = left.as_const() {
                    (c, right)
                } else {
                    (U256::ZERO, self)
                }
            }
            _ => (U256::ZERO, self),
        };
        let (stride, index) = match scaled.kind() {
            SymExprKind::BinOp(SymBinOp::Mul, left, right) => {
                if let Some(c) = right.as_const() {
                    (c, left)
                } else if let Some(c) = left.as_const() {
                    (c, right)
                } else {
                    (U256::ONE, scaled)
                }
            }
            SymExprKind::BinOp(SymBinOp::Shl, left, right) => {
                if let Some(shift) = right.as_const().and_then(|s| usize::try_from(s).ok())
                    && shift < 256
                {
                    (U256::ONE << shift, left)
                } else {
                    (U256::ONE, scaled)
                }
            }
            _ => (U256::ONE, scaled),
        };

        let values: Vec<U256> = match index.kind() {
            SymExprKind::BinOp(SymBinOp::URem, _, modulus) => {
                let n = modulus.as_const().and_then(|v| usize::try_from(v).ok())?;
                if n == 0 || n > max_entries {
                    return None;
                }
                (0..n).map(U256::from).collect()
            }
            SymExprKind::BinOp(SymBinOp::And, _, mask) => {
                let mask = mask.as_const().and_then(|v| usize::try_from(v).ok())?;
                if mask >= max_entries {
                    return None;
                }
                (0..=mask).filter(|&v| (v & mask) == v).map(U256::from).collect()
            }
            _ => {
                let bits = index.unsigned_bits();
                if bits == 0 || bits > 8 || (1usize << bits) > max_entries {
                    return None;
                }
                (0..(1usize << bits)).map(U256::from).collect()
            }
        };
        let entries = values
            .into_iter()
            .map(|val| (val, base.wrapping_add(val.wrapping_mul(stride))))
            .collect();
        Some((index.clone(), entries))
    }

    pub(crate) fn unsigned_bits(&self) -> usize {
        if let Some(&bits) = self.kind.memo().unsigned_bits.get() {
            return bits.into();
        }
        let mut bit_widths = HashMap::default();
        let mut remaining = usize::MAX;
        self.unsigned_bits_cached(&mut bit_widths, &mut remaining).unwrap_or(256)
    }

    fn unsigned_bits_cached(
        &self,
        bit_widths: &mut HashMap<Self, usize>,
        remaining: &mut usize,
    ) -> Option<usize> {
        if let Some(bits) = bit_widths.get(self) {
            return Some(*bits);
        }

        let mut pending = vec![(self.clone(), false)];
        while let Some((expr, children_visited)) = pending.pop() {
            if bit_widths.contains_key(&expr) {
                continue;
            }
            if let Some(&bits) = expr.kind.memo().unsigned_bits.get() {
                bit_widths.insert(expr, bits.into());
                continue;
            }
            if !children_visited {
                if *remaining == 0 {
                    return None;
                }
                *remaining -= 1;
                pending.push((expr.clone(), true));
                match expr.kind() {
                    SymExprKind::BinOp(SymBinOp::And, left, right)
                        if right.as_const().is_some() =>
                    {
                        pending.push((left.clone(), false));
                    }
                    SymExprKind::BinOp(SymBinOp::Add | SymBinOp::Mul, left, right)
                    | SymExprKind::Ite(_, left, right) => {
                        pending.push((right.clone(), false));
                        pending.push((left.clone(), false));
                    }
                    SymExprKind::BinOp(SymBinOp::Shl | SymBinOp::Shr, left, right)
                        if right
                            .as_const()
                            .and_then(|shift| usize::try_from(shift).ok())
                            .is_some() =>
                    {
                        pending.push((left.clone(), false));
                    }
                    SymExprKind::BinOp(SymBinOp::UDiv | SymBinOp::URem, left, _) => {
                        pending.push((left.clone(), false));
                    }
                    SymExprKind::TernOp(SymTernOp::AddMod | SymTernOp::MulMod, _, _, modulus) => {
                        pending.push((modulus.clone(), false));
                    }
                    _ => {}
                }
                continue;
            }

            let bits = match expr.kind() {
                SymExprKind::Const(value) => value.bit_len().max(1),
                SymExprKind::BinOp(SymBinOp::And, left, right) => {
                    if let Some(mask) = right.as_const() {
                        bit_widths[left].min(mask.bit_len())
                    } else {
                        256
                    }
                }
                SymExprKind::BinOp(SymBinOp::Add, left, right) => {
                    bit_widths[left].max(bit_widths[right]).saturating_add(1).min(256)
                }
                SymExprKind::BinOp(SymBinOp::Mul, left, right) => {
                    match rounded_product_operands(left, right) {
                        // `(a / d) * d <= a`, so the rounded product fits the dividend. Its
                        // width is in the map, or in its memo when the quotient's width was.
                        Some((dividend, _)) => {
                            bit_widths.get(dividend).copied().unwrap_or_else(|| {
                                dividend
                                    .kind
                                    .memo()
                                    .unsigned_bits
                                    .get()
                                    .map_or(256, |&bits| bits.into())
                            })
                        }
                        None => bit_widths[left].saturating_add(bit_widths[right]).min(256),
                    }
                }
                SymExprKind::BinOp(SymBinOp::Shl, left, right) => right
                    .as_const()
                    .and_then(|shift| usize::try_from(shift).ok())
                    .map_or(256, |shift| bit_widths[left].saturating_add(shift).min(256)),
                SymExprKind::BinOp(SymBinOp::Shr, left, right) => right
                    .as_const()
                    .and_then(|shift| usize::try_from(shift).ok())
                    .map_or(256, |shift| bit_widths[left].saturating_sub(shift).max(1)),
                SymExprKind::BinOp(SymBinOp::UDiv, left, _) => bit_widths[left],
                // `a % d <= a`, and `a % d < d` for a nonzero constant `d`.
                SymExprKind::BinOp(SymBinOp::URem, left, right) => match right.as_const() {
                    Some(divisor) if !divisor.is_zero() => bit_widths[left].min(divisor.bit_len()),
                    _ => bit_widths[left],
                },
                SymExprKind::TernOp(SymTernOp::AddMod | SymTernOp::MulMod, _, _, modulus) => {
                    bit_widths[modulus]
                }
                SymExprKind::Ite(_, left, right) => bit_widths[left].max(bit_widths[right]),
                _ => 256,
            };
            let _ = expr.kind.memo().unsigned_bits.set(bits as u16);
            bit_widths.insert(expr, bits);
        }
        bit_widths.get(self).copied()
    }

    pub(crate) fn extracted_byte(&self, cx: &mut SymCx, index: usize) -> Self {
        debug_assert!(index < 32);
        let bits = (31 - index) * 8;
        let shift = Self::constant(cx, U256::from(bits));
        let shifted = match self.kind() {
            // `(a << n) >> n` stays a shift.
            SymExprKind::BinOp(SymBinOp::Shl, inner, left_shift)
                if left_shift.as_const() == Some(U256::from(bits))
                    && inner.unsigned_bits() > 256 - bits =>
            {
                Self::from_kind(cx, SymExprKind::BinOp(SymBinOp::Shr, self.clone(), shift))
            }
            _ => Self::binop(cx, SymBinOp::Shr, self.clone(), shift),
        };
        let mask = Self::constant(cx, U256::from(0xff));
        Self::binop(cx, SymBinOp::And, shifted, mask)
    }

    pub(crate) fn extracted_byte_source(&self, index: usize) -> Option<Self> {
        let expr = self.strip_low_byte_mask();
        if index == 31 {
            return Some(expr.clone());
        }
        let SymExprKind::BinOp(SymBinOp::Shr, source, shift) = expr.kind() else { return None };
        let shift = shift.as_const()?;
        (shift == U256::from((31 - index) * 8)).then(|| source.clone())
    }

    /// Returns the word whose 32 big-endian bytes start `bytes`, either extracted from one
    /// word or all constant, so a comparison of those bytes can compare one word instead.
    pub(crate) fn word_of_bytes(cx: &mut SymCx, bytes: &[Self]) -> Option<Self> {
        let bytes = bytes.get(..32)?;
        if let Some(constant) = bytes
            .iter()
            .map(|byte| byte.as_const().and_then(|value| u8::try_from(value).ok()))
            .collect::<Option<Vec<_>>>()
        {
            return Some(Self::constant(cx, U256::from_be_slice(&constant)));
        }
        let source = bytes[0].extracted_byte_source(0)?;
        bytes
            .iter()
            .enumerate()
            .skip(1)
            .all(|(index, byte)| byte.extracted_byte_source(index).as_ref() == Some(&source))
            .then_some(source)
    }

    pub(crate) fn strip_low_byte_mask(&self) -> &Self {
        match self.kind() {
            SymExprKind::BinOp(SymBinOp::And, left, right)
                if right.as_const() == Some(U256::from(0xff)) =>
            {
                left.strip_low_byte_mask()
            }
            _ => self,
        }
    }

    pub(crate) fn byte_term(&self, cx: &mut SymCx, index: usize) -> Option<Self> {
        debug_assert!(index < 32);

        match self.kind() {
            SymExprKind::Const(value) => {
                Some(Self::constant(cx, U256::from(value.to_be_bytes::<32>()[index])))
            }
            SymExprKind::Var(_)
            | SymExprKind::GasLeft(_)
            | SymExprKind::Keccak { .. }
            | SymExprKind::Hash { .. } => Some(self.extracted_byte(cx, index)),
            SymExprKind::Not(value) => {
                // Complement within the byte, as a full-word `Not` would set the upper bits.
                let value = value.byte_term(cx, index)?;
                let mask = Self::constant(cx, U256::from(0xff));
                Some(Self::binop(cx, SymBinOp::Xor, value, mask))
            }
            SymExprKind::Ite(cond, then_expr, else_expr) => {
                let then_expr = then_expr.byte_term(cx, index)?;
                let else_expr = else_expr.byte_term(cx, index)?;
                Some(Self::ite(cx, cond.clone(), then_expr, else_expr))
            }
            SymExprKind::BinOp(op, left, right) => match op {
                SymBinOp::And => Self::binary_byte_term(
                    cx,
                    left,
                    right,
                    index,
                    SymBinOp::And,
                    |byte| byte == 0xff,
                    |byte| byte == 0,
                ),
                SymBinOp::Or => Self::binary_byte_term(
                    cx,
                    left,
                    right,
                    index,
                    SymBinOp::Or,
                    |byte| byte == 0,
                    |_| false,
                ),
                SymBinOp::Xor => Self::binary_byte_term(
                    cx,
                    left,
                    right,
                    index,
                    SymBinOp::Xor,
                    |byte| byte == 0,
                    |_| false,
                ),
                SymBinOp::Shl => {
                    let shift = right.eval()?;
                    if shift >= U256::from(256) {
                        return Some(Self::zero(cx));
                    }
                    let shift = usize::try_from(shift).expect("checked byte shift");
                    if shift % 8 != 0 {
                        return None;
                    }
                    let source_index = index + shift / 8;
                    if source_index >= 32 {
                        Some(Self::zero(cx))
                    } else {
                        left.byte_term(cx, source_index)
                    }
                }
                SymBinOp::Shr => {
                    let shift = right.eval()?;
                    if shift >= U256::from(256) {
                        return Some(Self::zero(cx));
                    }
                    let shift = usize::try_from(shift).expect("checked byte shift");
                    if shift % 8 != 0 {
                        return None;
                    }
                    let byte_shift = shift / 8;
                    if index < byte_shift {
                        Some(Self::zero(cx))
                    } else {
                        left.byte_term(cx, index - byte_shift)
                    }
                }
                SymBinOp::Add
                | SymBinOp::Sub
                | SymBinOp::Mul
                | SymBinOp::UDiv
                | SymBinOp::URem
                | SymBinOp::SDiv
                | SymBinOp::SRem
                | SymBinOp::Sar
                | SymBinOp::MulHigh => None,
            },
            SymExprKind::TernOp(_, _, _, _) => None,
        }
    }

    fn binary_byte_term(
        cx: &mut SymCx,
        left: &Self,
        right: &Self,
        index: usize,
        op: SymBinOp,
        identity: impl Fn(u8) -> bool,
        absorbing: impl Fn(u8) -> bool,
    ) -> Option<Self> {
        let left = left.byte_term(cx, index)?;
        let right = right.byte_term(cx, index)?;
        match (
            left.as_const().map(|value| value.to::<u8>()),
            right.as_const().map(|value| value.to::<u8>()),
        ) {
            (Some(left), _) if absorbing(left) => Some(Self::constant(cx, U256::from(left))),
            (_, Some(right)) if absorbing(right) => Some(Self::constant(cx, U256::from(right))),
            (Some(left), _) if identity(left) => Some(right),
            (_, Some(right)) if identity(right) => Some(left),
            _ => Some(Self::binop(cx, op, left, right)),
        }
    }

    pub(crate) fn equality_forces_const(
        &self,
        value: U256,
        expr: &Self,
        context: &[SymBoolExpr],
    ) -> Option<U256> {
        if self == expr {
            return Some(value);
        }
        // `x - c == v`, `c - x == v`, and `x + c == v` pin `x`, as solc's `iszero(sub(x, c))`
        // form of `x == c` does.
        if let SymExprKind::BinOp(op @ (SymBinOp::Sub | SymBinOp::Add), left, right) = self.kind() {
            if let Some(constant) = right.as_const() {
                let value = match op {
                    SymBinOp::Sub => value.wrapping_add(constant),
                    _ => value.wrapping_sub(constant),
                };
                return left.equality_forces_const(value, expr, context);
            }
            if *op == SymBinOp::Sub
                && let Some(constant) = left.as_const()
            {
                return right.equality_forces_const(constant.wrapping_sub(value), expr, context);
            }
        }
        self.equality_forces_const_inner(value, expr, context)
    }

    fn equality_forces_const_inner(
        &self,
        value: U256,
        expr: &Self,
        context: &[SymBoolExpr],
    ) -> Option<U256> {
        let mask = masked_expr_matches(self.kind(), expr)?;
        if !(value & !mask).is_zero() || !context_forces_masked_expr(context, expr, mask) {
            return None;
        }
        Some(value)
    }

    pub(crate) fn nonzero_forces_const(
        &self,
        target: &Self,
        context: &[SymBoolExpr],
    ) -> Option<U256> {
        match self.kind() {
            SymExprKind::Const(_)
            | SymExprKind::Var(_)
            | SymExprKind::GasLeft(_)
            | SymExprKind::Keccak { .. }
            | SymExprKind::Hash { .. }
            | SymExprKind::Not(_) => None,
            SymExprKind::Ite(cond, then_expr, else_expr) => {
                if then_expr.eval().is_some_and(|value| !value.is_zero())
                    && else_expr.eval().is_some_and(|value| value.is_zero())
                {
                    cond.forces_expr_const_with_context(target, context)
                } else {
                    None
                }
            }
            SymExprKind::BinOp(SymBinOp::Or, left, right) => {
                if left.eval().is_some_and(|value| value.is_zero()) {
                    return right.nonzero_forces_const(target, context);
                }
                if right.eval().is_some_and(|value| value.is_zero()) {
                    return left.nonzero_forces_const(target, context);
                }
                None
            }
            SymExprKind::BinOp(SymBinOp::And, left, right) => {
                if left.eval().is_some_and(|value| !value.is_zero()) {
                    return right.nonzero_forces_const(target, context);
                }
                if right.eval().is_some_and(|value| !value.is_zero()) {
                    return left.nonzero_forces_const(target, context);
                }
                None
            }
            SymExprKind::BinOp(SymBinOp::Shl | SymBinOp::Shr, value, shift)
                if shift.eval().is_some_and(|shift| shift.is_zero()) =>
            {
                value.nonzero_forces_const(target, context)
            }
            SymExprKind::TernOp(_, _, _, _) => None,
            SymExprKind::BinOp(_, _, _) => None,
        }
    }

    pub(crate) fn is_raw_gasleft(&self) -> bool {
        matches!(self.kind(), SymExprKind::GasLeft(_))
    }

    /// Returns whether this node multiplies two symbolic words, divides, or reduces, which the
    /// bound passes and the solver handle best when no selection between words wraps it.
    pub(crate) fn is_nonlinear_arith(&self) -> bool {
        match self.kind() {
            SymExprKind::BinOp(SymBinOp::Mul, left, right) => {
                left.as_const().is_none() && right.as_const().is_none()
            }
            SymExprKind::BinOp(
                SymBinOp::UDiv
                | SymBinOp::URem
                | SymBinOp::SDiv
                | SymBinOp::SRem
                | SymBinOp::MulHigh,
                _,
                _,
            )
            | SymExprKind::TernOp(..) => true,
            _ => false,
        }
    }

    pub(crate) fn add_const(cx: &mut SymCx, expr: Self, value: U256) -> Self {
        if value.is_zero() {
            return expr;
        }
        match expr.kind() {
            SymExprKind::Const(expr) => Self::constant(cx, expr.wrapping_add(value)),
            _ => {
                let value = Self::constant(cx, value);
                Self::binop(cx, SymBinOp::Add, expr, value)
            }
        }
    }

    /// Returns a constant `self - other` modulo the EVM word size when it follows from the
    /// expression structure on every branch.
    pub(crate) fn constant_difference(&self, other: &Self) -> Option<U256> {
        let mut differences = HashMap::default();
        let mut remaining = MAX_CONSTANT_DIFFERENCE_VISITS;
        self.constant_difference_cached(other, &mut differences, &mut remaining)
    }

    fn constant_difference_cached(
        &self,
        other: &Self,
        differences: &mut HashMap<(Self, Self), Option<U256>>,
        remaining: &mut usize,
    ) -> Option<U256> {
        if self == other {
            return Some(U256::ZERO);
        }
        let key = (self.clone(), other.clone());
        if let Some(difference) = differences.get(&key) {
            return *difference;
        }
        *remaining = remaining.checked_sub(1)?;

        let difference = match (self.kind(), other.kind()) {
            (SymExprKind::Const(left), SymExprKind::Const(right)) => {
                Some(left.wrapping_sub(*right))
            }
            (
                SymExprKind::Ite(left_condition, left_then, left_else),
                SymExprKind::Ite(right_condition, right_then, right_else),
            ) if left_condition == right_condition => {
                let then_difference =
                    left_then.constant_difference_cached(right_then, differences, remaining)?;
                let else_difference =
                    left_else.constant_difference_cached(right_else, differences, remaining)?;
                (then_difference == else_difference).then_some(then_difference)
            }
            (SymExprKind::BinOp(SymBinOp::Add, value, constant), _)
                if let Some(constant) = constant.as_const() =>
            {
                value
                    .constant_difference_cached(other, differences, remaining)
                    .map(|difference| difference.wrapping_add(constant))
            }
            (SymExprKind::BinOp(SymBinOp::Sub, value, constant), _)
                if let Some(constant) = constant.as_const() =>
            {
                value
                    .constant_difference_cached(other, differences, remaining)
                    .map(|difference| difference.wrapping_sub(constant))
            }
            (_, SymExprKind::BinOp(SymBinOp::Add, value, constant))
                if let Some(constant) = constant.as_const() =>
            {
                self.constant_difference_cached(value, differences, remaining)
                    .map(|difference| difference.wrapping_sub(constant))
            }
            (_, SymExprKind::BinOp(SymBinOp::Sub, value, constant))
                if let Some(constant) = constant.as_const() =>
            {
                self.constant_difference_cached(value, differences, remaining)
                    .map(|difference| difference.wrapping_add(constant))
            }
            _ => None,
        };
        differences.insert(key, difference);
        difference
    }

    /// Visits each distinct word expression once, in depth-first, left-to-right order.
    pub(crate) fn visit<B>(
        &self,
        visitor: &mut impl FnMut(&Self) -> ControlFlow<B>,
    ) -> ControlFlow<B> {
        visit_unique(Some(self), None, visitor)
    }

    /// Returns whether any node satisfies `visitor`, visiting each distinct node once.
    pub(crate) fn visit_bool(&self, mut visitor: impl FnMut(&Self) -> bool) -> bool {
        self.visit(&mut |expr| {
            if visitor(expr) { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        })
        .is_break()
    }

    /// Rewrites each distinct word or nested Boolean node once in bottom-up order.
    ///
    /// The folder must return the same result for every occurrence of one hash-consed node.
    pub(crate) fn fold(
        &self,
        cx: &mut SymCx,
        folder: &mut impl FnMut(&mut SymCx, Self) -> Self,
    ) -> Self {
        let mut folded = ExpressionFoldCache::default();
        self.fold_cached(cx, folder, &mut folded)
    }

    pub(in crate::runtime::expr) fn fold_cached<'a>(
        &'a self,
        cx: &mut SymCx,
        folder: &mut impl FnMut(&mut SymCx, Self) -> Self,
        folded: &mut ExpressionFoldCache<'a>,
    ) -> Self {
        if let Some(expr) = folded.words.get(self) {
            return expr.clone();
        }

        let expr = match self.kind() {
            SymExprKind::Const(_) | SymExprKind::Var(_) | SymExprKind::GasLeft(_) => self.clone(),
            SymExprKind::Keccak { name, len, bytes } => {
                let len = len.fold_cached(cx, folder, folded);
                let bytes = bytes.iter().map(|byte| byte.fold_cached(cx, folder, folded)).collect();
                Self::keccak_symbol(cx, *name, len, bytes)
            }
            SymExprKind::Hash { name, algorithm, bytes } => {
                let bytes = bytes.iter().map(|byte| byte.fold_cached(cx, folder, folded)).collect();
                Self::hash_symbol(cx, *name, algorithm, bytes)
            }
            SymExprKind::Not(value) => {
                let value = value.fold_cached(cx, folder, folded);
                Self::not(cx, value)
            }
            SymExprKind::BinOp(op, left, right) => {
                let left = left.fold_cached(cx, folder, folded);
                let right = right.fold_cached(cx, folder, folded);
                Self::binop(cx, *op, left, right)
            }
            SymExprKind::TernOp(op, left, right, modulus) => {
                let left = left.fold_cached(cx, folder, folded);
                let right = right.fold_cached(cx, folder, folded);
                let modulus = modulus.fold_cached(cx, folder, folded);
                Self::ternop(cx, *op, left, right, modulus)
            }
            SymExprKind::Ite(condition, then_expr, else_expr) => {
                let condition = condition.fold_exprs_cached(cx, folder, folded);
                let then_expr = then_expr.fold_cached(cx, folder, folded);
                let else_expr = else_expr.fold_cached(cx, folder, folded);
                Self::ite(cx, condition, then_expr, else_expr)
            }
        };
        let expr = folder(cx, expr);
        folded.words.insert(self, expr.clone());
        expr
    }
}

// Branchless expression rewrites are optional. Bound both the distinct DAG nodes inspected while
// deciding whether to rewrite and the unfolded size of the expression they could produce.
const MAX_BRANCHLESS_REWRITE_NODES: usize = 256;
const MAX_BRANCHLESS_REWRITE_UNFOLDED_NODES: usize = 8 * 1024;

struct UnfoldedNodeCounter {
    expr_nodes: HashMap<SymExpr, usize>,
    bool_nodes: HashMap<SymBoolExpr, usize>,
    remaining_unique_nodes: usize,
}

impl UnfoldedNodeCounter {
    fn new() -> Self {
        Self {
            expr_nodes: HashMap::default(),
            bool_nodes: HashMap::default(),
            remaining_unique_nodes: MAX_BRANCHLESS_REWRITE_NODES,
        }
    }

    /// Counts unfolded occurrences while memoizing the cost of each distinct expression node.
    /// Reusing a cached cost still adds every occurrence, which exposes exponential shared DAGs.
    fn expr_nodes(&mut self, expr: &SymExpr) -> Option<usize> {
        if let Some(nodes) = self.expr_nodes.get(expr) {
            return Some(*nodes);
        }
        if self.remaining_unique_nodes == 0 {
            return None;
        }
        self.remaining_unique_nodes -= 1;

        let nodes = match expr.kind() {
            SymExprKind::Const(_) | SymExprKind::Var(_) | SymExprKind::GasLeft(_) => 1,
            SymExprKind::Keccak { len, bytes, .. } => {
                let mut nodes = 1usize.checked_add(self.expr_nodes(len)?)?;
                for byte in bytes.iter() {
                    nodes = nodes.checked_add(self.expr_nodes(byte)?)?;
                }
                nodes
            }
            SymExprKind::Hash { bytes, .. } => {
                let mut nodes = 1usize;
                for byte in bytes.iter() {
                    nodes = nodes.checked_add(self.expr_nodes(byte)?)?;
                }
                nodes
            }
            SymExprKind::Not(value) => 1usize.checked_add(self.expr_nodes(value)?)?,
            SymExprKind::BinOp(_, left, right) => {
                1usize.checked_add(self.expr_nodes(left)?)?.checked_add(self.expr_nodes(right)?)?
            }
            SymExprKind::TernOp(_, left, right, modulus) => 1usize
                .checked_add(self.expr_nodes(left)?)?
                .checked_add(self.expr_nodes(right)?)?
                .checked_add(self.expr_nodes(modulus)?)?,
            SymExprKind::Ite(condition, then_expr, else_expr) => 1usize
                .checked_add(self.bool_nodes(condition)?)?
                .checked_add(self.expr_nodes(then_expr)?)?
                .checked_add(self.expr_nodes(else_expr)?)?,
        };
        if nodes > MAX_BRANCHLESS_REWRITE_UNFOLDED_NODES {
            return None;
        }
        self.expr_nodes.insert(expr.clone(), nodes);
        Some(nodes)
    }

    fn bool_nodes(&mut self, expr: &SymBoolExpr) -> Option<usize> {
        if let Some(nodes) = self.bool_nodes.get(expr) {
            return Some(*nodes);
        }
        if self.remaining_unique_nodes == 0 {
            return None;
        }
        self.remaining_unique_nodes -= 1;

        let nodes = match expr.kind() {
            SymBoolExprKind::Const(_) => 1,
            SymBoolExprKind::Not(value) => 1usize.checked_add(self.bool_nodes(value)?)?,
            SymBoolExprKind::And(values) => {
                let mut nodes = 1usize;
                for value in values.iter() {
                    nodes = nodes.checked_add(self.bool_nodes(value)?)?;
                }
                nodes
            }
            SymBoolExprKind::Cmp(_, left, right) => {
                1usize.checked_add(self.expr_nodes(left)?)?.checked_add(self.expr_nodes(right)?)?
            }
        };
        if nodes > MAX_BRANCHLESS_REWRITE_UNFOLDED_NODES {
            return None;
        }
        self.bool_nodes.insert(expr.clone(), nodes);
        Some(nodes)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SymTernOp {
    AddMod,
    MulMod,
    /// `floor(a * b / d)` over the 512-bit product, truncated to 256 bits; zero when `d` is zero.
    MulDiv,
}

impl SymTernOp {
    /// Returns the 512-bit SMT functions that combine the operands and then apply the modulus.
    pub(crate) const fn smt(self) -> (&'static str, &'static str) {
        match self {
            Self::AddMod => ("bvadd", "bvurem"),
            Self::MulMod => ("bvmul", "bvurem"),
            Self::MulDiv => ("bvmul", "bvudiv"),
        }
    }

    pub(crate) fn eval(self, left: U256, right: U256, modulus: U256) -> U256 {
        if modulus.is_zero() {
            return U256::ZERO;
        }
        match self {
            Self::AddMod => left.add_mod(right, modulus),
            Self::MulMod => left.mul_mod(right, modulus),
            Self::MulDiv => {
                let quotient = left.widening_mul::<256, 4, 512, 8>(right) / U512::from(modulus);
                U256::from_limbs_slice(&quotient.as_limbs()[..4])
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SymBinOp {
    Add,
    Sub,
    Mul,
    UDiv,
    URem,
    SDiv,
    SRem,
    And,
    Or,
    Xor,
    Shl,
    Shr,
    Sar,
    /// High word of the 512-bit product.
    MulHigh,
}

impl SymBinOp {
    /// Returns the SMT function of a 256-bit operator. The SMT writer emits `MulHigh` itself.
    pub(crate) const fn smt(self) -> &'static str {
        match self {
            Self::MulHigh => unreachable!(),
            Self::Add => "bvadd",
            Self::Sub => "bvsub",
            Self::Mul => "bvmul",
            Self::UDiv => "bvudiv",
            Self::URem => "bvurem",
            Self::SDiv => "bvsdiv",
            Self::SRem => "bvsrem",
            Self::And => "bvand",
            Self::Or => "bvor",
            Self::Xor => "bvxor",
            Self::Shl => "bvshl",
            Self::Shr => "bvlshr",
            Self::Sar => "bvashr",
        }
    }

    pub(crate) fn eval(self, left: U256, right: U256) -> U256 {
        match self {
            Self::Add => left.wrapping_add(right),
            Self::Sub => left.wrapping_sub(right),
            Self::Mul => left.wrapping_mul(right),
            Self::UDiv => left.checked_div(right).unwrap_or_default(),
            Self::URem => left.checked_rem(right).unwrap_or_default(),
            Self::SDiv => i256_div(left, right),
            Self::SRem => i256_mod(left, right),
            Self::And => left & right,
            Self::Or => left | right,
            Self::Xor => left ^ right,
            Self::Shl => left << right,
            Self::Shr => left >> right,
            Self::Sar => left.arithmetic_shr(right.saturating_to()),
            Self::MulHigh => {
                let product = left.widening_mul::<256, 4, 512, 8>(right);
                U256::from_limbs_slice(&product.as_limbs()[4..])
            }
        }
    }
}

pub(crate) fn keccak_word(cx: &mut SymCx, bytes: Vec<SymExpr>) -> SymExpr {
    let len = bytes.len();
    let len = SymExpr::constant(cx, U256::from(len));
    keccak_word_with_len(cx, bytes, len)
}

pub(crate) fn keccak_word_with_len(cx: &mut SymCx, bytes: Vec<SymExpr>, len: SymExpr) -> SymExpr {
    if let Some(len) = len.as_const()
        && let Ok(len) = usize::try_from(len)
        && len <= bytes.len()
        && let Ok(concrete) = concrete_expr_bytes(&bytes[..len], "symbolic keccak input")
    {
        let hash = Into::<U256>::into(keccak256(concrete));
        cx.record_concrete_keccak_preimage(hash, bytes[..len].to_vec().into());
        return SymExpr::constant(cx, hash);
    }

    let exprs = bytes;
    let identity = ExpressionDigests::identity(std::iter::once(&len).chain(&exprs));
    let name = stable_symbol(cx, "keccak", identity.as_slice());
    SymExpr::keccak_symbol(cx, name, len, exprs)
}

pub(crate) fn symbolic_hash_word_with_len(
    cx: &mut SymCx,
    algorithm: &'static str,
    bytes: Vec<SymExpr>,
    len: SymExpr,
) -> SymExpr {
    let exprs = bytes;
    let identity = ExpressionDigests::identity(std::iter::once(&len).chain(&exprs));
    let name = stable_symbol(cx, algorithm, identity.as_slice());
    let mut identity = Vec::with_capacity(exprs.len() + 1);
    identity.push(len);
    identity.extend(exprs);
    SymExpr::hash_symbol(cx, name, algorithm, identity)
}

/// Returns the CREATE2 address of `initcode`. `size` is the symbolic size of an `initcode` padded
/// up to its bound, or `None` when `initcode` holds exactly the bytes the address hashes.
pub(crate) fn create2_address_word(
    cx: &mut SymCx,
    state: &mut PathState,
    creator: Address,
    salt: SymExpr,
    initcode: &SymCode,
    size: Option<&SymExpr>,
) -> Result<(SymExpr, Address), SymbolicError> {
    // A creator at a symbolic address deploys from that address, not from its placeholder.
    let deployer = state
        .world
        .placeholder_word(creator)
        .unwrap_or_else(|| SymExpr::constant(cx, address_word(creator)));
    match initcode.concrete_bytes(cx, "symbolic CREATE2 initcode") {
        // Concrete bytes padded up to a symbolic size's bound are not the bytes hashed.
        Ok(initcode) if size.is_none() => {
            let word = concrete_initcode_create2_address_word(cx, &deployer, salt, &initcode);
            let address = state.world.create2_symbolic_address_slot(word.clone());
            Ok((word, address))
        }
        Ok(_) | Err(SymbolicError::Unsupported("symbolic CREATE2 initcode")) => {
            let initcode_bytes = initcode.read_byte_exprs(cx, 0, initcode.len());
            let word = if let Some(size) = size {
                // Padded bytes of different sizes can be equal, so the size is part of the
                // identity.
                let identity =
                    ExpressionDigests::identity(std::iter::once(size).chain(&initcode_bytes));
                symbolic_create2_address_word(
                    cx,
                    state,
                    format!("address:{creator:?}"),
                    salt,
                    format!("initcode:{identity:?}"),
                )
            } else {
                let init_code_hash = keccak_word(cx, initcode_bytes);
                create2_hash_address_word(cx, &deployer, salt, &init_code_hash)
            };
            let address = state.world.create2_symbolic_address_slot(word.clone());
            Ok((word, address))
        }
        Err(err) => Err(err),
    }
}

/// Returns the CREATE2 address of concrete `initcode`, recording the preimages of its init code
/// hash and, for a concrete salt, of the address for comparisons.
pub(crate) fn concrete_initcode_create2_address_word(
    cx: &mut SymCx,
    deployer: &SymExpr,
    salt: SymExpr,
    initcode: &[u8],
) -> SymExpr {
    let hash = keccak256(initcode).into();
    if cx.concrete_keccak_preimage(hash).is_none() {
        let bytes = initcode.iter().map(|byte| SymExpr::constant(cx, U256::from(*byte))).collect();
        cx.record_concrete_keccak_preimage(hash, bytes);
    }
    let init_code_hash = SymExpr::constant(cx, hash);
    create2_hash_address_word(cx, deployer, salt, &init_code_hash)
}

pub(crate) fn compute_create2_address_word(
    cx: &mut SymCx,
    state: &mut PathState,
    deployer: SymExpr,
    salt: SymExpr,
    init_code_hash: SymExpr,
) -> Result<SymExpr, SymbolicError> {
    let deployer_concrete = state.constrained_word(cx, &deployer).map(word_to_address);
    let salt_concrete = state.constrained_word(cx, &salt);
    let init_code_hash_concrete = state.constrained_word(cx, &init_code_hash);

    if let Some(deployer) = deployer_concrete {
        let salt = salt_concrete.map_or(salt, |salt| SymExpr::constant(cx, salt));
        let init_code_hash = init_code_hash_concrete
            .map_or(init_code_hash, |init_code_hash| SymExpr::constant(cx, init_code_hash));
        let deployer = SymExpr::constant(cx, address_word(deployer));
        return Ok(create2_hash_address_word(cx, &deployer, salt, &init_code_hash));
    }

    let deployer_identity = deployer_identity(deployer_concrete, &deployer);
    let init_code_hash_identity = init_code_hash_concrete
        .map(|init_code_hash| {
            let init_code_hash = B256::from(init_code_hash);
            format!("hash:{init_code_hash:?}")
        })
        .unwrap_or_else(|| {
            format!("hash_expr:{:?}", ExpressionDigests::identity([&init_code_hash]))
        });

    Ok(symbolic_create2_address_word(cx, state, deployer_identity, salt, init_code_hash_identity))
}

pub(crate) fn compute_create_address_word(
    cx: &mut SymCx,
    state: &mut PathState,
    deployer: SymExpr,
    nonce: SymExpr,
) -> Result<SymExpr, SymbolicError> {
    let deployer_concrete = state.constrained_word(cx, &deployer).map(word_to_address);
    let nonce_concrete = state.constrained_word(cx, &nonce);

    if let (Some(deployer), Some(nonce)) = (deployer_concrete, nonce_concrete) {
        let Ok(nonce) = u64::try_from(nonce) else {
            return Err(SymbolicError::Unsupported("symbolic vm.computeCreateAddress nonce"));
        };
        return Ok(SymExpr::constant(cx, address_word(deployer.create(nonce))));
    }

    let deployer_identity = deployer_identity(deployer_concrete, &deployer);
    Ok(symbolic_create_address_word(cx, state, deployer_identity, nonce))
}

pub(crate) fn symbolic_create_address_word(
    cx: &mut SymCx,
    state: &mut PathState,
    creator_identity: String,
    nonce: SymExpr,
) -> SymExpr {
    let nonce = ExpressionDigests::identity([&nonce]);
    let name =
        stable_symbol(cx, "create_address", format!("{creator_identity}:{nonce:?}").as_bytes());
    let word = SymExpr::get_var(cx, name);
    state.constraints.push(SymBoolExpr::cmp_word_const(cx, SymCmpOp::Ult, &word, U256::ONE << 160));
    word
}

pub(crate) fn symbolic_create2_address_word(
    cx: &mut SymCx,
    state: &mut PathState,
    creator_identity: String,
    salt: SymExpr,
    initcode_identity: String,
) -> SymExpr {
    let name = stable_symbol(
        cx,
        "create2_address",
        format!(
            "{creator_identity}:{:?}:{initcode_identity}",
            ExpressionDigests::identity([&salt])
        )
        .as_bytes(),
    );
    let word = SymExpr::get_var(cx, name);
    state.constraints.push(SymBoolExpr::cmp_word_const(cx, SymCmpOp::Ult, &word, U256::ONE << 160));
    word
}

/// Builds `keccak256(0xff ++ deployer ++ salt ++ init_code_hash)` cut to an address.
///
/// The bytes match `abi.encodePacked` of the same values, so a test that predicts the address
/// hashes the same preimage and the Keccak equality rewrite relates both.
fn create2_hash_address_word(
    cx: &mut SymCx,
    deployer: &SymExpr,
    salt: SymExpr,
    init_code_hash: &SymExpr,
) -> SymExpr {
    let mut bytes = Vec::with_capacity(85);
    bytes.push(SymExpr::constant(cx, U256::from(0xff)));
    bytes.extend((12..32).map(|index| byte_expr(cx, index, deployer)));
    bytes.extend((0..32).map(|index| byte_expr(cx, index, &salt)));
    bytes.extend((0..32).map(|index| byte_expr(cx, index, init_code_hash)));
    let hash = keccak_word(cx, bytes);
    let mask = SymExpr::constant(cx, (U256::ONE << 160) - U256::ONE);
    SymExpr::binop(cx, SymBinOp::And, hash, mask)
}

/// Identifies a deployer in a stable address symbol name.
///
/// The prefixes keep a concrete address apart from the digest of a symbolic deployer.
fn deployer_identity(concrete: Option<Address>, deployer: &SymExpr) -> String {
    concrete
        .map(|deployer| format!("address:{deployer:?}"))
        .unwrap_or_else(|| format!("address_expr:{:?}", ExpressionDigests::identity([deployer])))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Each level reuses the previous node twice, so a walk without memoization visits 2^64 nodes.
    #[test]
    fn collect_vars_visits_shared_nodes_once() {
        let mut cx = SymCx::new();
        let x = SymExpr::var(&mut cx, "x");
        let y = SymExpr::var(&mut cx, "y");
        let mut expr = x.clone();
        for _ in 0..64 {
            let product = SymExpr::from_kind(
                &mut cx,
                SymExprKind::BinOp(SymBinOp::Mul, expr.clone(), y.clone()),
            );
            expr = SymExpr::from_kind(&mut cx, SymExprKind::BinOp(SymBinOp::Add, expr, product));
        }
        let condition = SymBoolExpr::eq_word_const(&mut cx, &expr, U256::from(7));

        let mut vars = SymbolicVars::default();
        expr.collect_eval_vars(&mut vars);
        condition.collect_vars(&mut vars);
        assert_eq!(
            vars.iter().copied().collect::<Vec<_>>(),
            [x.kind().get_var().unwrap(), y.kind().get_var().unwrap(),]
        );

        let mut visited = HashSet::<SymExpr>::default();
        let result = condition.visit_exprs::<()>(&mut |node| {
            assert!(visited.insert(node.clone()), "shared node visited twice");
            ControlFlow::Continue(())
        });
        assert!(result.is_continue());
        let mut visits = 0;
        let result = expr.visit(&mut |_| {
            visits += 1;
            if visits == 2 { ControlFlow::Break(42) } else { ControlFlow::Continue(()) }
        });
        assert_eq!(result, ControlFlow::Break(42));
        assert_eq!(visits, 2);
    }
}
