use super::{hashcons::HashConsed, *};
use std::sync::OnceLock;

/// Bounds both the number of distinct word nodes inspected by constant-ITE equality expansion and
/// the unfolded size of the Boolean expression it could produce.
const MAX_CONSTANT_ITE_EQ_NODES: usize = 128;
const MAX_CONSTANT_ITE_EQ_UNFOLDED_NODES: usize = 8 * 1024;

/// Bounds the operands that [`SymBoolExpr::zero_words`] returns.
const MAX_JOINED_CHECKS: usize = 8;

#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct SymBoolExpr {
    pub(in crate::runtime::expr) kind: HashConsed<SymBoolExprKind, SymBoolExprMemo>,
}

/// Facts computed once per expression node.
#[derive(Default)]
pub(in crate::runtime) struct SymBoolExprMemo {
    /// Structural facts about the word nodes the condition reaches.
    facts: ExprFacts,
    /// The variables [`SymBoolExpr::collect_eval_vars`] adds, set on first use. Solver passes
    /// check the same path constraints against many models.
    eval_vars: OnceLock<Box<[Symbol]>>,
    /// The variables [`SymBoolExpr::collect_vars`] adds, set on first use.
    vars: OnceLock<Box<[Symbol]>>,
}

impl SymBoolExprMemo {
    pub(in crate::runtime::expr) fn new(kind: &SymBoolExprKind) -> Self {
        let facts = match kind {
            SymBoolExprKind::Const(_) => ExprFacts::NONE,
            SymBoolExprKind::Not(value) => value.facts(),
            SymBoolExprKind::And(values) => {
                values.iter().fold(ExprFacts::NONE, |facts, value| facts.union(value.facts()))
            }
            SymBoolExprKind::Cmp(_, left, right) => left.facts().union(right.facts()),
        };
        Self { facts: facts.of_condition(), ..Default::default() }
    }
}

impl fmt::Debug for SymBoolExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.kind().fmt(f)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SymBoolExprKind {
    Const(bool),
    Not(SymBoolExpr),
    And(Arc<[SymBoolExpr]>),
    Cmp(SymCmpOp, SymExpr, SymExpr),
}

impl SymBoolExpr {
    #[inline]
    pub(in crate::runtime) fn stable_hash_cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.kind.stable_hash_cmp(&other.kind)
    }

    pub(crate) fn kind(&self) -> &SymBoolExprKind {
        self.kind.value()
    }

    pub(in crate::runtime) fn from_kind(cx: &mut SymCx, kind: SymBoolExprKind) -> Self {
        cx.mk_bool_kind(kind)
    }

    pub(crate) fn constant(cx: &mut SymCx, value: bool) -> Self {
        cx.cached_bool(value)
    }

    pub(crate) fn cmp_word_const(
        cx: &mut SymCx,
        op: SymCmpOp,
        word: &SymExpr,
        value: U256,
    ) -> Self {
        if let Some(word) = word.as_const() {
            Self::constant(cx, op.eval(word, value))
        } else {
            let value = SymExpr::constant(cx, value);
            Self::cmp_word_expr(cx, op, word, value)
        }
    }

    pub(crate) fn eq_word_const(cx: &mut SymCx, word: &SymExpr, value: U256) -> Self {
        if let Some(word) = word.as_const() {
            Self::constant(cx, word == value)
        } else {
            let value = SymExpr::constant(cx, value);
            Self::eq(cx, word.clone(), value)
        }
    }

    pub(crate) fn eq(cx: &mut SymCx, left: SymExpr, right: SymExpr) -> Self {
        Self::cmp(cx, SymCmpOp::Eq, left, right)
    }

    pub(crate) fn cmp(cx: &mut SymCx, op: SymCmpOp, left: SymExpr, right: SymExpr) -> Self {
        if let (
            SymExprKind::Ite(left_condition, left_then, left_else),
            SymExprKind::Ite(right_condition, right_then, right_else),
        ) = (left.kind(), right.kind())
            && left_condition == right_condition
            && let (Some(left_then), Some(left_else), Some(right_then), Some(right_else)) = (
                left_then.as_const(),
                left_else.as_const(),
                right_then.as_const(),
                right_else.as_const(),
            )
        {
            // Compare aligned constant-arm ITEs pointwise without expanding either expression.
            return match (op.eval(left_then, right_then), op.eval(left_else, right_else)) {
                (true, true) => Self::constant(cx, true),
                (false, false) => Self::constant(cx, false),
                (true, false) => left_condition.clone(),
                (false, true) => Self::not_bool(cx, left_condition.clone()),
            };
        }

        if matches!(op, SymCmpOp::Ult | SymCmpOp::Ugt | SymCmpOp::Ule | SymCmpOp::Uge) {
            // `(a ^ ite(c, a ^ b, 0)) <= a => ite(c, b, a) <= a`, deferred from XOR simplification.
            if let Some(left) = left.branchless_select_with_arm(cx, &right) {
                return Self::cmp(cx, op, left, right);
            }
            if let Some(right) = right.branchless_select_with_arm(cx, &left) {
                return Self::cmp(cx, op, left, right);
            }
        }

        if let Some(value) = Self::keccak_cmp_small_constant(op, &left, &right) {
            return Self::constant(cx, value);
        }

        match op {
            SymCmpOp::Eq => {
                if let Some(condition) = Self::ite_eq_arm(cx, &left, &right)
                    .or_else(|| Self::ite_eq_arm(cx, &right, &left))
                    .or_else(|| Self::hash_eq_known_preimage(cx, &left, &right))
                    .or_else(|| Self::hash_eq_known_preimage(cx, &right, &left))
                    .or_else(|| Self::address_keccak_eq(cx, &left, &right))
                    .or_else(|| Self::address_keccak_eq(cx, &right, &left))
                {
                    return condition;
                }
                match (left.kind(), right.kind()) {
                    // `a == a => true`.
                    _ if left == right => Self::constant(cx, true),
                    (SymExprKind::Const(left), SymExprKind::Const(right)) => {
                        // `const == const => const`.
                        Self::constant(cx, left == right)
                    }
                    (_, SymExprKind::Const(value)) | (SymExprKind::Const(value), _) => {
                        let word = if left.as_const().is_some() { &right } else { &left };
                        if let Some(condition) = Self::bool_word_eq_const(cx, word, *value) {
                            return condition;
                        }
                        if let Some(known) = word.known_word() {
                            // `known(a) == const => const`.
                            return Self::constant(cx, known == *value);
                        }
                        if let Some(condition) = Self::shifted_word_eq_const(cx, word, *value) {
                            return condition;
                        }
                        Self::ordered_eq(cx, left, right)
                    }
                    (
                        SymExprKind::BinOp(SymBinOp::Add, left_value, left_offset),
                        SymExprKind::BinOp(SymBinOp::Add, right_value, right_offset),
                    ) if left_offset == right_offset && left_offset.as_const().is_some() => {
                        // `a + c == b + c => a == b`, so a common offset on two hashes still
                        // reaches the Keccak rewrite below.
                        Self::eq(cx, left_value.clone(), right_value.clone())
                    }
                    _ if let (
                        Some((left_hash, left_len, left_bytes)),
                        Some((right_hash, right_len, right_bytes)),
                    ) = (
                        Self::collision_resistant_hash_input(&left),
                        Self::collision_resistant_hash_input(&right),
                    ) && left_hash == right_hash =>
                    {
                        if left_len
                            .as_const()
                            .zip(right_len.as_const())
                            .is_some_and(|(left_len, right_len)| left_len != right_len)
                        {
                            // `hash(a) == hash(b) => false` for different input lengths.
                            Self::constant(cx, false)
                        } else if left_bytes.len() == right_bytes.len() {
                            // `hash(a) == hash(b) => len(a) == len(b) && bytes(a) == bytes(b)`.
                            // The bytes compare as words so a nested sha256 or Keccak hash
                            // reaches its rewrite again.
                            let mut conditions =
                                vec![Self::eq(cx, left_len.clone(), right_len.clone())];
                            conditions.extend(Self::bytes_eq(cx, left_bytes, right_bytes));
                            Self::and(cx, conditions)
                        } else {
                            Self::ordered_eq(cx, left, right)
                        }
                    }
                    _ => Self::ordered_eq(cx, left, right),
                }
            }
            // `a < a => false`, `a <= a => true`, and likewise for the other orders.
            _ if left == right => Self::constant(cx, op.eval(U256::ZERO, U256::ZERO)),
            // `const < const => const`.
            _ if let (Some(left), Some(right)) = (left.as_const(), right.as_const()) => {
                Self::constant(cx, op.eval(left, right))
            }
            SymCmpOp::Ult | SymCmpOp::Ugt | SymCmpOp::Ule | SymCmpOp::Uge => {
                // Read the order as `low < high` or `low <= high`.
                let (low, high) = if matches!(op, SymCmpOp::Ult | SymCmpOp::Ule) {
                    (&left, &right)
                } else {
                    (&right, &left)
                };
                // `a < 0`, `MAX < a`, and `a < a & low_mask` are false, while `0 <= a`,
                // `a <= MAX`, and `a & low_mask <= a` are true.
                let strict = matches!(op, SymCmpOp::Ult | SymCmpOp::Ugt);
                let (small, large) = if strict { (high, low) } else { (low, high) };
                if small.as_const().is_some_and(|value| value.is_zero())
                    || large.as_const() == Some(U256::MAX)
                    || low_masked_source_any(small) == Some(large)
                {
                    Self::constant(cx, !strict)
                } else {
                    Self::from_kind(cx, SymBoolExprKind::Cmp(op, left, right))
                }
            }
            SymCmpOp::Slt | SymCmpOp::Sgt => {
                Self::from_kind(cx, SymBoolExprKind::Cmp(op, left, right))
            }
        }
    }

    /// Builds `a == b` with the operands in canonical order.
    fn ordered_eq(cx: &mut SymCx, left: SymExpr, right: SymExpr) -> Self {
        let (left, right) = SymExpr::ordered_commutative_operands(left, right);
        Self::from_kind(cx, SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right))
    }

    pub(crate) fn and(cx: &mut SymCx, values: Vec<Self>) -> Self {
        let mut out = Vec::new();
        for value in values {
            match value.kind() {
                // `true && a => a`.
                SymBoolExprKind::Const(true) => {}
                // `false && a => false`.
                SymBoolExprKind::Const(false) => return Self::constant(cx, false),
                // `(a && b) && c => a && b && c`.
                SymBoolExprKind::And(values) => out.extend(values.iter().cloned()),
                _ => out.push(value),
            }
        }
        if out.is_empty() {
            // `and() => true`.
            Self::constant(cx, true)
        } else if out.len() == 1 {
            // `and(a) => a`.
            out.pop().expect("single item exists")
        } else {
            Self::from_kind(cx, SymBoolExprKind::And(out.into()))
        }
    }

    pub(crate) fn or(cx: &mut SymCx, values: Vec<Self>) -> Self {
        let mut out = Vec::new();
        for value in values {
            match value.kind() {
                // `false || a => a`.
                SymBoolExprKind::Const(false) => {}
                // `true || a => true`.
                SymBoolExprKind::Const(true) => return Self::constant(cx, true),
                _ => out.push(value),
            }
        }
        if out.is_empty() {
            // `or() => false`.
            Self::constant(cx, false)
        } else if out.len() == 1 {
            // `or(a) => a`.
            out.pop().expect("single item exists")
        } else {
            // `a || b => !(!a && !b)`.
            let values = out.into_iter().map(|value| Self::not_bool(cx, value)).collect();
            let and = Self::and(cx, values);
            Self::not_bool(cx, and)
        }
    }

    pub(crate) fn not_bool(cx: &mut SymCx, value: Self) -> Self {
        match value.kind() {
            // `!const => const`.
            SymBoolExprKind::Const(value) => Self::constant(cx, !*value),
            // `!!a => a`.
            SymBoolExprKind::Not(value) => value.clone(),
            _ => Self::from_kind(cx, SymBoolExprKind::Not(value)),
        }
    }

    fn bool_word_eq_const(cx: &mut SymCx, word: &SymExpr, value: U256) -> Option<Self> {
        let SymExprKind::Ite(condition, then_expr, else_expr) = word.kind() else { return None };
        // Whether the word is one when `condition` holds.
        let one_when_true = match (then_expr.as_const()?, else_expr.as_const()?) {
            (then_value, else_value) if then_value == U256::ONE && else_value.is_zero() => true,
            (then_value, else_value) if then_value.is_zero() && else_value == U256::ONE => false,
            _ => return None,
        };
        Some(if value > U256::ONE {
            Self::constant(cx, false)
        } else if (value == U256::ONE) == one_when_true {
            condition.clone()
        } else {
            Self::not_bool(cx, condition.clone())
        })
    }

    /// `a << n == c => a & (MAX >> n) == c >> n`, or false if `c` has one of the low `n` bits set.
    ///
    /// A comparison with zero keeps the shift, by which the solver rules know the guard of a
    /// product with a power of two.
    fn shifted_word_eq_const(cx: &mut SymCx, word: &SymExpr, value: U256) -> Option<Self> {
        let SymExprKind::BinOp(SymBinOp::Shl, shifted, shift) = word.kind() else { return None };
        let shift = shift.as_const().filter(|shift| *shift < U256::from(256))?.to::<usize>();
        if value.is_zero() {
            return None;
        }
        if value.trailing_zeros() < shift {
            return Some(Self::constant(cx, false));
        }
        let mask = SymExpr::constant(cx, U256::MAX >> shift);
        let shifted = SymExpr::binop(cx, SymBinOp::And, shifted.clone(), mask);
        let value = SymExpr::constant(cx, value >> shift);
        Some(Self::eq(cx, shifted, value))
    }

    fn ite_eq_arm(cx: &mut SymCx, conditional: &SymExpr, expected: &SymExpr) -> Option<Self> {
        let SymExprKind::Ite(condition, then_expr, else_expr) = conditional.kind() else {
            return None;
        };
        if then_expr == expected {
            let else_matches =
                ensure_sufficient_stack(|| Self::eq(cx, else_expr.clone(), expected.clone()));
            return Some(Self::or(cx, vec![condition.clone(), else_matches]));
        }
        if else_expr == expected {
            let then_matches =
                ensure_sufficient_stack(|| Self::eq(cx, then_expr.clone(), expected.clone()));
            let condition = Self::not_bool(cx, condition.clone());
            return Some(Self::or(cx, vec![condition, then_matches]));
        }
        if let Some(expected_value) = expected.as_const() {
            let mut cost_cache = HashMap::default();
            let mut remaining = MAX_CONSTANT_ITE_EQ_NODES;
            if Self::constant_ite_eq_unfolded_nodes(conditional, &mut cost_cache, &mut remaining)
                .is_none()
            {
                return Some(Self::ordered_eq(cx, conditional.clone(), expected.clone()));
            }

            let mut cache = HashMap::default();
            let mut remaining = MAX_CONSTANT_ITE_EQ_NODES;
            return Self::constant_ite_eq(
                cx,
                conditional,
                expected_value,
                &mut cache,
                &mut remaining,
            );
        }
        None
    }

    /// Compares a symbolic Keccak or SHA256 hash with a hash of the same function whose preimage
    /// was computed during the run.
    ///
    /// Assuming no collisions, the hashes are equal only when the inputs are equal. A SHA256 hash
    /// also keeps its value as two bounds, which this rewrite leaves alone, since the solver does
    /// not tie the hash to its input otherwise.
    fn hash_eq_known_preimage(cx: &mut SymCx, hash: &SymExpr, known: &SymExpr) -> Option<Self> {
        let value = known.as_const()?;
        let (len, bytes, preimage, sha256) = match hash.kind() {
            SymExprKind::Keccak { len, bytes, .. } => {
                (len.as_const()?, &bytes[..], cx.concrete_keccak_preimage(value)?, false)
            }
            // The first entry of a SHA256 hash is its input length.
            SymExprKind::Hash { algorithm: "sha256", bytes, .. } => {
                (bytes[0].as_const()?, &bytes[1..], cx.concrete_sha256_preimage(value)?, true)
            }
            _ => return None,
        };
        if len != U256::from(preimage.len()) {
            // `hash(a) == hash(b) => false` for different input lengths.
            return Some(Self::constant(cx, false));
        }
        // `hash(a) == hash(b) => bytes(a) == bytes(b)`.
        let mut conditions = Self::bytes_eq(cx, bytes.get(..preimage.len())?, &preimage);
        if sha256 {
            conditions.push(Self::cmp(cx, SymCmpOp::Ule, known.clone(), hash.clone()));
            conditions.push(Self::cmp(cx, SymCmpOp::Ule, hash.clone(), known.clone()));
        }
        Some(Self::and(cx, conditions))
    }

    /// Returns the conditions under which two byte sequences of equal length are equal. 32 bytes
    /// that spell out a word on each side compare as that word, such as a hash in a CREATE2
    /// preimage, and 20 bytes that spell out an address as that address, such as the creator in a
    /// CREATE preimage, both of which may compare by their own preimage in turn. A preimage may
    /// hold a hash many times, so each pair of words is compared once and each condition kept
    /// once. Past `MAX_WORD_EQS` pairs, bytes compare one by one.
    fn bytes_eq(cx: &mut SymCx, left: &[SymExpr], right: &[SymExpr]) -> Vec<Self> {
        const MAX_WORD_EQS: usize = 4096;
        cx.word_eq_depth += 1;
        let mut conditions = Vec::new();
        let mut seen = HashSet::<Self>::default();
        let mut index = 0;
        while index < left.len() {
            let condition = if cx.word_eqs.len() < MAX_WORD_EQS
                && left[index] != right[index]
                && let Some((len, left, right)) = [32, 20].into_iter().find_map(|len| {
                    let left = SymExpr::word_of_bytes(cx, &left[index..], len)?;
                    Some((len, left, SymExpr::word_of_bytes(cx, &right[index..], len)?))
                }) {
                index += len;
                let words = (left, right);
                if let Some(condition) = cx.word_eqs.get(&words) {
                    condition.clone()
                } else {
                    let condition =
                        ensure_sufficient_stack(|| Self::eq(cx, words.0.clone(), words.1.clone()));
                    cx.word_eqs.insert(words, condition.clone());
                    condition
                }
            } else {
                index += 1;
                Self::eq(cx, left[index - 1].clone(), right[index - 1].clone())
            };
            // A nested comparison is a conjunction of its own, which may share conditions.
            match condition.kind() {
                SymBoolExprKind::And(terms) => conditions
                    .extend(terms.iter().filter(|term| seen.insert((*term).clone())).cloned()),
                _ if seen.insert(condition.clone()) => conditions.push(condition),
                _ => {}
            }
        }
        cx.word_eq_depth -= 1;
        if cx.word_eq_depth == 0 {
            cx.word_eqs.clear();
        }
        conditions
    }

    /// Returns the hash kind, input length, and input bytes of a Keccak, sha256, or ripemd160
    /// hash. Keccak keeps the length in its `len` field, while sha256 and ripemd160 store it as
    /// their first `Hash` entry. Other precompile outputs, such as modexp, BLAKE2f with zero
    /// rounds, and ecrecover, collide, so they compare as words.
    fn collision_resistant_hash_input(
        expr: &SymExpr,
    ) -> Option<(&'static str, &SymExpr, &[SymExpr])> {
        match expr.kind() {
            SymExprKind::Keccak { len, bytes, .. } => Some(("keccak256", len, bytes)),
            SymExprKind::Hash {
                algorithm: algorithm @ ("sha256" | "ripemd160"), bytes, ..
            } => bytes.split_first().map(|(len, bytes)| (*algorithm, len, bytes)),
            _ => None,
        }
    }

    /// Compares a word that keeps the low 160 bits of a Keccak hash, such as a CREATE2 address,
    /// with another such word or a constant.
    ///
    /// Assuming no collisions in those bits either, it equals another such word only when the
    /// hashes are equal, and the address of a hash with a recorded concrete preimage only when
    /// the preimages are. No hash has 96 leading zero bits in its address, so a constant below
    /// `2^64` is never such an address. Other constants, such as an address `setUp` deployed to,
    /// are left to the solver.
    fn address_keccak_eq(cx: &mut SymCx, address: &SymExpr, other: &SymExpr) -> Option<Self> {
        let hash = address.address_keccak()?.clone();
        if let Some(other) = other.address_keccak() {
            // `keccak(a) & mask == keccak(b) & mask => keccak(a) == keccak(b)`.
            return Some(Self::eq(cx, hash, other.clone()));
        }
        let other = other.as_const()?;
        if other < U256::ONE << 64 || other >= U256::ONE << 160 {
            // `keccak(a) & mask == c => false` for a `c` no hash address takes.
            return Some(Self::constant(cx, false));
        }
        // `keccak(a) & mask == keccak(b) & mask => keccak(a) == keccak(b)` for a known `b`.
        let known = cx.concrete_address_hash(other)?;
        let known = SymExpr::constant(cx, known);
        Some(Self::eq(cx, hash, known))
    }

    /// Decides an unsigned comparison of a Keccak hash with a constant below `2^64`. No hash is
    /// assumed to be that small, as for the address bits of a hash.
    fn keccak_cmp_small_constant(op: SymCmpOp, left: &SymExpr, right: &SymExpr) -> Option<bool> {
        if matches!(op, SymCmpOp::Slt | SymCmpOp::Sgt) {
            return None;
        }
        let is_small = |value: &U256| *value < U256::ONE << 64;
        // Each hash compares with such a constant as the largest word does.
        match (left.kind(), right.kind()) {
            (SymExprKind::Keccak { .. }, SymExprKind::Const(value)) if is_small(value) => {
                Some(op.eval(U256::MAX, *value))
            }
            (SymExprKind::Const(value), SymExprKind::Keccak { .. }) if is_small(value) => {
                Some(op.eval(*value, U256::MAX))
            }
            _ => None,
        }
    }

    /// Computes a conservative upper bound for the unfolded Boolean result without interning it.
    ///
    /// Cached child costs are deliberately added again at each use. This keeps construction of a
    /// small shared word DAG from creating a Boolean DAG that becomes exponential when a later
    /// consumer traverses occurrences instead of identities.
    fn constant_ite_eq_unfolded_nodes(
        expr: &SymExpr,
        cache: &mut HashMap<SymExpr, Option<usize>>,
        remaining: &mut usize,
    ) -> Option<usize> {
        if let Some(cached) = cache.get(expr) {
            return *cached;
        }
        if *remaining == 0 {
            cache.insert(expr.clone(), None);
            return None;
        }
        *remaining -= 1;

        let result = match expr.kind() {
            SymExprKind::Const(_) => Some(1),
            SymExprKind::Ite(condition, then_expr, else_expr) => {
                let then_nodes = Self::constant_ite_eq_unfolded_nodes(then_expr, cache, remaining)?;
                let else_nodes = Self::constant_ite_eq_unfolded_nodes(else_expr, cache, remaining)?;

                let mut pending = vec![condition];
                let mut condition_nodes = 0usize;
                while let Some(condition) = pending.pop() {
                    condition_nodes = condition_nodes.checked_add(1)?;
                    if condition_nodes > MAX_CONSTANT_ITE_EQ_UNFOLDED_NODES {
                        return None;
                    }
                    match condition.kind() {
                        SymBoolExprKind::Not(value) => pending.push(value),
                        SymBoolExprKind::And(values) => pending.extend(values.iter()),
                        SymBoolExprKind::Const(_) | SymBoolExprKind::Cmp(_, _, _) => {}
                    }
                }

                // Two selected branches and the `or` encoding add at most seven Boolean wrapper
                // occurrences around both children and two occurrences of the condition.
                then_nodes
                    .checked_add(else_nodes)
                    .and_then(|nodes| nodes.checked_add(2 * condition_nodes))
                    .and_then(|nodes| nodes.checked_add(7))
                    .filter(|nodes| *nodes <= MAX_CONSTANT_ITE_EQ_UNFOLDED_NODES)
            }
            _ => None,
        };
        cache.insert(expr.clone(), result);
        result
    }

    fn constant_ite_eq(
        cx: &mut SymCx,
        expr: &SymExpr,
        expected: U256,
        cache: &mut HashMap<SymExpr, Option<Self>>,
        remaining: &mut usize,
    ) -> Option<Self> {
        if let Some(cached) = cache.get(expr) {
            return cached.clone();
        }
        if *remaining == 0 {
            cache.insert(expr.clone(), None);
            return None;
        }
        *remaining -= 1;

        let result = match expr.kind() {
            SymExprKind::Const(value) => Some(Self::constant(cx, *value == expected)),
            SymExprKind::Ite(condition, then_expr, else_expr) => {
                let condition = condition.clone();
                let then_matches = Self::constant_ite_eq(cx, then_expr, expected, cache, remaining);
                let else_matches = Self::constant_ite_eq(cx, else_expr, expected, cache, remaining);
                then_matches.zip(else_matches).map(|(then_matches, else_matches)| {
                    let then_selected = Self::and_ite_branch(cx, condition.clone(), then_matches);
                    let condition = Self::not_bool(cx, condition);
                    let else_selected = Self::and_ite_branch(cx, condition, else_matches);
                    Self::or(cx, vec![then_selected, else_selected])
                })
            }
            _ => None,
        };
        cache.insert(expr.clone(), result.clone());
        result
    }

    /// Builds one selected ITE branch without flattening a cached child conjunction.
    ///
    /// Flattening here makes a linear ITE chain retain conjunctions of lengths `1..n` in the
    /// per-call cache. Keeping this pair binary preserves the shared DAG and leaves flattening to
    /// solver constraint normalization, where only the final expression is expanded.
    fn and_ite_branch(cx: &mut SymCx, condition: Self, branch: Self) -> Self {
        match (condition.as_const(), branch.as_const()) {
            (Some(false), _) | (_, Some(false)) => Self::constant(cx, false),
            (Some(true), _) => branch,
            (_, Some(true)) => condition,
            _ if condition == branch => condition,
            _ => Self::from_kind(cx, SymBoolExprKind::And(vec![condition, branch].into())),
        }
    }

    pub(crate) fn as_const(&self) -> Option<bool> {
        match self.kind() {
            SymBoolExprKind::Const(value) => Some(*value),
            _ => None,
        }
    }

    pub(in crate::runtime) fn zero_check_operand(&self) -> Option<&SymExpr> {
        match self.kind() {
            SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right)
                if right.as_const().is_some_and(|value| value.is_zero()) =>
            {
                Some(left)
            }
            _ => None,
        }
    }

    /// Returns whether this is the zero check of `operand`. `normalize_cmp_for_solver` rewrites the
    /// zero checks `a - b == 0` and `a ^ b == 0` to `a == b`, with a constant operand on the right,
    /// so either order can occur.
    pub(in crate::runtime) fn is_zero_check_of(&self, operand: &SymExpr) -> bool {
        if self.zero_check_operand() == Some(operand) {
            return true;
        }
        if let SymExprKind::BinOp(SymBinOp::Sub | SymBinOp::Xor, a, b) = operand.kind()
            && let SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right) = self.kind()
        {
            return (left == a && right == b) || (left == b && right == a);
        }
        false
    }

    pub(in crate::runtime::expr) fn facts(&self) -> ExprFacts {
        self.kind.memo().facts
    }

    pub(crate) fn contains_keccak(&self) -> bool {
        self.facts().contains_keccak()
    }

    pub(crate) fn contains_gasleft(&self) -> bool {
        self.facts().contains_gasleft()
    }

    pub(crate) fn contains_udiv(&self) -> bool {
        self.facts().contains_udiv()
    }

    /// Returns whether evaluating this condition depends on any symbolic variable or array.
    pub(crate) fn has_eval_vars(&self) -> bool {
        self.facts().has_eval_vars()
    }

    /// Like [`SymExpr::contains_var`].
    pub(in crate::runtime::expr) fn contains_var(&self) -> bool {
        self.facts().contains_var()
    }

    /// Returns whether a word node is [`SymExprKind::is_hard_arith`].
    pub(crate) fn contains_hard_arith(&self) -> bool {
        self.facts().contains_hard_arith()
    }

    /// Returns whether a word node is a non-Keccak `Hash`.
    pub(crate) fn contains_symbolic_hash(&self) -> bool {
        self.facts().contains_symbolic_hash()
    }

    /// Returns whether a conjunct or negated conjunct equates a variable with a nonzero constant,
    /// which the solver passes substitute on a path that assumes it. Each distinct node is
    /// visited once, so shared subconditions do not make the walk exponential.
    pub(crate) fn equates_var_with_nonzero_const(&self) -> bool {
        let mut visited = HashSet::<&Self>::default();
        let mut pending = vec![self];
        while let Some(expr) = pending.pop() {
            if !visited.insert(expr) {
                continue;
            }
            match expr.kind() {
                SymBoolExprKind::Const(_) => {}
                SymBoolExprKind::Not(value) => pending.push(value),
                SymBoolExprKind::And(values) => pending.extend(values.iter()),
                SymBoolExprKind::Cmp(op, left, right) => {
                    if *op == SymCmpOp::Eq
                        && [(left, right), (right, left)].into_iter().any(|(var, value)| {
                            matches!(var.kind(), SymExprKind::Var(_))
                                && value.as_const().is_some_and(|value| !value.is_zero())
                        })
                    {
                        return true;
                    }
                }
            }
        }
        false
    }

    pub(crate) fn implies_unsigned_less_or_equal(
        &self,
        expected: bool,
        left: &SymExpr,
        right: &SymExpr,
        remaining: &mut usize,
    ) -> bool {
        if left == right {
            return true;
        }
        let Some(next) = remaining.checked_sub(1) else { return false };
        *remaining = next;

        match self.kind() {
            SymBoolExprKind::Not(value) => {
                value.implies_unsigned_less_or_equal(!expected, left, right, remaining)
            }
            SymBoolExprKind::And(values) if expected => values
                .iter()
                .any(|value| value.implies_unsigned_less_or_equal(true, left, right, remaining)),
            SymBoolExprKind::Cmp(op, fact_left, fact_right) => {
                let direct = fact_left == left && fact_right == right;
                let swapped = fact_right == left && fact_left == right;
                match op {
                    SymCmpOp::Ult | SymCmpOp::Ule => (expected && direct) || (!expected && swapped),
                    SymCmpOp::Uge | SymCmpOp::Ugt => (expected && swapped) || (!expected && direct),
                    SymCmpOp::Eq if expected => {
                        direct
                            || swapped
                            || self.zero_words().into_iter().any(|word| {
                                word.bool_word_condition().is_some_and(|condition| {
                                    condition.implies_unsigned_less_or_equal(
                                        false, left, right, remaining,
                                    )
                                })
                            })
                    }
                    // A word that is not zero is at least one.
                    SymCmpOp::Eq => {
                        left.as_const() == Some(U256::ONE)
                            && [(fact_left, fact_right), (fact_right, fact_left)].into_iter().any(
                                |(word, zero)| {
                                    word == right
                                        && zero.as_const().is_some_and(|zero| zero.is_zero())
                                },
                            )
                    }
                    SymCmpOp::Slt | SymCmpOp::Sgt => false,
                }
            }
            SymBoolExprKind::Const(_) | SymBoolExprKind::And(_) => false,
        }
    }

    pub(crate) fn forces_expr_const_with_context(
        &self,
        expr: &SymExpr,
        context: &[Self],
    ) -> Option<U256> {
        match self.kind() {
            SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right) => {
                left.equality_forces_const(right.as_const()?, expr, context)
            }
            SymBoolExprKind::Not(value) => match value.kind() {
                SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right)
                    if right.as_const().is_some_and(|value| value.is_zero()) =>
                {
                    left.nonzero_forces_const(expr, context)
                }
                SymBoolExprKind::Not(value) => value.forces_expr_const_with_context(expr, context),
                _ => None,
            },
            SymBoolExprKind::And(values) => {
                values.iter().find_map(|value| value.forces_expr_const_with_context(expr, context))
            }
            _ => None,
        }
    }

    /// Returns the constant upper bound that this condition puts on `expr` where it is `expected`.
    /// The operands of ORs count against `remaining`.
    pub(crate) fn upper_bound(
        &self,
        expected: bool,
        expr: &SymExpr,
        remaining: &mut usize,
    ) -> Option<U256> {
        match self.kind() {
            SymBoolExprKind::Const(_) => None,
            SymBoolExprKind::Not(value) => value.upper_bound(!expected, expr, remaining),
            SymBoolExprKind::And(values) if expected => {
                values.iter().filter_map(|value| value.upper_bound(true, expr, remaining)).min()
            }
            SymBoolExprKind::And(_) => None,
            SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right) => {
                if !expected {
                    return None;
                }
                if left == expr
                    && let Some(value) = right.as_const()
                {
                    return Some(value);
                }
                if right == expr
                    && let Some(value) = left.as_const()
                {
                    return Some(value);
                }
                self.zero_words()
                    .into_iter()
                    .filter_map(|word| {
                        *remaining = remaining.checked_sub(1)?;
                        if word == expr {
                            return Some(U256::ZERO);
                        }
                        word.bool_word_condition()?.upper_bound(false, expr, remaining)
                    })
                    .min()
            }
            SymBoolExprKind::Cmp(op, left, right) => {
                let (small, large, strict) = op.unsigned_order(left, right)?;
                // `!(a < b)` is `b <= a`, and `!(a <= b)` is `b < a`.
                let (small, large, strict) =
                    if expected { (small, large, strict) } else { (large, small, !strict) };
                // A strict bound `expr < k` is `expr <= k - 1`, and no word is below zero.
                let bound = large.as_const()?.checked_sub(U256::from(strict))?;
                if small == expr {
                    return Some(bound);
                }
                // `expr + k <= bound` bounds `expr` too where the sum does not wrap.
                let SymExprKind::BinOp(SymBinOp::Add, word, offset) = small.kind() else {
                    return None;
                };
                let offset = offset.as_const()?;
                (word == expr && word.unsigned_bits() < 256 && offset.bit_len() < 256)
                    .then(|| bound.saturating_sub(offset))
            }
        }
    }

    /// Returns words that are zero where this comparison of an OR with zero holds, if the OR joins
    /// a few checks, such as `or(xor(a, b), gt(size, 32))`. An OR of more operands usually puts the
    /// bytes of a word together, so only some of its operands are returned.
    fn zero_words(&self) -> Vec<&SymExpr> {
        let mut words = Vec::new();
        if let SymBoolExprKind::Cmp(SymCmpOp::Eq, word, zero) = self.kind()
            && zero.as_const().is_some_and(|zero| zero.is_zero())
        {
            let mut operand = Some(word);
            let mut next = 0;
            while let Some(word) = operand
                && words.len() < MAX_JOINED_CHECKS
            {
                if let SymExprKind::BinOp(SymBinOp::Or, left, right) = word.kind() {
                    words.extend([left, right]);
                }
                operand = words.get(next).copied();
                next += 1;
            }
        }
        words
    }

    pub(crate) fn eval_model<M: SymbolicModelLookup + ?Sized>(
        &self,
        model: &M,
    ) -> Result<bool, SymbolicError> {
        ModelEvaluator::new().eval_bool(model, self)
    }

    pub(crate) fn eval_model_if_complete<M: SymbolicModelLookup + ?Sized>(
        &self,
        model: &M,
    ) -> Result<Option<bool>, SymbolicError> {
        if let Some(value) = self.as_const() {
            return Ok(Some(value));
        }
        let mut arrays = HashMap::default();
        self.collect_arrays(&mut arrays);
        if self.eval_vars().iter().all(|&var| model.contains_name(var))
            && arrays.keys().copied().all(|array| model.contains_array(array))
        {
            self.eval_model(model).map(Some)
        } else {
            Ok(None)
        }
    }

    /// Visits each distinct word expression once, in depth-first, left-to-right order.
    pub(crate) fn visit_exprs<B>(
        &self,
        visitor: &mut impl FnMut(&SymExpr) -> ControlFlow<B>,
    ) -> ControlFlow<B> {
        visit_unique(std::iter::empty(), std::iter::once(self), visitor)
    }

    /// Returns whether any word node satisfies `visitor`, visiting each distinct node once.
    pub(crate) fn visit_bool(&self, mut visitor: impl FnMut(&SymExpr) -> bool) -> bool {
        self.visit_exprs(&mut |expr| {
            if visitor(expr) { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        })
        .is_break()
    }

    /// Rewrites each distinct Boolean node once in bottom-up order.
    ///
    /// The folder must return the same result for every occurrence of one hash-consed node.
    pub(crate) fn fold(
        &self,
        cx: &mut SymCx,
        folder: &mut impl FnMut(&mut SymCx, Self) -> Self,
    ) -> Self {
        let mut folded = HashMap::default();
        self.fold_cached(cx, folder, &mut folded)
    }

    fn fold_cached<'a>(
        &'a self,
        cx: &mut SymCx,
        folder: &mut impl FnMut(&mut SymCx, Self) -> Self,
        folded: &mut HashMap<&'a Self, Self>,
    ) -> Self {
        if let Some(expr) = folded.get(self) {
            return expr.clone();
        }

        let expr = ensure_sufficient_stack(|| match self.kind() {
            SymBoolExprKind::Const(_) => self.clone(),
            SymBoolExprKind::Not(value) => {
                let value = value.fold_cached(cx, folder, folded);
                Self::not_bool(cx, value)
            }
            SymBoolExprKind::And(values) => {
                let values =
                    values.iter().map(|value| value.fold_cached(cx, folder, folded)).collect();
                Self::and(cx, values)
            }
            SymBoolExprKind::Cmp(op, left, right) => {
                Self::cmp(cx, *op, left.clone(), right.clone())
            }
        });
        let expr = folder(cx, expr);
        folded.insert(self, expr.clone());
        expr
    }

    /// Rewrites each distinct word node once while rebuilding this Boolean expression.
    ///
    /// The folder must return the same result for every occurrence of one hash-consed node.
    pub(crate) fn fold_exprs(
        &self,
        cx: &mut SymCx,
        folder: &mut impl FnMut(&mut SymCx, SymExpr) -> SymExpr,
    ) -> Self {
        let mut folded = ExpressionFoldCache::default();
        self.fold_exprs_cached(cx, folder, &mut folded)
    }

    pub(in crate::runtime::expr) fn fold_exprs_cached<'a>(
        &'a self,
        cx: &mut SymCx,
        folder: &mut impl FnMut(&mut SymCx, SymExpr) -> SymExpr,
        folded: &mut ExpressionFoldCache<'a>,
    ) -> Self {
        if let Some(expr) = folded.bools.get(self) {
            return expr.clone();
        }

        let expr = ensure_sufficient_stack(|| match self.kind() {
            SymBoolExprKind::Const(_) => self.clone(),
            SymBoolExprKind::Not(value) => {
                let value = value.fold_exprs_cached(cx, folder, folded);
                Self::not_bool(cx, value)
            }
            SymBoolExprKind::And(values) => {
                let values = values
                    .iter()
                    .map(|value| value.fold_exprs_cached(cx, folder, folded))
                    .collect();
                Self::and(cx, values)
            }
            SymBoolExprKind::Cmp(op, left, right) => {
                let left = left.fold_cached(cx, folder, folded);
                let right = right.fold_cached(cx, folder, folded);
                Self::cmp(cx, *op, left, right)
            }
        });
        folded.bools.insert(self, expr.clone());
        expr
    }

    pub(crate) fn cmp_word_expr(
        cx: &mut SymCx,
        op: SymCmpOp,
        word: &SymExpr,
        expr: SymExpr,
    ) -> Self {
        Self::cmp(cx, op, word.clone(), expr)
    }

    pub(crate) fn not(self, cx: &mut SymCx) -> Self {
        Self::not_bool(cx, self)
    }

    /// Adds the variables, `gasleft` values, and hashes of this condition to `vars`, in the order
    /// of [`visit_unique`].
    pub(crate) fn collect_vars(&self, vars: &mut SymbolicVars) {
        let cached = self.kind.memo().vars.get_or_init(|| {
            let mut vars = SymbolicVars::default();
            // Subexpressions without such leaves are skipped without being visited.
            let _ = visit_unique_nodes::<()>(
                std::iter::empty(),
                std::iter::once(self),
                true,
                |expr| expr.contains_var() || expr.contains_gasleft(),
                |expr| expr.contains_var() || expr.contains_gasleft(),
                |expr| {
                    vars.extend(expr.kind().get_var());
                    ControlFlow::Continue(())
                },
            );
            vars.into_iter().collect()
        });
        vars.extend(cached.iter().copied());
    }

    pub(crate) fn collect_eval_vars(&self, vars: &mut SymbolicVars) {
        vars.extend(self.eval_vars().iter().copied());
    }

    /// Returns the variables that evaluating this condition reads, in the order of
    /// [`visit_unique`].
    fn eval_vars(&self) -> &[Symbol] {
        self.kind.memo().eval_vars.get_or_init(|| {
            let mut vars = SymbolicVars::default();
            collect_unique_eval_vars(std::iter::empty(), std::iter::once(self), &mut vars);
            vars.into_iter().collect()
        })
    }

    pub(crate) fn contains_array_select(&self) -> bool {
        self.facts().contains_array_select()
    }

    pub(crate) fn collect_arrays(&self, arrays: &mut HashMap<Symbol, bool>) {
        if !self.contains_array_select() {
            return;
        }
        let _ = self.visit_exprs::<()>(&mut |expr| {
            if let SymExprKind::ArraySelect { array, is_byte, .. } = expr.kind() {
                arrays.entry(*array).or_insert(*is_byte);
            }
            ControlFlow::Continue(())
        });
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SymCmpOp {
    Eq,
    Ult,
    Ugt,
    Ule,
    Uge,
    Slt,
    Sgt,
}

impl SymCmpOp {
    pub(crate) const fn smt(self) -> &'static str {
        match self {
            Self::Eq => "=",
            Self::Ult => "bvult",
            Self::Ugt => "bvugt",
            Self::Ule => "bvule",
            Self::Uge => "bvuge",
            Self::Slt => "bvslt",
            Self::Sgt => "bvsgt",
        }
    }

    pub(crate) fn eval(self, left: U256, right: U256) -> bool {
        match self {
            Self::Eq => left == right,
            Self::Ult => left < right,
            Self::Ugt => left > right,
            Self::Ule => left <= right,
            Self::Uge => left >= right,
            Self::Slt => I256::from_raw(left) < I256::from_raw(right),
            Self::Sgt => I256::from_raw(left) > I256::from_raw(right),
        }
    }

    /// Returns `(small, large, strict)` for an unsigned order comparison of `left` and `right`.
    pub(crate) const fn unsigned_order<'a>(
        self,
        left: &'a SymExpr,
        right: &'a SymExpr,
    ) -> Option<(&'a SymExpr, &'a SymExpr, bool)> {
        match self {
            Self::Ult => Some((left, right, true)),
            Self::Ugt => Some((right, left, true)),
            Self::Ule => Some((left, right, false)),
            Self::Uge => Some((right, left, false)),
            Self::Eq | Self::Slt | Self::Sgt => None,
        }
    }
}

/// Visits reachable word nodes in depth-first, left-to-right order until the visitor breaks.
///
/// Expressions are hash-consed DAGs, so each distinct node is visited once. A tree walk would
/// revisit shared subexpressions, which grows exponentially along chains such as nested hashes.
pub(crate) fn visit_unique<'a, B>(
    words: impl IntoIterator<Item = &'a SymExpr>,
    conditions: impl IntoIterator<Item = &'a SymBoolExpr>,
    visitor: impl FnMut(&SymExpr) -> ControlFlow<B>,
) -> ControlFlow<B> {
    visit_unique_nodes(words, conditions, true, |_| true, |_| true, visitor)
}

/// Like [`visit_unique`], but visits `Keccak` and `Hash` nodes without their preimage bytes, as
/// the SMT writer sees them.
pub(crate) fn visit_unique_solver<'a, B>(
    words: impl IntoIterator<Item = &'a SymExpr>,
    conditions: impl IntoIterator<Item = &'a SymBoolExpr>,
    visitor: impl FnMut(&SymExpr) -> ControlFlow<B>,
) -> ControlFlow<B> {
    visit_unique_nodes(words, conditions, false, |_| true, |_| true, visitor)
}

/// Adds the variables that evaluating the expressions reads to `vars`, in the order of
/// [`visit_unique`]. Subexpressions without such variables are skipped without being visited.
pub(crate) fn collect_unique_eval_vars<'a>(
    words: impl IntoIterator<Item = &'a SymExpr>,
    conditions: impl IntoIterator<Item = &'a SymBoolExpr>,
    vars: &mut SymbolicVars,
) {
    let _ = visit_unique_nodes::<()>(
        words,
        conditions,
        true,
        SymExpr::has_eval_vars,
        SymBoolExpr::has_eval_vars,
        |expr| {
            vars.extend(expr.kind().get_eval_var());
            ControlFlow::Continue(())
        },
    );
}

/// Walks the DAG like [`visit_unique`], skipping nodes, and their operands, for which `enter_word`
/// or `enter_bool` returns false.
fn visit_unique_nodes<'a, B>(
    words: impl IntoIterator<Item = &'a SymExpr>,
    conditions: impl IntoIterator<Item = &'a SymBoolExpr>,
    hash_bytes: bool,
    enter_word: impl Fn(&SymExpr) -> bool,
    enter_bool: impl Fn(&SymBoolExpr) -> bool,
    mut visitor: impl FnMut(&SymExpr) -> ControlFlow<B>,
) -> ControlFlow<B> {
    enum Node<'a> {
        Word(&'a SymExpr),
        Bool(&'a SymBoolExpr),
    }

    let mut pending = conditions.into_iter().map(Node::Bool).collect::<Vec<_>>();
    pending.reverse();
    let word_start = pending.len();
    pending.extend(words.into_iter().map(Node::Word));
    pending[word_start..].reverse();
    let mut visited_bools = HashSet::<&SymBoolExpr>::default();
    let mut visited_words = HashSet::<&SymExpr>::default();
    while let Some(node) = pending.pop() {
        match node {
            Node::Bool(expr) => {
                if !enter_bool(expr) || !visited_bools.insert(expr) {
                    continue;
                }
                match expr.kind() {
                    SymBoolExprKind::Const(_) => {}
                    SymBoolExprKind::Not(value) => pending.push(Node::Bool(value)),
                    SymBoolExprKind::And(values) => {
                        pending.extend(values.iter().rev().map(Node::Bool));
                    }
                    SymBoolExprKind::Cmp(_, left, right) => {
                        pending.push(Node::Word(right));
                        pending.push(Node::Word(left));
                    }
                }
            }
            Node::Word(expr) => {
                if !enter_word(expr) || !visited_words.insert(expr) {
                    continue;
                }
                visitor(expr)?;
                match expr.kind() {
                    SymExprKind::Const(_) | SymExprKind::Var(_) | SymExprKind::GasLeft(_) => {}
                    SymExprKind::Keccak { .. } | SymExprKind::Hash { .. } if !hash_bytes => {}
                    SymExprKind::Keccak { len, bytes, .. } => {
                        pending.extend(bytes.iter().rev().map(Node::Word));
                        pending.push(Node::Word(len));
                    }
                    SymExprKind::Hash { bytes, .. } => {
                        pending.extend(bytes.iter().rev().map(Node::Word));
                    }
                    SymExprKind::ArraySelect { index, .. } => pending.push(Node::Word(index)),
                    SymExprKind::Not(value) => pending.push(Node::Word(value)),
                    SymExprKind::BinOp(_, left, right) => {
                        pending.push(Node::Word(right));
                        pending.push(Node::Word(left));
                    }
                    SymExprKind::TernOp(_, left, right, modulus) => {
                        pending.push(Node::Word(modulus));
                        pending.push(Node::Word(right));
                        pending.push(Node::Word(left));
                    }
                    SymExprKind::Ite(condition, left, right) => {
                        pending.push(Node::Word(right));
                        pending.push(Node::Word(left));
                        pending.push(Node::Bool(condition));
                    }
                }
            }
        }
    }
    ControlFlow::Continue(())
}
