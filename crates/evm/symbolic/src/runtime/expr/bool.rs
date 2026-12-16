use super::{hashcons::HashConsed, *};

/// Bounds both the number of distinct word nodes inspected by constant-ITE equality expansion and
/// the unfolded size of the Boolean expression it could produce.
const MAX_CONSTANT_ITE_EQ_NODES: usize = 128;
const MAX_CONSTANT_ITE_EQ_UNFOLDED_NODES: usize = 8 * 1024;

#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct SymBoolExpr {
    pub(in crate::runtime::expr) kind: HashConsed<SymBoolExprKind>,
}

impl fmt::Debug for SymBoolExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.kind().fmt(f)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(in crate::runtime) enum SymBoolExprKind {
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

    pub(in crate::runtime) fn kind(&self) -> &SymBoolExprKind {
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
                    (_, SymExprKind::Const(right_value)) => {
                        if let Some(condition) = Self::bool_word_eq_const(cx, &left, *right_value) {
                            return condition;
                        }
                        if let Some(left_value) = left.known_word() {
                            // `known(a) == const => const`.
                            return Self::constant(cx, left_value == *right_value);
                        }
                        // `a == b => ordered(a, b)`.
                        let (left, right) = SymExpr::ordered_commutative_operands(left, right);
                        Self::from_kind(cx, SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right))
                    }
                    (SymExprKind::Const(left_value), _) => {
                        if let Some(condition) = Self::bool_word_eq_const(cx, &right, *left_value) {
                            return condition;
                        }
                        if let Some(right_value) = right.known_word() {
                            // `const == known(a) => const`.
                            return Self::constant(cx, *left_value == right_value);
                        }
                        // `a == b => ordered(a, b)`.
                        let (left, right) = SymExpr::ordered_commutative_operands(left, right);
                        Self::from_kind(cx, SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right))
                    }
                    (
                        SymExprKind::BinOp(SymBinOp::Add, left_value, left_offset),
                        SymExprKind::BinOp(SymBinOp::Add, right_value, right_offset),
                    ) if left_offset == right_offset && left_offset.as_const().is_some() => {
                        // `a + c == b + c => a == b`, so a common offset on two hashes still
                        // reaches the Keccak rewrite below.
                        Self::eq(cx, left_value.clone(), right_value.clone())
                    }
                    (
                        SymExprKind::Keccak { len: left_len, .. },
                        SymExprKind::Keccak { len: right_len, .. },
                    ) if left_len
                        .as_const()
                        .zip(right_len.as_const())
                        .is_some_and(|(left_len, right_len)| left_len != right_len) =>
                    {
                        // `keccak(a) == keccak(b) => false` for different input lengths.
                        Self::constant(cx, false)
                    }
                    (
                        SymExprKind::Keccak { len: left_len, bytes: left_bytes, .. },
                        SymExprKind::Keccak { len: right_len, bytes: right_bytes, .. },
                    ) if left_bytes.len() == right_bytes.len() => {
                        // `keccak(a) == keccak(b) => len(a) == len(b) && bytes(a) == bytes(b)`.
                        let mut conditions =
                            vec![Self::eq(cx, left_len.clone(), right_len.clone())];
                        conditions.extend(Self::bytes_eq(cx, left_bytes, right_bytes));
                        Self::and(cx, conditions)
                    }
                    (
                        SymExprKind::Hash { algorithm: left_algorithm, bytes: left_bytes, .. },
                        SymExprKind::Hash {
                            algorithm: right_algorithm, bytes: right_bytes, ..
                        },
                    ) if left_algorithm == right_algorithm
                        && matches!(*left_algorithm, "sha256" | "ripemd160")
                        && left_bytes[0]
                            .as_const()
                            .zip(right_bytes[0].as_const())
                            .is_some_and(|(left_len, right_len)| left_len != right_len) =>
                    {
                        // `hash(a) == hash(b) => false` for different input lengths.
                        Self::constant(cx, false)
                    }
                    (
                        SymExprKind::Hash { algorithm: left_algorithm, bytes: left_bytes, .. },
                        SymExprKind::Hash {
                            algorithm: right_algorithm, bytes: right_bytes, ..
                        },
                    ) if left_algorithm == right_algorithm
                        && matches!(*left_algorithm, "sha256" | "ripemd160")
                        && left_bytes.len() == right_bytes.len() =>
                    {
                        // `hash(a) == hash(b) => len(a) == len(b) && bytes(a) == bytes(b)` for
                        // collision-resistant hashes, whose first entry is the input length. Other
                        // precompile outputs, such as modexp, BLAKE2f with zero rounds, and
                        // ecrecover, collide, so they compare as words. The bytes compare as words
                        // so a nested sha256 or Keccak hash reaches its rewrite again.
                        let mut conditions =
                            vec![Self::eq(cx, left_bytes[0].clone(), right_bytes[0].clone())];
                        conditions.extend(Self::bytes_eq(cx, &left_bytes[1..], &right_bytes[1..]));
                        Self::and(cx, conditions)
                    }
                    _ => {
                        // `a == b => ordered(a, b)`.
                        let (left, right) = SymExpr::ordered_commutative_operands(left, right);
                        Self::from_kind(cx, SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right))
                    }
                }
            }
            SymCmpOp::Ult => match (left.kind(), right.kind()) {
                // `a < a => false`.
                _ if left == right => Self::constant(cx, false),
                (SymExprKind::Const(left), SymExprKind::Const(right)) => {
                    // `const < const => const`.
                    Self::constant(cx, op.eval(*left, *right))
                }
                // `a < 0 => false`.
                (_, SymExprKind::Const(value)) if value.is_zero() => Self::constant(cx, false),
                // `MAX < a => false`.
                (SymExprKind::Const(value), _) if *value == U256::MAX => Self::constant(cx, false),
                // `a < a & low_mask => false`.
                _ if low_masked_source_any(&right) == Some(&left) => Self::constant(cx, false),
                _ => Self::from_kind(cx, SymBoolExprKind::Cmp(op, left, right)),
            },
            SymCmpOp::Ugt => match (left.kind(), right.kind()) {
                // `a > a => false`.
                _ if left == right => Self::constant(cx, false),
                (SymExprKind::Const(left), SymExprKind::Const(right)) => {
                    // `const > const => const`.
                    Self::constant(cx, op.eval(*left, *right))
                }
                // `0 > a => false`.
                (SymExprKind::Const(value), _) if value.is_zero() => Self::constant(cx, false),
                // `a > MAX => false`.
                (_, SymExprKind::Const(value)) if *value == U256::MAX => Self::constant(cx, false),
                // `a & low_mask > a => false`.
                _ if low_masked_source_any(&left) == Some(&right) => Self::constant(cx, false),
                _ => Self::from_kind(cx, SymBoolExprKind::Cmp(op, left, right)),
            },
            SymCmpOp::Ule => match (left.kind(), right.kind()) {
                // `a <= a => true`.
                _ if left == right => Self::constant(cx, true),
                (SymExprKind::Const(left), SymExprKind::Const(right)) => {
                    // `const <= const => const`.
                    Self::constant(cx, op.eval(*left, *right))
                }
                // `0 <= a => true`.
                (SymExprKind::Const(value), _) if value.is_zero() => Self::constant(cx, true),
                // `a <= MAX => true`.
                (_, SymExprKind::Const(value)) if *value == U256::MAX => Self::constant(cx, true),
                // `a & low_mask <= a => true`.
                _ if low_masked_source_any(&left) == Some(&right) => Self::constant(cx, true),
                _ => Self::from_kind(cx, SymBoolExprKind::Cmp(op, left, right)),
            },
            SymCmpOp::Uge => match (left.kind(), right.kind()) {
                // `a >= a => true`.
                _ if left == right => Self::constant(cx, true),
                (SymExprKind::Const(left), SymExprKind::Const(right)) => {
                    // `const >= const => const`.
                    Self::constant(cx, op.eval(*left, *right))
                }
                // `a >= 0 => true`.
                (_, SymExprKind::Const(value)) if value.is_zero() => Self::constant(cx, true),
                // `MAX >= a => true`.
                (SymExprKind::Const(value), _) if *value == U256::MAX => Self::constant(cx, true),
                // `a >= a & low_mask => true`.
                _ if low_masked_source_any(&right) == Some(&left) => Self::constant(cx, true),
                _ => Self::from_kind(cx, SymBoolExprKind::Cmp(op, left, right)),
            },
            SymCmpOp::Slt | SymCmpOp::Sgt => match (left.kind(), right.kind()) {
                // `a <s a => false`, `a >s a => false`.
                _ if left == right => Self::constant(cx, false),
                (SymExprKind::Const(left), SymExprKind::Const(right)) => {
                    // `const <s const => const`.
                    Self::constant(cx, op.eval(*left, *right))
                }
                _ => Self::from_kind(cx, SymBoolExprKind::Cmp(op, left, right)),
            },
        }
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
        match (then_expr.as_const(), else_expr.as_const()) {
            (Some(then_value), Some(else_value))
                if then_value == U256::ONE && else_value.is_zero() =>
            {
                Some(if value.is_zero() {
                    Self::not_bool(cx, condition.clone())
                } else if value == U256::ONE {
                    condition.clone()
                } else {
                    Self::constant(cx, false)
                })
            }
            (Some(then_value), Some(else_value))
                if then_value.is_zero() && else_value == U256::ONE =>
            {
                Some(if value.is_zero() {
                    condition.clone()
                } else if value == U256::ONE {
                    Self::not_bool(cx, condition.clone())
                } else {
                    Self::constant(cx, false)
                })
            }
            _ => None,
        }
    }

    fn ite_eq_arm(cx: &mut SymCx, conditional: &SymExpr, expected: &SymExpr) -> Option<Self> {
        let SymExprKind::Ite(condition, then_expr, else_expr) = conditional.kind() else {
            return None;
        };
        if then_expr == expected {
            let else_matches = Self::eq(cx, else_expr.clone(), expected.clone());
            return Some(Self::or(cx, vec![condition.clone(), else_matches]));
        }
        if else_expr == expected {
            let then_matches = Self::eq(cx, then_expr.clone(), expected.clone());
            let condition = Self::not_bool(cx, condition.clone());
            return Some(Self::or(cx, vec![condition, then_matches]));
        }
        if let Some(expected_value) = expected.as_const() {
            let mut cost_cache = HashMap::default();
            let mut remaining = MAX_CONSTANT_ITE_EQ_NODES;
            if Self::constant_ite_eq_unfolded_nodes(conditional, &mut cost_cache, &mut remaining)
                .is_none()
            {
                let (left, right) =
                    SymExpr::ordered_commutative_operands(conditional.clone(), expected.clone());
                return Some(Self::from_kind(cx, SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right)));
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
    /// preimage, which may compare by its own preimage in turn. Since a preimage may hold a hash
    /// many times, which compares it as many times, that nesting is bounded in depth and in the
    /// words one comparison and those it nests compare; past either bound, bytes compare one by
    /// one.
    fn bytes_eq(cx: &mut SymCx, left: &[SymExpr], right: &[SymExpr]) -> Vec<Self> {
        const MAX_WORD_EQ_DEPTH: usize = 4;
        const WORD_EQ_BUDGET: usize = 32;
        if cx.word_eq_depth == 0 {
            cx.word_eq_budget = WORD_EQ_BUDGET;
        }
        let words = cx.word_eq_depth < MAX_WORD_EQ_DEPTH;
        cx.word_eq_depth += 1;
        let mut conditions = Vec::new();
        let mut index = 0;
        while index < left.len() {
            if words
                && cx.word_eq_budget > 0
                && left[index] != right[index]
                && let Some(left) = SymExpr::word_of_bytes(cx, &left[index..])
                && let Some(right) = SymExpr::word_of_bytes(cx, &right[index..])
            {
                cx.word_eq_budget -= 1;
                conditions.push(Self::eq(cx, left, right));
                index += 32;
            } else {
                conditions.push(Self::eq(cx, left[index].clone(), right[index].clone()));
                index += 1;
            }
        }
        cx.word_eq_depth -= 1;
        conditions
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
        let known = cx.concrete_keccak_with_address(other)?;
        let known = SymExpr::constant(cx, known);
        Some(Self::eq(cx, hash, known))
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
                match (then_matches, else_matches) {
                    (Some(then_matches), Some(else_matches)) => {
                        let then_selected =
                            Self::and_ite_branch(cx, condition.clone(), then_matches);
                        let condition = Self::not_bool(cx, condition);
                        let else_selected = Self::and_ite_branch(cx, condition, else_matches);
                        Some(Self::or(cx, vec![then_selected, else_selected]))
                    }
                    _ => None,
                }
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

    pub(crate) fn contains_keccak(&self) -> bool {
        self.visit_bool(|expr| matches!(expr.kind(), SymExprKind::Keccak { .. }))
    }

    pub(crate) fn contains_gasleft(&self) -> bool {
        self.visit_bool(|expr| expr.is_raw_gasleft())
    }

    pub(crate) fn contains_udiv(&self) -> bool {
        self.visit_bool(|expr| matches!(expr.kind(), SymExprKind::BinOp(SymBinOp::UDiv, _, _)))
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
            SymBoolExprKind::Cmp(op, fact_left, fact_right) => match (*op, expected) {
                (SymCmpOp::Ult | SymCmpOp::Ule, true) => fact_left == left && fact_right == right,
                (SymCmpOp::Uge | SymCmpOp::Ugt, true) => fact_right == left && fact_left == right,
                (SymCmpOp::Ult | SymCmpOp::Ule, false) => fact_right == left && fact_left == right,
                (SymCmpOp::Uge | SymCmpOp::Ugt, false) => fact_left == left && fact_right == right,
                (SymCmpOp::Eq, true) => {
                    (fact_left == left && fact_right == right)
                        || (fact_right == left && fact_left == right)
                }
                (SymCmpOp::Eq | SymCmpOp::Slt | SymCmpOp::Sgt, _) => false,
            },
            SymBoolExprKind::Const(_) | SymBoolExprKind::And(_) => false,
        }
    }

    pub(crate) fn forces_expr_const_with_context(
        &self,
        expr: &SymExpr,
        context: &[Self],
    ) -> Option<U256> {
        match self.kind() {
            SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right) => match right.kind() {
                SymExprKind::Const(value) => left.equality_forces_const(*value, expr, context),
                _ => None,
            },
            SymBoolExprKind::Not(value) => match value.kind() {
                SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right) => match right.kind() {
                    SymExprKind::Const(value) if value.is_zero() => {
                        left.nonzero_forces_const(expr, context)
                    }
                    _ => None,
                },
                SymBoolExprKind::Not(value) => value.forces_expr_const_with_context(expr, context),
                _ => None,
            },
            SymBoolExprKind::And(values) => {
                values.iter().find_map(|value| value.forces_expr_const_with_context(expr, context))
            }
            _ => None,
        }
    }

    pub(crate) fn upper_bound_usize(&self, expr: &SymExpr) -> Option<usize> {
        match self.kind() {
            SymBoolExprKind::Const(_) => None,
            SymBoolExprKind::Not(value) => match value.kind() {
                // `!(a > k) => a <= k`, so a negated comparison bounds through its complement.
                SymBoolExprKind::Cmp(op, left, right) => {
                    let complement = match op {
                        SymCmpOp::Ult => SymCmpOp::Uge,
                        SymCmpOp::Ugt => SymCmpOp::Ule,
                        SymCmpOp::Ule => SymCmpOp::Ugt,
                        SymCmpOp::Uge => SymCmpOp::Ult,
                        SymCmpOp::Eq | SymCmpOp::Slt | SymCmpOp::Sgt => return None,
                    };
                    cmp_upper_bound_usize(complement, left, right, expr)
                }
                _ => None,
            },
            SymBoolExprKind::And(values) => {
                let mut bound: Option<usize> = None;
                for value in values.iter() {
                    if let Some(candidate) = value.upper_bound_usize(expr) {
                        bound = Some(bound.map_or(candidate, |bound| bound.min(candidate)));
                    }
                }
                bound
            }
            SymBoolExprKind::Cmp(op, left, right) => cmp_upper_bound_usize(*op, left, right, expr),
        }
    }

    pub(crate) fn eval_model<M: SymbolicModelLookup + ?Sized>(
        &self,
        model: &M,
    ) -> Result<bool, SymbolicError> {
        ModelEvaluator::new(model).eval_bool(self)
    }

    pub(crate) fn eval_model_if_complete<M: SymbolicModelLookup + ?Sized>(
        &self,
        model: &M,
    ) -> Result<Option<bool>, SymbolicError> {
        let mut vars = SymbolicVars::default();
        self.collect_eval_vars(&mut vars);
        if vars.iter().copied().all(|var| model.contains_name(var)) {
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
        visit_unique(None, Some(self), visitor)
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

        let expr = match self.kind() {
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
                Self::cmp_word_expr(cx, *op, left, right.clone())
            }
        };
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

        let expr = match self.kind() {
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
        };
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

    pub(crate) fn collect_vars(&self, vars: &mut SymbolicVars) {
        let _ = self.visit_exprs::<()>(&mut |expr| {
            vars.extend(expr.kind().get_var());
            ControlFlow::Continue(())
        });
    }

    pub(crate) fn collect_eval_vars(&self, vars: &mut SymbolicVars) {
        let _ = self.visit_exprs::<()>(&mut |expr| {
            vars.extend(expr.kind().get_eval_var());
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
}

/// Returns the constant upper bound a comparison places on `expr`, when it fits a `usize`.
fn cmp_upper_bound_usize(
    op: SymCmpOp,
    left: &SymExpr,
    right: &SymExpr,
    expr: &SymExpr,
) -> Option<usize> {
    if op == SymCmpOp::Eq {
        return match (left == expr, right == expr) {
            (true, _) => right.as_const().and_then(|value| usize::try_from(value).ok()),
            (_, true) => left.as_const().and_then(|value| usize::try_from(value).ok()),
            _ => None,
        };
    }
    if left == expr {
        match op {
            SymCmpOp::Ult => right
                .as_const()
                .and_then(|bound| (!bound.is_zero()).then(|| bound - U256::ONE))
                .and_then(|value| usize::try_from(value).ok()),
            SymCmpOp::Ule => right.as_const().and_then(|value| usize::try_from(value).ok()),
            _ => None,
        }
    } else if right == expr {
        match op {
            SymCmpOp::Ugt => left
                .as_const()
                .and_then(|bound| (!bound.is_zero()).then(|| bound - U256::ONE))
                .and_then(|value| usize::try_from(value).ok()),
            SymCmpOp::Uge => left.as_const().and_then(|value| usize::try_from(value).ok()),
            _ => None,
        }
    } else {
        None
    }
}

/// Visits reachable word nodes in depth-first, left-to-right order until the visitor breaks.
///
/// Expressions are hash-consed DAGs, so each distinct node is visited once. A tree walk would
/// revisit shared subexpressions, which grows exponentially along chains such as nested hashes.
pub(crate) fn visit_unique<'a, B>(
    word: Option<&'a SymExpr>,
    condition: Option<&'a SymBoolExpr>,
    visitor: impl FnMut(&SymExpr) -> ControlFlow<B>,
) -> ControlFlow<B> {
    visit_unique_many(word, condition, visitor)
}

pub(crate) fn visit_unique_many<'a, B>(
    words: impl IntoIterator<Item = &'a SymExpr>,
    conditions: impl IntoIterator<Item = &'a SymBoolExpr>,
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
                if !visited_bools.insert(expr) {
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
                if !visited_words.insert(expr) {
                    continue;
                }
                visitor(expr)?;
                match expr.kind() {
                    SymExprKind::Const(_) | SymExprKind::Var(_) | SymExprKind::GasLeft(_) => {}
                    SymExprKind::Keccak { len, bytes, .. } => {
                        pending.extend(bytes.iter().rev().map(Node::Word));
                        pending.push(Node::Word(len));
                    }
                    SymExprKind::Hash { bytes, .. } => {
                        pending.extend(bytes.iter().rev().map(Node::Word));
                    }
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
