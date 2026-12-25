use super::*;
use alloy_sol_types::{Revert, SolError};
use evm2::{
    evm::AccountInfo,
    interpreter::{InstrStop, gas::CALL_STIPEND},
};
use foundry_common::contracts::ContractsByArtifact;
use foundry_evm::{
    core::{
        backend::GLOBAL_FAIL_SLOT,
        eip2935::{HISTORY_SERVE_WINDOW, HISTORY_STORAGE_ADDRESS, HISTORY_STORAGE_CODE},
    },
    inspectors::cheatcodes::{Error, ExpectedCallType, StorageHook, expect_revert_mismatch},
};
use std::collections::{BTreeMap, BTreeSet};

const MAX_BOUND_ANALYSIS_VISITS: usize = 256;

/// Maximum number of nested `Ite` conditions split when checking if a word resolves to constants.
const MAX_CONCRETE_ITE_SPLIT_DEPTH: usize = 4;

/// Path facts extracted syntactically from `PathState::constraints` for expression simplification.
struct ConstraintFacts {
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
    upper: HashMap<SymExpr, Option<usize>>,
    lower: HashMap<SymExpr, usize>,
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

/// Returns the tighter of two optional upper bounds.
fn min_bound(left: Option<usize>, right: Option<usize>) -> Option<usize> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.min(right)),
        (left, right) => left.or(right),
    }
}

#[derive(Default)]
struct SimplifyCache {
    words: HashMap<SymExpr, SymExpr>,
    bools: HashMap<SymBoolExpr, SymBoolExpr>,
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
            SymBoolExprKind::And(values) => {
                let mut all_true = true;
                for value in values.iter() {
                    match self.eval_known_bool(value) {
                        Some(false) => return Some(false),
                        Some(true) => {}
                        None => all_true = false,
                    }
                }
                all_true.then_some(true)
            }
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
    if left == expr {
        right.as_const().map(|mask| (expr, mask))
    } else if right == expr {
        left.as_const().map(|mask| (expr, mask))
    } else {
        None
    }
}

fn collect_forced_vars(
    cx: &mut SymCx,
    constraints: &[SymBoolExpr],
    vars: &SymbolicVars,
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
        let facts = ConstraintFacts::collect(constraints);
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
    let model = collect_forced_vars(cx, constraints, &vars);
    let facts = ConstraintFacts::collect(constraints);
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
    let simplified = match expr.kind() {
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
                    then_expr = prune_ite_under_eq_const(cx, &then_expr, lhs, value, facts);
                }
                let else_expr = simplify_expr_cached(cx, else_expr, model, facts, cache);
                SymExpr::ite(cx, condition, then_expr, else_expr)
            }
        }
    };
    cache.words.insert(expr.clone(), simplified.clone());
    simplified
}

fn eq_expr_const(cond: &SymBoolExpr) -> Option<(&SymExpr, U256)> {
    let SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right) = cond.kind() else { return None };
    right.as_const().map(|value| (left, value))
}

/// Prunes nested `Ite` conditions of the form `other == const` along a spine under the local
/// assumption `assumed_lhs == assumed_const` combined with `facts`.
fn prune_ite_under_eq_const(
    cx: &mut SymCx,
    expr: &SymExpr,
    assumed_lhs: &SymExpr,
    assumed_const: U256,
    facts: &ConstraintFacts,
) -> SymExpr {
    let SymExprKind::Ite(cond, inner_then, inner_else) = expr.kind() else {
        return expr.clone();
    };
    if let Some((inner_lhs, inner_const)) = eq_expr_const(cond) {
        let relation = facts.class_eq(assumed_lhs, inner_lhs);
        if inner_lhs == assumed_lhs || relation == Some(true) {
            let chosen = if inner_const == assumed_const { inner_then } else { inner_else };
            return prune_ite_under_eq_const(cx, chosen, assumed_lhs, assumed_const, facts);
        }
        if inner_const == assumed_const && relation == Some(false) {
            return prune_ite_under_eq_const(cx, inner_else, assumed_lhs, assumed_const, facts);
        }
    }
    let pruned_then = prune_ite_under_eq_const(cx, inner_then, assumed_lhs, assumed_const, facts);
    let pruned_else = prune_ite_under_eq_const(cx, inner_else, assumed_lhs, assumed_const, facts);
    if pruned_then == *inner_then && pruned_else == *inner_else {
        expr.clone()
    } else {
        SymExpr::ite(cx, cond.clone(), pruned_then, pruned_else)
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
                let value = simplify_bool_cached(cx, value, model, facts, cache);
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

#[derive(Clone, Debug)]
pub(crate) struct PathState {
    pub(crate) depth: usize,
    pub(crate) call_depth: usize,
    /// The `call_depth` of the frame that the EVM counts as depth 0 for the call depth limit: the
    /// first frame of the current transaction or of a `vm.deployCode` constructor.
    pub(crate) call_depth_base: usize,
    /// Accounts whose frames wait for this one to return.
    waiting_accounts: Vec<Address>,
    pub(crate) origin: Address,
    pub(crate) origin_word: SymExpr,
    pub(crate) gas_price: SymExpr,
    pub(crate) ffi_enabled: bool,
    pub(crate) block: SymbolicBlock,
    pub(crate) frame: CallFrame,
    pub(crate) world: SymbolicWorld,
    pub(crate) prank: SymbolicPrank,
    /// Pranks of other root frames of an invariant sequence, which Forge scopes to the contract
    /// that set them.
    pub(crate) root_pranks: HashMap<Address, SymbolicPrank>,
    pub(crate) constraints: Vec<SymBoolExpr>,
    /// Conditions a counterexample model meets when it can, so that replay reproduces it.
    pub(crate) witness_preferences: Vec<SymBoolExpr>,
    pub(crate) next_symbol: usize,
    /// Return data of each `svm.*` helper call on this path, in call order. Like Forge's mocked
    /// call queue, which replay uses to answer these calls, it survives reverts.
    pub(crate) svm_returns: Vec<SymReturnData>,
    pub(crate) recorded_logs: Option<Vec<SymbolicLog>>,
    /// Bumped by `recordLogs` and `getRecordedLogs*` so open frame checkpoints know the buffer
    /// was reset.
    pub(crate) recorded_logs_generation: u64,
    pub(crate) access_record: Option<AccessRecord>,
    pub(crate) root_calldata: Option<SymbolicCalldata>,
    /// Predicate context follows child calls but is not committed back to handler state.
    pub(crate) invariant_predicate: bool,
    corpus_seed_models: Vec<Arc<SymbolicModel>>,
    branch_target: Option<SymbolicBranchTarget>,
    branch_target_reached: bool,
    needs_feasibility_check: bool,
    /// Backward jumps taken per destination and return addresses on the stack.
    pub(crate) loop_jumps: HashMap<(usize, Vec<usize>), u32>,
    pub(crate) expected_revert: Option<ExpectedRevert>,
    /// Whether a calling frame has a pending `vm.expectRevert`, which Forge tracks globally, so
    /// this frame cannot set another. Storage hook callbacks start without it, as Forge sets the
    /// pending expectation aside while they run.
    pub(crate) outer_expected_revert: bool,
    /// Account of the first call, or reverting CREATE, that failed in or below this frame since
    /// it was entered or since its last `vm.expectRevert`, which Forge reports as the reverter.
    pub(crate) first_failed_callee: Option<Address>,
    /// Account of the first call that reverted in or below this frame since it was entered,
    /// which Forge reports as the `vm.assumeNoRevert` reverter.
    pub(crate) first_reverted_callee: Option<Address>,
    /// Account of the first call that reverted anywhere in the run, also in a storage hook
    /// callback, which Forge's inspector stack reports as the reverter for
    /// `fuzz.fail_on_revert`.
    pub(crate) reverter: Option<Address>,
    /// Assertion cheatcodes set this even when their revert is caught by the handler.
    pub(crate) assertion_failed: bool,
    /// Whether the test frame ended in a revert that a `vm.expectRevert` settled, whose writes
    /// Forge rolls back before it calls `failed()` under `legacy_assertions`.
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
    pub(crate) wallets: IndexSet<Address>,
    pub(crate) labels: HashMap<Address, String>,
    /// Addresses labeled while symbolic, or with a symbolic label, whose labels are not modeled.
    pub(crate) symbolic_labels: Vec<SymExpr>,
    pub(crate) storage_load_hooks: HashMap<Address, StorageHook>,
    pub(crate) storage_store_hooks: HashMap<Address, StorageHook>,
    pub(crate) mapping_storage_store_hooks: HashMap<(Address, U256), StorageHook>,
    pub(crate) mapping_hook_keccak_preimages: HashMap<(Address, SymExpr), Arc<[SymExpr]>>,
    pub(crate) storage_hook_active: bool,
    pub(crate) pending_storage_hook_revert: bool,
    /// Cheatcode writes that survive a revert of the frame that made them, as in Forge.
    pub(crate) persistent_writes: Vec<PersistentWrite>,
    /// Calls to unknown code made on this path, in order, for equivalence checking.
    pub(crate) unknown_calls: Vec<UnknownCall>,
    /// Abstract state of all unknown code, advanced by each state-changing call into it.
    pub(crate) unknown_world: Option<SymExpr>,
    /// Whether this path executed `ORIGIN`, which concrete equivalence replay equates to the
    /// sender.
    pub(crate) reads_origin: bool,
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
            waiting_accounts: Vec::new(),
            origin: caller,
            origin_word,
            gas_price,
            ffi_enabled,
            block,
            frame,
            world: SymbolicWorld::default(),
            prank: SymbolicPrank::default(),
            root_pranks: HashMap::default(),
            constraints: Vec::new(),
            witness_preferences: Vec::new(),
            next_symbol: 0,
            svm_returns: Vec::new(),
            recorded_logs: None,
            recorded_logs_generation: 0,
            access_record: None,
            root_calldata: None,
            invariant_predicate: false,
            corpus_seed_models: Vec::new(),
            branch_target: None,
            branch_target_reached: false,
            needs_feasibility_check: false,
            loop_jumps: HashMap::default(),
            expected_revert: None,
            outer_expected_revert: false,
            first_failed_callee: None,
            first_reverted_callee: None,
            reverter: None,
            assertion_failed: false,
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
            wallets: IndexSet::default(),
            labels: HashMap::default(),
            symbolic_labels: Vec::new(),
            storage_load_hooks: HashMap::default(),
            storage_store_hooks: HashMap::default(),
            mapping_storage_store_hooks: HashMap::default(),
            mapping_hook_keccak_preimages: HashMap::default(),
            storage_hook_active: false,
            pending_storage_hook_revert: false,
            persistent_writes: Vec::new(),
            unknown_calls: Vec::new(),
            unknown_world: None,
            reads_origin: false,
        }
    }

    /// Applies the executor's environment and the cheatcode state `setUp` left behind.
    pub(crate) fn apply_executor_env(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
    ) -> Result<(), SymbolicError> {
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
            self.world.mark_cheatcode_stored_slot(address, slot);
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

        // Forge applies a `setUp` prank from the test frame, which is depth 1 in the inspector.
        for prank in &executor.pranks {
            if prank.depth != 1 || prank.delegate_call {
                return Err(SymbolicError::Unsupported("symbolic prank inherited from setUp"));
            }
            let caller = (prank.new_caller, SymExpr::constant(cx, address_word(prank.new_caller)));
            let origin = prank
                .new_origin
                .map(|origin| (origin, SymExpr::constant(cx, address_word(origin))));
            // A run rooted at a handler parks the test contract's prank for that caller.
            let slot = if prank.prank_caller == self.address {
                &mut self.prank
            } else {
                self.root_pranks.entry(prank.prank_caller).or_default()
            };
            if prank.single_call {
                slot.set_next(caller, origin);
            } else {
                slot.set_persistent(caller, origin);
                // A `startPrank` that `setUp` already applied can be replaced.
                slot.persistent_used = prank.used;
            }
        }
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
        for (callee, mocks) in &cheats.mocked_functions {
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
                    SymbolicLog::new(topics, data_len, data, log.emitter)
                })
                .collect();
            self.recorded_logs = Some(logs);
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
        child.waiting_accounts.push(self.frame.address);
        child.frame = frame;
        // A prank changes the call being entered; calls made by the callee use normal EVM caller
        // semantics unless the callee sets its own prank.
        child.prank = SymbolicPrank::default();
        child.loop_jumps.clear();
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

    /// Returns whether a CALL or CREATE issued by this frame exceeds the call depth limit.
    pub(crate) const fn at_call_depth_limit(&self) -> bool {
        self.call_depth - self.call_depth_base >= CALL_DEPTH_LIMIT as usize
    }

    pub(crate) fn storage_hook_child(&self, frame: CallFrame) -> Self {
        let mut child = self.child(frame);
        child.storage_hook_active = true;
        child.outer_expected_revert = false;
        child.recorded_logs = None;
        child.access_record = None;
        child.expected_emits.clear();
        child.expected_calls.clear();
        child.expected_creates.clear();
        child.call_mocks.clear();
        child.function_mocks.clear();
        child.set_branch_target(None);
        child
    }

    /// Loads a 32-byte word from memory, peeling top-level byte `Ite` guards already decided by
    /// the path constraints before reassembling the word.
    ///
    /// This only simplifies the returned word without writing back to memory. Running before a
    /// deferred feasibility check is sound because `self.constraints` and
    /// `self.needs_feasibility_check` stay intact, so unsatisfiable paths are still discarded.
    pub(crate) fn load_memory_word(&mut self, cx: &mut SymCx, offset: SymExpr) -> SymExpr {
        let bytes = self.frame.memory.load_word_bytes_offset(cx, offset);
        if let Some(word) = bytes.try_word_at(cx, 0) {
            return word;
        }
        let mut raw = (0..32).map(|idx| bytes.byte(cx, idx)).collect::<Vec<_>>();
        if !self.constraints.is_empty()
            && raw.iter().any(|byte| matches!(byte.kind(), SymExprKind::Ite(..)))
        {
            let facts = ConstraintFacts::collect(&self.constraints);
            for byte in &mut raw {
                while let SymExprKind::Ite(cond, then_expr, else_expr) = byte.kind() {
                    match facts.eval_known_bool(cond) {
                        Some(true) => *byte = then_expr.clone(),
                        Some(false) => *byte = else_expr.clone(),
                        None => break,
                    }
                }
            }
        }
        SymExpr::from_bytes(cx, raw)
    }

    pub(crate) fn copy_call_output_offset(
        &mut self,
        cx: &mut SymCx,
        dest: SymExpr,
        size: &BoundedCopySize,
    ) -> Result<(), SymbolicError> {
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

    pub(crate) fn upper_bound_usize(&self, _cx: &mut SymCx, expr: &SymExpr) -> Option<usize> {
        self.expr_upper_bound_usize_cached(expr, &mut BoundAnalysis::default())
    }

    /// Returns a conservative lower bound for values representable as host memory offsets.
    pub(crate) fn lower_bound_usize(&self, expr: &SymExpr) -> usize {
        self.expr_lower_bound_usize(expr, &mut BoundAnalysis::default())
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
        let model = collect_forced_vars(cx, &self.constraints, &vars);
        if model.len() == var_count {
            return expr.eval_model_recording_keccak_preimages(cx, &model).ok();
        }
        if model.is_empty() && !expr.contains_ite() && expr.kind().get_var().is_some() {
            return None;
        }

        // A free input can still drop out once forced inputs and known branch conditions are
        // substituted, such as `t` in a merged `s != 0 && s <= t` on a path where `s == 0`,
        // or the dead arm of `ite(cond, a, b)` once `cond` or `!cond` is in the constraints.
        let facts = ConstraintFacts::collect(&self.constraints);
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
        let facts = ConstraintFacts::collect(&self.constraints);
        if let Some(value) = facts.eval_known_bool(cond) {
            return Some(value);
        }
        let mut vars = SymbolicVars::default();
        cond.collect_eval_vars(&mut vars);
        let model = collect_forced_vars(cx, &self.constraints, &vars);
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
        self.witness_preferences = std::mem::take(&mut check.witness_preferences);
        self.next_symbol = self.next_symbol.max(check.next_symbol);
        self.svm_returns = std::mem::take(&mut check.svm_returns);
        self.world.merge_check_metadata_from(&check.world);
        self.take_storage_hooks(check);
    }

    fn take_storage_hooks(&mut self, other: &mut Self) {
        self.storage_load_hooks = std::mem::take(&mut other.storage_load_hooks);
        self.storage_store_hooks = std::mem::take(&mut other.storage_store_hooks);
        self.mapping_storage_store_hooks = std::mem::take(&mut other.mapping_storage_store_hooks);
    }

    pub(crate) fn take_call_outcome_state(&mut self, child: &mut Self) {
        self.constraints = std::mem::take(&mut child.constraints);
        self.witness_preferences = std::mem::take(&mut child.witness_preferences);
        self.next_symbol = child.next_symbol;
        self.svm_returns = std::mem::take(&mut child.svm_returns);
        self.inherit_branch_target_progress(child);
        self.take_storage_hooks(child);
        self.mapping_hook_keccak_preimages =
            std::mem::take(&mut child.mapping_hook_keccak_preimages);
        self.recorded_logs = child.recorded_logs.take();
        self.recorded_logs_generation = child.recorded_logs_generation;
        self.assertion_failed |= child.assertion_failed;
        self.state_snapshot_failure |= child.state_snapshot_failure;
        self.expected_emits = child.expected_emits.clone();
        self.take_inspector_state(child);
        self.persistent_writes = std::mem::take(&mut child.persistent_writes);
        // Results of unknown calls stay observed even when the frame that made them reverts.
        self.unknown_calls = std::mem::take(&mut child.unknown_calls);
        self.unknown_world = child.unknown_world.take();
    }

    /// Takes the cheatcode state of `other`, which survives reverts and exceptional halts.
    fn take_inspector_state(&mut self, other: &mut Self) {
        self.reads_origin |= other.reads_origin;
        self.reverter = other.reverter;
        self.access_record = other.access_record.take();
        self.block = other.block.clone();
        self.gas_price = other.gas_price.clone();
        self.wallets = std::mem::take(&mut other.wallets);
        self.labels = std::mem::take(&mut other.labels);
        self.symbolic_labels = std::mem::take(&mut other.symbolic_labels);
        self.persistent_accounts = std::mem::take(&mut other.persistent_accounts);
        self.expected_calls = std::mem::take(&mut other.expected_calls);
        self.expected_creates = std::mem::take(&mut other.expected_creates);
        self.call_mocks = std::mem::take(&mut other.call_mocks);
        self.function_mocks = std::mem::take(&mut other.function_mocks);
    }

    /// Drops logs recorded by a failed call that started with `len` logs in `generation`.
    ///
    /// If the buffer was replaced during the call, every log it holds was recorded by the call.
    pub(crate) fn discard_failed_call_logs(&mut self, len: usize, generation: u64) {
        if let Some(logs) = &mut self.recorded_logs {
            logs.truncate(if generation == self.recorded_logs_generation { len } else { 0 });
        }
    }

    pub(crate) fn take_reverted_top_level_effects(&mut self, mut reverted: Self) {
        let recorded_logs_len = self.recorded_logs.as_ref().map_or(0, Vec::len);
        let recorded_logs_generation = self.recorded_logs_generation;
        self.take_noncommitting_check_state(&mut reverted);
        self.world.keep_cached_slots_from(&reverted.world);
        self.take_inspector_state(&mut reverted);
        self.world.take_snapshots_from(&mut reverted.world);
        self.recorded_logs = reverted.recorded_logs;
        self.recorded_logs_generation = reverted.recorded_logs_generation;
        self.discard_failed_call_logs(recorded_logs_len, recorded_logs_generation);
        self.expected_revert = reverted.expected_revert;
        self.first_failed_callee = reverted.first_failed_callee;
        self.first_reverted_callee = reverted.first_reverted_callee;
        self.assertion_failed = reverted.assertion_failed;
        self.state_snapshot_failure = reverted.state_snapshot_failure;
        self.assume_no_revert_next_call = reverted.assume_no_revert_next_call;
        self.expected_emits = reverted.expected_emits;
        // Like Forge's pranks, the root frames' pranks survive the revert. `self.prank` is
        // already parked in `reverted.root_pranks` under this frame's address.
        self.root_pranks = reverted.root_pranks;
        if reverted.prank.has_active() {
            self.root_pranks.insert(reverted.frame.address, reverted.prank);
        }
        self.prank = self.root_pranks.remove(&self.frame.address).unwrap_or_default();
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

    fn expr_upper_bound_usize_cached(
        &self,
        expr: &SymExpr,
        bounds: &mut BoundAnalysis,
    ) -> Option<usize> {
        if let Some(bound) = bounds.upper.get(expr) {
            return *bound;
        }
        if let Some(value) = expr.as_const() {
            return usize::try_from(value).ok();
        }

        let constraint_bound = self.constraint_upper_bound_usize(expr);
        let structural_bound = bounds.remaining.checked_sub(1).and_then(|next| {
            bounds.remaining = next;
            match expr.kind() {
                SymExprKind::TernOp(SymTernOp::MulDiv, ..) => None,
                SymExprKind::TernOp(_, _, _, modulus) => match modulus.as_const() {
                    Some(modulus) if modulus.is_zero() => Some(0),
                    Some(modulus) => usize::try_from(modulus - U256::ONE).ok(),
                    None => self
                        .expr_upper_bound_usize_cached(modulus, bounds)
                        .and_then(|bound| bound.checked_sub(1)),
                },
                SymExprKind::Ite(condition, left, right) => {
                    let left_bound = self.expr_upper_bound_usize_cached(left, bounds);
                    let right_bound = self.expr_upper_bound_usize_cached(right, bounds);
                    let remaining = &mut bounds.remaining;
                    match (left_bound, right_bound) {
                        (Some(left_bound), Some(right_bound)) => Some(left_bound.max(right_bound)),
                        (None, Some(right_bound)) => condition
                            .implies_unsigned_less_or_equal(true, left, right, remaining)
                            .then_some(right_bound),
                        (Some(left_bound), None) => condition
                            .implies_unsigned_less_or_equal(false, right, left, remaining)
                            .then_some(left_bound),
                        (None, None) => None,
                    }
                }
                SymExprKind::BinOp(op, left, right) => match op {
                    SymBinOp::Add => self
                        .expr_upper_bound_usize_cached(left, bounds)?
                        .checked_add(self.expr_upper_bound_usize_cached(right, bounds)?),
                    SymBinOp::Mul => self
                        .expr_upper_bound_usize_cached(left, bounds)?
                        .checked_mul(self.expr_upper_bound_usize_cached(right, bounds)?),
                    SymBinOp::UDiv => {
                        let left = self.expr_upper_bound_usize_cached(left, bounds)?;
                        match right.as_const()? {
                            divisor if divisor.is_zero() => Some(0),
                            divisor => Some(left / usize::try_from(divisor).ok()?),
                        }
                    }
                    SymBinOp::URem => match right.as_const() {
                        Some(divisor) if divisor.is_zero() => Some(0),
                        Some(divisor) => usize::try_from(divisor - U256::ONE).ok(),
                        None => self.expr_upper_bound_usize_cached(left, bounds),
                    },
                    SymBinOp::And => {
                        let left_bound = self.expr_upper_bound_usize_cached(left, bounds);
                        min_bound(left_bound, self.expr_upper_bound_usize_cached(right, bounds))
                    }
                    SymBinOp::Shr => {
                        let shift = right.as_const()?;
                        if shift >= U256::from(256) {
                            return Some(0);
                        }
                        let shift = usize::try_from(shift).ok()?;
                        let shifted_bound =
                            self.expr_upper_bound_usize_cached(left, bounds).map(|left| {
                                if shift >= usize::BITS as usize { 0 } else { left >> shift }
                            });
                        // Any word shifted right by `shift` is below `2^(256 - shift)`, which
                        // bounds field extractions such as `(x << 48) >> 232` whose operand has
                        // no bound.
                        let word_bound = shift
                            .checked_sub(256 - usize::BITS as usize)
                            .map(|excess| usize::MAX >> excess);
                        min_bound(shifted_bound, word_bound)
                    }
                    SymBinOp::Sub => {
                        if let Some(difference) = left
                            .constant_difference(right)
                            .and_then(|difference| usize::try_from(difference).ok())
                        {
                            return Some(difference);
                        }
                        let left_bound = self.expr_upper_bound_usize_cached(left, bounds)?;
                        self.expressions_are_unsigned_ordered(right, left, bounds)
                            .then_some(left_bound)
                    }
                    SymBinOp::Shl => match right.as_const() {
                        Some(shift) if shift >= U256::from(256) => Some(0),
                        Some(shift) => usize::try_from(shift).ok().and_then(|shift| {
                            let bound = self.expr_upper_bound_usize_cached(left, bounds)?;
                            if bound == 0 {
                                return Some(0);
                            }
                            let factor = 1usize.checked_shl(u32::try_from(shift).ok()?)?;
                            bound.checked_mul(factor)
                        }),
                        None => None,
                    },
                    SymBinOp::SDiv
                    | SymBinOp::SRem
                    | SymBinOp::Or
                    | SymBinOp::Xor
                    | SymBinOp::Sar
                    | SymBinOp::MulHigh => None,
                },
                SymExprKind::Const(_)
                | SymExprKind::Var(_)
                | SymExprKind::GasLeft(_)
                | SymExprKind::Keccak { .. }
                | SymExprKind::Hash { .. }
                | SymExprKind::Not(_) => None,
            }
        });

        let bound = min_bound(constraint_bound, structural_bound);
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
        bounds.ordering.insert(key, ordered);
        ordered
    }

    fn expr_lower_bound_usize(&self, expr: &SymExpr, bounds: &mut BoundAnalysis) -> usize {
        if let Some(bound) = bounds.lower.get(expr) {
            return *bound;
        }
        if let Some(value) = expr.as_const().and_then(|value| usize::try_from(value).ok()) {
            return value;
        }
        let Some(next) = bounds.remaining.checked_sub(1) else {
            return 0;
        };
        bounds.remaining = next;

        let bound = match expr.kind() {
            SymExprKind::Ite(_, left, right) | SymExprKind::BinOp(SymBinOp::Or, left, right) => {
                let left_bound = self.expr_lower_bound_usize(left, bounds);
                let right_bound = self.expr_lower_bound_usize(right, bounds);
                if matches!(expr.kind(), SymExprKind::Ite(..)) {
                    left_bound.min(right_bound)
                } else {
                    left_bound.max(right_bound)
                }
            }
            SymExprKind::BinOp(SymBinOp::Add, left, right) => {
                let no_wrap = self.expr_upper_bound_usize_cached(left, bounds).and_then(|left| {
                    left.checked_add(self.expr_upper_bound_usize_cached(right, bounds)?)
                });
                if no_wrap.is_some() {
                    let left = self.expr_lower_bound_usize(left, bounds);
                    let right = self.expr_lower_bound_usize(right, bounds);
                    left.checked_add(right).unwrap_or_default()
                } else {
                    0
                }
            }
            SymExprKind::BinOp(SymBinOp::Sub, left, right) => left
                .constant_difference(right)
                .and_then(|difference| usize::try_from(difference).ok())
                .unwrap_or_default(),
            // A constant here does not fit `usize`.
            SymExprKind::Const(_)
            | SymExprKind::Var(_)
            | SymExprKind::GasLeft(_)
            | SymExprKind::Keccak { .. }
            | SymExprKind::Hash { .. }
            | SymExprKind::Not(_)
            | SymExprKind::BinOp(..)
            | SymExprKind::TernOp(..) => 0,
        };
        bounds.lower.insert(expr.clone(), bound);
        bound
    }

    pub(crate) fn constraint_upper_bound_usize(&self, expr: &SymExpr) -> Option<usize> {
        self.constraints.iter().filter_map(|constraint| constraint.upper_bound_usize(expr)).min()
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

    pub(crate) fn balance(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
    ) -> Result<SymExpr, SymbolicError> {
        let balance = self.world.current_balance_word_for_address(cx, executor, address)?;
        self.link_account_constraints();
        Ok(balance)
    }

    pub(crate) fn balance_word(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address_expr: SymExpr,
    ) -> Result<SymExpr, SymbolicError> {
        let word = self.world.current_balance_word(cx, executor, address_expr)?;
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

    /// Ends the alias of each address word the path constraints now fix, so calls and frames find
    /// the state written through the word on the account the word names. Outside equivalence
    /// mode, reads of that account already see the state on the representative account.
    pub(crate) fn settle_fixed_addresses(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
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
            if self.world.created_accounts.contains(&representative) {
                continue;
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
                self.world.settle_symbolic_address(&word, representative, account);
                continue;
            }
            // A waiting frame that runs the code of the representative account keeps its address.
            if self.waiting_accounts.contains(&representative) {
                return Err(SymbolicError::Unsupported(
                    "symbolic address fixed in a call that the code at it made",
                ));
            }
            if self.world.state_conflicts(executor, representative, account) {
                return Err(SymbolicError::Unsupported(
                    "symbolic address fixed to an account the run knew only after state was \
                     written through the address",
                ));
            }
            if self.persistent_accounts.remove(&representative) {
                self.persistent_accounts.insert(account);
            }
            // A failed frame replays these writes on a world that may not know the alias.
            for write in &mut self.persistent_writes {
                if let PersistentWrite::Balance { address, .. }
                | PersistentWrite::Nonce { address, .. } = write
                    && *address == representative
                {
                    *address = account;
                }
            }
            // What the account held before the run counts, also where the run learns it only now.
            if self.world.may_name_late_account(executor, representative) {
                self.world.record_state_read(account);
                let held = executor.backend.basic(account)?.unwrap_or_default();
                let world = Arc::make_mut(&mut self.world.state);
                if let Some(counted) = world.paid_balances.remove(&representative)
                    && !counted.contains(&account)
                    && let Some(balance) = world.balances.get_mut(&representative)
                {
                    let held = SymExpr::constant(cx, held.balance);
                    *balance = SymMemory::saturating_add_word(cx, balance.clone(), held);
                }
                if !world.set_nonces.contains(&representative)
                    && let Some(nonce) = world.nonces.get_mut(&representative)
                {
                    *nonce = nonce.saturating_add(held.nonce);
                }
            }
            self.world.settle_symbolic_address(&word, representative, account);
            let frame = &mut self.frame;
            for frame_address in [
                &mut frame.address,
                &mut frame.storage_address,
                &mut frame.caller,
                &mut self.origin,
            ] {
                if *frame_address == representative {
                    *frame_address = account;
                }
            }
        }
        Ok(())
    }

    /// Makes the address word `word` of a CREATE2 that collided with the account at `account`
    /// name that account, as this path's constraints equate their addresses.
    pub(crate) fn alias_collided_address(
        &mut self,
        word: &SymExpr,
        account: Address,
    ) -> Result<(), SymbolicError> {
        if word.as_const().is_none() {
            self.world.alias_symbolic_address(word.clone(), account);
        } else if self.world.placeholder_word(account).is_some() {
            // A concrete address names its own account, so the contract would have to move off
            // its placeholder, and reads of the concrete address may already have seen it empty.
            return Err(SymbolicError::Unsupported(
                "CREATE2 at a concrete address colliding with a contract at a symbolic address",
            ));
        }
        Ok(())
    }

    pub(crate) fn address_or_symbolic_slot(&mut self, cx: &mut SymCx, expr: SymExpr) -> Address {
        self.symbolic_address_slot(cx, expr)
    }

    /// Resolves `expr` to its concrete address, an existing alias's representative account, or a
    /// fresh representative account.
    ///
    /// When another non-created symbolic address is already aliased on this path and its
    /// low-160-bit equality with `expr` is neither proven nor ruled out, records a split condition
    /// when concrete-ITE split recording is active so the caller forks `expr == other` before
    /// assigning a distinct representative account.
    pub(crate) fn symbolic_address_slot(&mut self, cx: &mut SymCx, expr: SymExpr) -> Address {
        let canonical = self.world.canonical_alias_word(&expr);
        if let Some(value) = self.constrained_word(cx, &canonical) {
            return word_to_address(value);
        }
        let addr_word = canonical.clone().address_operand(cx);
        if let Some(value) = self.constrained_word(cx, &addr_word) {
            return word_to_address(value);
        }
        if let Some(address) = self.world.resolve_address(&canonical) {
            return address;
        }
        let existing_aliases = self.world.non_created_symbolic_address_aliases();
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
                return self.world.representative_account(&canonical);
            }
        }
        self.world.insert_symbolic_address_slot(canonical)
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

    /// Links `expr` to an existing non-created symbolic address alias when path constraints
    /// already equate their low 160 bits, returning the canonical word to use for `expr`.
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
        for (existing_word, _) in self.world.non_created_symbolic_address_aliases() {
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

    /// Takes the caller, its word, and the origin for the next call or CREATE, which a prank
    /// may set. Callers resolve prank aliases via [`Self::resolve_prank_addresses`] first; this
    /// only refreshes any slot that path constraints fixed afterwards.
    pub(crate) fn prank_for_next_call(
        &mut self,
        cx: &mut SymCx,
    ) -> (Address, SymExpr, Option<(Address, SymExpr)>) {
        self.refresh_fixed_prank_addresses(cx);
        // Any root call ends an unused single-call prank at this depth, even when it was set by
        // another handler in the same invariant sequence.
        if self.call_depth == 0 {
            self.root_pranks.retain(|_, prank| {
                prank.next_caller = None;
                prank.next_origin = None;
                prank.has_active()
            });
        }
        if let Some((caller, caller_word)) = self.prank.next_caller.take() {
            (caller, caller_word, self.prank.next_origin.take())
        } else {
            match self.prank.persistent_caller.clone() {
                Some((caller, caller_word)) => {
                    self.prank.persistent_used = true;
                    (caller, caller_word, self.prank.persistent_origin.clone())
                }
                None => {
                    (self.address, self.address_word.clone(), self.prank.persistent_origin.clone())
                }
            }
        }
    }

    /// Returns Forge's error for a `vm.prank` or `vm.startPrank` (`persistent`) that would replace
    /// an active prank. Like Forge, root frames share one prank slot, so a prank parked for another
    /// root frame also blocks an overwrite.
    pub(crate) fn prank_overwrite_error(&self, persistent: bool) -> Option<&'static str> {
        let parked = self.root_pranks.values().filter(|_| self.call_depth == 0);
        std::iter::once(&self.prank)
            .chain(parked)
            .find_map(|prank| prank.overwrite_error(persistent))
    }

    /// Resolves a pranked address word to its concrete account or representative symbolic slot.
    pub(crate) fn alias_pranked_address(&mut self, cx: &mut SymCx, word: SymExpr) -> Address {
        let address = self.address_or_symbolic_slot(cx, word.clone());
        if self.constrained_word(cx, &word).is_none() {
            self.world.record_pranked_address(word);
        }
        address
    }

    /// Returns the account the path already fixes the pranked `word` to.
    fn fixed_prank_address(&self, cx: &mut SymCx, word: &SymExpr) -> Option<Address> {
        self.constrained_word(cx, word)
            .or_else(|| {
                let addr = word.clone().address_operand(cx);
                self.constrained_word(cx, &addr)
            })
            .map(word_to_address)
            .or_else(|| self.world.resolve_address(word))
    }

    /// Points each pranked caller and origin at the account the path fixed its word to since it
    /// was resolved.
    fn refresh_fixed_prank_addresses(&mut self, cx: &mut SymCx) {
        let mut prank = std::mem::take(&mut self.prank);
        for slot in [
            &mut prank.next_caller,
            &mut prank.next_origin,
            &mut prank.persistent_caller,
            &mut prank.persistent_origin,
        ] {
            if let Some((address, word)) = slot
                && let Some(fixed) = self.fixed_prank_address(cx, word)
            {
                *address = fixed;
            }
        }
        self.prank = prank;
    }

    /// Resolves the pranked caller and origin accounts from their words again, so a word the
    /// path fixed after the prank, such as one the pranked call forked, names its account.
    ///
    /// A word that writes account state and that the path leaves free names no known account,
    /// since the pranked call or CREATE forked it first. A word that writes no account state takes
    /// no alias, so account reads and calls through it stay lazy.
    pub(crate) fn resolve_prank_addresses(
        &mut self,
        cx: &mut SymCx,
        writes_caller: bool,
        writes_origin: bool,
    ) {
        let mut prank = std::mem::take(&mut self.prank);
        for (writes_account, slot) in [
            (writes_caller, &mut prank.next_caller),
            (writes_origin, &mut prank.next_origin),
            (writes_caller, &mut prank.persistent_caller),
            (writes_origin, &mut prank.persistent_origin),
        ] {
            let Some((address, word)) = slot else { continue };
            if writes_account {
                *address = self.alias_pranked_address(cx, word.clone());
            } else if let Some(fixed) = self.fixed_prank_address(cx, word) {
                *address = fixed;
            } else {
                self.world.record_pranked_address(word.clone());
                *address = word.representative_symbolic_address();
            }
        }
        self.prank = prank;
    }

    /// Returns the caller mode, sender, and origin of the nearest prank at or below this frame,
    /// as Forge's `vm.readCallers` reports it.
    pub(crate) fn callers(&self) -> Option<(U256, SymExpr, SymExpr)> {
        let (mode, caller_word, origin) = if let Some((_, caller_word)) = &self.prank.next_caller {
            (U256::from(3), caller_word, &self.prank.next_origin)
        } else if let Some((_, caller_word)) = &self.prank.persistent_caller {
            (U256::from(4), caller_word, &self.prank.persistent_origin)
        } else {
            return self.prank.inherited.clone();
        };
        let origin_word = origin
            .as_ref()
            .map(|(_, origin_word)| origin_word.clone())
            .unwrap_or_else(|| self.origin_word.clone());
        Some((mode, caller_word.clone(), origin_word))
    }

    pub(crate) fn read_callers_words(&self, cx: &mut SymCx) -> Vec<SymExpr> {
        let (mode, caller, origin) = self
            .callers()
            .unwrap_or_else(|| (U256::ZERO, self.origin_word.clone(), self.origin_word.clone()));
        vec![SymExpr::constant(cx, mode), caller, origin]
    }

    pub(crate) fn record_log(&mut self, log: SymbolicLog) {
        if let Some(logs) = &mut self.recorded_logs {
            logs.push(log);
        }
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

    /// Returns whether a call ended with a `vm.expectEmit` expectation unmet.
    pub(crate) fn expected_emit_failed(&self) -> bool {
        self.expected_emits.iter().any(|expected| expected.failed)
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

    pub(crate) fn expectations_satisfied(&self) -> bool {
        self.expected_revert.is_none()
            && self.expected_emits.iter().all(|expected| expected.found || expected.is_forbidden())
            && self.expected_calls.iter().all(ExpectedCall::is_satisfied)
            && self.expected_creates.is_empty()
    }

    /// Sets a balance as `vm.deal` does, recording the write so it survives reverts.
    pub(crate) fn set_persistent_balance(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
        balance: SymExpr,
    ) -> Result<(), SymbolicError> {
        let previous = self.world.balance_word_for_address(cx, executor, address)?;
        let counted = self.world.counted_accounts(executor, address);
        self.world.set_balance_word(cx, address, balance.clone());
        self.persistent_writes.push(PersistentWrite::Balance {
            address,
            balance,
            previous,
            counted,
            written: SymBoolExpr::constant(cx, true),
            absolute: SymBoolExpr::constant(cx, false),
        });
        Ok(())
    }

    /// Returns the code of `address` for a frame that runs or replaces it.
    pub(crate) fn extcode(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
    ) -> Result<SymCode, SymbolicError> {
        self.decide_same_account(cx, address, self.world.written_code.iter().copied().collect())?;
        self.world.extcode(cx, executor, address)
    }

    /// Returns the nonce of `address` for a transaction or cheatcode that needs its value.
    pub(crate) fn nonce(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
    ) -> Result<u64, SymbolicError> {
        self.decide_same_account(cx, address, self.world.nonces.keys().copied().collect())?;
        self.world.nonce(executor, address)
    }

    /// Returns whether `address` has code or a nonce, so no contract can be created there.
    ///
    /// Creating one clears the storage that earlier transactions wrote there, so the path must
    /// also decide whether they wrote it through a symbolic address.
    pub(crate) fn has_code_or_nonce(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
    ) -> Result<bool, SymbolicError> {
        self.extcode(cx, executor, address)?;
        self.nonce(cx, executor, address)?;
        let isolated = self.starts_isolated_transaction(executor);
        let cleared = self
            .world
            .storage
            .iter()
            .chain(&self.world.drawn_slots)
            .filter(|write| isolated || write.transaction < self.world.transaction)
            .map(|write| write.address)
            .collect();
        self.decide_same_account(cx, address, cleared)?;
        self.world.has_code_or_nonce(cx, executor, address)
    }

    /// Requires that the path decides whether `address` is one of `accounts` under another name,
    /// a symbolic address or the account it may name. Where it does not, records the condition as
    /// a split, on which the opcode forks and runs again, and returns an error.
    pub(crate) fn decide_same_account(
        &mut self,
        cx: &mut SymCx,
        address: Address,
        mut accounts: Vec<Address>,
    ) -> Result<(), SymbolicError> {
        accounts.sort_unstable();
        accounts.dedup();
        for account in accounts {
            let same = self.world.same_account(cx, address, account);
            if same.as_const().is_none() && self.constrained_bool(cx, &same) != Some(false) {
                cx.start_recording_concrete_ite_split();
                cx.record_concrete_ite_split(same);
                return Err(SymbolicError::Unsupported(
                    "symbolic address that may name an account with code, a nonce, or storage",
                ));
            }
        }
        Ok(())
    }

    /// Sets a nonce as the nonce cheatcodes do, recording the write so it survives reverts.
    pub(crate) fn set_persistent_nonce(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
        nonce: u64,
    ) -> Result<(), SymbolicError> {
        let previous = self.nonce(cx, executor, address)?;
        // No frame that a replay follows counts up the nonce of a symbolic sender, so the replay
        // can set the nonce where `previous` leaves out what the account had before the run.
        let absolute = !self.world.set_nonces.contains(&address)
            && self.world.may_name_late_account(executor, address);
        self.world.set_nonce(address, nonce);
        Arc::make_mut(&mut self.world.state).set_nonces.insert(address);
        self.persistent_writes.push(PersistentWrite::Nonce {
            address,
            nonce,
            previous,
            created: self.world.was_created_in_current_transaction(address),
            absolute,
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
    /// each replaces the sum so far with the value it left. A write through a symbolic address
    /// belongs to the account the address names.
    pub(crate) fn replay_persistent_writes(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        start: usize,
    ) -> Result<(), SymbolicError> {
        if self.persistent_writes.len() == start {
            return Ok(());
        }
        // The failed frame may have fixed an address through which this world was written.
        self.settle_fixed_addresses(cx, executor)?;
        // Kept in the order the accounts were first written, so the built expressions do not
        // depend on hash order.
        let mut accounts = Vec::new();
        let mut balance_writes = Vec::new();
        // The accounts for which a write replaced what they held before the run.
        let mut replaced = HashSet::<Address>::default();
        // The value of the last absolute write, if any, and the delta since.
        let mut nonce_writes = HashMap::<Address, (Option<u64>, i128)>::default();
        let mut restored = false;
        for write in self.persistent_writes.split_off(start) {
            match write {
                PersistentWrite::Balance {
                    address,
                    balance,
                    previous,
                    counted,
                    written,
                    absolute,
                } => {
                    if counted.is_some() {
                        replaced.insert(address);
                    }
                    let previous = self.world.add_late_accounts(
                        cx,
                        executor,
                        address,
                        counted,
                        previous,
                        |info| info.balance,
                    )?;
                    let absolute = if restored { written.clone() } else { absolute };
                    if !accounts.contains(&address) {
                        accounts.push(address);
                    }
                    balance_writes.push((address, balance, previous, written, absolute));
                }
                PersistentWrite::Nonce { address, nonce, previous, created, absolute } => {
                    if created && !self.world.was_created_in_current_transaction(address) {
                        continue;
                    }
                    let (set, delta) = nonce_writes.entry(address).or_default();
                    if restored || absolute {
                        (*set, *delta) = (Some(nonce), 0);
                    } else {
                        *delta += i128::from(nonce) - i128::from(previous);
                    }
                }
                PersistentWrite::Restore => restored = true,
            }
        }
        // Each account's balance and nonce writes are recorded again as one net change, so an
        // enclosing replay keeps this replay's saturation. A change that leaves the value as it is
        // matters only if an enclosing replay may set that value, which takes an absolute write or
        // an earlier restore, or if the value depended on accounts the run learns later.
        let restored_before =
            self.persistent_writes.iter().any(|write| matches!(write, PersistentWrite::Restore));
        let mut balances = Vec::with_capacity(accounts.len());
        for account in accounts {
            let reverted = self.world.balance_word_for_address(cx, executor, account)?;
            let mut counted = self.world.counted_accounts(executor, account);
            // Where only a SELFDESTRUCT replaced it, the revert gives it back, so the new balance
            // depends on accounts the run learns later as well.
            let paid = counted.is_some() && !replaced.contains(&account);
            let zero = SymExpr::zero(cx);
            // The exact sum of the balance and the deltas, as `high * 2^256 + low` with a signed
            // `high`. A paid balance is added below.
            let mut low = if paid { zero.clone() } else { reverted.clone() };
            let mut high = zero.clone();
            let mut any_written = SymBoolExpr::constant(cx, false);
            let mut any_absolute = SymBoolExpr::constant(cx, false);
            for (address, balance, previous, written, absolute) in &balance_writes {
                let named = self.world.same_account(cx, account, *address);
                let balance = SymExpr::ite(cx, named.clone(), balance.clone(), previous.clone());
                let written = SymBoolExpr::and(cx, vec![named.clone(), written.clone()]);
                let absolute = SymBoolExpr::and(cx, vec![named, absolute.clone()]);
                // A write that left the balance as it was, or that is absolute wherever it was
                // made, adds nothing.
                if balance != *previous && absolute != written {
                    let added = SymExpr::binop(cx, SymBinOp::Add, low.clone(), balance.clone());
                    let carry = SymBoolExpr::cmp(cx, SymCmpOp::Ult, added.clone(), low);
                    let carry = SymExpr::bool_word(cx, carry);
                    let borrow =
                        SymBoolExpr::cmp(cx, SymCmpOp::Ult, added.clone(), previous.clone());
                    let borrow = SymExpr::bool_word(cx, borrow);
                    high = SymExpr::binop(cx, SymBinOp::Add, high, carry);
                    high = SymExpr::binop(cx, SymBinOp::Sub, high, borrow);
                    low = SymExpr::binop(cx, SymBinOp::Sub, added, previous.clone());
                }
                low = SymExpr::ite(cx, absolute.clone(), balance, low);
                high = SymExpr::ite(cx, absolute.clone(), zero.clone(), high);
                any_written = SymBoolExpr::or(cx, vec![any_written, written]);
                any_absolute = SymBoolExpr::or(cx, vec![any_absolute, absolute]);
            }
            if paid {
                // What the account held cannot count where a replay sets the balance, or where the
                // sum takes away from it.
                if restored_before
                    || any_absolute.as_const() != Some(false)
                    || high.as_const() != Some(U256::ZERO)
                {
                    return Err(SymbolicError::Unsupported(
                        "balance set in a failed call that destroyed the account of a symbolic \
                         address",
                    ));
                }
                low = SymMemory::saturating_add_word(cx, reverted.clone(), low);
                counted = None;
            }
            let max = SymExpr::constant(cx, U256::MAX);
            let in_range = SymBoolExpr::eq(cx, high.clone(), zero.clone());
            let saturated = SymExpr::ite(cx, in_range, low, max);
            let negative = SymBoolExpr::cmp(cx, SymCmpOp::Slt, high, zero.clone());
            let balance = SymExpr::ite(cx, negative, zero, saturated);
            if balance == reverted
                && any_absolute.as_const() == Some(false)
                && !restored_before
                && counted.is_none()
            {
                continue;
            }
            balances.push((account, balance, reverted, counted, paid, any_written, any_absolute));
        }
        // Setting the balance of a representative account changes those of the accounts its address
        // may name, so it comes first. Where it names one, the change recorded for it is theirs
        // too.
        balances.sort_by_key(|(address, ..)| self.world.free_address_word(*address).is_none());
        let mut representatives = Vec::new();
        for (address, balance, previous, counted, paid, written, absolute) in balances {
            if paid {
                self.world.set_paid_balance(cx, executor, address, balance.clone());
            } else {
                self.world.set_balance_word(cx, address, balance.clone());
            }
            let named = representatives
                .iter()
                .map(|representative| self.world.same_account(cx, address, *representative))
                .collect();
            let named = SymBoolExpr::or(cx, named);
            let unnamed = named.clone().not(cx);
            if self.world.free_address_word(address).is_some() {
                representatives.push(address);
            }
            self.persistent_writes.push(PersistentWrite::Balance {
                address,
                balance: SymExpr::ite(cx, named, previous.clone(), balance),
                previous,
                counted,
                written: SymBoolExpr::and(cx, vec![unnamed.clone(), written]),
                absolute: SymBoolExpr::and(cx, vec![unnamed, absolute]),
            });
        }
        for (address, (set, delta)) in nonce_writes {
            let previous = self.nonce(cx, executor, address)?;
            let nonce = (i128::from(set.unwrap_or(previous)) + delta).max(0);
            let nonce = u64::try_from(nonce).unwrap_or(u64::MAX);
            if nonce == previous && set.is_none() && !restored_before {
                continue;
            }
            self.world.set_nonce(address, nonce);
            Arc::make_mut(&mut self.world.state).set_nonces.insert(address);
            self.persistent_writes.push(PersistentWrite::Nonce {
                address,
                nonce,
                previous,
                created: self.world.was_created_in_current_transaction(address),
                absolute: set.is_some(),
            });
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
    /// Abstract state of unknown code when the call was made.
    pub(crate) world: SymExpr,
    pub(crate) target: SymExpr,
    pub(crate) value: SymExpr,
    pub(crate) input_len: SymExpr,
    pub(crate) input: SymBytes,
    /// The caller's world when the call was made, whose storage the callee may read.
    pub(crate) caller_world: SymbolicWorld,
    pub(crate) caller_balance: SymExpr,
    /// Number of earlier unknown calls on the same path that had equal inputs.
    pub(crate) ordinal: SymExpr,
    pub(crate) success: SymExpr,
    pub(crate) output_len: SymExpr,
    pub(crate) output: SymBytes,
    /// Abstract state of unknown code after a state-changing call.
    pub(crate) world_after: Option<SymExpr>,
    /// Abstract code, nonces and balances of unknown accounts after a state-changing call. Unlike
    /// `world_after`, this leaves out the value the call transfers, which the world models.
    pub(crate) accounts_after: Option<SymExpr>,
    /// Ether the callee sent back to the caller during a state-changing call.
    pub(crate) ether_in: Option<SymExpr>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SymbolicLog {
    topics: Arc<[SymExpr]>,
    data_len: SymExpr,
    data: SymBytes,
    emitter: Address,
}

impl SymbolicLog {
    pub(crate) fn new(
        topics: Vec<SymExpr>,
        data_len: SymExpr,
        data: SymBytes,
        emitter: Address,
    ) -> Self {
        Self { topics: topics.into(), data_len, data, emitter }
    }

    pub(crate) fn into_parts(self) -> (Arc<[SymExpr]>, SymExpr, SymBytes, Address) {
        (self.topics, self.data_len, self.data, self.emitter)
    }

    pub(crate) fn has_topics(&self) -> bool {
        !self.topics.is_empty()
    }

    pub(crate) fn remap_emitter(&mut self, from: Address, to: Address) {
        if self.emitter == from {
            self.emitter = to;
        }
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
    pub(crate) const fn reverted_by(
        &self,
        callee: Option<Address>,
        first_failed_callee: Option<Address>,
    ) -> Option<Address> {
        if self.count > 1 { callee } else { first_failed_callee }
    }

    /// Returns whether at least one expected revert has already matched.
    pub(crate) const fn matched_any(&self) -> bool {
        self.remaining < self.count
    }

    pub(crate) fn match_condition(
        &self,
        cx: &mut SymCx,
        reverter: Option<Address>,
        return_data: &SymReturnData,
    ) -> Option<SymBoolExpr> {
        let mut conditions = Vec::new();
        // Like Forge, skip the reverter check when no failing call or reverting CREATE was seen.
        if let Some(expected_reverter) = &self.reverter
            && let Some(reverter) = reverter
        {
            conditions.push(expected_reverter.address_match_condition(cx, reverter));
        }
        match &self.data {
            ExpectedRevertData::Any => {}
            ExpectedRevertData::Prefix(prefix) => {
                if return_data.len() < prefix.len() {
                    return None;
                }
                let prefix_len = SymExpr::constant(cx, U256::from(prefix.len()));
                conditions.push(SymBoolExpr::cmp_word_expr(
                    cx,
                    SymCmpOp::Uge,
                    &return_data.len_word,
                    prefix_len,
                ));
                conditions.extend((0..prefix.len()).map(|offset| {
                    let expected = prefix.byte(cx, offset);
                    let actual = return_data.byte(cx, offset);
                    SymBoolExpr::eq(cx, actual, expected)
                }));
            }
            ExpectedRevertData::Exact(data) => {
                // Like Forge, also accept the expected bytes as the message of canonical
                // `Error(string)` or `CheatcodeError(string)` revert data.
                let message = SymbolicAbiValue::String { bytes: data.clone() };
                let message = encode_sequence(cx, [&message]);
                let mut candidates = vec![data.clone()];
                for selector in [Revert::SELECTOR, Vm::CheatcodeError::SELECTOR] {
                    let selector = SymBytes::concrete(cx, selector.to_vec());
                    candidates.push(SymBytes::concat(cx, [selector, message.clone()]));
                }
                let mut matches = Vec::new();
                for candidate in candidates {
                    if let Some(bytes_match) = return_data.bytes.prefix_condition(cx, &candidate) {
                        let len = SymExpr::constant(cx, U256::from(candidate.len()));
                        let len_match = SymBoolExpr::eq(cx, return_data.len_word.clone(), len);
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
    /// `None` when the expectation is symbolic.
    pub(crate) fn mismatch_error(
        &self,
        reverted_by: Option<Address>,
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
    pub(crate) reverted_by: Option<Address>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExpectedCall {
    callee: SymExpr,
    value: Option<U256>,
    gas: Option<u64>,
    min_gas: Option<u64>,
    data: SymBytes,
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
        deployer: Address,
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
        deployer: Address,
        kind: CreateKind,
    ) -> Option<SymBoolExpr> {
        (self.kind == kind).then(|| self.deployer.address_match_condition(cx, deployer))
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

    pub(crate) const fn value(&self) -> Option<U256> {
        self.value
    }

    pub(crate) fn match_condition(
        &self,
        cx: &mut SymCx,
        callee: Address,
        value: Option<U256>,
        gas: &SymExpr,
        calldata: &SymBytes,
    ) -> Result<Option<SymBoolExpr>, SymbolicError> {
        if !self.value.is_none_or(|expected| value == Some(expected))
            || !self.gas_matches(gas, value)?
        {
            return Ok(None);
        }
        Ok(call_match_condition(cx, &self.callee, callee, &self.data, calldata))
    }

    fn gas_matches(&self, gas: &SymExpr, value: Option<U256>) -> Result<bool, SymbolicError> {
        if self.gas.is_none() && self.min_gas.is_none() {
            return Ok(true);
        }
        let mut gas = gas.as_const_or("symbolic expected call gas")?;
        if value.is_some_and(|value| !value.is_zero()) {
            gas = gas.saturating_add(U256::from(CALL_STIPEND));
        }
        Ok(self.gas.is_none_or(|expected| gas == U256::from(expected))
            && self.min_gas.is_none_or(|expected| gas >= U256::from(expected)))
    }

    pub(crate) const fn observe(&mut self) -> bool {
        if self.exact && self.observed >= self.expected {
            return false;
        }
        self.observed = self.observed.saturating_add(1);
        true
    }

    pub(crate) const fn is_satisfied(&self) -> bool {
        if self.exact { self.observed == self.expected } else { self.observed >= self.expected }
    }
}

/// Registers an expected call using the concrete cheatcode's keyed-additive semantics.
pub(crate) fn register_expected_call(
    expected_calls: &mut Vec<ExpectedCall>,
    cx: &mut SymCx,
    expected: ExpectedCall,
) -> Result<(), &'static str> {
    if let Some(existing) = expected_calls.iter_mut().find(|call| {
        let same_filters = call.value == expected.value
            && call.gas == expected.gas
            && call.min_gas == expected.min_gas;
        // An explicit count conflicts even when the filters differ.
        call.callee == expected.callee
            && (call.exact || expected.exact || same_filters)
            && call.data.same_bytes(cx, &expected.data)
    }) {
        if expected.exact {
            return Err("counted expected calls can only bet set once");
        }
        if existing.exact {
            return Err("cannot overwrite a counted expectCall with a non-counted expectCall");
        }
        existing.expected += 1;
    } else {
        expected_calls.push(expected);
    }
    Ok(())
}

#[derive(Clone, Debug)]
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
        callee: Address,
        value: Option<U256>,
        calldata: &SymBytes,
    ) -> Option<SymBoolExpr> {
        if !self.value.is_none_or(|expected| value == Some(expected)) {
            return None;
        }
        call_match_condition(cx, &self.callee, callee, &self.data, calldata)
    }

    pub(crate) fn next_outcome(&mut self, cx: &mut SymCx) -> CallMockOutcome {
        let idx = self.calls.min(self.returns.len().saturating_sub(1));
        self.calls = self.calls.saturating_add(1);
        CallMockOutcome {
            return_data: self.returns.get(idx).cloned().unwrap_or_else(|| SymReturnData::empty(cx)),
            reverts: self.reverts,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CallMockOutcome {
    return_data: SymReturnData,
    reverts: bool,
}

impl CallMockOutcome {
    pub(crate) fn into_parts(self) -> (SymReturnData, bool) {
        (self.return_data, self.reverts)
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

    pub(crate) fn matches_definition(
        &self,
        cx: &mut SymCx,
        callee: &SymExpr,
        data: &SymBytes,
    ) -> bool {
        self.callee == *callee && self.data.same_bytes(cx, data)
    }

    pub(crate) fn calldata_len(&self) -> usize {
        self.data.len()
    }

    pub(crate) const fn target(&self) -> Address {
        self.target
    }

    /// The condition for this mock to match a call whose code address is `code_address`, with
    /// `calldata` matching its data in full or as the selector.
    pub(crate) fn code_match_condition(
        &self,
        cx: &mut SymCx,
        code_address: &SymExpr,
        calldata: &SymBytes,
    ) -> Option<SymBoolExpr> {
        if self.data.len() != calldata.len() && self.data.len() != 4 {
            return None;
        }
        let data_condition = calldata.prefix_condition(cx, &self.data)?;
        let callee_condition = SymBoolExpr::eq(cx, self.callee.clone(), code_address.clone());
        Some(SymBoolExpr::and(cx, vec![callee_condition, data_condition]))
    }

    pub(crate) fn match_condition(
        &self,
        cx: &mut SymCx,
        callee: Address,
        calldata: &SymBytes,
    ) -> Option<SymBoolExpr> {
        call_match_condition(cx, &self.callee, callee, &self.data, calldata)
    }
}

/// Returns the condition for a call to `callee` with `calldata` to match the callee word `word`
/// and to start with `data`.
fn call_match_condition(
    cx: &mut SymCx,
    word: &SymExpr,
    callee: Address,
    data: &SymBytes,
    calldata: &SymBytes,
) -> Option<SymBoolExpr> {
    let data_condition = calldata.prefix_condition(cx, data)?;
    let callee_condition = word.address_match_condition(cx, callee);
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

    pub(crate) fn match_condition(
        &self,
        cx: &mut SymCx,
        template: &SymbolicLog,
        actual: &SymbolicLog,
    ) -> Option<SymBoolExpr> {
        let mut conditions = Vec::new();
        if let Some(expected_emitter) = &self.emitter {
            conditions.push(expected_emitter.address_match_condition(cx, actual.emitter));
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
        memory: &SymMemory,
        args_offset: usize,
    ) -> Result<Self, SymbolicError> {
        Self::from_args(cx, memory, args_offset, false)
    }

    pub(crate) fn from_anonymous_args(
        cx: &mut SymCx,
        memory: &SymMemory,
        args_offset: usize,
    ) -> Result<Self, SymbolicError> {
        Self::from_args(cx, memory, args_offset, true)
    }

    /// Reads the check flags, which start at the first topic for an anonymous event and at the
    /// second otherwise, as the first topic of a non-anonymous event is always checked.
    fn from_args(
        cx: &mut SymCx,
        memory: &SymMemory,
        args_offset: usize,
        anonymous: bool,
    ) -> Result<Self, SymbolicError> {
        let reason =
            if anonymous { "symbolic vm.expectEmitAnonymous" } else { "symbolic vm.expectEmit" };
        let mut flags = [true; 5];
        for (index, flag) in flags[usize::from(!anonymous)..].iter_mut().enumerate() {
            *flag = read_abi_bool_arg(cx, memory, args_offset, index, reason)?;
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
    pub(crate) caller: Address,
    pub(crate) caller_word: SymExpr,
    pub(crate) callvalue: SymExpr,
    pub(crate) is_static: bool,
    pub(crate) is_constructor: bool,
    pub(crate) calldata: SymCalldata,
    pub(crate) stack: SymStack,
    pub(crate) memory: SymMemory,
    pub(crate) return_data: SymReturnData,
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
            caller,
            caller_word: SymExpr::constant(cx, address_word(caller)),
            callvalue,
            is_static,
            is_constructor: false,
            calldata,
            stack: SymStack::default(),
            memory: SymMemory::default(),
            return_data: SymReturnData::empty(cx),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SymbolicPrank {
    next_caller: Option<(Address, SymExpr)>,
    next_origin: Option<(Address, SymExpr)>,
    persistent_caller: Option<(Address, SymExpr)>,
    persistent_origin: Option<(Address, SymExpr)>,
    /// Whether a call used the `vm.startPrank` caller.
    persistent_used: bool,
    /// The caller mode, sender, and origin a caller frame's prank gave this frame. It does not
    /// apply to calls this frame makes, but `vm.readCallers` reports it.
    pub(crate) inherited: Option<(U256, SymExpr, SymExpr)>,
}

impl SymbolicPrank {
    pub(crate) fn set_next(
        &mut self,
        caller: (Address, SymExpr),
        origin: Option<(Address, SymExpr)>,
    ) {
        self.next_caller = Some(caller);
        self.next_origin = origin;
    }

    pub(crate) fn set_persistent(
        &mut self,
        caller: (Address, SymExpr),
        origin: Option<(Address, SymExpr)>,
    ) {
        self.persistent_caller = Some(caller);
        self.persistent_origin = origin;
        self.persistent_used = false;
    }

    /// Returns Forge's error for a `vm.prank` or `vm.startPrank` (`persistent`) that would
    /// replace the active prank.
    pub(crate) const fn overwrite_error(&self, persistent: bool) -> Option<&'static str> {
        if self.next_caller.is_some() || (self.persistent_caller.is_some() && !self.persistent_used)
        {
            Some("cannot overwrite a prank until it is applied at least once")
        } else if self.persistent_caller.is_some() && !persistent {
            Some(
                "cannot override an ongoing prank with a single vm.prank; use vm.startPrank to \
                 override the current prank",
            )
        } else {
            None
        }
    }

    /// Ends this frame's prank. Like Forge, a caller frame's prank stays visible.
    pub(crate) fn stop(&mut self) {
        *self = Self { inherited: self.inherited.take(), ..Self::default() };
    }

    pub(crate) const fn has_active(&self) -> bool {
        self.next_caller.is_some()
            || self.next_origin.is_some()
            || self.persistent_caller.is_some()
            || self.persistent_origin.is_some()
    }

    /// Returns the caller words of this prank.
    pub(crate) fn caller_words(&self) -> impl Iterator<Item = &SymExpr> {
        [&self.next_caller, &self.persistent_caller].into_iter().flatten().map(|(_, word)| word)
    }

    /// Returns the origin words of this prank.
    pub(crate) fn origin_words(&self) -> impl Iterator<Item = &SymExpr> {
        [&self.next_origin, &self.persistent_origin].into_iter().flatten().map(|(_, word)| word)
    }

    /// Returns the caller and origin words of this prank.
    pub(crate) fn words(&self) -> impl Iterator<Item = &SymExpr> {
        [&self.next_caller, &self.next_origin, &self.persistent_caller, &self.persistent_origin]
            .into_iter()
            .flatten()
            .map(|(_, word)| word)
    }

    /// Returns whether this prank names `expr` as a caller or origin word.
    pub(crate) fn mentions_address(&self, expr: &SymExpr) -> bool {
        self.words().any(|word| word == expr || expr.symbolic_address_equivalent(word))
    }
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

    /// Returns `base` with the `writes` to `key` of any of `accounts` applied in order.
    fn select_from(
        cx: &mut SymCx,
        writes: &[Self],
        accounts: &[(Address, SymBoolExpr)],
        key: SymExpr,
        base: SymExpr,
    ) -> SymExpr {
        let mut value = base;
        for write in writes {
            let Some(guard) = named_guard(cx, accounts, write.address, &write.guard) else {
                continue;
            };
            let write_value = SymExpr::ite(cx, guard, write.value.clone(), value.clone());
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
    /// On a fork, each representative account whose entry in `balances` only payments changed,
    /// with the accounts that the run knew then. The entry leaves out what any other account that
    /// the address names held before the run.
    paid_balances: HashMap<Address, Vec<Address>>,
    code_cache: HashMap<Address, SymCode>,
    /// Accounts whose code was written during the run; `code_cache` also holds backend reads.
    written_code: HashSet<Address>,
    nonces: HashMap<Address, u64>,
    /// Accounts whose nonce a cheatcode or a deletion set. On a fork, the entry in `nonces` of any
    /// other representative account counts up from zero, so it leaves out the nonce that the
    /// account which the address names had before the run.
    set_nonces: HashSet<Address>,
    /// Accounts whose balance, nonce, or storage the run read, recorded where the world answers
    /// each query, so every opcode and cheatcode observation is covered. Outside equivalence mode
    /// also those that the run reached before a revert or a restore.
    state_reads: HashSet<Address>,
    existing_accounts: HashSet<Address>,
    /// Accounts that stand for a symbolic address, also one that a query loaded without an alias.
    /// No other symbolic address names such an account.
    representative_accounts: HashSet<Address>,
    destroyed_accounts: HashSet<Address>,
    pending_selfdestructs: HashSet<Address>,
    arbitrary_storage_accounts: HashMap<Address, bool>,
    arbitrary_storage_copies: HashMap<Address, Address>,
    arbitrary_storage_all: bool,
    zero_init_symbolic_storage: bool,
    /// First base read of each symbolic key. Which `setUp` slot a key selects depends on the slot
    /// hashes the run has seen, so later reads reuse it.
    symbolic_key_base_reads: HashMap<(Address, SymExpr), SymExpr>,
    /// Equivalence-checking account mode: accounts that are not created here and have no known
    /// code — including Foundry's harness addresses (`CHEATCODE_ADDRESS`,
    /// `SYMBOLIC_VM_COMPAT_ADDRESS`, and `HARDHAT_CONSOLE_ADDRESS`) — are treated as ordinary
    /// unknown accounts whose balance, code size, and code hash are symbolic and whose calls are
    /// abstracted. Must only be enabled together with `SymbolicExecutor::equivalence`, which gates
    /// executor-side harness interception identically.
    symbolic_accounts: bool,
    /// Unknown external accounts whose code size or code hash was read, in first-seen order:
    /// `(address_word, account)` with `address_word` masked to 160 bits.
    symbolic_code_accounts: Vec<(SymExpr, Address)>,
    /// Unknown external accounts whose `EXTCODEHASH` was read.
    symbolic_codehash_accounts: HashSet<Address>,
    /// Accounts whose symbolic `balance_{account:?}` was read, in first-seen order:
    /// `(address_word, account)` with `address_word` masked to 160 bits.
    symbolic_balance_reads: Vec<(SymExpr, Address)>,
    /// State-changing calls into unknown code, in order: `(caller, accounts_after)`, where
    /// `accounts_after` is [`UnknownCall::accounts_after`].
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
    /// The representative account of an address word with each concrete account that the path
    /// constraints say the word does not name, so reads and writes leave the pair out.
    distinct_accounts: HashSet<(Address, Address)>,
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
    /// Slots that were read or written, with the last [`SymbolicWorld::transaction`] that did.
    /// Like in Forge's journal, they stay loaded when a call of that transaction reverts.
    loaded_slots: Vec<(Address, SymExpr, u64)>,
    /// Counts the journal states that reverts, transactions, and resets of arbitrary storage
    /// start, so reads of untracked journal values in different states use different symbols.
    journal_generation: u64,
    /// Set by a `vm.roll` whose block numbers the path does not fix, where Forge fills EIP-2935
    /// history with writes the world does not hold, or a `vm.etch` that replaces the history
    /// contract where the world cannot clear the ring as Forge does. Reverts and snapshot restores
    /// clear it with the rest of the world.
    eip2935_history_unknown: bool,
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
    /// Returns where the marks of any of `accounts` in `marks` cover `key`. Keys compare like
    /// those of storage writes, so a mark covers a read exactly where a write to its slot would.
    fn covers(
        cx: &mut SymCx,
        marks: &[Self],
        accounts: &[(Address, SymBoolExpr)],
        key: &SymExpr,
    ) -> SymBoolExpr {
        let mut conditions = Vec::new();
        for mark in marks {
            let Some(guard) = named_guard(cx, accounts, mark.address, &mark.guard) else {
                continue;
            };
            let covered = match &mark.slot {
                Some(slot) => key.storage_key_eq(cx, slot),
                None => SymBoolExpr::constant(cx, true),
            };
            conditions.push(SymBoolExpr::and(cx, vec![guard, covered]));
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

/// Returns the condition under which a storage write or mark of `address` made under `guard`
/// lands on the account that `accounts` lists the names of, or `None` where it never does.
fn named_guard(
    cx: &mut SymCx,
    accounts: &[(Address, SymBoolExpr)],
    address: Address,
    guard: &Option<SymBoolExpr>,
) -> Option<SymBoolExpr> {
    let (_, named) = accounts.iter().find(|(account, _)| *account == address)?;
    Some(match guard {
        Some(guard) => SymBoolExpr::and(cx, vec![guard.clone(), named.clone()]),
        None => named.clone(),
    })
}

#[derive(Clone, Debug)]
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
    /// Deletes the accounts that self-destructed in the transaction that just ended.
    fn apply_pending_selfdestructs(&mut self, cx: &mut SymCx) {
        for address in std::mem::take(&mut self.pending_selfdestructs) {
            let zero = SymExpr::zero(cx);
            self.set_balance(cx, address, zero);
            self.nonces.insert(address, 0);
            self.set_nonces.insert(address);
            self.code_cache.insert(address, SymCode::empty(cx));
            self.written_code.insert(address);
            let mut storage = std::mem::take(&mut self.storage);
            storage.retain_mut(|write| {
                // A write to an account that may be the deleted one stays where it is another.
                let other = self.same_account(cx, address, write.address).not(cx);
                if other.as_const() != Some(true) {
                    let guard = write.guard.take().into_iter().chain([other]).collect();
                    write.guard = Some(SymBoolExpr::and(cx, guard));
                }
                write.guard.as_ref().is_none_or(|guard| guard.as_const() != Some(false))
            });
            self.storage = storage;
            self.transient_storage.retain(|write| write.address != address);
            // A deleted account reads zero storage like a fresh one. The representative account
            // of a symbolic address does already, and still stands for the address.
            if self.free_address_word(address).is_none() {
                self.created_accounts.insert(address);
            }
            self.existing_accounts.remove(&address);
            self.destroyed_accounts.insert(address);
        }
    }

    /// Returns the symbolic address word that the account at `address` stands for while the word
    /// may still name a concrete account. A contract the run created at a symbolic address is
    /// no other account the run knows.
    fn free_address_word(&self, address: Address) -> Option<&SymExpr> {
        if !self.representative_accounts.contains(&address)
            || self.created_accounts.contains(&address)
        {
            return None;
        }
        self.symbolic_address_aliases
            .iter()
            .find_map(|(word, account)| (*account == address).then_some(word))
    }

    /// Returns the address word and the concrete account where one of `left` and `right` is the
    /// representative account of a free word that may name the other. An equivalence check
    /// compares the accounts of its programs by their words instead.
    fn may_name_account(&self, left: Address, right: Address) -> Option<(&SymExpr, Address)> {
        if self.symbolic_accounts || self.symbolic_address_aliases.is_empty() {
            return None;
        }
        [(left, right), (right, left)].into_iter().find_map(|(representative, account)| {
            let word = self.free_address_word(representative)?;
            (!self.representative_accounts.contains(&account)
                && !self.distinct_accounts.contains(&(representative, account)))
            .then_some((word, account))
        })
    }

    /// Returns the condition under which `left` and `right` are the same account.
    pub(crate) fn same_account(
        &self,
        cx: &mut SymCx,
        left: Address,
        right: Address,
    ) -> SymBoolExpr {
        match self.may_name_account(left, right) {
            Some((word, account)) => {
                let word = word.clone().address_operand(cx);
                SymBoolExpr::eq_word_const(cx, &word, address_word(account))
            }
            None => SymBoolExpr::constant(cx, left == right),
        }
    }

    /// Returns the accounts whose storage writes and marks may be ones of `address`, each with
    /// the condition under which they are.
    fn storage_accounts(&self, cx: &mut SymCx, address: Address) -> Vec<(Address, SymBoolExpr)> {
        let mut accounts = vec![address];
        if !self.symbolic_address_aliases.is_empty() {
            accounts.extend(self.storage.iter().map(|write| write.address));
            accounts.extend(self.explicit_slots.iter().map(|mark| mark.address));
            accounts.sort_unstable();
            accounts.dedup();
        }
        accounts
            .into_iter()
            .map(|account| (account, self.same_account(cx, address, account)))
            .filter(|(_, named)| named.as_const() != Some(false))
            .collect()
    }

    /// Sets the balance of `address`. The entry of a concrete account in `balances` holds
    /// whatever the symbolic addresses name, so a write through one also changes the entries of
    /// the accounts it may name.
    fn set_balance(&mut self, cx: &mut SymCx, address: Address, value: SymExpr) {
        let account_exists = value.as_const() != Some(U256::ZERO);
        let mut entries = Vec::new();
        if self.free_address_word(address).is_some() {
            let mut accounts = self.balances.keys().copied().collect::<Vec<_>>();
            accounts.sort_unstable();
            for account in accounts {
                let named = self.same_account(cx, address, account);
                if account != address && named.as_const() != Some(false) {
                    let own = self.balances[&account].clone();
                    entries.push((account, SymExpr::ite(cx, named, value.clone(), own)));
                }
            }
        }
        entries.push((address, value));
        self.paid_balances.remove(&address);
        for (account, balance) in entries {
            self.balances.insert(account, balance);
            if account_exists {
                self.existing_accounts.insert(account);
                self.destroyed_accounts.remove(&account);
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
                || self.arbitrary_storage_copies.contains_key(&address);
            // Forge copies only changed slots. Even a slot written then restored reads as zero.
            let key = SymExpr::constant(cx, slot);
            let base = self.storage_base(cx, executor, address, &key, Some(slot))?;
            let accounts = self.storage_accounts(cx, address);
            let after = StorageWrite::select_from(cx, &self.storage, &accounts, key, base.clone());
            let unchanged = SymBoolExpr::eq(cx, after.clone(), base);
            let zero = SymExpr::zero(cx);
            return Ok(SymExpr::ite(cx, unchanged, zero, after));
        }
        self.record_state_read(address);
        let read_key = concrete_key.map_or_else(|| key.clone(), |key| SymExpr::constant(cx, key));
        self.record_loaded_slot(address, &read_key);
        if let Some(value) =
            self.arbitrary_storage_read(cx, executor, address, &key, concrete_key, cheatcode)?
        {
            return Ok(value);
        }
        let base = self.storage_base(cx, executor, address, &key, concrete_key)?;
        let accounts = self.storage_accounts(cx, address);
        Ok(StorageWrite::select_from(cx, &self.storage, &accounts, read_key, base))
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
        let accounts = self.storage_accounts(cx, CHEATCODE_ADDRESS);
        Ok(StorageWrite::select_from(cx, &self.storage, &accounts, key, base))
    }

    /// Returns the distinct storage keys written to `address` in this world, oldest first.
    pub(crate) fn storage_write_keys(&self, address: Address) -> Vec<SymExpr> {
        let mut keys = Vec::new();
        for key in self.written_storage_keys(Some(address)) {
            if !keys.contains(key) {
                keys.push(key.clone());
            }
        }
        keys
    }

    /// Returns the key of every storage write in this world, only of writes that may land on
    /// `address` when given.
    pub(crate) fn written_storage_keys(
        &self,
        address: Option<Address>,
    ) -> impl Iterator<Item = &SymExpr> {
        self.storage
            .iter()
            .filter(move |write| {
                address.is_none_or(|address| {
                    write.address == address
                        || self.may_name_account(write.address, address).is_some()
                })
            })
            .map(|write| &write.key)
    }

    /// Returns every account whose balance this world changed or destroyed.
    pub(crate) fn balance_addresses(&self) -> Vec<Address> {
        let mut addresses = self.balances.keys().copied().collect::<Vec<_>>();
        for address in &self.destroyed_accounts {
            if !addresses.contains(address) {
                addresses.push(*address);
            }
        }
        addresses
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
            || is_precompile_for_spec(address, executor.spec_id)
        {
            return Ok(false);
        }
        Ok(self.extcode(cx, executor, address)?.is_empty())
    }

    pub(crate) fn tload(&self, cx: &mut SymCx, address: Address, key: SymExpr) -> SymExpr {
        let base = SymExpr::zero(cx);
        let accounts = [(address, SymBoolExpr::constant(cx, true))];
        StorageWrite::select_from(cx, &self.transient_storage, &accounts, key, base)
    }

    pub(crate) fn tstore(&mut self, address: Address, key: SymExpr, value: SymExpr) {
        let write = StorageWrite::new(address, key, value, self.transaction);
        Arc::make_mut(&mut self.state).transient_storage.push(write);
    }

    /// Clears transaction-scoped state at a top-level call boundary.
    pub(crate) fn clear_transaction_scoped_state(&mut self, cx: &mut SymCx) {
        self.start_journal_generation();
        let state = Arc::make_mut(&mut self.state);
        state.apply_pending_selfdestructs(cx);
        self.start_top_level_transaction();
        for snapshot in self.snapshots.values_mut() {
            snapshot.transaction = None;
        }
    }

    /// Starts a transaction that continues none of the state of the one before it.
    fn start_top_level_transaction(&mut self) {
        let state = Arc::make_mut(&mut self.state);
        state.transient_storage.clear();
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
        let loads = self.loaded_slots.iter().map(|(.., transaction)| *transaction);
        self.transaction = writes.chain(loads).fold(self.transaction, u64::max) + 1;
    }

    /// Records that the running transaction creates `address`. Like in Forge, the contract does
    /// not see storage that the account got before this transaction, such as from `vm.store`.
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
            let Some(value) = model.get(symbol).copied() else { continue };
            for slot in slots {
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
            let Some(value) = model.get(symbol).copied() else { continue };
            for (address, key) in reads {
                // Calldata materialization sets unassigned input words to zero. Use the same
                // defaults here, while keeping reads that depend on unknown internal values out.
                let mut vars = SymbolicVars::default();
                key.collect_eval_vars(&mut vars);
                if vars.iter().any(|var| !model.contains_key(var) && !cx.is_replayable_input(*var))
                {
                    continue;
                }
                let slot = key.eval_model(model)?;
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
            .map(|((address, slot), value)| SymbolicStorageAssignment { address, slot, value })
            .collect())
    }

    pub(crate) fn resolve_address(&self, expr: &SymExpr) -> Option<Address> {
        expr.as_const()
            .map(word_to_address)
            .or_else(|| self.alias_entry(expr).map(|(_, address)| address))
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

    pub(crate) fn non_created_symbolic_address_aliases(&self) -> Vec<(SymExpr, Address)> {
        let mut aliases = self
            .symbolic_address_aliases
            .iter()
            .filter(|(_, rep)| !self.created_accounts.contains(*rep))
            .map(|(word, rep)| (word.clone(), *rep))
            .collect::<Vec<_>>();
        aliases.sort_by_key(|(_, rep)| *rep);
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

    /// Allocates or looks up the representative account for a `CREATE2` address word, whose
    /// collisions with existing accounts are handled separately via `hashed_address_collisions`.
    pub(crate) fn create2_symbolic_address_slot(&mut self, expr: SymExpr) -> Address {
        self.insert_symbolic_address_slot(expr)
    }

    fn insert_symbolic_address_slot(&mut self, expr: SymExpr) -> Address {
        if let Some(address) = expr.as_const().map(word_to_address) {
            return address;
        }
        if let Some((_, address)) = self.alias_entry(&expr) {
            return address;
        }
        let address = self.representative_account(&expr);
        Arc::make_mut(&mut self.state).symbolic_address_aliases.insert(expr, address);
        address
    }

    /// Returns the account that stands for the symbolic address word `expr` and records it as one.
    fn representative_account(&mut self, expr: &SymExpr) -> Address {
        let address = expr.representative_symbolic_address();
        if !self.representative_accounts.contains(&address) {
            Arc::make_mut(&mut self.state).representative_accounts.insert(address);
        }
        address
    }

    /// Records that the path rules out that the address word `expr` names any of `accounts`.
    pub(crate) fn record_distinct_accounts(&mut self, expr: &SymExpr, accounts: &[Address]) {
        let representative = self.placeholder_address(expr);
        Arc::make_mut(&mut self.state)
            .distinct_accounts
            .extend(accounts.iter().map(|account| (representative, *account)));
    }

    /// Records that the address word `expr`, where a contract is created, names no account that
    /// exists, which still holds once a failed frame undoes the creation. An account with only a
    /// balance may be the one at a recorded hash.
    pub(crate) fn record_created_address(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        expr: &SymExpr,
    ) -> Result<(), SymbolicError> {
        if self.symbolic_accounts || expr.as_const().is_some() {
            return Ok(());
        }
        let mut accounts = Vec::new();
        for account in self.concrete_alias_candidates(executor) {
            if self.has_code_or_nonce(cx, executor, account)?
                || self.existing_accounts.contains(&account)
                    && cx.concrete_keccak_with_address(address_word(account)).is_none()
            {
                accounts.push(account);
            }
        }
        self.record_distinct_accounts(expr, &accounts);
        Ok(())
    }

    /// Returns the concrete accounts the run knows that the address word `expr` may name.
    pub(crate) fn undecided_accounts(
        &self,
        executor: &ExecutorView<'_>,
        expr: &SymExpr,
    ) -> Vec<Address> {
        let representative = self.placeholder_address(expr);
        let mut accounts = self.concrete_alias_candidates(executor);
        accounts.retain(|account| !self.distinct_accounts.contains(&(representative, *account)));
        accounts
    }

    /// Returns the account that stands for the address word `expr`, also without an alias.
    fn placeholder_address(&self, expr: &SymExpr) -> Address {
        self.alias_entry(expr)
            .map_or_else(|| expr.representative_symbolic_address(), |(_, address)| address)
    }

    /// Returns whether the address word `expr` has an alias whose representative account holds
    /// state the world wrote, such as a balance, nonce, code, or storage.
    pub(crate) fn alias_holds_state(&self, expr: &SymExpr) -> bool {
        self.alias_entry(expr)
            .is_some_and(|(_, representative)| self.representative_holds_state(representative))
    }

    /// Returns whether the address word `expr` has an alias.
    pub(crate) fn has_alias(&self, expr: &SymExpr) -> bool {
        self.alias_entry(expr).is_some()
    }

    /// Returns whether the address word `expr` has an alias to a contract the run created.
    pub(crate) fn names_created_account(&self, expr: &SymExpr) -> bool {
        self.alias_entry(expr).is_some_and(|(_, address)| self.created_accounts.contains(&address))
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

    pub(crate) fn representative_holds_state(&self, representative: Address) -> bool {
        self.balances.contains_key(&representative)
            || self.nonces.contains_key(&representative)
            || self.written_code.contains(&representative)
            || self.storage.iter().any(|write| write.address == representative)
            || self.arbitrary_storage_accounts.contains_key(&representative)
    }

    pub(crate) fn record_state_read(&mut self, address: Address) {
        self.check_legacy_failed_account(address);
        if !self.state_reads.contains(&address) {
            Arc::make_mut(&mut self.state).state_reads.insert(address);
        }
    }

    /// Returns whether the run wrote code, a nonce, or storage through a symbolic address that may
    /// still name a concrete account.
    pub(crate) fn has_free_code_nonce_or_storage(&self) -> bool {
        !self.symbolic_address_aliases.is_empty()
            && self
                .written_code
                .iter()
                .chain(self.nonces.keys())
                .chain(self.storage.iter().chain(&self.drawn_slots).map(|write| &write.address))
                .any(|address| self.free_address_word(*address).is_some())
    }

    /// Returns every aliased address word with its representative account.
    pub(crate) fn symbolic_address_aliases(&self) -> Vec<(SymExpr, Address)> {
        self.symbolic_address_aliases
            .iter()
            .map(|(word, address)| (word.clone(), *address))
            .collect()
    }

    /// Returns each other account the run created or gave code, a nonce, or a balance, or a
    /// CREATE2 in setup created, other than `address`, with the condition under which the address
    /// word `expr`, the low 160 bits of a Keccak hash or a constant, names it: one at the low 160
    /// bits of a hash, or one at a concrete address whose hash preimage the run recorded.
    pub(crate) fn hashed_address_collisions(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        expr: &SymExpr,
        address: Address,
    ) -> Result<Vec<(SymBoolExpr, Address)>, SymbolicError> {
        // Accounts the test gave code, a nonce, or a balance, as with `vm.etch`, are taken too.
        // So are ones with storage that this transaction loaded, which a contract created there
        // keeps.
        let loaded = self.loaded_slots.iter().filter(|(.., by)| *by >= self.transaction);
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
            "CREATE2 address that may equal an account's address without a hashed preimage",
        );
        let mut conditions = Vec::new();
        for account in candidates {
            let funded = self
                .balances
                .get(&account)
                .is_some_and(|balance| balance.as_const() != Some(U256::ZERO));
            if account == address
                || !(funded
                    || self.has_code_or_nonce(cx, executor, account)?
                    || self
                        .loaded_slot_values(cx, executor, account)?
                        .iter()
                        .any(|value| value.as_const() != Some(U256::ZERO)))
            {
                continue;
            }
            let word = self.symbolic_word_for_address(account);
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
                Some(expr.as_const())
            } else {
                None
            };
            if let Some(other) = other {
                // A constant without a recorded preimage, such as a CREATE address, stays apart
                // from a hashed address, as below.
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

    /// Returns whether the state on the `representative` account of an address word cannot move
    /// onto `address`, the account the path fixed the word to.
    ///
    /// The path decides whether the word names an account before the run gives one of them code or
    /// a nonce while the other has some, so only one holds either. An equivalence check compares
    /// no address words before it moves the state, so the run must not know the account: neither
    /// write state to it nor read state of it that the moved state would change. A backend read
    /// that found no code there only saw that.
    pub(crate) fn state_conflicts(
        &self,
        executor: &ExecutorView<'_>,
        representative: Address,
        address: Address,
    ) -> bool {
        if !self.symbolic_accounts {
            return [representative, address].iter().all(|a| self.written_code.contains(a))
                || [representative, address].iter().all(|a| self.nonces.contains_key(a));
        }
        let only_read_empty_code =
            self.code_cache.get(&address).is_some_and(|code| code.is_empty())
                && !self.existing_accounts.contains(&address)
                && (!executor.account_addresses.contains(&address)
                    || self.ignores_backend_cheatcode_account(executor, address));
        self.representative_holds_state(representative)
            && (self.representative_holds_state(address)
                || self.state_reads.contains(&address)
                || (!only_read_empty_code
                    && self.concrete_alias_candidates(executor).contains(&address)))
    }

    /// Ends the alias of the word `expr`, which the path fixed to the account at `to`: the state
    /// written on its `representative` account moves there, below what the account holds itself.
    pub(crate) fn settle_symbolic_address(
        &mut self,
        expr: &SymExpr,
        representative: Address,
        to: Address,
    ) {
        let state = Arc::make_mut(&mut self.state);
        state.symbolic_address_aliases.remove(expr);
        state
            .pranked_symbolic_addresses
            .retain(|pranked| pranked != expr && !expr.symbolic_address_equivalent(pranked));
        state
            .symbolic_address_equivalences
            .retain(|_, canonical| !canonical.symbolic_address_equivalent(expr));
        // A backend read of an account without written code only caches that code.
        let cached = if state.written_code.contains(&representative) { to } else { representative };
        if !state.written_code.contains(&cached) {
            state.code_cache.remove(&cached);
        }
        move_account_entry(&mut state.balances, representative, to);
        move_account_entry(&mut state.code_cache, representative, to);
        move_account_entry(&mut state.nonces, representative, to);
        move_account_entry(&mut state.arbitrary_storage_accounts, representative, to);
        move_account_entry(&mut state.arbitrary_storage_copies, representative, to);
        for source in state.arbitrary_storage_copies.values_mut() {
            if *source == representative {
                *source = to;
            }
        }
        // The balance, nonce, and code of a deleted account say already that it is empty, and
        // the account may have a balance since.
        if to != representative {
            state.destroyed_accounts.remove(&representative);
        }
        for set in [
            &mut state.created_accounts,
            &mut state.current_transaction_created_accounts,
            &mut state.written_code,
            &mut state.existing_accounts,
            &mut state.pending_selfdestructs,
        ] {
            if set.remove(&representative) {
                set.insert(to);
            }
        }
        for writes in [&mut state.storage, &mut state.transient_storage, &mut state.drawn_slots] {
            for write in writes {
                if write.address == representative {
                    write.address = to;
                }
            }
        }
        let moved_reads = state
            .symbolic_key_base_reads
            .keys()
            .filter(|(address, _)| *address == representative)
            .cloned()
            .collect::<Vec<_>>();
        for (address, key) in moved_reads {
            if let Some(value) = state.symbolic_key_base_reads.remove(&(address, key.clone())) {
                state.symbolic_key_base_reads.entry((to, key)).or_insert(value);
            }
        }
        for (address, ..) in &mut state.loaded_slots {
            if *address == representative {
                *address = to;
            }
        }
        for marks in
            [&mut state.explicit_slots, &mut state.untracked_slots, &mut state.cached_slots]
        {
            for mut mark in std::mem::take(marks) {
                if mark.address == representative {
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
            if let Some(symbol) = state.concrete_slot_symbols.remove(&(address, slot)) {
                state.concrete_slot_symbols.entry((to, slot)).or_insert(symbol);
            }
        }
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

    /// Returns the aliased words whose variables `expr` mentions, such as the word itself or a
    /// value cast from it, in the order of their representative accounts. A contract created at
    /// a symbolic address is not one that the run knows under another address.
    pub(crate) fn aliased_words_in(&self, expr: &SymExpr) -> Vec<SymExpr> {
        let mut vars = SymbolicVars::default();
        expr.collect_eval_vars(&mut vars);
        if vars.is_empty() {
            return Vec::new();
        }
        self.non_created_symbolic_address_aliases()
            .into_iter()
            .map(|(word, _)| word)
            .filter(|word| {
                let mut word_vars = SymbolicVars::default();
                word.collect_eval_vars(&mut word_vars);
                for (secondary, canonical) in &self.symbolic_address_equivalences {
                    if canonical.symbolic_address_equivalent(word) {
                        secondary.collect_eval_vars(&mut word_vars);
                    }
                }
                word_vars.iter().any(|var| vars.contains(var))
            })
            .collect()
    }

    /// Returns the address word that `address` is the placeholder account of, as for a contract
    /// created at a symbolic address.
    pub(crate) fn placeholder_word(&self, address: Address) -> Option<SymExpr> {
        self.symbolic_address_aliases.iter().find_map(|(word, slot)| {
            (*slot == address && word.representative_symbolic_address() == address)
                .then(|| word.clone())
        })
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
    fn word_for_address(&self, cx: &mut SymCx, address: Address) -> SymExpr {
        self.symbolic_word_for_address(address)
            .unwrap_or_else(|| SymExpr::constant(cx, address_word(address)))
    }

    /// Returns the condition under which `expr` denotes the account at `address`. A
    /// representative account stands for its symbolic address expression, not for its
    /// placeholder address.
    pub(crate) fn symbolic_address_condition(
        &self,
        cx: &mut SymCx,
        expr: &SymExpr,
        address: Address,
    ) -> SymBoolExpr {
        let expr = expr.clone().address_operand(cx);
        let word = self.word_for_address(cx, address).address_operand(cx);
        SymBoolExpr::eq(cx, expr, word)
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
        let observed = self.observed_accounts();
        let transaction = snapshot.transaction;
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
        for (word, account) in &current.symbolic_balance_reads {
            self.record_symbolic_balance_read(word.clone(), *account);
        }
        let state = Arc::make_mut(&mut self.state);
        state.symbolic_codehash_accounts.extend(&current.symbolic_codehash_accounts);
        state.state_reads.extend(observed);
        state.pranked_symbolic_addresses.extend(current.pranked_symbolic_addresses.iter().cloned());
        state.representative_accounts.extend(&current.representative_accounts);
        state.distinct_accounts.extend(&current.distinct_accounts);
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
        if let Some(key) = concrete_key.or_else(|| key.as_const()) {
            return executor
                .backend
                .storage(address, key)
                .map(|value| SymExpr::constant(cx, value));
        }
        if let Some(value) = self.symbolic_key_base_reads.get(&(address, key.clone())) {
            return Ok(value.clone());
        }
        // Unwritten slots are zero under zero-init and abstract otherwise, but the backend's
        // cached slots, such as the slots `setUp` wrote, are known concrete state.
        let value = if self.zero_init_symbolic_storage {
            SymExpr::zero(cx)
        } else {
            let name = symbolic_storage_symbol(cx, address, key);
            // Without a fork the backend holds all storage, so the slot holds zero, unless the
            // account is a symbolic address's representative, which stands for another account.
            if executor.active_fork_id.is_none()
                && self.symbolic_word_for_address(address).is_none()
            {
                cx.record_unloaded_storage(name);
            }
            SymExpr::get_var(cx, name)
        };
        let value = self.select_cached_slots(cx, executor, address, key, value);
        Arc::make_mut(&mut self.state)
            .symbolic_key_base_reads
            .insert((address, key.clone()), value.clone());
        Ok(value)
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
        let account_overwrite = self.arbitrary_storage_accounts.get(&address).copied();
        let copied_source = account_overwrite
            .is_none()
            .then(|| self.arbitrary_storage_copies.get(&address).copied())
            .flatten();
        if account_overwrite.is_none() && copied_source.is_none() && !self.arbitrary_storage_all {
            // Making the storage of a symbolic address arbitrary decided which of the accounts
            // known then it names, but not whether it names one that the run learned of since.
            if self.arbitrary_storage_accounts.keys().any(|account| {
                self.may_name_account(*account, address).is_some_and(|(_, named)| named == address)
            }) {
                return Err(SymbolicError::Unsupported(
                    "account that a symbolic address with arbitrary storage may name",
                ));
            }
            return Ok(None);
        }
        let slot = concrete_key.or_else(|| key.as_const());
        let read_key = slot.map_or_else(|| key.clone(), |slot| SymExpr::constant(cx, slot));
        let accounts = self.storage_accounts(cx, address);
        // `vm.load` draws only for a cold zero slot, also with `overwrite`.
        let overwrite = account_overwrite == Some(true) && !cheatcode;
        // Forge draws nothing for a slot that held a value before the run, except with
        // `overwrite`, whose draws the journal then holds there instead.
        if let Some(slot) = slot
            && account_overwrite != Some(true)
            && !self.arbitrary_storage_all
            && !self.created_accounts.contains(&address)
        {
            let concrete = executor.backend.storage(address, slot)?;
            if !concrete.is_zero() {
                let value = SymExpr::constant(cx, concrete);
                return Ok(Some(StorageWrite::select_from(
                    cx,
                    &self.storage,
                    &accounts,
                    read_key,
                    value,
                )));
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
                let explicit = StorageMark::covers(cx, &self.explicit_slots, &accounts, &read_key);
                let untracked =
                    StorageMark::covers(cx, &self.untracked_slots, &accounts, &read_key);
                let current =
                    self.journal_storage_word(cx, executor, address, &accounts, &read_key)?;
                let zero = SymExpr::zero(cx);
                let cold_zero = SymBoolExpr::eq(cx, current.clone(), zero);
                let not_explicit = explicit.not(cx);
                let draws = SymBoolExpr::and(cx, vec![not_explicit, cold_zero]);
                let base = SymExpr::ite(cx, draws, fresh, current);
                self.journal_or_drawn(cx, address, &read_key, untracked, base)
            };
            return Ok(Some(StorageWrite::select_from(
                cx,
                &self.storage,
                &accounts,
                read_key,
                base,
            )));
        }
        let drawn = self.drawn_storage_word(cx, address, owner, key, slot);
        if !self.arbitrary_storage_accounts.contains_key(&address) && copied_source.is_none() {
            // Under the generic layout, storage that Forge does not make arbitrary holds unknown
            // values from before the run, which reverts restore like any other value.
            return Ok(Some(StorageWrite::select_from(
                cx,
                &self.storage,
                &accounts,
                read_key,
                drawn,
            )));
        }
        let explicit = StorageMark::covers(cx, &self.explicit_slots, &accounts, &read_key);
        let untracked = StorageMark::covers(cx, &self.untracked_slots, &accounts, &read_key);
        let copy_source = self.arbitrary_storage_copies.values().any(|source| *source == address);
        if copied_source.is_none() && account_overwrite != Some(true) && !copy_source {
            // Nothing depends on which slots this storage cached, so a read that may find a
            // write takes the write, and below it the journal or the drawn value. Storage with
            // `overwrite` takes the exact rule below also for `vm.load`, since what it caches
            // decides whether later reads draw.
            let journal = if explicit.as_const() == Some(false) {
                drawn.clone()
            } else {
                let current =
                    self.journal_storage_word(cx, executor, address, &accounts, &read_key)?;
                SymExpr::ite(cx, explicit.clone(), current, drawn.clone())
            };
            let base = self.journal_or_drawn(cx, address, &read_key, untracked.clone(), journal);
            let value =
                StorageWrite::select_from(cx, &self.storage, &accounts, read_key.clone(), base);
            let draws = SymBoolExpr::or(cx, vec![explicit, untracked]).not(cx);
            self.save_draw(cx, address, read_key, drawn, draws);
            return Ok(Some(value));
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
            StorageWrite::select_from(cx, &self.drawn_slots, &accounts, read_key.clone(), original);
        let zero = SymExpr::zero(cx);
        let cold_zero = SymBoolExpr::eq(cx, journal.clone(), zero.clone());
        // Concrete runs find a slot of a copy that a write left at zero cold again, and draw for
        // it unless it is explicit, so a copy draws wherever the slot holds zero.
        let copy_draws = copied_source.is_some().then(|| {
            let current = StorageWrite::select_from(
                cx,
                &self.storage,
                &accounts,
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
            StorageWrite::select_from(cx, &self.storage, &accounts, read_key.clone(), base);
        // A slot that a write of this world covers is warm, so Forge draws nothing for it.
        let written = self.storage_write_condition(cx, &accounts, &read_key);
        let unwritten = written.clone().not(cx);
        let draws = SymBoolExpr::and(cx, vec![base_draws.clone(), unwritten]);
        let owners = [(owner, SymBoolExpr::constant(cx, true))];
        let uncached = StorageMark::covers(cx, &self.cached_slots, &owners, &read_key).not(cx);
        if let Some(source) = copied_source
            && let Some(zero_draws) = copy_draws
        {
            // Forge saves the draw of a copy in its source only where the source has no cached
            // value for the slot, which then becomes the cached one. Only the copy's own
            // explicit slots keep it from drawing, even where its source's slot is explicit.
            let draws = SymBoolExpr::and(cx, vec![not_explicit, zero_draws]);
            // Where the draw lands on a write that left zero, it replaces that write.
            let redraws = SymBoolExpr::and(cx, vec![draws.clone(), written]);
            value = SymExpr::ite(cx, redraws.clone(), drawn.clone(), value);
            let redraws = self.under_account_guard(cx, redraws);
            if redraws.as_const() != Some(false) {
                self.guarded_sstore(address, read_key.clone(), drawn.clone(), redraws);
            }
            let source_saves = SymBoolExpr::and(cx, vec![draws.clone(), uncached]);
            let source_saves = self.under_account_guard(cx, source_saves);
            if source_saves.as_const() != Some(false) {
                self.guarded_sstore(source, read_key.clone(), drawn.clone(), source_saves);
            }
            self.save_draw(cx, address, read_key.clone(), drawn, base_draws);
            self.cache_draw(cx, owner, read_key, draws);
            return Ok(Some(value));
        }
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
            (base_draws, draws)
        };
        self.save_draw(cx, address, read_key.clone(), drawn, saves);
        self.cache_draw(cx, owner, read_key, cache);
        Ok(Some(value))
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
        let has_arbitrary_storage = self.arbitrary_storage_accounts.contains_key(&address);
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

    /// Returns where a write of this world covers `key` of any of `accounts`. Such a slot is
    /// warm, so Forge draws no value for it without `overwrite`.
    fn storage_write_condition(
        &self,
        cx: &mut SymCx,
        accounts: &[(Address, SymBoolExpr)],
        key: &SymExpr,
    ) -> SymBoolExpr {
        let mut conditions = Vec::new();
        for write in &self.storage {
            let Some(guard) = named_guard(cx, accounts, write.address, &write.guard) else {
                continue;
            };
            let covered = SymBoolExpr::eq(cx, key.clone(), write.key.clone());
            conditions.push(SymBoolExpr::and(cx, vec![guard, covered]));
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
        accounts: &[(Address, SymBoolExpr)],
        key: &SymExpr,
    ) -> Result<SymExpr, SymbolicError> {
        let original = self.original_storage_word(cx, executor, address, key)?;
        Ok(StorageWrite::select_from(cx, &self.drawn_slots, accounts, key.clone(), original))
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
                let preferences = &mut self.unaliased_slot_preferences;
                key.clone().select_cached_storage_slot(cx, slot, slot_value, value, preferences)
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

    /// Marks `slot` of `address` as written by `vm.store`. Like Forge's explicit slots, its reads
    /// then return the journal value rather than an arbitrary one.
    pub(crate) fn mark_cheatcode_stored_slot(&mut self, address: Address, slot: SymExpr) {
        let mark = StorageMark { address, slot: Some(slot), guard: None };
        if !self.explicit_slots.contains(&mark) {
            Arc::make_mut(&mut self.state).explicit_slots.push(mark);
        }
    }

    /// Records that the running transaction loaded `slot` of `address`, unless it created that
    /// account, which then holds no older storage.
    fn record_loaded_slot(&mut self, address: Address, slot: &SymExpr) {
        if self.current_transaction_created_accounts.contains(&address) {
            return;
        }
        let transaction = self.transaction;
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
            .filter(|(account, _, by)| *account == address && *by >= self.transaction)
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

    /// Returns whether a storage read of `address` may draw an arbitrary value.
    pub(crate) fn may_have_arbitrary_storage(&self, address: Address) -> bool {
        self.arbitrary_storage_all
            || self.arbitrary_storage_accounts.contains_key(&address)
            || self.arbitrary_storage_copies.contains_key(&address)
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

    /// Keeps the first concrete slot reads, the explicit and untracked slots, and the cached
    /// slots of `other`, a world a revert discarded. Forge keeps the values those reads drew
    /// cached and the explicit slots marked, but drops the draws the reads saved in its journal.
    fn keep_concrete_slot_symbols_from(&mut self, other: &SymbolicWorldState) {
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
        let cached = self.cached_slots.clone();
        self.merge_replay_metadata_from(check);
        if self.cached_slots != cached {
            Arc::make_mut(&mut self.state).cached_slots = cached;
        }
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
        // What a reverted call loaded as its own transaction does not count for this one.
        for (address, slot, transaction) in &other.loaded_slots {
            if *transaction == self.transaction {
                self.record_loaded_slot(*address, slot);
            }
        }
        self.keep_concrete_slot_symbols_from(&other.state);
        for (word, account) in &other.symbolic_code_accounts {
            self.record_symbolic_code_account(word.clone(), *account);
        }
        for (word, account) in &other.symbolic_balance_reads {
            self.record_symbolic_balance_read(word.clone(), *account);
        }
        let state = Arc::make_mut(&mut self.state);
        state.symbolic_codehash_accounts.extend(&other.symbolic_codehash_accounts);
        state.state_reads.extend(other.observed_accounts());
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
        state.representative_accounts.extend(&other.representative_accounts);
        state.distinct_accounts.extend(&other.distinct_accounts);
    }

    /// Returns the balance of `address`, also where a symbolic address names it that the run wrote
    /// a balance through. An equivalence check gets the account's own entry.
    pub(crate) fn balance_word_for_address(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
    ) -> Result<SymExpr, SymbolicError> {
        if self.symbolic_accounts {
            return self.own_balance_word(cx, executor, address);
        }
        let word = self.word_for_address(cx, address);
        self.balance_word(cx, executor, word)
    }

    fn own_balance_word(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
    ) -> Result<SymExpr, SymbolicError> {
        self.record_state_read(address);
        if self.destroyed_accounts.contains(&address) {
            return Ok(SymExpr::zero(cx));
        }
        if let Some(balance) = self.balances.get(&address).cloned() {
            let counted = self.paid_balances.get(&address).cloned();
            return self
                .add_late_accounts(cx, executor, address, counted, balance, |info| info.balance);
        }
        if self.symbolic_accounts && !self.created_accounts.contains(&address) {
            return Ok(SymExpr::var(cx, &format!("balance_{address:?}")));
        }
        let balance =
            executor.backend.basic(address)?.map_or(U256::ZERO, |account| account.balance);
        Ok(SymExpr::constant(cx, balance))
    }

    /// Returns whether `address` may name an account that the run does not know yet and that
    /// holds something, which only a fork has.
    fn may_name_late_account(&self, executor: &ExecutorView<'_>, address: Address) -> bool {
        executor.active_fork_id.is_some()
            && !self.symbolic_accounts
            && self.free_address_word(address).is_some()
    }

    /// Returns the accounts whose balance before the run the balance of `address` counts when it
    /// is read now, or `None` where the balance does not depend on accounts the run learns later.
    fn counted_accounts(
        &self,
        executor: &ExecutorView<'_>,
        address: Address,
    ) -> Option<Vec<Address>> {
        let depends = if self.created_accounts.contains(&address) {
            // The creation kept what the symbolic address held.
            executor.active_fork_id.is_some() && self.representative_accounts.contains(&address)
        } else {
            self.balances.contains_key(&address) == self.paid_balances.contains_key(&address)
                && self.may_name_late_account(executor, address)
        };
        depends.then(|| self.concrete_alias_candidates(executor))
    }

    /// Adds to `value`, a balance or nonce of `address` that counts only the accounts in
    /// `counted`, what `held` returns for each other known account that the address may name, as
    /// the account was before the run.
    fn add_late_accounts(
        &self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
        counted: Option<Vec<Address>>,
        value: SymExpr,
        held: impl Fn(&AccountInfo) -> U256,
    ) -> Result<SymExpr, SymbolicError> {
        let Some(counted) = counted else { return Ok(value) };
        let mut result = value.clone();
        for account in self.concrete_alias_candidates(executor) {
            let named = self.same_account(cx, address, account);
            if named.as_const() == Some(false) || counted.contains(&account) {
                continue;
            }
            let held = executor.backend.basic(account)?.map_or(U256::ZERO, |info| held(&info));
            if !held.is_zero() {
                let held = SymExpr::constant(cx, held);
                let sum = SymMemory::saturating_add_word(cx, value.clone(), held);
                result = SymExpr::ite(cx, named, sum, result);
            }
        }
        Ok(result)
    }

    fn wrap_earlier_symbolic_code_balances(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address_expr: &SymExpr,
        skip_account: Address,
        mut result: SymExpr,
    ) -> Result<SymExpr, SymbolicError> {
        // Match `unknown_code_value`'s canonical first-seen order: only wrap accounts recorded
        // strictly before this account so side B (which inherits side A's `symbolic_code_accounts`)
        // builds the same pre-state balance expression for accounts side A already touched.
        let limit = self
            .symbolic_code_accounts
            .iter()
            .position(|(existing_word, existing_account)| {
                *existing_account == skip_account || *existing_word == *address_expr
            })
            .unwrap_or(self.symbolic_code_accounts.len());
        let earlier = self.symbolic_code_accounts[..limit].to_vec();
        for (earlier_word, earlier_account) in earlier.into_iter().rev() {
            if earlier_account == skip_account || earlier_word == *address_expr {
                continue;
            }
            let same = SymBoolExpr::eq(cx, address_expr.clone(), earlier_word);
            if same.as_const() == Some(false) {
                continue;
            }
            let was_read = self.state_reads.contains(&earlier_account);
            let value = self.balance_word_for_address(cx, executor, earlier_account)?;
            if !was_read && self.state_reads.contains(&earlier_account) {
                Arc::make_mut(&mut self.state).state_reads.remove(&earlier_account);
            }
            result = SymExpr::ite(cx, same, value, result);
        }
        Ok(result)
    }

    pub(crate) fn balance_word(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address_expr: SymExpr,
    ) -> Result<SymExpr, SymbolicError> {
        let address_expr = self.canonical_alias_word(&address_expr).address_operand(cx);
        if !self.symbolic_accounts {
            return self.select_symbolic_account(
                cx,
                executor,
                address_expr,
                |world, address| world.balances.contains_key(&address),
                |world, cx, address| world.own_balance_word(cx, executor, address),
            );
        }

        let account = self
            .resolve_address(&address_expr)
            .unwrap_or_else(|| address_expr.representative_symbolic_address());
        if !self.destroyed_accounts.contains(&account) && !self.created_accounts.contains(&account)
        {
            self.record_symbolic_balance_read(address_expr.clone(), account);
        }

        if let Some(resolved) = self.resolve_address(&address_expr) {
            if self.balances.contains_key(&resolved)
                || !self.is_unknown_account(cx, executor, resolved)?
            {
                return self.balance_word_for_address(cx, executor, resolved);
            }
            let mut result = self.balance_word_for_address(cx, executor, resolved)?;
            result = self.wrap_earlier_symbolic_code_balances(
                cx,
                executor,
                &address_expr,
                resolved,
                result,
            )?;
            if address_expr.as_const().is_some() {
                for address in self.candidate_addresses(executor, |world, address| {
                    world.balances.contains_key(&address)
                }) {
                    if address == resolved || !self.balances.contains_key(&address) {
                        continue;
                    }
                    let condition = self.symbolic_address_condition(cx, &address_expr, address);
                    if condition.as_const() == Some(false) {
                        continue;
                    }
                    let value = self.balance_word_for_address(cx, executor, address)?;
                    result = SymExpr::ite(cx, condition, value, result);
                }
            }
            return Ok(result);
        }

        // Layer balances from lowest to highest precedence:
        // 1. Fresh pre-state balance of the representative account.
        // 2. Earlier unknown-code accounts (pre-state balance congruence).
        // 3. Known accounts without written balances (e.g. active precompiles).
        // 4. Candidate accounts with written balances or concrete non-unknown state.
        let representative = address_expr.representative_symbolic_address();
        let mut result = self.balance_word_for_address(cx, executor, representative)?;
        result = self.wrap_earlier_symbolic_code_balances(
            cx,
            executor,
            &address_expr,
            representative,
            result,
        )?;

        let candidates = self
            .candidate_addresses(executor, |world, address| world.balances.contains_key(&address));
        for address in self.known_code_addresses(cx, executor)? {
            if candidates.contains(&address) {
                continue;
            }
            let condition = self.symbolic_address_condition(cx, &address_expr, address);
            if condition.as_const() == Some(false) {
                continue;
            }
            let was_read = self.state_reads.contains(&address);
            let value = self.balance_word_for_address(cx, executor, address)?;
            if !self.destroyed_accounts.contains(&address)
                && !self.created_accounts.contains(&address)
            {
                let word = SymExpr::constant(cx, address_word(address));
                self.record_symbolic_balance_read(word, address);
            }
            if !was_read && self.state_reads.contains(&address) {
                Arc::make_mut(&mut self.state).state_reads.remove(&address);
            }
            result = SymExpr::ite(cx, condition, value, result);
        }
        for address in candidates {
            let condition = self.symbolic_address_condition(cx, &address_expr, address);
            if condition.as_const() == Some(false) {
                continue;
            }
            let outer = self.symbolic_account_guard.replace(condition.clone());
            let value = self.balance_word_for_address(cx, executor, address);
            self.symbolic_account_guard = outer;
            result = SymExpr::ite(cx, condition, value?, result);
        }
        Ok(result)
    }

    /// Returns the balance of `address` like [`Self::balance_word_for_address`], plus what calls
    /// into unknown code may have changed it by.
    pub(crate) fn current_balance_word_for_address(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
    ) -> Result<SymExpr, SymbolicError> {
        let balance = self.balance_word_for_address(cx, executor, address)?;
        let word = self.word_for_address(cx, address);
        self.add_unknown_balance_change(cx, executor, word, address, balance)
    }

    /// Returns the balance of `address_expr` like [`Self::balance_word`], plus what calls into
    /// unknown code may have changed it by.
    pub(crate) fn current_balance_word(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address_expr: SymExpr,
    ) -> Result<SymExpr, SymbolicError> {
        let balance = self.balance_word(cx, executor, address_expr.clone())?;
        let word = self.canonical_alias_word(&address_expr).address_operand(cx);
        let account =
            self.resolve_address(&word).unwrap_or_else(|| word.representative_symbolic_address());
        self.add_unknown_balance_change(cx, executor, word, account, balance)
    }

    /// Adds what calls into unknown code may have changed the balance of `account` by, beyond the
    /// value they transferred and the ether they sent back to their caller, which `balance` has.
    fn add_unknown_balance_change(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        word: SymExpr,
        account: Address,
        balance: SymExpr,
    ) -> Result<SymExpr, SymbolicError> {
        if !self.may_have_unknown_balance_change(account) {
            return Ok(balance);
        }
        let change =
            self.unknown_code_value(cx, executor, word, account, |world, cx, _, _, account| {
                let zero = SymExpr::zero(cx);
                Ok(world.unknown_account_word(cx, "balance_change", account, zero, None))
            })?;
        Ok(SymExpr::binop(cx, SymBinOp::Add, balance, change))
    }

    /// Returns whether a call into unknown code may have changed the balance of `account`. Its
    /// entry in `balances` leaves the change out, so it wraps below zero once the change is
    /// spent.
    fn may_have_unknown_balance_change(&self, account: Address) -> bool {
        self.unknown_account_changes.iter().any(|(caller, _)| *caller != account)
    }

    /// Sets the balance of the self-destructing `address` to zero, including what calls into
    /// unknown code changed it by.
    fn clear_balance(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
    ) -> Result<(), SymbolicError> {
        let word = self.word_for_address(cx, address);
        let zero = SymExpr::zero(cx);
        let change = self.add_unknown_balance_change(cx, executor, word, address, zero.clone())?;
        let balance = SymExpr::binop(cx, SymBinOp::Sub, zero, change);
        self.set_balance_word(cx, address, balance);
        Ok(())
    }

    pub(crate) fn set_balance_word(&mut self, cx: &mut SymCx, address: Address, value: SymExpr) {
        Arc::make_mut(&mut self.state).set_balance(cx, address, value);
    }

    /// Sets the balance of `address` to `value`, which a payment made from the balance read before.
    fn set_paid_balance(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
        value: SymExpr,
    ) {
        let counted = self.counted_accounts(executor, address);
        self.set_balance_word(cx, address, value);
        if let Some(counted) = counted {
            Arc::make_mut(&mut self.state).paid_balances.insert(address, counted);
        }
    }

    /// Moves `value` from `from` to `to`, saturating the recipient's balance at `U256::MAX` when
    /// `saturate` is set and unknown code did not change it, and wrapping it otherwise.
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
        let from_balance = self.balance_word_for_address(cx, executor, from)?;
        let from_balance = SymExpr::binop(cx, SymBinOp::Sub, from_balance, value.clone());
        self.set_paid_balance(cx, executor, from, from_balance);
        // A symbolic address may name both accounts, so the credit adds to the debited balance.
        let to_balance = self.balance_word_for_address(cx, executor, to)?;
        let to_balance = if saturate && !self.may_have_unknown_balance_change(to) {
            SymMemory::saturating_add_word(cx, to_balance, value)
        } else {
            SymExpr::binop(cx, SymBinOp::Add, to_balance, value)
        };
        self.set_paid_balance(cx, executor, to, to_balance);
        Ok(())
    }

    pub(crate) fn nonce(
        &mut self,
        executor: &ExecutorView<'_>,
        address: Address,
    ) -> Result<u64, SymbolicError> {
        self.record_state_read(address);
        if let Some(nonce) = self.nonces.get(&address) {
            return Ok(*nonce);
        }
        if self.destroyed_accounts.contains(&address) {
            return Ok(0);
        }
        executor.backend.basic(address).map(|account| account.map_or(0, |account| account.nonce))
    }

    pub(crate) fn nonce_word(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address_expr: SymExpr,
    ) -> Result<SymExpr, SymbolicError> {
        self.select_symbolic_account(
            cx,
            executor,
            address_expr,
            |world, address| world.nonces.contains_key(&address),
            |world, cx, address| {
                let nonce = world.nonce(executor, address)?;
                let nonce = SymExpr::constant(cx, U256::from(nonce));
                let counts_up = world.nonces.contains_key(&address)
                    && !world.set_nonces.contains(&address)
                    && world.may_name_late_account(executor, address);
                let counted = counts_up.then(Vec::new);
                world.add_late_accounts(cx, executor, address, counted, nonce, |info| {
                    U256::from(info.nonce)
                })
            },
        )
    }

    pub(crate) fn set_nonce(&mut self, address: Address, nonce: u64) {
        let state = Arc::make_mut(&mut self.state);
        state.nonces.insert(address, nonce);
        if nonce != 0 {
            state.existing_accounts.insert(address);
            state.destroyed_accounts.remove(&address);
        }
    }

    pub(crate) fn increment_nonce(
        &mut self,
        executor: &ExecutorView<'_>,
        address: Address,
    ) -> Result<(), SymbolicError> {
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

    pub(crate) fn install_code(&mut self, address: Address, code: SymCode) {
        let state = Arc::make_mut(&mut self.state);
        state.code_cache.insert(address, code);
        state.written_code.insert(address);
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
        let balance = self.current_balance_word_for_address(cx, executor, address)?;
        if beneficiary != address {
            self.credit_selfdestruct_balance(cx, executor, beneficiary, balance)?;
        }
        self.clear_balance(cx, executor, address)?;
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
        let balance = self.current_balance_word_for_address(cx, executor, address)?;
        if beneficiary == address {
            return Ok(());
        }
        // A symbolic address may name an account whose ether the run does not know yet, so a zero
        // balance is cleared as well. Where it names both accounts, the credit restores the
        // cleared balance.
        self.clear_balance(cx, executor, address)?;
        self.credit_selfdestruct_balance(cx, executor, beneficiary, balance)
    }

    /// Adds the `balance` of a self-destructing account to `beneficiary`.
    fn credit_selfdestruct_balance(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        beneficiary: Address,
        balance: SymExpr,
    ) -> Result<(), SymbolicError> {
        if balance.as_const().is_some_and(|value| value.is_zero()) {
            return Ok(());
        }
        let beneficiary_balance = self.balance_word_for_address(cx, executor, beneficiary)?;
        // Symbolic balances are treated as possibly non-zero, matching transfer's
        // account-existence approximation.
        let beneficiary_balance = if self.may_have_unknown_balance_change(beneficiary) {
            SymExpr::binop(cx, SymBinOp::Add, beneficiary_balance, balance)
        } else {
            SymMemory::saturating_add_word(cx, beneficiary_balance, balance)
        };
        self.set_paid_balance(cx, executor, beneficiary, beneficiary_balance);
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

    pub(crate) fn symbolic_balance_reads(&self) -> Vec<(SymExpr, Address)> {
        self.symbolic_balance_reads.clone()
    }

    fn record_symbolic_balance_read(&mut self, word: SymExpr, account: Address) {
        if self.symbolic_balance_reads.iter().any(|(existing_word, existing_account)| {
            *existing_account == account || *existing_word == word
        }) {
            return;
        }
        Arc::make_mut(&mut self.state).symbolic_balance_reads.push((word, account));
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

    /// Returns the abstract code, nonces and balances of unknown accounts.
    pub(crate) fn unknown_accounts(&self, cx: &mut SymCx) -> SymExpr {
        match self.unknown_account_changes.last() {
            Some((_, accounts)) => accounts.clone(),
            None => SymExpr::var(cx, "unknown_accounts_0"),
        }
    }

    /// Returns the symbol for property `name` of `account` while unknown accounts are in the
    /// state `accounts`.
    pub(crate) fn unknown_account_symbol(
        cx: &mut SymCx,
        name: &str,
        account: Address,
        accounts: &SymExpr,
    ) -> SymExpr {
        let accounts =
            cx.symbol_name(accounts.kind().get_var().expect("account state is a symbol"));
        let name = format!("{name}_{account:?}_{accounts}");
        SymExpr::var(cx, &name)
    }

    /// Returns property `name` of `account`, which starts as `initial` and may change with each
    /// state-changing call into unknown code that changes unknown accounts.
    ///
    /// With `fixed_by`, it only changes while the property `fixed_by` is zero: code neither
    /// changes nor goes away within a transaction, and a nonce never returns to zero, which is all
    /// that is read of it.
    fn unknown_account_word(
        &mut self,
        cx: &mut SymCx,
        name: &str,
        account: Address,
        initial: SymExpr,
        fixed_by: Option<&str>,
    ) -> SymExpr {
        if self.unknown_account_changes.is_empty() {
            return initial;
        }
        let mut word = initial;
        let mut fixed = fixed_by.map(|name| SymExpr::var(cx, &format!("{name}_{account:?}")));
        let mut before = SymExpr::var(cx, "unknown_accounts_0");
        for (caller, after) in self.unknown_account_changes.clone() {
            // The call already models how it changes its caller.
            if caller != account {
                let next = Self::unknown_account_symbol(cx, name, account, &after);
                let mut may_change = SymBoolExpr::eq(cx, before, after.clone()).not(cx);
                if let Some(fixed) = &fixed {
                    let absent = SymBoolExpr::eq_word_const(cx, fixed, U256::ZERO);
                    may_change = SymBoolExpr::and(cx, vec![may_change, absent]);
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
        let current =
            self.unknown_account_word(cx, name, account, initial.clone(), Some("codesize"));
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
        let empty_code_hash = if self.nonces.get(&account).copied().unwrap_or_default() != 0 {
            empty_hash
        } else {
            let nonce = SymExpr::var(cx, &format!("nonce_{account:?}"));
            let nonce = self.unknown_account_word(cx, "nonce", account, nonce, Some("nonce"));
            self.account_constraints.push(SymBoolExpr::cmp_word_const(
                cx,
                SymCmpOp::Ult,
                &nonce,
                U256::from(u64::MAX),
            ));
            let zero_nonce = SymBoolExpr::eq_word_const(cx, &nonce, U256::ZERO);
            let nonzero_nonce = zero_nonce.clone().not(cx);
            for active in self.non_empty_nonce_words.clone() {
                let active = active.address_operand(cx);
                let same = SymBoolExpr::eq(cx, word.clone(), active);
                if same.as_const() != Some(false) {
                    let not_same = same.not(cx);
                    self.account_constraints
                        .push(SymBoolExpr::or(cx, vec![not_same, nonzero_nonce.clone()]));
                }
            }
            let zero_balance = SymBoolExpr::eq_word_const(cx, current_balance, U256::ZERO);
            let empty_account = SymBoolExpr::and(cx, vec![zero_balance, zero_nonce]);
            let zero = SymExpr::zero(cx);
            SymExpr::ite(cx, empty_account, zero, empty_hash)
        };
        let no_code = SymBoolExpr::eq_word_const(cx, &size, U256::ZERO);
        Ok(SymExpr::ite(cx, no_code, empty_code_hash, non_empty_hash))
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
        known.extend(active_precompile_addresses(executor.spec_id));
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
                |world, address| world.written_code.contains(&address),
                |world, cx, address| known_for(world, cx, executor, address),
            );
        }

        let address_expr = address_expr.address_operand(cx);
        if let Some(word) = address_expr.as_const() {
            let address = word_to_address(word);
            if self.is_unknown_account(cx, executor, address)? {
                return self.unknown_code_value(
                    cx,
                    executor,
                    address_expr,
                    address,
                    unknown_raw_for,
                );
            }
            return known_for(self, cx, executor, address);
        }
        if self.alias_has_code(&address_expr)
            && let Some(address) = self.resolve_address(&address_expr)
        {
            return known_for(self, cx, executor, address);
        }

        let default_account = self
            .resolve_address(&address_expr)
            .unwrap_or_else(|| self.representative_account(&address_expr));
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

    /// Returns the code hash of `address`, which the address word `queried` names.
    fn extcode_hash_for_address(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address: Address,
        queried: &SymExpr,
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
        // Another expression of the address may have given the account its nonce or balance.
        let nonce = if self.symbolic_accounts {
            SymExpr::constant(cx, U256::from(self.nonce(executor, address)?))
        } else {
            self.nonce_word(cx, executor, queried.clone())?
        };
        if nonce.as_const().is_some_and(|nonce| !nonce.is_zero()) {
            return Ok(hash);
        }
        // EIP-161: without code or a nonce, the account exists only while it has a balance.
        let mut empty = vec![SymBoolExpr::eq_word_const(cx, &nonce, U256::ZERO)];
        let balance = if self.symbolic_accounts {
            if !self.created_accounts.contains(&address) {
                let word = SymExpr::constant(cx, address_word(address));
                self.record_symbolic_balance_read(word, address);
            }
            self.current_balance_word_for_address(cx, executor, address)?
        } else {
            self.balance_word(cx, executor, queried.clone())?
        };
        empty.push(SymBoolExpr::eq_word_const(cx, &balance, U256::ZERO));
        let empty = SymBoolExpr::and(cx, empty);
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
        let mut current_balance: Option<SymExpr> = None;
        self.select_symbolic_code_account(
            cx,
            executor,
            address_expr,
            |world, cx, executor, address| {
                world.extcode_hash_for_address(cx, executor, address, &queried)
            },
            |world, cx, executor, word, account| {
                let balance = match &current_balance {
                    Some(balance) => balance.clone(),
                    None => {
                        let balance = world.current_balance_word(cx, executor, queried.clone())?;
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
        let written = |world: &Self, address| world.written_code.contains(&address);
        let (account, candidates) = if !self.symbolic_accounts {
            self.named_accounts(executor, &address_expr, written)
        } else if let Some(address) = self.resolve_address(&address_expr) {
            (address, Vec::new())
        } else {
            let representative = self.representative_account(&address_expr);
            (representative, self.candidate_addresses(executor, written))
        };
        if self.is_unknown_account(cx, executor, account)? {
            return Err(SymbolicError::Unsupported("EXTCODECOPY of unknown code"));
        }
        let code = self.extcode(cx, executor, account)?;
        if candidates.is_empty() {
            return Ok(code.read_bytes_offset(cx, offset, size));
        }

        let mut result = code.read_byte_exprs_offset(cx, offset.clone(), size);
        for address in candidates {
            let bytes = self.extcode(cx, executor, address)?.read_byte_exprs_offset(
                cx,
                offset.clone(),
                size,
            );
            let condition = self.symbolic_address_condition(cx, &address_expr, address);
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
            // The backend storage of a concrete account also shows through where the run wrote
            // to the account through a symbolic address.
            |world, address| {
                !world.representative_accounts.contains(&address)
                    || world.storage.iter().any(|write| write.address == address)
            },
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

    /// Selects `value_for` over the accounts an address operand may denote: its own account, then
    /// every other account that [`Self::named_accounts`] returns, under the condition that the
    /// address matches it. Like the EVM, only the low 160 bits of the operand count.
    fn select_symbolic_account(
        &mut self,
        cx: &mut SymCx,
        executor: &ExecutorView<'_>,
        address_expr: SymExpr,
        has_state: impl Fn(&Self, Address) -> bool,
        mut value_for: impl FnMut(&mut Self, &mut SymCx, Address) -> Result<SymExpr, SymbolicError>,
    ) -> Result<SymExpr, SymbolicError> {
        let address_expr = self.canonical_alias_word(&address_expr).address_operand(cx);
        let (account, candidates) = self.named_accounts(executor, &address_expr, has_state);
        let mut result = value_for(self, cx, account)?;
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

    /// Returns the account that the address word `address_expr` stands for, and the other
    /// accounts it may name in the order in which a selection wraps them, so the last one that
    /// matches wins.
    ///
    /// `has_state` tells whether an account holds state of the kind that the selection reads.
    /// State of a concrete account holds whatever the symbolic addresses name, so it wins over
    /// state written through a symbolic address, which wins over what an account held before the
    /// run. A contract created at a symbolic address replaced what was there.
    fn named_accounts(
        &mut self,
        executor: &ExecutorView<'_>,
        address_expr: &SymExpr,
        has_state: impl Fn(&Self, Address) -> bool,
    ) -> (Address, Vec<Address>) {
        let resolved = self.resolve_address(address_expr);
        let account = resolved.unwrap_or_else(|| self.representative_account(address_expr));
        let concrete = address_expr.as_const().is_some();
        let own_state = has_state(self, account);
        let free = self.free_address_word(account).is_some();
        if resolved.is_some() && (if concrete { own_state } else { !free }) {
            return (account, Vec::new());
        }
        let addresses = if concrete {
            self.symbolic_address_aliases.values().copied().collect()
        } else {
            self.candidate_addresses(executor, &has_state)
        };
        let mut candidates = addresses
            .into_iter()
            .filter(|address| {
                *address != account
                    && !self.distinct_accounts.contains(&(account, *address))
                    && !self.distinct_accounts.contains(&(*address, account))
            })
            .filter_map(|address| {
                let state = has_state(self, address);
                let precedence = if !self.representative_accounts.contains(&address) {
                    // Accounts without state of their own show through where the word has none.
                    if state { 2 } else { 0 }
                } else if self.free_address_word(address).is_some() {
                    1
                } else {
                    3
                };
                let named = match precedence {
                    0 => !own_state,
                    // Two aliased words name different accounts.
                    1 => state && (concrete || !free),
                    2 => true,
                    _ => state && !concrete && !own_state,
                };
                named.then_some((precedence, address))
            })
            .collect::<Vec<_>>();
        candidates.sort_unstable();
        (account, candidates.into_iter().map(|(_, address)| address).collect())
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
            if is_precompile_for_spec(address, executor.spec_id)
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

    /// Returns the accounts the run touched: those whose code, balance, nonce, or storage it read
    /// or wrote, and those it created.
    pub(crate) fn reached_accounts(&self) -> HashSet<Address> {
        let state = &self.state;
        let mut accounts = state.created_accounts.clone();
        accounts.extend(state.code_cache.keys().copied());
        accounts.extend(state.written_code.iter().copied());
        accounts.extend(state.balances.keys().copied());
        accounts.extend(state.nonces.keys().copied());
        accounts.extend(state.state_reads.iter().copied());
        accounts.extend(state.storage.iter().map(|write| write.address));
        accounts
    }

    /// Returns the accounts that the run still knows once it leaves this state. An equivalence
    /// check only keeps those whose state it read.
    fn observed_accounts(&self) -> HashSet<Address> {
        if self.symbolic_accounts { self.state_reads.clone() } else { self.reached_accounts() }
    }

    /// Returns the accounts a symbolic address may alias, in address order.
    ///
    /// Includes accounts that exist only in the backend, such as contracts deployed in `setUp`,
    /// which the world caches only once touched, and (outside equivalence mode) the cheatcode
    /// address, which has code and can hold balances. Equivalence mode treats test-harness
    /// addresses as ordinary accounts and ignores the backend's empty cheatcode account unless
    /// code was explicitly written to it. A representative account only carries the state written
    /// through its expression, so it is a candidate only where `has_state` holds; elsewhere the
    /// expression may denote a real account whose state must show through. A query through a free
    /// address loads its representative account without an alias. An account the run only read may
    /// hold state on a fork.
    fn candidate_addresses(
        &self,
        executor: &ExecutorView<'_>,
        has_state: impl Fn(&Self, Address) -> bool,
    ) -> Vec<Address> {
        let mut addresses =
            self.code_cache
                .keys()
                .chain(self.balances.keys())
                .chain(self.nonces.keys())
                .chain(&self.existing_accounts)
                .chain(
                    executor.account_addresses.iter().filter(|&&address| {
                        !self.ignores_backend_cheatcode_account(executor, address)
                    }),
                )
                .chain(self.storage.iter().map(|write| &write.address))
                .chain(
                    self.state_reads
                        .iter()
                        .filter(|_| !self.symbolic_accounts && executor.active_fork_id.is_some()),
                )
                .copied()
                .chain((!self.symbolic_accounts).then_some(CHEATCODE_ADDRESS))
                .filter(|address| {
                    (!self.representative_accounts.contains(address)
                        && self.symbolic_word_for_address(*address).is_none())
                        || has_state(self, *address)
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

/// Moves the entry of `from` in `map` to `to` unless that account has one itself.
fn move_account_entry<V>(map: &mut HashMap<Address, V>, from: Address, to: Address) {
    if let Some(value) = map.remove(&from) {
        map.entry(to).or_insert(value);
    }
}

#[derive(Clone, Debug)]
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
    pub(crate) blob_basefee: SymExpr,
    pub(crate) slot_num: SymExpr,
    pub(crate) block_hashes: HashMap<U256, SymExpr>,
    pub(crate) blob_hashes: Vec<B256>,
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
            blob_basefee: SymExpr::zero(cx),
            slot_num: SymExpr::zero(cx),
            block_hashes: HashMap::default(),
            blob_hashes: Vec::new(),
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
            blob_basefee: SymExpr::constant(cx, block.blob_basefee),
            slot_num: SymExpr::constant(cx, block.slot_num),
            block_hashes: HashMap::default(),
            blob_hashes: executor.blob_hashes.clone(),
        }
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
        /// The accounts whose balance before the run `previous` counts, where it depends on one
        /// and `balance` does not.
        counted: Option<Vec<Address>>,
        /// The condition under which the write was made. `balance` is `previous` elsewhere, such
        /// as where a symbolic address names the account and holds its change.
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
    /// Marks a snapshot restore.
    Restore,
}
