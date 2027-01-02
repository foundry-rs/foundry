use super::*;
use alloy_sol_types::{Revert, SolError};
use evm2::{
    constants::EIP7708_TRANSFER_TOPIC,
    evm::{AccountInfo, SYSTEM_ADDRESS},
    interpreter::{InstrStop, gas::CALL_STIPEND},
};
use foundry_common::contracts::ContractsByArtifact;
use foundry_evm::{
    core::{
        backend::GLOBAL_FAIL_SLOT,
        eip2935::{HISTORY_SERVE_WINDOW, HISTORY_STORAGE_ADDRESS, HISTORY_STORAGE_CODE},
        evm::bsc_p256,
    },
    inspectors::cheatcodes::{
        Error, ExpectedCallType, RecordedLogsFilter, StorageHook, expect_revert_mismatch,
    },
};
use std::{
    collections::{BTreeMap, BTreeSet},
    hash::BuildHasher,
    ops::Range,
};

const MAX_BOUND_ANALYSIS_VISITS: usize = 256;

/// Maximum number of nested `Ite` conditions split when checking if a word resolves to constants.
const MAX_CONCRETE_ITE_SPLIT_DEPTH: usize = 4;

/// Maximum number of facts about pairs of base reads that a path states at once.
const MAX_BASE_READ_LINKS: usize = 1 << 10;

/// Path facts extracted syntactically from `PathState::constraints` for expression simplification.
pub(in crate::runtime) struct ConstraintFacts {
    known_true: HashSet<SymBoolExpr>,
    known_false: HashSet<SymBoolExpr>,
    forced_exprs: HashMap<SymExpr, U256>,
    eq_classes: HashMap<SymExpr, usize>,
    neq_classes: HashSet<(usize, usize)>,
    upper_bounds: HashMap<SymExpr, U256>,
    /// The greatest inclusive constant lower bound `order_facts` places on each word.
    lower_bounds: HashMap<SymExpr, U256>,
    /// The `(small, large)` pairs of asserted unsigned order comparisons, `true` when strict.
    order_facts: HashMap<(SymExpr, SymExpr), bool>,
    /// The least exclusive constant upper bound `order_facts` places on each word.
    order_bounds: HashMap<SymExpr, U256>,
}

/// Caches and the shared visit budget of one bound analysis.
struct BoundAnalysis {
    upper: HashMap<SymExpr, U256>,
    lower: HashMap<SymExpr, U256>,
    ordering: HashMap<(SymExpr, SymExpr), bool>,
    remaining: usize,
}

impl Default for BoundAnalysis {
    fn default() -> Self {
        Self {
            upper: HashMap::default(),
            lower: HashMap::default(),
            ordering: HashMap::default(),
            remaining: MAX_BOUND_ANALYSIS_VISITS,
        }
    }
}

#[derive(Default)]
struct SimplifyCache {
    words: HashMap<SymExpr, SymExpr>,
    bools: HashMap<SymBoolExpr, SymBoolExpr>,
    /// The words that each selection compares, see [`compared_words`].
    compared: HashMap<SymExpr, u64>,
}

impl ConstraintFacts {
    fn record_forced_expr(
        forced_exprs: &mut HashMap<SymExpr, U256>,
        mut expr: &SymExpr,
        mut value: U256,
    ) {
        loop {
            forced_exprs.entry(expr.clone()).or_insert(value);
            let SymExprKind::BinOp(op, left, right) = expr.kind() else { break };
            (expr, value) = match (op, right.as_const(), left.as_const()) {
                (SymBinOp::Add, Some(c), _) => (left, value.wrapping_sub(c)),
                (SymBinOp::Add, None, Some(c)) => (right, value.wrapping_sub(c)),
                (SymBinOp::Sub, Some(c), _) => (left, value.wrapping_add(c)),
                (SymBinOp::Sub, None, Some(c)) => (right, c.wrapping_sub(value)),
                (SymBinOp::Xor, Some(c), _) => (left, value ^ c),
                (SymBinOp::Xor, None, Some(c)) => (right, value ^ c),
                _ => break,
            };
        }
    }

    /// Returns the facts of `constraints`, reusing the facts that `cx` holds when they were built
    /// for the same constraints, as on the successive opcodes of one path.
    ///
    /// The facts only depend on the constraints, and equal hash-consed constraints are the same
    /// nodes, so the reused facts are the ones [`Self::collect`] would build.
    fn cached(cx: &mut SymCx, constraints: &[SymBoolExpr]) -> Arc<Self> {
        if let Some((key, facts)) = &cx.constraint_facts
            && **key == *constraints
        {
            return Arc::clone(facts);
        }
        let facts = Arc::new(Self::collect(constraints));
        cx.constraint_facts = Some((constraints.into(), Arc::clone(&facts)));
        facts
    }

    fn collect(constraints: &[SymBoolExpr]) -> Self {
        let mut known_true = HashSet::default();
        let mut known_false = HashSet::default();
        let mut forced_exprs = HashMap::default();
        let mut eq_pairs = Vec::new();
        let mut neq_pairs = Vec::new();
        let mut upper_bounds = HashMap::default();
        let record_upper_bound =
            |bounds: &mut HashMap<SymExpr, U256>, expr: &SymExpr, bound: U256| {
                bounds
                    .entry(expr.clone())
                    .and_modify(|current| *current = (*current).min(bound))
                    .or_insert(bound);
            };
        let mut order_facts = HashMap::<(SymExpr, SymExpr), bool>::default();
        let mut pending = constraints.iter().collect::<Vec<_>>();
        while let Some(constraint) = pending.pop() {
            if !known_true.insert(constraint.clone()) {
                continue;
            }
            if let Some((small, large, strict)) = asserted_order(constraint, true) {
                *order_facts.entry((small.clone(), large.clone())).or_default() |= strict;
            }
            match constraint.kind() {
                SymBoolExprKind::And(values) => pending.extend(values.iter()),
                SymBoolExprKind::Not(inner) => {
                    known_false.insert(inner.clone());
                    if let SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right) = inner.kind() {
                        neq_pairs.push((left.clone(), right.clone()));
                        // A selection that differs from its last word selects the other one, as a
                        // merged `cond && flag` does.
                        let mut selection = left;
                        while let SymExprKind::Ite(cond, selected, last) = selection.kind()
                            && last == right
                        {
                            pending.push(cond);
                            neq_pairs.push((selected.clone(), right.clone()));
                            selection = selected;
                        }
                    }
                }
                SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right) => {
                    if let Some((expr, value)) = eq_expr_const(constraint) {
                        Self::record_forced_expr(&mut forced_exprs, expr, value);
                        record_upper_bound(&mut upper_bounds, expr, value);
                        if value.is_zero() {
                            // `(a | b) == 0` implies both `a == 0` and `b == 0`; collect
                            // negated boolean-word arms (such as `or(iszero(ok), lt(rds, 32))`).
                            let mut or_stack = vec![expr];
                            let mut or_seen = HashSet::<&SymExpr>::default();
                            while let Some(term) = or_stack.pop() {
                                if !or_seen.insert(term) {
                                    continue;
                                }
                                if let SymExprKind::BinOp(SymBinOp::Or, a, b) = term.kind() {
                                    or_stack.extend([a, b]);
                                } else if let Some(cond) = term.bool_word_condition()
                                    && let Some((small, large, strict)) =
                                        asserted_order(&cond, false)
                                {
                                    *order_facts
                                        .entry((small.clone(), large.clone()))
                                        .or_default() |= strict;
                                }
                            }
                        }
                    } else {
                        eq_pairs.push((left.clone(), right.clone()));
                        if let Some((source, mask)) =
                            masked_eq_pair(left, right).or_else(|| masked_eq_pair(right, left))
                        {
                            record_upper_bound(&mut upper_bounds, source, mask);
                        }
                    }
                }
                SymBoolExprKind::Cmp(SymCmpOp::Ult, expr, limit)
                | SymBoolExprKind::Cmp(SymCmpOp::Ugt, limit, expr) => {
                    if let Some(limit) = limit.as_const()
                        && !limit.is_zero()
                    {
                        record_upper_bound(&mut upper_bounds, expr, limit - U256::ONE);
                    }
                }
                SymBoolExprKind::Cmp(SymCmpOp::Ule, expr, limit)
                | SymBoolExprKind::Cmp(SymCmpOp::Uge, limit, expr) => {
                    if let Some(limit) = limit.as_const() {
                        record_upper_bound(&mut upper_bounds, expr, limit);
                    }
                }
                SymBoolExprKind::Const(_) | SymBoolExprKind::Cmp(..) => {}
            }
        }
        let mut progress = !forced_exprs.is_empty();
        while progress {
            progress = false;
            for (left, right) in &eq_pairs {
                if let Some(&value) = forced_exprs.get(left)
                    && !forced_exprs.contains_key(right)
                {
                    forced_exprs.insert(right.clone(), value);
                    progress = true;
                } else if let Some(&value) = forced_exprs.get(right)
                    && !forced_exprs.contains_key(left)
                {
                    forced_exprs.insert(left.clone(), value);
                    progress = true;
                }
            }
        }
        let mut adj: HashMap<SymExpr, Vec<SymExpr>> = HashMap::default();
        for (left, right) in eq_pairs {
            adj.entry(left.clone()).or_default().push(right.clone());
            adj.entry(right).or_default().push(left);
        }
        // Class ids are dense, so `next_class` continues past them for the `!=` operands.
        let mut eq_classes = HashMap::default();
        let mut next_class = 0usize;
        for start in adj.keys() {
            if eq_classes.contains_key(start) {
                continue;
            }
            eq_classes.insert(start.clone(), next_class);
            let mut stack = vec![start];
            while let Some(node) = stack.pop() {
                for neighbor in adj.get(node).into_iter().flatten() {
                    if !eq_classes.contains_key(neighbor) {
                        eq_classes.insert(neighbor.clone(), next_class);
                        stack.push(neighbor);
                    }
                }
            }
            next_class += 1;
        }
        let mut class_of = |expr: SymExpr| {
            *eq_classes.entry(expr).or_insert_with(|| {
                next_class += 1;
                next_class - 1
            })
        };
        let neq_classes = neq_pairs
            .into_iter()
            .map(|(left, right)| {
                let (cl, cr) = (class_of(left), class_of(right));
                (cl.min(cr), cl.max(cr))
            })
            .collect();
        let mut order_bounds = HashMap::default();
        for ((small, large), strict) in &order_facts {
            if let Some(bound) = large.as_const()
                && small.as_const().is_none()
                && let Some(bound) =
                    if *strict { Some(bound) } else { bound.checked_add(U256::ONE) }
            {
                let entry = order_bounds.entry(small.clone()).or_insert(bound);
                *entry = (*entry).min(bound);
            }
        }
        let mut facts = Self {
            known_true,
            known_false,
            forced_exprs,
            eq_classes,
            neq_classes,
            upper_bounds,
            lower_bounds: HashMap::default(),
            order_facts: HashMap::default(),
            order_bounds,
        };
        for ((small, large), strict) in order_facts {
            let small = facts.unmasked(&small).clone();
            let large = facts.unmasked(&large).clone();
            if let Some(bound) = small.as_const()
                && large.as_const().is_none()
                && let Some(bound) = if strict { bound.checked_add(U256::ONE) } else { Some(bound) }
            {
                let entry = facts.lower_bounds.entry(large.clone()).or_insert(bound);
                *entry = (*entry).max(bound);
            }
            *facts.order_facts.entry((small, large)).or_default() |= strict;
        }
        facts
    }

    fn eval_known_bool(&self, cond: &SymBoolExpr) -> Option<bool> {
        if let Some(value) = cond.as_const() {
            return Some(value);
        }
        if self.known_true.contains(cond) {
            return Some(true);
        }
        if self.known_false.contains(cond) {
            return Some(false);
        }
        match cond.kind() {
            SymBoolExprKind::Const(value) => Some(*value),
            SymBoolExprKind::Not(inner) => self.eval_known_bool(inner).map(|value| !value),
            SymBoolExprKind::And(values) => ensure_sufficient_stack(|| {
                let mut all_true = true;
                for value in values.iter() {
                    match self.eval_known_bool(value) {
                        Some(false) => return Some(false),
                        Some(true) => {}
                        None => all_true = false,
                    }
                }
                all_true.then_some(true)
            }),
            SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right) => {
                let lv = left.as_const().or_else(|| self.forced_exprs.get(left).copied());
                let rv = right.as_const().or_else(|| self.forced_exprs.get(right).copied());
                if let (Some(lv), Some(rv)) = (lv, rv) {
                    return Some(lv == rv);
                }
                self.class_eq(left, right)
            }
            SymBoolExprKind::Cmp(op, left, right) => {
                let (small, large, strict) =
                    op.unsigned_order(self.unmasked(left), self.unmasked(right))?;
                if let Some(&fact_strict) = self.order_facts.get(&(small.clone(), large.clone()))
                    && (fact_strict || !strict)
                {
                    return Some(true);
                }
                // `large <= small` refutes `small < large`, and `large < small` refutes both.
                if self
                    .order_facts
                    .get(&(large.clone(), small.clone()))
                    .is_some_and(|&fact_strict| fact_strict || strict)
                {
                    return Some(false);
                }
                if let Some(c) = small.as_const()
                    && let Some(&lb) = self.lower_bounds.get(large)
                    && ((strict && c < lb) || (!strict && c <= lb))
                {
                    return Some(true);
                }
                None
            }
        }
    }

    /// Returns `x` for `x & (2^k - 1)` when the path bounds `x` below `2^k`.
    fn unmasked<'a>(&self, expr: &'a SymExpr) -> &'a SymExpr {
        if let SymExprKind::BinOp(SymBinOp::And, value, mask) = expr.kind()
            && let Some(bits) = mask.as_const().and_then(mask_low_bits)
            && self.order_bounds.get(value).is_some_and(|bound| {
                U256::ONE.checked_shl(bits).is_none_or(|limit| *bound <= limit)
            })
        {
            value
        } else {
            expr
        }
    }

    /// Returns whether `left` and `right` are in one equality class, or in classes known unequal.
    fn class_eq(&self, left: &SymExpr, right: &SymExpr) -> Option<bool> {
        let (&cl, &cr) = self.eq_classes.get(left).zip(self.eq_classes.get(right))?;
        if cl == cr {
            Some(true)
        } else {
            self.neq_classes.contains(&(cl.min(cr), cl.max(cr))).then_some(false)
        }
    }
}

/// Returns the `(small, large, strict)` unsigned order that `cond` being `holds` asserts.
fn asserted_order(cond: &SymBoolExpr, holds: bool) -> Option<(&SymExpr, &SymExpr, bool)> {
    match cond.kind() {
        SymBoolExprKind::Cmp(op, left, right) => {
            let (small, large, strict) = op.unsigned_order(left, right)?;
            // `!(a < b)` is `b <= a`, and `!(a <= b)` is `b < a`.
            Some(if holds { (small, large, strict) } else { (large, small, !strict) })
        }
        SymBoolExprKind::Not(inner) => asserted_order(inner, !holds),
        _ => None,
    }
}

fn masked_eq_pair<'a>(expr: &'a SymExpr, candidate: &'a SymExpr) -> Option<(&'a SymExpr, U256)> {
    let SymExprKind::BinOp(SymBinOp::And, left, right) = candidate.kind() else { return None };
    if left == expr { right.as_const().map(|mask| (expr, mask)) } else { None }
}

/// Returns the values that `constraints` force on `vars`, reading `facts` only when a variable
/// is not forced by a single constraint, and getting them in that case if `facts` is `None`.
fn collect_forced_vars(
    cx: &mut SymCx,
    constraints: &[SymBoolExpr],
    vars: &SymbolicVars,
    facts: &mut Option<Arc<ConstraintFacts>>,
) -> SymbolicModel {
    let mut model = SymbolicModel::default();
    let mut missing = Vec::new();
    for &var in vars {
        let var_expr = SymExpr::get_var(cx, var);
        if let Some(value) = constraints.iter().find_map(|constraint| {
            constraint.forces_expr_const_with_context(&var_expr, constraints)
        }) {
            model.insert(var, value);
        } else {
            missing.push((var, var_expr));
        }
    }
    if !missing.is_empty() && !constraints.is_empty() {
        let facts = facts.get_or_insert_with(|| ConstraintFacts::cached(cx, constraints));
        for (var, var_expr) in missing {
            if let Some(value) = facts.forced_exprs.get(&var_expr).copied().or_else(|| {
                facts.forced_exprs.iter().find_map(|(expr, &value)| {
                    expr.equality_forces_const(value, &var_expr, constraints)
                })
            }) {
                model.insert(var, value);
            }
        }
    }
    model
}

/// Returns whether `constraint` (which mentions only `var`) holds for every assignment
/// `var in [0, 2^160)`.
fn is_tautological_uint160_bound(constraint: &SymBoolExpr, var: Symbol) -> bool {
    let mask160: U256 = (U256::ONE << 160) - U256::ONE;
    let two160: U256 = U256::ONE << 160;
    let is_var = |expr: &SymExpr| matches!(expr.kind(), SymExprKind::Var(v) if *v == var);
    let is_full_160_masked_var = |expr: &SymExpr| {
        matches!(expr.kind(), SymExprKind::BinOp(SymBinOp::And, left, right)
            if is_var(left) && right.as_const().is_some_and(|m| m & mask160 == mask160))
    };
    let is_var_or_masked = |expr: &SymExpr| is_var(expr) || is_full_160_masked_var(expr);
    let is_zero_on_uint160 = |expr: &SymExpr| match expr.kind() {
        SymExprKind::BinOp(SymBinOp::And, left, right) => {
            is_var(left) && right.as_const().is_some_and(|m| (m & mask160) == U256::ZERO)
        }
        SymExprKind::BinOp(SymBinOp::Shr, value, shift) => {
            is_var_or_masked(value) && shift.as_const().is_some_and(|s| s >= U256::from(160))
        }
        SymExprKind::BinOp(SymBinOp::Sub | SymBinOp::Xor, left, right) => {
            (is_var(left) && is_full_160_masked_var(right))
                || (is_var(right) && is_full_160_masked_var(left))
        }
        _ => false,
    };

    match constraint.kind() {
        SymBoolExprKind::Const(value) => *value,
        SymBoolExprKind::And(items) => {
            items.iter().all(|item| is_tautological_uint160_bound(item, var))
        }
        SymBoolExprKind::Cmp(SymCmpOp::Ult, left, right) => {
            is_var_or_masked(left) && right.as_const().is_some_and(|c| c >= two160)
        }
        SymBoolExprKind::Cmp(SymCmpOp::Ule, left, right) => {
            is_var_or_masked(left) && right.as_const().is_some_and(|c| c >= mask160)
        }
        SymBoolExprKind::Cmp(SymCmpOp::Ugt, left, right) => {
            left.as_const().is_some_and(|c| c >= two160) && is_var_or_masked(right)
        }
        SymBoolExprKind::Cmp(SymCmpOp::Uge, left, right) => {
            left.as_const().is_some_and(|c| c >= mask160) && is_var_or_masked(right)
        }
        SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right) => {
            (is_var(left) && is_full_160_masked_var(right))
                || (right.as_const() == Some(U256::ZERO) && is_zero_on_uint160(left))
        }
        SymBoolExprKind::Not(_) | SymBoolExprKind::Cmp(..) => false,
    }
}

fn simplify_expr_with_constraints(
    cx: &mut SymCx,
    constraints: &[SymBoolExpr],
    expr: &SymExpr,
) -> SymExpr {
    if expr.as_const().is_some() || constraints.is_empty() {
        return expr.clone();
    }
    let mut vars = SymbolicVars::default();
    expr.collect_eval_vars(&mut vars);
    let mut facts = None;
    let model = collect_forced_vars(cx, constraints, &vars, &mut facts);
    let facts = facts.unwrap_or_else(|| ConstraintFacts::cached(cx, constraints));
    let mut cache = SimplifyCache::default();
    simplify_expr_cached(cx, expr, &model, &facts, &mut cache)
}

fn simplify_expr_cached(
    cx: &mut SymCx,
    expr: &SymExpr,
    model: &SymbolicModel,
    facts: &ConstraintFacts,
    cache: &mut SimplifyCache,
) -> SymExpr {
    if let Some(cached) = cache.words.get(expr) {
        return cached.clone();
    }
    if let Some(value) = facts.forced_exprs.get(expr) {
        let constant = SymExpr::constant(cx, *value);
        cache.words.insert(expr.clone(), constant.clone());
        return constant;
    }
    let mut simplified = ensure_sufficient_stack(|| match expr.kind() {
        SymExprKind::Const(_) | SymExprKind::GasLeft(_) => expr.clone(),
        SymExprKind::Var(symbol) => {
            model.get(symbol).map_or_else(|| expr.clone(), |value| SymExpr::constant(cx, *value))
        }
        SymExprKind::Keccak { name, len, bytes } => {
            let len = simplify_expr_cached(cx, len, model, facts, cache);
            let bytes = bytes
                .iter()
                .map(|byte| simplify_expr_cached(cx, byte, model, facts, cache))
                .collect();
            SymExpr::keccak_symbol(cx, *name, len, bytes)
        }
        SymExprKind::Hash { name, algorithm, bytes } => {
            let bytes = bytes
                .iter()
                .map(|byte| simplify_expr_cached(cx, byte, model, facts, cache))
                .collect();
            SymExpr::hash_symbol(cx, *name, algorithm, bytes)
        }
        SymExprKind::ArraySelect { array, index, is_byte } => {
            let index = simplify_expr_cached(cx, index, model, facts, cache);
            if *is_byte {
                SymExpr::array_select_byte(cx, *array, index)
            } else {
                SymExpr::array_select_word(cx, *array, index)
            }
        }
        SymExprKind::Not(value) => {
            let value = simplify_expr_cached(cx, value, model, facts, cache);
            SymExpr::not(cx, value)
        }
        SymExprKind::BinOp(op, left, right) => {
            let left = simplify_expr_cached(cx, left, model, facts, cache);
            let right = simplify_expr_cached(cx, right, model, facts, cache);
            // Whether `mask` keeps the low bits and `value` is bounded below it.
            let masked_noop = |value: &SymExpr, mask: &SymExpr| {
                mask.as_const().is_some_and(|mask| {
                    mask_low_bits(mask).is_some()
                        && facts.upper_bounds.get(value).is_some_and(|ub| *ub <= mask)
                })
            };
            let shifted_out =
                right.as_const().zip(facts.upper_bounds.get(&left)).is_some_and(|(shift, ub)| {
                    shift >= U256::from(256)
                        || usize::try_from(shift).is_ok_and(|bits| (*ub >> bits).is_zero())
                });
            match op {
                SymBinOp::And if masked_noop(&left, &right) => left,
                SymBinOp::And if masked_noop(&right, &left) => right,
                SymBinOp::Shr if shifted_out => SymExpr::zero(cx),
                _ => SymExpr::binop(cx, *op, left, right),
            }
        }
        SymExprKind::TernOp(op, left, right, modulus) => {
            let left = simplify_expr_cached(cx, left, model, facts, cache);
            let right = simplify_expr_cached(cx, right, model, facts, cache);
            let modulus = simplify_expr_cached(cx, modulus, model, facts, cache);
            SymExpr::ternop(cx, *op, left, right, modulus)
        }
        SymExprKind::Ite(condition, then_expr, else_expr) => {
            let known = facts.eval_known_bool(condition);
            let condition = if known.is_some() {
                condition.clone()
            } else {
                simplify_bool_cached(cx, condition, model, facts, cache)
            };
            if let Some(branch) = known.or_else(|| facts.eval_known_bool(&condition)) {
                let chosen = if branch { then_expr } else { else_expr };
                simplify_expr_cached(cx, chosen, model, facts, cache)
            } else {
                let mut then_expr = simplify_expr_cached(cx, then_expr, model, facts, cache);
                if let Some((lhs, value)) = eq_expr_const(&condition) {
                    then_expr = prune_ite_under_eq_const(
                        cx,
                        &then_expr,
                        lhs,
                        value,
                        facts,
                        &mut cache.compared,
                        &mut HashMap::default(),
                    );
                }
                let else_expr = simplify_expr_cached(cx, else_expr, model, facts, cache);
                SymExpr::ite(cx, condition, then_expr, else_expr)
            }
        }
    });
    // A rewrite can make a condition that the facts decide, such as `a != 0` in
    // `one_bit_word(a) + k => ite(a != 0, k + 1, k)`.
    while let SymExprKind::Ite(condition, then_expr, else_expr) = simplified.kind()
        && let Some(branch) = facts.eval_known_bool(condition)
    {
        simplified = if branch { then_expr.clone() } else { else_expr.clone() };
    }
    cache.words.insert(expr.clone(), simplified.clone());
    simplified
}

fn eq_expr_const(cond: &SymBoolExpr) -> Option<(&SymExpr, U256)> {
    let SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right) = cond.kind() else { return None };
    right.as_const().map(|value| (left, value))
}

/// Prunes nested `Ite` conditions of the form `other == const` along a spine under the local
/// assumption `assumed_lhs == assumed_const` combined with `facts`.
///
/// Selections share their arms, as the bytes of a word that was copied several times do. So
/// `compared` skips those that the assumption cannot decide, and `pruned` keeps the results of the
/// others.
fn prune_ite_under_eq_const(
    cx: &mut SymCx,
    expr: &SymExpr,
    assumed_lhs: &SymExpr,
    assumed_const: U256,
    facts: &ConstraintFacts,
    compared: &mut HashMap<SymExpr, u64>,
    pruned: &mut HashMap<SymExpr, SymExpr>,
) -> SymExpr {
    let SymExprKind::Ite(cond, inner_then, inner_else) = expr.kind() else {
        return expr.clone();
    };
    if compared_words(expr, facts, compared) & word_bit(assumed_lhs, facts, compared) == 0 {
        return expr.clone();
    }
    if let Some(result) = pruned.get(expr) {
        return result.clone();
    }
    let mut prune = |branch: &SymExpr| {
        ensure_sufficient_stack(|| {
            prune_ite_under_eq_const(
                cx,
                branch,
                assumed_lhs,
                assumed_const,
                facts,
                compared,
                pruned,
            )
        })
    };
    let decided = eq_expr_const(cond).and_then(|(inner_lhs, inner_const)| {
        let relation = facts.class_eq(assumed_lhs, inner_lhs);
        if inner_lhs == assumed_lhs || relation == Some(true) {
            Some(if inner_const == assumed_const { inner_then } else { inner_else })
        } else {
            (inner_const == assumed_const && relation == Some(false)).then_some(inner_else)
        }
    });
    let result = if let Some(branch) = decided {
        prune(branch)
    } else {
        let pruned_then = prune(inner_then);
        let pruned_else = prune(inner_else);
        if pruned_then == *inner_then && pruned_else == *inner_else {
            expr.clone()
        } else {
            SymExpr::ite(cx, cond.clone(), pruned_then, pruned_else)
        }
    };
    pruned.insert(expr.clone(), result.clone());
    result
}

/// Returns the [`word_bit`] of each word that a condition along the spine of `expr` compares with
/// a constant.
fn compared_words(
    expr: &SymExpr,
    facts: &ConstraintFacts,
    compared: &mut HashMap<SymExpr, u64>,
) -> u64 {
    let SymExprKind::Ite(cond, then_expr, else_expr) = expr.kind() else {
        return 0;
    };
    if let Some(words) = compared.get(expr) {
        return *words;
    }
    let mut words = eq_expr_const(cond).map_or(0, |(word, _)| word_bit(word, facts, compared));
    for arm in [then_expr, else_expr] {
        words |= ensure_sufficient_stack(|| compared_words(arm, facts, compared));
    }
    compared.insert(expr.clone(), words);
    words
}

/// Returns the bit that stands for `word`. Words that [`ConstraintFacts::class_eq`] may relate
/// share one, and other words may.
fn word_bit(word: &SymExpr, facts: &ConstraintFacts, compared: &HashMap<SymExpr, u64>) -> u64 {
    if facts.eq_classes.contains_key(word) {
        1
    } else {
        2 << (compared.hasher().hash_one(word) % 63)
    }
}

fn simplify_bool_cached(
    cx: &mut SymCx,
    expr: &SymBoolExpr,
    model: &SymbolicModel,
    facts: &ConstraintFacts,
    cache: &mut SimplifyCache,
) -> SymBoolExpr {
    if let Some(cached) = cache.bools.get(expr) {
        return cached.clone();
    }
    if let Some(value) = facts.eval_known_bool(expr) {
        let constant = SymBoolExpr::constant(cx, value);
        cache.bools.insert(expr.clone(), constant.clone());
        return constant;
    }
    let simplified = match expr.kind() {
        SymBoolExprKind::Const(_) => expr.clone(),
        SymBoolExprKind::Not(inner) => {
            let inner = simplify_bool_cached(cx, inner, model, facts, cache);
            inner.not(cx)
        }
        SymBoolExprKind::And(values) => 'and: {
            let mut simplified = Vec::with_capacity(values.len());
            for value in values.iter() {
                let value = ensure_sufficient_stack(|| {
                    simplify_bool_cached(cx, value, model, facts, cache)
                });
                match value.as_const() {
                    Some(false) => break 'and SymBoolExpr::constant(cx, false),
                    Some(true) => {}
                    None => simplified.push(value),
                }
            }
            SymBoolExpr::and(cx, simplified)
        }
        SymBoolExprKind::Cmp(op, left, right) => {
            let left = simplify_expr_cached(cx, left, model, facts, cache);
            let right = simplify_expr_cached(cx, right, model, facts, cache);
            SymBoolExpr::cmp(cx, *op, left, right)
        }
    };
    let simplified = facts
        .eval_known_bool(&simplified)
        .map_or(simplified, |value| SymBoolExpr::constant(cx, value));
    cache.bools.insert(expr.clone(), simplified.clone());
    simplified
}

fn branch_resolves_to_concrete(
    cx: &mut SymCx,
    constraints: &mut Vec<SymBoolExpr>,
    expr: &SymExpr,
    remaining_depth: usize,
) -> bool {
    let simplified = simplify_expr_with_constraints(cx, constraints, expr);
    if !simplified.has_eval_vars() {
        return true;
    }
    if remaining_depth == 0 {
        return false;
    }
    let Some(cond) = simplified.first_ite_condition() else {
        return false;
    };
    if cond.contains_gasleft() {
        return false;
    }
    let not_cond = cond.clone().not(cx);
    branches_resolve_to_concrete(
        cx,
        constraints,
        &simplified,
        [cond, not_cond],
        remaining_depth - 1,
    )
}

/// Returns whether `expr` resolves to concrete words under `constraints` with each of `branches`.
fn branches_resolve_to_concrete(
    cx: &mut SymCx,
    constraints: &mut Vec<SymBoolExpr>,
    expr: &SymExpr,
    branches: [SymBoolExpr; 2],
    remaining_depth: usize,
) -> bool {
    branches.into_iter().all(|branch| {
        constraints.push(branch);
        let ok = branch_resolves_to_concrete(cx, constraints, expr, remaining_depth);
        constraints.pop();
        ok
    })
}

/// Deferred terminal outcome for a state produced by inductive `vm.loopInvariant` verification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PendingLoopOutcome {
    Halt,
    Revert,
}

/// Symbolic pre-state block and transaction environment variables installed for an inductive
/// invariant step.
#[derive(Clone, Copy, Debug)]
pub(crate) struct InductiveBlockSymbols {
    pub(crate) timestamp: Symbol,
    pub(crate) number: Symbol,
    pub(crate) basefee: Symbol,
    pub(crate) prevrandao: Symbol,
    pub(crate) gaslimit: Symbol,
    pub(crate) coinbase: Symbol,
    pub(crate) blob_basefee: Symbol,
    pub(crate) chain_id: Symbol,
    pub(crate) gas_price: Symbol,
}

#[derive(Clone, Debug)]
pub(crate) struct PathState {
    pub(crate) depth: usize,
    pub(crate) call_depth: usize,
    /// The `call_depth` of the frame that the EVM counts as depth 0 for the call depth limit: the
    /// first frame of the current transaction or of a `vm.deployCode` constructor.
    pub(crate) call_depth_base: usize,
    /// The origin of the running transaction, which a prank may override.
    pub(crate) origin_word: SymExpr,
    pub(crate) gas_price: SymExpr,
    pub(crate) ffi_enabled: bool,
    pub(crate) block: SymbolicBlock,
    pub(crate) frame: CallFrame,
    pub(crate) world: SymbolicWorld,
    pub(crate) pranks: SymbolicPranks,
    pub(crate) constraints: Vec<SymBoolExpr>,
    /// The condition of each arm of the branches that this path merged, which the constraints do
    /// not hold.
    pub(crate) merged_conditions: Vec<SymBoolExpr>,
    /// Model of the constraints at the last feasibility check that found one. It satisfies one
    /// side of the next branch, which then needs no solver query.
    pub(crate) witness: Option<Arc<SymbolicModel>>,
    /// Conditions a counterexample model meets when it can, so that replay reproduces it.
    pub(crate) witness_preferences: Vec<SymBoolExpr>,
    pub(crate) next_symbol: usize,
    /// Return data of each `svm.*` helper call on this path, in call order. Like the queue with
    /// which Forge answers these calls in replay, it survives reverts.
    pub(crate) svm_returns: Vec<SymReturnData>,
    /// Return data of each `vm.random*` call on this path, as `svm_returns`.
    pub(crate) random_returns: Vec<SymReturnData>,
    pub(crate) recorded_logs: Option<Vec<SymbolicLog>>,
    /// Filter of the last `recordLogs` call, which selects the logs in `recorded_logs`.
    pub(crate) recorded_logs_filter: RecordedLogsFilter,
    /// Bumped by `recordLogs` and `getRecordedLogs*` so open frame checkpoints know the buffer
    /// was reset.
    pub(crate) recorded_logs_generation: u64,
    pub(crate) access_record: Option<AccessRecord>,
    pub(crate) root_calldata: Option<SymbolicCalldata>,
    /// Root/handler unbounded dynamic ABI input lengths `(len_expr, elem_bytes)` (`1` for
    /// `bytes`/`string`, `32` for word-indexed dynamic arrays).
    pub(crate) unbounded_input_lengths: Vec<(SymExpr, usize)>,
    /// Predicate context follows child calls but is not committed back to handler state.
    pub(crate) invariant_predicate: bool,
    /// Whether this path is executing an invariant predicate in inductive assumption mode (where
    /// failing assertions prune the path rather than producing counterexamples).
    pub(crate) invariant_assume: bool,
    corpus_seed_models: Vec<Arc<SymbolicModel>>,
    branch_target: Option<SymbolicBranchTarget>,
    branch_target_reached: bool,
    needs_feasibility_check: bool,
    /// What `symbolic.loop` needs to know about this path in its call.
    pub(crate) loops: PathLoops,
    pub(crate) expected_revert: Option<ExpectedRevert>,
    /// Whether a calling frame has a pending `vm.expectRevert`, which Forge tracks globally, so
    /// this frame cannot set another. Storage hook callbacks start without it, as Forge sets the
    /// pending expectation aside while they run.
    pub(crate) outer_expected_revert: bool,
    /// Address of the first call, or reverting CREATE, that failed in or below this frame since
    /// it was entered or since its last `vm.expectRevert`, which Forge reports as the reverter.
    pub(crate) first_failed_callee: Option<SymExpr>,
    /// Address of the first call that reverted in or below this frame since it was entered,
    /// which Forge reports as the `vm.assumeNoRevert` reverter.
    pub(crate) first_reverted_callee: Option<SymExpr>,
    /// Account of the first call that reverted anywhere in the run, also in a storage hook
    /// callback, which Forge's inspector stack reports as the reverter for
    /// `fuzz.fail_on_revert`.
    pub(crate) reverter: Option<Address>,
    /// Assertion cheatcodes set this even when their revert is caught by the handler.
    pub(crate) assertion_failed: bool,
    /// Whether a call reverted without matching its `vm.expectRevert`, even when the caller caught
    /// the error.
    pub(crate) expected_revert_failed: bool,
    /// Whether the root frame ended in a revert that a `vm.expectRevert` settled, whose writes
    /// Forge rolls back, also before it calls `failed()` under `legacy_assertions`.
    pub(crate) test_revert_expected: bool,
    /// Like Forge's `has_state_snapshot_failure`, `vm.revertToState` sets this when the global
    /// fail slot was set before the restore. Reverts and later writes to the slot keep it.
    pub(crate) state_snapshot_failure: bool,
    /// Like Forge's `skip_payloads`, the revert data of each `vm.skip(true)` the root frame made.
    pub(crate) skip_payloads: Vec<Vec<u8>>,
    /// Pc of the memory access beyond `memory_limit` or the host word that halted this path.
    pub(crate) memory_halt_pc: Option<usize>,
    pub(crate) assume_no_revert_next_call: Option<AssumeNoRevert>,
    /// Pending `vm.expectEmit` expectations, ordered as Forge's tracker orders them.
    pub(crate) expected_emits: Vec<ExpectedEmit>,
    pub(crate) expected_calls: Vec<ExpectedCall>,
    pub(crate) expected_creates: Vec<ExpectedCreate>,
    pub(crate) call_mocks: Vec<CallMock>,
    pub(crate) function_mocks: Vec<FunctionMock>,
    pub(crate) persistent_accounts: HashSet<Address>,
    /// Accounts that got cheatcode access on this path of a fork, besides those of the backend.
    pub(crate) cheatcode_access: HashSet<Address>,
    pub(crate) wallets: IndexSet<Address>,
    pub(crate) labels: HashMap<Address, String>,
    /// Addresses labeled while symbolic, or with a symbolic label, whose labels are not modeled.
    pub(crate) symbolic_labels: Vec<SymExpr>,
    pub(crate) storage_load_hooks: HashMap<Address, StorageHook>,
    pub(crate) storage_store_hooks: HashMap<Address, StorageHook>,
    pub(crate) mapping_storage_store_hooks: HashMap<(Address, U256), StorageHook>,
    pub(crate) mapping_hook_keccak_preimages: HashMap<(Address, SymExpr), Arc<[SymExpr]>>,
    pub(crate) storage_hook_active: bool,
    /// Whether the storage hook callback of the opcode at `pc` failed, which reverts this frame
    /// with the callback's data in `return_data`.
    pub(crate) pending_storage_hook_revert: bool,
    /// Deferred terminal outcome when resuming a state produced by `vm.loopInvariant` havoc.
    pub(crate) pending_loop_outcome: Option<PendingLoopOutcome>,
    /// Whether this path executed through a havoc'd `vm.loopInvariant` body.
    pub(crate) from_loop_invariant_havoc: bool,
    /// Cheatcode writes that survive a revert of the frame that made them, as in Forge.
    pub(crate) persistent_writes: Vec<PersistentWrite>,
    /// Calls to unknown code made on this path, in order, for equivalence checking.
    pub(crate) unknown_calls: Vec<UnknownCall>,
    /// Whether this path executed `ORIGIN`, which concrete equivalence replay equates to the
    /// sender.
    pub(crate) reads_origin: bool,
    /// Per-path trace populated only while extracting a compositional function summary.
    pub(crate) summary_trace: Option<SummaryPathTrace>,
}

/// One pre-state storage or transient-storage read recorded during summary extraction.
#[derive(Clone, Debug)]
pub(crate) enum SummaryPreReadRaw {
    Storage { symbol: Symbol, account: Address, key: SymExpr },
    Transient { symbol: Symbol, account: Address, key: SymExpr },
}

impl SummaryPreReadRaw {
    const fn symbol(&self) -> Symbol {
        match self {
            Self::Storage { symbol, .. } | Self::Transient { symbol, .. } => *symbol,
        }
    }
}

/// Per-path summary extraction trace carried across symbolic branches.
#[derive(Clone, Debug, Default)]
pub(crate) struct SummaryPathTrace {
    pub(crate) pre_reads: Vec<SummaryPreReadRaw>,
    pub(crate) logs: Vec<SymbolicLog>,
}

impl SummaryPathTrace {
    pub(crate) fn record_storage_read(&mut self, symbol: Symbol, account: Address, key: SymExpr) {
        if !self.pre_reads.iter().any(|read| read.symbol() == symbol) {
            self.pre_reads.push(SummaryPreReadRaw::Storage { symbol, account, key });
        }
    }

    pub(crate) fn record_transient_read(&mut self, symbol: Symbol, account: Address, key: SymExpr) {
        if !self.pre_reads.iter().any(|read| read.symbol() == symbol) {
            self.pre_reads.push(SummaryPreReadRaw::Transient { symbol, account, key });
        }
    }

    pub(crate) fn merge_pre_reads_from(&mut self, other: &Self) {
        for read in &other.pre_reads {
            if !self.pre_reads.iter().any(|existing| existing.symbol() == read.symbol()) {
                self.pre_reads.push(read.clone());
            }
        }
    }
}

impl PathState {
    pub(crate) fn new(
        cx: &mut SymCx,
        address: Address,
        caller: Address,
        callvalue: U256,
        calldata: SymbolicCalldata,
        ffi_enabled: bool,
    ) -> Self {
        let mut state = Self::empty(cx, address, caller, ffi_enabled);
        let callvalue = SymExpr::constant(cx, callvalue);
        let call_data = calldata.call_data(cx);
        state.frame = CallFrame::new(cx, address, address, caller, callvalue, false, call_data);
        state.constraints = calldata.constraints().to_vec();
        state.witness_preferences = calldata.witness_preferences().to_vec();
        state.unbounded_input_lengths = calldata.unbounded_input_lengths();
        state.root_calldata = Some(calldata);
        state
    }

    pub(crate) fn empty(
        cx: &mut SymCx,
        address: Address,
        caller: Address,
        ffi_enabled: bool,
    ) -> Self {
        let origin_word = SymExpr::constant(cx, address_word(caller));
        let gas_price = SymExpr::zero(cx);
        let block = SymbolicBlock::new(cx);
        let callvalue = SymExpr::zero(cx);
        let calldata = SymBytes::empty(cx);
        let calldata = SymCalldata::from_bytes(cx, calldata);
        let frame = CallFrame::new(cx, address, address, caller, callvalue, false, calldata);
        Self {
            depth: 0,
            call_depth: 0,
            call_depth_base: 0,
            origin_word,
            gas_price,
            ffi_enabled,
            block,
            frame,
            world: SymbolicWorld::default(),
            pranks: SymbolicPranks::default(),
            constraints: Vec::new(),
            merged_conditions: Vec::new(),
            witness: None,
            witness_preferences: Vec::new(),
            next_symbol: 0,
            svm_returns: Vec::new(),
            random_returns: Vec::new(),
            recorded_logs: None,
            recorded_logs_filter: RecordedLogsFilter::default(),
            recorded_logs_generation: 0,
            access_record: None,
            root_calldata: None,
            unbounded_input_lengths: Vec::new(),
            invariant_predicate: false,
            invariant_assume: false,
            corpus_seed_models: Vec::new(),
            branch_target: None,
            branch_target_reached: false,
            needs_feasibility_check: false,
            loops: PathLoops::default(),
            expected_revert: None,
            outer_expected_revert: false,
            first_failed_callee: None,
            first_reverted_callee: None,
            reverter: None,
            assertion_failed: false,
            expected_revert_failed: false,
            test_revert_expected: false,
            state_snapshot_failure: false,
            skip_payloads: Vec::new(),
            memory_halt_pc: None,
            assume_no_revert_next_call: None,
            expected_emits: Vec::new(),
            expected_calls: Vec::new(),
            expected_creates: Vec::new(),
            call_mocks: Vec::new(),
            function_mocks: Vec::new(),
            persistent_accounts: HashSet::default(),
            cheatcode_access: HashSet::default(),
            wallets: IndexSet::default(),
            labels: HashMap::default(),
            symbolic_labels: Vec::new(),
            storage_load_hooks: HashMap::default(),
            storage_store_hooks: HashMap::default(),
            mapping_storage_store_hooks: HashMap::default(),
            mapping_hook_keccak_preimages: HashMap::default(),
            storage_hook_active: false,
            pending_storage_hook_revert: false,
            pending_loop_outcome: None,
            from_loop_invariant_havoc: false,
            persistent_writes: Vec::new(),
            unknown_calls: Vec::new(),
            reads_origin: false,
            summary_trace: None,
        }
    }

    /// Applies the executor's environment and the cheatcode state `setUp` left behind.
    pub(crate) fn apply_executor_env(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
    ) -> Result<(), SymbolicError> {
        self.allow_cheatcodes(executor, [self.address, self.caller]);
        self.block = SymbolicBlock::from_executor(cx, executor);
        self.gas_price = SymExpr::constant(cx, U256::from(executor.gas_price));
        for &(target, overwrite) in &executor.arbitrary_storage_targets {
            self.world.enable_arbitrary_storage(target, overwrite);
        }
        for &(target, source) in &executor.arbitrary_storage_copies {
            Arc::make_mut(&mut self.world.state).arbitrary_storage_copies.insert(target, source);
        }
        for &(address, slot) in &executor.arbitrary_storage_cached_slots {
            let slot = SymExpr::constant(cx, slot);
            let cached = SymBoolExpr::constant(cx, true);
            self.world.cache_draw(cx, address, slot, cached);
        }
        for &(address, slot) in &executor.arbitrary_storage_explicit_slots {
            let slot = SymExpr::constant(cx, slot);
            self.world.mark_cheatcode_stored_slot(address, slot, None);
        }
        self.storage_load_hooks.extend(executor.storage_load_hooks.iter().copied());
        self.storage_store_hooks.extend(executor.storage_store_hooks.iter().copied());
        self.mapping_storage_store_hooks
            .extend(executor.mapping_storage_store_hooks.iter().copied());
        self.world.next_snapshot_id = executor.next_snapshot_id;
        self.world.backend_snapshots = executor.backend_snapshots.iter().copied().collect();
        if executor.expects_safe_memory {
            return Err(SymbolicError::Unsupported(
                "symbolic vm.expectSafeMemory inherited from setUp",
            ));
        }
        if executor.broadcasting {
            return Err(SymbolicError::Unsupported("symbolic broadcast inherited from setUp"));
        }
        self.persistent_accounts.extend(executor.persistent_accounts.iter().copied());

        self.pranks = SymbolicPranks::from_executor(cx, executor)?;
        if let Some(accesses) = executor.accesses
            && (executor.recording_accesses || !accesses.reads.is_empty())
        {
            let slots = |cx: &mut SymCx, slots: &HashMap<Address, Vec<U256>>| {
                slots
                    .iter()
                    .map(|(address, slots)| {
                        (*address, slots.iter().map(|slot| SymExpr::constant(cx, *slot)).collect())
                    })
                    .collect()
            };
            self.access_record = Some(AccessRecord {
                reads: slots(cx, &accesses.reads),
                writes: slots(cx, &accesses.writes),
                stopped: !executor.recording_accesses,
            });
        }
        let Some(cheats) = executor.cheatcodes else { return Ok(()) };
        let mut mocked_calls = cheats.mocked_calls.iter().collect::<Vec<_>>();
        mocked_calls.sort_by_key(|(callee, _)| **callee);
        for (callee, mocks) in mocked_calls {
            let callee = SymExpr::constant(cx, address_word(*callee));
            for (mock, returns) in mocks {
                let data = SymBytes::concrete(cx, mock.calldata.to_vec());
                let reverts = returns.front().is_some_and(|data| data.reverts);
                let returns = returns
                    .iter()
                    .map(|data| SymReturnData::from_concrete_bytes(cx, data.data.to_vec()))
                    .collect();
                self.call_mocks.push(CallMock::new(
                    callee.clone(),
                    mock.value,
                    data,
                    returns,
                    reverts,
                ));
            }
        }
        for (callee, mocks) in cheats.mocked_functions.iter() {
            let callee = SymExpr::constant(cx, address_word(*callee));
            for (data, target) in mocks {
                let data = SymBytes::concrete(cx, data.to_vec());
                self.function_mocks.push(FunctionMock::new(callee.clone(), *target, data));
            }
        }
        if let Some(logs) = &cheats.recorded_logs {
            let logs = logs
                .iter()
                .map(|log| {
                    let topics = log
                        .topics
                        .iter()
                        .map(|topic| SymExpr::constant(cx, (*topic).into()))
                        .collect();
                    let data_len = SymExpr::constant(cx, U256::from(log.data.len()));
                    let data = SymBytes::concrete(cx, log.data.to_vec());
                    let emitter = SymExpr::constant(cx, address_word(log.emitter));
                    SymbolicLog::new(topics, data_len, data, emitter)
                })
                .collect();
            self.recorded_logs = Some(logs);
            self.recorded_logs_filter = cheats.recorded_logs_filter.clone();
        }
        let mut expected_calls = cheats
            .expected_calls
            .iter()
            .flat_map(|(callee, calls)| calls.iter().map(move |(key, call)| (callee, key, call)))
            .collect::<Vec<_>>();
        expected_calls.sort_by(|a, b| (a.0, &a.1.0).cmp(&(b.0, &b.1.0)));
        for (callee, (data, scheme), (expected, observed)) in expected_calls {
            if scheme.is_some() {
                return Err(SymbolicError::Unsupported(
                    "symbolic vm.expectCall scheme inherited from setUp",
                ));
            }
            self.expected_calls.push(ExpectedCall {
                callee: SymExpr::constant(cx, address_word(*callee)),
                value: expected.value,
                gas: expected.gas,
                min_gas: expected.min_gas,
                data: SymBytes::concrete(cx, data.to_vec()),
                expected: expected.count,
                observed: *observed,
                exact: expected.call_type == ExpectedCallType::Count,
            });
        }
        if let Some(wallets) = &cheats.wallets {
            const REASON: &str = "symbolic wallets inherited from setUp";
            let addresses = wallets.signers().map_err(|_| SymbolicError::Unsupported(REASON))?;
            self.wallets.extend(addresses);
            // `vm.rememberKeys` signers hash their public keys to their addresses.
            for signer in wallets.local_signers().map_err(|_| SymbolicError::Unsupported(REASON))? {
                signer_address(cx, &signer);
            }
        }
        // `vm.addr` and `vm.rememberKey` in setUp cache their signers, whose public keys hash to
        // the addresses, so these addresses compare with other hashed addresses.
        for signer in cheats.private_key_signers.values() {
            signer_address(cx, signer);
        }
        self.labels.extend(cheats.labels.iter().map(|(address, label)| (*address, label.clone())));
        Ok(())
    }

    pub(crate) fn child(&self, frame: CallFrame) -> Self {
        let mut child = self.clone();
        child.call_depth += 1;
        child.frame = frame;
        child.loops = PathLoops::default();
        child.outer_expected_revert = self.outer_expected_revert || self.expected_revert.is_some();
        child.expected_revert = None;
        child.first_failed_callee = None;
        child.first_reverted_callee = None;
        child.assume_no_revert_next_call = None;
        child
    }

    /// Returns whether a CALL or CREATE issued by this frame runs as its own transaction, as
    /// Forge's call isolation does for calls made by the test, handler, or invariant frame.
    pub(crate) const fn starts_isolated_transaction(&self, executor: &ExecutorView<'_>) -> bool {
        executor.isolate && self.call_depth == 0
    }

    /// Makes this frame the first one of a new transaction, as an isolated call is. The base fee is
    /// zero there unless `vm.fee` set one.
    pub(crate) fn start_isolated_transaction(&mut self, cx: &mut SymCx) {
        self.world.start_isolated_transaction();
        self.call_depth_base = self.call_depth;
        if !self.block.basefee_set {
            self.block.basefee = SymExpr::zero(cx);
        }
    }

    /// Returns whether a CALL or CREATE issued by this frame exceeds the call depth limit.
    pub(crate) const fn at_call_depth_limit(&self) -> bool {
        self.call_depth - self.call_depth_base >= CALL_DEPTH_LIMIT as usize
    }

    /// Gives `accounts` cheatcode access, which Forge only checks on a fork.
    pub(crate) fn allow_cheatcodes<const N: usize>(
        &mut self,
        executor: &ExecutorView<'_>,
        accounts: [Address; N],
    ) {
        if executor.active_fork_id.is_some() {
            self.cheatcode_access.extend(accounts);
        }
    }

    /// Returns whether `account` is known to have cheatcode access or needs none.
    pub(crate) fn has_cheatcode_access(
        &self,
        executor: &ExecutorView<'_>,
        account: Address,
    ) -> bool {
        executor.active_fork_id.is_none()
            || self.cheatcode_access.contains(&account)
            || executor.backend.has_cheatcode_access(account)
    }

    /// Returns whether Forge gives cheatcode access to a contract that this frame creates for
    /// `creator`: the code that creates it needs access, and so does `creator` below the test.
    pub(crate) fn grants_cheatcode_access(
        &self,
        executor: &ExecutorView<'_>,
        creator: Address,
    ) -> bool {
        self.has_cheatcode_access(executor, self.code_address)
            && (self.call_depth == 0 || self.has_cheatcode_access(executor, creator))
    }

    /// Gives the contract of `child`, which this frame creates for `creator`, cheatcode access if
    /// Forge does. For the CREATE2 deployer, the call to it decides.
    pub(crate) fn share_cheatcode_access(
        &mut self,
        executor: &ExecutorView<'_>,
        creator: Address,
        child: &mut Self,
    ) {
        let shares = if executor.is_create2_deployer(self.code_address) {
            std::mem::take(&mut self.shares_access)
        } else {
            self.grants_cheatcode_access(executor, creator)
        };
        if shares {
            child.allow_cheatcodes(executor, [child.address]);
        }
    }

    /// Returns the program counter and then the return addresses on the stack, the outermost first.
    /// The nested calls of a recursion repeat them, so each call has places of its own.
    pub(crate) fn place(&self, code: &SymCode) -> Vec<usize> {
        std::iter::once(self.pc).chain(self.stack_labels(code).map(|(_, pc)| pc)).collect()
    }

    /// Returns the program counter and then the return addresses of a [`Self::place`], so an
    /// internal function called from different sites does not count as one loop. Each address
    /// counts once, so the return address a recursive call pushes again keeps the key and recursion
    /// stays bounded.
    pub(crate) fn loop_key(place: &[usize]) -> Vec<usize> {
        let mut key = vec![place[0]];
        for pc in &place[1..] {
            if !key[1..].contains(pc) {
                key.push(*pc);
            }
        }
        key
    }

    /// Returns the arm of the `JUMPI` that the path just ran.
    pub(crate) fn branch_arm(&self, code: &SymCode, jumped: bool) -> BranchArm {
        BranchArm { pc: self.pc, jumped, labels: self.stack_labels(code).collect() }
    }

    /// Returns the return addresses on the stack, the outermost first, each with its distance from
    /// the top. Data that equals the offset of a `JUMPDEST` is among them.
    fn stack_labels(&self, code: &SymCode) -> impl Iterator<Item = (usize, usize)> {
        let top = self.stack.len().saturating_sub(1);
        self.stack
            .iter()
            .enumerate()
            .filter_map(move |(index, word)| {
                let pc = word.as_const().and_then(|word| usize::try_from(word).ok())?;
                Some((top - index, pc))
            })
            .filter(|(_, pc)| code.is_valid_jumpdest(*pc).is_ok_and(|valid| valid))
    }

    /// Records for the paths that parted from this one in its call what it ran since and, if it
    /// `completed` the call, that it did. A loop that it ran past `symbolic.loop` shows nothing
    /// about the paths that parted from it in that loop.
    pub(crate) fn leave_loops(&self, completed: bool) {
        let loops = &self.loops;
        let past_bound = loops
            .jumps
            .values()
            .map(|jumps| jumps.first_forks.end..jumps.forks_past_bound)
            .filter(|forks| !forks.is_empty())
            .collect::<Vec<_>>();
        let recursions = loops.recursions();
        let merged = (!loops.forks.is_empty() && !loops.merged_arms.is_empty()).then(|| {
            Arc::new(MergedPath {
                merged_arms: loops.merged_arms.clone(),
                constraints: self.constraints.clone(),
                replayable_storage: self.world.replay_storage_symbols(),
                witness: self.witness.clone(),
            })
        });
        for (index, fork) in loops.forks.iter().enumerate() {
            if past_bound.iter().any(|forks| forks.contains(&index)) {
                continue;
            }
            let mut fork = fork.lock().unwrap();
            fork.completed |= completed;
            fork.arms.extend(&loops.arms);
            fork.recursions.extend(recursions.iter().cloned());
            fork.merged.extend(merged.clone());
        }
    }

    pub(crate) fn storage_hook_child(&self, frame: CallFrame) -> Self {
        let mut child = self.child(frame);
        child.frame.is_storage_hook = true;
        child.storage_hook_active = true;
        child.outer_expected_revert = false;
        child.recorded_logs = None;
        child.recorded_logs_filter = RecordedLogsFilter::default();
        child.access_record = None;
        child.expected_emits.clear();
        child.expected_calls.clear();
        child.expected_creates.clear();
        child.call_mocks.clear();
        child.function_mocks.clear();
        child.set_branch_target(None);
        child.summary_trace = None;
        child
    }

    /// Puts back the cheatcode state of `state`, the frame a storage hook callback interrupted,
    /// that [`Self::storage_hook_child`] set aside. Like Forge, this drops what the callback did
    /// to it.
    pub(crate) fn restore_storage_hook_state(&mut self, state: &Self) {
        self.recorded_logs = state.recorded_logs.clone();
        self.recorded_logs_filter = state.recorded_logs_filter.clone();
        self.recorded_logs_generation = state.recorded_logs_generation;
        self.access_record = state.access_record.clone();
        self.expected_emits = state.expected_emits.clone();
        self.expected_calls = state.expected_calls.clone();
        self.expected_creates = state.expected_creates.clone();
        self.call_mocks = state.call_mocks.clone();
        self.function_mocks = state.function_mocks.clone();
    }

    /// Loads a 32-byte word from memory. For a symbolic offset, the top-level `Ite` guards of the
    /// word or of its bytes that the path constraints already decide are peeled.
    ///
    /// This only simplifies the returned word without writing back to memory. Running before a
    /// deferred feasibility check is sound because `self.constraints` and
    /// `self.needs_feasibility_check` stay intact, so unsatisfiable paths are still discarded.
    pub(crate) fn load_memory_word(&mut self, cx: &mut SymCx, offset: SymExpr) -> SymExpr {
        let minimum_offset = self.lower_bound_usize(&offset);
        let maximum_offset = self.upper_bound_usize(cx, &offset);
        if self.frame.memory.has_symbolic_len_writes()
            && let Some(word) =
                self.frame.memory.try_load_aligned_word(cx, &offset, minimum_offset, maximum_offset)
        {
            return self.peel_word_ite(cx, word);
        }
        let selected = offset.as_const().is_none();
        let bytes =
            self.frame.memory.load_word_bytes_offset(cx, offset, minimum_offset, maximum_offset);
        let mut parts = match bytes.try_word_at(cx, 0) {
            Some(word) if !selected => return word,
            Some(word) => vec![word],
            None => (0..32).map(|idx| bytes.byte(cx, idx)).collect(),
        };
        if !self.constraints.is_empty()
            && parts.iter().any(|part| matches!(part.kind(), SymExprKind::Ite(..)))
        {
            let facts = ConstraintFacts::cached(cx, &self.constraints);
            for part in &mut parts {
                while let SymExprKind::Ite(cond, then_expr, else_expr) = part.kind() {
                    match facts.eval_known_bool(cond) {
                        Some(true) => *part = then_expr.clone(),
                        Some(false) => *part = else_expr.clone(),
                        None => break,
                    }
                }
            }
        }
        if let [word] = &parts[..] { word.clone() } else { SymExpr::from_bytes(cx, parts) }
    }

    /// Loads a 32-byte word from calldata, peeling top-level `Ite` guards decided by path
    /// constraints when calldata has a symbolic length.
    pub(crate) fn load_calldata_word(&self, cx: &mut SymCx, offset: SymExpr) -> SymExpr {
        let word = self.frame.calldata.load_word(cx, offset);
        if self.frame.calldata.has_symbolic_len() { self.peel_word_ite(cx, word) } else { word }
    }

    fn peel_word_ite(&self, cx: &mut SymCx, mut word: SymExpr) -> SymExpr {
        if self.constraints.is_empty() || !matches!(word.kind(), SymExprKind::Ite(..)) {
            return word;
        }
        let facts = ConstraintFacts::cached(cx, &self.constraints);
        while let SymExprKind::Ite(cond, then_expr, else_expr) = word.kind() {
            match facts.eval_known_bool(cond) {
                Some(true) => word = then_expr.clone(),
                Some(false) => word = else_expr.clone(),
                None => break,
            }
        }
        word
    }

    pub(crate) fn copy_call_output_offset(
        &mut self,
        cx: &mut SymCx,
        dest: SymExpr,
        size: &BoundedCopySize,
    ) -> Result<(), SymbolicError> {
        let dest = self.memory_offset(dest);
        let CallFrame { memory, return_data, .. } = &mut self.frame;
        memory.copy_call_output_offset(cx, dest, size, return_data)
    }

    pub(crate) fn constrained_usize(&self, cx: &mut SymCx, expr: &SymExpr) -> Option<usize> {
        self.constrained_usize_checked(cx, expr).and_then(Result::ok)
    }

    pub(crate) fn constrained_usize_checked(
        &self,
        cx: &mut SymCx,
        expr: &SymExpr,
    ) -> Option<Result<usize, U256>> {
        self.constrained_word(cx, expr).map(|value| usize::try_from(value).map_err(|_| value))
    }

    /// Returns the memory offset `word` with the bounds that this path puts on it.
    ///
    /// The positions of a range after a very large `word` may wrap around to zero, which only a
    /// range of size zero allows, so such a word has no lower bound.
    pub(crate) fn memory_offset(&self, word: SymExpr) -> MemoryOffset {
        let bounds = &mut BoundAnalysis::default();
        let maximum = self.expr_upper_bound(&word, bounds);
        let minimum = if maximum <= U256::MAX - U256::from(usize::MAX) {
            self.expr_lower_bound(&word, bounds).saturating_to()
        } else {
            0
        };
        MemoryOffset { word, minimum, maximum: usize::try_from(maximum).ok() }
    }

    pub(crate) fn upper_bound_usize(&self, _cx: &mut SymCx, expr: &SymExpr) -> Option<usize> {
        usize::try_from(self.expr_upper_bound(expr, &mut BoundAnalysis::default())).ok()
    }

    /// Returns a conservative lower bound for values representable as host memory offsets.
    pub(crate) fn lower_bound_usize(&self, expr: &SymExpr) -> usize {
        self.expr_lower_bound(expr, &mut BoundAnalysis::default()).saturating_to()
    }

    pub(crate) fn constrained_word(&self, cx: &mut SymCx, expr: &SymExpr) -> Option<U256> {
        let result = expr.as_const().or_else(|| {
            self.constraints
                .iter()
                .find_map(|constraint| {
                    constraint.forces_expr_const_with_context(expr, &self.constraints)
                })
                .or_else(|| self.constrained_expr_value(cx, expr))
        });
        if result.is_none()
            && cx.is_recording_concrete_ite_split()
            && let Some(cond) = self.concrete_ite_split(cx, expr)
        {
            cx.record_concrete_ite_split(cond);
        }
        result
    }

    /// Adds the equalities that the world's latest storage reads at fixed symbolic keys made, and
    /// the preferences their zero-init reads made.
    pub(crate) fn link_slot_symbols(&mut self) {
        for link in self.world.take_slot_symbol_links() {
            if !self.constraints.contains(&link) {
                self.constraints.push(link);
            }
        }
        for preference in self.world.take_unaliased_slot_preferences() {
            if !self.witness_preferences.contains(&preference) {
                self.witness_preferences.push(preference);
            }
        }
    }

    /// Adds the bounds that the world's latest unknown-account code reads made.
    pub(crate) fn link_account_constraints(&mut self) {
        for constraint in self.world.take_account_constraints() {
            if !self.constraints.contains(&constraint) {
                self.constraints.push(constraint);
            }
        }
    }

    pub(crate) fn constrained_expr_value(&self, cx: &mut SymCx, expr: &SymExpr) -> Option<U256> {
        if let Some(value) = expr.eval() {
            return Some(value);
        }
        if let Some(value) = expr.known_word() {
            return Some(value);
        }
        if self.constraints.is_empty() {
            return None;
        }

        let mut vars = SymbolicVars::default();
        expr.collect_eval_vars(&mut vars);
        let var_count = vars.len();
        let mut facts = None;
        let model = collect_forced_vars(cx, &self.constraints, &vars, &mut facts);
        if model.len() == var_count && !expr.contains_array_select() {
            return expr.eval_model_recording_keccak_preimages(cx, &model).ok();
        }
        if model.is_empty() && !expr.contains_ite() && expr.kind().get_var().is_some() {
            return None;
        }

        // A free input can still drop out once forced inputs and known branch conditions are
        // substituted, such as `t` in a merged `s != 0 && s <= t` on a path where `s == 0`,
        // or the dead arm of `ite(cond, a, b)` once `cond` or `!cond` is in the constraints.
        let facts = facts.unwrap_or_else(|| ConstraintFacts::cached(cx, &self.constraints));
        let mut cache = SimplifyCache::default();
        let expr = simplify_expr_cached(cx, expr, &model, &facts, &mut cache);
        if expr.has_eval_vars() {
            return None;
        }
        expr.eval_model_recording_keccak_preimages(cx, &SymbolicModel::default()).ok()
    }

    /// Returns the truth value of `cond` when the path constraints already fix it syntactically
    /// or through forced inputs.
    pub(crate) fn constrained_bool(&self, cx: &mut SymCx, cond: &SymBoolExpr) -> Option<bool> {
        if let Some(value) = cond.as_const() {
            return Some(value);
        }
        if self.constraints.is_empty() {
            return None;
        }
        let facts = ConstraintFacts::cached(cx, &self.constraints);
        if let Some(value) = facts.eval_known_bool(cond) {
            return Some(value);
        }
        let mut vars = SymbolicVars::default();
        cond.collect_eval_vars(&mut vars);
        let model = collect_forced_vars(cx, &self.constraints, &vars, &mut Some(facts.clone()));
        let mut cache = SimplifyCache::default();
        let simplified = simplify_bool_cached(cx, cond, &model, &facts, &mut cache);
        facts.eval_known_bool(&simplified)
    }

    /// Returns the condition of an `Ite` inside `expr` when splitting on it resolves `expr` to
    /// concrete words under the path constraints.
    ///
    /// Splitting triggers when every arm of the nested `Ite` tree resolves to a concrete word,
    /// or when one arm resolves to a concrete word and the condition does not mention `Keccak`
    /// (avoiding splits on `storage_base` slot-match chains).
    pub(crate) fn concrete_ite_split(&self, cx: &mut SymCx, expr: &SymExpr) -> Option<SymBoolExpr> {
        if !expr.contains_ite() {
            return None;
        }
        let simplified = simplify_expr_with_constraints(cx, &self.constraints, expr);
        if !simplified.has_eval_vars() {
            return None;
        }
        let cond = simplified.first_ite_condition()?;
        if cond.contains_gasleft() {
            return None;
        }
        // Splitting on a condition that the path fixes would run the current step again for ever.
        if ConstraintFacts::cached(cx, &self.constraints).eval_known_bool(&cond).is_some() {
            return None;
        }
        let mut probe = self.constraints.clone();
        let not_cond = cond.clone().not(cx);
        let branches = [cond.clone(), not_cond.clone()];
        let depth = MAX_CONCRETE_ITE_SPLIT_DEPTH - 1;
        if branches_resolve_to_concrete(cx, &mut probe, &simplified, branches, depth) {
            return Some(cond);
        }
        let one_concrete = !cond.contains_keccak()
            && [cond.clone(), not_cond].into_iter().any(|branch| {
                probe.push(branch);
                let ok = !simplify_expr_with_constraints(cx, &probe, &simplified).has_eval_vars();
                probe.pop();
                ok
            });
        one_concrete.then_some(cond)
    }

    pub(crate) fn split_corpus_seed_models(
        &self,
        condition: &SymBoolExpr,
    ) -> (Vec<Arc<SymbolicModel>>, Vec<Arc<SymbolicModel>>) {
        Self::partition_seed_models(&self.corpus_seed_models, condition)
    }

    pub(crate) fn partition_seed_models(
        models: &[Arc<SymbolicModel>],
        condition: &SymBoolExpr,
    ) -> (Vec<Arc<SymbolicModel>>, Vec<Arc<SymbolicModel>>) {
        let mut true_models = Vec::new();
        let mut false_models = Vec::new();
        for model in models {
            match condition.eval_model_if_complete(model.as_ref()) {
                Ok(Some(true)) => true_models.push(Arc::clone(model)),
                Ok(Some(false)) => false_models.push(Arc::clone(model)),
                Ok(None) | Err(_) => {
                    true_models.push(Arc::clone(model));
                    false_models.push(Arc::clone(model));
                }
            }
        }
        (true_models, false_models)
    }

    pub(crate) fn set_corpus_seed_models(&mut self, models: Vec<Arc<SymbolicModel>>) {
        self.corpus_seed_models = models;
    }

    pub(crate) const fn corpus_seed_model_count(&self) -> usize {
        self.corpus_seed_models.len()
    }

    pub(crate) const fn set_branch_target(&mut self, target: Option<SymbolicBranchTarget>) {
        self.branch_target = target;
        self.branch_target_reached = false;
    }

    pub(crate) const fn branch_target(&self) -> Option<SymbolicBranchTarget> {
        self.branch_target
    }

    pub(crate) const fn mark_branch_target_reached(&mut self) {
        self.branch_target_reached = true;
    }

    pub(crate) fn inherit_branch_target_progress(&mut self, child: &Self) {
        if self.branch_target == child.branch_target && child.branch_target_reached {
            self.mark_branch_target_reached();
        }
    }

    pub(crate) fn take_noncommitting_check_state(&mut self, check: &mut Self) {
        self.constraints = std::mem::take(&mut check.constraints);
        self.merged_conditions = std::mem::take(&mut check.merged_conditions);
        self.witness_preferences = std::mem::take(&mut check.witness_preferences);
        self.next_symbol = self.next_symbol.max(check.next_symbol);
        self.svm_returns = std::mem::take(&mut check.svm_returns);
        self.random_returns = std::mem::take(&mut check.random_returns);
        self.from_loop_invariant_havoc |= check.from_loop_invariant_havoc;
        self.world.merge_check_metadata_from(&check.world);
    }

    /// Returns whether this path of a check that started from `base` recorded something that the
    /// replay needs. The steps after the check then have to keep it, with the path's constraints.
    pub(crate) fn check_binds_later_steps(&self, base: &Self, executor: &ExecutorView<'_>) -> bool {
        self.svm_returns.len() > base.svm_returns.len()
            || self.random_returns.len() > base.random_returns.len()
            || self.witness_preferences.len() > base.witness_preferences.len()
            || self.world.check_metadata_changed_from(&base.world, executor)
    }

    pub(crate) fn take_call_outcome_state(&mut self, child: &mut Self) {
        self.constraints = std::mem::take(&mut child.constraints);
        self.merged_conditions = std::mem::take(&mut child.merged_conditions);
        self.witness = child.witness.take();
        self.witness_preferences = std::mem::take(&mut child.witness_preferences);
        self.next_symbol = child.next_symbol;
        self.svm_returns = std::mem::take(&mut child.svm_returns);
        self.random_returns = std::mem::take(&mut child.random_returns);
        self.inherit_branch_target_progress(child);
        self.mapping_hook_keccak_preimages =
            std::mem::take(&mut child.mapping_hook_keccak_preimages);
        self.recorded_logs = child.recorded_logs.take();
        self.recorded_logs_filter = std::mem::take(&mut child.recorded_logs_filter);
        self.recorded_logs_generation = child.recorded_logs_generation;
        self.assertion_failed |= child.assertion_failed;
        self.expected_revert_failed |= child.expected_revert_failed;
        self.state_snapshot_failure |= child.state_snapshot_failure;
        self.from_loop_invariant_havoc |= child.from_loop_invariant_havoc;
        self.expected_emits = child.expected_emits.clone();
        self.take_inspector_state(child);
        self.persistent_writes = std::mem::take(&mut child.persistent_writes);
        // Results of unknown calls stay observed even when the frame that made them reverts.
        self.unknown_calls = std::mem::take(&mut child.unknown_calls);
    }

    /// Takes the cheatcode state of `other`, which survives reverts and exceptional halts.
    fn take_inspector_state(&mut self, other: &mut Self) {
        self.reads_origin |= other.reads_origin;
        self.pranks = std::mem::take(&mut other.pranks);
        self.reverter = other.reverter;
        self.access_record = other.access_record.take();
        self.block = other.block.clone();
        self.gas_price = other.gas_price.clone();
        self.wallets = std::mem::take(&mut other.wallets);
        self.labels = std::mem::take(&mut other.labels);
        self.symbolic_labels = std::mem::take(&mut other.symbolic_labels);
        self.persistent_accounts = std::mem::take(&mut other.persistent_accounts);
        self.cheatcode_access = std::mem::take(&mut other.cheatcode_access);
        self.expected_calls = std::mem::take(&mut other.expected_calls);
        self.expected_creates = std::mem::take(&mut other.expected_creates);
        self.call_mocks = std::mem::take(&mut other.call_mocks);
        self.function_mocks = std::mem::take(&mut other.function_mocks);
        self.storage_load_hooks = std::mem::take(&mut other.storage_load_hooks);
        self.storage_store_hooks = std::mem::take(&mut other.storage_store_hooks);
        self.mapping_storage_store_hooks = std::mem::take(&mut other.mapping_storage_store_hooks);
    }

    /// Sets the block hashes that the caller sees after a call it made from `outer` ended.
    ///
    /// Forge keeps the hashes of `vm.setBlockhash` in the running state, outside the journal, so a
    /// failed call leaves the ones it set. If it restored a snapshot, it leaves the ones set before
    /// the first restore. An `isolated` call runs as its own transaction, whose hashes end with it,
    /// unless a snapshot it restored replaced the running state.
    pub(crate) fn settle_block_hashes(&mut self, outer: &Self, succeeded: bool, isolated: bool) {
        let writes = &self.persistent_writes[outer.persistent_writes.len()..];
        let replaced = writes.iter().find_map(|write| match write {
            PersistentWrite::Restore { block_hashes, .. } => Some(block_hashes),
            _ => None,
        });
        let block_hashes = match replaced {
            Some(_) if succeeded => return,
            _ if isolated => &outer.block.block_hashes,
            Some(block_hashes) => block_hashes,
            None => return,
        };
        self.block.block_hashes = block_hashes.clone();
    }

    /// Drops logs recorded by a failed call that started with `len` logs in `generation`.
    ///
    /// If the buffer was replaced during the call, every log it holds was recorded by the call.
    pub(crate) fn discard_failed_call_logs(&mut self, len: usize, generation: u64) {
        if let Some(logs) = &mut self.recorded_logs {
            logs.truncate(if generation == self.recorded_logs_generation { len } else { 0 });
        }
    }

    /// Records the revert of a cheatcode or console call to `callee`, which can be the reverter of
    /// a pending `vm.expectRevert` or `vm.assumeNoRevert`, including one this frame set.
    pub(crate) fn record_cheatcode_revert(&mut self, cx: &mut SymCx, callee: Address) {
        let word = SymExpr::constant(cx, address_word(callee));
        self.first_failed_callee.get_or_insert_with(|| word.clone());
        self.first_reverted_callee.get_or_insert_with(|| word.clone());
        self.reverter.get_or_insert(callee);
        if let Some(assumption) = &mut self.assume_no_revert_next_call {
            assumption.reverted_by.get_or_insert(word);
        }
    }

    /// Returns a reason string if any un-symbolized or unmodeled state changed between `pre` and
    /// `self` during an inductive Phase 2 transition, so the caller can fail closed as
    /// `Incomplete`.
    pub(crate) fn unmodeled_inductive_state_change(
        &self,
        pre: &Self,
        executor: &ExecutorView<'_>,
    ) -> Option<&'static str> {
        if let Some(reason) = self.world.unmodeled_inductive_state_change(&pre.world, executor) {
            return Some(reason);
        }
        if self.block.blob_hashes != pre.block.blob_hashes {
            return Some("inductive phase 2 handler modified unmodeled block.blobhashes");
        }
        if self.block.block_hashes != pre.block.block_hashes {
            return Some("inductive phase 2 handler modified unmodeled block hashes");
        }
        if self.block.slot_num != pre.block.slot_num {
            return Some("inductive phase 2 handler modified unmodeled block.slotnum");
        }
        if self.call_mocks != pre.call_mocks {
            return Some("inductive phase 2 handler modified vm.mockCall state");
        }
        if self.function_mocks != pre.function_mocks {
            return Some("inductive phase 2 handler modified vm.mockFunction state");
        }
        if self.pranks != pre.pranks {
            return Some("inductive phase 2 handler modified vm.prank state");
        }
        if self.persistent_accounts != pre.persistent_accounts {
            return Some("inductive phase 2 handler modified vm.makePersistent state");
        }
        if self.storage_load_hooks != pre.storage_load_hooks
            || self.storage_store_hooks != pre.storage_store_hooks
            || self.mapping_storage_store_hooks != pre.mapping_storage_store_hooks
        {
            return Some("inductive phase 2 handler modified storage hooks");
        }
        if self.labels != pre.labels || self.symbolic_labels != pre.symbolic_labels {
            return Some("inductive phase 2 handler modified vm.label state");
        }
        if self.wallets != pre.wallets {
            return Some("inductive phase 2 handler modified vm wallet state");
        }
        if self.recorded_logs != pre.recorded_logs
            || self.recorded_logs_generation != pre.recorded_logs_generation
        {
            return Some("inductive phase 2 handler modified vm.recordLogs state");
        }
        if self.access_record != pre.access_record {
            return Some("inductive phase 2 handler modified vm.record access recording state");
        }
        if self.expected_calls != pre.expected_calls
            || self.expected_creates != pre.expected_creates
            || self.expected_emits != pre.expected_emits
            || self.expected_revert != pre.expected_revert
        {
            return Some("inductive phase 2 handler modified cheatcode expectations");
        }
        if self.svm_returns.len() != pre.svm_returns.len() {
            return Some("inductive phase 2 handler called svm helper");
        }
        if self.random_returns.len() != pre.random_returns.len() {
            return Some("inductive phase 2 handler called vm.random helper");
        }
        None
    }

    pub(crate) fn take_reverted_top_level_effects(&mut self, mut reverted: Self) {
        if reverted.returned_unmet {
            *self = reverted;
            return;
        }
        let recorded_logs_len = self.recorded_logs.as_ref().map_or(0, Vec::len);
        let recorded_logs_generation = self.recorded_logs_generation;
        self.take_noncommitting_check_state(&mut reverted);
        self.world.keep_cached_slots_from(&reverted.world);
        reverted.settle_block_hashes(self, false, false);
        self.take_inspector_state(&mut reverted);
        self.world.take_snapshots_from(&mut reverted.world);
        self.recorded_logs = reverted.recorded_logs;
        self.recorded_logs_filter = reverted.recorded_logs_filter;
        self.recorded_logs_generation = reverted.recorded_logs_generation;
        self.discard_failed_call_logs(recorded_logs_len, recorded_logs_generation);
        self.expected_revert = reverted.expected_revert;
        self.first_failed_callee = reverted.first_failed_callee;
        self.first_reverted_callee = reverted.first_reverted_callee;
        self.assertion_failed = reverted.assertion_failed;
        self.state_snapshot_failure = reverted.state_snapshot_failure;
        self.expected_emits = reverted.expected_emits;
    }

    /// Returns whether the top-level call that led from `before` to this state left anything
    /// behind that a later call or check can observe.
    ///
    /// If not, a concrete sequence reaches the same state without the call, so whatever can follow
    /// here can also follow `before`. All fields are listed, so that a new one has to be sorted in.
    pub(crate) fn call_changed_state(&self, before: &Self) -> bool {
        let Self {
            block,
            gas_price,
            world,
            pranks,
            recorded_logs,
            recorded_logs_filter,
            access_record,
            assertion_failed,
            state_snapshot_failure,
            expected_revert,
            assume_no_revert_next_call,
            expected_emits,
            expected_calls,
            expected_creates,
            call_mocks,
            function_mocks,
            persistent_accounts,
            wallets,
            labels,
            symbolic_labels,
            storage_load_hooks,
            storage_store_hooks,
            mapping_storage_store_hooks,
            // Only a successful call hands these on.
            expected_revert_failed,
            storage_hook_active,
            pending_storage_hook_revert,
            persistent_writes,
            // Only matter to an expectation that is pending, which counts as a change below.
            first_failed_callee: _,
            first_reverted_callee: _,
            // Conditions of the path, and values that are free to differ in every call.
            constraints: _,
            merged_conditions: _,
            witness: _,
            witness_preferences: _,
            next_symbol: _,
            svm_returns: _,
            random_returns: _,
            recorded_logs_generation: _,
            // The next call starts without them, or keeps them for the whole run.
            depth: _,
            call_depth: _,
            call_depth_base: _,
            origin_word: _,
            ffi_enabled: _,
            frame: _,
            root_calldata: _,
            invariant_predicate: _,
            corpus_seed_models: _,
            branch_target: _,
            branch_target_reached: _,
            needs_feasibility_check: _,
            loops: _,
            outer_expected_revert: _,
            test_revert_expected: _,
            skip_payloads: _,
            memory_halt_pc: _,
            mapping_hook_keccak_preimages: _,
            // A later call that lacks this access reports incomplete.
            cheatcode_access: _,
            invariant_assume: _,
            pending_loop_outcome: _,
            from_loop_invariant_havoc: _,
            summary_trace: _,
            // A mode that a run keeps.
            unbounded_input_lengths: _,
            // Only fuzz tests and equivalence checks use these.
            reverter: _,
            unknown_calls: _,
            reads_origin: _,
        } = self;
        expected_revert.is_some()
            || assume_no_revert_next_call.is_some()
            || before.expected_revert.is_some()
            || before.assume_no_revert_next_call.is_some()
            || *block != before.block
            || *gas_price != before.gas_price
            || *pranks != before.pranks
            || *recorded_logs != before.recorded_logs
            || *recorded_logs_filter != before.recorded_logs_filter
            || *access_record != before.access_record
            || *assertion_failed != before.assertion_failed
            || *state_snapshot_failure != before.state_snapshot_failure
            || *expected_emits != before.expected_emits
            || *expected_calls != before.expected_calls
            || *expected_creates != before.expected_creates
            || *call_mocks != before.call_mocks
            || *function_mocks != before.function_mocks
            || *persistent_accounts != before.persistent_accounts
            || *wallets != before.wallets
            || *labels != before.labels
            || *symbolic_labels != before.symbolic_labels
            || *storage_load_hooks != before.storage_load_hooks
            || *storage_store_hooks != before.storage_store_hooks
            || *mapping_storage_store_hooks != before.mapping_storage_store_hooks
            || *expected_revert_failed != before.expected_revert_failed
            || *storage_hook_active != before.storage_hook_active
            || *pending_storage_hook_revert != before.pending_storage_hook_revert
            || persistent_writes.len() != before.persistent_writes.len()
            || world.call_changed_state(&before.world)
    }

    /// Returns `true` if the path can be materialized into a replayable corpus seed.
    ///
    /// Gas-dependent constraints are never modeled, so a seed for such a path would carry a
    /// fabricated `gasleft()` value; skip the seed rather than failing the whole run.
    pub(crate) fn can_materialize_seed(&self) -> bool {
        !self.constraints.iter().any(SymBoolExpr::contains_gasleft)
    }

    pub(crate) const fn satisfies_branch_target(&self) -> bool {
        self.branch_target.is_none() || self.branch_target_reached
    }

    pub(crate) const fn defer_feasibility_check(&mut self) {
        self.needs_feasibility_check = true;
    }

    pub(crate) const fn has_deferred_feasibility_check(&self) -> bool {
        self.needs_feasibility_check
    }

    pub(crate) const fn take_deferred_feasibility_check(&mut self) -> bool {
        let needs_check = self.needs_feasibility_check;
        self.needs_feasibility_check = false;
        needs_check
    }

    /// Returns an upper bound of `expr` on this path, `U256::MAX` if the analysis finds none.
    fn expr_upper_bound(&self, expr: &SymExpr, bounds: &mut BoundAnalysis) -> U256 {
        if let Some(bound) = bounds.upper.get(expr) {
            return *bound;
        }
        if let Some(value) = expr.as_const() {
            return value;
        }

        let constraint_bound = self.constraint_upper_bound(expr);
        let structural_bound = bounds.remaining.checked_sub(1).map(|next| {
            bounds.remaining = next;
            match expr.kind() {
                SymExprKind::TernOp(SymTernOp::MulDiv, ..) => U256::MAX,
                // A zero modulus gives zero.
                SymExprKind::TernOp(_, _, _, modulus) => {
                    self.expr_upper_bound(modulus, bounds).saturating_sub(U256::ONE)
                }
                SymExprKind::Ite(condition, left, right) => {
                    let left_bound = self.expr_upper_bound(left, bounds);
                    let right_bound = self.expr_upper_bound(right, bounds);
                    let remaining = &mut bounds.remaining;
                    // The larger bound does not count where the condition orders the operands.
                    if left_bound > right_bound
                        && condition.implies_unsigned_less_or_equal(true, left, right, remaining)
                    {
                        right_bound
                    } else if right_bound > left_bound
                        && condition.implies_unsigned_less_or_equal(false, right, left, remaining)
                    {
                        left_bound
                    } else {
                        left_bound.max(right_bound)
                    }
                }
                SymExprKind::BinOp(op, left, right) => match op {
                    SymBinOp::Add => match self.expr_upper_bound(left, bounds) {
                        U256::MAX => U256::MAX,
                        left => left.saturating_add(self.expr_upper_bound(right, bounds)),
                    },
                    SymBinOp::Mul => match self.expr_upper_bound(left, bounds) {
                        U256::MAX => U256::MAX,
                        left => left.saturating_mul(self.expr_upper_bound(right, bounds)),
                    },
                    SymBinOp::UDiv => match right.as_const() {
                        Some(divisor) => self
                            .expr_upper_bound(left, bounds)
                            .checked_div(divisor)
                            .unwrap_or_default(),
                        None => U256::MAX,
                    },
                    SymBinOp::URem => match right.as_const() {
                        Some(divisor) => divisor.saturating_sub(U256::ONE),
                        None => self.expr_upper_bound(left, bounds),
                    },
                    SymBinOp::And => {
                        let left_bound = self.expr_upper_bound(left, bounds);
                        left_bound.min(self.expr_upper_bound(right, bounds))
                    }
                    SymBinOp::Shr => match right.as_const() {
                        Some(shift) => self.expr_upper_bound(left, bounds) >> shift,
                        None => U256::MAX,
                    },
                    SymBinOp::Shl => match right.as_const() {
                        Some(shift) if shift >= U256::from(256) => U256::ZERO,
                        Some(shift) => self
                            .expr_upper_bound(left, bounds)
                            .checked_shl(shift.to())
                            .unwrap_or(U256::MAX),
                        None => U256::MAX,
                    },
                    SymBinOp::Sub => {
                        if let Some(difference) = left.constant_difference(right) {
                            return difference;
                        }
                        match self.expr_upper_bound(left, bounds) {
                            U256::MAX => U256::MAX,
                            left_bound
                                if self.expressions_are_unsigned_ordered(right, left, bounds) =>
                            {
                                left_bound.saturating_sub(self.expr_lower_bound(right, bounds))
                            }
                            _ => U256::MAX,
                        }
                    }
                    SymBinOp::SDiv
                    | SymBinOp::SRem
                    | SymBinOp::Or
                    | SymBinOp::Xor
                    | SymBinOp::Sar
                    | SymBinOp::MulHigh => U256::MAX,
                },
                SymExprKind::ArraySelect { is_byte: true, .. } => U256::from(0xffu8),
                SymExprKind::ArraySelect { is_byte: false, .. }
                | SymExprKind::Const(_)
                | SymExprKind::Var(_)
                | SymExprKind::GasLeft(_)
                | SymExprKind::Keccak { .. }
                | SymExprKind::Hash { .. }
                | SymExprKind::Not(_) => U256::MAX,
            }
        });

        let bound = constraint_bound.min(structural_bound.unwrap_or(U256::MAX));
        bounds.upper.insert(expr.clone(), bound);
        bound
    }

    fn expressions_are_unsigned_ordered(
        &self,
        left: &SymExpr,
        right: &SymExpr,
        bounds: &mut BoundAnalysis,
    ) -> bool {
        if left == right {
            return true;
        }
        let key = (left.clone(), right.clone());
        if let Some(ordered) = bounds.ordering.get(&key) {
            return *ordered;
        }
        let Some(next) = bounds.remaining.checked_sub(1) else { return false };
        bounds.remaining = next;

        let ordered = if let (Some(left), Some(right)) = (left.as_const(), right.as_const()) {
            left <= right
        } else if let SymExprKind::Ite(condition, then_value, else_value) = left.kind() {
            let then_ordered = condition.implies_unsigned_less_or_equal(
                true,
                then_value,
                right,
                &mut bounds.remaining,
            ) || self
                .expressions_are_unsigned_ordered(then_value, right, bounds);
            let else_ordered = condition.implies_unsigned_less_or_equal(
                false,
                else_value,
                right,
                &mut bounds.remaining,
            ) || self
                .expressions_are_unsigned_ordered(else_value, right, bounds);
            then_ordered && else_ordered
        } else if let SymExprKind::Ite(condition, then_value, else_value) = right.kind() {
            let then_ordered = condition.implies_unsigned_less_or_equal(
                true,
                left,
                then_value,
                &mut bounds.remaining,
            ) || self.expressions_are_unsigned_ordered(left, then_value, bounds);
            let else_ordered = condition.implies_unsigned_less_or_equal(
                false,
                left,
                else_value,
                &mut bounds.remaining,
            ) || self.expressions_are_unsigned_ordered(left, else_value, bounds);
            then_ordered && else_ordered
        } else {
            false
        };
        // Otherwise a constraint may state the order, such as the check of a slice's range.
        let ordered = ordered
            || self.constraints.iter().any(|constraint| {
                let mut remaining = MAX_BOUND_ANALYSIS_VISITS;
                constraint.implies_unsigned_less_or_equal(true, left, right, &mut remaining)
            })
            || self.expr_upper_bound(left, bounds) <= self.expr_lower_bound(right, bounds);
        bounds.ordering.insert(key, ordered);
        ordered
    }

    /// Returns a lower bound of `expr` on this path, zero if the analysis finds none.
    fn expr_lower_bound(&self, expr: &SymExpr, bounds: &mut BoundAnalysis) -> U256 {
        if let Some(bound) = bounds.lower.get(expr) {
            return *bound;
        }
        if let Some(value) = expr.as_const() {
            return value;
        }
        let Some(next) = bounds.remaining.checked_sub(1) else {
            return U256::ZERO;
        };
        bounds.remaining = next;

        let bound = match expr.kind() {
            SymExprKind::Ite(_, left, right) => {
                let left_bound = self.expr_lower_bound(left, bounds);
                left_bound.min(self.expr_lower_bound(right, bounds))
            }
            SymExprKind::BinOp(op, left, right) => match (op, right.as_const()) {
                (SymBinOp::Or, _) => {
                    let left_bound = self.expr_lower_bound(left, bounds);
                    left_bound.max(self.expr_lower_bound(right, bounds))
                }
                // A sum that does not wrap is at least the sum of the lower bounds.
                (SymBinOp::Add, _)
                    if self
                        .expr_upper_bound(left, bounds)
                        .checked_add(self.expr_upper_bound(right, bounds))
                        .is_some() =>
                {
                    let left_bound = self.expr_lower_bound(left, bounds);
                    left_bound + self.expr_lower_bound(right, bounds)
                }
                (SymBinOp::Sub, _) => left.constant_difference(right).unwrap_or_else(|| {
                    let left_bound = self.expr_lower_bound(left, bounds);
                    left_bound.saturating_sub(self.expr_upper_bound(right, bounds))
                }),
                (SymBinOp::Shr, Some(shift)) => self.expr_lower_bound(left, bounds) >> shift,
                (SymBinOp::Shl, Some(shift))
                    if shift < U256::from(256)
                        && self
                            .expr_upper_bound(left, bounds)
                            .checked_shl(shift.to())
                            .is_some() =>
                {
                    self.expr_lower_bound(left, bounds) << shift
                }
                // Clearing the low bits of two words keeps their order.
                (SymBinOp::And, Some(mask))
                    if mask.leading_ones() + mask.trailing_zeros() == U256::BITS =>
                {
                    self.expr_lower_bound(left, bounds) & mask
                }
                _ => U256::ZERO,
            },
            SymExprKind::Const(_)
            | SymExprKind::Var(_)
            | SymExprKind::GasLeft(_)
            | SymExprKind::Keccak { .. }
            | SymExprKind::Hash { .. }
            | SymExprKind::ArraySelect { .. }
            | SymExprKind::Not(_)
            | SymExprKind::TernOp(..) => U256::ZERO,
        };
        bounds.lower.insert(expr.clone(), bound);
        bound
    }

    /// Returns the least upper bound that a constraint puts on `expr`, `U256::MAX` without one.
    fn constraint_upper_bound(&self, expr: &SymExpr) -> U256 {
        self.constraints
            .iter()
            .filter_map(|constraint| {
                let mut remaining = MAX_BOUND_ANALYSIS_VISITS;
                constraint.upper_bound(true, expr, &mut remaining)
            })
            .min()
            .unwrap_or(U256::MAX)
    }

    pub(crate) fn expect_constrained_usize(
        &self,
        cx: &mut SymCx,
        expr: SymExpr,
        reason: &'static str,
    ) -> Result<usize, SymbolicError> {
        self.constrained_usize(cx, &expr).ok_or(SymbolicError::Unsupported(reason))
    }

    pub(crate) fn expect_constrained_word(
        &self,
        cx: &mut SymCx,
        expr: SymExpr,
        reason: &'static str,
    ) -> Result<U256, SymbolicError> {
        self.constrained_word(cx, &expr).ok_or(SymbolicError::Unsupported(reason))
    }

    pub(crate) fn bin_word(&mut self, cx: &mut SymCx, op: SymBinOp) -> Result<(), SymbolicError> {
        let a = self.stack.pop()?;
        let b = self.stack.pop()?;
        self.stack.push(SymExpr::binop(cx, op, a, b))
    }

    pub(crate) fn bin_word_div_zero_guard(
        &mut self,
        cx: &mut SymCx,
        op: SymBinOp,
    ) -> Result<(), SymbolicError> {
        let a = self.stack.pop()?;
        let b = self.stack.pop()?;
        let zero = SymExpr::zero(cx);
        let condition = SymBoolExpr::eq(cx, b.clone(), zero.clone());
        let expr = SymExpr::binop(cx, op, a, b);
        self.stack.push(SymExpr::ite(cx, condition, zero, expr))
    }

    pub(crate) fn cmp_word_condition(
        &mut self,
        cx: &mut SymCx,
        op: SymCmpOp,
    ) -> Result<SymBoolExpr, SymbolicError> {
        let a = self.stack.pop()?;
        let b = self.stack.pop()?;
        Ok(SymBoolExpr::cmp(cx, op, a, b))
    }

    pub(crate) fn shift_word(&mut self, cx: &mut SymCx, op: SymBinOp) -> Result<(), SymbolicError> {
        let shift = self.stack.pop()?;
        let value = self.stack.pop()?;
        let expr = SymExpr::binop(cx, op, value, shift);
        let result = expr.known_word().map(|word| SymExpr::constant(cx, word)).unwrap_or(expr);
        self.stack.push(result)
    }

    pub(crate) fn exp_word(&mut self, cx: &mut SymCx) -> Result<(), SymbolicError> {
        let base = self.stack.pop()?;
        let exponent = self.stack.pop()?;
        // A base the path pins to one value, such as by `require(b == 3)`, is a constant here.
        let base = if let Some(value) = self.constrained_word(cx, &base) {
            SymExpr::constant(cx, value)
        } else {
            base
        };
        let result = if let Some(exponent) = self.constrained_word(cx, &exponent) {
            if let Some(base_value) = base.as_const() {
                SymExpr::constant(cx, base_value.wrapping_pow(exponent))
            } else if exponent <= U256::from(SYMBOLIC_EXP_CONCRETE_EXPONENT_LIMIT) {
                exp_expr_for_concrete_exponent(
                    cx,
                    base,
                    usize::try_from(exponent).expect("checked symbolic exponent"),
                )
            } else {
                return Err(SymbolicError::Unsupported("symbolic EXP base"));
            }
        } else {
            let exponent_limit = if base.as_const().is_some() {
                CONCRETE_BASE_SYMBOLIC_EXPONENT_LIMIT
            } else {
                SYMBOLIC_EXP_CONCRETE_EXPONENT_LIMIT
            };
            let Some(max_exponent) = self
                .upper_bound_usize(cx, &exponent)
                .filter(|exponent| *exponent <= exponent_limit as usize)
            else {
                // `(2**k)**e` is `1 << k*e` while `k*e < 256`, and wraps to zero after, which
                // covers the `exp(256, offset)` solc emits for packed storage bytes.
                let shift = base
                    .as_const()
                    .and_then(power_of_two_shift)
                    .ok_or(SymbolicError::Unsupported("symbolic EXP exponent"))?;
                let shift_word = SymExpr::constant(cx, U256::from(shift));
                let bits = SymExpr::binop(cx, SymBinOp::Mul, exponent.clone(), shift_word);
                let one = SymExpr::one(cx);
                let power = SymExpr::binop(cx, SymBinOp::Shl, one, bits);
                let fits = SymBoolExpr::cmp_word_const(
                    cx,
                    SymCmpOp::Ult,
                    &exponent,
                    U256::from(256usize.div_ceil(shift)),
                );
                let zero = SymExpr::zero(cx);
                return self.stack.push(SymExpr::ite(cx, fits, power, zero));
            };
            // The exponent is at most `max_exponent`, so its power ends the chain without a
            // condition. An unreachable zero there would let `x / 10 ** decimals` divide by zero.
            let mut expr = exp_expr_for_concrete_exponent(cx, base.clone(), max_exponent);
            for candidate in (0..max_exponent).rev() {
                let candidate_expr = SymExpr::constant(cx, U256::from(candidate));
                let condition = SymBoolExpr::eq(cx, exponent.clone(), candidate_expr);
                let value = exp_expr_for_concrete_exponent(cx, base.clone(), candidate);
                expr = SymExpr::ite(cx, condition, value, expr);
            }
            expr
        };
        self.stack.push(result)
    }

    /// Takes a snapshot of the storage of the account `target` and returns its id: that of the
    /// first snapshot of the account with the same storage, or a new one.
    pub(crate) fn snapshot_storage(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        target: &SymExpr,
    ) -> Result<SymExpr, SymbolicError> {
        // Only the address of an account the run created is symbolic and names no other account.
        let address = self
            .world
            .resolve_address(target)
            .filter(|address| {
                target.as_const().is_some() || self.world.created_accounts.contains(address)
            })
            .ok_or(SymbolicError::Unsupported("svm.snapshotStorage of a symbolic address"))?;
        self.world.record_state_read(address);
        let new_id = self.world.snapshot_state(&self.block, &self.gas_price);
        let snapshots = self.world.svm_snapshots.clone();
        self.world.svm_snapshots.push((Some(address), new_id, Arc::clone(&self.world.state)));
        let mut id = SymExpr::constant(cx, new_id);
        for (_, earlier_id, earlier) in
            snapshots.iter().rev().filter(|(account, ..)| *account == Some(address))
        {
            let same = self.has_storage_of(cx, executor, address, earlier)?;
            let earlier_id = SymExpr::constant(cx, *earlier_id);
            id = SymExpr::ite(cx, same, earlier_id, id);
        }
        Ok(id)
    }

    /// Returns the condition under which every storage slot of `address` holds what it held in
    /// `earlier`, an earlier state of this path.
    fn has_storage_of(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
        earlier: &SymbolicWorldState,
    ) -> Result<SymBoolExpr, SymbolicError> {
        let state = Arc::clone(&self.world.state);
        let shared = state
            .storage
            .iter()
            .zip(&earlier.storage)
            .take_while(|(now, then)| now == then)
            .count();
        // Only a slot that one of the states wrote after the writes they share can differ.
        let mut keys = Vec::new();
        for write in state.storage[shared..].iter().chain(&earlier.storage[shared..]) {
            if write.address != address {
                // Writes through a symbolic address only consider accounts at concrete addresses.
                if self.world.symbolic_word_for_address(address).is_some()
                    && self.world.symbolic_word_for_address(write.address).is_some()
                    && !state.created_accounts.contains(&write.address)
                {
                    return Err(SymbolicError::Unsupported(
                        "svm.snapshotStorage after a write through a symbolic address",
                    ));
                }
            } else if !keys.contains(&write.key) {
                keys.push(write.key.clone());
            }
        }
        let same_base = state.created_accounts.contains(&address)
            == earlier.created_accounts.contains(&address)
            && state.arbitrary_storage_accounts.get(&address)
                == earlier.arbitrary_storage_accounts.get(&address)
            && state.arbitrary_storage_copies.get(&address)
                == earlier.arbitrary_storage_copies.get(&address);
        // Reads change arbitrary storage with `overwrite` as well.
        let overwrite = state.arbitrary_storage_accounts.get(&address) == Some(&true);
        if !same_base
            || overwrite
            || (!keys.is_empty() && self.world.may_have_arbitrary_storage(address))
        {
            return Err(SymbolicError::Unsupported(
                "svm.snapshotStorage after a change of arbitrary storage or a deployment",
            ));
        }
        let mut same = Vec::new();
        for key in keys {
            let concrete_key = self.constrained_word(cx, &key);
            let base = self.world.storage_base(cx, executor, address, &key, concrete_key)?;
            let key = concrete_key.map_or(key, |key| SymExpr::constant(cx, key));
            let then =
                StorageWrite::select_from(cx, &earlier.storage, address, key.clone(), base.clone());
            let now = StorageWrite::select_from(cx, &state.storage, address, key, base);
            same.push(SymBoolExpr::eq(cx, now, then));
        }
        Ok(SymBoolExpr::and(cx, same))
    }

    /// Takes a snapshot of the state of all accounts and returns its id: that of the first such
    /// snapshot with the same state, or a new one.
    pub(crate) fn snapshot_accounts(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
    ) -> Result<SymExpr, SymbolicError> {
        let new_id = self.world.snapshot_state(&self.block, &self.gas_price);
        let snapshots = self.world.svm_snapshots.clone();
        self.world.svm_snapshots.push((None, new_id, Arc::clone(&self.world.state)));
        let mut matches = Vec::new();
        for (_, earlier_id, earlier) in snapshots.iter().filter(|(account, ..)| account.is_none()) {
            let same = self.has_accounts_of(cx, executor, earlier)?;
            let decided = same.as_const();
            matches.push((same, *earlier_id));
            if decided == Some(true) {
                break;
            }
        }
        let mut id = SymExpr::constant(cx, new_id);
        for (same, earlier_id) in matches.into_iter().rev() {
            let earlier_id = SymExpr::constant(cx, earlier_id);
            id = SymExpr::ite(cx, same, earlier_id, id);
        }
        Ok(id)
    }

    /// Returns the condition under which every account has the balance, code, and storage it had in
    /// `earlier`, an earlier state of this path. Nonces do not count, as in Halmos, since every
    /// isolated call raises one.
    fn has_accounts_of(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        earlier: &Arc<SymbolicWorldState>,
    ) -> Result<SymBoolExpr, SymbolicError> {
        if Arc::ptr_eq(&self.world.state, earlier) {
            return Ok(SymBoolExpr::constant(cx, true));
        }
        // Compare copies, since the comparison is no read of the program.
        let mut now = self.clone();
        let mut then = self.world.clone();
        then.state = Arc::clone(earlier);
        let mut accounts = now.world.reached_accounts();
        accounts.extend(then.reached_accounts());
        accounts.extend(now.world.arbitrary_storage_accounts.keys());
        accounts.extend(now.world.arbitrary_storage_copies.keys());
        let mut comparable = now.world.arbitrary_storage_all == then.arbitrary_storage_all
            && !now.world.eip2935_history_unknown;
        let mut conditions = Vec::new();
        for account in accounts {
            let code = now.world.extcode(cx, executor, account)?;
            let earlier_code = then.extcode(cx, executor, account)?;
            let same_code = code.is_same(&earlier_code).map(|same| SymBoolExpr::constant(cx, same));
            let balance = now.world.balance_word_for_address(cx, executor, account)?;
            let earlier_balance = then.balance_word_for_address(cx, executor, account)?;
            let same_balance = SymBoolExpr::eq(cx, balance, earlier_balance);
            let same_storage = match now.has_storage_of(cx, executor, account, earlier) {
                Ok(same) => Some(same),
                Err(SymbolicError::Unsupported(_)) => None,
                Err(err) => return Err(err),
            };
            // A free address may name an account that already had what was written through it.
            let is_free = now.world.stands_for_free_address(account);
            for same in [same_code, Some(same_balance), same_storage] {
                let Some(same) = same else {
                    comparable = false;
                    continue;
                };
                match now.constrained_bool(cx, &same) {
                    Some(true) => {}
                    _ if is_free => comparable = false,
                    Some(false) => return Ok(SymBoolExpr::constant(cx, false)),
                    None => conditions.push(same),
                }
            }
        }
        if comparable {
            Ok(SymBoolExpr::and(cx, conditions))
        } else {
            Err(SymbolicError::Unsupported(
                "svm.snapshotState after a change that may keep the state",
            ))
        }
    }

    pub(crate) fn balance(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
    ) -> Result<SymExpr, SymbolicError> {
        let balance = self.world.balance_word_for_address(cx, executor, address)?;
        self.link_account_constraints();
        Ok(self.simplify_account_word(cx, balance))
    }

    /// Returns the part of `value` that a payment from `from` to `to` moves: none of it where a
    /// symbolic address makes the two the same account, which keeps its balance.
    pub(crate) fn moved_value(
        &self,
        cx: &mut SymCx,
        from: Address,
        to: Address,
        value: SymExpr,
    ) -> SymExpr {
        let same = self.world.same_free_account(cx, from, to);
        if self.constrained_bool(cx, &same) == Some(false) {
            return value;
        }
        let zero = SymExpr::zero(cx);
        SymExpr::ite(cx, same, zero, value)
    }

    pub(crate) fn balance_word(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address_expr: SymExpr,
    ) -> Result<SymExpr, SymbolicError> {
        let word = self.world.balance_word(cx, executor, address_expr)?;
        self.link_account_constraints();
        Ok(self.simplify_account_word(cx, word))
    }

    pub(crate) fn extcode_size_word(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address_expr: SymExpr,
    ) -> Result<SymExpr, SymbolicError> {
        let word = self.world.extcode_size_word(cx, executor, address_expr)?;
        self.link_account_constraints();
        Ok(self.simplify_account_word(cx, word))
    }

    pub(crate) fn extcode_hash_word(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address_expr: SymExpr,
    ) -> Result<SymExpr, SymbolicError> {
        let word = self.world.extcode_hash_word(cx, executor, address_expr)?;
        self.link_account_constraints();
        Ok(self.simplify_account_word(cx, word))
    }

    /// Prunes the account selection of `word` under the path constraints of a feasible path.
    fn simplify_account_word(&self, cx: &mut SymCx, word: SymExpr) -> SymExpr {
        if !self.needs_feasibility_check && word.contains_ite() {
            simplify_expr_with_constraints(cx, &self.constraints, &word)
        } else {
            word
        }
    }

    pub(crate) fn extcode_bytes_word(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address_expr: SymExpr,
        offset: SymExpr,
        size: usize,
    ) -> Result<SymBytes, SymbolicError> {
        self.world.extcode_bytes_word(cx, executor, address_expr, offset, size)
    }

    /// Ends the alias of each address word the path constraints now fix, so the state that
    /// cheatcodes wrote through the word onto its representative account lands on the account
    /// the word names. The representative account stands for the accounts the run did not know
    /// when that state was written, so the state moves onto an account the run still does not
    /// know, and is dropped for one that a guarded write already reached. An account the run came
    /// to know since holds state of its own that the earlier writes would precede, which is not
    /// modeled, except for a balance and a nonce: the account's own balance started from the
    /// written one, see [`SymbolicWorld::balance_word_for_address`], and the calls that bumped
    /// its own nonce add to the written one, see [`Self::late_state_condition`].
    pub(crate) fn settle_fixed_addresses(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
    ) -> Result<(), SymbolicError> {
        self.settle_fixed_addresses_if(cx, executor, |_, _| true)
    }

    /// Like [`Self::settle_fixed_addresses`], but only settles the words for whose representative
    /// account and fixed account `settles` holds.
    fn settle_fixed_addresses_if(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        settles: impl Fn(Address, Address) -> bool,
    ) -> Result<(), SymbolicError> {
        for (word, representative) in self.world.symbolic_address_aliases() {
            let address = word.clone().address_operand(cx);
            let secondary_addresses = self
                .world
                .symbolic_address_secondaries(&word)
                .into_iter()
                .map(|secondary| secondary.address_operand(cx))
                .collect::<Vec<_>>();
            let value = self.constrained_word(cx, &address).or_else(|| {
                secondary_addresses.iter().find_map(|sec| self.constrained_word(cx, sec))
            });
            let Some(value) = value else { continue };
            // A contract created at the representative account, as with a symbolic CREATE2
            // salt, stays there, since its constructor may still run at that address.
            if self.world.created_accounts.contains(&representative)
                || !settles(representative, word_to_address(value))
            {
                continue;
            }
            // Code on the representative account may run in a caller frame, which keeps its
            // address.
            if self.call_depth > 0 && self.world.has_written_code(representative) {
                return Err(SymbolicError::Unsupported(
                    "symbolic address with code fixed below the root frame",
                ));
            }
            let account = word_to_address(value);
            let settled_word = address_word(account);
            for equiv_addr in std::iter::once(&address).chain(&secondary_addresses) {
                if equiv_addr.as_const() != Some(settled_word) {
                    let eq = SymBoolExpr::eq_word_const(cx, equiv_addr, settled_word);
                    if !self.constraints.contains(&eq) {
                        self.constraints.push(eq);
                    }
                }
            }
            // The word names its own representative, a real account such as one a CREATE2
            // collided with, so the state written on it is already where it belongs.
            if account == representative {
                self.world.settle_symbolic_address(&word, representative, Some(representative));
                continue;
            }
            ensure_no_representative(account)?;
            let persistent = self.persistent_accounts.contains(&representative);
            // Whether the account's own persistent writes lack those through the word.
            let mut late = false;
            let to = if !persistent && !self.world.alias_holds_state(&word) {
                None
            } else if !persistent
                && self.world.is_guarded_against(&word, account)
                && !self.world.holds_unguarded_state(representative)
            {
                // The guarded writes, which set balances and storage, reached the account.
                None
            } else if !persistent
                && !self.persistent_accounts.contains(&account)
                && self.world.holds_only_balance_or_nonce(representative)
                && self.late_deals_can_move(executor, representative, account)?
            {
                late = true;
                (!self.world.has_balance(account)).then_some(account)
            } else if !persistent
                && self.world.arbitrary_storage_can_move(cx, representative, account)
            {
                Some(account)
            } else if self.world.knows_account(executor, account, representative)
                || self.persistent_accounts.contains(&account)
            {
                return Err(SymbolicError::Unsupported(
                    "symbolic address fixed to an account the run knew only after state was \
                     written through the address",
                ));
            } else {
                late = true;
                Some(account)
            };
            if let Some(to) = to
                && self.world.has_balance(representative)
            {
                let balance = self.world.late_balance(cx, executor, representative, to)?;
                self.world.set_balance_word(representative, balance);
            }
            if late && self.world.has_nonce(representative) {
                let nonce = self.late_nonce(executor, representative, account)?;
                self.world.set_nonce(representative, nonce);
                self.world.set_nonce(account, nonce);
            }
            if self.persistent_accounts.remove(&representative)
                && let Some(to) = to
            {
                self.persistent_accounts.insert(to);
            }
            if let Some(record) = &mut self.access_record {
                record.move_account(representative, account);
            }
            if self.cheatcode_access.remove(&representative) {
                self.cheatcode_access.insert(account);
            }
            let hooks = self
                .storage_load_hooks
                .values_mut()
                .chain(self.storage_store_hooks.values_mut())
                .chain(self.mapping_storage_store_hooks.values_mut());
            for hook in hooks {
                if hook.callback_target == representative {
                    hook.callback_target = account;
                }
            }
            // A failed frame replays these writes on a world that may not know the alias, so they
            // follow the state. A dropped write becomes a no-op in place, since frames replay from
            // their index into the list. A write before a snapshot restore is not in the state
            // the settle moves or drops, yet a failed frame still replays it, so it moves onto
            // the account unless a guarded write may also have reached the account.
            let last_restore = self
                .persistent_writes
                .iter()
                .rposition(|write| matches!(write, PersistentWrite::Restore { .. }));
            let guarded = self.world.is_guarded_at_all(&word, account);
            for (index, write) in self.persistent_writes.iter_mut().enumerate() {
                if let PersistentWrite::Balance { address, .. }
                | PersistentWrite::Nonce { address, .. }
                | PersistentWrite::SymbolicNonce { address, .. } = write
                    && *address == representative
                {
                    let restored = last_restore.is_some_and(|restore| index < restore);
                    match to {
                        _ if late => *address = account,
                        _ if restored && guarded => {
                            return Err(SymbolicError::Unsupported(
                                "symbolic address fixed after a snapshot restore undid state \
                                 written through it",
                            ));
                        }
                        _ if restored => *address = account,
                        _ => *write = PersistentWrite::Dropped,
                    }
                }
            }
            self.world.settle_symbolic_address(&word, representative, to);
            let frame = &mut self.frame;
            for frame_address in [&mut frame.address, &mut frame.storage_address, &mut frame.caller]
            {
                if *frame_address == representative {
                    *frame_address = account;
                }
            }
        }
        Ok(())
    }

    /// Returns whether a failed frame could still replay the `vm.deal` writes on `representative`,
    /// which holds only a balance or a nonce, on `account`, which the path fixes its address word
    /// to.
    fn late_deals_can_move(
        &self,
        executor: &ExecutorView<'_>,
        representative: Address,
        account: Address,
    ) -> Result<bool, SymbolicError> {
        // No frame encloses the root frame, so nothing replays its writes.
        if self.call_depth == 0 {
            return Ok(true);
        }
        let writes = &self.persistent_writes;
        if writes.iter().any(|write| matches!(write, PersistentWrite::Restore { .. })) {
            return Ok(false);
        }
        if !writes.iter().any(|write| write.sets_balance(representative)) {
            return Ok(true);
        }
        // The writes know neither those on the account itself nor its balance before the run.
        Ok(!self.world.inductive_balances
            && !writes.iter().any(|write| write.sets_balance(account))
            && executor.backend.basic(account)?.is_none_or(|info| info.balance.is_zero()))
    }

    /// Returns the nonce of `account`, which the run came to know after it wrote the one on
    /// `representative`. The run bumped the account's own nonce without comparing the two, while
    /// any other use of it decides whether they are the same, see [`Self::late_state_condition`].
    fn late_nonce(
        &mut self,
        executor: &ExecutorView<'_>,
        representative: Address,
        account: Address,
    ) -> Result<u64, SymbolicError> {
        let set = self.persistent_writes.iter().any(
            |write| matches!(write, PersistentWrite::Nonce { address, .. } if *address == representative),
        );
        if set && executor.backend.basic(account)?.is_some_and(|info| info.nonce != 0) {
            return Err(SymbolicError::Unsupported(
                "nonce cheatcode through a symbolic address fixed to an account with a nonce",
            ));
        }
        let written = self.world.nonce(executor, representative)?;
        Ok(self.world.nonce(executor, account)?.saturating_add(written))
    }

    /// Returns the condition under which a symbolic address names a known account whose `parts` the
    /// current step uses through `word`, if the step would miss those that the run wrote through
    /// the address before it came to know the account, or those of the account itself. Returns
    /// `None` once the path decides this for every address and account that matters.
    ///
    /// The balance of such an account depends on whether the address names it, which code, a nonce
    /// and storage cannot. So the step runs again on each side of the condition: on one,
    /// [`Self::settle_fixed_addresses`] has moved the state onto the account, and on the other, the
    /// address names another account.
    ///
    /// A free `word` may name each known account. One with an alias of its own reads only the state
    /// written through it, so there each known account that has such a part itself matters. The
    /// nonce that a call bumps shows only once a later step uses it, so the bump needs no
    /// decision.
    ///
    /// Whether a contract that the run created at a symbolic address is at a fixed one matters for
    /// each part, since the contract is the account there. So does whether `word` names an account
    /// of the forked chain, see [`Self::chain_accounts_at`].
    pub(crate) fn late_state_condition(
        &self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        word: &SymExpr,
        parts: &[AccountPart],
    ) -> Option<SymBoolExpr> {
        // A contract that the run created is the only account at its address.
        if self.world.created_alias(word).is_some() {
            return None;
        }
        if let Some(named) = self.created_contract_condition(cx, word) {
            return Some(named);
        }
        let address = word.clone().address_operand(cx);
        for account in self.chain_accounts_at(cx, executor, &address) {
            let named = SymBoolExpr::eq_word_const(cx, &address, account);
            if self.constrained_bool(cx, &named).is_none() {
                return Some(named);
            }
        }
        let aliases = self.world.non_created_symbolic_address_aliases();
        if aliases.is_empty() {
            return None;
        }
        let word = word.clone().address_operand(cx);
        let (accounts, read) = match self.constrained_word(cx, &word) {
            Some(account) => (vec![word_to_address(account)], None),
            // An equivalence check compares an aliased word with each account that has code.
            None if self.world.symbolic_accounts => {
                (self.world.concrete_alias_candidates(executor), None)
            }
            None => {
                (self.world.concrete_alias_candidates(executor), self.world.resolve_address(&word))
            }
        };
        for (word, representative) in aliases {
            if read.is_some_and(|read| read != representative) {
                continue;
            }
            let address = word.address_operand(cx);
            for &account in &accounts {
                let named = SymBoolExpr::eq_word_const(cx, &address, address_word(account));
                if account != representative
                    && parts.iter().any(|&part| {
                        if read.is_some() {
                            self.world.may_have_own_part(executor, account, part)
                        } else {
                            self.world.has_unshown_part(representative, account, &named, part)
                        }
                    })
                    && self.constrained_bool(cx, &named).is_none()
                {
                    return Some(named);
                }
            }
        }
        None
    }

    /// Makes the address word `word` of a creation that collided with the account at `account`
    /// name that account, as this path's constraints equate their addresses.
    pub(crate) fn alias_collided_address(&mut self, word: &SymExpr, account: Address) {
        // A concrete address names the contract that the path puts there without an alias.
        if word.as_const().is_none() {
            self.world.alias_symbolic_address(word.clone(), account);
        }
    }

    /// Returns the account that the path decides the address `word` to name.
    ///
    /// A contract that the run created at a symbolic address stays on the representative account
    /// of that address once the path fixes the address, so this is the account there, for each
    /// word that the path fixes to the same address too.
    pub(crate) fn decided_address(&self, cx: &mut SymCx, word: &SymExpr) -> Option<Address> {
        self.created_contract_word(cx, word)
            .and_then(|word| self.world.created_alias(&word))
            .or_else(|| self.fixed_address(cx, word))
    }

    /// Returns the address that the path fixes `word` to.
    fn fixed_address(&self, cx: &mut SymCx, word: &SymExpr) -> Option<Address> {
        let address = word.clone().address_operand(cx);
        self.constrained_word(cx, word)
            .or_else(|| self.constrained_word(cx, &address))
            .map(word_to_address)
    }

    /// Returns the word of the symbolic address at which the run created the contract that the
    /// path decides the address `word` to name.
    pub(crate) fn created_contract_word(&self, cx: &mut SymCx, word: &SymExpr) -> Option<SymExpr> {
        if self.world.created_alias(word).is_some() {
            return Some(word.clone());
        }
        if !self.world.has_symbolic_address_aliases() {
            return None;
        }
        let fixed = self.fixed_address(cx, word)?;
        let decided = self
            .world
            .contracts_created_at(cx, fixed)
            .into_iter()
            .find(|(named, _)| self.constrained_bool(cx, named) == Some(true));
        if let Some((_, created)) = decided {
            return Some(created);
        }
        // A path may also fix the address of the contract to one whose hash the run does not know.
        self.world.symbolic_address_aliases().into_iter().map(|(created, _)| created).find(
            |created| {
                self.world.created_alias(created).is_some()
                    && self.fixed_address(cx, created) == Some(fixed)
            },
        )
    }

    /// Like [`Self::decided_address`], but records a split where the path leaves open whether a
    /// contract that the run created at a symbolic address is there.
    pub(crate) fn account_at(&self, cx: &mut SymCx, word: &SymExpr) -> Option<Address> {
        if let Some(named) = self.created_contract_condition(cx, word) {
            cx.record_concrete_ite_split(named);
        }
        self.decided_address(cx, word)
    }

    /// Returns the condition under which a contract that the run created at a symbolic address is
    /// at the one that the path fixes `word` to, unless the path decides this.
    fn created_contract_condition(&self, cx: &mut SymCx, word: &SymExpr) -> Option<SymBoolExpr> {
        if !self.world.has_symbolic_address_aliases() || self.world.created_alias(word).is_some() {
            return None;
        }
        let fixed = self.fixed_address(cx, word)?;
        self.world
            .contracts_created_at(cx, fixed)
            .into_iter()
            .map(|(named, _)| named)
            .find(|named| self.constrained_bool(cx, named).is_none())
    }

    pub(crate) fn address_or_symbolic_slot(&mut self, cx: &mut SymCx, expr: SymExpr) -> Address {
        self.symbolic_address_slot(cx, expr)
    }

    /// Resolves `expr` to its concrete address, an existing alias's representative account, or a
    /// fresh representative account.
    ///
    /// When another symbolic address is already aliased on this path and its low-160-bit equality
    /// with `expr` is neither proven nor ruled out, records a split condition when concrete-ITE
    /// split recording is active so the caller forks `expr == other` before assigning a distinct
    /// representative account. A concrete address at which a contract created at a symbolic one may
    /// be records its split the same way.
    pub(crate) fn symbolic_address_slot(&mut self, cx: &mut SymCx, expr: SymExpr) -> Address {
        let canonical = self.world.canonical_alias_word(&expr);
        if let Some(address) = self.account_at(cx, &canonical) {
            return address;
        }
        let addr_word = canonical.clone().address_operand(cx);
        if let Some(address) = self.world.resolve_address(&canonical) {
            return address;
        }
        if let Some((_, address)) = self.world.alias_entry(&canonical) {
            return address;
        }
        let existing_aliases = self.world.symbolic_address_aliases();
        for (existing_word, rep) in &existing_aliases {
            let existing_addr = existing_word.clone().address_operand(cx);
            let eq = SymBoolExpr::eq(cx, addr_word.clone(), existing_addr);
            if self.constrained_bool(cx, &eq) == Some(true) {
                self.world.record_symbolic_address_equivalence(canonical, existing_word.clone());
                return *rep;
            }
        }
        if cx.is_recording_address_alias_split() {
            let mut undecided = Vec::new();
            for (existing_word, _) in &existing_aliases {
                let existing_addr = existing_word.clone().address_operand(cx);
                let eq = SymBoolExpr::eq(cx, addr_word.clone(), existing_addr);
                let neq = eq.clone().not(cx);
                if !self.constraints.contains(&neq) && self.constrained_bool(cx, &eq) != Some(false)
                {
                    undecided.push(existing_word.clone());
                }
            }
            if !undecided.is_empty() {
                cx.record_address_alias_split(canonical.clone(), undecided);
                return canonical.representative_symbolic_address();
            }
        }
        self.world.insert_symbolic_address_slot(canonical)
    }

    /// Returns the condition under which a symbolic address in use, or an account at the hash of a
    /// preimage that the run knows, is at the address `word` of a contract about to be created,
    /// unless the path decides this for each of them. The step runs again on each side of it. The
    /// contract then is the account there, so it finds what the account holds, and
    /// [`SymbolicWorld::hashed_address_collisions`] compares it only with other accounts.
    pub(crate) fn creation_alias_condition(
        &self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        word: &SymExpr,
    ) -> Option<SymBoolExpr> {
        if word.as_const().is_some() || self.world.created_alias(word).is_some() {
            return None;
        }
        let address = word.clone().address_operand(cx);
        let mut used = Vec::new();
        // The path already tells the symbolic addresses in use apart.
        if self.world.alias_entry(word).is_none() {
            for (used_word, _) in self.world.non_created_symbolic_address_aliases() {
                used.push(used_word.address_operand(cx));
            }
        }
        for account in self.world.concrete_alias_candidates(executor) {
            let account = address_word(account);
            if cx.may_be_created_address(&address, account) {
                used.push(SymExpr::constant(cx, account));
            }
        }
        for used in used {
            let named = SymBoolExpr::eq(cx, address.clone(), used);
            match self.constrained_bool(cx, &named) {
                Some(true) => break,
                Some(false) => {}
                None => return Some(named),
            }
        }
        None
    }

    /// Returns the accounts of the forked chain that the hashed address `word` may name, whether
    /// or not the run read them. It knows such an account only by the hash behind its address.
    fn chain_accounts_at(
        &self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        word: &SymExpr,
    ) -> Vec<U256> {
        if executor.active_fork_id.is_none() || word.address_keccak().is_none() {
            return Vec::new();
        }
        // Salts are often zero, so the run also learns the hash for zeros where the path fixes no
        // other value.
        let mut vars = SymbolicVars::default();
        word.collect_eval_vars(&mut vars);
        let model = collect_forced_vars(cx, &self.constraints, &vars, &mut None);
        learn_chain_account(cx, executor, word, &model);
        let mut accounts = cx.created_address_candidates(word);
        accounts.extend(self.fixed_address(cx, word).map(address_word));
        accounts.retain(|&account| {
            let named = SymBoolExpr::eq_word_const(cx, word, account);
            // Each use compares the word with the accounts that the run knows from its start. A
            // path that `vm.assume` rejected may hold a condition along with its negation.
            !executor.account_addresses.contains(&word_to_address(account))
                && !self.constraints.contains(&named.clone().not(cx))
                && self.constrained_bool(cx, &named) != Some(false)
                && chain_has_account(executor, account)
        });
        accounts
    }

    /// Adds to the path of a successful creation that the address `word` of the contract `created`
    /// names no other known account with code or a nonce, where the creation would have failed. A
    /// use of the address after a revert of the creation still needs to know this.
    pub(crate) fn separate_created_address(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        word: &SymExpr,
        created: Address,
    ) {
        if word.as_const().is_some() {
            return;
        }
        let address = word.clone().address_operand(cx);
        for account in self.world.concrete_alias_candidates(executor) {
            let named = SymBoolExpr::eq_word_const(cx, &address, address_word(account));
            if account != created
                && named.as_const().is_none()
                && !self.world.is_destroyed(account)
                && [AccountPart::Code, AccountPart::Nonce]
                    .iter()
                    .any(|&part| self.world.may_have_own_part(executor, account, part))
                && self.constrained_bool(cx, &named).is_none()
            {
                self.constraints.push(named.not(cx));
            }
        }
    }

    /// Returns the hashed addresses that this path used on a fork and that may name accounts of
    /// the chain.
    pub(crate) fn used_hashed_addresses(
        &self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
    ) -> Vec<SymExpr> {
        if executor.active_fork_id.is_none() {
            return Vec::new();
        }
        let placeholders = self.world.hashed_placeholders.iter().cloned();
        placeholders
            .chain(self.world.hashed_aliases())
            .map(|word| word.address_operand(cx))
            .filter(|address| address.address_keccak().is_some())
            .collect()
    }

    /// Checks at the end of this path that no contract which the run `created` at a symbolic
    /// address is at a constant one that it took for another, as it did not know the hash behind
    /// it, and that no use of a hashed address, also on the paths that ended before, missed an
    /// account of the forked chain. The `models` give values that the path allows, also if their
    /// hashes do not meet its conditions.
    pub(crate) fn check_created_addresses(
        &self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        created: &HashSet<SymExpr>,
        used: Vec<SymExpr>,
        models: &[SymbolicModel],
    ) {
        for created in created {
            if let Some(address) = self.fixed_address(cx, created) {
                cx.check_created_address(created, address_word(address));
            }
            for condition in &self.merged_conditions {
                let context = std::slice::from_ref(condition);
                if let Some(address) = condition.forces_expr_const_with_context(created, context) {
                    cx.check_created_address(created, address);
                }
            }
            for model in models {
                cx.check_modeled_address(created, model);
            }
        }
        for address in &used {
            for model in models {
                learn_chain_account(cx, executor, address, model);
            }
            for account in self.chain_accounts_at(cx, executor, address) {
                cx.miss_created_address(address.clone(), account);
            }
        }
        check_used_addresses(cx, executor, used);
    }

    /// Returns `(guaranteed_feasible, pairwise_distinct)` for a multi-way address-alias fork on
    /// `addr_word` against `existing_words`.
    ///
    /// When `existing_words` are already pairwise distinct on this verified-feasible path and
    /// `addr_word`'s underlying variable only carries 160-bit address bounds without appearing in
    /// `existing_words` or coupling to storage symbols, every equal leaf and the all-distinct leaf
    /// have a satisfying assignment without querying the solver.
    pub(crate) fn address_alias_fork_feasibility(
        &self,
        cx: &mut SymCx,
        addr_word: &SymExpr,
        existing_words: &[SymExpr],
    ) -> (bool, bool) {
        let existing_addrs =
            existing_words.iter().map(|word| word.clone().address_operand(cx)).collect::<Vec<_>>();
        let mut pairwise_distinct = true;
        'pairs: for (idx, left) in existing_addrs.iter().enumerate() {
            for right in &existing_addrs[idx + 1..] {
                let eq = SymBoolExpr::eq(cx, left.clone(), right.clone());
                let neq = eq.clone().not(cx);
                if !self.constraints.contains(&neq) && self.constrained_bool(cx, &eq) != Some(false)
                {
                    pairwise_distinct = false;
                    break 'pairs;
                }
            }
        }
        if !pairwise_distinct || self.needs_feasibility_check || existing_words.len() >= 1024 {
            return (false, pairwise_distinct);
        }
        let mask160 = (U256::ONE << 160) - U256::ONE;
        let var = match addr_word.kind() {
            SymExprKind::Var(var) => *var,
            SymExprKind::BinOp(SymBinOp::And, left, right) => match (left.kind(), right.kind()) {
                (SymExprKind::Var(var), SymExprKind::Const(mask)) if *mask == mask160 => *var,
                _ => return (false, pairwise_distinct),
            },
            _ => return (false, pairwise_distinct),
        };
        if cx.storage_read(var).is_some() || cx.unloaded_storage_symbols().contains(&var) {
            return (false, pairwise_distinct);
        }
        let mut existing_vars = SymbolicVars::default();
        for existing in existing_words {
            existing.collect_eval_vars(&mut existing_vars);
        }
        if existing_vars.contains(&var) {
            return (false, pairwise_distinct);
        }
        for constraint in &self.constraints {
            let mut vars = SymbolicVars::default();
            constraint.collect_eval_vars(&mut vars);
            if !vars.contains(&var) {
                continue;
            }
            if vars.len() != 1 || !is_tautological_uint160_bound(constraint, var) {
                return (false, pairwise_distinct);
            }
        }
        (true, pairwise_distinct)
    }

    /// Links `expr` to an existing symbolic address alias when path constraints already equate
    /// their low 160 bits, returning the canonical word to use for `expr`.
    pub(crate) fn link_known_symbolic_address_alias(
        &mut self,
        cx: &mut SymCx,
        expr: &SymExpr,
    ) -> SymExpr {
        let canonical = self.world.canonical_alias_word(expr);
        if canonical.as_const().is_some()
            || !self.world.has_symbolic_address_aliases()
            || self.world.alias_entry(&canonical).is_some()
        {
            return canonical;
        }
        let addr_word = canonical.clone().address_operand(cx);
        if self.constrained_word(cx, &canonical).is_some()
            || self.constrained_word(cx, &addr_word).is_some()
        {
            return canonical;
        }
        for (existing_word, _) in self.world.symbolic_address_aliases() {
            let existing_addr = existing_word.clone().address_operand(cx);
            let eq = SymBoolExpr::eq(cx, addr_word.clone(), existing_addr);
            if self.constrained_bool(cx, &eq) == Some(true) {
                self.world.record_symbolic_address_equivalence(canonical, existing_word.clone());
                return existing_word;
            }
        }
        canonical
    }

    pub(crate) fn fresh_word(&mut self, cx: &mut SymCx, prefix: &'static str) -> SymExpr {
        let id = self.next_symbol;
        self.next_symbol += 1;
        SymExpr::var(cx, &format!("{prefix}_{id}"))
    }

    pub(crate) fn fresh_gasleft(&mut self, cx: &mut SymCx) -> SymExpr {
        let id = self.next_symbol;
        self.next_symbol += 1;
        SymExpr::gas_left(cx, id)
    }

    pub(crate) fn fresh_bounded_uint(&mut self, cx: &mut SymCx, bits: U256) -> SymExpr {
        // Like Forge, a zero-bit integer is `0`.
        if bits.is_zero() {
            return SymExpr::zero(cx);
        }
        let value = self.fresh_word(cx, "symbolic");
        if bits < U256::from(256) {
            let upper = U256::ONE << usize::try_from(bits).expect("checked bit width");
            self.constraints.push(SymBoolExpr::cmp_word_const(cx, SymCmpOp::Ult, &value, upper));
        }
        value
    }

    pub(crate) fn fresh_bytes(&mut self, cx: &mut SymCx, len: usize) -> Vec<SymExpr> {
        (0..len).map(|_| self.fresh_bounded_uint(cx, U256::from(8))).collect()
    }

    pub(crate) fn fresh_bounded_int(&mut self, cx: &mut SymCx, bits: U256) -> SymExpr {
        let value = self.fresh_word(cx, "symbolic");
        if bits.is_zero() {
            self.constraints.push(SymBoolExpr::eq_word_const(cx, &value, U256::ZERO));
        } else if bits < U256::from(256) {
            let magnitude = U256::ONE << (usize::try_from(bits).expect("checked bit width") - 1);
            let lt = SymBoolExpr::cmp_word_const(cx, SymCmpOp::Ult, &value, magnitude);
            let ge = SymBoolExpr::cmp_word_const(
                cx,
                SymCmpOp::Uge,
                &value,
                U256::ZERO.wrapping_sub(magnitude),
            );
            let condition = SymBoolExpr::or(cx, vec![lt, ge]);
            self.constraints.push(condition);
        }
        value
    }

    /// Returns the depth Forge gives the calls and CREATEs of this frame.
    const fn next_call_depth(&self) -> usize {
        self.call_depth + 1
    }

    /// Returns the condition under which a prank changes the next call or CREATE of this frame,
    /// or `None` if no prank does.
    ///
    /// Like Forge, only the nearest prank at or above the depth of the call counts, and only if
    /// the call's caller set it. A DELEGATECALL (`delegates`) keeps the caller of its frame. Below
    /// its own depth, a prank sets nothing but the origin.
    pub(crate) fn next_call_prank_condition(
        &self,
        cx: &mut SymCx,
        delegates: bool,
    ) -> Option<SymBoolExpr> {
        let depth = self.next_call_depth();
        let prank = self.pranks.nearest(depth)?;
        let changes_origin =
            prank.new_origin.as_ref().is_some_and(|origin| !prank.used || origin != self.origin());
        let caller = if delegates { &self.caller_word } else { &self.address_word };
        (prank.depth == depth || changes_origin)
            .then(|| SymBoolExpr::eq(cx, caller.clone(), prank.prank_caller.clone()))
    }

    /// Returns the prank that changes the next call or CREATE of this frame. Callers decide
    /// [`Self::next_call_prank_condition`] first for a DELEGATECALL, whose caller can be any
    /// pranked word. Otherwise the caller is an account with one address word, so a condition that
    /// is still open compares two different accounts.
    pub(crate) fn next_call_prank(
        &self,
        cx: &mut SymCx,
        delegates: bool,
    ) -> Option<&SymbolicPrank> {
        let condition = self.next_call_prank_condition(cx, delegates)?;
        (self.constrained_bool(cx, &condition) == Some(true))
            .then(|| self.pranks.nearest(self.next_call_depth()))
            .flatten()
    }

    /// Returns the caller and origin words that a prank gives the next call or CREATE of this
    /// frame.
    pub(crate) fn next_call_prank_words(
        &self,
        cx: &mut SymCx,
        delegates: bool,
    ) -> (Option<SymExpr>, Option<SymExpr>) {
        let Some(prank) = self.next_call_prank(cx, delegates) else { return (None, None) };
        let at_depth = prank.depth == self.next_call_depth();
        (at_depth.then(|| prank.new_caller.1.clone()), prank.new_origin.clone())
    }

    /// Runs the next call or CREATE of this frame through the prank that changes it, and returns
    /// its caller, the caller's word, and the pranks its callee sees. This frame keeps the pranks
    /// as they are after a call without a callee. Callers resolve prank aliases via
    /// [`Self::resolve_prank_addresses`] first; this only refreshes a caller that path constraints
    /// fixed afterwards.
    pub(crate) fn prank_next_call(
        &mut self,
        cx: &mut SymCx,
        delegates: bool,
    ) -> (Address, SymExpr, SymbolicPranks) {
        let depth = self.next_call_depth();
        let (mut caller, mut caller_word) = if delegates {
            (self.caller, self.caller_word.clone())
        } else {
            (self.address, self.address_word.clone())
        };
        if let Some(prank) = self.next_call_prank(cx, delegates).cloned() {
            if prank.depth == depth {
                (caller, caller_word) = prank.new_caller.clone();
                caller = self.fixed_prank_address(cx, &caller_word).unwrap_or(caller);
            }
            if let Some(origin) = &prank.new_origin {
                self.pranks.set_origin(&self.origin_word, origin.clone());
            }
            // Like Forge, a prank first used below its own depth is kept at the depth of that call
            // too, where nothing but `vm.stopPrank` ends it.
            if !prank.used {
                self.pranks.by_depth.insert(depth, SymbolicPrank { used: true, ..prank });
            }
        }
        let callee_pranks = self.pranks.clone();
        self.end_call_prank();
        (caller, caller_word, callee_pranks)
    }

    /// Runs the CREATE of a `vm.deployCode` through the pranks, like [`Self::prank_next_call`].
    /// Forge applies and ends a prank for the cheatcode call and again for the CREATE, which runs
    /// one depth below, where an earlier callee may have left another one.
    pub(crate) fn prank_deploy_code(
        &mut self,
        cx: &mut SymCx,
    ) -> (Address, SymExpr, SymbolicPranks) {
        let (creator, creator_word, pranks) = self.prank_next_call(cx, false);
        let address = std::mem::replace(&mut self.address, creator);
        let address_word = std::mem::replace(&mut self.address_word, creator_word);
        self.pranks = pranks;
        self.call_depth += 1;
        let next_call = self.prank_next_call(cx, false);
        self.call_depth -= 1;
        self.address = address;
        self.address_word = address_word;
        self.end_call_prank();
        next_call
    }

    /// Ends the prank at the depth of the call or CREATE this frame made. Like Forge, it restores
    /// the origin from when the prank was set, even if another account made the call.
    pub(crate) fn end_call_prank(&mut self) {
        let depth = self.next_call_depth();
        let Some(prank) = self.pranks.nearest(depth).filter(|prank| prank.depth == depth) else {
            return;
        };
        let single_call = prank.single_call;
        let origin = prank.prank_origin.clone();
        self.pranks.set_origin(&self.origin_word, origin);
        if single_call {
            self.pranks.by_depth.remove(&depth);
        }
    }

    /// Returns Forge's error for a `vm.prank` (`single_call`) or `vm.startPrank` that would
    /// replace the nearest prank, which can belong to a calling frame.
    pub(crate) fn prank_overwrite_error(&self, single_call: bool) -> Option<&'static str> {
        let prank = self.pranks.nearest(self.next_call_depth())?;
        if !prank.used {
            Some("cannot overwrite a prank until it is applied at least once")
        } else if prank.single_call != single_call {
            Some(
                "cannot override an ongoing prank with a single vm.prank; use vm.startPrank to \
                 override the current prank",
            )
        } else {
            None
        }
    }

    /// Sets a prank for the calls and CREATEs of this frame.
    pub(crate) fn set_prank(
        &mut self,
        new_caller: (Address, SymExpr),
        new_origin: Option<SymExpr>,
        single_call: bool,
    ) {
        let depth = self.next_call_depth();
        let prank = SymbolicPrank {
            prank_caller: self.address_word.clone(),
            prank_origin: self.origin().clone(),
            new_caller,
            new_origin,
            depth,
            single_call,
            used: false,
        };
        self.pranks.by_depth.insert(depth, prank);
    }

    /// Removes the prank at the depth of this frame's calls. Like Forge, a calling frame's prank
    /// stays.
    pub(crate) fn stop_prank(&mut self) {
        self.pranks.by_depth.remove(&self.next_call_depth());
    }

    /// Returns whether Forge's `always_use_create_2_factory` setting covers a CREATE2 of this
    /// frame: one at the depth of the nearest prank, or without one, from a root frame.
    pub(crate) fn uses_create2_factory(&self) -> bool {
        let depth = self.next_call_depth();
        self.pranks.nearest(depth).map_or(1, |prank| prank.depth) == depth
    }

    /// Returns the `tx.origin` that this frame reads.
    pub(crate) fn origin(&self) -> &SymExpr {
        self.pranks.origin_override.as_ref().unwrap_or(&self.origin_word)
    }

    /// Resolves a pranked address word to its concrete account or representative symbolic slot,
    /// guarding a fresh representative against active precompiles not yet ruled out by the path.
    pub(crate) fn alias_pranked_address(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        word: SymExpr,
    ) -> Address {
        let address = self.address_or_symbolic_slot(cx, word.clone());
        // An alias that already holds state, such as a dealt balance, may hold it for a
        // precompile, so a guard would hide that state from reads through its address.
        if self.constrained_word(cx, &word).is_none() {
            self.world.record_pranked_address(word.clone());
            if !self.world.alias_holds_state(&word) {
                let precompiles = executor
                    .precompile_addresses
                    .iter()
                    .copied()
                    .filter(|precompile| {
                        let eq = SymBoolExpr::eq_word_const(cx, &word, address_word(*precompile));
                        !self.constraints.contains(&eq.not(cx))
                    })
                    .collect::<Vec<_>>();
                if !precompiles.is_empty() {
                    self.world.guard_symbolic_address(&word, &precompiles, false);
                }
            }
        }
        address
    }

    /// Returns the account the path already fixes the pranked `word` to.
    fn fixed_prank_address(&self, cx: &mut SymCx, word: &SymExpr) -> Option<Address> {
        self.decided_address(cx, word).or_else(|| self.world.resolve_address(word))
    }

    /// Resolves the pranked caller and origin accounts from their words again, so a word the
    /// path fixed after the prank, such as one the pranked call forked, names its account.
    ///
    /// A word that writes account state and that the path leaves free names no known account,
    /// since the pranked call or CREATE forked it first, but it may still name a precompile
    /// nothing touched yet, which a call to it decides. Its alias is guarded for those, so the
    /// state written to its representative account, such as the nonce an isolated call bumps,
    /// does not make that call report incomplete. A word that writes no account state takes no
    /// alias, so account reads and calls through it stay lazy.
    pub(crate) fn resolve_prank_addresses(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        delegates: bool,
        writes_caller: bool,
        writes_origin: bool,
    ) {
        let (caller, origin) = self.next_call_prank_words(cx, delegates);
        if let Some(word) = caller {
            let address = self.resolve_pranked_word(cx, executor, word, writes_caller);
            self.record_pranked_account(executor, address);
            let depth = self.next_call_depth();
            if let Some(prank) = self.pranks.by_depth.get_mut(&depth) {
                prank.new_caller.0 = address;
            }
        }
        if let Some(word) = origin {
            self.resolve_pranked_word(cx, executor, word, writes_origin);
        }
    }

    fn resolve_pranked_word(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        word: SymExpr,
        writes_account: bool,
    ) -> Address {
        if writes_account {
            self.alias_pranked_address(cx, executor, word)
        } else if let Some(fixed) = self.fixed_prank_address(cx, &word) {
            fixed
        } else {
            let address = word.representative_symbolic_address();
            self.world.record_pranked_address(word);
            address
        }
    }

    /// Records that Forge touches the account of a pranked sender, which makes a contract there a
    /// target of later handler calls.
    pub(crate) fn record_pranked_account(&mut self, executor: &ExecutorView<'_>, address: Address) {
        if executor.account_addresses.contains(&address) {
            self.world.record_state_read(address);
        }
    }

    /// Returns the accounts that Forge may have touched in a handler call of `sender` that ended in
    /// this state.
    pub(crate) fn touched_accounts(
        &self,
        executor: &ExecutorView<'_>,
        sender: Address,
    ) -> HashSet<Address> {
        let mut accounts = self.world.reached_accounts();
        accounts.extend([sender, self.block.coinbase]);
        // A symbolic address may be any of the known ones.
        if self.block.coinbase_word.is_some()
            || self.world.has_pranked_addresses()
            || self.pranks.by_depth.values().any(|prank| prank.new_caller.1.as_const().is_none())
        {
            accounts.extend(&executor.account_addresses);
        }
        accounts
    }

    /// Returns the caller mode, sender, and origin of the nearest prank at or above this frame, as
    /// Forge's `vm.readCallers` reports them.
    pub(crate) fn read_callers_words(&self, cx: &mut SymCx) -> Vec<SymExpr> {
        let origin = self.origin();
        let (mode, caller, origin) = match self.pranks.nearest(self.next_call_depth()) {
            Some(prank) => (
                if prank.single_call { 3 } else { 4 },
                &prank.new_caller.1,
                prank.new_origin.as_ref().unwrap_or(origin),
            ),
            None => (0, origin, origin),
        };
        vec![SymExpr::constant(cx, U256::from(mode)), caller.clone(), origin.clone()]
    }

    /// Returns the condition under which `vm.recordLogs` records a log of `emitter` with the first
    /// topic `topic`, as [`RecordedLogsFilter::matches`] decides for a concrete one.
    pub(crate) fn records_log_condition(
        &self,
        cx: &mut SymCx,
        emitter: &SymExpr,
        topic: Option<&SymExpr>,
    ) -> SymBoolExpr {
        if self.recorded_logs.is_none() {
            return SymBoolExpr::constant(cx, false);
        }
        let RecordedLogsFilter { emitters, selectors } = &self.recorded_logs_filter;
        let mut conditions = Vec::new();
        if !emitters.is_empty() {
            let accepted = emitters
                .iter()
                .map(|accepted| {
                    let accepted = SymExpr::constant(cx, address_word(*accepted));
                    emitter.same_address_condition(cx, &accepted)
                })
                .collect();
            conditions.push(SymBoolExpr::or(cx, accepted));
        }
        if !selectors.is_empty() {
            let accepted = topic
                .into_iter()
                .flat_map(|topic| selectors.iter().map(move |selector| (topic, selector)))
                .map(|(topic, selector)| SymBoolExpr::eq_word_const(cx, topic, (*selector).into()))
                .collect();
            conditions.push(SymBoolExpr::or(cx, accepted));
        }
        SymBoolExpr::and(cx, conditions)
    }

    /// Records `log` if `vm.recordLogs` selects it, which a `LOG` opcode has split the path on.
    pub(crate) fn record_log(
        &mut self,
        cx: &mut SymCx,
        log: SymbolicLog,
    ) -> Result<(), SymbolicError> {
        let recorded = self.records_log_condition(cx, &log.emitter, log.topics.first());
        let recorded = self
            .constrained_bool(cx, &recorded)
            .ok_or(SymbolicError::Unsupported("symbolic vm.recordLogs filter match"))?;
        if recorded && let Some(logs) = &mut self.recorded_logs {
            logs.push(log);
        }
        Ok(())
    }

    /// Returns whether an ether transfer emits a log (EIP-7708) that this path observes, as
    /// recorded logs whose filter accepts it and a pending `vm.expectEmit` that it may fill or
    /// match do.
    pub(crate) fn observes_transfer_logs(&self, executor: &ExecutorView<'_>) -> bool {
        let recorded = self.recorded_logs.is_some()
            && self.recorded_logs_filter.matches(&SYSTEM_ADDRESS, Some(&EIP7708_TRANSFER_TOPIC));
        executor.spec_id >= SpecId::AMSTERDAM
            && (recorded || self.expected_emits.iter().any(ExpectedEmit::may_observe_transfer_log))
    }

    pub(crate) fn record_sload(&mut self, address: Address, slot: SymExpr) {
        if let Some(record) = self.access_record.as_mut().filter(|record| !record.stopped) {
            record.read(address, slot);
        }
    }

    pub(crate) fn record_sstore(&mut self, address: Address, slot: SymExpr) {
        if let Some(record) = self.access_record.as_mut().filter(|record| !record.stopped) {
            record.write(address, slot);
        }
    }

    /// Checks the `vm.expectEmit` expectations after a call returns without reverting from a
    /// frame that declared one, and returns whether the call fails them.
    ///
    /// Like Forge's `check_call_emits`, the call fails when a `count >= 1` expectation is unmet,
    /// and all stay pending; otherwise they all end. Static calls keep them. Callers skip calls
    /// that `vm.expectRevert` handles, which also keep them.
    pub(crate) fn check_expected_emit_after_call(&mut self, kind: CallKind) -> bool {
        if self.is_static
            || matches!(kind, CallKind::StaticCall)
            || !self.expected_emits.iter().any(|expected| expected.depth == self.call_depth)
        {
            return false;
        }
        if let Some(unmet) = self
            .expected_emits
            .iter_mut()
            .find(|expected| !expected.found && !expected.is_forbidden())
        {
            unmet.failed = true;
            return true;
        }
        self.expected_emits.clear();
        false
    }

    /// Returns whether a call ended with a `vm.expectEmit` expectation unmet, or reverted without
    /// matching its `vm.expectRevert`.
    pub(crate) fn expectation_failed(&self) -> bool {
        self.expected_revert_failed || self.expected_emits.iter().any(|expected| expected.failed)
    }

    /// Returns the index of the expectation that Forge's `observe_log` fills or checks with the
    /// next log, or `None` when the log changes no expectation.
    pub(crate) fn expected_emit_to_observe(&self) -> Option<usize> {
        let emits = &self.expected_emits;
        if emits.iter().any(|expected| expected.template.is_none()) {
            // Fill the newest expectation that is not found yet.
            let found = emits.iter().position(|expected| expected.found).unwrap_or(emits.len());
            return Some(found.saturating_sub(1));
        }
        emits.iter().position(|expected| !expected.found && !expected.is_forbidden())
    }

    /// Settles the expectations of a root call that ends without a revert and returns whether all
    /// are met. Like Forge, unmet expectations fail the call and stay pending for the next one,
    /// except a `vm.expectRevert`, which ends with the call.
    pub(crate) fn settle_expectations(&mut self) -> bool {
        if self.expected_revert.take().is_some()
            || !self.expected_calls.iter().all(ExpectedCall::is_satisfied)
        {
            return false;
        }
        self.expected_emits.retain(|expected| !expected.found && !expected.is_forbidden());
        self.expected_emits.is_empty() && self.expected_creates.is_empty()
    }

    /// Clears pending cheatcode expectations after an abstract proof (such as CHC loop
    /// verification) has already confirmed that every halting post-loop exit satisfies them.
    pub(crate) fn clear_expectations(&mut self) {
        self.expected_revert = None;
        self.expected_calls.clear();
        self.expected_emits.clear();
        self.expected_creates.clear();
    }

    /// Returns the condition for an expected call or a mock to apply to a call to `target` with
    /// `calldata`, whatever value and gas the call passes.
    pub(crate) fn call_hook_condition(
        &self,
        cx: &mut SymCx,
        target: &SymExpr,
        calldata: &SymCalldata,
    ) -> SymBoolExpr {
        let hooks = self
            .expected_calls
            .iter()
            .map(|expected| (&expected.callee, &expected.data))
            .chain(self.call_mocks.iter().map(|mock| (&mock.callee, &mock.data)))
            .chain(self.function_mocks.iter().map(|mock| (&mock.callee, &mock.data)));
        let conditions = hooks
            .filter_map(|(callee, data)| {
                let data_condition = calldata.prefix_condition(cx, data)?;
                let callee = callee.clone().address_operand(cx);
                let callee_condition = SymBoolExpr::eq(cx, callee, target.clone());
                Some(SymBoolExpr::and(cx, vec![callee_condition, data_condition]))
            })
            .collect();
        SymBoolExpr::or(cx, conditions)
    }

    /// Sets a balance as `vm.deal` does where `condition` holds, recording the write so it survives
    /// reverts.
    pub(crate) fn set_persistent_balance(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
        value: SymExpr,
        condition: SymBoolExpr,
    ) -> Result<(), SymbolicError> {
        let previous = self.world.balance_word_for_address(cx, executor, address)?;
        let balance = SymExpr::ite(cx, condition.clone(), value, previous.clone());
        self.world.set_balance_word(address, balance.clone());
        if condition.as_const() == Some(true) {
            self.world.record_dealt_account(address);
        }
        self.persistent_writes.push(PersistentWrite::Balance {
            address,
            balance,
            previous,
            written: condition,
            absolute: SymBoolExpr::constant(cx, false),
        });
        Ok(())
    }

    /// Returns the concrete accounts that a cheatcode write through the free address word
    /// `word`, already masked to an address, may land on, each with the condition under which
    /// it does, and marks the word as written under those guards. A word the path constraints
    /// fix has none.
    pub(crate) fn guard_free_address_write(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        word: &SymExpr,
    ) -> Vec<(Address, SymBoolExpr)> {
        let canonical = self.world.canonical_alias_word(word).address_operand(cx);
        if self.constrained_word(cx, &canonical).is_some() {
            return Vec::new();
        }
        // A precompile nothing touched yet is left out: guarding a word for every precompile
        // would make each later cheatcode or pranked call that takes it fork over all of them.
        let candidates = self.world.concrete_alias_candidates(executor);
        self.world.guard_symbolic_address(&canonical, &candidates, true);
        candidates
            .into_iter()
            .map(|address| {
                let condition = SymBoolExpr::eq_word_const(cx, &canonical, address_word(address));
                (address, condition)
            })
            .collect()
    }

    /// Sets a nonce as the nonce cheatcodes do, recording the write so it survives reverts.
    pub(crate) fn set_persistent_nonce(
        &mut self,
        executor: &ExecutorView<'_>,
        address: Address,
        nonce: u64,
    ) -> Result<(), SymbolicError> {
        let previous = self.world.nonce(executor, address)?;
        self.world.set_nonce(address, nonce);
        self.persistent_writes.push(PersistentWrite::Nonce {
            address,
            nonce,
            previous,
            created: self.world.was_created_in_current_transaction(address),
            absolute: false,
        });
        Ok(())
    }

    /// Sets a potentially symbolic nonce as the nonce cheatcodes do, recording the write so it
    /// survives reverts.
    pub(crate) fn set_persistent_symbolic_nonce(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
        nonce: SymExpr,
    ) -> Result<(), SymbolicError> {
        let previous = self.world.nonce_word_for_address(cx, executor, address)?;
        self.link_account_constraints();
        self.world.set_symbolic_nonce(address, nonce.clone());
        self.persistent_writes.push(PersistentWrite::SymbolicNonce {
            address,
            nonce,
            previous,
            created: self.world.was_created_in_current_transaction(address),
            absolute: false,
        });
        Ok(())
    }

    /// Reapplies the persistent writes recorded since `start` after a failed frame restored the
    /// world.
    ///
    /// Forge's cheatcodes write balances and nonces outside the journal, so a revert only undoes
    /// the journaled changes made on top of them: each account keeps the sum of its writes'
    /// balance and nonce deltas, saturated once at the bounds, except that a revert which undoes
    /// the account's creation also undoes the nonce writes made since. A failed frame that
    /// restored a snapshot returns to the state from just before the first restore made since it
    /// started. The writes made after that restore changed another state, so they are absolute:
    /// each replaces the sum so far with the value it left.
    pub(crate) fn replay_persistent_writes(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        start: usize,
    ) -> Result<(), SymbolicError> {
        // Kept in the order the accounts were first written, so the built expressions do not
        // depend on hash order.
        let mut balance_writes = Vec::<(Address, SymExpr, Vec<_>)>::new();
        // The value of the last absolute write, if any, and the delta since.
        let mut nonce_writes = HashMap::<Address, (Option<u64>, i128)>::default();
        let mut symbolic_nonce_writes = Vec::<(Address, Vec<(SymExpr, SymExpr, bool)>)>::new();
        let mut restored = false;
        let writes = self.persistent_writes.split_off(start);
        // The failed frame may have fixed a symbolic address to an account and then changed the
        // nonce written through the address, so that address settles first. One that the frame had
        // not settled when it failed still has its writes on the representative account, so it
        // settles after this replay, as does one that no write concerns.
        let written = writes.iter().filter_map(PersistentWrite::address).collect::<Vec<_>>();
        self.settle_fixed_addresses_if(cx, executor, |representative, account| {
            written.contains(&account) && !written.contains(&representative)
        })?;
        self.ensure_replayable_deals(cx, &writes)?;
        // All nonce writes of an account with a symbolic one are replayed together, in order.
        let symbolic_nonce_accounts = writes
            .iter()
            .filter_map(|write| match write {
                PersistentWrite::SymbolicNonce { address, .. } => Some(*address),
                _ => None,
            })
            .collect::<HashSet<_>>();
        let mut record_symbolic_nonce = |address, nonce, previous, absolute| {
            let write = (nonce, previous, absolute);
            match symbolic_nonce_writes.iter_mut().find(|(account, _)| *account == address) {
                Some((_, writes)) => writes.push(write),
                None => symbolic_nonce_writes.push((address, vec![write])),
            }
        };
        for write in writes {
            match write {
                PersistentWrite::Balance { address, balance, previous, written, absolute } => {
                    let absolute = if restored { written.clone() } else { absolute };
                    let write = (balance, previous, written, absolute);
                    match balance_writes.iter_mut().find(|(account, ..)| *account == address) {
                        Some((_, _, writes)) => writes.push(write),
                        None => {
                            // Read before any replay, since an account without a balance of its
                            // own shows the one of a symbolic address that may name it.
                            let reverted =
                                self.world.balance_word_for_address(cx, executor, address)?;
                            balance_writes.push((address, reverted, vec![write]));
                        }
                    }
                }
                PersistentWrite::Nonce { address, nonce, previous, created, absolute } => {
                    if created && !self.world.was_created_in_current_transaction(address) {
                        continue;
                    }
                    if symbolic_nonce_accounts.contains(&address) {
                        let nonce = SymExpr::constant(cx, U256::from(nonce));
                        let previous = SymExpr::constant(cx, U256::from(previous));
                        record_symbolic_nonce(address, nonce, previous, restored || absolute);
                        continue;
                    }
                    let (set, delta) = nonce_writes.entry(address).or_default();
                    if restored || absolute {
                        (*set, *delta) = (Some(nonce), 0);
                    } else {
                        *delta += i128::from(nonce) - i128::from(previous);
                    }
                }
                PersistentWrite::SymbolicNonce { address, nonce, previous, created, absolute } => {
                    if created && !self.world.was_created_in_current_transaction(address) {
                        continue;
                    }
                    record_symbolic_nonce(address, nonce, previous, restored || absolute);
                }
                PersistentWrite::Restore { .. } => restored = true,
                PersistentWrite::Dropped => {}
            }
        }
        // Each account's balance and nonce writes are recorded again as one net change, so an
        // enclosing replay keeps this replay's saturation. A change that leaves the value as it is
        // matters only if an enclosing replay may set that value, which takes an absolute write or
        // an earlier restore. No replay encloses one in the root frame.
        let restored_before = self.call_depth > 0
            && self
                .persistent_writes
                .iter()
                .any(|write| matches!(write, PersistentWrite::Restore { .. }));
        for (address, reverted, writes) in balance_writes {
            let zero = SymExpr::zero(cx);
            // The exact sum of the balance and the deltas, as `high * 2^256 + low` with a signed
            // `high`.
            let mut low = reverted.clone();
            let mut high = zero.clone();
            let mut any_written = SymBoolExpr::constant(cx, false);
            let mut any_absolute = SymBoolExpr::constant(cx, false);
            for (balance, previous, written, absolute) in writes {
                // A write that left the balance as it was, or that is absolute wherever it was
                // made, adds nothing.
                if balance != previous && absolute != written {
                    let added = SymExpr::binop(cx, SymBinOp::Add, low.clone(), balance.clone());
                    let carry = SymBoolExpr::cmp(cx, SymCmpOp::Ult, added.clone(), low);
                    let carry = SymExpr::bool_word(cx, carry);
                    let borrow =
                        SymBoolExpr::cmp(cx, SymCmpOp::Ult, added.clone(), previous.clone());
                    let borrow = SymExpr::bool_word(cx, borrow);
                    high = SymExpr::binop(cx, SymBinOp::Add, high, carry);
                    high = SymExpr::binop(cx, SymBinOp::Sub, high, borrow);
                    low = SymExpr::binop(cx, SymBinOp::Sub, added, previous);
                }
                low = SymExpr::ite(cx, absolute.clone(), balance, low);
                high = SymExpr::ite(cx, absolute.clone(), zero.clone(), high);
                any_written = SymBoolExpr::or(cx, vec![any_written, written]);
                any_absolute = SymBoolExpr::or(cx, vec![any_absolute, absolute]);
            }
            let max = SymExpr::constant(cx, U256::MAX);
            let in_range = SymBoolExpr::eq(cx, high.clone(), zero.clone());
            let saturated = SymExpr::ite(cx, in_range, low, max);
            let negative = SymBoolExpr::cmp(cx, SymCmpOp::Slt, high, zero.clone());
            let balance = SymExpr::ite(cx, negative, zero, saturated);
            if balance == reverted && any_absolute.as_const() == Some(false) && !restored_before {
                continue;
            }
            self.world.set_balance_word(address, balance.clone());
            if any_written.as_const() == Some(true) {
                self.world.record_dealt_account(address);
            }
            self.persistent_writes.push(PersistentWrite::Balance {
                address,
                balance,
                previous: reverted,
                written: any_written,
                absolute: any_absolute,
            });
        }
        for (address, (set, delta)) in nonce_writes {
            let previous = self.world.nonce(executor, address)?;
            let nonce = (i128::from(set.unwrap_or(previous)) + delta).max(0);
            let nonce = u64::try_from(nonce).unwrap_or(u64::MAX);
            if nonce == previous && set.is_none() && !restored_before {
                continue;
            }
            self.world.set_nonce(address, nonce);
            self.persistent_writes.push(PersistentWrite::Nonce {
                address,
                nonce,
                previous,
                created: self.world.was_created_in_current_transaction(address),
                absolute: set.is_some(),
            });
        }
        for (address, writes) in symbolic_nonce_writes {
            let previous = self.world.nonce_word_for_address(cx, executor, address)?;
            self.link_account_constraints();
            // Every nonce operand is in `[0, u64::MAX]`, so positive and negative sums fit
            // cleanly in 256 bits without wrapping.
            let mut sum_pos = previous.clone();
            let mut sum_neg = SymExpr::zero(cx);
            let mut set = false;
            for (written, replaced, absolute) in writes {
                if absolute {
                    (sum_pos, sum_neg, set) = (written, SymExpr::zero(cx), true);
                } else {
                    sum_pos = SymExpr::binop(cx, SymBinOp::Add, sum_pos, written);
                    sum_neg = SymExpr::binop(cx, SymBinOp::Add, sum_neg, replaced);
                }
            }
            let underflow = SymBoolExpr::cmp(cx, SymCmpOp::Ult, sum_pos.clone(), sum_neg.clone());
            let diff = SymExpr::binop(cx, SymBinOp::Sub, sum_pos, sum_neg);
            let max = SymExpr::constant(cx, U256::from(u64::MAX));
            let overflow = SymBoolExpr::cmp(cx, SymCmpOp::Ugt, diff.clone(), max.clone());
            let clamped = SymExpr::ite(cx, overflow, max, diff);
            let zero = SymExpr::zero(cx);
            let nonce = SymExpr::ite(cx, underflow, zero, clamped);
            if nonce == previous && !set && !restored_before {
                continue;
            }
            self.world.set_symbolic_nonce(address, nonce.clone());
            self.persistent_writes.push(PersistentWrite::SymbolicNonce {
                address,
                nonce,
                previous,
                created: self.world.was_created_in_current_transaction(address),
                absolute: set,
            });
        }
        Ok(())
    }

    /// Rejects the `writes` of a failed frame that a replay cannot model.
    ///
    /// The run no longer knows an address that a restored snapshot does not know, so it neither
    /// keeps the balances and nonces written through that address nor compares it with the
    /// addresses used since. An account with a balance of its own that a symbolic address may name
    /// lacks what `vm.deal` wrote through the address before the run came to know the account.
    fn ensure_replayable_deals(
        &self,
        cx: &mut SymCx,
        writes: &[PersistentWrite],
    ) -> Result<(), SymbolicError> {
        let mut may_be_same = |left, right| {
            let same = self.world.same_free_account(cx, left, right);
            self.constrained_bool(cx, &same) != Some(false)
        };
        let written_to = |account| {
            writes.iter().any(|write| {
                matches!(
                    write,
                    PersistentWrite::Balance { address, .. } | PersistentWrite::Nonce { address, .. }
                        if *address == account
                )
            })
        };
        let aliases = self.world.non_created_symbolic_address_aliases();
        let forgotten = writes.iter().flat_map(|write| match write {
            PersistentWrite::Restore { forgotten, .. } => forgotten.as_slice(),
            _ => &[],
        });
        for &account in forgotten {
            let unreplayable = if self.world.symbolic_word_for_address(account).is_some() {
                aliases.iter().any(|(_, other)| *other != account && may_be_same(account, *other))
            } else {
                written_to(account)
            };
            if unreplayable {
                return Err(SymbolicError::Unsupported(
                    "failed call that restored a snapshot from before a symbolic address was used",
                ));
            }
        }
        let restored = writes.iter().any(|write| matches!(write, PersistentWrite::Restore { .. }));
        let written = |writes: &[PersistentWrite]| {
            let accounts = writes.iter().filter_map(|write| match write {
                PersistentWrite::Balance { address, .. } => Some(*address),
                _ => None,
            });
            accounts.collect::<BTreeSet<_>>()
        };
        for (word, representative) in aliases {
            let first = writes.iter().position(|write| write.sets_balance(representative));
            let Some(first) = first else { continue };
            let mut accounts = written(writes);
            if restored {
                accounts.extend(self.world.balances.keys());
            } else {
                // `vm.deal` writes the accounts the run knows before the representative one, and
                // the run knows them until the frame ends.
                let known = written(&writes[..first]);
                accounts.retain(|account| !known.contains(account));
            }
            for account in accounts {
                if self.world.symbolic_word_for_address(account).is_none()
                    && !self.world.is_guarded_against(&word, account)
                    && may_be_same(representative, account)
                {
                    return Err(SymbolicError::Unsupported(
                        "failed call with vm.deal through a symbolic address that may name an \
                         account it reached later",
                    ));
                }
            }
        }
        Ok(())
    }
}

/// One call into code the equivalence check does not know, with its inputs and its fresh results.
///
/// Calls of the two programs with equal inputs get equal results, as if the callee were one fixed
/// but unknown function of its inputs.
#[derive(Clone, Debug)]
pub(crate) struct UnknownCall {
    /// CALL or STATICCALL.
    pub(crate) opcode: u8,
    /// Account making the call.
    pub(crate) caller: Address,
    /// Abstract state of unknown accounts when the call was made.
    pub(crate) world: SymExpr,
    pub(crate) target: SymExpr,
    pub(crate) value: SymExpr,
    /// Explicit gas limit, unless the check compares the programs modulo gas.
    pub(crate) gas_limit: Option<SymExpr>,
    pub(crate) input_len: SymExpr,
    pub(crate) input: SymBytes,
    /// The accounts the program changed before the call, which the callee may read.
    pub(crate) caller_world: SymbolicWorld,
    /// Number of earlier unknown calls on the same path that had equal inputs.
    pub(crate) ordinal: SymExpr,
    pub(crate) success: SymExpr,
    pub(crate) output_len: SymExpr,
    pub(crate) output: SymBytes,
    /// Abstract state of unknown accounts after a state-changing call, without the value it
    /// transfers, which the world models.
    pub(crate) world_after: Option<SymExpr>,
    /// Ether the callee sent back to the caller during a state-changing call.
    pub(crate) ether_in: Option<SymExpr>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SymbolicLog {
    topics: Arc<[SymExpr]>,
    data_len: SymExpr,
    data: SymBytes,
    /// Address word of the account that emitted the log.
    emitter: SymExpr,
    /// Abstract state of unknown accounts when the log was emitted, for equivalence checking.
    pub(crate) unknown_world: Option<SymExpr>,
}

impl SymbolicLog {
    pub(crate) fn new(
        topics: Vec<SymExpr>,
        data_len: SymExpr,
        data: SymBytes,
        emitter: SymExpr,
    ) -> Self {
        Self { topics: topics.into(), data_len, data, emitter, unknown_world: None }
    }

    /// Returns the log of an ether transfer (EIP-7708).
    pub(crate) fn transfer(cx: &mut SymCx, from: SymExpr, to: SymExpr, value: SymExpr) -> Self {
        let topic = SymExpr::constant(cx, EIP7708_TRANSFER_TOPIC.into());
        let topics = vec![topic, from.address_operand(cx), to.address_operand(cx)];
        let data_len = SymExpr::constant(cx, U256::from(32));
        let emitter = SymExpr::constant(cx, address_word(SYSTEM_ADDRESS));
        Self::new(topics, data_len, SymBytes::word(cx, value), emitter)
    }

    /// Returns the condition under which this is the log of a transfer of no ether, which emits
    /// none.
    pub(crate) fn is_absent(&self, cx: &mut SymCx) -> SymBoolExpr {
        if self.emitter.as_const() != Some(address_word(SYSTEM_ADDRESS)) {
            return SymBoolExpr::constant(cx, false);
        }
        let value = self.data.word_at(cx, 0);
        SymBoolExpr::eq_word_const(cx, &value, U256::ZERO)
    }

    pub(crate) fn into_parts(self) -> (Arc<[SymExpr]>, SymExpr, SymBytes, SymExpr) {
        (self.topics, self.data_len, self.data, self.emitter)
    }

    pub(crate) fn has_topics(&self) -> bool {
        !self.topics.is_empty()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct AccessRecord {
    reads: HashMap<Address, Vec<SymExpr>>,
    writes: HashMap<Address, Vec<SymExpr>>,
    /// Set by `vm.stopRecord`, which keeps the recorded accesses but stops collecting new ones.
    stopped: bool,
}

impl AccessRecord {
    /// Stops collecting accesses while keeping the recorded ones, as `vm.stopRecord` does.
    pub(crate) const fn stop(&mut self) {
        self.stopped = true;
    }

    pub(crate) fn read(&mut self, address: Address, slot: SymExpr) {
        self.reads.entry(address).or_default().push(slot);
    }

    pub(crate) fn write(&mut self, address: Address, slot: SymExpr) {
        self.read(address, slot.clone());
        self.writes.entry(address).or_default().push(slot);
    }

    /// Moves the recorded accesses of `from` to `to`.
    fn move_account(&mut self, from: Address, to: Address) {
        for accesses in [&mut self.reads, &mut self.writes] {
            if let Some(slots) = accesses.remove(&from) {
                accesses.entry(to).or_default().extend(slots);
            }
        }
    }

    pub(crate) fn addresses(&self) -> Vec<Address> {
        let mut addresses =
            self.reads.keys().chain(self.writes.keys()).copied().collect::<Vec<_>>();
        addresses.sort_unstable();
        addresses.dedup();
        addresses
    }

    pub(crate) fn read_slots(&self, address: Address) -> Vec<SymExpr> {
        self.reads.get(&address).cloned().unwrap_or_default()
    }

    pub(crate) fn write_slots(&self, address: Address) -> Vec<SymExpr> {
        self.writes.get(&address).cloned().unwrap_or_default()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExpectedRevert {
    data: ExpectedRevertData,
    reverter: Option<SymExpr>,
    count: u64,
    remaining: u64,
    /// Whether a frame ran below the frame that set the expectation without consuming it, which
    /// passes Forge's `max_depth > depth` check when that frame reverts.
    deeper_frame_ran: bool,
}

impl ExpectedRevert {
    pub(crate) fn new(data: ExpectedRevertData, reverter: Option<SymExpr>, count: u64) -> Self {
        let count = count.max(1);
        Self { data, reverter, count, remaining: count, deeper_frame_ran: false }
    }

    pub(crate) const fn has_reverter(&self) -> bool {
        self.reverter.is_some()
    }

    pub(crate) const fn consume_one(&mut self) -> bool {
        self.remaining = self.remaining.saturating_sub(1);
        self.remaining == 0
    }

    /// Returns whether Forge checks a reverter for a revert expected more than once, where it
    /// reports the last failing call, which is the call itself unless it is a CREATE.
    pub(crate) const fn repeats_with_reverter(&self) -> bool {
        self.count > 1 && self.reverter.is_some()
    }

    /// Returns the reverter that Forge reports for a failed call: the call itself, `callee`, for
    /// a revert expected more than once, otherwise the first call that failed since
    /// `vm.expectRevert`.
    pub(crate) const fn reverted_by<'a>(
        &self,
        callee: Option<&'a SymExpr>,
        first_failed_callee: Option<&'a SymExpr>,
    ) -> Option<&'a SymExpr> {
        if self.count > 1 { callee } else { first_failed_callee }
    }

    /// Returns whether at least one expected revert has already matched.
    pub(crate) const fn matched_any(&self) -> bool {
        self.remaining < self.count
    }

    /// Returns whether a failure of the frame that set the expectation can meet it. Outside
    /// internal `expectRevert` mode, Forge requires a deeper call to have run: "call didn't revert
    /// at a lower depth than cheatcode call depth".
    pub(crate) const fn accepts_own_frame(&self, executor: &ExecutorView<'_>) -> bool {
        executor.internal_expect_revert || self.deeper_frame_ran || self.matched_any()
    }

    pub(crate) const fn has_reason(&self) -> bool {
        !matches!(self.data, ExpectedRevertData::Any)
    }

    pub(crate) fn match_condition(
        &self,
        cx: &mut SymCx,
        reverter: Option<&SymExpr>,
        return_data: &SymReturnData,
    ) -> Option<SymBoolExpr> {
        // Concrete data goes through Forge's own check, which decodes any encoding of a string
        // reason. Its result for empty data depends on how the call ended, so that data is
        // compared below.
        if return_data.len_word.as_const().is_some_and(|len| !len.is_zero())
            && let Ok(data) = return_data.read_concrete(cx, "symbolic revert data")
            && let Some(mismatch) =
                self.mismatch_error(reverter, InstrStop::Revert, &data.into(), &None)
        {
            return mismatch.is_none().then(|| SymBoolExpr::constant(cx, true));
        }
        let mut conditions = Vec::new();
        // Like Forge, skip the reverter check when no failing call or reverting CREATE was seen.
        if let Some(expected_reverter) = &self.reverter
            && let Some(reverter) = reverter
        {
            conditions.push(expected_reverter.same_address_condition(cx, reverter));
        }
        match &self.data {
            ExpectedRevertData::Any => {}
            ExpectedRevertData::Prefix(data) | ExpectedRevertData::Exact(data) => {
                // Like Forge, a partial match compares only the first 4 bytes.
                let raw = match &self.data {
                    ExpectedRevertData::Prefix(data) if data.len() >= 4 => {
                        (SymCmpOp::Uge, data.slice_concrete(cx, 0, 4))
                    }
                    _ => (SymCmpOp::Eq, data.clone()),
                };
                // Like Forge, also accept the expected bytes as the message of canonical
                // `Error(string)` or `CheatcodeError(string)` revert data, whatever follows the
                // message, even in place of its padding.
                let message = SymbolicAbiValue::String { bytes: data.clone() };
                let message =
                    encode_sequence(cx, [&message]).slice_concrete(cx, 0, 64 + data.len());
                let mut candidates = vec![raw];
                for selector in [Revert::SELECTOR, Vm::CheatcodeError::SELECTOR] {
                    let selector = SymBytes::concrete(cx, selector.to_vec());
                    let candidate = SymBytes::concat(cx, [selector, message.clone()]);
                    candidates.push((SymCmpOp::Uge, candidate));
                }
                let mut matches = Vec::new();
                for (len_op, candidate) in candidates {
                    if let Some(bytes_match) = return_data.bytes.prefix_condition(cx, &candidate) {
                        let len = SymExpr::constant(cx, U256::from(candidate.len()));
                        let len_match =
                            SymBoolExpr::cmp_word_expr(cx, len_op, &return_data.len_word, len);
                        matches.push(SymBoolExpr::and(cx, vec![len_match, bytes_match]));
                    }
                }
                if matches.is_empty() {
                    return None;
                }
                conditions.push(SymBoolExpr::or(cx, matches));
            }
        }
        Some(SymBoolExpr::and(cx, conditions))
    }

    /// Returns the error Forge reverts with when a frame ending with `status` and `retdata`, first
    /// failing in `reverted_by`, does not meet this expectation, `Some(None)` when it does, or
    /// `None` when the expectation, or the address it is compared with, is symbolic.
    pub(crate) fn mismatch_error(
        &self,
        reverted_by: Option<&SymExpr>,
        status: InstrStop,
        retdata: &Bytes,
        known_contracts: &Option<ContractsByArtifact>,
    ) -> Option<Option<Error>> {
        let (reason, partial_match) = match &self.data {
            ExpectedRevertData::Any => (None, false),
            ExpectedRevertData::Prefix(data) => (Some(data.as_concrete_slice()?), true),
            ExpectedRevertData::Exact(data) => (Some(data.as_concrete_slice()?), false),
        };
        let reverter = match &self.reverter {
            Some(reverter) => Some(word_to_address(reverter.as_const()?)),
            None => None,
        };
        // Without an expected reverter, Forge does not read the actual one.
        let reverted_by = match reverted_by {
            Some(reverted_by) if reverter.is_some() => {
                Some(word_to_address(reverted_by.as_const()?))
            }
            _ => None,
        };
        Some(expect_revert_mismatch(
            reason,
            partial_match,
            reverter,
            reverted_by,
            status,
            retdata,
            known_contracts,
        ))
    }

    pub(crate) const fn mark_deeper_frame_ran(&mut self) {
        self.deeper_frame_ran = true;
    }

    pub(crate) const fn deeper_frame_ran(&self) -> bool {
        self.deeper_frame_ran
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ExpectedRevertData {
    Any,
    Prefix(SymBytes),
    Exact(SymBytes),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AssumeNoRevert {
    pub(crate) filters: Option<Vec<ExpectedRevert>>,
    pub(crate) reverted_by: Option<SymExpr>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExpectedCall {
    pub(crate) callee: SymExpr,
    value: Option<U256>,
    gas: Option<u64>,
    min_gas: Option<u64>,
    pub(crate) data: SymBytes,
    expected: u64,
    observed: u64,
    exact: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExpectedCreate {
    bytecode: Vec<u8>,
    deployer: SymExpr,
    kind: CreateKind,
}

impl ExpectedCreate {
    pub(crate) const fn new(bytecode: Vec<u8>, deployer: SymExpr, kind: CreateKind) -> Self {
        Self { bytecode, deployer, kind }
    }

    pub(crate) fn match_condition(
        &self,
        cx: &mut SymCx,
        deployer: &SymExpr,
        kind: CreateKind,
        bytecode: &[u8],
    ) -> Option<SymBoolExpr> {
        if self.bytecode != bytecode {
            return None;
        }
        self.deployer_match_condition(cx, deployer, kind)
    }

    pub(crate) fn deployer_match_condition(
        &self,
        cx: &mut SymCx,
        deployer: &SymExpr,
        kind: CreateKind,
    ) -> Option<SymBoolExpr> {
        (self.kind == kind).then(|| self.deployer.same_address_condition(cx, deployer))
    }
}

impl ExpectedCall {
    pub(crate) fn new(
        callee: SymExpr,
        value: Option<U256>,
        gas: Option<u64>,
        min_gas: Option<u64>,
        data: SymBytes,
        count: Option<u64>,
    ) -> Self {
        let stipend =
            u64::from(if value.is_some_and(|value| !value.is_zero()) { CALL_STIPEND } else { 0 });
        Self {
            callee,
            value,
            gas: gas.map(|gas| gas.saturating_add(stipend)),
            min_gas: min_gas.map(|gas| gas.saturating_add(stipend)),
            data,
            expected: count.unwrap_or(1),
            observed: 0,
            exact: count.is_some(),
        }
    }

    pub(crate) const fn callee_expr(&self) -> &SymExpr {
        &self.callee
    }

    pub(crate) const fn value(&self) -> Option<U256> {
        self.value
    }

    pub(crate) fn match_condition(
        &self,
        cx: &mut SymCx,
        world: &SymbolicWorld,
        callee: Address,
        value: Option<U256>,
        gas: &SymExpr,
        calldata: &SymCalldata,
    ) -> Result<Option<SymBoolExpr>, SymbolicError> {
        if !self.value.is_none_or(|expected| value == Some(expected)) {
            return Ok(None);
        }
        // Only a call that may match needs its gas.
        let condition = call_match_condition(cx, world, &self.callee, callee, &self.data, calldata)
            .filter(|condition| condition.as_const() != Some(false));
        Ok(if condition.is_some() && self.gas_matches(gas, value)? { condition } else { None })
    }

    fn gas_matches(&self, gas: &SymExpr, value: Option<U256>) -> Result<bool, SymbolicError> {
        if !self.has_gas_filter() {
            return Ok(true);
        }
        let mut gas = gas.as_const_or("symbolic expected call gas")?;
        if value.is_some_and(|value| !value.is_zero()) {
            gas = gas.saturating_add(U256::from(CALL_STIPEND));
        }
        Ok(self.gas.is_none_or(|expected| gas == U256::from(expected))
            && self.min_gas.is_none_or(|expected| gas >= U256::from(expected)))
    }

    /// Returns whether the expectation only matches calls with a certain gas limit.
    pub(crate) const fn has_gas_filter(&self) -> bool {
        self.gas.is_some() || self.min_gas.is_some()
    }

    /// Counts a matching call and returns whether an exact count still allows it.
    pub(crate) const fn observe(&mut self) -> bool {
        self.observed = self.observed.saturating_add(1);
        !self.exact || self.observed <= self.expected
    }

    pub(crate) const fn is_satisfied(&self) -> bool {
        if self.exact { self.observed == self.expected } else { self.observed >= self.expected }
    }

    /// Returns the condition under which `other` cannot be registered beside this expectation. An
    /// explicit count conflicts with the same callee and data even when the filters differ.
    pub(crate) fn conflict_condition(&self, cx: &mut SymCx, other: &Self) -> Option<SymBoolExpr> {
        if !(self.exact || other.exact) || self.data.len() != other.data.len() {
            return None;
        }
        let data_condition = self.data.prefix_condition(cx, &other.data)?;
        let [callee, other] = [self, other].map(|call| call.callee.clone().address_operand(cx));
        let callee_condition = SymBoolExpr::eq(cx, callee, other);
        Some(SymBoolExpr::and(cx, vec![callee_condition, data_condition]))
    }
}

/// Registers an expected call that conflicts with none, using the concrete cheatcode's
/// keyed-additive semantics.
pub(crate) fn register_expected_call(
    expected_calls: &mut Vec<ExpectedCall>,
    cx: &mut SymCx,
    expected: ExpectedCall,
) {
    if let Some(existing) = expected_calls.iter_mut().find(|call| {
        call.callee == expected.callee
            && call.value == expected.value
            && call.gas == expected.gas
            && call.min_gas == expected.min_gas
            && call.data.same_bytes(cx, &expected.data)
    }) {
        existing.expected += expected.expected;
    } else {
        expected_calls.push(expected);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CallMock {
    pub(crate) callee: SymExpr,
    value: Option<U256>,
    pub(crate) data: SymBytes,
    returns: Vec<SymReturnData>,
    reverts: bool,
    calls: usize,
}

impl CallMock {
    pub(crate) const fn new(
        callee: SymExpr,
        value: Option<U256>,
        data: SymBytes,
        returns: Vec<SymReturnData>,
        reverts: bool,
    ) -> Self {
        Self { callee, value, data, returns, reverts, calls: 0 }
    }

    pub(crate) const fn value(&self) -> Option<U256> {
        self.value
    }

    pub(crate) fn specificity(&self) -> (usize, bool) {
        (self.data.len(), self.value.is_some())
    }

    /// Returns whether the mock answers the call; Forge runs the real callee when the selected
    /// mock's return queue is empty.
    pub(crate) const fn answers(&self) -> bool {
        !self.returns.is_empty()
    }

    pub(crate) fn match_condition(
        &self,
        cx: &mut SymCx,
        world: &SymbolicWorld,
        callee: Address,
        value: Option<U256>,
        calldata: &SymCalldata,
    ) -> Option<SymBoolExpr> {
        if !self.value.is_none_or(|expected| value == Some(expected)) {
            return None;
        }
        call_match_condition(cx, world, &self.callee, callee, &self.data, calldata)
    }

    /// Repeats the last response once the queue is exhausted. An empty queue has no response.
    pub(crate) fn next_outcome(&mut self) -> Option<(SymReturnData, bool)> {
        let data = self.returns.get(self.calls).or_else(|| self.returns.last())?;
        self.calls = self.calls.saturating_add(1);
        Some((data.clone(), self.reverts))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FunctionMock {
    callee: SymExpr,
    target: Address,
    data: SymBytes,
}

impl FunctionMock {
    pub(crate) const fn new(callee: SymExpr, target: Address, data: SymBytes) -> Self {
        Self { callee, target, data }
    }

    pub(crate) const fn callee_expr(&self) -> &SymExpr {
        &self.callee
    }

    pub(crate) fn matches_definition(
        &self,
        cx: &mut SymCx,
        callee: &SymExpr,
        data: &SymBytes,
    ) -> bool {
        self.callee == *callee && self.data.same_bytes(cx, data)
    }

    /// Whether this mock matches every call with its selector rather than its full calldata.
    pub(crate) fn matches_selector(&self) -> bool {
        self.data.len() == 4
    }

    pub(crate) const fn target(&self) -> Address {
        self.target
    }

    /// The condition for this mock to match a call whose code address is `code_address`, with
    /// `calldata` matching its data in full or as the selector.
    pub(crate) fn code_match_condition(
        &self,
        cx: &mut SymCx,
        world: &SymbolicWorld,
        code_address: &SymExpr,
        calldata: &SymCalldata,
    ) -> Option<SymBoolExpr> {
        let data_condition = self.data_condition(cx, calldata)?;
        let callee_condition = match code_address.as_const() {
            Some(address) => world.callee_condition(cx, &self.callee, word_to_address(address)),
            None => SymBoolExpr::eq(cx, self.callee.clone(), code_address.clone()),
        };
        Some(SymBoolExpr::and(cx, vec![callee_condition, data_condition]))
    }

    pub(crate) fn match_condition(
        &self,
        cx: &mut SymCx,
        world: &SymbolicWorld,
        callee: Address,
        calldata: &SymCalldata,
    ) -> Option<SymBoolExpr> {
        let data_condition = self.data_condition(cx, calldata)?;
        let callee_condition = world.callee_condition(cx, &self.callee, callee);
        Some(SymBoolExpr::and(cx, vec![callee_condition, data_condition]))
    }

    fn data_condition(&self, cx: &mut SymCx, calldata: &SymCalldata) -> Option<SymBoolExpr> {
        if self.matches_selector() {
            calldata.prefix_condition(cx, &self.data)
        } else {
            calldata.eq_condition(cx, &self.data)
        }
    }
}

/// Returns the condition for a call to `callee` with `calldata` to match the callee word `word`
/// and to start with `data`.
fn call_match_condition(
    cx: &mut SymCx,
    world: &SymbolicWorld,
    word: &SymExpr,
    callee: Address,
    data: &SymBytes,
    calldata: &SymCalldata,
) -> Option<SymBoolExpr> {
    let data_condition = calldata.prefix_condition(cx, data)?;
    let callee_condition = world.callee_condition(cx, word, callee);
    Some(SymBoolExpr::and(cx, vec![callee_condition, data_condition]))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExpectedEmit {
    checks: ExpectedEmitChecks,
    emitter: Option<SymExpr>,
    count: u64,
    /// Number of logs that matched the template so far.
    matched: u64,
    /// Whether `count` logs matched, after which the expectation moves to the back.
    found: bool,
    template: Option<SymbolicLog>,
    /// Set by `vm.expectEmitAnonymous`, which lets a log without topics fill the template.
    anonymous: bool,
    /// Call depth of the frame that declared the expectation.
    depth: usize,
    /// Whether a call ended with the expectation unmet, which failed that call.
    failed: bool,
}

impl ExpectedEmit {
    pub(crate) const fn new(
        checks: ExpectedEmitChecks,
        emitter: Option<SymExpr>,
        count: u64,
        anonymous: bool,
        depth: usize,
    ) -> Self {
        Self {
            checks,
            emitter,
            count,
            matched: 0,
            found: false,
            template: None,
            anonymous,
            depth,
            failed: false,
        }
    }

    /// Returns whether `count` logs matched this expectation.
    pub(crate) const fn found(&self) -> bool {
        self.found
    }

    /// Returns whether this expectation forbids logs matching its template (`count = 0`).
    pub(crate) const fn is_forbidden(&self) -> bool {
        self.count == 0
    }

    /// Returns whether this expectation was declared by `vm.expectEmitAnonymous`.
    pub(crate) const fn is_anonymous(&self) -> bool {
        self.anonymous
    }

    pub(crate) const fn template(&self) -> Option<&SymbolicLog> {
        self.template.as_ref()
    }

    pub(crate) fn set_template(&mut self, log: SymbolicLog) {
        self.template = Some(log);
    }

    /// Counts one matching log and returns whether the expectation is now found. A found
    /// expectation is met, so a call that failed it earlier no longer marks it failed.
    pub(crate) const fn consume_one(&mut self) -> bool {
        self.matched += 1;
        self.found = self.matched >= self.count;
        self.failed &= !self.found;
        self.found
    }

    /// Returns whether the log of an ether transfer (EIP-7708) may fill the template or match it.
    /// A log that does neither changes nothing.
    fn may_observe_transfer_log(&self) -> bool {
        if self.found {
            return false;
        }
        let Some(template) = &self.template else { return true };
        let topic = template.topics.first().and_then(SymExpr::as_const);
        let emitter = self.emitter.as_ref().and_then(SymExpr::as_const);
        template.topics.len() == 3
            && (!self.checks.topics[0]
                || topic.is_none_or(|topic| B256::from(topic) == EIP7708_TRANSFER_TOPIC))
            && emitter.is_none_or(|emitter| word_to_address(emitter) == SYSTEM_ADDRESS)
    }

    pub(crate) fn match_condition(
        &self,
        cx: &mut SymCx,
        template: &SymbolicLog,
        actual: &SymbolicLog,
    ) -> Option<SymBoolExpr> {
        let mut conditions = Vec::new();
        if let Some(expected_emitter) = &self.emitter {
            conditions.push(expected_emitter.same_address_condition(cx, &actual.emitter));
        }
        // Like Forge, logs with different topic counts never match.
        if template.topics.len() != actual.topics.len() {
            return Some(SymBoolExpr::constant(cx, false));
        }
        for ((left, right), check) in
            template.topics.iter().zip(actual.topics.iter()).zip(self.checks.topics)
        {
            if check {
                conditions.push(SymBoolExpr::eq(cx, left.clone(), right.clone()));
            }
        }

        if self.checks.data {
            conditions.push(SymBoolExpr::eq(
                cx,
                template.data_len.clone(),
                actual.data_len.clone(),
            ));
            if template.data.len() != actual.data.len() {
                // Different concrete sizes never match; buffers of a symbolic size cannot be
                // compared byte by byte.
                let concrete =
                    template.data_len.as_const().is_some() && actual.data_len.as_const().is_some();
                return concrete.then(|| SymBoolExpr::constant(cx, false));
            }
            conditions.extend((0..template.data.len()).map(|idx| {
                let template = template.data.byte(cx, idx);
                let actual = actual.data.byte(cx, idx);
                SymBoolExpr::eq(cx, template, actual)
            }));
        }

        Some(SymBoolExpr::and(cx, conditions))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ExpectedEmitChecks {
    topics: [bool; 4],
    data: bool,
}

impl Default for ExpectedEmitChecks {
    fn default() -> Self {
        Self { topics: [true; 4], data: true }
    }
}

impl ExpectedEmitChecks {
    pub(crate) fn from_non_anonymous_args(
        cx: &mut SymCx,
        state: &PathState,
        args_offset: usize,
    ) -> Result<Self, SymbolicError> {
        Self::from_args(cx, state, args_offset, false)
    }

    pub(crate) fn from_anonymous_args(
        cx: &mut SymCx,
        state: &PathState,
        args_offset: usize,
    ) -> Result<Self, SymbolicError> {
        Self::from_args(cx, state, args_offset, true)
    }

    /// Reads the check flags, which start at the first topic for an anonymous event and at the
    /// second otherwise, as the first topic of a non-anonymous event is always checked.
    fn from_args(
        cx: &mut SymCx,
        state: &PathState,
        args_offset: usize,
        anonymous: bool,
    ) -> Result<Self, SymbolicError> {
        let reason =
            if anonymous { "symbolic vm.expectEmitAnonymous" } else { "symbolic vm.expectEmit" };
        let mut flags = [true; 5];
        for (index, flag) in flags[usize::from(!anonymous)..].iter_mut().enumerate() {
            *flag = read_abi_bool_arg(cx, state, args_offset, index, reason)?;
        }
        let [topic0, topic1, topic2, topic3, data] = flags;
        Ok(Self { topics: [topic0, topic1, topic2, topic3], data })
    }
}

impl Deref for PathState {
    type Target = CallFrame;

    fn deref(&self) -> &Self::Target {
        &self.frame
    }
}

impl DerefMut for PathState {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.frame
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CallFrame {
    pub(crate) pc: usize,
    pub(crate) address: Address,
    pub(crate) address_word: SymExpr,
    pub(crate) storage_address: Address,
    /// The account whose code runs, which a DELEGATECALL, a mock or an EIP-7702 delegation
    /// chooses.
    pub(crate) code_address: Address,
    pub(crate) caller: Address,
    pub(crate) caller_word: SymExpr,
    pub(crate) callvalue: SymExpr,
    pub(crate) is_static: bool,
    pub(crate) is_constructor: bool,
    /// Whether this is the frame of a storage hook callback itself, not of a call that it makes.
    pub(crate) is_storage_hook: bool,
    pub(crate) calldata: SymCalldata,
    pub(crate) stack: SymStack,
    pub(crate) memory: SymMemory,
    pub(crate) return_data: SymReturnData,
    /// The code that a mock of a root call runs instead of that of the target, which is empty when
    /// the mock answers the call itself.
    pub(crate) mocked_code: Option<SymCode>,
    /// Whether a mock reverts the root call with `return_data`.
    pub(crate) mock_reverts: bool,
    /// Whether this root frame returned with an expectation unmet, for which Forge reverts the
    /// call but keeps its writes.
    pub(crate) returned_unmet: bool,
    /// Chronological `(pc, snapshot)` entries recorded at `JUMPDEST`s while scanning for enclosing
    /// loops (for `loopInvariant` or CHC loop proving). Empty on normal paths without loop
    /// annotations.
    pub(crate) loop_header_snapshots: Vec<(usize, Box<PathState>)>,
    /// Whether the next contract that this call to the CREATE2 deployer creates gets cheatcode
    /// access.
    pub(crate) shares_access: bool,
}

impl CallFrame {
    pub(crate) fn new(
        cx: &mut SymCx,
        address: Address,
        storage_address: Address,
        caller: Address,
        callvalue: SymExpr,
        is_static: bool,
        calldata: SymCalldata,
    ) -> Self {
        Self {
            pc: 0,
            address,
            address_word: SymExpr::constant(cx, address_word(address)),
            storage_address,
            code_address: address,
            caller,
            caller_word: SymExpr::constant(cx, address_word(caller)),
            callvalue,
            is_static,
            is_constructor: false,
            is_storage_hook: false,
            calldata,
            stack: SymStack::default(),
            memory: SymMemory::default(),
            return_data: SymReturnData::empty(cx),
            mocked_code: None,
            mock_reverts: false,
            returned_unmet: false,
            loop_header_snapshots: Vec::new(),
            shares_access: false,
        }
    }
}

/// The loops of a path in its call, recorded only for `symbolic.loop`. Steps are values of
/// [`PathState::depth`].
#[derive(Clone, Debug, Default)]
pub(crate) struct PathLoops {
    /// For each step after which more than one path went on, what these paths ran.
    pub(crate) forks: Vec<Arc<Mutex<ForkCoverage>>>,
    /// Jumps that repeated a loop per [`PathState::loop_key`] of the destination.
    pub(crate) jumps: HashMap<Vec<usize>, LoopJumps>,
    /// The step at which the path first passed each `JUMPDEST` in the current iterations of its
    /// loops and the number of `forks` before it, per [`PathState::place`] and in the order it
    /// passed them.
    pub(crate) passed: IndexMap<Vec<usize>, (usize, usize)>,
    /// The arms that the path took.
    pub(crate) arms: BranchArms,
    /// The arms of the branches that the path merged.
    pub(crate) merged_arms: Vec<Arc<MergedArm>>,
    /// The arms that the path only ran to see whether those of a branch meet again, such as the
    /// ones behind a loop in which it stays.
    pub(crate) tried_arms: BranchArms,
}

impl PathLoops {
    /// Returns the recursions that the path ran.
    pub(crate) fn recursions(&self) -> Vec<Arc<Recursion>> {
        self.jumps
            .values()
            .filter_map(|jumps| {
                let (outermost, first_step) = jumps.recursion.clone()?;
                // The key of a call can also start with that of another outermost call, as via-IR
                // pushes the return address of a later call before it makes an earlier one.
                let calls = self.jumps.iter().filter(|(_, jumps)| {
                    jumps.recursion.as_ref().is_some_and(|(other, _)| *other == outermost)
                });
                let addresses = calls.flat_map(|(call, _)| &call[1..]).copied().collect();
                Some(Arc::new(Recursion { first_step, outermost, addresses }))
            })
            .collect()
    }
}

/// An arm of a `JUMPI`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct BranchArm {
    /// The program counter after the `JUMPI`.
    pc: usize,
    jumped: bool,
    /// The [`PathState::stack_labels`] after the `JUMPI`.
    labels: Vec<(usize, usize)>,
}

impl BranchArm {
    fn other(&self) -> Self {
        Self { jumped: !self.jumped, ..self.clone() }
    }

    /// Returns whether both arms of `JUMPI`s with the same program counter and direction belong to
    /// the same code, as other calls of an internal function are other code of a loop.
    ///
    /// The code at a program counter finds its return address at one distance from the top of the
    /// stack, and the code at this address the next one. So while the addresses are the same, both
    /// stacks have one at the same distances, and where only one of them has a label, it is data.
    /// In one of the `recursions`, the first address that differs is that of its function if this
    /// arm has one of the recursion there, and each call in the outermost one is the same code. So
    /// every other address of this arm is on the other stack too. The calls that only repeat the
    /// same addresses are also one loop for [`PathState::loop_key`].
    fn is_same_code(&self, other: &Self, recursions: &HashSet<Arc<Recursion>>) -> bool {
        let differing = self.labels.iter().rev().find_map(|&(distance, label)| {
            let index = other.labels.binary_search_by(|(other, _)| distance.cmp(other)).ok()?;
            (other.labels[index].1 != label).then_some(label)
        });
        let Some(label) = differing else { return true };
        let (addresses, others) = (self.addresses(), other.addresses());
        addresses.iter().eq(&others)
            || recursions.iter().any(|recursion| {
                let outer = &recursion.outermost[1..];
                recursion.addresses.contains(&label)
                    && others.iter().take(outer.len()).eq(outer)
                    && addresses.iter().all(|address| {
                        recursion.addresses.contains(address) || others.contains(address)
                    })
            })
    }

    /// Returns the return addresses on the stack, each once.
    fn addresses(&self) -> IndexSet<usize> {
        self.labels.iter().map(|&(_, label)| label).collect()
    }
}

/// The last step at which a path took each arm of a `JUMPI`, and the program counter of the arm.
/// The step is zero for an arm that it did not take.
#[derive(Clone, Debug, Default)]
pub(crate) struct BranchArms(BTreeMap<BranchArm, (usize, usize)>);

impl BranchArms {
    /// Records that the path took `arm` of a `JUMPI` with the destination `dest` at `step`.
    pub(crate) fn take(&mut self, step: usize, arm: BranchArm, dest: usize) {
        let (start, other_start) = if arm.jumped { (dest, arm.pc) } else { (arm.pc, dest) };
        self.0.entry(arm.other()).or_insert((0, other_start));
        self.0.entry(arm).or_insert((0, start)).0 = step;
    }

    /// Adds the arms in `other`.
    pub(crate) fn extend(&mut self, other: &Self) {
        for (arm, &(step, start)) in &other.0 {
            let (last, _) = self.0.entry(arm.clone()).or_insert((0, start));
            *last = step.max(*last);
        }
    }

    /// Returns both arms of each branch that the path ran after `step`, with the program counter of
    /// the arm.
    pub(crate) fn since(&self, step: usize) -> Vec<(BranchArm, usize)> {
        let took = |arm: &BranchArm| self.0.get(arm).is_some_and(|&(last, _)| last > step);
        self.0
            .iter()
            .filter(|(arm, _)| took(arm) || took(&arm.other()))
            .map(|(arm, &(_, start))| (arm.clone(), start))
            .collect()
    }

    /// Returns whether the path took `arm` after `step`, in one of the `recursions` at any depth.
    fn took_after(
        &self,
        arm: &BranchArm,
        step: usize,
        recursions: &HashSet<Arc<Recursion>>,
    ) -> bool {
        let first = BranchArm { pc: arm.pc, jumped: arm.jumped, labels: Vec::new() };
        self.0
            .range(first..)
            .take_while(|(other, _)| (other.pc, other.jumped) == (arm.pc, arm.jumped))
            .any(|(other, &(last, _))| last > step && arm.is_same_code(other, recursions))
    }
}

/// An arm of a merged branch.
#[derive(Debug)]
pub(crate) struct MergedArm {
    /// The condition under which the path took the arm.
    pub(crate) condition: SymBoolExpr,
    /// The arm and those that it ran before it met the other one.
    pub(crate) arms: BranchArms,
}

/// What the paths that went on from a fork ran before their call ended.
#[derive(Debug, Default)]
pub(crate) struct ForkCoverage {
    /// Number of the paths that are known to be feasible.
    pub(crate) feasible: usize,
    /// The constraints of each path whose feasibility the solver has not decided.
    pub(crate) undecided: Vec<Vec<SymBoolExpr>>,
    /// Whether one of them completed the call without reverting.
    completed: bool,
    /// The arms that one of them took.
    arms: BranchArms,
    /// The recursions that one of them ran.
    recursions: HashSet<Arc<Recursion>>,
    /// The ones that merged branches.
    merged: Vec<Arc<MergedPath>>,
}

impl ForkCoverage {
    pub(crate) fn new(feasible: usize, undecided: Vec<Vec<SymBoolExpr>>) -> Self {
        Self { feasible, undecided, ..Default::default() }
    }
}

/// A path that merged branches, when its call ended.
#[derive(Debug)]
pub(crate) struct MergedPath {
    merged_arms: Vec<Arc<MergedArm>>,
    pub(crate) constraints: Vec<SymBoolExpr>,
    pub(crate) replayable_storage: SymbolicVars,
    pub(crate) witness: Option<Arc<SymbolicModel>>,
}

/// The calls of a recursive function.
#[derive(Debug, PartialEq, Eq, Hash)]
pub(crate) struct Recursion {
    /// The step of the outermost call.
    pub(crate) first_step: usize,
    /// The [`PathState::loop_key`] of this call.
    pub(crate) outermost: Vec<usize>,
    /// The return addresses on the stack in any of the calls, also in the ones that returned.
    addresses: BTreeSet<usize>,
}

/// A path that `symbolic.loop` dropped.
#[derive(Debug)]
pub(crate) struct CutLoop {
    /// Its forks since it entered the loop.
    pub(crate) forks: Vec<Arc<Mutex<ForkCoverage>>>,
    /// The number of those in the first iteration.
    pub(crate) first_forks: usize,
    /// The step at which it entered the loop.
    pub(crate) first_step: usize,
    /// The same, or that of the outermost call if the loop is a recursion.
    pub(crate) outermost_step: usize,
    /// The recursions that it ran.
    pub(crate) recursions: Vec<Arc<Recursion>>,
    /// The arms of the `JUMPI`s that it ran or merged in the loop, without those that only revert.
    pub(crate) arms: Vec<BranchArm>,
    /// The same for those that it only tried, most of them behind the loop.
    pub(crate) tried_arms: Vec<BranchArm>,
}

impl CutLoop {
    /// Returns whether paths that parted from the dropped one after the first iteration completed
    /// the call and took every arm of the branches that it ran, so that all code in the loop ran
    /// along with the code behind it. Of the branches that it only tried, a path that left the loop
    /// before may have taken the arm, such as one for an empty list. `can_take` tells whether a
    /// path can meet the condition of an arm that it merged.
    pub(crate) fn is_covered(
        &self,
        mut can_take: impl FnMut(&MergedPath, &SymBoolExpr) -> bool,
    ) -> bool {
        // All calls of a recursion in the loop are the same code, whichever of the paths ran it.
        let mut recursions = self.recursions.iter().cloned().collect::<HashSet<_>>();
        for fork in &self.forks {
            recursions.extend(fork.lock().unwrap().recursions.iter().cloned());
        }
        recursions.retain(|recursion| recursion.first_step >= self.outermost_step);
        let took =
            |arms: &BranchArms, arm: &BranchArm| arms.took_after(arm, self.first_step, &recursions);
        let mut all_taken = |forks: &[Arc<Mutex<ForkCoverage>>], arms: &[BranchArm]| {
            let mut untaken = arms.to_vec();
            for fork in forks {
                let fork = fork.lock().unwrap();
                untaken.retain(|arm| !took(&fork.arms, arm));
            }
            if untaken.is_empty() {
                return true;
            }
            let merged = forks
                .iter()
                .flat_map(|fork| fork.lock().unwrap().merged.clone())
                .map(|path| (Arc::as_ptr(&path), path))
                .collect::<IndexMap<_, _>>();
            untaken.iter().all(|arm| {
                merged.values().any(|path| {
                    path.merged_arms
                        .iter()
                        .any(|merged| took(&merged.arms, arm) && can_take(path, &merged.condition))
                })
            })
        };
        let later_forks = &self.forks[self.first_forks..];
        later_forks.iter().any(|fork| fork.lock().unwrap().completed)
            && all_taken(later_forks, &self.arms)
            && all_taken(&self.forks, &self.tried_arms)
    }
}

/// Jumps of a path that repeated one loop.
#[derive(Clone, Debug, Default)]
pub(crate) struct LoopJumps {
    /// The step at which the path entered the loop.
    pub(crate) first_step: usize,
    /// If the loop is a recursion, the [`PathState::loop_key`] of its outermost call and the step
    /// of this call.
    pub(crate) recursion: Option<(Vec<usize>, usize)>,
    pub(crate) total: u32,
    /// The path's `forks` in each iteration that counts against `symbolic.loop`.
    pub(crate) counted: Vec<Range<usize>>,
    /// The path's `forks` in the first iteration.
    pub(crate) first_forks: Range<usize>,
    /// Number of the path's `forks` at the last jump beyond `symbolic.loop`.
    pub(crate) forks_past_bound: usize,
}

/// The pranks of a path, which its frames share, and the `tx.origin` they set.
///
/// Like Forge's, they survive the frame and the root call that set them, and reverts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SymbolicPranks {
    /// Pranks by the depth of the calls they were set for, or first used by.
    by_depth: BTreeMap<usize, SymbolicPrank>,
    /// The `tx.origin` that replaces the one of the running transaction.
    pub(crate) origin_override: Option<SymExpr>,
}

impl SymbolicPranks {
    /// Returns the pranks that `setUp` left behind.
    pub(crate) fn from_executor(
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
    ) -> Result<Self, SymbolicError> {
        if executor.pranks.values().any(|prank| prank.delegate_call) {
            return Err(SymbolicError::Unsupported(
                "symbolic delegatecall prank inherited from setUp",
            ));
        }
        let mut word = |address| SymExpr::constant(cx, address_word(address));
        let by_depth = executor
            .pranks
            .iter()
            .map(|(&depth, prank)| {
                let prank = SymbolicPrank {
                    prank_caller: word(prank.prank_caller),
                    prank_origin: word(prank.prank_origin),
                    new_caller: (prank.new_caller, word(prank.new_caller)),
                    new_origin: prank.new_origin.map(&mut word),
                    depth: prank.depth,
                    single_call: prank.single_call,
                    used: prank.used,
                };
                (depth, prank)
            })
            .collect();
        Ok(Self { by_depth, origin_override: executor.origin_override.map(word) })
    }

    /// Returns the prank Forge finds for a call at `depth`: the last one at or above it.
    fn nearest(&self, depth: usize) -> Option<&SymbolicPrank> {
        self.by_depth.range(..=depth).next_back().map(|(_, prank)| prank)
    }

    fn set_origin(&mut self, transaction_origin: &SymExpr, origin: SymExpr) {
        self.origin_override = (origin != *transaction_origin).then_some(origin);
    }

    /// Returns whether any caller/origin prank is currently queued at any call depth.
    pub(crate) fn has_active_pranks(&self) -> bool {
        !self.by_depth.is_empty()
    }
}

/// Forge's `Prank`, with the words of its accounts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SymbolicPrank {
    /// The account that set the prank, whose calls it changes.
    prank_caller: SymExpr,
    /// The `tx.origin` when the prank was set.
    prank_origin: SymExpr,
    new_caller: (Address, SymExpr),
    new_origin: Option<SymExpr>,
    /// The depth of the calls and CREATEs of the frame that set the prank.
    depth: usize,
    /// Whether the prank is a `vm.prank` rather than a `vm.startPrank`.
    single_call: bool,
    /// Whether a call or CREATE used the prank.
    used: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StorageWrite {
    address: Address,
    key: SymExpr,
    value: SymExpr,
    /// Condition under which the write lands, for a write through a free symbolic address that
    /// may denote this account.
    guard: Option<SymBoolExpr>,
    /// The [`SymbolicWorld::transaction`] that made the write.
    transaction: u64,
}

impl StorageWrite {
    pub(crate) const fn new(
        address: Address,
        key: SymExpr,
        value: SymExpr,
        transaction: u64,
    ) -> Self {
        Self { address, key, value, guard: None, transaction }
    }

    pub(crate) const fn address(&self) -> Address {
        self.address
    }

    pub(crate) const fn key(&self) -> &SymExpr {
        &self.key
    }

    pub(crate) const fn value(&self) -> &SymExpr {
        &self.value
    }

    pub(crate) const fn guard(&self) -> Option<&SymBoolExpr> {
        self.guard.as_ref()
    }

    pub(crate) fn select_from(
        cx: &mut SymCx,
        writes: &[Self],
        address: Address,
        key: SymExpr,
        base: SymExpr,
    ) -> SymExpr {
        let mut value = base;
        for write in writes.iter().filter(|write| write.address == address) {
            let write_value = match &write.guard {
                Some(guard) => SymExpr::ite(cx, guard.clone(), write.value.clone(), value.clone()),
                None => write.value.clone(),
            };
            value = key.clone().select_storage_write(cx, write.key.clone(), write_value, value);
        }
        value
    }
}

/// World data shared copy-on-write by branched paths and snapshots.
#[derive(Clone, Debug, Default)]
pub(crate) struct SymbolicWorldState {
    storage: Vec<StorageWrite>,
    transient_storage: Vec<StorageWrite>,
    created_accounts: HashSet<Address>,
    current_transaction_created_accounts: HashSet<Address>,
    balances: HashMap<Address, SymExpr>,
    /// Accounts whose balance follows from a `vm.deal`, whatever they held before it.
    dealt_accounts: HashSet<Address>,
    code_cache: HashMap<Address, SymCode>,
    /// Accounts whose code was written during the run; `code_cache` also holds backend reads.
    written_code: HashSet<Address>,
    nonces: HashMap<Address, u64>,
    /// Symbolic account nonces written during an inductive invariant step.
    symbolic_nonces: HashMap<Address, SymExpr>,
    /// Accounts whose balance, nonce, storage, or persistence the run read, recorded where the
    /// world answers each query, so every opcode and cheatcode observation is covered. State
    /// written later through an alias of the account would change these answers.
    state_reads: HashSet<Address>,
    /// Hashed addresses that the run read on a fork as if the chain had no account there, and
    /// those of the contracts that it created before it restored a snapshot.
    hashed_placeholders: HashSet<SymExpr>,
    /// Accounts whose code was ever written during the run, which a snapshot restore does not
    /// clear, since a read made while the code was in place may still be held in a local.
    code_write_history: HashSet<Address>,
    existing_accounts: HashSet<Address>,
    destroyed_accounts: HashSet<Address>,
    pending_selfdestructs: HashSet<Address>,
    arbitrary_storage_accounts: HashMap<Address, bool>,
    /// The members of `arbitrary_storage_accounts` that the run marked with
    /// `vm.setArbitraryStorage`. Like the rest of Forge's cheatcode state, the marks stay across
    /// reverts.
    arbitrary_storage_test_accounts: HashSet<Address>,
    arbitrary_storage_copies: HashMap<Address, Address>,
    arbitrary_storage_all: bool,
    /// Accounts whose pre-state storage is symbolic for an inductive invariant step, mapped to
    /// per-slot `(preserved_bitmask, concrete_masked_value)` entries (1-bits keep their `setUp()`
    /// value, 0-bits are symbolic; `U256::MAX` preserves the entire 32-byte slot).
    inductive_storage_accounts: HashMap<Address, HashMap<U256, (U256, U256)>>,
    /// Whether non-system account ETH balances are symbolic in an inductive pre-state.
    inductive_balances: bool,
    /// Accounts whose pre-state ETH balance was read symbolically under `inductive_balances`.
    inductive_balance_accounts: HashSet<Address>,
    /// Symbolic pre-state ETH balances keyed by symbol for concrete inductive-step replay.
    replay_inductive_balances: HashMap<Symbol, Address>,
    /// Symbolic pre-state ETH balances read through non-concrete address expressions.
    replay_symbolic_inductive_balances: HashMap<Symbol, Vec<SymExpr>>,
    /// Whether non-system account nonces are symbolic in an inductive pre-state.
    inductive_nonces: bool,
    /// Accounts whose pre-state nonce was read symbolically under `inductive_nonces`.
    inductive_nonce_accounts: HashSet<Address>,
    /// Symbolic pre-state nonces keyed by symbol for concrete inductive-step replay.
    replay_inductive_nonces: HashMap<Symbol, Address>,
    /// Symbolic pre-state nonces read through non-concrete address expressions.
    replay_symbolic_inductive_nonces: HashMap<Symbol, Vec<SymExpr>>,
    /// Symbolic pre-state block and transaction environment variables installed for an inductive
    /// invariant step.
    inductive_block_symbols: Option<InductiveBlockSymbols>,
    zero_init_symbolic_storage: bool,
    /// Whether strict unbounded proof mode is active.
    unbounded: bool,
    /// First base read of each symbolic key. Which `setUp` slot a key selects depends on the slot
    /// hashes the run has seen, so later reads reuse it.
    symbolic_key_base_reads: HashMap<(Address, SymExpr), SymExpr>,
    /// Values of the base reads at fixed keys. A base read at a symbolic key that names one of the
    /// slots returned the same value.
    fixed_key_base_reads: BTreeMap<(Address, U256), U256>,
    /// Accounts with a base read whose symbol a later draw of arbitrary storage would share. A
    /// revert keeps them, since a local may still hold the value.
    symbolic_base_read_accounts: HashSet<Address>,
    /// Accounts whose storage was arbitrary in code that reverted. A local may still hold a value
    /// drawn there, which a base read of the slot need not return.
    reverted_arbitrary_storage: HashSet<Address>,
    /// Equivalence-checking account mode: accounts that are not created here and have no known
    /// code — including Foundry's harness addresses (`CHEATCODE_ADDRESS`,
    /// `SYMBOLIC_VM_COMPAT_ADDRESS`, and `HARDHAT_CONSOLE_ADDRESS`) — are treated as ordinary
    /// unknown accounts whose balance, code size, and code hash are symbolic and whose calls are
    /// abstracted. Must only be enabled together with `SymbolicExecutor::equivalence`, which gates
    /// executor-side harness interception identically.
    symbolic_accounts: bool,
    /// Whether transient storage that the run did not write is unknown, as earlier calls of the
    /// transaction may have written it. Otherwise, and in accounts created here, it is zero.
    unknown_transient_storage: bool,
    /// Unknown external accounts whose code size or code hash was read, in first-seen order:
    /// `(address_word, account)` with `address_word` masked to 160 bits.
    symbolic_code_accounts: Vec<(SymExpr, Address)>,
    /// Unknown external accounts whose `EXTCODEHASH` was read.
    symbolic_codehash_accounts: HashSet<Address>,
    /// Initial balances an equivalence check read, in first-seen order: `(address_word, balance)`
    /// with `address_word` masked to 160 bits.
    initial_balances: Vec<(SymExpr, SymExpr)>,
    /// What an equivalence check's programs changed balances by, per address word masked to 160
    /// bits. Changes through words that name the same account add up, in any order.
    balance_changes: Vec<(SymExpr, SymExpr)>,
    /// State-changing calls into unknown code, in order: `(caller, world_after)`, where
    /// `world_after` is [`UnknownCall::world_after`].
    unknown_account_changes: Vec<(Address, SymExpr)>,
    /// Address words whose accounts have non-zero nonces during execution (such as `caller` and
    /// `tx.origin` from Spurious Dragon onward).
    non_empty_nonce_words: Vec<SymExpr>,
    /// Symbolic `tx.origin` address word, constrained by EIP-3607 / EIP-7702 code rules.
    origin_word: Option<SymExpr>,
    symbolic_address_aliases: HashMap<SymExpr, Address>,
    /// Secondary symbolic address words proven equal on this path to a canonical key in
    /// `symbolic_address_aliases`.
    symbolic_address_equivalences: HashMap<SymExpr, SymExpr>,
    /// Symbolic caller or origin words a prank applied without creating an account alias, so a
    /// call to one still models the outside-candidate branch as an empty account.
    pranked_symbolic_addresses: HashSet<SymExpr>,
    /// `(address_word, extcodesize_word)` pairs observed via `EXTCODESIZE` on this path in
    /// non-unbounded mode, so a call to a dealt placeholder whose observed `EXTCODESIZE` is
    /// constrained to zero still resolves as a codeless call.
    observed_extcodesizes: Vec<(SymExpr, SymExpr)>,
    /// Aliased words that a guarded cheatcode write went through, with the concrete accounts
    /// each may still denote and whether it received every write through the word. Such a word
    /// does not resolve to its representative account, which only stands for it where it names
    /// none of these accounts.
    guarded_symbolic_addresses: HashMap<SymExpr, BTreeMap<Address, bool>>,
    replay_storage_slots: HashMap<Symbol, Vec<SymbolicReplayStorageSlot>>,
    replay_symbolic_storage_keys: HashMap<Symbol, Vec<(Address, SymExpr)>>,
    /// The symbol of the first read of each arbitrary slot at a concrete key. A symbolic key that
    /// the path constraints fix reads at a concrete key too, so key terms that differ but name
    /// the same slot, such as an address word with and without its cleanup mask, read one value.
    concrete_slot_symbols: HashMap<(Address, U256), Symbol>,
    /// Slots that `vm.store` wrote, also in `setUp`. Like Forge's explicit slots, they stay
    /// marked across reverts, and their reads return the journal value rather than an arbitrary
    /// one.
    explicit_slots: Vec<StorageMark>,
    /// Slots whose reads may return a journal value that the world does not track rather than an
    /// arbitrary one: slots `vm.warmSlot` warmed, and every slot of storage that the SVM helpers
    /// made arbitrary again after reads drew from it. Marks stay across reverts.
    untracked_slots: Vec<StorageMark>,
    /// The values that reads of arbitrary storage drew and saved in Forge's journal below the
    /// writes. Like writes, a revert drops them, while Forge keeps the values themselves cached.
    drawn_slots: Vec<StorageWrite>,
    /// The slots of arbitrary storage that Forge cached a drawn value for, also in `setUp`, by
    /// the account that owns the cache: the source of a copy. Like the cache, they stay across
    /// reverts. Storage with `overwrite` draws again only where none is cached, and a read of a
    /// copy only saves its draw in the source where none is.
    cached_slots: Vec<StorageMark>,
    /// Slots that were read or written, with the last [`SymbolicWorld::transaction`] that did, or
    /// `None` where it had created the account, which then holds no older storage. Like in Forge's
    /// journal, they stay loaded when a call of that transaction reverts.
    loaded_slots: Vec<(Address, SymExpr, Option<u64>)>,
    /// Counts the journal states that reverts, transactions, and resets of arbitrary storage
    /// start, so reads of untracked journal values in different states use different symbols.
    journal_generation: u64,
    /// Set by a `vm.roll` whose block numbers the path does not fix, where Forge fills EIP-2935
    /// history with writes the world does not hold, or a `vm.etch` that replaces the history
    /// contract where the world cannot clear the ring as Forge does. Reverts and snapshot restores
    /// clear it with the rest of the world.
    eip2935_history_unknown: bool,
    /// Set once the run cooled storage slots, also in code that reverted. Forge draws for a cold
    /// slot even where a write left it at zero.
    cooled_slots: bool,
    /// Accounts whose entire storage overlay was havoc'd by inductive loop verification, mapped to
    /// the monotonic havoc epoch that separates reads across distinct havocs.
    havoc_storage_epochs: HashMap<Address, u64>,
}

/// Storage slots that a condition on their reads covers.
#[derive(Clone, Debug, PartialEq, Eq)]
struct StorageMark {
    address: Address,
    /// The slot, or every slot of the account without one.
    slot: Option<SymExpr>,
    /// Where the mark applies, such as for a write through a word that may name several accounts.
    guard: Option<SymBoolExpr>,
}

impl StorageMark {
    /// Returns where the marks of `address` in `marks` cover `key`. Keys compare like those of
    /// storage writes, so a mark covers a read exactly where a write to its slot would.
    fn covers(cx: &mut SymCx, marks: &[Self], address: Address, key: &SymExpr) -> SymBoolExpr {
        let mut conditions = Vec::new();
        for mark in marks.iter().filter(|mark| mark.address == address) {
            let mut condition = match &mark.slot {
                Some(slot) => key.storage_key_eq(cx, slot),
                None => SymBoolExpr::constant(cx, true),
            };
            if let Some(guard) = &mark.guard {
                condition = SymBoolExpr::and(cx, vec![guard.clone(), condition]);
            }
            conditions.push(condition);
        }
        SymBoolExpr::or(cx, conditions)
    }

    /// Pushes `mark` to `marks` unless it is there.
    fn insert(marks: &mut Vec<Self>, mark: Self) {
        if !marks.contains(&mark) {
            marks.push(mark);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SymbolicReplayStorageSlot {
    address: Address,
    slot: U256,
}

/// A `vm.snapshotState` entry: the world state with the block environment and gas price, which
/// Forge restores together.
#[derive(Clone, Debug)]
struct SymbolicSnapshot {
    state: Arc<SymbolicWorldState>,
    /// The transaction that took the snapshot, or `None` once another top-level one started.
    transaction: Option<u64>,
    block: SymbolicBlock,
    gas_price: SymExpr,
}

/// How calls into unknown code may change a property of an account.
#[derive(Clone, Copy)]
enum UnknownChange {
    /// To any value.
    Any,
    /// To any larger value.
    Grows,
    /// To any value while the property of this name is zero: code neither changes nor goes away
    /// within a transaction, and a nonce never returns to zero, which is all that is read of it.
    WhileZero(&'static str),
}

#[derive(Clone, Debug, Default)]
pub(crate) struct SymbolicWorld {
    state: Arc<SymbolicWorldState>,
    /// Number of the running transaction, above that of every storage write, draw, and load made
    /// before it started. Those of a call that ran as its own transaction then belong to its
    /// caller's.
    transaction: u64,
    /// The transaction to return to after a call that runs as its own one. A snapshot that the
    /// call restores replaces the state of its caller's transaction too.
    caller_transaction: Option<u64>,
    snapshots: HashMap<U256, SymbolicSnapshot>,
    next_snapshot_id: u64,
    /// Snapshots the backend held when the run started, whose state the world cannot restore.
    backend_snapshots: HashSet<U256>,
    /// `svm.snapshotStorage` and `svm.snapshotState` entries in call order: the account, or `None`
    /// for all of them, the id, and the state then.
    svm_snapshots: Vec<(Option<Address>, U256, Arc<SymbolicWorldState>)>,
    /// Equalities between the value a read at a fixed symbolic key draws and the first value of
    /// its slot, for the path to add to its constraints.
    slot_symbol_links: Vec<SymBoolExpr>,
    /// Conditions that zero-init reads at symbolic keys did not alias a slot `setUp` wrote at a
    /// key the run did not recognize, for the path to prefer in its counterexample models.
    unaliased_slot_preferences: Vec<SymBoolExpr>,
    /// Bounds on fresh unknown-account code symbols, for the path to add to its constraints.
    account_constraints: Vec<SymBoolExpr>,
    /// While a read through a symbolic address reads one account it may denote, the condition
    /// that it denotes that account. The read happens only where the condition holds.
    symbolic_account_guard: Option<SymBoolExpr>,
    /// While an untracked read runs, the fresh value it reads where arbitrary storage would draw.
    untracked_value: Option<SymExpr>,
    /// During `failed()`, Forge exposes only this contract and the cheatcode account.
    pub(crate) legacy_failed_target: Option<Address>,
    /// Even a discarded `failed()` path must report unsupported state access.
    pub(crate) legacy_failed_unmodeled: bool,
}

impl SymbolicWorldState {
    /// Deletes the accounts that self-destructed in the transaction that just ended. From
    /// Amsterdam onward they keep the balance they still hold (EIP-8246).
    fn apply_pending_selfdestructs(&mut self, cx: &mut SymCx, executor: &ExecutorView<'_>) {
        for address in std::mem::take(&mut self.pending_selfdestructs) {
            self.nonces.insert(address, 0);
            self.symbolic_nonces.remove(&address);
            self.code_cache.insert(address, SymCode::empty(cx));
            self.written_code.insert(address);
            self.storage.retain(|write| write.address != address);
            self.transient_storage.retain(|write| write.address != address);
            // A deleted account reads zero storage like a fresh one.
            self.created_accounts.insert(address);
            if executor.spec_id < SpecId::AMSTERDAM {
                self.balances.insert(address, SymExpr::zero(cx));
                self.existing_accounts.remove(&address);
                self.destroyed_accounts.insert(address);
            }
        }
    }
}

impl Deref for SymbolicWorld {
    type Target = SymbolicWorldState;

    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

impl SymbolicWorld {
    pub(crate) fn is_destroyed(&self, address: Address) -> bool {
        self.destroyed_accounts.contains(&address)
    }

    pub(crate) fn set_storage_layout(&mut self, layout: SymbolicStorageLayout) {
        let state = Arc::make_mut(&mut self.state);
        state.arbitrary_storage_all = matches!(layout, SymbolicStorageLayout::Generic);
        state.zero_init_symbolic_storage = matches!(layout, SymbolicStorageLayout::ZeroInit);
    }

    pub(crate) fn set_unbounded(&mut self, unbounded: bool) {
        Arc::make_mut(&mut self.state).unbounded = unbounded;
    }

    pub(crate) fn sload(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
        key: SymExpr,
        concrete_key: Option<U256>,
    ) -> Result<SymExpr, SymbolicError> {
        self.read_storage(cx, executor, address, key, concrete_key, false)
    }

    pub(crate) const fn in_legacy_failed_call(&self) -> bool {
        self.legacy_failed_target.is_some()
    }

    fn check_legacy_failed_account(&mut self, address: Address) {
        self.legacy_failed_unmodeled |= self
            .legacy_failed_target
            .is_some_and(|test| address != test && address != CHEATCODE_ADDRESS);
    }

    /// Reads storage like `SLOAD`, or like `vm.load` with `cheatcode`, which draws arbitrary
    /// values only for cold zero slots, also with `overwrite`.
    fn read_storage(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
        key: SymExpr,
        concrete_key: Option<U256>,
        cheatcode: bool,
    ) -> Result<SymExpr, SymbolicError> {
        if address == HISTORY_STORAGE_ADDRESS && self.eip2935_history_unknown {
            return Err(SymbolicError::Unsupported("unmodeled EIP-2935 history storage"));
        }
        if self.in_legacy_failed_call() {
            self.check_legacy_failed_account(address);
            let Some(slot) = concrete_key.or_else(|| key.as_const()) else {
                self.legacy_failed_unmodeled = true;
                return Ok(SymExpr::zero(cx));
            };
            self.legacy_failed_unmodeled |= self.arbitrary_storage_all
                || self.arbitrary_storage_accounts.contains_key(&address)
                || self.arbitrary_storage_copies.contains_key(&address)
                || self.inductive_storage_accounts.contains_key(&address)
                || self.havoc_storage_epochs.contains_key(&address);
            // Forge copies only changed slots. Even a slot written then restored reads as zero.
            let key = SymExpr::constant(cx, slot);
            let base = self.storage_base(cx, executor, address, &key, Some(slot))?;
            let after = StorageWrite::select_from(cx, &self.storage, address, key, base.clone());
            let unchanged = SymBoolExpr::eq(cx, after.clone(), base);
            let zero = SymExpr::zero(cx);
            return Ok(SymExpr::ite(cx, unchanged, zero, after));
        }
        self.record_state_read(address);
        let read_key = concrete_key.map_or_else(|| key.clone(), |key| SymExpr::constant(cx, key));
        self.record_loaded_slot(address, &read_key);
        if let Some(&epoch) = self.havoc_storage_epochs.get(&address) {
            let base = havoc_storage_read_symbol(cx, address, epoch, &read_key);
            return Ok(StorageWrite::select_from(cx, &self.storage, address, read_key, base));
        }
        if let Some(value) =
            self.arbitrary_storage_read(cx, executor, address, &key, concrete_key, cheatcode)?
        {
            return Ok(value);
        }
        let base = self.storage_base(cx, executor, address, &key, concrete_key)?;
        Ok(StorageWrite::select_from(cx, &self.storage, address, read_key, base))
    }

    /// Conservatively havocs the entire storage overlay of `address` for inductive loop
    /// verification, discarding pre-loop writes and replacing every subsequent base read with a
    /// functionally-consistent symbolic value scoped to `epoch`.
    pub(crate) fn havoc_account_storage(&mut self, address: Address, epoch: u64) {
        let state = Arc::make_mut(&mut self.state);
        state.storage.retain(|write| write.address != address);
        state.havoc_storage_epochs.insert(address, epoch);
    }

    pub(crate) fn sstore(&mut self, address: Address, key: SymExpr, value: SymExpr) {
        self.legacy_failed_unmodeled |= self.in_legacy_failed_call();
        self.record_loaded_slot(address, &key);
        let write = StorageWrite::new(address, key, value, self.transaction);
        Arc::make_mut(&mut self.state).storage.push(write);
    }

    /// Stores `value` at `key` of `address` only where `guard` holds.
    pub(crate) fn guarded_sstore(
        &mut self,
        address: Address,
        key: SymExpr,
        value: SymExpr,
        guard: SymBoolExpr,
    ) {
        self.legacy_failed_unmodeled |= self.in_legacy_failed_call();
        self.record_loaded_slot(address, &key);
        let guard = Some(guard);
        let write = StorageWrite { address, key, value, guard, transaction: self.transaction };
        Arc::make_mut(&mut self.state).storage.push(write);
    }

    /// Reads the global fail slot: Forge bookkeeping, so arbitrary storage never makes it up.
    pub(crate) fn global_fail_slot(
        &self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
    ) -> Result<SymExpr, SymbolicError> {
        let base = executor
            .backend
            .storage(CHEATCODE_ADDRESS, GLOBAL_FAIL_SLOT)
            .map(|value| SymExpr::constant(cx, value))?;
        let key = SymExpr::constant(cx, GLOBAL_FAIL_SLOT);
        Ok(StorageWrite::select_from(cx, &self.storage, CHEATCODE_ADDRESS, key, base))
    }

    /// Returns the distinct storage keys written to `address` in this world, oldest first.
    pub(crate) fn storage_write_keys(&self, address: Address) -> Vec<SymExpr> {
        let mut keys = Vec::new();
        for write in self.storage.iter().filter(|write| write.address == address) {
            if !keys.contains(&write.key) {
                keys.push(write.key.clone());
            }
        }
        keys
    }

    /// Returns the key of every storage write in this world, only of writes to `address` when
    /// given.
    pub(crate) fn written_storage_keys(
        &self,
        address: Option<Address>,
    ) -> impl Iterator<Item = &SymExpr> {
        self.storage
            .iter()
            .filter(move |write| address.is_none_or(|address| write.address == address))
            .map(|write| &write.key)
    }

    /// Returns every address word whose balance an equivalence check's program changed.
    pub(crate) fn changed_balances(&self) -> Vec<SymExpr> {
        self.balance_changes.iter().map(|(word, _)| word.clone()).collect()
    }

    /// Returns every account this world wrote storage of, oldest first.
    pub(crate) fn storage_write_addresses(&self) -> Vec<Address> {
        let mut addresses = Vec::new();
        for write in &self.storage {
            if !addresses.contains(&write.address) {
                addresses.push(write.address);
            }
        }
        addresses
    }

    /// Returns the account and key of every transient storage write, oldest first.
    pub(crate) fn transient_write_slots(&self) -> Vec<(Address, SymExpr)> {
        let mut slots = Vec::new();
        for write in &self.transient_storage {
            let slot = (write.address, write.key.clone());
            if !slots.contains(&slot) {
                slots.push(slot);
            }
        }
        slots
    }

    /// Returns every account whose nonce this world changed.
    pub(crate) fn nonce_addresses(&self) -> Vec<Address> {
        self.nonces.keys().copied().collect()
    }

    /// Returns every account created in this world.
    pub(crate) fn created_account_addresses(&self) -> Vec<Address> {
        self.created_accounts.iter().copied().collect()
    }

    /// Enables equivalence-checking account mode (must be paired with
    /// `SymbolicExecutor::equivalence`).
    pub(crate) fn enable_symbolic_accounts(&mut self) {
        Arc::make_mut(&mut self.state).symbolic_accounts = true;
    }

    /// Leaves the transient storage at the start of the current transaction's call unknown.
    pub(crate) fn enable_unknown_transient_storage(&mut self) {
        Arc::make_mut(&mut self.state).unknown_transient_storage = true;
    }

    /// Records address words whose accounts have non-zero nonces during transaction execution.
    pub(crate) fn set_non_empty_nonce_words(&mut self, words: Vec<SymExpr>) {
        Arc::make_mut(&mut self.state).non_empty_nonce_words = words;
    }

    /// Records the symbolic `tx.origin` address word so external code-size queries respect
    /// EIP-3607 (and EIP-7702 delegation designators from Prague onward).
    pub(crate) fn set_origin_word(&mut self, word: SymExpr) {
        Arc::make_mut(&mut self.state).origin_word = Some(word);
    }

    /// Aliases a symbolic address word to the account that stands for it.
    pub(crate) fn alias_symbolic_address(&mut self, word: SymExpr, address: Address) {
        Arc::make_mut(&mut self.state).symbolic_address_aliases.insert(word, address);
    }

    /// Returns whether `address` is an account whose code the equivalence check does not know.
    pub(crate) fn is_unknown_account(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
    ) -> Result<bool, SymbolicError> {
        if !self.symbolic_accounts
            || self.created_accounts.contains(&address)
            || self.destroyed_accounts.contains(&address)
            || executor.is_listed_precompile(address)
        {
            return Ok(false);
        }
        Ok(self.extcode(cx, executor, address)?.is_empty())
    }

    pub(crate) fn tload(&self, cx: &mut SymCx, address: Address, key: SymExpr) -> SymExpr {
        let base = if self.unknown_transient_storage && !self.created_accounts.contains(&address) {
            let account = SymExpr::constant(cx, address_word(address));
            unknown_function_word(cx, "transient_storage", vec![account, key.clone()])
        } else {
            SymExpr::zero(cx)
        };
        StorageWrite::select_from(cx, &self.transient_storage, address, key, base)
    }

    pub(crate) fn tstore(&mut self, address: Address, key: SymExpr, value: SymExpr) {
        let write = StorageWrite::new(address, key, value, self.transaction);
        Arc::make_mut(&mut self.state).transient_storage.push(write);
    }

    /// Reads storage during compositional summary extraction, returning the overlaid value and the
    /// formal pre-state storage symbol if the read depends on pre-state storage.
    pub(crate) fn summary_sload(
        &mut self,
        cx: &mut SymCx,
        address: Address,
        key: SymExpr,
    ) -> (SymExpr, Option<Symbol>) {
        let symbol = symbolic_storage_symbol(cx, address, &key);
        let base = SymExpr::get_var(cx, symbol);
        let value = StorageWrite::select_from(cx, &self.storage, address, key, base);
        let used = value.visit_bool(|node| node.kind().get_var() == Some(symbol));
        (value, used.then_some(symbol))
    }

    /// Reads transient storage during compositional summary extraction, returning the overlaid
    /// value and the formal pre-state transient symbol if the read depends on pre-state transient
    /// storage.
    pub(crate) fn summary_tload(
        &mut self,
        cx: &mut SymCx,
        storage_address: Address,
        transient_account: Address,
        key: SymExpr,
    ) -> (SymExpr, Option<Symbol>) {
        // Scope pre-state transient symbols by both the extraction's transient namespace and the
        // concrete storage account so nested multi-contract summaries never conflate distinct
        // contracts' transient slots while preserving per-account storage consistency axioms.
        let mut preimage = Vec::with_capacity(22 + 20 + 20);
        preimage.extend_from_slice(b"foundry:cse_transient:");
        preimage.extend_from_slice(transient_account.as_slice());
        preimage.extend_from_slice(storage_address.as_slice());
        let owner = Address::from_word(keccak256(&preimage));
        let symbol = symbolic_storage_symbol(cx, owner, &key);
        let base = SymExpr::get_var(cx, symbol);
        let value =
            StorageWrite::select_from(cx, &self.transient_storage, storage_address, key, base);
        let used = value.visit_bool(|node| node.kind().get_var() == Some(symbol));
        (value, used.then_some(symbol))
    }

    /// Returns all storage writes recorded in this world in execution order.
    pub(crate) fn storage_writes(&self) -> &[StorageWrite] {
        &self.storage
    }

    /// Returns all transient storage writes recorded in this world in execution order.
    pub(crate) fn transient_writes(&self) -> &[StorageWrite] {
        &self.transient_storage
    }

    /// Caches runtime code for `address` without marking it as newly written code.
    pub(crate) fn insert_code(&mut self, address: Address, code: SymCode) {
        Arc::make_mut(&mut self.state).code_cache.insert(address, code);
    }

    /// Copies cached runtime code entries into `dst`, excluding `exclude`, without marking any
    /// account as having newly written code.
    pub(crate) fn copy_code_cache_into(&self, dst: &mut Self, exclude: Address) {
        let dst_state = Arc::make_mut(&mut dst.state);
        for (&address, code) in &self.code_cache {
            if address != exclude {
                dst_state.code_cache.entry(address).or_insert_with(|| code.clone());
            }
        }
    }

    /// Returns the accounts whose entire storage overlay was havoc'd by inductive loop
    /// verification.
    pub(crate) fn havoced_storage_accounts(&self) -> impl Iterator<Item = Address> + '_ {
        self.havoc_storage_epochs.keys().copied()
    }

    /// Returns whether this world contains state mutations outside a cleanly summarizable
    /// storage/transient-storage footprint.
    pub(crate) fn has_summary_disallowed_mutations(&self) -> bool {
        !self.nonces.is_empty()
            || !self.symbolic_nonces.is_empty()
            || !self.balances.is_empty()
            || !self.created_accounts.is_empty()
            || !self.destroyed_accounts.is_empty()
            || !self.pending_selfdestructs.is_empty()
            || !self.written_code.is_empty()
            || !self.symbolic_address_aliases.is_empty()
            || !self.guarded_symbolic_addresses.is_empty()
            || self.eip2935_history_unknown
    }

    /// Clears transaction-scoped state at a top-level call boundary.
    pub(crate) fn clear_transaction_scoped_state(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
    ) {
        self.start_journal_generation();
        let state = Arc::make_mut(&mut self.state);
        state.apply_pending_selfdestructs(cx, executor);
        self.start_top_level_transaction();
        for snapshot in self.snapshots.values_mut() {
            snapshot.transaction = None;
        }
    }

    /// Starts a transaction that continues none of the state of the one before it.
    fn start_top_level_transaction(&mut self) {
        let state = Arc::make_mut(&mut self.state);
        state.transient_storage.clear();
        state.unknown_transient_storage = false;
        state.current_transaction_created_accounts.clear();
        state.pending_selfdestructs.clear();
        state.loaded_slots.clear();
        self.start_transaction();
    }

    /// Starts the transaction of a call that runs as its own one, with empty transient storage.
    pub(crate) fn start_isolated_transaction(&mut self) {
        self.start_journal_generation();
        self.caller_transaction = Some(self.transaction);
        self.start_transaction();
        if !self.transient_storage.is_empty() {
            Arc::make_mut(&mut self.state).transient_storage.clear();
        }
    }

    /// Returns to `outer`'s transaction, with its transient storage, after a call that ran as its
    /// own one.
    pub(crate) fn end_isolated_transaction(&mut self, outer: &Self) {
        self.start_journal_generation();
        self.transaction = self.caller_transaction.take().unwrap_or(self.transaction);
        if !self.transient_storage.is_empty() || !outer.transient_storage.is_empty() {
            Arc::make_mut(&mut self.state).transient_storage = outer.transient_storage.clone();
        }
    }

    /// Starts a transaction, for which every storage write so far is committed state.
    fn start_transaction(&mut self) {
        let writes = self.storage.iter().chain(&self.drawn_slots).map(|write| write.transaction);
        let loads = self.loaded_slots.iter().filter_map(|(.., transaction)| *transaction);
        self.transaction = writes.chain(loads).fold(self.transaction, u64::max) + 1;
    }

    /// Records that the running transaction creates `address`. Like in Forge, the contract does
    /// not see storage that the account got before this transaction, such as from `vm.store`. The
    /// contract is the account at its address, whatever known account a symbolic one names.
    pub(crate) fn mark_current_transaction_created(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
    ) -> Result<(), SymbolicError> {
        let transaction = self.transaction;
        let values = self.loaded_slot_values(cx, executor, address)?;
        let committed =
            |write: &StorageWrite| write.address == address && write.transaction < transaction;
        let state = Arc::make_mut(&mut self.state);
        let aliases = &state.symbolic_address_aliases;
        state.guarded_symbolic_addresses.retain(|alias, _| aliases.get(alias) != Some(&address));
        state.created_accounts.insert(address);
        if !state.current_transaction_created_accounts.insert(address)
            && state.storage.iter().any(committed)
        {
            // Forge gives the caller's transaction, which created the account before, its slots
            // back after the call.
            return Err(SymbolicError::Unsupported(
                "symbolic isolated call that creates a contract again at an address with storage",
            ));
        }
        state.storage.retain(|write| !committed(write));
        // Forge keeps the slots that this transaction loaded, if only until its call ends.
        // Arbitrary storage that an earlier transaction drew reads zero from now on in that
        // transaction, but its drawn value again in others.
        if self.drawn_slots.iter().any(committed)
            || self.loaded_slot_values(cx, executor, address)? != values
        {
            return Err(SymbolicError::Unsupported(
                "symbolic contract creation at an address whose storage was loaded before",
            ));
        }
        Ok(())
    }

    /// Returns whether `address` was created in the current top-level symbolic transaction.
    pub(crate) fn was_created_in_current_transaction(&self, address: Address) -> bool {
        self.current_transaction_created_accounts.contains(&address)
    }

    pub(crate) fn enable_arbitrary_storage(&mut self, address: Address, overwrite: bool) {
        Arc::make_mut(&mut self.state).arbitrary_storage_accounts.insert(address, overwrite);
    }

    /// Marks `address` as having an arbitrary symbolic pre-state for inductive invariant proving,
    /// while preserving the masked concrete `setUp()` bits in `preserved_slots` (`slot -> (mask,
    /// concrete & mask)`).
    pub(crate) fn enable_inductive_storage(
        &mut self,
        address: Address,
        preserved_slots: HashMap<U256, (U256, U256)>,
    ) {
        Arc::make_mut(&mut self.state).inductive_storage_accounts.insert(address, preserved_slots);
    }

    /// Enables arbitrary symbolic pre-state ETH balances for non-system accounts during an
    /// inductive invariant step.
    pub(crate) fn enable_inductive_balances(&mut self) {
        Arc::make_mut(&mut self.state).inductive_balances = true;
    }

    /// Enables arbitrary symbolic pre-state nonces for non-system accounts during an inductive
    /// invariant step.
    pub(crate) fn enable_inductive_nonces(&mut self) {
        Arc::make_mut(&mut self.state).inductive_nonces = true;
    }

    /// Returns whether arbitrary symbolic pre-state nonces are active.
    pub(crate) fn inductive_nonces(&self) -> bool {
        self.inductive_nonces
    }

    /// Returns whether `address` currently holds a symbolic nonce override.
    pub(crate) fn has_symbolic_nonce(&self, address: Address) -> bool {
        self.symbolic_nonces.contains_key(&address)
    }

    /// Returns a reason string if any un-symbolized or unmodeled world state changed between
    /// `pre` and `self` during an inductive Phase 2 transition.
    pub(crate) fn unmodeled_inductive_state_change(
        &self,
        pre: &Self,
        executor: &ExecutorView<'_>,
    ) -> Option<&'static str> {
        if self.written_code != pre.written_code
            || self.created_accounts != pre.created_accounts
            || self.code_write_history != pre.code_write_history
        {
            return Some("inductive phase 2 handler modified contract code or deployed a contract");
        }
        if self.destroyed_accounts != pre.destroyed_accounts
            || !self.pending_selfdestructs.is_empty()
        {
            return Some("inductive phase 2 handler destroyed an account");
        }
        let pre_writes = pre.storage.len().min(self.storage.len());
        for write in &self.storage[pre_writes..] {
            if !self.inductive_storage_accounts.contains_key(&write.address)
                && !(write.address == CHEATCODE_ADDRESS
                    && write.key.as_const() == Some(GLOBAL_FAIL_SLOT))
            {
                return Some("inductive phase 2 handler wrote storage of an unmodeled account");
            }
        }
        for address in self.havoc_storage_epochs.keys() {
            if !self.inductive_storage_accounts.contains_key(address) {
                return Some("inductive phase 2 handler havoced storage of an unmodeled account");
            }
        }
        if self.arbitrary_storage_accounts != pre.arbitrary_storage_accounts
            || self.arbitrary_storage_test_accounts != pre.arbitrary_storage_test_accounts
            || self.arbitrary_storage_copies != pre.arbitrary_storage_copies
            || self.arbitrary_storage_all != pre.arbitrary_storage_all
        {
            return Some("inductive phase 2 handler modified arbitrary storage configuration");
        }
        for (address, balance) in &self.balances {
            if is_inductive_system_account(*address, executor)
                && pre.balances.get(address) != Some(balance)
            {
                return Some("inductive phase 2 handler modified a system account balance");
            }
        }
        for (address, nonce) in &self.nonces {
            if (!self.inductive_nonces || is_inductive_system_account(*address, executor))
                && pre.nonces.get(address) != Some(nonce)
            {
                return Some("inductive phase 2 handler modified an unmodeled account nonce");
            }
        }
        for (address, nonce) in &self.symbolic_nonces {
            if (!self.inductive_nonces || is_inductive_system_account(*address, executor))
                && pre.symbolic_nonces.get(address) != Some(nonce)
            {
                return Some("inductive phase 2 handler modified an unmodeled account nonce");
            }
        }
        if self.next_snapshot_id != pre.next_snapshot_id
            || self.snapshots.len() != pre.snapshots.len()
        {
            return Some("inductive phase 2 handler modified vm.snapshotState state");
        }
        None
    }

    /// Records the symbolic pre-state block and transaction environment variables installed for an
    /// inductive invariant step so counterexample materialization can replay them concretely.
    pub(crate) fn set_inductive_block_symbols(&mut self, symbols: InductiveBlockSymbols) {
        Arc::make_mut(&mut self.state).inductive_block_symbols = Some(symbols);
    }

    /// Extracts concrete pre-state ETH balance, nonce, and block/transaction environment overrides
    /// for inductive-step replay from `model` and `constraints`.
    pub(crate) fn replay_inductive_prestate(
        &self,
        cx: &SymCx,
        model: &SymbolicModel,
        constraints: &[SymBoolExpr],
    ) -> Result<Option<SymbolicInductivePrestate>, SymbolicError> {
        let mut used_vars = SymbolicVars::default();
        for constraint in constraints {
            constraint.collect_vars(&mut used_vars);
        }

        let mut balances_map = BTreeMap::<Address, U256>::new();
        for (&symbol, &address) in &self.replay_inductive_balances {
            if let Some(&value) = model.get(&symbol) {
                balances_map.insert(address, value);
            } else if used_vars.contains(&symbol) {
                balances_map.insert(address, U256::ZERO);
            }
        }
        for (&symbol, exprs) in &self.replay_symbolic_inductive_balances {
            let value = match model.get(&symbol).copied() {
                Some(v) => v,
                None if used_vars.contains(&symbol) => U256::ZERO,
                None => continue,
            };
            for expr in exprs {
                let mut vars = SymbolicVars::default();
                expr.collect_eval_vars(&mut vars);
                if vars.iter().any(|var| !model.contains_key(var) && !cx.is_replayable_input(*var))
                {
                    continue;
                }
                let addr = word_to_address(expr.eval_model(model)?);
                balances_map.entry(addr).or_insert(value);
            }
        }

        let mut nonces_map = BTreeMap::<Address, u64>::new();
        for (&symbol, &address) in &self.replay_inductive_nonces {
            let raw = match model.get(&symbol).copied() {
                Some(v) => v,
                None if used_vars.contains(&symbol) => U256::ZERO,
                None => continue,
            };
            let nonce = u64::try_from(raw)
                .map_err(|_| SymbolicError::Unsupported("inductive prestate nonce exceeds u64"))?;
            nonces_map.insert(address, nonce);
        }
        for (&symbol, exprs) in &self.replay_symbolic_inductive_nonces {
            let raw = match model.get(&symbol).copied() {
                Some(v) => v,
                None if used_vars.contains(&symbol) => U256::ZERO,
                None => continue,
            };
            let nonce = u64::try_from(raw)
                .map_err(|_| SymbolicError::Unsupported("inductive prestate nonce exceeds u64"))?;
            for expr in exprs {
                let mut vars = SymbolicVars::default();
                expr.collect_eval_vars(&mut vars);
                if vars.iter().any(|var| !model.contains_key(var) && !cx.is_replayable_input(*var))
                {
                    continue;
                }
                let addr = word_to_address(expr.eval_model(model)?);
                nonces_map.entry(addr).or_insert(nonce);
            }
        }

        let mut prestate = SymbolicInductivePrestate {
            balances: balances_map.into_iter().collect(),
            nonces: nonces_map.into_iter().collect(),
            ..SymbolicInductivePrestate::default()
        };

        if let Some(block) = self.inductive_block_symbols {
            let extract_word = |sym: Symbol| -> Option<U256> {
                model.get(&sym).copied().or_else(|| used_vars.contains(&sym).then_some(U256::ZERO))
            };
            prestate.block_timestamp = extract_word(block.timestamp);
            prestate.block_number = extract_word(block.number);
            prestate.block_basefee = extract_word(block.basefee);
            prestate.block_prevrandao = extract_word(block.prevrandao);
            prestate.block_gaslimit = extract_word(block.gaslimit);
            prestate.block_coinbase = extract_word(block.coinbase).map(word_to_address);
            prestate.block_blob_basefee = extract_word(block.blob_basefee);
            prestate.chain_id = extract_word(block.chain_id);
            prestate.gas_price = extract_word(block.gas_price);
        }

        Ok((!prestate.is_empty()).then_some(prestate))
    }

    pub(crate) fn replay_storage_symbols(&self) -> SymbolicVars {
        self.replay_storage_slots
            .keys()
            .chain(self.replay_symbolic_storage_keys.keys())
            .copied()
            .collect()
    }

    /// Returns the storage values of `model` at the slots replay applies. A slot read at a
    /// concrete key takes that read's value. Where symbolic keys resolve to one slot but need
    /// different values, the first value wins, or with `reject_aliases` none does.
    pub(crate) fn replay_storage_assignments(
        &self,
        cx: &SymCx,
        model: &SymbolicModel,
        reject_aliases: bool,
    ) -> Result<Vec<SymbolicStorageAssignment>, SymbolicError> {
        let mut assignments = BTreeMap::<(Address, U256), U256>::new();
        for (symbol, slots) in &self.replay_storage_slots {
            let model_value = model.get(symbol).copied();
            for slot in slots {
                let Some(raw_value) = model_value.or_else(|| {
                    self.inductive_storage_accounts
                        .contains_key(&slot.address)
                        .then_some(U256::ZERO)
                }) else {
                    continue;
                };
                let value = if let Some(&(mask, concrete_masked)) = self
                    .inductive_storage_accounts
                    .get(&slot.address)
                    .and_then(|preserved| preserved.get(&slot.slot))
                {
                    (raw_value & !mask) | concrete_masked
                } else {
                    raw_value
                };
                if *assignments.entry((slot.address, slot.slot)).or_insert(value) != value {
                    return Err(SymbolicError::Solver(
                        "conflicting symbolic storage replay assignments".to_string(),
                    ));
                }
            }
        }
        // Each key expression reads its own symbol, so keys that resolve to one slot can disagree.
        let mut symbolic = BTreeMap::<(Address, U256), Option<U256>>::new();
        for (symbol, reads) in &self.replay_symbolic_storage_keys {
            let model_value = model.get(symbol).copied();
            for (address, key) in reads {
                let Some(raw_value) = model_value.or_else(|| {
                    self.inductive_storage_accounts.contains_key(address).then_some(U256::ZERO)
                }) else {
                    continue;
                };
                // Calldata materialization sets unassigned input words to zero. Use the same
                // defaults here, while keeping reads that depend on unknown internal values out.
                let mut vars = SymbolicVars::default();
                key.collect_eval_vars(&mut vars);
                if vars.iter().any(|var| !model.contains_key(var) && !cx.is_replayable_input(*var))
                {
                    continue;
                }
                let slot = key.eval_model(model)?;
                let value = if let Some(&(mask, concrete_masked)) = self
                    .inductive_storage_accounts
                    .get(address)
                    .and_then(|preserved| preserved.get(&slot))
                {
                    (raw_value & !mask) | concrete_masked
                } else {
                    raw_value
                };
                let entry = symbolic.entry((*address, slot)).or_insert(Some(value));
                if reject_aliases && *entry != Some(value) {
                    *entry = None;
                }
            }
        }
        for (slot, value) in symbolic {
            if let Some(value) = value {
                assignments.entry(slot).or_insert(value);
            }
        }
        Ok(assignments
            .into_iter()
            .map(|((address, slot), value)| SymbolicStorageAssignment {
                address,
                slot,
                value,
                marked_in_test: self.arbitrary_storage_test_accounts.contains(&address),
            })
            .collect())
    }

    pub(crate) fn resolve_address(&self, expr: &SymExpr) -> Option<Address> {
        expr.as_const().map(word_to_address).or_else(|| {
            self.alias_entry(expr)
                .filter(|(alias, _)| !self.guarded_symbolic_addresses.contains_key(*alias))
                .map(|(_, address)| address)
        })
    }

    /// Returns the canonical aliased word for `expr` when path constraints equated it with an
    /// existing alias, or `expr` itself otherwise.
    pub(crate) fn canonical_alias_word(&self, expr: &SymExpr) -> SymExpr {
        if let Some(canonical) = self.symbolic_address_equivalences.get(expr) {
            return canonical.clone();
        }
        if let Some((_, canonical)) = self
            .symbolic_address_equivalences
            .iter()
            .find(|(secondary, _)| expr.symbolic_address_equivalent(secondary))
        {
            return canonical.clone();
        }
        expr.clone()
    }

    pub(crate) fn record_symbolic_address_equivalence(
        &mut self,
        secondary: SymExpr,
        canonical: SymExpr,
    ) {
        let canonical = self.canonical_alias_word(&canonical);
        if secondary.symbolic_address_equivalent(&canonical) {
            return;
        }
        let state = Arc::make_mut(&mut self.state);
        for target in state.symbolic_address_equivalences.values_mut() {
            if target.symbolic_address_equivalent(&secondary) {
                *target = canonical.clone();
            }
        }
        state.symbolic_address_equivalences.insert(secondary, canonical);
    }

    pub(crate) fn has_symbolic_address_aliases(&self) -> bool {
        !self.symbolic_address_aliases.is_empty()
    }

    pub(crate) fn symbolic_address_equivalences_snapshot(&self) -> Vec<(SymExpr, SymExpr)> {
        self.symbolic_address_equivalences
            .iter()
            .map(|(secondary, canonical)| (secondary.clone(), canonical.clone()))
            .collect()
    }

    pub(crate) fn symbolic_address_secondaries(&self, alias: &SymExpr) -> Vec<SymExpr> {
        let mut secondaries = self
            .symbolic_address_equivalences
            .iter()
            .filter(|(_, canonical)| canonical.symbolic_address_equivalent(alias))
            .map(|(secondary, _)| secondary.clone())
            .collect::<Vec<_>>();
        secondaries.sort_by_key(|secondary| secondary.representative_symbolic_address());
        secondaries
    }

    /// Returns the word that the path equates with the aliased `word` and whose hash gives the
    /// address, as for a contract created at an address already in use, or else `word` itself.
    fn hashed_alias_word(&self, word: SymExpr) -> SymExpr {
        if word.address_keccak().is_some() {
            return word;
        }
        let mut secondaries = self.symbolic_address_secondaries(&word).into_iter();
        secondaries.find(|secondary| secondary.address_keccak().is_some()).unwrap_or(word)
    }

    /// Returns [`Self::hashed_alias_word`] of every aliased address word.
    fn hashed_aliases(&self) -> Vec<SymExpr> {
        let aliases = self.symbolic_address_aliases().into_iter();
        aliases.map(|(word, _)| self.hashed_alias_word(word)).collect()
    }

    pub(crate) fn non_created_symbolic_address_aliases(&self) -> Vec<(SymExpr, Address)> {
        let mut aliases = self.symbolic_address_aliases();
        aliases.retain(|(_, rep)| !self.created_accounts.contains(rep));
        aliases
    }

    /// Returns the alias of a symbolic address word: its own or one of an equivalent word.
    fn alias_entry(&self, expr: &SymExpr) -> Option<(&SymExpr, Address)> {
        let lookup = self.canonical_alias_word(expr);
        self.symbolic_address_aliases
            .get_key_value(&lookup)
            .map(|(alias, address)| (alias, *address))
            .or_else(|| {
                self.symbolic_address_aliases
                    .iter()
                    .find(|(alias, _)| lookup.symbolic_address_equivalent(alias))
                    .map(|(alias, address)| (alias, *address))
            })
    }

    fn insert_symbolic_address_slot(&mut self, expr: SymExpr) -> Address {
        if let Some(address) = expr.as_const().map(word_to_address) {
            return address;
        }
        if let Some((_, address)) = self.alias_entry(&expr) {
            return address;
        }
        let address = expr.representative_symbolic_address();
        Arc::make_mut(&mut self.state).symbolic_address_aliases.insert(expr, address);
        address
    }

    /// Marks the aliased word `expr` as written under guards, so it may still denote any of
    /// `candidates`. A new candidate received every write through the word only if nothing was
    /// written yet. A guarded `write` reaches only `candidates`, so the accounts guarded before
    /// that it skips miss it. A contract that the run created at the address is the account there,
    /// whatever account the word names.
    pub(crate) fn guard_symbolic_address(
        &mut self,
        expr: &SymExpr,
        candidates: &[Address],
        write: bool,
    ) {
        let Some((alias, representative)) = self.alias_entry(expr) else { return };
        if self.created_accounts.contains(&representative) {
            return;
        }
        let alias = alias.clone();
        let holds_state = self.representative_holds_state(representative);
        let state = Arc::make_mut(&mut self.state);
        let guarded = state.guarded_symbolic_addresses.entry(alias).or_default();
        if write {
            for (address, complete) in guarded.iter_mut() {
                *complete &= candidates.contains(address);
            }
        }
        for candidate in candidates {
            guarded.entry(*candidate).or_insert(!holds_state);
        }
    }

    /// Returns whether the address word `expr` has an alias whose representative account holds
    /// state the world wrote, such as a balance, nonce, code, or storage.
    pub(crate) fn alias_holds_state(&self, expr: &SymExpr) -> bool {
        self.alias_entry(expr)
            .is_some_and(|(_, representative)| self.representative_holds_state(representative))
    }

    /// Returns the aliased address words whose representative account holds state and is not
    /// guarded against `address`, so the state may belong to `address`.
    pub(crate) fn stateful_aliases_unguarded_against(
        &self,
        address: Address,
    ) -> impl Iterator<Item = &SymExpr> {
        self.symbolic_address_aliases
            .iter()
            .filter(move |(alias, representative)| {
                self.representative_holds_state(**representative)
                    && self
                        .guarded_symbolic_addresses
                        .get(*alias)
                        .is_none_or(|guarded| !guarded.contains_key(&address))
            })
            .map(|(alias, _)| alias)
    }

    /// Returns whether the address word `expr` has an alias, guarded or not.
    pub(crate) fn has_alias(&self, expr: &SymExpr) -> bool {
        self.alias_entry(expr).is_some()
    }

    /// Records a free symbolic caller or origin word that an applied prank kept unaliased.
    pub(crate) fn record_pranked_address(&mut self, expr: SymExpr) {
        if expr.as_const().is_none() && !self.is_pranked_address(&expr) {
            Arc::make_mut(&mut self.state).pranked_symbolic_addresses.insert(expr);
        }
    }

    /// Returns whether an applied prank introduced `expr` as a symbolic caller or origin.
    pub(crate) fn is_pranked_address(&self, expr: &SymExpr) -> bool {
        self.pranked_symbolic_addresses.contains(expr)
            || self
                .pranked_symbolic_addresses
                .iter()
                .any(|pranked| expr.symbolic_address_equivalent(pranked))
    }

    /// Records an `(address_word, extcodesize_word)` observation on this path.
    pub(crate) fn record_observed_extcodesize(&mut self, addr: SymExpr, size: SymExpr) {
        if addr.as_const().is_none() {
            let entries = &mut Arc::make_mut(&mut self.state).observed_extcodesizes;
            if let Some(entry) =
                entries.iter_mut().find(|(existing, _)| existing.symbolic_address_equivalent(&addr))
            {
                entry.1 = size;
            } else {
                entries.push((addr, size));
            }
        }
    }

    /// Returns the most recent `EXTCODESIZE` expression observed for `expr` on this path, if any.
    pub(crate) fn observed_extcodesize(&self, expr: &SymExpr) -> Option<SymExpr> {
        self.observed_extcodesizes
            .iter()
            .find(|(existing, _)| existing == expr || expr.symbolic_address_equivalent(existing))
            .map(|(_, size)| size.clone())
    }

    pub(crate) fn has_pranked_addresses(&self) -> bool {
        !self.pranked_symbolic_addresses.is_empty()
    }

    /// Returns the unsplit pranked caller and origin words that `expr` mentions, sorted by their
    /// representative account for deterministic branching.
    pub(crate) fn pranked_words_in(&self, expr: &SymExpr) -> Vec<SymExpr> {
        if !self.has_pranked_addresses() {
            return Vec::new();
        }
        let mut vars = SymbolicVars::default();
        expr.collect_eval_vars(&mut vars);
        if vars.is_empty() {
            return Vec::new();
        }
        let mut words = self
            .pranked_symbolic_addresses
            .iter()
            .filter(|word| {
                let mut word_vars = SymbolicVars::default();
                word.collect_eval_vars(&mut word_vars);
                word_vars.iter().any(|var| vars.contains(var))
            })
            .cloned()
            .collect::<Vec<_>>();
        words.sort_by_key(|word| word.representative_symbolic_address());
        words
    }

    /// Returns whether the address word `expr` has an alias whose representative account has
    /// code, such as a contract created at a symbolic address.
    pub(crate) fn alias_has_code(&self, expr: &SymExpr) -> bool {
        self.alias_entry(expr)
            .is_some_and(|(_, representative)| self.written_code.contains(&representative))
    }

    /// Returns the account of the contract that the run created at the address word `expr`, as with
    /// a symbolic CREATE2 salt.
    pub(crate) fn created_alias(&self, expr: &SymExpr) -> Option<Address> {
        self.alias_entry(expr)
            .map(|(_, representative)| representative)
            .filter(|representative| self.created_accounts.contains(representative))
    }

    pub(crate) fn representative_holds_state(&self, representative: Address) -> bool {
        self.balances.contains_key(&representative)
            || self.nonces.contains_key(&representative)
            || self.symbolic_nonces.contains_key(&representative)
            || self.written_code.contains(&representative)
            || self.storage.iter().any(|write| write.address == representative)
            || self.arbitrary_storage_accounts.contains_key(&representative)
            || self.inductive_storage_accounts.contains_key(&representative)
    }

    pub(crate) fn record_state_read(&mut self, address: Address) {
        self.check_legacy_failed_account(address);
        if !self.state_reads.contains(&address) {
            Arc::make_mut(&mut self.state).state_reads.insert(address);
        }
    }

    pub(crate) fn has_written_code(&self, address: Address) -> bool {
        self.written_code.contains(&address)
    }

    /// Returns whether `address` holds state that guarded writes, which set balances and storage,
    /// do not make, such as a nonce or code.
    pub(crate) fn holds_unguarded_state(&self, address: Address) -> bool {
        self.nonces.contains_key(&address)
            || self.symbolic_nonces.contains_key(&address)
            || self.written_code.contains(&address)
            || self.arbitrary_storage_accounts.contains_key(&address)
            || self.inductive_storage_accounts.contains_key(&address)
    }

    /// Returns whether the only state that `address` holds is a balance, a nonce, or both.
    pub(crate) fn holds_only_balance_or_nonce(&self, address: Address) -> bool {
        // An inductive pre-state holds any nonce, which a written one does not add to.
        (self.has_balance(address) || self.has_nonce(address))
            && !(self.inductive_nonces && self.has_nonce(address))
            && !self.has_symbolic_nonce(address)
            && !self.written_code.contains(&address)
            && !self.arbitrary_storage_accounts.contains_key(&address)
            && !self.inductive_storage_accounts.contains_key(&address)
            && !self.storage.iter().any(|write| write.address == address)
    }

    /// Returns whether the run gave `address` a balance of its own.
    pub(crate) fn has_balance(&self, address: Address) -> bool {
        self.balances.contains_key(&address)
    }

    /// Returns whether the run gave `address` a nonce of its own.
    pub(crate) fn has_nonce(&self, address: Address) -> bool {
        self.nonces.contains_key(&address)
    }

    /// Returns whether the run wrote a `part` of the state of `representative`, the account of a
    /// symbolic address, that does not show on `account` where `named` holds, which is where the
    /// address names it.
    fn has_unshown_part(
        &self,
        representative: Address,
        account: Address,
        named: &SymBoolExpr,
        part: AccountPart,
    ) -> bool {
        match part {
            AccountPart::Code => self.has_written_code(representative),
            AccountPart::Nonce => {
                self.has_nonce(representative) || self.has_symbolic_nonce(representative)
            }
            AccountPart::Storage => {
                // Each `vm.store` through the address also writes the accounts known then, where
                // the address names them.
                let writes = |address, guard: Option<&SymBoolExpr>| {
                    self.storage
                        .iter()
                        .filter(|write| write.address == address && write.guard.as_ref() == guard)
                        .count()
                };
                self.arbitrary_storage_accounts.contains_key(&representative)
                    || self.inductive_storage_accounts.contains_key(&representative)
                    || self.havoc_storage_epochs.contains_key(&representative)
                    || writes(representative, None) != writes(account, Some(named))
            }
        }
    }

    /// Returns whether the account at `address`, which stands for no symbolic address, may have a
    /// `part` of its state itself.
    fn may_have_own_part(
        &self,
        executor: &ExecutorView<'_>,
        address: Address,
        part: AccountPart,
    ) -> bool {
        // An account that fails to load may have anything.
        let loaded = |has_part: fn(&AccountInfo) -> bool| {
            executor
                .backend
                .basic(address)
                .map_or(true, |account| account.is_some_and(|account| has_part(&account)))
        };
        match part {
            AccountPart::Nonce => {
                let nonce = self.nonces.get(&address);
                nonce.map_or_else(|| loaded(|info| info.nonce != 0), |nonce| *nonce != 0)
            }
            AccountPart::Code => self.code_cache.get(&address).map_or_else(
                || loaded(|info| info.code.as_ref().is_some_and(|code| !code.is_empty())),
                |code| !code.is_empty(),
            ),
            AccountPart::Storage => {
                self.may_have_own_part(executor, address, AccountPart::Code)
                    || self.holds_storage(address)
            }
        }
    }

    /// Returns whether all that `representative` holds is arbitrary storage and the run did not use
    /// the storage of `account` yet, so this one may as well become arbitrary only now.
    fn arbitrary_storage_can_move(
        &self,
        cx: &SymCx,
        representative: Address,
        account: Address,
    ) -> bool {
        self.arbitrary_storage_accounts.contains_key(&representative)
            && !self.has_balance(representative)
            && !self.has_nonce(representative)
            && !self.has_written_code(representative)
            && !self.storage.iter().any(|write| [representative, account].contains(&write.address))
            && !self.state_reads.contains(&account)
            && !cx.has_storage_reads_of(account)
    }

    /// Returns whether the run wrote storage of `address` or made it arbitrary.
    fn holds_storage(&self, address: Address) -> bool {
        self.arbitrary_storage_accounts.contains_key(&address)
            || self.arbitrary_storage_copies.contains_key(&address)
            || self.storage.iter().any(|write| write.address == address)
    }

    /// Returns every aliased address word with its representative account, sorted by it for
    /// deterministic branching.
    pub(crate) fn symbolic_address_aliases(&self) -> Vec<(SymExpr, Address)> {
        let mut aliases = self
            .symbolic_address_aliases
            .iter()
            .map(|(word, address)| (word.clone(), *address))
            .collect::<Vec<_>>();
        aliases.sort_by_key(|(_, address)| *address);
        aliases
    }

    /// Returns each other account the run created or gave code, a nonce, or a balance, or a
    /// CREATE2 in setup created, other than `address`, with the condition under which the address
    /// word `expr`, the low 160 bits of a Keccak hash or a constant, names it: one at the low 160
    /// bits of a hash, or one at a concrete address whose hash preimage the run recorded. The
    /// `creator` of a CREATE, whose own address `expr` hashes, is assumed to be at another one.
    pub(crate) fn hashed_address_collisions(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        expr: &SymExpr,
        address: Address,
        creator: Option<Address>,
    ) -> Result<Vec<(SymBoolExpr, Address)>, SymbolicError> {
        // Accounts the test gave code, a nonce, or a balance, as with `vm.etch`, are taken too.
        // So are ones with storage that this transaction loaded, which a contract created there
        // keeps.
        let loaded = self.loaded_slots.iter().filter(|(.., by)| *by >= Some(self.transaction));
        let mut candidates = self
            .created_accounts
            .iter()
            .chain(&self.written_code)
            .chain(self.nonces.keys())
            .chain(self.balances.keys())
            .chain(loaded.map(|(address, ..)| address))
            .copied()
            .collect::<Vec<_>>();
        // Only a symbolic address may equal a concrete address setup created.
        if expr.as_const().is_none() {
            candidates
                .extend(executor.setup_create2_deployments().iter().map(|(address, ..)| *address));
        }
        candidates.sort();
        candidates.dedup();
        // An address word that hashes no preimage, as for a CREATE2 with a symbolic init code
        // size, may name any address, so a collision with it can be neither ruled out nor built.
        let opaque = |word: &SymExpr| word.address_keccak().is_none() && word.as_const().is_none();
        const UNHASHED_COLLISION: SymbolicError = SymbolicError::Unsupported(
            "created address that may equal an account's address without a hashed preimage",
        );
        let mut conditions = Vec::new();
        let used = self.non_created_symbolic_address_aliases();
        candidates
            .retain(|account| !used.iter().any(|(_, representative)| representative == account));
        for account in candidates {
            let funded = self
                .balances
                .get(&account)
                .is_some_and(|balance| balance.as_const() != Some(U256::ZERO));
            if account == address
                || Some(account) == creator
                || !(funded
                    || self.has_code_or_nonce(cx, executor, account)?
                    || self
                        .loaded_slot_values(cx, executor, account)?
                        .iter()
                        .any(|value| value.as_const() != Some(U256::ZERO)))
            {
                continue;
            }
            let word =
                self.symbolic_word_for_address(account).map(|word| self.hashed_alias_word(word));
            // An account that was empty before the run and that the run did not create got its
            // state at an address the test chose, which may be the very address a hash names
            // without the run recording its preimage.
            // Asked only when needed, since it may load the account from the backend.
            let unaliased = word.is_none();
            let chosen = || -> Result<bool, SymbolicError> {
                Ok(unaliased
                    && !self.created_accounts.contains(&account)
                    && executor.backend.basic(account)?.is_none_or(|info| info.is_empty()))
            };
            let other = if opaque(expr) {
                Some(word.as_ref().map_or(Some(address_word(account)), SymExpr::as_const))
            } else if word.as_ref().is_some_and(opaque) {
                // The creation forked on whether the word of an account that the run did not
                // create names a concrete address.
                if expr.as_const().is_some() && !self.created_accounts.contains(&account) {
                    continue;
                }
                Some(expr.as_const())
            } else {
                None
            };
            if let Some(other) = other {
                // A constant of unknown origin, such as a CREATE address, stays apart from a
                // hashed address, as below.
                if other.is_some_and(|value| cx.concrete_keccak_with_address(value).is_none())
                    && !chosen()?
                {
                    continue;
                }
                return Err(UNHASHED_COLLISION);
            }
            let word = match word {
                Some(word) => word,
                // Two constants are equal only as the same account, which is not a candidate.
                None if expr.as_const().is_some() => continue,
                None => SymExpr::constant(cx, address_word(account)),
            };
            let condition = SymBoolExpr::eq(cx, expr.clone(), word.clone());
            // Only the original address equality means the preimage was unavailable. Comparing
            // known preimages can itself yield a hash comparison inside a constructor argument.
            let unresolved = matches!(
                condition.kind(),
                SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right)
                    if (left == expr && right == &word) || (left == &word && right == expr)
            );
            if unresolved && chosen()? {
                return Err(UNHASHED_COLLISION);
            }
            if !unresolved && condition.as_const() != Some(false) {
                conditions.push((condition, account));
            }
        }
        Ok(conditions)
    }

    /// Returns whether the guarded cheatcode writes through the aliased word `expr` wrote
    /// `address` from the first write on.
    pub(crate) fn is_guarded_against(&self, expr: &SymExpr, address: Address) -> bool {
        self.guarded_symbolic_addresses
            .get(expr)
            .is_some_and(|guarded| guarded.get(&address) == Some(&true))
    }

    /// Returns whether a guarded cheatcode write through the aliased word `expr` reached
    /// `address`.
    pub(crate) fn is_guarded_at_all(&self, expr: &SymExpr, address: Address) -> bool {
        self.guarded_symbolic_addresses
            .get(expr)
            .is_some_and(|guarded| guarded.contains_key(&address))
    }

    /// Returns whether the run knows `address`, wrote state to it, or read state of it that the
    /// state written on `representative` would change. A backend read that found no code there
    /// only saw its code, so it conflicts only with code written on `representative`.
    pub(crate) fn knows_account(
        &self,
        executor: &ExecutorView<'_>,
        address: Address,
        representative: Address,
    ) -> bool {
        if self.representative_holds_state(address) || self.state_reads.contains(&address) {
            return true;
        }
        if self.code_cache.get(&address).is_some_and(|code| code.is_empty())
            && !self.existing_accounts.contains(&address)
            && (!executor.account_addresses.contains(&address)
                || self.ignores_backend_cheatcode_account(executor, address))
            && (self.symbolic_accounts || address != CHEATCODE_ADDRESS)
        {
            return self.code_write_history.contains(&representative);
        }
        self.concrete_alias_candidates(executor).contains(&address)
    }

    /// Ends the alias of the word `expr`, which the path fixed to an account: the state written
    /// on its `representative` account moves onto `to`, or is dropped without it.
    pub(crate) fn settle_symbolic_address(
        &mut self,
        expr: &SymExpr,
        representative: Address,
        to: Option<Address>,
    ) {
        let state = Arc::make_mut(&mut self.state);
        state.symbolic_address_aliases.remove(expr);
        state
            .pranked_symbolic_addresses
            .retain(|pranked| pranked != expr && !expr.symbolic_address_equivalent(pranked));
        state.guarded_symbolic_addresses.remove(expr);
        state
            .symbolic_address_equivalences
            .retain(|_, canonical| !canonical.symbolic_address_equivalent(expr));
        if !state.written_code.contains(&representative) {
            // A backend read of the representative account caches its empty code.
            state.code_cache.remove(&representative);
        }
        move_account_entry(&mut state.balances, representative, to);
        move_account_entry(&mut state.code_cache, representative, to);
        move_account_entry(&mut state.nonces, representative, to);
        move_account_entry(&mut state.symbolic_nonces, representative, to);
        move_account_entry(&mut state.arbitrary_storage_accounts, representative, to);
        move_account_member(&mut state.arbitrary_storage_test_accounts, representative, to);
        move_account_member(&mut state.symbolic_base_read_accounts, representative, to);
        move_account_member(&mut state.reverted_arbitrary_storage, representative, to);
        move_account_entry(&mut state.arbitrary_storage_copies, representative, to);
        move_account_entry(&mut state.inductive_storage_accounts, representative, to);
        move_account_entry(&mut state.havoc_storage_epochs, representative, to);
        for source in state.arbitrary_storage_copies.values_mut() {
            if *source == representative
                && let Some(to) = to
            {
                *source = to;
            }
        }
        for set in [
            &mut state.dealt_accounts,
            &mut state.created_accounts,
            &mut state.current_transaction_created_accounts,
            &mut state.written_code,
            &mut state.existing_accounts,
            &mut state.destroyed_accounts,
            &mut state.pending_selfdestructs,
            &mut state.inductive_balance_accounts,
            &mut state.inductive_nonce_accounts,
        ] {
            move_account_member(set, representative, to);
        }
        for writes in [&mut state.storage, &mut state.transient_storage, &mut state.drawn_slots] {
            match to {
                Some(to) => writes
                    .iter_mut()
                    .filter(|write| write.address == representative)
                    .for_each(|write| write.address = to),
                None => writes.retain(|write| write.address != representative),
            }
        }
        for (address, ..) in &mut state.loaded_slots {
            if *address == representative {
                *address = to.unwrap_or(representative);
            }
        }
        state.symbolic_key_base_reads = std::mem::take(&mut state.symbolic_key_base_reads)
            .into_iter()
            .filter_map(|((address, key), value)| match (address == representative, to) {
                (false, _) => Some(((address, key), value)),
                (true, Some(to)) => Some(((to, key), value)),
                (true, None) => None,
            })
            .collect();
        for marks in
            [&mut state.explicit_slots, &mut state.untracked_slots, &mut state.cached_slots]
        {
            for mut mark in std::mem::take(marks) {
                if mark.address == representative {
                    let Some(to) = to else { continue };
                    mark.address = to;
                }
                StorageMark::insert(marks, mark);
            }
        }
        let moved_slots = state
            .concrete_slot_symbols
            .keys()
            .filter(|(address, _)| *address == representative)
            .copied()
            .collect::<Vec<_>>();
        for (address, slot) in moved_slots {
            let symbol = state.concrete_slot_symbols.remove(&(address, slot));
            if let (Some(to), Some(symbol)) = (to, symbol) {
                state.concrete_slot_symbols.entry((to, slot)).or_insert(symbol);
            }
        }
        if let Some(to) = to {
            for slot in state.replay_storage_slots.values_mut().flatten() {
                if slot.address == representative {
                    slot.address = to;
                }
            }
            for (address, _) in state.replay_symbolic_storage_keys.values_mut().flatten() {
                if *address == representative {
                    *address = to;
                }
            }
        }
    }

    /// Returns whether a guarded cheatcode write went through any address word.
    pub(crate) fn has_guarded_addresses(&self) -> bool {
        !self.guarded_symbolic_addresses.is_empty()
    }

    /// Returns the guarded words whose variables `expr` mentions, such as the word itself or a
    /// value cast from it, each with the concrete accounts it may still denote, in the order of
    /// their representative accounts.
    pub(crate) fn guarded_words_in(&self, expr: &SymExpr) -> Vec<(SymExpr, Vec<Address>)> {
        if !self.has_guarded_addresses() {
            return Vec::new();
        }
        let mut vars = SymbolicVars::default();
        expr.collect_eval_vars(&mut vars);
        if vars.is_empty() {
            return Vec::new();
        }
        let mut words = self
            .guarded_symbolic_addresses
            .iter()
            .filter(|(word, _)| {
                let mut word_vars = SymbolicVars::default();
                word.collect_eval_vars(&mut word_vars);
                for (secondary, canonical) in &self.symbolic_address_equivalences {
                    if canonical.symbolic_address_equivalent(word) {
                        secondary.collect_eval_vars(&mut word_vars);
                    }
                }
                word_vars.iter().any(|var| vars.contains(var))
            })
            .map(|(word, candidates)| {
                let representative = self.symbolic_address_aliases.get(word).copied();
                (representative, word.clone(), candidates.keys().copied().collect())
            })
            .collect::<Vec<_>>();
        words.sort_by_key(|(representative, ..)| *representative);
        words.into_iter().map(|(_, word, candidates)| (word, candidates)).collect()
    }

    /// Records that the path rules out `excluded` for a guarded word; once it rules out every
    /// account, the word resolves to its representative account again.
    pub(crate) fn exclude_guarded_candidates(&mut self, expr: &SymExpr, excluded: &[Address]) {
        let Some((alias, _)) = self.alias_entry(expr) else { return };
        let alias = alias.clone();
        let state = Arc::make_mut(&mut self.state);
        let Some(guarded) = state.guarded_symbolic_addresses.get_mut(&alias) else { return };
        guarded.retain(|address, _| !excluded.contains(address));
        if guarded.is_empty() {
            state.guarded_symbolic_addresses.remove(&alias);
        }
    }

    /// Returns the address word that `address` is the placeholder account of, as for a contract
    /// created at a symbolic address.
    pub(crate) fn placeholder_word(&self, address: Address) -> Option<SymExpr> {
        self.symbolic_address_aliases.iter().find_map(|(word, slot)| {
            (*slot == address && word.representative_symbolic_address() == address)
                .then(|| word.clone())
        })
    }

    /// Returns whether `address` is a symbolic-address placeholder account whose code is not
    /// known (neither created via `CREATE`/`CREATE2`/`vm.deployCode`, explicitly given code via
    /// `vm.etch` or delegation, nor destroyed in this run).
    pub(crate) fn is_unknown_code_placeholder(&self, address: Address) -> bool {
        self.placeholder_word(address).is_some()
            && !self.written_code.contains(&address)
            && !self.created_accounts.contains(&address)
            && !self.destroyed_accounts.contains(&address)
    }

    /// Returns every address word aliased to the account at `address`.
    pub(crate) fn words_aliased_to(&self, address: Address) -> Vec<SymExpr> {
        self.symbolic_address_aliases
            .iter()
            .filter(|(_, slot)| **slot == address)
            .map(|(word, _)| word.clone())
            .collect()
    }

    /// Returns the address word the account at `address` stands for. The word of a CREATE2 that
    /// collided with an account names it too, but the account stands for its own word.
    pub(crate) fn symbolic_word_for_address(&self, address: Address) -> Option<SymExpr> {
        self.symbolic_address_aliases.iter().find_map(|(word, slot)| {
            (*slot == address
                && (word.address_keccak().is_none()
                    || word.representative_symbolic_address() == address))
                .then(|| word.clone())
        })
    }

    /// Returns the word of `address`: the symbolic one it stands for, or its own.
    pub(crate) fn word_for_address(&self, cx: &mut SymCx, address: Address) -> SymExpr {
        self.symbolic_word_for_address(address)
            .unwrap_or_else(|| SymExpr::constant(cx, address_word(address)))
    }

    /// Returns the condition under which `expr` denotes the account at `address`. A
    /// representative account stands for its symbolic address expression, not for its
    /// placeholder address, and for a guarded word only where that word names none of the
    /// concrete accounts it was written under guards for. Where a contract that the run created at
    /// a symbolic address is at a concrete one, the contract is the account there.
    pub(crate) fn symbolic_address_condition(
        &self,
        cx: &mut SymCx,
        expr: &SymExpr,
        address: Address,
    ) -> SymBoolExpr {
        let expr = expr.clone().address_operand(cx);
        let Some(word) = self.symbolic_word_for_address(address) else {
            let candidate = SymExpr::constant(cx, address_word(address));
            let named = SymBoolExpr::eq(cx, expr, candidate);
            if named.as_const() == Some(false) {
                return named;
            }
            let mut conditions = vec![named];
            for (created, _) in self.contracts_created_at(cx, address) {
                conditions.push(created.not(cx));
            }
            return SymBoolExpr::and(cx, conditions);
        };
        let word_address = word.clone().address_operand(cx);
        let mut conditions = vec![SymBoolExpr::eq(cx, expr, word_address.clone())];
        if let Some(guarded) = self.guarded_symbolic_addresses.get(&word) {
            for candidate in guarded.keys() {
                let eq = SymBoolExpr::eq_word_const(cx, &word_address, address_word(*candidate));
                conditions.push(eq.not(cx));
            }
        }
        SymBoolExpr::and(cx, conditions)
    }

    /// Returns the words of the symbolic addresses at which the run created a contract that may be
    /// at the concrete `address`, each after the condition under which it is, see
    /// [`SymCx::may_be_created_address`].
    fn contracts_created_at(
        &self,
        cx: &mut SymCx,
        address: Address,
    ) -> Vec<(SymBoolExpr, SymExpr)> {
        if self.symbolic_address_aliases.is_empty() {
            return Vec::new();
        }
        let address = address_word(address);
        let mut aliases = self.symbolic_address_aliases();
        aliases.retain(|(_, representative)| self.created_accounts.contains(representative));
        aliases
            .into_iter()
            .filter_map(|(word, _)| {
                let created = self.hashed_alias_word(word.clone()).address_operand(cx);
                let named = |cx: &mut SymCx| SymBoolExpr::eq_word_const(cx, &created, address);
                let may_be = named(cx)
                    .as_const()
                    .unwrap_or_else(|| cx.may_be_created_address(&created, address));
                // The run may only know the hash behind `address` now.
                may_be.then(|| (named(cx), word))
            })
            .collect()
    }

    /// Returns the condition under which two accounts are the same one, as a symbolic address at
    /// which the run created no contract may name an account the run did not know when it last
    /// forked the address.
    fn same_free_account(&self, cx: &mut SymCx, left: Address, right: Address) -> SymBoolExpr {
        let words = [left, right].map(|address| {
            self.symbolic_word_for_address(address)
                .filter(|_| !self.created_accounts.contains(&address))
        });
        if left == right || words.iter().all(Option::is_none) {
            return SymBoolExpr::constant(cx, false);
        }
        let [left, right] =
            [left, right].map(|address| self.word_for_address(cx, address).address_operand(cx));
        SymBoolExpr::eq(cx, left, right)
    }

    /// Returns the condition under which the callee `word` of a mock or an expected call names the
    /// account at `address`.
    fn callee_condition(&self, cx: &mut SymCx, word: &SymExpr, address: Address) -> SymBoolExpr {
        if self.symbolic_word_for_address(address).is_none() {
            return word.address_match_condition(cx, address);
        }
        self.symbolic_address_condition(cx, word, address)
    }

    /// Returns whether the account at `address` stands for a symbolic address at which the run
    /// created no contract.
    pub(crate) fn stands_for_free_address(&self, address: Address) -> bool {
        self.symbolic_word_for_address(address).is_some()
            && !self.created_accounts.contains(&address)
    }

    pub(crate) fn snapshot_state(&mut self, block: &SymbolicBlock, gas_price: &SymExpr) -> U256 {
        let id = U256::from(self.next_snapshot_id);
        self.next_snapshot_id = self.next_snapshot_id.saturating_add(1);
        let snapshot = SymbolicSnapshot {
            state: Arc::clone(&self.state),
            transaction: Some(self.transaction),
            block: block.clone(),
            gas_price: gas_price.clone(),
        };
        self.snapshots.insert(id, snapshot);
        id
    }

    /// Restores the world state of snapshot `id` and returns its block environment and gas price.
    pub(crate) fn restore_snapshot(&mut self, id: U256) -> Option<(SymbolicBlock, SymExpr)> {
        let snapshot = self.snapshots.get(&id)?;
        let transaction = snapshot.transaction;
        let used = self.hashed_aliases();
        let current = std::mem::replace(&mut self.state, Arc::clone(&snapshot.state));
        let restored = (snapshot.block.clone(), snapshot.gas_price.clone());
        self.caller_transaction = None;
        match transaction {
            Some(transaction) => self.transaction = transaction,
            // Forge accepts the changes of a transaction that has ended since.
            None => self.start_top_level_transaction(),
        }
        // Reverting state does not undo what the run observed.
        self.keep_concrete_slot_symbols_from(&current);
        for (word, account) in &current.symbolic_code_accounts {
            self.record_symbolic_code_account(word.clone(), *account);
        }
        for (word, balance) in &current.initial_balances {
            self.record_initial_balance(word, balance);
        }
        let state = Arc::make_mut(&mut self.state);
        state.symbolic_codehash_accounts.extend(&current.symbolic_codehash_accounts);
        state.state_reads.extend(&current.state_reads);
        state.hashed_placeholders.extend(current.hashed_placeholders.iter().cloned());
        state.hashed_placeholders.extend(used);
        state.code_write_history.extend(&current.code_write_history);
        state.pranked_symbolic_addresses.extend(current.pranked_symbolic_addresses.iter().cloned());
        Some(restored)
    }

    pub(crate) fn delete_snapshot(&mut self, id: U256) -> bool {
        self.snapshots.remove(&id).is_some() || self.backend_snapshots.remove(&id)
    }

    pub(crate) fn delete_snapshots(&mut self) {
        self.snapshots.clear();
        self.backend_snapshots.clear();
    }

    /// Takes `other`'s snapshot registry; like Forge's backend, a failed call keeps the snapshots
    /// it took or deleted.
    pub(crate) fn take_snapshots_from(&mut self, other: &mut Self) {
        self.snapshots = std::mem::take(&mut other.snapshots);
        self.next_snapshot_id = other.next_snapshot_id;
        self.backend_snapshots = std::mem::take(&mut other.backend_snapshots);
        self.svm_snapshots = std::mem::take(&mut other.svm_snapshots);
    }

    /// Returns whether the top-level call that led from `before` to this world left anything
    /// behind, like [`PathState::call_changed_state`].
    fn call_changed_state(&self, before: &Self) -> bool {
        let Self {
            state,
            snapshots,
            next_snapshot_id,
            backend_snapshots,
            svm_snapshots,
            // Numbers of transactions, which end with the call.
            transaction: _,
            caller_transaction: _,
            // Conditions of the path, and context of a read or check that is over.
            slot_symbol_links: _,
            unaliased_slot_preferences: _,
            account_constraints: _,
            symbolic_account_guard: _,
            untracked_value: _,
            legacy_failed_target: _,
            legacy_failed_unmodeled: _,
        } = self;
        let SymbolicWorldState {
            storage,
            transient_storage,
            created_accounts,
            current_transaction_created_accounts,
            balances,
            dealt_accounts,
            code_cache,
            written_code,
            nonces,
            symbolic_nonces,
            existing_accounts,
            destroyed_accounts,
            pending_selfdestructs,
            arbitrary_storage_accounts,
            arbitrary_storage_test_accounts,
            arbitrary_storage_copies,
            arbitrary_storage_all,
            explicit_slots,
            untracked_slots,
            drawn_slots,
            cached_slots,
            eip2935_history_unknown,
            cooled_slots,
            havoc_storage_epochs,
            inductive_storage_accounts,
            // The next call starts without them.
            loaded_slots: _,
            // Only equivalence checks use these.
            initial_balances: _,
            balance_changes: _,
            unknown_transient_storage: _,
            // Modes that a run keeps.
            zero_init_symbolic_storage: _,
            symbolic_accounts: _,
            unbounded: _,
            inductive_balances: _,
            inductive_nonces: _,
            // What the run read and learned, which does not change the state.
            state_reads: _,
            hashed_placeholders: _,
            code_write_history: _,
            symbolic_key_base_reads: _,
            fixed_key_base_reads: _,
            symbolic_base_read_accounts: _,
            reverted_arbitrary_storage: _,
            symbolic_code_accounts: _,
            symbolic_codehash_accounts: _,
            unknown_account_changes: _,
            non_empty_nonce_words: _,
            origin_word: _,
            symbolic_address_aliases: _,
            symbolic_address_equivalences: _,
            pranked_symbolic_addresses: _,
            guarded_symbolic_addresses: _,
            replay_storage_slots: _,
            replay_symbolic_storage_keys: _,
            concrete_slot_symbols: _,
            journal_generation: _,
            observed_extcodesizes: _,
            inductive_block_symbols: _,
            inductive_balance_accounts: _,
            replay_inductive_balances: _,
            replay_symbolic_inductive_balances: _,
            inductive_nonce_accounts: _,
            replay_inductive_nonces: _,
            replay_symbolic_inductive_nonces: _,
        } = &**state;
        *next_snapshot_id != before.next_snapshot_id
            || snapshots.len() != before.snapshots.len()
            || *backend_snapshots != before.backend_snapshots
            || svm_snapshots.len() != before.svm_snapshots.len()
            || *storage != before.storage
            || *transient_storage != before.transient_storage
            || *created_accounts != before.created_accounts
            || *current_transaction_created_accounts != before.current_transaction_created_accounts
            || *balances != before.balances
            || *dealt_accounts != before.dealt_accounts
            || *written_code != before.written_code
            || written_code.iter().any(|a| code_cache.get(a) != before.code_cache.get(a))
            || *nonces != before.nonces
            || *symbolic_nonces != before.symbolic_nonces
            || *existing_accounts != before.existing_accounts
            || *destroyed_accounts != before.destroyed_accounts
            || *pending_selfdestructs != before.pending_selfdestructs
            || *arbitrary_storage_accounts != before.arbitrary_storage_accounts
            || *arbitrary_storage_test_accounts != before.arbitrary_storage_test_accounts
            || *arbitrary_storage_copies != before.arbitrary_storage_copies
            || *arbitrary_storage_all != before.arbitrary_storage_all
            || *explicit_slots != before.explicit_slots
            || *untracked_slots != before.untracked_slots
            || *drawn_slots != before.drawn_slots
            || *cached_slots != before.cached_slots
            || *eip2935_history_unknown != before.eip2935_history_unknown
            || *cooled_slots != before.cooled_slots
            || *havoc_storage_epochs != before.havoc_storage_epochs
            || *inductive_storage_accounts != before.inductive_storage_accounts
    }

    /// Returns whether `id` is a snapshot the backend held when the run started.
    pub(crate) fn is_backend_snapshot(&self, id: U256) -> bool {
        self.backend_snapshots.contains(&id)
    }

    pub(crate) fn storage_base(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
        key: &SymExpr,
        concrete_key: Option<U256>,
    ) -> Result<SymExpr, SymbolicError> {
        if self.created_accounts.contains(&address) {
            return Ok(SymExpr::zero(cx));
        }
        let slot = concrete_key.or_else(|| key.as_const());
        // On a fork, the representative of a symbolic address may stand for an account that holds
        // another value than the empty account at its own address.
        let unknown_account = executor.active_fork_id.is_some()
            && !self.zero_init_symbolic_storage
            && is_representative(address);
        if let Some(slot) = slot
            && !unknown_account
        {
            let value = executor.backend.storage(address, slot)?;
            // The representative of a symbolic address may stand for an account with other
            // storage, and zero-init storage reads unwritten slots as zero at symbolic keys, also
            // where a fork holds another value.
            if !self.zero_init_symbolic_storage
                && self.symbolic_word_for_address(address).is_none()
                && !self.fixed_key_base_reads.contains_key(&(address, slot))
            {
                Arc::make_mut(&mut self.state).fixed_key_base_reads.insert((address, slot), value);
            }
            return Ok(SymExpr::constant(cx, value));
        }
        let key = &slot.map_or_else(|| key.clone(), |slot| SymExpr::constant(cx, slot));
        if let Some(value) = self.symbolic_key_base_reads.get(&(address, key.clone())) {
            return Ok(value.clone());
        }
        // Unwritten slots are zero under zero-init and abstract otherwise, but the backend's
        // cached slots, such as the slots `setUp` wrote, are known concrete state.
        if self.unbounded && self.zero_init_symbolic_storage && executor.active_fork_id.is_some() {
            return Err(SymbolicError::Unsupported(
                "zero_init storage layout on forked state in unbounded proof mode",
            ));
        }
        let value = if self.zero_init_symbolic_storage {
            SymExpr::zero(cx)
        } else {
            let name = if self.reverted_arbitrary_storage.contains(&address) {
                journal_storage_symbol(cx, address, key, self.journal_generation)
            } else {
                symbolic_storage_symbol(cx, address, key)
            };
            // Without a fork the backend holds all storage, so the slot holds zero, as most slots
            // do on a fork. A symbolic address's representative stands for another account.
            if self.symbolic_word_for_address(address).is_none() {
                cx.record_unloaded_storage(name);
            }
            SymExpr::get_var(cx, name)
        };
        let value = self.select_cached_slots(cx, executor, address, key, value);
        let state = Arc::make_mut(&mut self.state);
        state.symbolic_key_base_reads.insert((address, key.clone()), value.clone());
        if !state.zero_init_symbolic_storage {
            state.symbolic_base_read_accounts.insert(address);
        }
        Ok(value)
    }

    /// Returns, for each base read at a symbolic key whose value `constraints` mention, that it
    /// returned the same value as each base read at a fixed key that names the same slot. Returns
    /// none of these facts if they are too many, which leaves a path that they would refute.
    pub(crate) fn base_read_links(
        &self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        constraints: &[SymBoolExpr],
    ) -> Vec<SymBoolExpr> {
        let mut links = Vec::new();
        if self.fixed_key_base_reads.is_empty() {
            return links;
        }
        for StorageRead { symbol, address, key } in collect_storage_reads(cx, constraints) {
            // Other accounts draw arbitrary values.
            if !self.symbolic_base_read_accounts.contains(&address)
                || self.may_have_arbitrary_storage(address)
                || self.reverted_arbitrary_storage.contains(&address)
            {
                continue;
            }
            let read = SymExpr::get_var(cx, symbol);
            // The read selected these slots already, and its symbol only stands for the others.
            let cached = executor.backend.storage_slots(address);
            let slots = (address, U256::ZERO)..=(address, U256::MAX);
            for (&(_, slot), &value) in self.fixed_key_base_reads.range(slots) {
                if cached.binary_search_by_key(&slot, |(slot, _)| *slot).is_ok() {
                    continue;
                }
                let slot = SymExpr::constant(cx, slot);
                let elsewhere = key.storage_key_eq(cx, &slot).not(cx);
                let same_value = SymBoolExpr::eq_word_const(cx, &read, value);
                let link = SymBoolExpr::or(cx, vec![elsewhere, same_value]);
                if link.as_const() != Some(true) {
                    links.push(link);
                }
                if links.len() > MAX_BASE_READ_LINKS {
                    return Vec::new();
                }
            }
        }
        links
    }

    /// Reads `key` of `address` where Forge may draw an arbitrary value for it, including the
    /// writes of this world. Forge draws one value per slot and caches it across reverts, so
    /// reads that draw at keys naming the same slot share one symbol, and the solver relates
    /// them. A read only returns that value where Forge draws it, or where its journal holds it.
    fn arbitrary_storage_read(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
        key: &SymExpr,
        concrete_key: Option<U256>,
        cheatcode: bool,
    ) -> Result<Option<SymExpr>, SymbolicError> {
        if let Some(value) =
            self.inductive_storage_read(cx, executor, address, key, concrete_key)?
        {
            return Ok(Some(value));
        }
        let account_overwrite = self.arbitrary_storage_accounts.get(&address).copied();
        let copied_source = account_overwrite
            .is_none()
            .then(|| self.arbitrary_storage_copies.get(&address).copied())
            .flatten();
        if account_overwrite.is_none() && copied_source.is_none() && !self.arbitrary_storage_all {
            return Ok(None);
        }
        let slot = concrete_key.or_else(|| key.as_const());
        let read_key = slot.map_or_else(|| key.clone(), |slot| SymExpr::constant(cx, slot));
        // `vm.load` draws only for a cold zero slot, also with `overwrite`.
        let overwrite = account_overwrite == Some(true) && !cheatcode;
        // Forge draws nothing for a slot that held a value before the run and that no write
        // cleared, except with `overwrite`, whose draws the journal then holds there instead.
        if let Some(slot) = slot
            && account_overwrite != Some(true)
            && !self.arbitrary_storage_all
            && !self.created_accounts.contains(&address)
        {
            let concrete = executor.backend.storage(address, slot)?;
            if !concrete.is_zero() {
                let value = SymExpr::constant(cx, concrete);
                let value =
                    StorageWrite::select_from(cx, &self.storage, address, read_key.clone(), value);
                if account_overwrite.is_none() || self.untracked_value.is_some() {
                    return Ok(Some(value));
                }
                let redraws = self.redraw_condition(cx, executor, address, &read_key)?;
                if redraws.as_const() == Some(false) {
                    return Ok(Some(value));
                }
                let drawn = self.drawn_storage_word(cx, address, address, key, Some(slot));
                self.cache_draw(cx, address, read_key.clone(), redraws.clone());
                return Ok(Some(self.redraw(cx, address, read_key, redraws, drawn, value)));
            }
        }
        let owner = copied_source.unwrap_or(address);
        if let Some(fresh) = self.untracked_value.clone() {
            // Forge's untracked read returns what its journal holds, which is a drawn value only
            // where a read saved it, and draws nothing. So where a read would draw, it reads a
            // value of its own, and it records nothing a later read relies on.
            let base = if account_overwrite.is_none() && copied_source.is_none() {
                fresh
            } else {
                let explicit = StorageMark::covers(cx, &self.explicit_slots, address, &read_key);
                let untracked = StorageMark::covers(cx, &self.untracked_slots, address, &read_key);
                let current = self.journal_storage_word(cx, executor, address, &read_key)?;
                let zero = SymExpr::zero(cx);
                let cold_zero = SymBoolExpr::eq(cx, current.clone(), zero);
                let not_explicit = explicit.not(cx);
                let draws = SymBoolExpr::and(cx, vec![not_explicit, cold_zero]);
                let base = SymExpr::ite(cx, draws, fresh, current);
                self.journal_or_drawn(cx, address, &read_key, untracked, base)
            };
            return Ok(Some(StorageWrite::select_from(cx, &self.storage, address, read_key, base)));
        }
        let drawn = self.drawn_storage_word(cx, address, owner, key, slot);
        if !self.arbitrary_storage_accounts.contains_key(&address) && copied_source.is_none() {
            // Under the generic layout, storage that Forge does not make arbitrary holds unknown
            // values from before the run, which reverts restore like any other value.
            return Ok(Some(StorageWrite::select_from(
                cx,
                &self.storage,
                address,
                read_key,
                drawn,
            )));
        }
        let explicit = StorageMark::covers(cx, &self.explicit_slots, address, &read_key);
        let untracked = StorageMark::covers(cx, &self.untracked_slots, address, &read_key);
        let copy_source = self.arbitrary_storage_copies.values().any(|source| *source == address);
        if copied_source.is_none() && account_overwrite != Some(true) && !copy_source {
            // Nothing depends on which slots this storage cached, so a read that may find a
            // write takes the write, and below it the journal or the drawn value. Storage with
            // `overwrite` takes the exact rule below also for `vm.load`, since what it caches
            // decides whether later reads draw.
            let journal = if explicit.as_const() == Some(false) {
                drawn.clone()
            } else {
                let current = self.journal_storage_word(cx, executor, address, &read_key)?;
                SymExpr::ite(cx, explicit.clone(), current, drawn.clone())
            };
            let base = self.journal_or_drawn(cx, address, &read_key, untracked.clone(), journal);
            let value =
                StorageWrite::select_from(cx, &self.storage, address, read_key.clone(), base);
            let draws = SymBoolExpr::or(cx, vec![explicit, untracked]).not(cx);
            self.save_draw(cx, address, read_key.clone(), drawn.clone(), draws);
            let redraws = self.redraw_condition(cx, executor, address, &read_key)?;
            return Ok(Some(self.redraw(cx, address, read_key, redraws, drawn, value)));
        }
        // Which slots are cached decides what later reads draw and save, so this read needs the
        // exact condition under which Forge draws: a cold zero slot that is not explicit. Slots
        // whose warmth the world does not track would hide draws from the cache.
        let source_untracked = copied_source
            .is_some_and(|source| self.untracked_slots.iter().any(|mark| mark.address == source));
        if untracked.as_const() != Some(false) || source_untracked {
            return Err(SymbolicError::Unsupported(
                "symbolic read of warmed arbitrary storage that overwrites or copies not modeled",
            ));
        }
        let original = self.original_storage_word(cx, executor, address, &read_key)?;
        let holds_draws =
            original.as_const() == Some(U256::ZERO) && self.journal_holds_draws(cx, address, owner);
        let journal =
            StorageWrite::select_from(cx, &self.drawn_slots, address, read_key.clone(), original);
        let zero = SymExpr::zero(cx);
        let cold_zero = SymBoolExpr::eq(cx, journal.clone(), zero.clone());
        // Concrete runs find a slot of a copy that a write left at zero cold again, and draw for
        // it unless it is explicit, so a copy draws wherever the slot holds zero.
        let copy_draws = copied_source.is_some().then(|| {
            let current = StorageWrite::select_from(
                cx,
                &self.storage,
                address,
                read_key.clone(),
                journal.clone(),
            );
            SymBoolExpr::eq(cx, current, zero)
        });
        let not_explicit = explicit.not(cx);
        let base_draws = SymBoolExpr::and(cx, vec![not_explicit.clone(), cold_zero]);
        let base = if holds_draws {
            // Where the journal holds only zero and values drawn for this slot, which the solver
            // equates with this draw, the read returns the drawn value unless the slot is
            // explicit, whether or not Forge draws.
            SymExpr::ite(cx, not_explicit.clone(), drawn.clone(), journal)
        } else {
            SymExpr::ite(cx, base_draws.clone(), drawn.clone(), journal)
        };
        let mut value =
            StorageWrite::select_from(cx, &self.storage, address, read_key.clone(), base);
        // Below a write of this world, Forge draws nothing.
        let written = self.storage_write_condition(cx, address, &read_key);
        let unwritten = written.clone().not(cx);
        let draws = SymBoolExpr::and(cx, vec![base_draws.clone(), unwritten]);
        let uncached = StorageMark::covers(cx, &self.cached_slots, owner, &read_key).not(cx);
        if let Some(source) = copied_source
            && let Some(zero_draws) = copy_draws
        {
            // Forge saves the draw of a copy in its source only where the source has no cached
            // value for the slot, which then becomes the cached one. Only the copy's own
            // explicit slots keep it from drawing, even where its source's slot is explicit.
            let draws = SymBoolExpr::and(cx, vec![not_explicit, zero_draws]);
            // Where the draw lands on a write that left zero, it replaces that write.
            let redraws = SymBoolExpr::and(cx, vec![draws.clone(), written]);
            value = self.redraw(cx, address, read_key.clone(), redraws, drawn.clone(), value);
            let source_saves = SymBoolExpr::and(cx, vec![draws.clone(), uncached]);
            let source_saves = self.under_account_guard(cx, source_saves);
            if source_saves.as_const() != Some(false) {
                self.guarded_sstore(source, read_key.clone(), drawn.clone(), source_saves);
            }
            self.save_draw(cx, address, read_key.clone(), drawn, base_draws);
            self.cache_draw(cx, owner, read_key, draws);
            return Ok(Some(value));
        }
        let mut redraws = self.redraw_condition(cx, executor, address, &read_key)?;
        if overwrite {
            // Where no value is cached, the read draws below whatever the slot holds.
            let cached = uncached.clone().not(cx);
            redraws = SymBoolExpr::and(cx, vec![redraws, cached]);
        }
        value = self.redraw(cx, address, read_key.clone(), redraws.clone(), drawn.clone(), value);
        let (saves, cache) = if overwrite {
            // With `overwrite`, Forge draws for a slot without a cached value even where it holds
            // a value, such as one a write left, and saves the draw over it. The draw replaces
            // the writes of this world that may cover the slot, and below them it is saved like
            // any other draw.
            let overwrites = SymBoolExpr::and(cx, vec![not_explicit.clone(), uncached]);
            value = SymExpr::ite(cx, overwrites.clone(), drawn.clone(), value);
            let replaces = SymBoolExpr::and(cx, vec![overwrites.clone(), written]);
            let replaces = self.under_account_guard(cx, replaces);
            if replaces.as_const() != Some(false) {
                self.guarded_sstore(address, read_key.clone(), drawn.clone(), replaces);
            }
            // Where a value is cached, the read caches nothing new.
            (SymBoolExpr::or(cx, vec![base_draws, overwrites]), not_explicit)
        } else {
            (base_draws, SymBoolExpr::or(cx, vec![draws, redraws]))
        };
        self.save_draw(cx, address, read_key.clone(), drawn, saves);
        self.cache_draw(cx, owner, read_key, cache);
        Ok(Some(value))
    }

    /// Returns where a read of `key` of `address` draws over a write of this world without
    /// `overwrite`. Forge draws for a cold slot that holds zero, and each transaction, such as an
    /// isolated call, finds the slots that only earlier ones wrote cold. Storage that the SVM
    /// helpers made arbitrary keeps every write.
    fn redraw_condition(
        &self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
        key: &SymExpr,
    ) -> Result<SymBoolExpr, SymbolicError> {
        let mut redraws = SymBoolExpr::constant(cx, false);
        if !self.arbitrary_storage_test_accounts.contains(&address)
            && !executor.arbitrary_storage_targets.iter().any(|(target, _)| *target == address)
        {
            return Ok(redraws);
        }
        for write in self.storage.iter().filter(|write| write.address == address) {
            let earlier = write.transaction < self.transaction;
            if !earlier && redraws.as_const() == Some(false) {
                continue;
            }
            let mut covers = key.storage_key_eq(cx, &write.key);
            if let Some(guard) = &write.guard {
                covers = SymBoolExpr::and(cx, vec![guard.clone(), covers]);
            }
            let uncovered = covers.clone().not(cx);
            redraws = SymBoolExpr::and(cx, vec![uncovered, redraws]);
            if earlier {
                let zero = SymExpr::zero(cx);
                let holds_zero = SymBoolExpr::eq(cx, write.value.clone(), zero);
                let left_zero = SymBoolExpr::and(cx, vec![covers, holds_zero]);
                redraws = SymBoolExpr::or(cx, vec![redraws, left_zero]);
            }
        }
        if redraws.as_const() == Some(false) {
            return Ok(redraws);
        }
        let not_explicit = StorageMark::covers(cx, &self.explicit_slots, address, key).not(cx);
        let redraws = SymBoolExpr::and(cx, vec![not_explicit, redraws]);
        let untracked = StorageMark::covers(cx, &self.untracked_slots, address, key);
        if SymBoolExpr::and(cx, vec![untracked, redraws.clone()]).as_const() != Some(false) {
            return Err(SymbolicError::Unsupported(
                "symbolic read of warmed arbitrary storage that a write may have left at zero not \
                 modeled",
            ));
        }
        Ok(redraws)
    }

    /// Returns the value of a read of `key` of `address` that draws `drawn` where `redraws` holds
    /// and finds `value` elsewhere. Like Forge, saves the draw over the write that it replaces.
    fn redraw(
        &mut self,
        cx: &mut SymCx,
        address: Address,
        key: SymExpr,
        redraws: SymBoolExpr,
        drawn: SymExpr,
        value: SymExpr,
    ) -> SymExpr {
        let value = SymExpr::ite(cx, redraws.clone(), drawn.clone(), value);
        let redraws = self.under_account_guard(cx, redraws);
        if redraws.as_const() != Some(false) {
            self.guarded_sstore(address, key, drawn, redraws);
        }
        value
    }

    /// Reads `key` of `address` from its inductive symbolic pre-state, returning `None` when
    /// `address` is not an inductive pre-state account or `key` resolves to a fully preserved
    /// concrete setup slot.
    fn inductive_storage_read(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
        key: &SymExpr,
        concrete_key: Option<U256>,
    ) -> Result<Option<SymExpr>, SymbolicError> {
        if self.created_accounts.contains(&address) {
            return Ok(None);
        }
        let Some(preserved) = self.inductive_storage_accounts.get(&address).cloned() else {
            return Ok(None);
        };
        let slot = concrete_key.or_else(|| key.as_const());
        let read_key = slot.map_or_else(|| key.clone(), |slot| SymExpr::constant(cx, slot));
        // The pre-state covers every value that Forge may draw, but not a draw over a write.
        if self.redraw_condition(cx, executor, address, &read_key)?.as_const() != Some(false) {
            return Err(SymbolicError::Unsupported(
                "inductive read of arbitrary storage that a write may have left at zero",
            ));
        }
        if let Some(slot) = slot
            && let Some(&(mask, concrete_masked)) = preserved.get(&slot)
        {
            if mask == U256::MAX {
                return Ok(None);
            }
            let drawn = self.drawn_storage_word(cx, address, address, key, Some(slot));
            let sym_mask = SymExpr::constant(cx, !mask);
            let kept = SymExpr::constant(cx, concrete_masked);
            let sym_part = SymExpr::binop(cx, SymBinOp::And, drawn, sym_mask);
            let base = SymExpr::binop(cx, SymBinOp::Or, sym_part, kept);
            return Ok(Some(StorageWrite::select_from(cx, &self.storage, address, read_key, base)));
        }
        let drawn = self.drawn_storage_word(cx, address, address, key, slot);
        let mut base = drawn.clone();
        if slot.is_none() && !preserved.is_empty() {
            let mut preserved_slots = preserved.into_iter().collect::<Vec<_>>();
            preserved_slots.sort_unstable_by_key(|(s, _)| *s);
            for (p_slot, (mask, concrete_masked)) in preserved_slots {
                let slot_val = if mask == U256::MAX {
                    SymExpr::constant(cx, concrete_masked)
                } else {
                    let sym_mask = SymExpr::constant(cx, !mask);
                    let kept = SymExpr::constant(cx, concrete_masked);
                    let sym_part = SymExpr::binop(cx, SymBinOp::And, drawn.clone(), sym_mask);
                    SymExpr::binop(cx, SymBinOp::Or, sym_part, kept)
                };
                let slot_expr = SymExpr::constant(cx, p_slot);
                let is_slot = SymBoolExpr::eq(cx, read_key.clone(), slot_expr);
                base = SymExpr::ite(cx, is_slot, slot_val, base);
            }
        }
        Ok(Some(StorageWrite::select_from(cx, &self.storage, address, read_key, base)))
    }

    /// Returns the value arbitrary storage draws at `key` of `address`, whose cache `owner`
    /// holds, and records the read for the solver and replay.
    fn drawn_storage_word(
        &mut self,
        cx: &mut SymCx,
        address: Address,
        owner: Address,
        key: &SymExpr,
        slot: Option<U256>,
    ) -> SymExpr {
        let symbol = symbolic_storage_symbol(cx, owner, key);
        let drawn = SymExpr::get_var(cx, symbol);
        let has_arbitrary_storage = self.arbitrary_storage_accounts.contains_key(&address)
            || self.inductive_storage_accounts.contains_key(&address);
        let copied = owner != address;
        if let Some(slot) = slot {
            // Other reads of this key term, such as one made before the path fixed it, drew
            // its own value, so equate it with the slot's first value. Forge keeps the values it
            // draws cached across reverts, so this holds even where the read takes another value.
            let first = self.concrete_slot_symbol(owner, slot, symbol);
            let mut replayed = true;
            if first != symbol {
                let first_value = SymExpr::get_var(cx, first);
                let mut link = SymBoolExpr::eq(cx, drawn.clone(), first_value);
                // A read through a symbolic address happens only where the address denotes this
                // account, so it ties its value to the first one only there.
                if let Some(guard) = self.symbolic_account_guard.clone() {
                    let elsewhere = guard.not(cx);
                    link = SymBoolExpr::or(cx, vec![elsewhere, link]);
                    // Elsewhere the two symbols may differ, so they would seed one slot with two
                    // values. Where the link holds, the first symbol seeds it already.
                    replayed = false;
                }
                self.slot_symbol_links.push(link);
            }
            if replayed && (self.arbitrary_storage_all || has_arbitrary_storage) {
                self.record_replay_storage_slot(symbol, address, slot);
            }
            if copied && replayed {
                self.record_replay_storage_slot(symbol, owner, slot);
                self.record_replay_storage_slot(symbol, address, slot);
            }
        } else if !copied && (self.arbitrary_storage_all || has_arbitrary_storage) {
            // Replay only draws a modeled value where arbitrary storage would draw a random one,
            // so storage that keeps its setUp values replays reads at symbolic keys too.
            self.record_replay_symbolic_storage_key(symbol, address, key);
        }
        drawn
    }

    /// Restricts `condition` to where a read through a symbolic address reads this account, as
    /// the world's records of drawn and saved values cannot hold a read elsewhere.
    fn under_account_guard(&self, cx: &mut SymCx, condition: SymBoolExpr) -> SymBoolExpr {
        match &self.symbolic_account_guard {
            Some(guard) => SymBoolExpr::and(cx, vec![guard.clone(), condition]),
            None => condition,
        }
    }

    /// Returns the guard of a record made where `condition` holds under the account guard, or
    /// `None` where it never holds.
    fn record_guard(&self, cx: &mut SymCx, condition: SymBoolExpr) -> Option<Option<SymBoolExpr>> {
        let condition = self.under_account_guard(cx, condition);
        match condition.as_const() {
            Some(false) => None,
            Some(true) => Some(None),
            None => Some(Some(condition)),
        }
    }

    /// Records that a read of `key` of `address` saved its drawn `value` in the journal
    /// where `draws` holds, below the writes of this world.
    fn save_draw(
        &mut self,
        cx: &mut SymCx,
        address: Address,
        key: SymExpr,
        value: SymExpr,
        draws: SymBoolExpr,
    ) {
        let Some(guard) = self.record_guard(cx, draws) else { return };
        // The journal may hold the draw since an earlier transaction.
        let saved = self.drawn_slots.iter().any(|draw| {
            draw.address == address && draw.key == key && draw.value == value && draw.guard == guard
        });
        if !saved {
            let save = StorageWrite { address, key, value, guard, transaction: self.transaction };
            Arc::make_mut(&mut self.state).drawn_slots.push(save);
        }
    }

    /// Returns whether every draw that Forge's journal holds for `address` below the writes of
    /// this world is a value of `owner`'s arbitrary storage. The solver equates such values at
    /// equal keys, so at a slot whose value before the run is zero, the journal then holds that
    /// slot's drawn value or zero.
    fn journal_holds_draws(&self, cx: &SymCx, address: Address, owner: Address) -> bool {
        self.drawn_slots.iter().filter(|save| save.address == address).all(|save| {
            save.value
                .kind()
                .get_var()
                .and_then(|symbol| cx.storage_read(symbol))
                .is_some_and(|(read_owner, _)| read_owner == owner)
        })
    }

    /// Records that Forge cached a drawn value for `key` of `owner` where `draws` holds.
    fn cache_draw(&mut self, cx: &mut SymCx, owner: Address, key: SymExpr, draws: SymBoolExpr) {
        let Some(guard) = self.record_guard(cx, draws) else { return };
        let mark = StorageMark { address: owner, slot: Some(key), guard };
        if !self.cached_slots.contains(&mark) {
            Arc::make_mut(&mut self.state).cached_slots.push(mark);
        }
    }

    /// Returns where a write of this world covers `key` of `address`.
    fn storage_write_condition(
        &self,
        cx: &mut SymCx,
        address: Address,
        key: &SymExpr,
    ) -> SymBoolExpr {
        let mut conditions = Vec::new();
        for write in self.storage.iter().filter(|write| write.address == address) {
            let mut condition = SymBoolExpr::eq(cx, key.clone(), write.key.clone());
            if let Some(guard) = &write.guard {
                condition = SymBoolExpr::and(cx, vec![guard.clone(), condition]);
            }
            conditions.push(condition);
        }
        SymBoolExpr::or(cx, conditions)
    }

    /// Returns the value that Forge's journal holds at `key` of `address` below the writes of
    /// this world: the value a live read drew and saved there, or else the value before the run.
    fn journal_storage_word(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
        key: &SymExpr,
    ) -> Result<SymExpr, SymbolicError> {
        let original = self.original_storage_word(cx, executor, address, key)?;
        Ok(StorageWrite::select_from(cx, &self.drawn_slots, address, key.clone(), original))
    }

    /// Returns a journal value of `key` of `address` that the world does not track where
    /// `journal` holds, and `value` elsewhere.
    fn journal_or_drawn(
        &self,
        cx: &mut SymCx,
        address: Address,
        key: &SymExpr,
        journal: SymBoolExpr,
        value: SymExpr,
    ) -> SymExpr {
        if journal.as_const() == Some(false) {
            return value;
        }
        let symbol = journal_storage_symbol(cx, address, key, self.journal_generation);
        let journal_value = SymExpr::get_var(cx, symbol);
        SymExpr::ite(cx, journal, journal_value, value)
    }

    /// Returns the value of `key` of `address` before the run, which Forge's journal holds
    /// where no live read saved a draw and no write landed.
    fn original_storage_word(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
        key: &SymExpr,
    ) -> Result<SymExpr, SymbolicError> {
        if self.created_accounts.contains(&address) {
            return Ok(SymExpr::zero(cx));
        }
        if let Some(slot) = key.as_const() {
            return executor
                .backend
                .storage(address, slot)
                .map(|value| SymExpr::constant(cx, value));
        }
        // Like other storage, slots the backend has not loaded read zero under zero-init and an
        // abstract value otherwise. Without a fork, the backend holds all storage, so arbitrary
        // storage and its copies hold zero there, where Forge draws.
        if self.unbounded && self.zero_init_symbolic_storage && executor.active_fork_id.is_some() {
            return Err(SymbolicError::Unsupported(
                "zero_init storage layout on forked state in unbounded proof mode",
            ));
        }
        let arbitrary = self.arbitrary_storage_accounts.contains_key(&address)
            || self.arbitrary_storage_copies.contains_key(&address);
        let value = if self.zero_init_symbolic_storage
            || (arbitrary && executor.active_fork_id.is_none())
        {
            SymExpr::zero(cx)
        } else {
            let symbol = original_storage_symbol(cx, address, key);
            SymExpr::get_var(cx, symbol)
        };
        Ok(self.select_cached_slots(cx, executor, address, key, value))
    }

    /// Returns `value` with the backend's cached slots of `address` selected where `key` names
    /// them, such as the slots `setUp` wrote.
    fn select_cached_slots(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
        key: &SymExpr,
        mut value: SymExpr,
    ) -> SymExpr {
        for (slot, slot_value) in executor.backend.storage_slots(address) {
            if self.zero_init_symbolic_storage && slot_value.is_zero() {
                continue;
            }
            let slot = SymExpr::constant(cx, slot);
            let slot_value = SymExpr::constant(cx, slot_value);
            value = if self.zero_init_symbolic_storage {
                key.clone().select_cached_storage_slot(
                    cx,
                    slot,
                    slot_value,
                    value,
                    &mut self.unaliased_slot_preferences,
                    |cx, slot| is_folded_slot(cx, executor, slot),
                )
            } else {
                key.clone().select_storage_write(cx, slot, slot_value, value)
            };
        }
        value
    }

    /// Returns the symbol of the first read of `slot` of `address` at a concrete key, and records
    /// `symbol` as that symbol if this is the first read.
    fn concrete_slot_symbol(&mut self, address: Address, slot: U256, symbol: Symbol) -> Symbol {
        if let Some(first) = self.concrete_slot_symbols.get(&(address, slot)) {
            return *first;
        }
        Arc::make_mut(&mut self.state).concrete_slot_symbols.insert((address, slot), symbol);
        symbol
    }

    /// Returns the equalities that reads at fixed symbolic keys made since the last call.
    pub(crate) fn take_slot_symbol_links(&mut self) -> Vec<SymBoolExpr> {
        std::mem::take(&mut self.slot_symbol_links)
    }

    /// Returns the preferences that zero-init reads at symbolic keys made since the last call.
    pub(crate) fn take_unaliased_slot_preferences(&mut self) -> Vec<SymBoolExpr> {
        std::mem::take(&mut self.unaliased_slot_preferences)
    }

    /// Marks `slot` of `address` as written by `vm.store` where `guard` holds. Like Forge's
    /// explicit slots, its reads then return the journal value rather than an arbitrary one.
    pub(crate) fn mark_cheatcode_stored_slot(
        &mut self,
        address: Address,
        slot: SymExpr,
        guard: Option<SymBoolExpr>,
    ) {
        let mark = StorageMark { address, slot: Some(slot), guard };
        if !self.explicit_slots.contains(&mark) {
            Arc::make_mut(&mut self.state).explicit_slots.push(mark);
        }
    }

    /// Records that the running transaction loaded `slot` of `address`.
    fn record_loaded_slot(&mut self, address: Address, slot: &SymExpr) {
        let created = self.current_transaction_created_accounts.contains(&address);
        self.record_loaded_slot_by(address, slot, (!created).then_some(self.transaction));
    }

    fn record_loaded_slot_by(
        &mut self,
        address: Address,
        slot: &SymExpr,
        transaction: Option<u64>,
    ) {
        let loaded = self
            .loaded_slots
            .iter()
            .position(|(account, key, _)| *account == address && key == slot);
        match loaded {
            Some(index) if self.loaded_slots[index].2 >= transaction => {}
            Some(index) => Arc::make_mut(&mut self.state).loaded_slots[index].2 = transaction,
            None => {
                let loaded = (address, slot.clone(), transaction);
                Arc::make_mut(&mut self.state).loaded_slots.push(loaded);
            }
        }
    }

    /// Returns the current values of the slots of `address` that the running transaction loaded.
    fn loaded_slot_values(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
    ) -> Result<Vec<SymExpr>, SymbolicError> {
        let slots = self
            .loaded_slots
            .iter()
            .filter(|(account, _, by)| *account == address && *by >= Some(self.transaction))
            .map(|(_, slot, _)| slot.clone())
            .collect::<Vec<_>>();
        slots
            .into_iter()
            .map(|slot| self.read_storage(cx, executor, address, slot, None, true))
            .collect()
    }

    /// Marks `slot` of `address` as one whose reads may return a journal value that the world
    /// does not track, such as a slot `vm.warmSlot` warmed.
    pub(crate) fn mark_untracked_slot(&mut self, address: Address, slot: SymExpr) {
        let mark = StorageMark { address, slot: Some(slot), guard: None };
        if !self.untracked_slots.contains(&mark) {
            Arc::make_mut(&mut self.state).untracked_slots.push(mark);
        }
    }

    /// Makes the storage of `address` arbitrary for the SVM helpers. A replay answers the helper
    /// without touching Forge's storage, so the explicit and cached slots stay, and reads of
    /// storage that was read before return values the world does not track.
    pub(crate) fn set_arbitrary_storage(&mut self, cx: &SymCx, address: Address) {
        let mut accounts = vec![address];
        accounts.extend(
            self.arbitrary_storage_copies
                .iter()
                .filter(|(_, source)| **source == address)
                .map(|(copy, _)| *copy),
        );
        // Reads in reverted code count too, as Forge drew for them.
        let read = accounts.iter().any(|account| cx.has_storage_reads_of(*account));
        let state = Arc::make_mut(&mut self.state);
        if read {
            for account in accounts {
                let mark = StorageMark { address: account, slot: None, guard: None };
                StorageMark::insert(&mut state.untracked_slots, mark);
            }
            state.journal_generation += 1;
        }
        self.enable_arbitrary_storage(address, false);
    }

    /// Makes the storage of `address` arbitrary as `vm.setArbitraryStorage` does, or returns
    /// `false` where this world cannot tell which slots Forge draws for: Forge forgets the values
    /// it drew for the account before, and draws where a cooled slot holds zero. The value of an
    /// earlier read at a symbolic key has the symbol that a draw would get.
    pub(crate) fn mark_arbitrary_storage(&mut self, address: Address, overwrite: bool) -> bool {
        if self.may_have_arbitrary_storage(address)
            || self.symbolic_base_read_accounts.contains(&address)
            || self.cooled_slots
        {
            return false;
        }
        self.insert_test_arbitrary_storage(address, overwrite);
        true
    }

    fn insert_test_arbitrary_storage(&mut self, address: Address, overwrite: bool) {
        // Forge draws nothing for a slot that is still warm from an earlier access, except for an
        // `SLOAD` with `overwrite`. A write of this world already gives the slot its value, but
        // where a transaction that has not ended only loaded the slot after it, the slot may be
        // warm there or cold again after a revert.
        let transactions = [Some(self.transaction), self.caller_transaction];
        let warm = self
            .loaded_slots
            .iter()
            .filter(|(account, slot, loaded)| {
                if *account != address {
                    return false;
                }
                let write = self.storage.iter().rev().find(|write| {
                    write.address == address && write.guard.is_none() && write.key == *slot
                });
                write.is_none_or(|write| {
                    transactions.iter().flatten().any(|transaction| {
                        write.transaction < *transaction
                            && loaded.is_none_or(|loaded| loaded >= *transaction)
                    })
                })
            })
            .map(|(_, slot, _)| slot.clone())
            .collect::<Vec<_>>();
        for slot in warm {
            self.mark_untracked_slot(address, slot);
        }
        self.enable_arbitrary_storage(address, overwrite);
        let state = Arc::make_mut(&mut self.state);
        state.arbitrary_storage_test_accounts.insert(address);
        // Forge no longer treats the slots that `vm.store` wrote before as explicit.
        state.explicit_slots.retain(|mark| mark.address != address);
    }

    /// Records that a cheatcode cooled storage slots.
    pub(crate) fn mark_cooled_slots(&mut self) {
        Arc::make_mut(&mut self.state).cooled_slots = true;
    }

    /// Returns whether a storage read of `address` may draw an arbitrary value.
    pub(crate) fn may_have_arbitrary_storage(&self, address: Address) -> bool {
        self.arbitrary_storage_all
            || self.arbitrary_storage_accounts.contains_key(&address)
            || self.arbitrary_storage_copies.contains_key(&address)
    }

    /// Returns whether no other account shares the storage of `address`. A symbolic address may
    /// turn out to be that of another account, and Forge saves the value that it draws for a copy
    /// of arbitrary storage in the source too.
    pub(crate) fn has_own_storage(&self, address: Address) -> bool {
        let mut copies = self.arbitrary_storage_copies.iter();
        !is_representative(address)
            && !copies.any(|(copy, source)| *copy == address || *source == address)
    }

    /// Returns whether any storage read may draw an arbitrary value.
    pub(crate) fn has_arbitrary_storage(&self) -> bool {
        self.arbitrary_storage_all
            || !self.arbitrary_storage_accounts.is_empty()
            || !self.arbitrary_storage_copies.is_empty()
    }

    /// Starts a new journal state for reads of journal values the world does not track, as a
    /// new transaction does.
    fn start_journal_generation(&mut self) {
        if !self.untracked_slots.is_empty() {
            Arc::make_mut(&mut self.state).journal_generation += 1;
        }
    }

    /// Keeps the first concrete slot reads, the base reads, the explicit and untracked slots, the
    /// cached slots, and the accounts that `vm.setArbitraryStorage` marked or that were read at
    /// symbolic keys in `other`, a world a revert discarded. Forge keeps the values those reads
    /// drew cached and the explicit slots marked, but drops the draws the reads saved in its
    /// journal.
    fn keep_concrete_slot_symbols_from(&mut self, other: &SymbolicWorldState) {
        if other.cooled_slots && !self.cooled_slots {
            self.mark_cooled_slots();
        }
        for address in &other.arbitrary_storage_test_accounts {
            if !self.arbitrary_storage_test_accounts.contains(address) {
                let overwrite = other.arbitrary_storage_accounts[address];
                self.insert_test_arbitrary_storage(*address, overwrite);
            }
        }
        for address in &other.symbolic_base_read_accounts {
            if !self.symbolic_base_read_accounts.contains(address) {
                Arc::make_mut(&mut self.state).symbolic_base_read_accounts.insert(*address);
            }
        }
        for address in
            other.arbitrary_storage_accounts.keys().chain(&other.reverted_arbitrary_storage)
        {
            if !self.arbitrary_storage_accounts.contains_key(address)
                && !self.reverted_arbitrary_storage.contains(address)
            {
                Arc::make_mut(&mut self.state).reverted_arbitrary_storage.insert(*address);
            }
        }
        for (&read, &value) in &other.fixed_key_base_reads {
            if !self.fixed_key_base_reads.contains_key(&read) {
                Arc::make_mut(&mut self.state).fixed_key_base_reads.insert(read, value);
            }
        }
        let untracked_journal =
            !self.untracked_slots.is_empty() || !other.untracked_slots.is_empty();
        // A settled alias moves or drops slots, so an equal count does not mean the same slots.
        if other
            .concrete_slot_symbols
            .keys()
            .all(|slot| self.concrete_slot_symbols.contains_key(slot))
            && other.explicit_slots.iter().all(|mark| self.explicit_slots.contains(mark))
            && other.untracked_slots.iter().all(|mark| self.untracked_slots.contains(mark))
            && other.cached_slots.iter().all(|mark| self.cached_slots.contains(mark))
            && !untracked_journal
        {
            return;
        }
        let state = Arc::make_mut(&mut self.state);
        for (slot, symbol) in &other.concrete_slot_symbols {
            state.concrete_slot_symbols.entry(*slot).or_insert(*symbol);
        }
        for (marks, kept) in [
            (&mut state.explicit_slots, &other.explicit_slots),
            (&mut state.untracked_slots, &other.untracked_slots),
            (&mut state.cached_slots, &other.cached_slots),
        ] {
            for mark in kept {
                StorageMark::insert(marks, mark.clone());
            }
        }
        if untracked_journal {
            state.journal_generation = state.journal_generation.max(other.journal_generation) + 1;
        }
    }

    fn record_replay_storage_slot(&mut self, symbol: Symbol, address: Address, slot: U256) {
        if self.replay_storage_slots.get(&symbol).is_some_and(|slots| {
            slots.iter().any(|existing| existing.address == address && existing.slot == slot)
        }) {
            return;
        }
        Arc::make_mut(&mut self.state)
            .replay_storage_slots
            .entry(symbol)
            .or_default()
            .push(SymbolicReplayStorageSlot { address, slot });
    }

    fn record_replay_symbolic_storage_key(
        &mut self,
        symbol: Symbol,
        address: Address,
        key: &SymExpr,
    ) {
        if self.replay_symbolic_storage_keys.get(&symbol).is_some_and(|reads| {
            reads.iter().any(|(existing, existing_key)| *existing == address && existing_key == key)
        }) {
            return;
        }
        Arc::make_mut(&mut self.state)
            .replay_symbolic_storage_keys
            .entry(symbol)
            .or_default()
            .push((address, key.clone()));
    }

    /// Merges the replay metadata of `check`, a world of a check that commits nothing. Forge drops
    /// the values such a check draws, so the cached slots stay as they were.
    pub(crate) fn merge_check_metadata_from(&mut self, check: &Self) {
        if Arc::ptr_eq(&self.state, &check.state) {
            self.legacy_failed_unmodeled |= check.legacy_failed_unmodeled;
            return;
        }
        let cached = self.cached_slots.clone();
        self.merge_replay_metadata_from(check);
        if self.cached_slots != cached {
            Arc::make_mut(&mut self.state).cached_slots = cached;
        }
    }

    /// Returns whether a non-terminal predicate check recorded replay or aliasing metadata that
    /// could affect subsequent handler sequence steps (excluding transaction-local `loaded_slots`,
    /// which are cleared on the next top-level sequence step, and `state_reads` of accounts
    /// already present in `executor`).
    pub(crate) fn check_metadata_changed_from(
        &self,
        base: &Self,
        executor: &ExecutorView<'_>,
    ) -> bool {
        if self.legacy_failed_unmodeled != base.legacy_failed_unmodeled {
            return true;
        }
        if Arc::ptr_eq(&self.state, &base.state) {
            return false;
        }
        self.replay_storage_slots != base.replay_storage_slots
            || self.replay_symbolic_storage_keys != base.replay_symbolic_storage_keys
            || self.cooled_slots != base.cooled_slots
            || self.arbitrary_storage_test_accounts != base.arbitrary_storage_test_accounts
            || self.arbitrary_storage_accounts != base.arbitrary_storage_accounts
            || self.symbolic_base_read_accounts != base.symbolic_base_read_accounts
            || self.concrete_slot_symbols != base.concrete_slot_symbols
            || self.explicit_slots != base.explicit_slots
            || self.untracked_slots != base.untracked_slots
            || self.symbolic_code_accounts != base.symbolic_code_accounts
            || self.initial_balances != base.initial_balances
            || self.symbolic_codehash_accounts != base.symbolic_codehash_accounts
            || self.code_write_history != base.code_write_history
            || self.symbolic_address_aliases != base.symbolic_address_aliases
            || self.symbolic_address_equivalences != base.symbolic_address_equivalences
            || self.pranked_symbolic_addresses != base.pranked_symbolic_addresses
            || self.guarded_symbolic_addresses != base.guarded_symbolic_addresses
            || self.state_reads.iter().any(|address| {
                !base.state_reads.contains(address) && !executor.account_addresses.contains(address)
            })
    }

    /// Keeps the cached slots of `other`, a reverted world that branched from this one, as Forge
    /// keeps the values it drew across reverts.
    pub(crate) fn keep_cached_slots_from(&mut self, other: &Self) {
        if other.cached_slots.iter().all(|mark| self.cached_slots.contains(mark)) {
            return;
        }
        let state = Arc::make_mut(&mut self.state);
        for mark in &other.cached_slots {
            StorageMark::insert(&mut state.cached_slots, mark.clone());
        }
    }

    pub(crate) fn merge_replay_metadata_from(&mut self, other: &Self) {
        // A reverted call inside `failed()` still read what it read.
        self.legacy_failed_unmodeled |= other.legacy_failed_unmodeled;
        for (symbol, slots) in &other.replay_storage_slots {
            for slot in slots {
                self.record_replay_storage_slot(*symbol, slot.address, slot.slot);
            }
        }
        for (symbol, reads) in &other.replay_symbolic_storage_keys {
            for (address, key) in reads {
                self.record_replay_symbolic_storage_key(*symbol, *address, key);
            }
        }
        // Slots that only the reverted call loaded are cold again, so Forge draws for them in
        // storage that the call made arbitrary. Record their loads after its marks.
        self.keep_concrete_slot_symbols_from(&other.state);
        // What a reverted call loaded as its own transaction does not count for this one.
        for (address, slot, transaction) in &other.loaded_slots {
            if transaction.is_none_or(|transaction| transaction == self.transaction) {
                self.record_loaded_slot_by(*address, slot, *transaction);
            }
        }
        for (word, account) in &other.symbolic_code_accounts {
            self.record_symbolic_code_account(word.clone(), *account);
        }
        for (word, balance) in &other.initial_balances {
            self.record_initial_balance(word, balance);
        }
        let state = Arc::make_mut(&mut self.state);
        state.symbolic_codehash_accounts.extend(&other.symbolic_codehash_accounts);
        state.state_reads.extend(&other.state_reads);
        state.hashed_placeholders.extend(other.hashed_placeholders.iter().cloned());
        state.code_write_history.extend(&other.code_write_history);
        state.inductive_balance_accounts.extend(&other.inductive_balance_accounts);
        for (&symbol, &address) in &other.replay_inductive_balances {
            state.replay_inductive_balances.entry(symbol).or_insert(address);
        }
        for (&symbol, exprs) in &other.replay_symbolic_inductive_balances {
            let entry = state.replay_symbolic_inductive_balances.entry(symbol).or_default();
            for expr in exprs {
                if !entry.contains(expr) {
                    entry.push(expr.clone());
                }
            }
        }
        state.inductive_nonce_accounts.extend(&other.inductive_nonce_accounts);
        for (&symbol, &address) in &other.replay_inductive_nonces {
            state.replay_inductive_nonces.entry(symbol).or_insert(address);
        }
        for (&symbol, exprs) in &other.replay_symbolic_inductive_nonces {
            let entry = state.replay_symbolic_inductive_nonces.entry(symbol).or_default();
            for expr in exprs {
                if !entry.contains(expr) {
                    entry.push(expr.clone());
                }
            }
        }
        for (expr, address) in &other.symbolic_address_aliases {
            state.symbolic_address_aliases.entry(expr.clone()).or_insert(*address);
        }
        for (secondary, canonical) in &other.symbolic_address_equivalences {
            state
                .symbolic_address_equivalences
                .entry(secondary.clone())
                .or_insert_with(|| canonical.clone());
        }
        state.pranked_symbolic_addresses.extend(other.pranked_symbolic_addresses.iter().cloned());
        for (expr, candidates) in &other.guarded_symbolic_addresses {
            let holds_state = self.alias_holds_state(expr);
            let guarded = Arc::make_mut(&mut self.state)
                .guarded_symbolic_addresses
                .entry(expr.clone())
                .or_default();
            // If `other` restored a snapshot, an account that only one of the two worlds knows
            // missed the writes made through the word in the other one.
            for (address, complete) in guarded.iter_mut() {
                *complete &= candidates.get(address) == Some(&true);
            }
            for (address, complete) in candidates {
                guarded.entry(*address).or_insert(*complete && !holds_state);
            }
        }
    }

    /// Returns the balance of the account at `address`.
    ///
    /// `vm.deal` and payments through a free address word keep the balance on the word's
    /// representative account and, besides that, only change the accounts the run knows then. An
    /// account the run comes to know later may still be the one the word names, so until it gets a
    /// balance of its own, which starts from this one, it has the word's where the word names it.
    pub(crate) fn balance_word_for_address(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
    ) -> Result<SymExpr, SymbolicError> {
        let mut balance = self.own_balance(cx, executor, address)?;
        if self.symbolic_accounts
            || self.has_balance(address)
            || self.symbolic_word_for_address(address).is_some()
        {
            return Ok(balance);
        }
        for (word, representative) in self.non_created_symbolic_address_aliases() {
            // The word of a CREATE2 that collided with an account names that one.
            if !self.has_balance(representative)
                || word.representative_symbolic_address() != representative
                || self.is_guarded_against(&word, address)
            {
                continue;
            }
            let named = self.symbolic_address_condition(cx, &word, address);
            if named.as_const() == Some(false) {
                continue;
            }
            let late = self.late_balance(cx, executor, representative, address)?;
            balance = SymExpr::ite(cx, named, late, balance);
        }
        Ok(balance)
    }

    /// Returns the balance written on `representative` as the one of the account at `address`,
    /// which the run did not know then. Unless a `vm.deal` set it, it only counts the payments,
    /// which add to what a fork's account already held.
    fn late_balance(
        &self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        representative: Address,
        address: Address,
    ) -> Result<SymExpr, SymbolicError> {
        let written = self.balances[&representative].clone();
        // An inductive pre-state balance already includes what the account held.
        if self.dealt_accounts.contains(&representative) || self.inductive_balances {
            return Ok(written);
        }
        let held = executor.backend.basic(address)?.map_or(U256::ZERO, |account| account.balance);
        let held = SymExpr::constant(cx, held);
        Ok(SymMemory::saturating_add_word(cx, held, written))
    }

    /// Records that a `vm.deal` set the balance of `address`.
    fn record_dealt_account(&mut self, address: Address) {
        Arc::make_mut(&mut self.state).dealt_accounts.insert(address);
    }

    /// Returns the balance the world holds for `address` itself, which for a representative account
    /// is the one written through its word.
    fn own_balance(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
    ) -> Result<SymExpr, SymbolicError> {
        if self.symbolic_accounts {
            let word = self.word_for_address(cx, address);
            return self.equivalence_balance(cx, executor, &word);
        }
        self.record_state_read(address);
        if self.destroyed_accounts.contains(&address) {
            return Ok(SymExpr::zero(cx));
        }
        if let Some(balance) = self.balances.get(&address) {
            return Ok(balance.clone());
        }
        if self.inductive_balances
            && !self.created_accounts.contains(&address)
            && !is_inductive_system_account(address, executor)
        {
            return Ok(self.inductive_balance(cx, address));
        }
        let balance =
            executor.backend.basic(address)?.map_or(U256::ZERO, |account| account.balance);
        Ok(SymExpr::constant(cx, balance))
    }

    /// Returns the inductive pre-state balance of the account at `address`, which may stand for an
    /// address word.
    fn inductive_balance(&mut self, cx: &mut SymCx, address: Address) -> SymExpr {
        let symbol = cx.intern(&format!("inductive_balance_{address:?}"));
        let word = self.symbolic_word_for_address(address).or_else(|| {
            self.replay_symbolic_inductive_balances
                .get(&symbol)
                .and_then(|words| words.first().cloned())
        });
        if let Some(word) = word {
            return self.inductive_symbolic_balance(cx, address, word);
        }
        if !self.replay_inductive_balances.contains_key(&symbol) {
            let word = SymExpr::constant(cx, address_word(address));
            self.link_inductive_balance(cx, symbol, &word);
            let state = Arc::make_mut(&mut self.state);
            state.inductive_balance_accounts.insert(address);
            state.replay_inductive_balances.insert(symbol, address);
        }
        SymExpr::get_var(cx, symbol)
    }

    /// Returns the inductive pre-state balance of the account at `word`, which `representative`
    /// stands for.
    fn inductive_symbolic_balance(
        &mut self,
        cx: &mut SymCx,
        representative: Address,
        word: SymExpr,
    ) -> SymExpr {
        let symbol = cx.intern(&format!("inductive_balance_{representative:?}"));
        if !self.replay_symbolic_inductive_balances.contains_key(&symbol) {
            self.link_inductive_balance(cx, symbol, &word);
        }
        let state = Arc::make_mut(&mut self.state);
        let words = state.replay_symbolic_inductive_balances.entry(symbol).or_default();
        if !words.contains(&word) {
            words.push(word);
        }
        SymExpr::get_var(cx, symbol)
    }

    /// Gives the new inductive pre-state balance `symbol` of the account at `word` the value of
    /// each earlier one whose address word names the same account.
    fn link_inductive_balance(&mut self, cx: &mut SymCx, symbol: Symbol, word: &SymExpr) {
        let mut earlier = self
            .replay_inductive_balances
            .iter()
            .map(|(&symbol, &address)| (symbol, SymExpr::constant(cx, address_word(address))))
            .collect::<Vec<_>>();
        earlier.extend(
            self.replay_symbolic_inductive_balances
                .iter()
                .filter_map(|(&symbol, words)| Some((symbol, words.first()?.clone()))),
        );
        earlier.sort_unstable_by_key(|(symbol, _)| symbol.id());
        let balance = SymExpr::get_var(cx, symbol);
        let word = word.clone().address_operand(cx);
        for (other, other_word) in earlier {
            let other_word = other_word.address_operand(cx);
            let same = SymBoolExpr::eq(cx, word.clone(), other_word);
            if same.as_const() == Some(false) {
                continue;
            }
            let other = SymExpr::get_var(cx, other);
            let equal = SymBoolExpr::eq(cx, balance.clone(), other);
            let distinct = same.not(cx);
            self.account_constraints.push(SymBoolExpr::or(cx, vec![distinct, equal]));
        }
    }

    pub(crate) fn balance_word(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address_expr: SymExpr,
    ) -> Result<SymExpr, SymbolicError> {
        if self.symbolic_accounts {
            return self.equivalence_balance(cx, executor, &address_expr);
        }
        let word = self.canonical_alias_word(&address_expr).address_operand(cx);
        if word.as_const().is_none()
            && let Some(representative) = self.resolve_address(&word)
        {
            let mut balance = self.own_balance(cx, executor, representative)?;
            if self.created_accounts.contains(&representative) {
                return Ok(balance);
            }
            // An account with a balance of its own may be one the run came to know since.
            let mut accounts = self
                .balances
                .iter()
                .filter(|(account, _)| self.symbolic_word_for_address(**account).is_none())
                .map(|(account, balance)| (*account, balance.clone()))
                .collect::<Vec<_>>();
            accounts.sort_unstable_by_key(|(account, _)| *account);
            for (account, own) in accounts {
                let named = self.symbolic_address_condition(cx, &word, account);
                balance = SymExpr::ite(cx, named, own, balance);
            }
            return Ok(balance);
        }
        // The address of a representative account is made up, so no other word names it.
        let representative = word.representative_symbolic_address();
        if self.inductive_balances && self.resolve_address(&word).is_none() {
            self.inductive_symbolic_balance(cx, representative, word.clone());
        }
        self.select_symbolic_account(
            cx,
            executor,
            word,
            |world, address| world.has_balance(address),
            |world, cx, address| {
                if address == representative {
                    world.own_balance(cx, executor, address)
                } else {
                    world.balance_word_for_address(cx, executor, address)
                }
            },
        )
    }

    /// Returns the balance of the account at `word` in an equivalence check: what it started with,
    /// plus what the program and calls into unknown code changed it by.
    fn equivalence_balance(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        word: &SymExpr,
    ) -> Result<SymExpr, SymbolicError> {
        let word = self.canonical_alias_word(word).address_operand(cx);
        let initial = self.initial_balance(cx, &word);
        let change = self.balance_change(cx, &word);
        let balance = SymExpr::binop(cx, SymBinOp::Add, initial, change);
        let account =
            self.resolve_address(&word).unwrap_or_else(|| word.representative_symbolic_address());
        // A call already models how it changes its caller.
        if self.unknown_account_changes.iter().all(|(caller, _)| *caller == account) {
            return Ok(balance);
        }
        let change =
            self.unknown_code_value(cx, executor, word, account, |world, cx, _, _, account| {
                // Only its own code, which unknown code does not enter, spends the ether of an
                // account with known code.
                let change = if world.is_unknown_account(cx, executor, account)? {
                    UnknownChange::Any
                } else {
                    UnknownChange::Grows
                };
                let zero = SymExpr::zero(cx);
                Ok(world.unknown_account_word(cx, "balance_change", account, zero, change))
            })?;
        let balance = SymExpr::binop(cx, SymBinOp::Add, balance, change);
        self.account_constraints.push(below_ether_supply(cx, &balance));
        Ok(balance)
    }

    /// Returns the balance that the account at `word` has before an equivalence check. Words that
    /// name one account get one balance, that of the word read first, and side B lists the reads
    /// of side A first.
    fn initial_balance(&mut self, cx: &mut SymCx, word: &SymExpr) -> SymExpr {
        // A program may name the address that stands for a symbolic word, which is another account.
        let name = match word.as_const() {
            Some(address) => format!("balance_{:?}", word_to_address(address)),
            None => format!("balance_of_{:?}", word.representative_symbolic_address()),
        };
        let mut balance = SymExpr::var(cx, &name);
        self.account_constraints.push(below_ether_supply(cx, &balance));
        let idx = self.record_initial_balance(word, &balance);
        for (earlier_word, earlier) in self.initial_balances[..idx].iter().rev() {
            let same = SymBoolExpr::eq(cx, word.clone(), earlier_word.clone());
            balance = SymExpr::ite(cx, same, earlier.clone(), balance);
        }
        balance
    }

    /// Returns what the program of an equivalence check changed the balance of the account at
    /// `word` by, through any word that may name it.
    pub(crate) fn balance_change(&self, cx: &mut SymCx, word: &SymExpr) -> SymExpr {
        let mut total = SymExpr::zero(cx);
        for (changed, change) in &self.balance_changes {
            let same = SymBoolExpr::eq(cx, word.clone(), changed.clone());
            let zero = SymExpr::zero(cx);
            let change = SymExpr::ite(cx, same, change.clone(), zero);
            total = SymExpr::binop(cx, SymBinOp::Add, total, change);
        }
        total
    }

    /// Adds `value` to or subtracts it from the balance of the account at `word` in an
    /// equivalence check.
    pub(crate) fn change_balance(
        &mut self,
        cx: &mut SymCx,
        word: &SymExpr,
        op: SymBinOp,
        value: SymExpr,
    ) {
        if value.as_const() == Some(U256::ZERO) {
            return;
        }
        let word = self.canonical_alias_word(word).address_operand(cx);
        let zero = SymExpr::zero(cx);
        let changes = &mut Arc::make_mut(&mut self.state).balance_changes;
        let idx = changes.iter().position(|(changed, _)| *changed == word).unwrap_or_else(|| {
            changes.push((word, zero));
            changes.len() - 1
        });
        let change = &mut changes[idx].1;
        *change = SymExpr::binop(cx, op, change.clone(), value);
    }

    /// Sets the balance of the account at `address` to zero in an equivalence check.
    fn burn_balance(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
    ) -> Result<(), SymbolicError> {
        let word = self.word_for_address(cx, address).address_operand(cx);
        Arc::make_mut(&mut self.state).balance_changes.retain(|(changed, _)| *changed != word);
        let balance = self.equivalence_balance(cx, executor, &word)?;
        self.change_balance(cx, &word, SymBinOp::Sub, balance);
        Ok(())
    }

    /// Burns the ether that accounts of an equivalence check got after they self-destructed, which
    /// the end of the transaction deletes with them until Amsterdam (EIP-8246).
    pub(crate) fn burn_deleted_balances(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
    ) -> Result<(), SymbolicError> {
        if executor.spec_id < SpecId::AMSTERDAM {
            for address in self.pending_selfdestructs.clone() {
                self.burn_balance(cx, executor, address)?;
            }
        }
        Ok(())
    }

    /// Implements `SELFDESTRUCT` in an equivalence check. Until Amsterdam, an account that the
    /// transaction `deletes` loses its ether even when it is its own beneficiary (EIP-8246).
    pub(crate) fn equivalence_selfdestruct(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
        beneficiary: &SymExpr,
        deletes: bool,
    ) -> Result<(), SymbolicError> {
        let word = self.word_for_address(cx, address);
        let balance = self.equivalence_balance(cx, executor, &word)?;
        self.change_balance(cx, beneficiary, SymBinOp::Add, balance.clone());
        if deletes && executor.spec_id < SpecId::AMSTERDAM {
            self.burn_balance(cx, executor, address)?;
        } else {
            self.change_balance(cx, &word, SymBinOp::Sub, balance);
        }
        if deletes {
            Arc::make_mut(&mut self.state).pending_selfdestructs.insert(address);
        }
        Ok(())
    }

    pub(crate) fn set_balance_word(&mut self, address: Address, value: SymExpr) {
        let account_exists = !value.as_const().is_some_and(|value| value.is_zero());
        let state = Arc::make_mut(&mut self.state);
        state.balances.insert(address, value);
        if account_exists {
            state.existing_accounts.insert(address);
            state.destroyed_accounts.remove(&address);
        }
    }

    /// Moves `value` from `from` to `to`, saturating the recipient's balance at `U256::MAX` when
    /// `saturate` is set and wrapping it otherwise.
    pub(crate) fn transfer(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        from: Address,
        to: Address,
        value: SymExpr,
        saturate: bool,
    ) -> Result<(), SymbolicError> {
        if from == to || value.as_const().is_some_and(|value| value.is_zero()) {
            return Ok(());
        }
        if self.symbolic_accounts {
            let from = self.word_for_address(cx, from);
            let to = self.word_for_address(cx, to);
            self.change_balance(cx, &from, SymBinOp::Sub, value.clone());
            self.change_balance(cx, &to, SymBinOp::Add, value);
            return Ok(());
        }
        let from_balance = self.balance_word_for_address(cx, executor, from)?;
        let to_balance = self.balance_word_for_address(cx, executor, to)?;
        let from_balance = SymExpr::binop(cx, SymBinOp::Sub, from_balance, value.clone());
        let to_balance = if saturate {
            SymMemory::saturating_add_word(cx, to_balance, value)
        } else {
            SymExpr::binop(cx, SymBinOp::Add, to_balance, value)
        };
        self.set_balance_word(from, from_balance);
        self.set_balance_word(to, to_balance);
        Ok(())
    }

    pub(crate) fn nonce(
        &mut self,
        executor: &ExecutorView<'_>,
        address: Address,
    ) -> Result<u64, SymbolicError> {
        self.record_state_read(address);
        if let Some(word) = self.symbolic_nonces.get(&address) {
            return word.as_const().and_then(|v| u64::try_from(v).ok()).ok_or(
                SymbolicError::Unsupported(
                    "concrete nonce required under symbolic inductive pre-state",
                ),
            );
        }
        if let Some(nonce) = self.nonces.get(&address) {
            return Ok(*nonce);
        }
        if self.destroyed_accounts.contains(&address) {
            return Ok(0);
        }
        if self.inductive_nonces
            && !self.created_accounts.contains(&address)
            && !is_inductive_system_account(address, executor)
        {
            return Err(SymbolicError::Unsupported(
                "concrete nonce required under symbolic inductive pre-state",
            ));
        }
        executor.backend.basic(address).map(|account| account.map_or(0, |account| account.nonce))
    }

    pub(crate) fn nonce_word_for_address(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
    ) -> Result<SymExpr, SymbolicError> {
        self.record_state_read(address);
        if self.destroyed_accounts.contains(&address) {
            return Ok(SymExpr::zero(cx));
        }
        if let Some(word) = self.symbolic_nonces.get(&address) {
            return Ok(word.clone());
        }
        if let Some(&nonce) = self.nonces.get(&address) {
            return Ok(SymExpr::constant(cx, U256::from(nonce)));
        }
        if self.inductive_nonces
            && !self.created_accounts.contains(&address)
            && !is_inductive_system_account(address, executor)
        {
            return Ok(self.inductive_nonce(cx, address));
        }
        let nonce = executor.backend.basic(address)?.map_or(0, |account| account.nonce);
        Ok(SymExpr::constant(cx, U256::from(nonce)))
    }

    /// Returns the inductive pre-state nonce of the account at `address`, which may stand for an
    /// address word.
    fn inductive_nonce(&mut self, cx: &mut SymCx, address: Address) -> SymExpr {
        let symbol = cx.intern(&format!("inductive_nonce_{address:?}"));
        let word = self.symbolic_word_for_address(address).or_else(|| {
            self.replay_symbolic_inductive_nonces
                .get(&symbol)
                .and_then(|words| words.first().cloned())
        });
        if let Some(word) = word {
            return self.inductive_symbolic_nonce(cx, address, word);
        }
        if !self.replay_inductive_nonces.contains_key(&symbol) {
            let expr = SymExpr::get_var(cx, symbol);
            self.account_constraints.push(SymBoolExpr::cmp_word_const(
                cx,
                SymCmpOp::Ule,
                &expr,
                U256::from(u64::MAX),
            ));
            let word = SymExpr::constant(cx, address_word(address));
            self.link_inductive_nonce(cx, symbol, &word);
            let state = Arc::make_mut(&mut self.state);
            state.inductive_nonce_accounts.insert(address);
            state.replay_inductive_nonces.insert(symbol, address);
        }
        SymExpr::get_var(cx, symbol)
    }

    /// Returns the inductive pre-state nonce of the account at `word`, which `representative`
    /// stands for.
    fn inductive_symbolic_nonce(
        &mut self,
        cx: &mut SymCx,
        representative: Address,
        word: SymExpr,
    ) -> SymExpr {
        let symbol = cx.intern(&format!("inductive_nonce_{representative:?}"));
        if !self.replay_symbolic_inductive_nonces.contains_key(&symbol) {
            let expr = SymExpr::get_var(cx, symbol);
            self.account_constraints.push(SymBoolExpr::cmp_word_const(
                cx,
                SymCmpOp::Ule,
                &expr,
                U256::from(u64::MAX),
            ));
            self.link_inductive_nonce(cx, symbol, &word);
        }
        let state = Arc::make_mut(&mut self.state);
        let words = state.replay_symbolic_inductive_nonces.entry(symbol).or_default();
        if !words.contains(&word) {
            words.push(word);
        }
        SymExpr::get_var(cx, symbol)
    }

    /// Gives the new inductive pre-state nonce `symbol` of the account at `word` the value of
    /// each earlier one whose address word names the same account.
    fn link_inductive_nonce(&mut self, cx: &mut SymCx, symbol: Symbol, word: &SymExpr) {
        let mut earlier = self
            .replay_inductive_nonces
            .iter()
            .map(|(&symbol, &address)| (symbol, SymExpr::constant(cx, address_word(address))))
            .collect::<Vec<_>>();
        earlier.extend(
            self.replay_symbolic_inductive_nonces
                .iter()
                .filter_map(|(&symbol, words)| Some((symbol, words.first()?.clone()))),
        );
        earlier.sort_unstable_by_key(|(symbol, _)| symbol.id());
        let nonce = SymExpr::get_var(cx, symbol);
        let word = word.clone().address_operand(cx);
        for (other, other_word) in earlier {
            let other_word = other_word.address_operand(cx);
            let same = SymBoolExpr::eq(cx, word.clone(), other_word);
            if same.as_const() == Some(false) {
                continue;
            }
            let other = SymExpr::get_var(cx, other);
            let equal = SymBoolExpr::eq(cx, nonce.clone(), other);
            let distinct = same.not(cx);
            self.account_constraints.push(SymBoolExpr::or(cx, vec![distinct, equal]));
        }
    }

    pub(crate) fn nonce_word(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address_expr: SymExpr,
    ) -> Result<SymExpr, SymbolicError> {
        let address_expr = self.canonical_alias_word(&address_expr).address_operand(cx);
        if self.inductive_nonces && self.resolve_address(&address_expr).is_none() {
            let representative = address_expr.representative_symbolic_address();
            self.inductive_symbolic_nonce(cx, representative, address_expr.clone());
        }
        self.select_symbolic_account(
            cx,
            executor,
            address_expr,
            |world, address| {
                world.nonces.contains_key(&address)
                    || world.symbolic_nonces.contains_key(&address)
                    || world.inductive_nonce_accounts.contains(&address)
            },
            |world, cx, address| world.nonce_word_for_address(cx, executor, address),
        )
    }

    pub(crate) fn set_nonce(&mut self, address: Address, nonce: u64) {
        let state = Arc::make_mut(&mut self.state);
        state.symbolic_nonces.remove(&address);
        state.nonces.insert(address, nonce);
        if nonce != 0 {
            state.existing_accounts.insert(address);
            state.destroyed_accounts.remove(&address);
        }
    }

    pub(crate) fn set_symbolic_nonce(&mut self, address: Address, value: SymExpr) {
        if let Some(nonce) = value.as_const().and_then(|v| u64::try_from(v).ok()) {
            self.set_nonce(address, nonce);
            return;
        }
        let state = Arc::make_mut(&mut self.state);
        state.nonces.remove(&address);
        state.symbolic_nonces.insert(address, value);
        state.existing_accounts.insert(address);
        state.destroyed_accounts.remove(&address);
    }

    pub(crate) fn increment_nonce(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
    ) -> Result<(), SymbolicError> {
        if self.inductive_nonces || self.symbolic_nonces.contains_key(&address) {
            let current = self.nonce_word_for_address(cx, executor, address)?;
            let max = SymExpr::constant(cx, U256::from(u64::MAX));
            let at_max = SymBoolExpr::eq(cx, current.clone(), max.clone());
            let one = SymExpr::one(cx);
            let next = SymExpr::binop(cx, SymBinOp::Add, current, one);
            let saturated = SymExpr::ite(cx, at_max, max, next);
            self.set_symbolic_nonce(address, saturated);
            return Ok(());
        }
        let nonce = self.nonce(executor, address)?;
        self.set_nonce(address, nonce.saturating_add(1));
        Ok(())
    }

    pub(crate) fn has_code_or_nonce(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
    ) -> Result<bool, SymbolicError> {
        if self.destroyed_accounts.contains(&address) {
            return Ok(false);
        }
        Ok(!self.extcode(cx, executor, address)?.is_empty() || self.nonce(executor, address)? != 0)
    }

    /// Returns the condition under which the account at the address `word`, which `account` stands
    /// for, has code or a nonce that an equivalence check does not know.
    ///
    /// `word` is the address of a creation. Since it is a hash, it is assumed to name no account
    /// whose code is known from before the run.
    pub(crate) fn has_unknown_code_or_nonce(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        word: SymExpr,
        account: Address,
    ) -> Result<SymBoolExpr, SymbolicError> {
        if !self.is_unknown_account(cx, executor, account)? {
            return Ok(SymBoolExpr::constant(cx, false));
        }
        let word = word.address_operand(cx);
        for &known in &executor.account_addresses {
            let same = SymBoolExpr::eq_word_const(cx, &word, address_word(known));
            if same.as_const() != Some(false) && !self.is_unknown_account(cx, executor, known)? {
                self.account_constraints.push(same.not(cx));
            }
        }
        let size = self.unknown_code_value(
            cx,
            executor,
            word.clone(),
            account,
            Self::unknown_codesize_raw,
        )?;
        let nonce =
            self.unknown_code_value(cx, executor, word, account, |world, cx, _, word, account| {
                Ok(world.unknown_nonce_raw(cx, word, account))
            })?;
        let no_code = SymBoolExpr::eq_word_const(cx, &size, U256::ZERO);
        let no_nonce = SymBoolExpr::eq_word_const(cx, &nonce, U256::ZERO);
        Ok(SymBoolExpr::and(cx, vec![no_code, no_nonce]).not(cx))
    }

    pub(crate) fn install_code(&mut self, address: Address, code: SymCode) {
        let state = Arc::make_mut(&mut self.state);
        state.code_cache.insert(address, code);
        state.written_code.insert(address);
        state.code_write_history.insert(address);
        state.existing_accounts.insert(address);
        state.destroyed_accounts.remove(&address);
    }

    /// Implements legacy `SELFDESTRUCT` semantics: the balance moves at once, and the account
    /// is deleted when the running transaction ends, also for a call that ran as its own
    /// transaction, as Forge does.
    pub(crate) fn selfdestruct_legacy(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
        beneficiary: Address,
    ) -> Result<(), SymbolicError> {
        // A contract that is its own beneficiary burns its balance until Amsterdam (EIP-8246).
        let burns_own = executor.spec_id < SpecId::AMSTERDAM;
        self.send_selfdestruct_balance(cx, executor, address, beneficiary, burns_own)?;
        Arc::make_mut(&mut self.state).pending_selfdestructs.insert(address);
        Ok(())
    }

    /// Implements Cancun+ `SELFDESTRUCT` semantics for accounts not created in the current tx.
    pub(crate) fn selfdestruct_cancun_existing(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
        beneficiary: Address,
    ) -> Result<(), SymbolicError> {
        self.send_selfdestruct_balance(cx, executor, address, beneficiary, false)
    }

    /// Moves the balance of a self-destructing `address` to `beneficiary`. Where the two are the
    /// same account, as a symbolic address may make them, it stays, or is burned if `burns_own`.
    fn send_selfdestruct_balance(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
        beneficiary: Address,
        burns_own: bool,
    ) -> Result<(), SymbolicError> {
        let balance = self.balance_word_for_address(cx, executor, address)?;
        let zero = SymExpr::zero(cx);
        let own = if burns_own { zero.clone() } else { balance.clone() };
        if beneficiary == address || balance.as_const().is_some_and(|value| value.is_zero()) {
            // Forge touches the beneficiary even if it gets nothing, but an isolated call only
            // keeps the accounts that it changed.
            if self.caller_transaction.is_none() {
                self.record_state_read(beneficiary);
            }
            self.set_balance_word(address, own);
            return Ok(());
        }
        let same = self.same_free_account(cx, address, beneficiary);
        let beneficiary_balance = self.balance_word_for_address(cx, executor, beneficiary)?;
        // Symbolic balances are treated as possibly non-zero, matching transfer's
        // account-existence approximation.
        let beneficiary_balance = SymMemory::saturating_add_word(cx, beneficiary_balance, balance);
        let beneficiary_balance = SymExpr::ite(cx, same.clone(), own.clone(), beneficiary_balance);
        self.set_balance_word(beneficiary, beneficiary_balance);
        let balance = SymExpr::ite(cx, same, own, zero);
        self.set_balance_word(address, balance);
        Ok(())
    }

    pub(crate) fn extcode(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
    ) -> Result<SymCode, SymbolicError> {
        self.check_legacy_failed_account(address);
        if self.destroyed_accounts.contains(&address) {
            return Ok(SymCode::empty(cx));
        }
        if let Some(code) = self.code_cache.get(&address) {
            return Ok(code.clone());
        }
        let account = executor
            .backend
            .basic(address)?
            .filter(|info| !self.ignores_backend_cheatcode_info(address, Some(info)));
        if let Some(account) = account.as_ref()
            && (account.nonce != 0
                || !account.balance.is_zero()
                || account.code.as_ref().is_some_and(|code| !code.is_empty()))
        {
            Arc::make_mut(&mut self.state).existing_accounts.insert(address);
        }
        if !self.symbolic_accounts
            && address == CHEATCODE_ADDRESS
            && account.as_ref().is_none_or(|account| account.code.is_none())
        {
            let code = SymCode::concrete(cx, vec![0]);
            Arc::make_mut(&mut self.state).code_cache.insert(address, code.clone());
            return Ok(code);
        }
        let bytecode = account.as_ref().and_then(|account| account.code.as_ref());
        if let Some(origin) = self.origin_word.clone()
            && let Some(bytecode) = bytecode
            && !is_valid_origin_code(executor.spec_id, bytecode)
        {
            let origin = origin.address_operand(cx);
            let target = SymExpr::constant(cx, address_word(address));
            self.account_constraints.push(SymBoolExpr::eq(cx, origin, target).not(cx));
        }
        let code = bytecode
            .map(|bytecode| SymCode::from_bytecode(cx, bytecode))
            .unwrap_or_else(|| SymCode::empty(cx));
        Arc::make_mut(&mut self.state).code_cache.insert(address, code.clone());
        Ok(code)
    }

    /// Runs `read` on `representative`, the placeholder account of the free address `word`. It is
    /// not an account the run knows, so the empty code that `read` may cache for it is dropped. So
    /// are the values of its slots, where the account that the word names may hold others.
    fn read_placeholder<T>(
        &mut self,
        executor: &ExecutorView<'_>,
        word: &SymExpr,
        representative: Address,
        read: impl FnOnce(&mut Self) -> T,
    ) -> T {
        if executor.active_fork_id.is_some()
            && word.address_keccak().is_some()
            && !self.hashed_placeholders.contains(word)
        {
            Arc::make_mut(&mut self.state).hashed_placeholders.insert(word.clone());
        }
        let cached = self.code_cache.contains_key(&representative);
        let value = read(self);
        if !cached && self.code_cache.contains_key(&representative) {
            Arc::make_mut(&mut self.state).code_cache.remove(&representative);
        }
        let slots = (representative, U256::ZERO)..=(representative, U256::MAX);
        if self.fixed_key_base_reads.range(slots.clone()).next().is_some() {
            let reads = &mut Arc::make_mut(&mut self.state).fixed_key_base_reads;
            reads.extract_if(slots, |_, _| true).for_each(drop);
        }
        value
    }

    /// Returns whether the EIP-2935 history contract holds its code, which is when Forge's
    /// `vm.roll` and `vm.setBlockhash` write its storage.
    pub(crate) fn has_eip2935_history(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
    ) -> Result<bool, SymbolicError> {
        let code = self.extcode(cx, executor, HISTORY_STORAGE_ADDRESS)?;
        let bytes = code.bytes();
        if let Some(code) = bytes.as_concrete_slice() {
            return Ok(code == &HISTORY_STORAGE_CODE[..]);
        }
        // Symbolic code that is shorter or has a fixed byte that differs, such as a delegation to a
        // symbolic address, is not the history contract.
        let differs = bytes.len() < HISTORY_STORAGE_CODE.len()
            || HISTORY_STORAGE_CODE.iter().enumerate().any(|(offset, expected)| {
                bytes.byte(cx, offset).as_const().is_some_and(|byte| byte != U256::from(*expected))
            });
        if differs {
            return Ok(false);
        }
        Err(SymbolicError::Unsupported("symbolic EIP-2935 history code"))
    }

    /// Zeroes the EIP-2935 history ring as Forge does when local code replaces the history
    /// contract, returning `false` when a ring slot may hold a value the world cannot name, such as
    /// one written at a symbolic key or drawn from arbitrary storage.
    pub(crate) fn clear_eip2935_ring(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
    ) -> Result<bool, SymbolicError> {
        if self.arbitrary_storage_all
            || self.arbitrary_storage_accounts.contains_key(&HISTORY_STORAGE_ADDRESS)
            || self.arbitrary_storage_copies.contains_key(&HISTORY_STORAGE_ADDRESS)
        {
            return Ok(false);
        }
        let window = U256::from(HISTORY_SERVE_WINDOW);
        let mut slots = BTreeSet::new();
        for key in self.storage_write_keys(HISTORY_STORAGE_ADDRESS) {
            match key.as_const() {
                Some(slot) if slot < window => {
                    slots.insert(slot);
                }
                Some(_) => {}
                None => return Ok(false),
            }
        }
        for slot in 0..HISTORY_SERVE_WINDOW {
            let slot = U256::from(slot);
            let value = executor.backend.storage(HISTORY_STORAGE_ADDRESS, slot)?;
            if !value.is_zero() {
                slots.insert(slot);
            }
        }
        for slot in slots {
            let key = SymExpr::constant(cx, slot);
            let zero = SymExpr::zero(cx);
            self.sstore(HISTORY_STORAGE_ADDRESS, key, zero);
        }
        Ok(true)
    }

    /// Marks EIP-2935 history storage as holding values the world does not model.
    pub(crate) fn mark_eip2935_history_unknown(&mut self) {
        Arc::make_mut(&mut self.state).eip2935_history_unknown = true;
    }

    pub(crate) fn take_account_constraints(&mut self) -> Vec<SymBoolExpr> {
        std::mem::take(&mut self.account_constraints)
    }

    pub(crate) fn symbolic_code_accounts(&self) -> Vec<(SymExpr, Address)> {
        self.symbolic_code_accounts.clone()
    }

    pub(crate) fn has_symbolic_codehash(&self, account: Address) -> bool {
        self.symbolic_codehash_accounts.contains(&account)
    }

    pub(crate) fn initial_balances(&self) -> Vec<(SymExpr, SymExpr)> {
        self.initial_balances.clone()
    }

    fn record_initial_balance(&mut self, word: &SymExpr, balance: &SymExpr) -> usize {
        if let Some(idx) = self.initial_balances.iter().position(|(_, known)| known == balance) {
            return idx;
        }
        let state = Arc::make_mut(&mut self.state);
        state.initial_balances.push((word.clone(), balance.clone()));
        state.initial_balances.len() - 1
    }

    pub(crate) fn record_symbolic_code_account(
        &mut self,
        word: SymExpr,
        account: Address,
    ) -> usize {
        if let Some(idx) =
            self.symbolic_code_accounts.iter().position(|(existing_word, existing_account)| {
                *existing_account == account || *existing_word == word
            })
        {
            return idx;
        }
        let state = Arc::make_mut(&mut self.state);
        state.symbolic_code_accounts.push((word, account));
        state.symbolic_code_accounts.len() - 1
    }

    /// Records a state-changing call into unknown code by `caller`, which may deploy code and
    /// change nonces and balances of unknown accounts.
    pub(crate) fn record_unknown_account_change(&mut self, caller: Address, after: SymExpr) {
        Arc::make_mut(&mut self.state).unknown_account_changes.push((caller, after));
    }

    /// Returns the abstract state of unknown accounts, advanced by each state-changing call into
    /// unknown code. Transfers do not advance it, as the balances here track them.
    pub(crate) fn unknown_world(&self, cx: &mut SymCx) -> SymExpr {
        match self.unknown_account_changes.last() {
            Some((_, world)) => world.clone(),
            None => SymExpr::var(cx, "unknown_world_0"),
        }
    }

    /// Returns the symbol for property `name` of `account` while unknown accounts are in the
    /// state `world`.
    pub(crate) fn unknown_account_symbol(
        cx: &mut SymCx,
        name: &str,
        account: Address,
        world: &SymExpr,
    ) -> SymExpr {
        let world = cx.symbol_name(world.kind().get_var().expect("account state is a symbol"));
        let name = format!("{name}_{account:?}_{world}");
        SymExpr::var(cx, &name)
    }

    /// Returns property `name` of `account`, which starts as `initial` and may `change` with each
    /// state-changing call into unknown code that changes unknown accounts.
    fn unknown_account_word(
        &mut self,
        cx: &mut SymCx,
        name: &str,
        account: Address,
        initial: SymExpr,
        change: UnknownChange,
    ) -> SymExpr {
        if self.unknown_account_changes.is_empty() {
            return initial;
        }
        let mut word = initial;
        let fixed_by = match change {
            UnknownChange::WhileZero(name) => Some(name),
            UnknownChange::Any | UnknownChange::Grows => None,
        };
        let mut fixed = fixed_by.map(|name| SymExpr::var(cx, &format!("{name}_{account:?}")));
        let mut before = SymExpr::var(cx, "unknown_world_0");
        for (caller, after) in self.unknown_account_changes.clone() {
            // The call already models how it changes its caller.
            if caller != account {
                let next = Self::unknown_account_symbol(cx, name, account, &after);
                let mut may_change = SymBoolExpr::eq(cx, before, after.clone()).not(cx);
                if let Some(fixed) = &fixed {
                    let absent = SymBoolExpr::eq_word_const(cx, fixed, U256::ZERO);
                    may_change = SymBoolExpr::and(cx, vec![may_change, absent]);
                }
                if matches!(change, UnknownChange::Grows) {
                    let grows = SymBoolExpr::cmp(cx, SymCmpOp::Ule, word.clone(), next.clone());
                    self.account_constraints.push(grows);
                    self.account_constraints.push(below_ether_supply(cx, &next));
                }
                let same = SymBoolExpr::eq(cx, next.clone(), word);
                self.account_constraints.push(SymBoolExpr::or(cx, vec![may_change, same]));
                word = next;
                fixed =
                    fixed_by.map(|name| Self::unknown_account_symbol(cx, name, account, &after));
            }
            before = after;
        }
        word
    }

    /// Returns [`Self::unknown_account_word`] for a property of the code of `account`. Without code
    /// it can only get some if its nonce is zero, as contract creation fails otherwise.
    fn unknown_code_word(
        &mut self,
        cx: &mut SymCx,
        name: &str,
        word: &SymExpr,
        account: Address,
        initial: SymExpr,
    ) -> SymExpr {
        let has_nonce = self
            .non_empty_nonce_words
            .clone()
            .into_iter()
            .map(|active| {
                let active = active.address_operand(cx);
                SymBoolExpr::eq(cx, word.clone(), active)
            })
            .collect();
        let has_nonce = SymBoolExpr::or(cx, has_nonce);
        if has_nonce.as_const() == Some(true) {
            return initial;
        }
        let current = self.unknown_account_word(
            cx,
            name,
            account,
            initial.clone(),
            UnknownChange::WhileZero("codesize"),
        );
        if current != initial && has_nonce.as_const() != Some(false) {
            let no_nonce = has_nonce.not(cx);
            let same = SymBoolExpr::eq(cx, current.clone(), initial);
            self.account_constraints.push(SymBoolExpr::or(cx, vec![no_nonce, same]));
        }
        current
    }

    fn unknown_codesize_raw(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        word: &SymExpr,
        account: Address,
    ) -> Result<SymExpr, SymbolicError> {
        let size = SymExpr::var(cx, &format!("codesize_{account:?}"));
        let size = self.unknown_code_word(cx, "codesize", word, account, size);
        if let Some(max) = executor.max_symbolic_code_size() {
            self.account_constraints.push(SymBoolExpr::cmp_word_const(
                cx,
                SymCmpOp::Ule,
                &size,
                U256::from(max),
            ));
        }
        if let Some(origin) = self.origin_word.clone() {
            let origin = origin.address_operand(cx);
            let is_origin = SymBoolExpr::eq(cx, word.clone(), origin);
            if is_origin.as_const() != Some(false) {
                let not_origin = is_origin.not(cx);
                let no_code = SymBoolExpr::eq_word_const(cx, &size, U256::ZERO);
                let valid_origin_size = if executor.spec_id >= SpecId::PRAGUE {
                    let eip7702_len =
                        SymBoolExpr::eq_word_const(cx, &size, U256::from(EIP7702_BYTECODE_LEN));
                    SymBoolExpr::or(cx, vec![no_code, eip7702_len])
                } else {
                    no_code
                };
                self.account_constraints
                    .push(SymBoolExpr::or(cx, vec![not_origin, valid_origin_size]));
            }
        }
        Ok(size)
    }

    fn unknown_codehash_raw(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        word: &SymExpr,
        account: Address,
        current_balance: &SymExpr,
    ) -> Result<SymExpr, SymbolicError> {
        Arc::make_mut(&mut self.state).symbolic_codehash_accounts.insert(account);
        let size = self.unknown_codesize_raw(cx, executor, word, account)?;
        let empty_hash = keccak_word(cx, Vec::new());
        let non_empty_hash = SymExpr::var(cx, &format!("codehash_{account:?}"));
        let non_empty_hash = self.unknown_code_word(cx, "codehash", word, account, non_empty_hash);
        let non_zero = SymBoolExpr::eq_word_const(cx, &non_empty_hash, U256::ZERO).not(cx);
        let non_empty = SymBoolExpr::eq(cx, non_empty_hash.clone(), empty_hash.clone()).not(cx);
        self.account_constraints.push(non_zero);
        self.account_constraints.push(non_empty);
        let nonce = self.unknown_nonce_raw(cx, word, account);
        let zero_nonce = SymBoolExpr::eq_word_const(cx, &nonce, U256::ZERO);
        let zero_balance = SymBoolExpr::eq_word_const(cx, current_balance, U256::ZERO);
        let empty_account = SymBoolExpr::and(cx, vec![zero_balance, zero_nonce]);
        let zero = SymExpr::zero(cx);
        let empty_code_hash = SymExpr::ite(cx, empty_account, zero, empty_hash);
        let no_code = SymBoolExpr::eq_word_const(cx, &size, U256::ZERO);
        Ok(SymExpr::ite(cx, no_code, empty_code_hash, non_empty_hash))
    }

    /// Returns the nonce of an unknown account, which is not zero for the sender and the origin.
    fn unknown_nonce_raw(&mut self, cx: &mut SymCx, word: &SymExpr, account: Address) -> SymExpr {
        let nonce = self.nonces.get(&account).copied().unwrap_or_default();
        if nonce != 0 {
            SymExpr::constant(cx, U256::from(nonce))
        } else {
            let nonce = SymExpr::var(cx, &format!("nonce_{account:?}"));
            let change = UnknownChange::WhileZero("nonce");
            let nonce = self.unknown_account_word(cx, "nonce", account, nonce, change);
            self.account_constraints.push(SymBoolExpr::cmp_word_const(
                cx,
                SymCmpOp::Ult,
                &nonce,
                U256::from(u64::MAX),
            ));
            let nonzero_nonce = SymBoolExpr::eq_word_const(cx, &nonce, U256::ZERO).not(cx);
            for active in self.non_empty_nonce_words.clone() {
                let active = active.address_operand(cx);
                let same = SymBoolExpr::eq(cx, word.clone(), active);
                if same.as_const() != Some(false) {
                    let not_same = same.not(cx);
                    self.account_constraints
                        .push(SymBoolExpr::or(cx, vec![not_same, nonzero_nonce.clone()]));
                }
            }
            nonce
        }
    }

    fn unknown_code_value(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        word: SymExpr,
        account: Address,
        mut raw_for: impl FnMut(
            &mut Self,
            &mut SymCx,
            &ExecutorView<'_>,
            &SymExpr,
            Address,
        ) -> Result<SymExpr, SymbolicError>,
    ) -> Result<SymExpr, SymbolicError> {
        let idx = self.record_symbolic_code_account(word.clone(), account);
        let canonical_account = self.symbolic_code_accounts[idx].1;
        let earlier = self.symbolic_code_accounts[..idx].to_vec();
        let mut result = raw_for(self, cx, executor, &word, canonical_account)?;
        for (earlier_word, earlier_account) in earlier.into_iter().rev() {
            let same = SymBoolExpr::eq(cx, word.clone(), earlier_word.clone());
            if same.as_const() != Some(false) {
                let earlier_value = raw_for(self, cx, executor, &earlier_word, earlier_account)?;
                result = SymExpr::ite(cx, same, earlier_value, result);
            }
        }
        Ok(result)
    }

    /// Returns the concrete accounts whose code is known (not unknown symbolic code), in address
    /// order, including active precompiles.
    fn known_code_addresses(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
    ) -> Result<Vec<Address>, SymbolicError> {
        let mut candidates = self
            .code_cache
            .keys()
            .chain(&self.written_code)
            .chain(&self.created_accounts)
            .chain(&self.destroyed_accounts)
            .chain(&executor.account_addresses)
            .copied()
            .filter(|address| {
                self.symbolic_word_for_address(*address).is_none()
                    || self.written_code.contains(address)
            })
            .collect::<Vec<_>>();
        candidates.sort_unstable();
        candidates.dedup();
        let mut known = Vec::new();
        for address in candidates {
            if !self.is_unknown_account(cx, executor, address)? {
                known.push(address);
            }
        }
        known.extend(&executor.precompile_addresses);
        known.sort_unstable();
        known.dedup();
        Ok(known)
    }

    /// Selects a code property (`EXTCODESIZE` or `EXTCODEHASH`) for `address_expr`.
    ///
    /// Under `symbolic_accounts`, active precompiles and known accounts keep their concrete code
    /// properties even when `address_expr` is symbolic or aliased without written code, while
    /// unknown accounts share congruent bounded `codesize_*` and `codehash_*` symbols.
    fn select_symbolic_code_account(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address_expr: SymExpr,
        mut known_for: impl FnMut(
            &mut Self,
            &mut SymCx,
            &ExecutorView<'_>,
            Address,
        ) -> Result<SymExpr, SymbolicError>,
        unknown_raw_for: impl FnMut(
            &mut Self,
            &mut SymCx,
            &ExecutorView<'_>,
            &SymExpr,
            Address,
        ) -> Result<SymExpr, SymbolicError>,
    ) -> Result<SymExpr, SymbolicError> {
        if !self.symbolic_accounts {
            return self.select_symbolic_account(
                cx,
                executor,
                address_expr,
                |world, address| {
                    world.written_code.contains(&address)
                        || world.has_nonce(address)
                        || world.has_symbolic_nonce(address)
                },
                |world, cx, address| known_for(world, cx, executor, address),
            );
        }

        let address_expr = address_expr.address_operand(cx);
        // A fixed address without known code may name a contract that the run created at a symbolic
        // address, so it goes through the accounts below like a symbolic one.
        if let Some(word) = address_expr.as_const() {
            let address = word_to_address(word);
            if !self.is_unknown_account(cx, executor, address)? {
                return known_for(self, cx, executor, address);
            }
        }
        if self.alias_has_code(&address_expr)
            && let Some(address) = self.resolve_address(&address_expr)
        {
            return known_for(self, cx, executor, address);
        }

        let default_account = self
            .resolve_address(&address_expr)
            .unwrap_or_else(|| address_expr.representative_symbolic_address());
        let mut result = if self.is_unknown_account(cx, executor, default_account)? {
            self.unknown_code_value(
                cx,
                executor,
                address_expr.clone(),
                default_account,
                unknown_raw_for,
            )?
        } else {
            known_for(self, cx, executor, default_account)?
        };
        for address in self.known_code_addresses(cx, executor)? {
            let condition = self.symbolic_address_condition(cx, &address_expr, address);
            if condition.as_const() == Some(false) {
                continue;
            }
            let was_read = self.state_reads.contains(&address);
            let outer = self.symbolic_account_guard.replace(condition.clone());
            let value = known_for(self, cx, executor, address);
            self.symbolic_account_guard = outer;
            if !was_read && self.state_reads.contains(&address) {
                Arc::make_mut(&mut self.state).state_reads.remove(&address);
            }
            result = SymExpr::ite(cx, condition, value?, result);
        }
        Ok(result)
    }

    /// Returns the code hash of the known account at `address`, which `word` names.
    fn extcode_hash_for_address(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
        word: SymExpr,
    ) -> Result<SymExpr, SymbolicError> {
        // Cheatcode accounts keep Forge's fixed code hash, not the hash of their stub code,
        // until `vm.etch` or a self-destruct writes their code.
        if !self.symbolic_accounts
            && (address == CHEATCODE_ADDRESS || address == SYMBOLIC_VM_COMPAT_ADDRESS)
            && !self.written_code.contains(&address)
            && let Some(account) = executor.backend.basic(address)?
        {
            return Ok(SymExpr::constant(cx, account.code_hash.into()));
        }
        if self.destroyed_accounts.contains(&address) {
            return Ok(SymExpr::zero(cx));
        }
        let code = self.extcode(cx, executor, address)?;
        let bytes = code.read_byte_exprs(cx, 0, code.len());
        let hash = keccak_word(cx, bytes);
        if !code.is_empty() {
            return Ok(hash);
        }
        if self.inductive_nonces || self.symbolic_nonces.contains_key(&address) {
            let nonce = self.nonce_word_for_address(cx, executor, address)?;
            let balance = self.balance_word(cx, executor, word)?;
            let zero_nonce = SymBoolExpr::eq_word_const(cx, &nonce, U256::ZERO);
            let zero_balance = SymBoolExpr::eq_word_const(cx, &balance, U256::ZERO);
            let empty = SymBoolExpr::and(cx, vec![zero_nonce, zero_balance]);
            let zero = SymExpr::zero(cx);
            return Ok(SymExpr::ite(cx, empty, zero, hash));
        }
        if self.nonce(executor, address)? != 0 {
            return Ok(hash);
        }
        // EIP-161: without code or a nonce, the account exists only while it has a balance.
        let balance = self.balance_word(cx, executor, word)?;
        let empty = SymBoolExpr::eq_word_const(cx, &balance, U256::ZERO);
        let zero = SymExpr::zero(cx);
        Ok(SymExpr::ite(cx, empty, zero, hash))
    }

    /// Returns the concrete code size of a known account.
    fn extcode_size_for_address(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
    ) -> Result<SymExpr, SymbolicError> {
        let len = self.extcode(cx, executor, address)?.len();
        Ok(SymExpr::constant(cx, U256::from(len)))
    }

    pub(crate) fn extcode_size_word(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address_expr: SymExpr,
    ) -> Result<SymExpr, SymbolicError> {
        // Like halmos, a query that names the empty compatibility address sees one byte of code,
        // so Solidity's code-size check lets calls to it through. Forge leaves it empty, so a
        // symbolic address that may denote it does not.
        if !self.symbolic_accounts
            && address_expr.clone().address_operand(cx).as_const()
                == Some(address_word(SYMBOLIC_VM_COMPAT_ADDRESS))
            && self.extcode(cx, executor, SYMBOLIC_VM_COMPAT_ADDRESS)?.is_empty()
        {
            return Ok(SymExpr::constant(cx, U256::ONE));
        }
        self.select_symbolic_code_account(
            cx,
            executor,
            address_expr,
            Self::extcode_size_for_address,
            Self::unknown_codesize_raw,
        )
    }

    pub(crate) fn extcode_hash_word(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address_expr: SymExpr,
    ) -> Result<SymExpr, SymbolicError> {
        let queried = address_expr.clone().address_operand(cx);
        let canonical = self.canonical_alias_word(&queried).address_operand(cx);
        let own_account = match self.resolve_address(&canonical) {
            Some(account) => account,
            None => {
                let representative = canonical.representative_symbolic_address();
                if self.inductive_nonces {
                    self.inductive_symbolic_nonce(cx, representative, canonical.clone());
                }
                representative
            }
        };
        let mut current_balance: Option<SymExpr> = None;
        self.select_symbolic_code_account(
            cx,
            executor,
            address_expr,
            |world, cx, executor, address| {
                let word = if address == own_account {
                    queried.clone()
                } else {
                    world.word_for_address(cx, address)
                };
                world.extcode_hash_for_address(cx, executor, address, word)
            },
            |world, cx, executor, word, account| {
                let balance = match &current_balance {
                    Some(balance) => balance.clone(),
                    None => {
                        let balance = world.balance_word(cx, executor, queried.clone())?;
                        current_balance = Some(balance.clone());
                        balance
                    }
                };
                world.unknown_codehash_raw(cx, executor, word, account, &balance)
            },
        )
    }

    pub(crate) fn extcode_bytes_word(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address_expr: SymExpr,
        offset: SymExpr,
        size: usize,
    ) -> Result<SymBytes, SymbolicError> {
        let address_expr = self.canonical_alias_word(&address_expr).address_operand(cx);
        if let Some(address) = self.resolve_address(&address_expr) {
            if self.is_unknown_account(cx, executor, address)? {
                return Err(SymbolicError::Unsupported("EXTCODECOPY of unknown code"));
            }
            return Ok(self.extcode(cx, executor, address)?.read_bytes_offset(cx, offset, size));
        }

        let expr = address_expr;
        let representative = expr.representative_symbolic_address();
        if self.is_unknown_account(cx, executor, representative)? {
            return Err(SymbolicError::Unsupported("EXTCODECOPY of unknown code"));
        }
        let code = self.read_placeholder(executor, &expr, representative, |world| {
            world.extcode(cx, executor, representative)
        })?;
        let mut result = code.read_byte_exprs_offset(cx, offset.clone(), size);
        let candidates = self
            .candidate_addresses(executor, |world, address| world.written_code.contains(&address));
        for address in candidates {
            let bytes = self.extcode(cx, executor, address)?.read_byte_exprs_offset(
                cx,
                offset.clone(),
                size,
            );
            let condition = self.symbolic_address_condition(cx, &expr, address);
            for (idx, byte) in bytes.into_iter().enumerate() {
                result[idx] = SymExpr::ite(cx, condition.clone(), byte, result[idx].clone());
            }
        }

        Ok(SymBytes::exprs(cx, result))
    }

    /// Reads `key` of the account `address_expr` denotes as `vm.load` does.
    pub(crate) fn load_word(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address_expr: SymExpr,
        key: SymExpr,
        concrete_key: Option<U256>,
    ) -> Result<SymExpr, SymbolicError> {
        self.select_symbolic_account(
            cx,
            executor,
            address_expr,
            Self::holds_storage,
            |world, cx, address| {
                world.read_storage(cx, executor, address, key.clone(), concrete_key, true)
            },
        )
    }

    /// Reads storage as Forge does where it draws no arbitrary value, such as for a store hook's
    /// old value. Where arbitrary storage would draw, the read returns `fresh`.
    pub(crate) fn sload_untracked(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
        key: SymExpr,
        concrete_key: Option<U256>,
        fresh: SymExpr,
    ) -> Result<SymExpr, SymbolicError> {
        self.untracked_value = Some(fresh);
        let value = self.sload(cx, executor, address, key, concrete_key);
        self.untracked_value = None;
        value
    }

    /// Selects `value_for` over the accounts an address operand may denote: its representative
    /// account, then every candidate account under the condition that the address matches it.
    /// Like the EVM, only the low 160 bits of the operand count.
    fn select_symbolic_account(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address_expr: SymExpr,
        has_state: impl Fn(&Self, Address) -> bool,
        mut value_for: impl FnMut(&mut Self, &mut SymCx, Address) -> Result<SymExpr, SymbolicError>,
    ) -> Result<SymExpr, SymbolicError> {
        let address_expr = self.canonical_alias_word(&address_expr).address_operand(cx);
        if let Some(address) = self.resolve_address(&address_expr) {
            return value_for(self, cx, address);
        }
        if self.unbounded && executor.active_fork_id.is_some() {
            return Err(SymbolicError::Unsupported(
                "symbolic account query on forked state in unbounded proof mode",
            ));
        }

        let representative = address_expr.representative_symbolic_address();
        let mut result =
            self.read_placeholder(executor, &address_expr, representative, |world| {
                value_for(world, cx, representative)
            })?;
        let mut candidates = self.candidate_addresses(executor, has_state);
        // A known account that a word was not guarded for shows its own state, not the word's.
        candidates.sort_by_cached_key(|address| self.symbolic_word_for_address(*address).is_none());
        for address in candidates {
            let condition = self.symbolic_address_condition(cx, &address_expr, address);
            if condition.as_const() == Some(false) {
                continue;
            }
            let outer = self.symbolic_account_guard.replace(condition.clone());
            let value = value_for(self, cx, address);
            self.symbolic_account_guard = outer;
            result = SymExpr::ite(cx, condition, value?, result);
        }
        Ok(result)
    }

    pub(crate) fn symbolic_call_targets(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
    ) -> Result<Vec<Address>, SymbolicError> {
        let mut targets = Vec::new();
        let candidates = self
            .candidate_addresses(executor, |world, address| world.written_code.contains(&address));
        for address in candidates {
            if executor.is_listed_precompile(address)
                || (!self.symbolic_accounts
                    && (address == CHEATCODE_ADDRESS || address == SYMBOLIC_VM_COMPAT_ADDRESS))
            {
                continue;
            }
            if !self.extcode(cx, executor, address)?.is_empty() {
                targets.push(address);
            }
        }
        Ok(targets)
    }

    /// Returns the concrete accounts the run knows, in address order.
    pub(crate) fn concrete_alias_candidates(&self, executor: &ExecutorView<'_>) -> Vec<Address> {
        self.candidate_addresses(executor, |_, _| false)
    }

    /// Returns the concrete accounts the run knows and the precompiles active on the current
    /// hardfork, which exist before anything touches them, in address order.
    pub(crate) fn concrete_alias_candidates_with_precompiles(
        &self,
        executor: &ExecutorView<'_>,
    ) -> Vec<Address> {
        let mut addresses = self.concrete_alias_candidates(executor);
        addresses.extend(&executor.precompile_addresses);
        addresses.sort_unstable();
        addresses.dedup();
        addresses
    }

    /// Returns the concrete accounts whose code is known for a symbolic code query
    /// (`EXTCODESIZE`, `EXTCODEHASH`, `EXTCODECOPY`), including active precompiles.
    pub(crate) fn code_query_candidates(&self, executor: &ExecutorView<'_>) -> Vec<Address> {
        let mut addresses = self
            .candidate_addresses(executor, |world, address| world.written_code.contains(&address));
        addresses.extend(&executor.precompile_addresses);
        addresses.sort_unstable();
        addresses.dedup();
        addresses
    }

    /// Returns the accounts the run touched: those whose code, balance, nonce, or storage it read
    /// or wrote, and those it created.
    pub(crate) fn reached_accounts(&self) -> HashSet<Address> {
        let state = &self.state;
        let mut accounts = state.created_accounts.clone();
        accounts.extend(state.code_cache.keys().copied());
        accounts.extend(state.written_code.iter().copied());
        accounts.extend(state.balances.keys().copied());
        accounts.extend(state.nonces.keys().copied());
        accounts.extend(state.symbolic_nonces.keys().copied());
        accounts.extend(state.state_reads.iter().copied());
        accounts.extend(state.storage.iter().map(|write| write.address));
        accounts
    }

    /// Accounts where a guarded storage write alone cannot model `vm.store`: precompiles
    /// revert, and arbitrary storage also records the actual slot as explicitly written.
    pub(crate) fn arbitrary_store_candidates(&self, executor: &ExecutorView<'_>) -> Vec<Address> {
        if self.arbitrary_storage_all {
            return self.concrete_alias_candidates_with_precompiles(executor);
        }
        let mut candidates = executor.precompile_addresses.clone();
        candidates.extend(self.arbitrary_storage_accounts.keys().copied());
        candidates.extend(self.arbitrary_storage_copies.keys().copied());
        candidates.sort_unstable();
        candidates.dedup();
        candidates
    }

    /// Returns the accounts a symbolic address may alias, in address order.
    ///
    /// Includes accounts that exist only in the backend, such as contracts deployed in `setUp`,
    /// which the world caches only once touched, and (outside equivalence mode) the cheatcode
    /// address, which has code and can hold balances. Equivalence mode treats test-harness
    /// addresses as ordinary accounts and ignores the backend's empty cheatcode account unless
    /// code was explicitly written to it. A representative account only carries the state written
    /// through its expression, so it is a candidate only where `has_state` holds; elsewhere the
    /// expression may denote a real account whose state must show through.
    fn candidate_addresses(
        &self,
        executor: &ExecutorView<'_>,
        has_state: impl Fn(&Self, Address) -> bool,
    ) -> Vec<Address> {
        // On a fork, the run knows an account of the chain once it read one.
        let read = self.state_reads.iter().chain(self.nonces.keys()).filter(|&&address| {
            executor.active_fork_id.is_some()
                && !is_representative(address)
                && executor
                    .backend
                    .basic(address)
                    .is_ok_and(|info| info.is_some_and(|info| !info.is_empty()))
        });
        let mut addresses =
            self.code_cache
                .keys()
                .chain(self.balances.keys())
                .chain(&self.existing_accounts)
                .chain(read)
                .chain(
                    executor.account_addresses.iter().filter(|&&address| {
                        !self.ignores_backend_cheatcode_account(executor, address)
                    }),
                )
                .chain(self.storage.iter().map(|write| &write.address))
                .chain(self.arbitrary_storage_accounts.keys())
                .chain(self.arbitrary_storage_copies.keys())
                .chain(self.svm_snapshots.iter().filter_map(|(address, ..)| address.as_ref()))
                .copied()
                .chain((!self.symbolic_accounts).then_some(CHEATCODE_ADDRESS))
                .filter(|address| {
                    self.symbolic_word_for_address(*address).is_none() || has_state(self, *address)
                })
                .collect::<Vec<_>>();
        addresses.sort_unstable();
        addresses.dedup();
        addresses
    }

    /// Returns whether `account` at `address` is the cleared cheatcode account in equivalence
    /// mode, which should be treated as an ordinary unknown external account.
    fn ignores_backend_cheatcode_info(
        &self,
        address: Address,
        account: Option<&AccountInfo>,
    ) -> bool {
        self.symbolic_accounts
            && address == CHEATCODE_ADDRESS
            && !self.written_code.contains(&address)
            && account.is_none_or(AccountInfo::is_empty)
    }

    fn ignores_backend_cheatcode_account(
        &self,
        executor: &ExecutorView<'_>,
        address: Address,
    ) -> bool {
        self.ignores_backend_cheatcode_info(
            address,
            executor.backend.basic(address).ok().flatten().as_ref(),
        )
    }
}

/// Names the value at `key` of `address` after inductive loop havoc `epoch`, using a synthetic
/// per-epoch account identity so `StorageConsistencyPlan` enforces functional consistency within
/// the havoc'd overlay without equating it to pre-loop reads.
fn havoc_storage_read_symbol(
    cx: &mut SymCx,
    address: Address,
    epoch: u64,
    key: &SymExpr,
) -> SymExpr {
    let mut hasher = Keccak256::new();
    hasher.update(b"foundry:loop_havoc_storage:");
    hasher.update(address.as_slice());
    hasher.update(epoch.to_be_bytes());
    let havoc_address = Address::from_word(hasher.finalize());
    let symbol = stable_symbol(
        cx,
        "loop_havoc_storage",
        format!("{address:?}:{epoch}:{:?}", ExpressionDigests::identity([key])).as_bytes(),
    );
    cx.record_storage_read(symbol, havoc_address, key.clone());
    SymExpr::get_var(cx, symbol)
}

/// Names the arbitrary value at `key` of `address`. Forge draws one value per slot, so the
/// solver relates reads of these symbols whose keys name the same slot.
fn symbolic_storage_symbol(cx: &mut SymCx, address: Address, key: &SymExpr) -> Symbol {
    let symbol = stable_symbol(
        cx,
        "storage",
        format!("{address:?}:{:?}", ExpressionDigests::identity([key])).as_bytes(),
    );
    cx.record_storage_read(symbol, address, key.clone());
    symbol
}

/// Names the value that Forge's journal holds at `key` of `address` in journal state
/// `generation` where the world does not track it, which need not be the slot's arbitrary value.
fn journal_storage_symbol(
    cx: &mut SymCx,
    address: Address,
    key: &SymExpr,
    generation: u64,
) -> Symbol {
    stable_symbol(
        cx,
        "journal_storage",
        format!("{address:?}:{generation}:{:?}", ExpressionDigests::identity([key])).as_bytes(),
    )
}

/// Names the value of `key` of `address` before the run where the backend has not loaded it.
fn original_storage_symbol(cx: &mut SymCx, address: Address, key: &SymExpr) -> Symbol {
    stable_symbol(
        cx,
        "original_storage",
        format!("{address:?}:{:?}", ExpressionDigests::identity([key])).as_bytes(),
    )
}

/// Bounds an amount of ether well above the supply, and far below where adding balances overflows.
pub(crate) fn below_ether_supply(cx: &mut SymCx, amount: &SymExpr) -> SymBoolExpr {
    SymBoolExpr::cmp_word_const(cx, SymCmpOp::Ult, amount, U256::ONE << 128)
}

/// Moves the entry of `from` in `map` to `to`, or drops it without `to`.
fn move_account_entry<V>(map: &mut HashMap<Address, V>, from: Address, to: Option<Address>) {
    if let Some(value) = map.remove(&from)
        && let Some(to) = to
    {
        map.insert(to, value);
    }
}

/// Moves the membership of `from` in `set` to `to`, or drops it without `to`.
fn move_account_member(set: &mut HashSet<Address>, from: Address, to: Option<Address>) {
    if set.remove(&from)
        && let Some(to) = to
    {
        set.insert(to);
    }
}

/// Returns whether `address` is a Forge/EVM system account whose storage and ETH balance must
/// stay concrete during an inductive pre-state.
pub(crate) fn is_inductive_system_account(address: Address, executor: &ExecutorView<'_>) -> bool {
    address == CHEATCODE_ADDRESS
        || address == HARDHAT_CONSOLE_ADDRESS
        || address == DEFAULT_CREATE2_DEPLOYER
        || address == SYMBOLIC_VM_COMPAT_ADDRESS
        || address == HISTORY_STORAGE_ADDRESS
        || executor.is_listed_precompile(address)
        || executor.network_precompiles.contains(&address)
}

/// Returns whether the forked chain has an account at `address`. A failure to read it shows again
/// once a path uses it.
fn chain_has_account(executor: &ExecutorView<'_>, address: U256) -> bool {
    !executor
        .backend
        .basic(word_to_address(address))
        .is_ok_and(|info| info.is_none_or(|info| info.is_empty()))
}

/// Records the hash behind the address that `word` has in `model` if the forked chain has an
/// account there.
fn learn_chain_account(
    cx: &mut SymCx,
    executor: &ExecutorView<'_>,
    word: &SymExpr,
    model: &SymbolicModel,
) {
    if word.eval_model(model).is_ok_and(|address| chain_has_account(executor, address)) {
        let _ = word.eval_model_recording_keccak_preimages(cx, model);
    }
}

/// Adds the hashed addresses that a completed path `used` to those of earlier paths, and records
/// which ones may be accounts of the forked chain whose hashes the run only learned since.
pub(crate) fn check_used_addresses(
    cx: &mut SymCx,
    executor: &ExecutorView<'_>,
    used: Vec<SymExpr>,
) {
    for (address, account) in cx.use_hashed_addresses(used) {
        if chain_has_account(executor, account) {
            cx.miss_created_address(address, account);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SymbolicBlock {
    pub(crate) chain_id: SymExpr,
    pub(crate) coinbase: Address,
    /// Symbolic `COINBASE` word, when the beneficiary is not fixed.
    pub(crate) coinbase_word: Option<SymExpr>,
    pub(crate) timestamp: SymExpr,
    pub(crate) number: SymExpr,
    pub(crate) difficulty: SymExpr,
    pub(crate) gaslimit: SymExpr,
    pub(crate) basefee: SymExpr,
    /// Whether `vm.fee` set the base fee. Forge runs an isolated call without any other one.
    pub(crate) basefee_set: bool,
    pub(crate) blob_basefee: SymExpr,
    pub(crate) slot_num: SymExpr,
    pub(crate) block_hashes: HashMap<U256, SymExpr>,
    pub(crate) blob_hashes: Vec<B256>,
    /// Whether `vm.chainId` or `vm.warp` may have changed BSC's `P256VERIFY` rules on this path. A
    /// change back does not clear it, since a call that started in between keeps the other rules.
    pub(crate) p256_changed: bool,
}

impl SymbolicBlock {
    pub(crate) fn new(cx: &mut SymCx) -> Self {
        Self {
            chain_id: SymExpr::one(cx),
            coinbase: Address::ZERO,
            coinbase_word: None,
            timestamp: SymExpr::zero(cx),
            number: SymExpr::zero(cx),
            difficulty: SymExpr::zero(cx),
            gaslimit: SymExpr::zero(cx),
            basefee: SymExpr::zero(cx),
            basefee_set: false,
            blob_basefee: SymExpr::zero(cx),
            slot_num: SymExpr::zero(cx),
            block_hashes: HashMap::default(),
            blob_hashes: Vec::new(),
            p256_changed: false,
        }
    }

    pub(crate) fn from_executor(cx: &mut SymCx, executor: &ExecutorView<'_>) -> Self {
        let block = &executor.block;
        Self {
            chain_id: SymExpr::constant(cx, U256::from(executor.chain_id)),
            coinbase: block.coinbase,
            coinbase_word: None,
            timestamp: SymExpr::constant(cx, block.timestamp),
            number: SymExpr::constant(cx, block.number),
            difficulty: SymExpr::constant(cx, block.difficulty),
            gaslimit: SymExpr::constant(cx, block.gas_limit),
            basefee: SymExpr::constant(cx, block.basefee),
            basefee_set: block.basefee_set,
            blob_basefee: SymExpr::constant(cx, block.blob_basefee),
            slot_num: SymExpr::constant(cx, block.slot_num),
            block_hashes: HashMap::default(),
            blob_hashes: executor.blob_hashes.clone(),
            p256_changed: false,
        }
    }

    /// Records whether the chain ID or timestamp may give BSC's `P256VERIFY` other rules than the
    /// run started with. Forge follows a new timestamp only in some later calls, such as isolated
    /// ones, so the path keeps the rules it started with and calls report incomplete.
    pub(crate) fn track_p256_rules(&mut self, executor: &ExecutorView<'_>) {
        // An open timestamp only matters on BSC, whose rules differ between these bounds.
        let bounds = self
            .timestamp
            .as_const()
            .map_or([0, u64::MAX], |timestamp| [timestamp.saturating_to(); 2]);
        self.p256_changed |= self.chain_id.as_const().is_none_or(|chain_id| {
            bounds.iter().any(|timestamp| {
                bsc_p256(chain_id.saturating_to(), *timestamp) != executor.bsc_p256
            })
        });
    }

    /// Stores a block hash as `vm.setBlockhash` does, returning `false` for a block after the
    /// current one, which the cheatcode rejects. `block_hash` applies the BLOCKHASH window.
    pub(crate) fn set_block_hash(
        &mut self,
        block_number: U256,
        block_hash: SymExpr,
    ) -> Result<bool, SymbolicError> {
        let current = self.number.as_const_or("symbolic vm.setBlockhash current number")?;
        if block_number > current {
            return Ok(false);
        }
        self.block_hashes.insert(block_number, block_hash);
        Ok(true)
    }

    pub(crate) fn block_hash(
        &self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        block_number: U256,
    ) -> Result<SymExpr, SymbolicError> {
        let current = self.number.as_const_or("symbolic BLOCKHASH current number")?;
        if block_number >= current || current - block_number > U256::from(256) {
            return Ok(SymExpr::zero(cx));
        }
        if let Some(hash) = self.block_hashes.get(&block_number) {
            return Ok(hash.clone());
        }
        let hash = executor.backend.block_hash(block_number)?;
        Ok(SymExpr::constant(cx, hash.into()))
    }

    /// Returns the hash of a block as Forge's `vm.roll` reads it to fill EIP-2935 history: the
    /// `vm.setBlockhash` value, else the backend's without the BLOCKHASH window, or zero where the
    /// backend fails.
    pub(crate) fn stored_block_hash(
        &self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        block_number: U256,
    ) -> SymExpr {
        if let Some(hash) = self.block_hashes.get(&block_number) {
            return hash.clone();
        }
        let hash = executor.backend.block_hash(block_number).unwrap_or_default();
        SymExpr::constant(cx, hash.into())
    }

    pub(crate) fn block_hash_word(
        &self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        block_number: SymExpr,
    ) -> Result<SymExpr, SymbolicError> {
        if let Some(block_number) = block_number.as_const() {
            return self.block_hash(cx, executor, block_number);
        }
        let current = self.number.as_const_or("symbolic BLOCKHASH current number")?;
        if current.is_zero() {
            return Ok(SymExpr::zero(cx));
        }

        let mut result = SymExpr::zero(cx);
        let max_distance =
            usize::try_from(current.min(U256::from(256))).expect("checked blockhash distance");
        for distance in (1..=max_distance).rev() {
            let candidate = current - U256::from(distance);
            let hash = self.block_hash(cx, executor, candidate)?;
            if hash.as_const().is_some_and(|hash| hash.is_zero()) {
                continue;
            }
            let candidate = SymExpr::constant(cx, candidate);
            let condition = SymBoolExpr::eq(cx, block_number.clone(), candidate);
            result = SymExpr::ite(cx, condition, hash, result);
        }

        Ok(result)
    }

    /// Returns an unknown hash for `block_number`, the same for equal numbers, if it is one of the
    /// 256 most recent complete blocks, and zero otherwise.
    pub(crate) fn unknown_block_hash_word(&self, cx: &mut SymCx, block_number: SymExpr) -> SymExpr {
        let complete =
            SymBoolExpr::cmp(cx, SymCmpOp::Ult, block_number.clone(), self.number.clone());
        let distance = SymExpr::binop(cx, SymBinOp::Sub, self.number.clone(), block_number.clone());
        let recent = SymBoolExpr::cmp_word_const(cx, SymCmpOp::Ule, &distance, U256::from(256));
        let readable = SymBoolExpr::and(cx, vec![complete, recent]);
        let hash = unknown_function_word(cx, "blockhash", vec![block_number]);
        let zero = SymExpr::zero(cx);
        SymExpr::ite(cx, readable, hash, zero)
    }
}

/// A cheatcode write that survives a revert of the frame that made it, see
/// [`PathState::replay_persistent_writes`].
#[derive(Clone, Debug)]
pub(crate) enum PersistentWrite {
    /// Changes an account's balance from `previous` to `balance`.
    Balance {
        address: Address,
        balance: SymExpr,
        previous: SymExpr,
        /// The condition under which the write was made, as a write through a symbolic address
        /// reaches each known account only where the address names it. `balance` is `previous`
        /// elsewhere.
        written: SymBoolExpr,
        /// The condition under which a replay sets `balance` instead of adding the change.
        absolute: SymBoolExpr,
    },
    /// Changes an account's nonce from `previous` to `nonce`.
    Nonce {
        address: Address,
        nonce: u64,
        previous: u64,
        /// Whether the running transaction had created the account.
        created: bool,
        /// Whether a replay sets `nonce` instead of adding the change.
        absolute: bool,
    },
    /// Changes an account's symbolic nonce from `previous` to `nonce`.
    SymbolicNonce {
        address: Address,
        nonce: SymExpr,
        previous: SymExpr,
        /// Whether the running transaction had created the account.
        created: bool,
        /// Whether a replay sets `nonce` instead of adding the change.
        absolute: bool,
    },
    /// Marks a snapshot restore.
    Restore {
        /// Representative accounts of the address words that the snapshot does not know.
        forgotten: Vec<Address>,
        /// The block hashes that were set before the restore.
        block_hashes: HashMap<U256, SymExpr>,
    },
    /// Stands in for a write that [`PathState::settle_fixed_addresses`] dropped.
    Dropped,
}

impl PersistentWrite {
    /// Returns whether this is a balance write to `account`.
    fn sets_balance(&self, account: Address) -> bool {
        matches!(self, Self::Balance { address, .. } if *address == account)
    }

    /// Returns the account whose balance or nonce this changes.
    const fn address(&self) -> Option<Address> {
        match self {
            Self::Balance { address, .. }
            | Self::Nonce { address, .. }
            | Self::SymbolicNonce { address, .. } => Some(*address),
            Self::Restore { .. } | Self::Dropped => None,
        }
    }
}
