//! Constraint and expression normalization for solver queries.

use super::{reasoning::remove_implied_monotonic_constraints, *};
use std::cell::{OnceCell, RefCell};

mod mul_div;
mod polynomial;
mod rounding;

use mul_div::{
    checked_product_guard_operands, full_mul_div_operands, mul_high_operands,
    normalize_mul_high_factor_cmp, normalize_quotient_offset_eq, rounded_down_dividend,
    wide_shift_quotient_operands, word_division_operands,
};
use polynomial::polynomial_identity;

pub(super) use mul_div::{shift_power, shifted_operands};

/// Per-expression normalization facts reused across solver queries.
///
/// Keys are strong hash-consed handles, so each map starts over once it reaches the size of the SAT
/// cache.
#[derive(Default)]
pub(super) struct NormalizationCache {
    requires_independent_context: HashMap<SymBoolExpr, bool>,
    /// Independent groups of conjuncts, simplified. The queries of a path differ in few groups.
    groups: HashMap<Vec<SymBoolExpr>, Vec<SymBoolExpr>>,
    /// Whole conjunctions, normalized. A branch normalizes the same set several times: its
    /// feasibility check, the complement check of its sibling, and its model.
    sets: HashMap<Vec<SymBoolExpr>, Vec<SymBoolExpr>>,
    /// Normalized conjunctions without the comparisons the others imply.
    without_implied_monotonic: HashMap<Vec<SymBoolExpr>, Vec<SymBoolExpr>>,
}

impl NormalizationCache {
    pub(super) fn clear(&mut self) {
        self.requires_independent_context.clear();
        self.groups.clear();
        self.sets.clear();
        self.without_implied_monotonic.clear();
    }

    /// Returns whether [`normalize_constraints_for_solver_cached`] holds the result for
    /// `constraints`.
    pub(super) fn is_normalized(&self, constraints: &[SymBoolExpr]) -> bool {
        self.sets.contains_key(constraints)
    }

    /// Returns the memoized [`remove_implied_monotonic_constraints`] of a normalized conjunction.
    pub(super) fn remove_implied_monotonic_constraints(
        &mut self,
        constraints: Vec<SymBoolExpr>,
    ) -> Vec<SymBoolExpr> {
        if let Some(reduced) = self.without_implied_monotonic.get(&constraints) {
            return reduced.clone();
        }
        let reduced = remove_implied_monotonic_constraints(constraints.clone());
        insert_bounded(&mut self.without_implied_monotonic, constraints, reduced.clone());
        reduced
    }

    /// Returns the memoized context-dependence classification of one conjunct.
    fn requires_independent_context(&mut self, constraint: &SymBoolExpr) -> bool {
        if let Some(requires) = self.requires_independent_context.get(constraint) {
            return *requires;
        }
        let requires = ConstraintContext::requires_independent_context(constraint);
        insert_bounded(&mut self.requires_independent_context, constraint.clone(), requires);
        requires
    }
}

/// Inserts into a map of pure results, starting it over once it is full. A long run leaves the
/// expressions of its first paths behind, so the entries that stop fitting are the useful ones.
fn insert_bounded<K: Eq + std::hash::Hash, V>(map: &mut HashMap<K, V>, key: K, value: V) {
    if map.len() >= SYMBOLIC_SOLVER_SAT_CACHE_MAX_ENTRIES {
        map.clear();
    }
    map.insert(key, value);
}

/// Reuses context-free normalization results while retaining per-query contextual rewrites.
pub(super) fn normalize_constraints_for_solver_cached(
    cx: &mut SymCx,
    constraints: &[SymBoolExpr],
    cache: &mut NormalizationCache,
) -> Vec<SymBoolExpr> {
    if let Some(normalized) = cache.sets.get(constraints) {
        return normalized.clone();
    }
    let normalized = normalize_constraints_for_solver_uncached(cx, constraints, cache);
    // A run that timed out may have skipped rewrites, so only complete results are reused.
    if !cx.timed_out() {
        insert_bounded(&mut cache.sets, constraints.to_vec(), normalized.clone());
    }
    normalized
}

fn normalize_constraints_for_solver_uncached(
    cx: &mut SymCx,
    constraints: &[SymBoolExpr],
    cache: &mut NormalizationCache,
) -> Vec<SymBoolExpr> {
    let mut changed_conjuncts = HashSet::default();
    let normalized = normalize_constraint_batch(
        constraints.iter().map(|constraint| {
            let normalized = normalize_bool_for_solver(cx, constraint.clone());
            if normalized != *constraint {
                mark_conjuncts(&normalized, &mut changed_conjuncts);
            }
            normalized
        }),
        constraints.len(),
    );
    let mut normalized = normalize_contextually(cx, normalized, &changed_conjuncts, cache);
    // The value of a hash may fix a symbol in the input of another one, for each constraint once.
    for _ in 0..=normalized.len() {
        let Some((evaluated, changed_conjuncts)) = evaluate_fixed_hashes(cx, &normalized) else {
            break;
        };
        normalized = normalize_contextually(cx, evaluated, &changed_conjuncts, cache);
    }
    normalized
}

/// Replaces each `Keccak` hash whose input the equalities among the normalized `constraints` fix,
/// such as that of a CREATE2 address with a fixed salt, by its value, which the solver does not
/// know. Returns the new constraints with the changed conjuncts, or `None` without such a hash.
///
/// A hash stays where only the solver can find that another one has the same input, since it takes
/// the two for equal then, but not the other one and a value.
fn evaluate_fixed_hashes(
    cx: &mut SymCx,
    constraints: &[SymBoolExpr],
) -> Option<(Vec<SymBoolExpr>, HashSet<SymBoolExpr>)> {
    if !constraints.iter().any(SymBoolExpr::contains_keccak) {
        return None;
    }
    let fixed = fixed_symbols(constraints);
    // The contextual rewrites may have put the values into the input already.
    let has_input = |node: &SymExpr| {
        matches!(node.kind(), SymExprKind::Keccak { .. })
            && node.eval_vars().iter().all(|input| fixed.contains_key(input))
    };
    if !constraints
        .iter()
        .any(|constraint| constraint.contains_keccak() && constraint.visit_bool(has_input))
    {
        return None;
    }
    let paired = CongruencePlan::new(constraints).hashes_paired_with_open(&fixed);
    let has_value = |node: &SymExpr| {
        has_input(node)
            && matches!(node.kind(), SymExprKind::Keccak { name, .. } if !paired.contains(name))
    };
    let mut evaluated = Vec::with_capacity(constraints.len());
    let mut changed_conjuncts = HashSet::default();
    for constraint in constraints {
        if !constraint.contains_keccak() || !constraint.visit_bool(has_value) {
            evaluated.push(constraint.clone());
            continue;
        }
        let mut folded = constraint.fold_exprs(cx, &mut |cx, node| {
            if !has_value(&node) {
                return node;
            }
            node.eval_model_recording_keccak_preimages(cx, &fixed)
                .map_or(node, |value| SymExpr::constant(cx, value))
        });
        if folded != *constraint {
            folded = normalize_bool_for_solver(cx, folded);
            mark_conjuncts(&folded, &mut changed_conjuncts);
        }
        evaluated.push(folded);
    }
    (!changed_conjuncts.is_empty())
        .then(|| (normalize_constraint_batch(evaluated, constraints.len()), changed_conjuncts))
}

/// Returns the values that the equalities and bounds among `constraints` give to symbols, at once
/// or in parts, as the comparison of two hash inputs does.
fn fixed_symbols(constraints: &[SymBoolExpr]) -> SymbolicModel {
    // The known bits of each symbol, and their values.
    let mut known = HashMap::<_, (U256, U256)>::default();
    for constraint in constraints {
        if let Some((word, bound, strict)) = literal_order(constraint)
            && let Some(symbol) = word.kind().get_eval_var()
            && let Some(bound) = bound.as_const()
        {
            let bits = bound.saturating_sub(U256::from(strict)).bit_len();
            known.entry(symbol).or_default().0 |= U256::MAX << bits;
        }
    }
    for constraint in constraints {
        let SymBoolExprKind::Cmp(SymCmpOp::Eq, word, value) = constraint.kind() else { continue };
        let Some(value) = value.as_const() else { continue };
        let parts = word_parts(word, &known);
        let mut covered = U256::ZERO;
        let mut shared = U256::ZERO;
        for part in &parts {
            shared |= covered & part.bits;
            covered |= part.bits;
        }
        for part in parts {
            if let Some(symbol) = part.symbol {
                // A one that several parts may set tells nothing about each of them.
                let bits = part.bits & !(shared & value);
                let (known_bits, known_value) = known.entry(symbol).or_default();
                *known_bits |= shifted_up(bits, -part.shift);
                *known_value |= shifted_up(bits & value, -part.shift);
            }
        }
    }
    known
        .into_iter()
        .filter(|(_, (bits, _))| *bits == U256::MAX)
        .map(|(symbol, (_, value))| (symbol, value))
        .collect()
}

/// A part of an OR.
struct WordPart {
    /// The symbol whose bits it holds, if it is a slice of one.
    symbol: Option<Symbol>,
    /// How many bits the slice is shifted up.
    shift: isize,
    /// The bits of the word that the part may set.
    bits: U256,
}

/// Splits `word` into the parts whose OR it is, or returns none if they are too many. `known` holds
/// the known bits of symbols, and their values.
fn word_parts(word: &SymExpr, known: &HashMap<Symbol, (U256, U256)>) -> Vec<WordPart> {
    let small = |shift: &SymExpr| {
        let shift = shift.as_const().filter(|shift| *shift < U256::from(256))?;
        Some(shift.to::<usize>())
    };
    let mut parts = Vec::new();
    let mut pending = vec![(word, 0, U256::MAX)];
    for _ in 0..MAX_LOCAL_ANALYSIS_NODES {
        let Some((word, shift, bits)) = pending.pop() else { return parts };
        match word.kind() {
            _ if bits.is_zero() => {}
            SymExprKind::BinOp(SymBinOp::Or, left, right) => {
                pending.extend([(left, shift, bits), (right, shift, bits)]);
            }
            SymExprKind::BinOp(SymBinOp::And, value, mask) if let Some(mask) = mask.as_const() => {
                pending.push((value, shift, bits & shifted_up(mask, shift)));
            }
            SymExprKind::BinOp(SymBinOp::Shl, value, by) if let Some(by) = small(by) => {
                let kept = shifted_up(U256::MAX << by, shift);
                pending.push((value, shift + by as isize, bits & kept));
            }
            SymExprKind::BinOp(SymBinOp::Shr, value, by) if let Some(by) = small(by) => {
                let kept = shifted_up(U256::MAX >> by, shift);
                pending.push((value, shift - by as isize, bits & kept));
            }
            kind => {
                let symbol = kind.get_eval_var();
                let set = word.as_const().or_else(|| {
                    let (known_bits, value) = known.get(&symbol?)?;
                    Some(!known_bits | value)
                });
                let bits = bits & shifted_up(set.unwrap_or(U256::MAX), shift);
                parts.push(WordPart { symbol, shift, bits });
            }
        }
    }
    Vec::new()
}

/// Returns `value << shift`, or `value >> -shift` for a negative shift.
fn shifted_up(value: U256, shift: isize) -> U256 {
    if shift < 0 { value >> shift.unsigned_abs() } else { value << shift.unsigned_abs() }
}

/// Applies context-dependent rewrites to an already context-free-normalized conjunction.
fn normalize_contextually(
    cx: &mut SymCx,
    mut normalized: Vec<SymBoolExpr>,
    changed_conjuncts: &HashSet<SymBoolExpr>,
    cache: &mut NormalizationCache,
) -> Vec<SymBoolExpr> {
    if matches!(normalized.as_slice(), [expr] if expr.as_const() == Some(false)) {
        return normalized;
    }
    drop_looser_bounds(&mut normalized);

    // Context-dependent rewrites must not contribute facts to the context that proves them. Mark
    // candidates by syntax rather than by whether the full context happens to prove a rewrite:
    // contradictory bounds can make an interval unavailable until another candidate is removed.
    // Classify each conjunct once per query (memoized across queries): the context builder
    // iterates its input on every propagation round, and classification walks the whole DAG.
    let retained = normalized
        .iter()
        .filter(|constraint| !cache.requires_independent_context(constraint))
        .collect::<Vec<_>>();
    let context = ConstraintContext::from_constraints_with_lower_bounds(
        retained.iter().copied(),
        retained.len(),
        false,
    )
    .sealed();
    let normalized_len = normalized.len();
    let normalized = normalize_constraint_batch(
        normalized.into_iter().map(|constraint| {
            let changed = changed_conjuncts.contains(&constraint);
            context.normalize_bool(cx, constraint, changed)
        }),
        normalized_len,
    );
    normalize_bounded_comparisons(cx, &normalized, cache)
}

/// Drops each comparison of a word with a constant that a tighter one implies, such as `3 < x` next
/// to `7 < x`. Each round of a loop up to `x` leaves such a comparison on the path, and the passes
/// that follow compare each conjunct with all others.
fn drop_looser_bounds(constraints: &mut Vec<SymBoolExpr>) {
    // The word, whether the constant is below it, and whether the comparison is strict.
    let constant_bound = |constraint: &SymBoolExpr| {
        let (small, large, strict) = literal_order(constraint)?;
        match (small.as_const(), large.as_const()) {
            (Some(bound), None) => Some(((large.clone(), true, strict), bound)),
            (None, Some(bound)) => Some(((small.clone(), false, strict), bound)),
            _ => None,
        }
    };
    let mut tightest = HashMap::<_, U256>::default();
    for (key, bound) in constraints.iter().filter_map(constant_bound) {
        let is_lower = key.1;
        let tightest = tightest.entry(key).or_insert(bound);
        *tightest = if is_lower { bound.max(*tightest) } else { bound.min(*tightest) };
    }
    constraints.retain(|constraint| {
        constant_bound(constraint).is_none_or(|(key, bound)| tightest[&key] == bound)
    });
}

/// Simplifies predicates using only the other, still-retained conjuncts.
///
/// Each conjunct gets a context of all the others, so the work grows quadratically with their
/// number. A fact applies only to an expression that contains its operands, so conjuncts that share
/// no symbol cannot simplify each other, and each group of conjuncts that do is simplified alone.
fn normalize_bounded_comparisons(
    cx: &mut SymCx,
    constraints: &[SymBoolExpr],
    cache: &mut NormalizationCache,
) -> Vec<SymBoolExpr> {
    let mut normalized = Vec::with_capacity(constraints.len());
    for group in independent_constraint_groups(constraints, &CongruencePlan::default()) {
        let group = if let Some(simplified) = cache.groups.get(&group) {
            simplified.clone()
        } else {
            let simplified = normalize_bounded_group(cx, group.clone());
            if !cx.timed_out() {
                insert_bounded(&mut cache.groups, group, simplified.clone());
            }
            simplified
        };
        if matches!(group.as_slice(), [expr] if expr.as_const() == Some(false)) {
            return group;
        }
        normalized.extend(group);
    }
    // Restore the order of the whole conjunction, which cache keys rely on.
    sort_dedup_bool_exprs(&mut normalized);
    normalized
}

/// Simplifies a group of conjuncts that shares no symbol with the others.
///
/// The rules for products and quotients look for the zero check of a whole word, such as the
/// `price != 0` that a division by the price needs. Without a quotient or a product of two
/// symbolic values, the check of a choice is split into one part for each arm instead, as the path
/// often decides some of them.
fn normalize_bounded_group(cx: &mut SymCx, constraints: Vec<SymBoolExpr>) -> Vec<SymBoolExpr> {
    if constraints.iter().any(SymBoolExpr::contains_hard_arith) {
        return simplify_bounded_group(cx, constraints);
    }
    cx.split_zero_checks = true;
    let count = constraints.len();
    let constraints = normalize_constraint_batch(
        constraints.into_iter().map(|constraint| normalize_bool_for_solver(cx, constraint)),
        count,
    );
    let constraints = simplify_bounded_group(cx, constraints);
    cx.split_zero_checks = false;
    constraints
}

fn simplify_bounded_group(cx: &mut SymCx, mut constraints: Vec<SymBoolExpr>) -> Vec<SymBoolExpr> {
    // The conjuncts from this index on are settled: the last pass left them as they are, next to
    // the same other conjuncts. That holds until this pass changes a conjunct before them.
    let mut settled = usize::MAX;
    // Later predicates can expose guards needed by earlier ones. Revisit the retained
    // conjunction, but bound the work; unfinished simplification is still sound SMT input.
    for _ in 0..MAX_CONTEXTUAL_PASSES {
        let previous = constraints.clone();
        let mut index = 0;
        // The index after the last conjunct this pass changed.
        let mut changed_to = 0;
        while index < constraints.len() && !cx.timed_out() {
            if changed_to == 0 && index >= settled {
                break;
            }
            let context = ConstraintContext::for_rewrite(cx, &constraints, index);
            let rewritten = context.normalize_bool(cx, constraints[index].clone(), false);
            let changed = rewritten != constraints[index];
            constraints[index] = rewritten;
            // Revisit each newly exposed conjunct with the retained supporting facts. Otherwise a
            // division rewrite can leave a simple contradiction hidden until the SMT fallback.
            if let SymBoolExprKind::And(terms) = constraints[index].kind() {
                let terms = terms.to_vec();
                constraints.splice(index..=index, terms);
                changed_to = index + 1;
                continue;
            }
            match context.bounded_bool_value(&constraints[index]) {
                Some(false) => return vec![SymBoolExpr::constant(cx, false)],
                Some(true) => {
                    constraints.remove(index);
                    changed_to = index.max(1);
                }
                None => {
                    index += 1;
                    if changed {
                        changed_to = index;
                    }
                }
            }
        }
        // Contextual rewrites may change sort order or expose a conjunction.
        let visited = constraints.clone();
        let count = constraints.len();
        constraints = normalize_constraint_batch(constraints, count);
        if constraints == previous || constraints.iter().any(|c| c.as_const() == Some(false)) {
            break;
        }
        settled = if constraints == visited && !cx.timed_out() { changed_to } else { usize::MAX };
    }
    constraints
}

fn mark_conjuncts(expr: &SymBoolExpr, out: &mut HashSet<SymBoolExpr>) {
    let mut pending = vec![expr.clone()];
    while let Some(expr) = pending.pop() {
        if !out.insert(expr.clone()) {
            continue;
        }
        if let SymBoolExprKind::And(values) = expr.kind() {
            pending.extend(values.iter().cloned());
        }
    }
}

fn normalize_constraint_batch(
    constraints: impl IntoIterator<Item = SymBoolExpr>,
    capacity: usize,
) -> Vec<SymBoolExpr> {
    let mut normalized = Vec::with_capacity(capacity);
    for constraint in constraints {
        if constraint.as_const() == Some(false) {
            return vec![constraint];
        }
        constraint.push_normalized_conjuncts(&mut normalized);
    }
    sort_dedup_bool_exprs(&mut normalized);
    normalized
}

fn sort_dedup_bool_exprs(exprs: &mut Vec<SymBoolExpr>) {
    // Hash-consing already caches deterministic structural hashes. Only render full structural
    // keys for the exceedingly rare case where two distinct expressions collide.
    exprs.sort_unstable_by(bool_expr_cmp);
    exprs.dedup();
}

fn bool_expr_cmp(left: &SymBoolExpr, right: &SymBoolExpr) -> std::cmp::Ordering {
    if left == right {
        return std::cmp::Ordering::Equal;
    }
    left.stable_hash_cmp(right)
        .then_with(|| bool_structural_key(left).cmp(&bool_structural_key(right)))
}

fn bool_structural_key(expr: &SymBoolExpr) -> String {
    let mut key = String::new();
    write_bool_structural_key(&mut key, expr);
    key
}

fn write_bool_structural_key(out: &mut String, expr: &SymBoolExpr) {
    match expr.kind() {
        SymBoolExprKind::Const(value) => {
            let _ = write!(out, "0:{value}");
        }
        SymBoolExprKind::Not(value) => {
            out.push_str("1:");
            write_bool_structural_key(out, value);
        }
        SymBoolExprKind::And(values) => {
            let _ = write!(out, "2:{}:", values.len());
            for value in values.iter() {
                write_bool_structural_key(out, value);
                out.push(';');
            }
        }
        SymBoolExprKind::Cmp(op, left, right) => {
            let _ = write!(out, "3:{}:", *op as u8);
            write_expr_structural_key(out, left);
            out.push(':');
            write_expr_structural_key(out, right);
        }
    }
}

fn write_expr_structural_key(out: &mut String, expr: &SymExpr) {
    match expr.kind() {
        SymExprKind::Const(value) => {
            let _ = write!(out, "0:{value:064x}");
        }
        SymExprKind::Var(name) => {
            let _ = write!(out, "1:{}", name.id());
        }
        SymExprKind::GasLeft(symbol) => {
            let _ = write!(out, "2:{}", symbol.id());
        }
        SymExprKind::Keccak { name, len, bytes } => {
            let _ = write!(out, "3:{}:", name.id());
            write_expr_structural_key(out, len);
            write_exprs_structural_key(out, bytes);
        }
        SymExprKind::Hash { name, algorithm, bytes } => {
            let _ = write!(out, "4:{}:{algorithm}:", name.id());
            write_exprs_structural_key(out, bytes);
        }
        SymExprKind::ArraySelect { array, index, is_byte } => {
            let _ = write!(out, "8:{}:{}:", array.id(), u8::from(*is_byte));
            write_expr_structural_key(out, index);
        }
        SymExprKind::Not(value) => {
            out.push_str("5:");
            write_expr_structural_key(out, value);
        }
        SymExprKind::BinOp(op, left, right) => {
            let _ = write!(out, "6:{}:", *op as u8);
            write_expr_structural_key(out, left);
            out.push(':');
            write_expr_structural_key(out, right);
        }
        SymExprKind::TernOp(op, left, right, modulus) => {
            let _ = write!(out, "7:{}:", *op as u8);
            write_expr_structural_key(out, left);
            out.push(':');
            write_expr_structural_key(out, right);
            out.push(':');
            write_expr_structural_key(out, modulus);
        }
        SymExprKind::Ite(condition, then_expr, else_expr) => {
            out.push_str("9:");
            write_bool_structural_key(out, condition);
            out.push(':');
            write_expr_structural_key(out, then_expr);
            out.push(':');
            write_expr_structural_key(out, else_expr);
        }
    }
}

fn write_exprs_structural_key(out: &mut String, exprs: &[SymExpr]) {
    let _ = write!(out, "{}:", exprs.len());
    for expr in exprs {
        write_expr_structural_key(out, expr);
        out.push(';');
    }
}

/// Returns whether canonically ordered normalized constraints contain a direct contradiction.
pub(super) fn constraints_are_directly_unsat(cx: &mut SymCx, constraints: &[SymBoolExpr]) -> bool {
    let mut derived = Vec::new();
    for constraint in constraints {
        let Some(fact) = bitwise_bool_word_fact(cx, constraint) else {
            continue;
        };
        if let SymBoolExprKind::And(values) = fact.kind() {
            // A positive conjunction implies each member independently. Retain the aggregate for
            // exact matches, but expose its members to the direct contradiction check as well.
            derived.extend(values.iter().cloned());
        }
        derived.push(fact);
    }
    let contains = |expected: &SymBoolExpr| {
        constraints.binary_search_by(|candidate| bool_expr_cmp(candidate, expected)).is_ok()
            || derived.contains(expected)
    };
    constraints.iter().chain(&derived).any(|constraint| match constraint.kind() {
        SymBoolExprKind::Const(false) => true,
        SymBoolExprKind::Not(inner)
            if let SymBoolExprKind::And(values) = inner.kind()
                && values.iter().all(&contains) =>
        {
            true
        }
        SymBoolExprKind::Not(inner) => contains(inner),
        _ => {
            let negated = constraint.clone().not(cx);
            contains(&negated)
        }
    })
}

fn bitwise_bool_word_fact(cx: &mut SymCx, constraint: &SymBoolExpr) -> Option<SymBoolExpr> {
    match constraint.kind() {
        SymBoolExprKind::Not(inner) => inner.zero_check_operand()?.bitwise_bool_word_condition(cx),
        _ => constraint
            .zero_check_operand()?
            .bitwise_bool_word_condition(cx)
            .map(|condition| condition.not(cx)),
    }
}

/// Drops a conjunct `!b` from a disjunct when `b` is another disjunct: `b || (!b && d)` is
/// `b || d`. Only disjuncts that stay unchanged absorb, so every step is an equivalence of the
/// whole disjunction. Then drops a disjunct `x == 0` when another disjunct is `x <= c`, since zero
/// is at most every `c`. Unoptimized checked `x * c` reverts unless `bool(x != 0 && x <= MAX / c)
/// | bool(x == 0)` is nonzero, which is then `x == 0 || x <= MAX / c` and finally `x <= MAX / c`.
fn absorb_negated_disjuncts(cx: &mut SymCx, condition: &SymBoolExpr) -> Option<SymBoolExpr> {
    let SymBoolExprKind::Not(inner) = condition.kind() else { return None };
    let SymBoolExprKind::And(negated) = inner.kind() else { return None };
    let disjuncts = negated.iter().map(|term| term.clone().not(cx)).collect::<Vec<_>>();
    let mut changed = false;
    let mut absorbed = Vec::with_capacity(disjuncts.len());
    for disjunct in &disjuncts {
        let SymBoolExprKind::And(terms) = disjunct.kind() else {
            absorbed.push(disjunct.clone());
            continue;
        };
        let mut kept = Vec::with_capacity(terms.len());
        for term in terms.iter() {
            let complement = term.clone().not(cx);
            if !disjuncts.iter().any(|other| {
                *other == complement && !matches!(other.kind(), SymBoolExprKind::And(_))
            }) {
                kept.push(term.clone());
            }
        }
        changed |= kept.len() < terms.len();
        absorbed.push(SymBoolExpr::and(cx, kept));
    }
    // `x == 0 || x <= c` is `x <= c`, since zero is at most every `c`.
    let bounded = absorbed
        .iter()
        .filter_map(|disjunct| match disjunct.kind() {
            SymBoolExprKind::Cmp(SymCmpOp::Ule, value, _) => Some(value.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    let len = absorbed.len();
    absorbed.retain(|disjunct| {
        disjunct.zero_check_operand().is_none_or(|value| !bounded.contains(value))
    });
    changed |= absorbed.len() < len;
    changed.then(|| SymBoolExpr::or(cx, absorbed))
}

/// Returns whether every expression in `subset` appears in `superset`.
///
/// Both slices must be strictly sorted (sorted and deduplicated) according to [`bool_expr_cmp`].
pub(super) fn sorted_bool_exprs_are_subset(
    subset: &[SymBoolExpr],
    superset: &[SymBoolExpr],
) -> bool {
    if subset.len() > superset.len() {
        return false;
    }
    debug_assert!(subset.windows(2).all(|pair| bool_expr_cmp(&pair[0], &pair[1]).is_lt()));
    debug_assert!(superset.windows(2).all(|pair| bool_expr_cmp(&pair[0], &pair[1]).is_lt()));

    let mut sup = superset.iter();
    for expected in subset {
        loop {
            let Some(candidate) = sup.next() else {
                return false;
            };
            match bool_expr_cmp(candidate, expected) {
                std::cmp::Ordering::Less => {}
                std::cmp::Ordering::Equal => break,
                std::cmp::Ordering::Greater => return false,
            }
        }
    }
    true
}

/// Normalizes one boolean expression into an equivalent, solver-friendlier form.
///
/// Every rewrite is optional, so once the run has timed out, the rest stays as it is. The rewrites
/// of a flag normalize the conditions that it combines, several times each, so the results are
/// memoized: otherwise the work doubles with each flag that a loop adds.
pub(crate) fn normalize_bool_for_solver(cx: &mut SymCx, expr: SymBoolExpr) -> SymBoolExpr {
    if expr.as_const().is_some() || cx.timed_out() {
        return expr;
    }
    if let Some(normalized) = cx.solver_normalized_bool(&expr) {
        return normalized;
    }
    let normalized = expr.fold(cx, &mut normalize_bool_node_for_solver);
    cx.record_solver_normalized_bool(expr, normalized.clone());
    normalized
}

impl SymBoolExpr {
    fn push_normalized_conjuncts(self, out: &mut Vec<Self>) {
        match self.kind() {
            SymBoolExprKind::Const(true) => {}
            SymBoolExprKind::And(values) => {
                for value in values.iter().cloned() {
                    value.push_normalized_conjuncts(out);
                }
            }
            _ => out.push(self),
        }
    }
}

fn normalize_bool_node_for_solver(cx: &mut SymCx, expr: SymBoolExpr) -> SymBoolExpr {
    if let Some(normalized) = expr.normalize_udiv_for_solver(cx) {
        return normalized;
    }

    match expr.kind() {
        SymBoolExprKind::Not(value) => match value.kind() {
            SymBoolExprKind::Cmp(SymCmpOp::Ult, left, right)
                if matches!(left.kind(), SymExprKind::Not(_)) =>
            {
                normalize_cmp_for_solver(cx, SymCmpOp::Ule, right.clone(), left.clone())
            }
            // The mirror: `!(y <= ~x) => ~x < y`, so both negations share one canonical form.
            SymBoolExprKind::Cmp(SymCmpOp::Ule, left, right)
                if matches!(right.kind(), SymExprKind::Not(_)) =>
            {
                normalize_cmp_for_solver(cx, SymCmpOp::Ult, right.clone(), left.clone())
            }
            _ => expr,
        },
        SymBoolExprKind::Cmp(op, left, right) => {
            let left = normalize_expr_for_solver(cx, left.clone());
            let right = normalize_expr_for_solver(cx, right.clone());
            if *op == SymCmpOp::Eq && polynomial_identity(&left, &right) {
                return SymBoolExpr::constant(cx, true);
            }
            if let Some(normalized) = normalize_ite_branch_cmp(cx, *op, &left, &right) {
                return normalized;
            }
            let normalized = normalize_cmp_for_solver(cx, *op, left, right);
            normalized.normalize_udiv_for_solver(cx).unwrap_or(normalized)
        }
        _ => expr,
    }
}

/// Compares an `ite` against one of its own branches, as in `ite(c, a, b) < b => c && a < b`.
/// Fires only when one branch comparison folds to `false`, so the expression never grows; for a
/// strict comparison the branch equal to the other operand always does. Equality is left to
/// `SymBoolExpr::ite_eq_arm`.
fn normalize_ite_branch_cmp(
    cx: &mut SymCx,
    op: SymCmpOp,
    left: &SymExpr,
    right: &SymExpr,
) -> Option<SymBoolExpr> {
    if op == SymCmpOp::Eq {
        return None;
    }
    let (condition, then_value, else_value, ite_on_left) = match (left.kind(), right.kind()) {
        (SymExprKind::Ite(condition, then_value, else_value), _)
            if then_value == right || else_value == right =>
        {
            (condition, then_value, else_value, true)
        }
        (_, SymExprKind::Ite(condition, then_value, else_value))
            if then_value == left || else_value == left =>
        {
            (condition, then_value, else_value, false)
        }
        _ => return None,
    };
    let mut branch_cmp = |value: &SymExpr| {
        if ite_on_left {
            SymBoolExpr::cmp(cx, op, value.clone(), right.clone())
        } else {
            SymBoolExpr::cmp(cx, op, left.clone(), value.clone())
        }
    };
    let then_cmp = branch_cmp(then_value);
    let else_cmp = branch_cmp(else_value);
    let selected = if then_cmp.as_const() == Some(false) {
        let not_condition = condition.clone().not(cx);
        SymBoolExpr::and(cx, vec![not_condition, else_cmp])
    } else if else_cmp.as_const() == Some(false) {
        SymBoolExpr::and(cx, vec![condition.clone(), then_cmp])
    } else {
        return None;
    };
    Some(normalize_bool_for_solver(cx, selected))
}

fn normalize_cmp_for_solver(
    cx: &mut SymCx,
    op: SymCmpOp,
    left: SymExpr,
    right: SymExpr,
) -> SymBoolExpr {
    if let Some(normalized) = normalize_mul_high_factor_cmp(cx, op, &left, &right) {
        return normalized;
    }
    if op == SymCmpOp::Eq
        && let Some(normalized) = normalize_quotient_offset_eq(cx, &left, &right)
    {
        return normalized;
    }
    if op == SymCmpOp::Eq
        && let Some((a, b)) =
            mul_high_operands(&left, &right).or_else(|| mul_high_operands(&right, &left))
    {
        let high = SymExpr::binop(cx, SymBinOp::MulHigh, a.clone(), b.clone());
        return SymBoolExpr::eq_word_const(cx, &high, U256::ZERO);
    }
    if op == SymCmpOp::Eq {
        for (quotient, expected) in [(&left, &right), (&right, &left)] {
            if let Some((denominator, value)) =
                ConstraintContext::mul_div_identity_operands(quotient, expected)
                && let Some(factor) = denominator.as_const().filter(|value| !value.is_zero())
            {
                // For constant k > 0, (x * k mod 2^256) / k == x iff x <= MAX / k.
                // The quotient cannot exceed MAX / k; conversely this bound prevents wrapping.
                // Retain that exact bound instead of asking SMT to solve the overflow check.
                // `SymExpr::binop` folds a zero factor away, so the non-zero filter is only a
                // defensive guard against `MAX / 0` should that folding ever change.
                return SymBoolExpr::cmp_word_const(cx, SymCmpOp::Ule, value, U256::MAX / factor);
            }
        }
        if nested_const_quotient_eq(&left, &right) {
            return SymBoolExpr::constant(cx, true);
        }
        for (quotient, expected) in [(&left, &right), (&right, &left)] {
            // solc's checked `x * c` guard, `(x * c) / x == c` under `x != 0`, holds exactly when
            // the product does not wrap: `x <= MAX / c`. Keep that bound instead of the quotient,
            // which z3 solves slowly when `c` is a power of two, built as a shift.
            let (guarded, zero_condition) = match quotient.kind() {
                SymExprKind::Ite(condition, zero, guarded)
                    if zero.as_const() == Some(U256::ZERO) =>
                {
                    (guarded, Some(condition))
                }
                _ => (quotient, None),
            };
            if let Some(factor) = expected.as_const().filter(|factor| !factor.is_zero())
                && let Some((denominator, other)) = ConstraintContext::mul_div_operands(guarded)
                && other.matches(expected)
                && denominator.as_const().is_none()
                && zero_condition.is_none_or(|condition| condition.is_zero_check_of(denominator))
            {
                let nonzero = SymBoolExpr::eq_word_const(cx, denominator, U256::ZERO).not(cx);
                let fits =
                    SymBoolExpr::cmp_word_const(cx, SymCmpOp::Ule, denominator, U256::MAX / factor);
                return SymBoolExpr::and(cx, vec![nonzero, fits]);
            }
        }
        if let Some(normalized) = normalize_signed_quotient_eq(cx, &left, &right) {
            return normalized;
        }
        for (difference, zero) in [(&left, &right), (&right, &left)] {
            if zero.as_const() == Some(U256::ZERO)
                && let SymExprKind::BinOp(SymBinOp::Sub | SymBinOp::Xor, left, right) =
                    difference.kind()
            {
                // Word subtraction is zero exactly when both operands are equal, including at the
                // modular boundary, and so is XOR. Solc commonly lowers optimized equality checks
                // to a subtraction, and assembly uses either.
                return SymBoolExpr::eq(cx, left.clone(), right.clone());
            }
        }
    }

    let (left, right) =
        if matches!(op, SymCmpOp::Ult | SymCmpOp::Ule | SymCmpOp::Ugt | SymCmpOp::Uge) {
            // Complement reverses unsigned order: ~x = MAX - x. Move it onto
            // the constant so interval analysis can see Solidity's addition guard.
            match (left.kind(), right.kind()) {
                (SymExprKind::Not(value), SymExprKind::Const(limit)) => {
                    (SymExpr::constant(cx, !*limit), value.clone())
                }
                (SymExprKind::Const(limit), SymExprKind::Not(value)) => {
                    (value.clone(), SymExpr::constant(cx, !*limit))
                }
                _ => (left, right),
            }
        } else {
            (left, right)
        };
    // `~a < b` states that `a + b` wraps and `b <= ~a` that it does not, just like an overflow
    // check on the sum.
    if let Some((small, large, wraps)) = op.unsigned_order(&left, &right)
        && let (limit, addend) = if wraps { (small, large) } else { (large, small) }
        && let Some(base) = limit.complement_operand()
    {
        return SymBoolExpr::add_overflow(cx, base, addend, wraps);
    }

    match op {
        // `a > b => b < a`.
        SymCmpOp::Ugt => SymBoolExpr::cmp(cx, SymCmpOp::Ult, right, left),
        // `a >= b => b <= a`.
        SymCmpOp::Uge => SymBoolExpr::cmp(cx, SymCmpOp::Ule, right, left),
        // `a >s b => b <s a`.
        SymCmpOp::Sgt => SymBoolExpr::cmp(cx, SymCmpOp::Slt, right, left),
        SymCmpOp::Eq | SymCmpOp::Ult | SymCmpOp::Ule | SymCmpOp::Slt => {
            SymBoolExpr::cmp(cx, op, left, right)
        }
    }
}

/// Rewrites solc's guard of a checked signed product with a constant, `sdiv(x * c, c) == x` or
/// `x != 0 && sdiv(x * c, x) == c`, into the range of `x` in which the product does not overflow.
///
/// If the quotient gives the other factor back, the exact product is no further from zero than the
/// word that was divided, so it did not wrap. Only `int256.min / -1` breaks this, as it wraps too.
fn normalize_signed_quotient_eq(
    cx: &mut SymCx,
    left: &SymExpr,
    right: &SymExpr,
) -> Option<SymBoolExpr> {
    [(left, right), (right, left)].into_iter().find_map(|(quotient, expected)| {
        let (guarded, zero_condition) = match quotient.kind() {
            SymExprKind::Ite(condition, zero, guarded) if zero.as_const() == Some(U256::ZERO) => {
                (guarded, Some(condition))
            }
            _ => (quotient, None),
        };
        let SymExprKind::BinOp(SymBinOp::SDiv, product, divisor) = guarded.kind() else {
            return None;
        };
        let (value, factor, wrapping) = match divisor.as_const() {
            Some(factor) => (expected, factor, I256::MINUS_ONE),
            None => (divisor, expected.as_const()?, I256::MIN),
        };
        let signed_factor = I256::from_raw(factor);
        if signed_factor.is_zero()
            || signed_factor == wrapping
            || !is_constant_multiple(product, value, factor)
            || zero_condition
                .is_some_and(|condition| condition.zero_check_operand() != Some(divisor))
        {
            return None;
        }
        // Only the minimum has no negation, so the range for -1 ends at the maximum.
        let [a, b] = [I256::MIN, I256::MAX]
            .map(|limit| limit.checked_div(signed_factor).unwrap_or(I256::MAX));
        let (min, max) = (a.min(b).into_raw(), a.max(b).into_raw());
        let mut out_of_range = vec![SymBoolExpr::cmp_word_const(cx, SymCmpOp::Slt, value, min)];
        if max != SIGNED_MAX {
            let max = SymExpr::constant(cx, max);
            out_of_range.push(SymBoolExpr::cmp(cx, SymCmpOp::Slt, max, value.clone()));
        }
        if divisor.as_const().is_none() {
            out_of_range.push(SymBoolExpr::eq_word_const(cx, value, U256::ZERO));
        }
        Some(SymBoolExpr::or(cx, out_of_range).not(cx))
    })
}

/// Returns whether `product` is `value * factor`, which construction writes as a shift if `factor`
/// is a power of two.
fn is_constant_multiple(product: &SymExpr, value: &SymExpr, factor: U256) -> bool {
    match product.kind() {
        SymExprKind::BinOp(SymBinOp::Mul, ..) => product
            .other_operand(SymBinOp::Mul, value)
            .is_some_and(|other| other.as_const() == Some(factor)),
        SymExprKind::BinOp(SymBinOp::Shl, left, shift) => {
            left == value
                && shift.as_const().is_some_and(|shift| {
                    shift < U256::from(256) && U256::ONE << shift.to::<usize>() == factor
                })
        }
        _ => false,
    }
}

/// Simple facts learned from the normalized conjunction currently being queried.
#[derive(Default)]
pub(super) struct ConstraintContext {
    upper_bounds: HashMap<SymExpr, U256>,
    lower_bounds: HashMap<SymExpr, U256>,
    unsigned_lower_bounds: HashMap<SymExpr, U256>,
    exact_values: HashMap<SymExpr, U256>,
    conflicting_exact_values: HashSet<SymExpr>,
    non_wrapping_products: HashSet<(SymExpr, SymExpr)>,
    /// The `(x, d)` pairs asserted to satisfy `x % d == 0` once `d` is nonzero.
    ///
    /// They decide comparisons rather than rewrite words. Words fold bottom-up, so rewriting the
    /// rounded product to `x` or the remainder to zero would hide shapes from enclosing rules:
    /// [`Self::quotient_of_rounded_product`], Solidity's checked-multiplication guard, and the
    /// rebuild of `x - x % d` as `(x / d) * d`.
    exact_multiples: HashSet<(SymExpr, SymExpr)>,
    /// Conjuncts of the context, which decide `ite` conditions they assert or deny.
    facts: HashSet<SymBoolExpr>,
    /// The words each word is asserted to be at most, by a `<=` or `<` conjunct.
    order_facts: HashMap<SymExpr, Vec<SymExpr>>,
    /// The `(small, large)` pairs of `order_facts` asserted by a strict `<` conjunct.
    strict_order_facts: HashSet<(SymExpr, SymExpr)>,
    /// The least signed upper bound each word is asserted to have, by a `<s` conjunct.
    signed_upper_bounds: HashMap<SymExpr, I256>,
    /// For each factor `x` of a product `x * k` that a literal `<=` or `<` conjunct asserts to be
    /// at most `large`, the pairs `(k, large)` in the iteration order of `facts`, built on first
    /// use.
    scaled_order_facts: OnceCell<HashMap<SymExpr, Vec<(SymExpr, SymExpr)>>>,
    /// Whether the context is complete, so [`Self::interval`] may reuse its results.
    sealed: bool,
    /// What [`Self::interval`] returned for each word once the context was sealed. Each call
    /// starts a fresh walk with the full budget, so its result depends only on the context and
    /// the word.
    intervals: RefCell<HashMap<SymExpr, Option<WordInterval>>>,
}

#[derive(Clone, Copy)]
struct WordInterval {
    min: U256,
    max: U256,
}

// These analyses are solver optimizations, so exceeding their local work budget must only make
// them decline a rewrite. Keeping the bound shared and private prevents deeply nested bytecode
// expressions from turning a proof shortcut into unbounded Rust recursion.
const MAX_LOCAL_ANALYSIS_NODES: usize = 256;
const MAX_OR_INTERVAL_NODES: usize = 64;
const MAX_CONTEXTUAL_PASSES: usize = 4;

/// Shared cache and node budgets for one interval or rounding analysis walk.
///
/// Walking a bitwise-`Or` subtree switches into a dedicated `or_intervals` map and `or_remaining`
/// allowance shared across the whole top-level query, so large or repeated `Or` operands can
/// neither starve the main `MAX_LOCAL_ANALYSIS_NODES` budget nor poison shared nodes in
/// `intervals`, and nested helpers stay within the same `Or` budget instead of restarting it.
struct IntervalWalk {
    intervals: HashMap<SymExpr, Option<WordInterval>>,
    remaining: usize,
    or_intervals: HashMap<SymExpr, Option<WordInterval>>,
    or_remaining: usize,
    inside_or: bool,
}

impl IntervalWalk {
    fn new() -> Self {
        Self {
            intervals: HashMap::default(),
            remaining: MAX_LOCAL_ANALYSIS_NODES,
            or_intervals: HashMap::default(),
            or_remaining: MAX_OR_INTERVAL_NODES,
            inside_or: false,
        }
    }

    const fn remaining(&self) -> usize {
        if self.inside_or { self.or_remaining } else { self.remaining }
    }

    const fn half_budget(&self) -> usize {
        if self.inside_or { MAX_OR_INTERVAL_NODES / 2 } else { MAX_LOCAL_ANALYSIS_NODES / 2 }
    }

    const fn consume_one(&mut self) -> bool {
        let slot = if self.inside_or { &mut self.or_remaining } else { &mut self.remaining };
        let Some(next) = slot.checked_sub(1) else {
            return false;
        };
        *slot = next;
        true
    }

    fn get(&self, expr: &SymExpr) -> Option<Option<WordInterval>> {
        if self.inside_or {
            self.or_intervals.get(expr).or_else(|| self.intervals.get(expr)).copied()
        } else {
            self.intervals.get(expr).copied()
        }
    }

    fn insert(&mut self, expr: SymExpr, interval: Option<WordInterval>) {
        if self.inside_or {
            self.or_intervals.insert(expr, interval);
        } else {
            self.intervals.insert(expr, interval);
        }
    }

    fn with_or_budget<T>(&mut self, f: impl FnOnce(&mut Self) -> Option<T>) -> Option<T> {
        if self.inside_or {
            return f(self);
        }
        if self.or_remaining == 0 {
            return None;
        }
        self.inside_or = true;
        let result = f(self);
        self.inside_or = false;
        result
    }
}

/// The largest non-negative signed word, `2^255 - 1`.
const SIGNED_MAX: U256 = I256::MAX.into_raw();

impl WordInterval {
    fn new(min: U256, max: U256) -> Option<Self> {
        (min <= max).then_some(Self { min, max })
    }

    const fn exact(value: U256) -> Self {
        Self { min: value, max: value }
    }

    fn with_bounds(self, lower: Option<U256>, upper: Option<U256>) -> Option<Self> {
        Self::new(
            self.min.max(lower.unwrap_or(U256::ZERO)),
            self.max.min(upper.unwrap_or(U256::MAX)),
        )
    }
}

/// An inclusive range of a word read as a two's complement signed integer.
#[derive(Clone, Copy)]
pub(in crate::runtime::solver) struct SignedInterval {
    pub(in crate::runtime::solver) min: I256,
    pub(in crate::runtime::solver) max: I256,
}

impl SignedInterval {
    pub(in crate::runtime::solver) fn new(min: I256, max: I256) -> Option<Self> {
        (min <= max).then_some(Self { min, max })
    }

    /// Reads an unsigned range that does not cross the sign bit.
    fn from_unsigned(interval: WordInterval) -> Option<Self> {
        (interval.min.bit(255) == interval.max.bit(255))
            .then(|| Self { min: I256::from_raw(interval.min), max: I256::from_raw(interval.max) })
    }

    /// Returns the range of the product, or `None` when it may overflow. The corners bound the
    /// product over the whole box.
    pub(in crate::runtime::solver) fn checked_mul(self, other: Self) -> Option<Self> {
        let corners = [
            self.min.checked_mul(other.min)?,
            self.min.checked_mul(other.max)?,
            self.max.checked_mul(other.min)?,
            self.max.checked_mul(other.max)?,
        ];
        Some(Self { min: corners.into_iter().min()?, max: corners.into_iter().max()? })
    }
}

impl ConstraintContext {
    pub(super) fn new(constraints: &[SymBoolExpr]) -> Self {
        Self::from_constraints(constraints.iter(), constraints.len()).sealed()
    }

    /// Marks the context complete, so no later change can invalidate a cached interval.
    const fn sealed(mut self) -> Self {
        self.sealed = true;
        self
    }

    /// Decides whether `predicate` is implied true or false by the facts in this context.
    pub(super) fn decide_predicate(&self, cx: &mut SymCx, predicate: &SymBoolExpr) -> Option<bool> {
        if let Some(value) = predicate.as_const() {
            return Some(value);
        }
        if self.facts.contains(predicate) {
            return Some(true);
        }
        if self.facts.contains(&predicate.clone().not(cx)) {
            return Some(false);
        }
        match predicate.kind() {
            SymBoolExprKind::Const(value) => Some(*value),
            SymBoolExprKind::Not(inner) => self.decide_predicate(cx, inner).map(|value| !value),
            SymBoolExprKind::And(terms) => ensure_sufficient_stack(|| {
                let mut all_true = true;
                for term in terms.iter() {
                    match self.decide_predicate(cx, term) {
                        Some(false) => return Some(false),
                        Some(true) => {}
                        None => all_true = false,
                    }
                }
                all_true.then_some(true)
            }),
            SymBoolExprKind::Cmp(op, left, right) => {
                if *op == SymCmpOp::Eq
                    && (self.strict_order_facts.contains(&(left.clone(), right.clone()))
                        || self.strict_order_facts.contains(&(right.clone(), left.clone())))
                {
                    return Some(false);
                }
                if let Some(value) = self.bounded_bool_value(predicate) {
                    return Some(value);
                }
                let normalized = self.normalize_bool(cx, predicate.clone(), true);
                if let Some(value) = normalized.as_const() {
                    return Some(value);
                }
                if self.facts.contains(&normalized) {
                    return Some(true);
                }
                if self.facts.contains(&normalized.clone().not(cx)) {
                    return Some(false);
                }
                self.bounded_bool_value(&normalized)
            }
        }
    }

    fn from_constraints<'a>(
        constraints: impl Clone + Iterator<Item = &'a SymBoolExpr>,
        constraint_count: usize,
    ) -> Self {
        let mut context =
            Self::from_constraints_with_lower_bounds(constraints, constraint_count, true);
        // Only contexts that never remove a conjunct they were built from may chain order facts.
        // The batch context also rewrites its own conjuncts, and a chain through a guard could
        // prove that the guard itself is redundant.
        context.close_order_facts();
        context
    }

    /// Builds a rewrite context from the other retained conjuncts, never the predicate itself.
    fn for_rewrite(cx: &mut SymCx, constraints: &[SymBoolExpr], index: usize) -> Self {
        let supporting = constraints
            .iter()
            .enumerate()
            .filter_map(|(i, constraint)| (i != index).then_some(constraint));
        let mut context = Self::from_constraints(supporting.clone(), constraints.len() - 1);
        context.record_nonzero_divisors(cx, &constraints[index]);
        context.record_non_wrapping_products(cx, supporting.clone());
        // Product bounds can then turn scaled zero checks into exact operand facts.
        for constraint in supporting {
            context.record_scaled_zero_fact(cx, constraint);
        }
        context.sealed()
    }

    /// Builds a context for refuting the whole conjunction, which also learns the products that
    /// its successful overflow guards keep from wrapping.
    ///
    /// A guard is then both a conjunct and a fact, which is sound only because every conjunct
    /// stays asserted. This context must not justify removing or rewriting a conjunct; use
    /// [`Self::for_rewrite`] for that.
    pub(super) fn for_refutation(cx: &mut SymCx, constraints: &[SymBoolExpr]) -> Self {
        let mut context = Self::from_constraints(constraints.iter(), constraints.len());
        context.record_non_wrapping_products(cx, constraints.iter());
        context.sealed()
    }

    fn from_constraints_with_lower_bounds<'a>(
        constraints: impl Clone + Iterator<Item = &'a SymBoolExpr>,
        constraint_count: usize,
        promote_unsigned_bounds: bool,
    ) -> Self {
        let mut context = Self::default();
        // Each conjunct is a fact, and most bound a word, so the maps would otherwise grow by
        // rehashing in every context built for a group.
        context.facts.reserve(constraint_count);
        context.upper_bounds.reserve(constraint_count);
        context.lower_bounds.reserve(constraint_count);
        for constraint in constraints.clone() {
            mark_conjuncts(constraint, &mut context.facts);
            context.record_exact_value_constraint(constraint);
            context.record_upper_bound_constraint(constraint);
            context.record_lower_bound_constraint(constraint);
            context.record_unsigned_lower_bound_constraint(constraint, promote_unsigned_bounds);
            context.record_zero_mul_high(constraint);
        }
        for fact in &context.facts {
            if let Some((value, divisor)) = Self::exact_multiple_fact(fact) {
                context.exact_multiples.insert((value.clone(), divisor.clone()));
            }
            if let Some((value, max)) = signed_upper_bound(fact) {
                let bound = context.signed_upper_bounds.entry(value.clone()).or_insert(max);
                *bound = (*bound).min(max);
            }
            let Some((small, large, strict)) = literal_order(fact) else { continue };
            if strict {
                context.strict_order_facts.insert((small.clone(), large.clone()));
            }
            context.order_facts.entry(small.clone()).or_default().push(large.clone());
        }
        // A bounded number of rounds closes ordinary order chains. Relational propagation keeps
        // strict comparisons weak (`a < b` propagates only `a <= upper(b)`), so inconsistent
        // cycles cannot tighten a bound one integer at a time across the uint256 domain.
        for _ in 0..constraint_count {
            let mut changed = false;
            for constraint in constraints.clone() {
                changed |= context.propagate_order_bounds(constraint);
            }
            if !changed {
                break;
            }
        }
        context.propagate_masked_upper_bounds();
        context
    }

    /// Adds `a <= c` for asserted `a <= b` and `b <= c`, strictly once either link is strict. Each
    /// round composes the relation with itself, doubling the closed chain length, and facts only
    /// grow within the budget, so the rounds end. A closure larger
    /// than `MAX_LOCAL_ANALYSIS_NODES` pairs keeps only the literal facts, since a missing fact
    /// only declines a rewrite, and a partial closure would depend on hash iteration order.
    fn close_order_facts(&mut self) {
        let mut pair_count = self.order_facts.values().map(Vec::len).sum::<usize>();
        if !(2..MAX_LOCAL_ANALYSIS_NODES).contains(&pair_count) {
            return;
        }
        let literal = (self.order_facts.clone(), self.strict_order_facts.clone());
        loop {
            // Distinct pairs to add or make strict, so duplicates through other middles are free.
            let mut derived = HashMap::<(SymExpr, SymExpr), bool>::default();
            for (small, middles) in &self.order_facts {
                for middle in middles {
                    let strict_link =
                        self.strict_order_facts.contains(&(small.clone(), middle.clone()));
                    for large in self.asserted_upper_bounds(middle) {
                        let strict = strict_link
                            || self.strict_order_facts.contains(&(middle.clone(), large.clone()));
                        let known = middles.contains(large);
                        if large == small
                            || (known
                                && (!strict
                                    || self
                                        .strict_order_facts
                                        .contains(&(small.clone(), large.clone()))))
                        {
                            continue;
                        }
                        let entry =
                            derived.entry((small.clone(), large.clone())).or_insert_with(|| {
                                pair_count += usize::from(!known);
                                false
                            });
                        *entry |= strict;
                        if pair_count > MAX_LOCAL_ANALYSIS_NODES {
                            (self.order_facts, self.strict_order_facts) = literal;
                            return;
                        }
                    }
                }
            }
            if derived.is_empty() {
                return;
            }
            for ((small, large), strict) in derived {
                let uppers = self.order_facts.entry(small.clone()).or_default();
                if !uppers.contains(&large) {
                    uppers.push(large.clone());
                }
                if strict {
                    self.strict_order_facts.insert((small, large));
                }
            }
        }
    }

    /// Transfers `x & low_mask <= k` to `x` once another bound proves `x` fits the mask, so the
    /// bound survives dropping the mask from `x`.
    fn propagate_masked_upper_bounds(&mut self) {
        let transferred = self
            .upper_bounds
            .iter()
            .filter_map(|(masked, bound)| {
                let SymExprKind::BinOp(SymBinOp::And, value, mask) = masked.kind() else {
                    return None;
                };
                let bits = mask_low_bits(mask.as_const()?)?;
                (self.upper_bounds.get(value)?.bit_len() <= bits).then(|| (value.clone(), *bound))
            })
            .collect::<Vec<_>>();
        for (value, bound) in transferred {
            self.record_upper_bound(value, bound);
        }
    }

    /// Conservatively identifies every conjunct that path facts may rewrite.
    fn requires_independent_context(expr: &SymBoolExpr) -> bool {
        let root_candidate = match expr.kind() {
            SymBoolExprKind::Cmp(op, left, right) => match op {
                SymCmpOp::Eq => {
                    Self::mul_div_identity_operands(left, right).is_some()
                        || Self::mul_div_identity_operands(right, left).is_some()
                        || Self::masked_word_side_eq_self_shape(left, right).is_some()
                        || Self::masked_word_side_eq_self_shape(right, left).is_some()
                        || expr.zero_check_operand().is_some_and(|word| {
                            matches!(word.kind(), SymExprKind::TernOp(SymTernOp::MulDiv, ..))
                        })
                }
                SymCmpOp::Ult | SymCmpOp::Ule => {
                    Self::udiv_comparison_operands(*op, left, right).is_some()
                        || Self::addend_difference_shape(left, right)
                        || Self::weighted_floor_shape(left, right)
                        || Self::capped_multiple_shape(left, right)
                        || Self::capped_multiple_shape(right, left)
                }
                SymCmpOp::Slt | SymCmpOp::Sgt => true,
                SymCmpOp::Ugt | SymCmpOp::Uge => false,
            },
            SymBoolExprKind::Not(value) => match value.kind() {
                SymBoolExprKind::Cmp(op, left, right)
                    if Self::udiv_comparison_operands(*op, left, right).is_some() =>
                {
                    true
                }
                SymBoolExprKind::Cmp(SymCmpOp::Ult | SymCmpOp::Ule, left, right)
                    if Self::addend_difference_shape(right, left)
                        || Self::weighted_floor_shape(right, left)
                        || Self::capped_multiple_shape(left, right)
                        || Self::capped_multiple_shape(right, left) =>
                {
                    true
                }
                SymBoolExprKind::Cmp(SymCmpOp::Slt | SymCmpOp::Sgt, _, _) => true,
                _ => value.zero_check_operand().is_some_and(|word| {
                    matches!(
                        word.kind(),
                        SymExprKind::BinOp(SymBinOp::Or, _, _)
                            | SymExprKind::TernOp(SymTernOp::MulDiv, ..)
                    )
                }),
            },
            SymBoolExprKind::Const(_) | SymBoolExprKind::And(_) => false,
        };
        root_candidate
            || expr.contains_udiv()
            || expr.visit_bool(|word| {
                matches!(
                    word.kind(),
                    SymExprKind::Ite(_, _, _) | SymExprKind::BinOp(SymBinOp::URem, _, _)
                )
            })
    }

    /// Returns whether `large` is `(a + b) - part` and `small` is `a` or `b`. Such a comparison is
    /// decided from the sum not wrapping, which a bound recorded from the comparison itself could
    /// otherwise supply.
    fn addend_difference_shape(small: &SymExpr, large: &SymExpr) -> bool {
        matches!(large.kind(), SymExprKind::BinOp(SymBinOp::Sub, sum, _)
            if matches!(sum.kind(), SymExprKind::BinOp(SymBinOp::Add, a, b)
                if a == small || b == small))
    }

    /// Returns whether `small` is a product and `large` is a sum of two products, as for `b * k`
    /// against a weighted sum `p * u + q * (k - u)`, whose narrow weights are still masked here.
    /// Such a comparison is decided from neither product nor the sum wrapping, which a bound
    /// recorded from the comparison itself could otherwise supply.
    fn weighted_floor_shape(small: &SymExpr, large: &SymExpr) -> bool {
        let is_product =
            |expr: &SymExpr| matches!(expr.kind(), SymExprKind::BinOp(SymBinOp::Mul, _, _));
        is_product(small)
            && matches!(large.kind(), SymExprKind::BinOp(SymBinOp::Add, first, second)
                if is_product(first) && is_product(second))
    }

    /// Returns whether `small` is `x * m` and `large` is `(x * c + 1) * k` for constants `c` and
    /// `k`. Such a comparison is decided from `x * c` not wrapping, which a bound recorded from the
    /// comparison itself could otherwise supply. Callers check both operand orders, since `a <= b`
    /// arrives as `!(b < a)`.
    fn capped_multiple_shape(small: &SymExpr, large: &SymExpr) -> bool {
        let SymExprKind::BinOp(SymBinOp::Mul, p, q) = large.kind() else { return false };
        [(p, q), (q, p)].into_iter().any(|(multiplier, scale)| {
            matches!(multiplier.kind(), SymExprKind::BinOp(SymBinOp::Add, bound, one)
                if one.as_const() == Some(U256::ONE)
                    && Self::capped_multiple_operands(small, bound, scale).is_some())
        })
    }

    fn normalize_bool(
        &self,
        cx: &mut SymCx,
        expr: SymBoolExpr,
        context_free_changed: bool,
    ) -> SymBoolExpr {
        let may_normalize_word = !self.is_exact_value_constraint(&expr)
            && expr.visit_bool(|word| self.may_normalize_word(word));
        let expr = if may_normalize_word {
            let expr = expr.fold_exprs(cx, &mut |cx, expr| self.normalize_word(cx, expr));
            normalize_bool_for_solver(cx, expr)
        } else if context_free_changed {
            // The first pass can create new Boolean predicates, such as an overflow comparison
            // while eliminating a division. Normalize those predicates before applying facts.
            normalize_bool_for_solver(cx, expr)
        } else {
            expr
        };
        if let Some(normalized) = self.normalize_signed_add_comparison(cx, &expr) {
            return normalized;
        }
        if let Some(normalized) = self.normalize_mul_div_zero_check(cx, &expr) {
            return normalized;
        }
        if let Some(value) = self.rounding_comparison_value(&expr) {
            return SymBoolExpr::constant(cx, value);
        }
        if let Some(value) = self.division_comparison_value(&expr) {
            return SymBoolExpr::constant(cx, value);
        }
        let (inner, negated) = match expr.kind() {
            SymBoolExprKind::Not(value) => (value, true),
            _ => (&expr, false),
        };
        let negate =
            |cx: &mut SymCx, value: SymBoolExpr| if negated { value.not(cx) } else { value };
        // A kept original is revisited, so only add its rewrite while the context lacks it.
        if let SymBoolExprKind::Cmp(op, left, right) = inner.kind()
            && let Some((normalized, keep)) = self.normalize_udiv_comparison(cx, *op, left, right)
            && let normalized = negate(cx, normalized)
            && !(keep && self.facts.contains(&normalized))
        {
            return if keep {
                SymBoolExpr::and(cx, vec![expr.clone(), normalized])
            } else {
                normalized
            };
        }
        if let Some(ordered) = self.order_guarded_difference_comparison(cx, inner) {
            return negate(cx, ordered);
        }
        if let Some(word) = inner.zero_check_operand()
            && let Some(other_arm) = self.exclude_arm(cx, word, negated)
        {
            return other_arm;
        }

        // Each decided predicate is the value of `inner`; the result applies the negation.
        let decided = if negated && self.unsigned_bool_always_true(inner) {
            Some(true)
        } else if let SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right) = inner.kind()
            && (self.mul_div_identity(left, right)
                || self.mul_div_identity(right, left)
                || self.exact_multiple_identity(left, right)
                || self.exact_multiple_identity(right, left)
                // `x & mask == x` when the current context proves `x <= mask`.
                || self.masked_word_eq_self(left, right))
        {
            Some(true)
        } else if let Some(word) = inner.zero_check_operand() {
            if self.word_bool_always_true(cx, word) {
                // `always_true_word == 0 => false`.
                Some(false)
            } else {
                // `x % d == 0 => true` for a recorded exact multiple `x` of a nonzero `d`.
                self.exact_multiple_remainder(word).then_some(true)
            }
        } else {
            None
        };
        match decided {
            Some(value) => SymBoolExpr::constant(cx, value != negated),
            None => expr,
        }
    }

    fn record_exact_value_constraint(&mut self, constraint: &SymBoolExpr) {
        let SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right) = constraint.kind() else {
            return;
        };
        let Some((expr, value)) = const_side_bound(left, right) else {
            return;
        };
        if !matches!(expr.kind(), SymExprKind::Var(_))
            || self.conflicting_exact_values.contains(expr)
        {
            return;
        }
        if self.exact_values.get(expr).is_some_and(|current| *current != value) {
            self.exact_values.remove(expr);
            self.conflicting_exact_values.insert(expr.clone());
        } else {
            self.exact_values.insert(expr.clone(), value);
        }
    }

    fn may_normalize_word(&self, expr: &SymExpr) -> bool {
        if self.exact_values.contains_key(expr)
            || Self::mul_div_operands(expr).is_some()
            || Self::ceil_div_product(expr).is_some()
            || full_mul_div_operands(expr).is_some()
        {
            return true;
        }
        if let SymExprKind::BinOp(SymBinOp::MulHigh, left, right) = expr.kind()
            && self.has_non_wrapping_product(left, right)
        {
            return true;
        }
        match expr.kind() {
            SymExprKind::Ite(_, _, _) => true,
            SymExprKind::BinOp(SymBinOp::And, value, mask) => {
                mask.as_const().is_some_and(|mask| low_mask_bits_for_operand(value, mask).is_some())
            }
            SymExprKind::BinOp(SymBinOp::Or, left, right) => {
                left.as_const() == Some(U256::ONE)
                    || right.as_const() == Some(U256::ONE)
                    || wide_shift_quotient_operands(expr).is_some()
            }
            SymExprKind::BinOp(SymBinOp::Mul, _, _) => Self::constant_mul_operands(expr)
                .is_some_and(|(value, _)| Self::constant_mul_operands(value).is_some()),
            SymExprKind::BinOp(SymBinOp::UDiv, numerator, denominator) => {
                Self::rounded_product_operands(numerator).is_some()
                    || (denominator.as_const().is_some_and(|value| !value.is_zero())
                        && Self::scaled_offset_operands(numerator).is_some())
            }
            _ => false,
        }
    }

    fn normalize_word(&self, cx: &mut SymCx, expr: SymExpr) -> SymExpr {
        if let Some(value) = self.exact_values.get(&expr).copied() {
            return SymExpr::constant(cx, value);
        }
        let expr = match expr.kind() {
            SymExprKind::Ite(condition, then_value, else_value)
                if let Some(condition) = self.reduce_condition(cx, condition) =>
            {
                match condition.as_const() {
                    Some(true) => return then_value.clone(),
                    Some(false) => return else_value.clone(),
                    None => SymExpr::ite(cx, condition, then_value.clone(), else_value.clone()),
                }
            }
            _ => expr,
        };
        if let SymExprKind::Ite(condition, then_value, else_value) = expr.kind() {
            if let Some(condition) = self.normalize_signed_add_comparison(cx, condition) {
                return SymExpr::ite(cx, condition, then_value.clone(), else_value.clone());
            }
            // A sign extension of a value that already fits the narrower signed type, such as a
            // checked `int128` result, is the value itself.
            if let Some((value, sign_bit)) = sign_extension_operands(&expr)
                && self.signed_interval(value).is_some_and(|range| {
                    let half = I256::from_raw(sign_bit);
                    range.min >= -half && range.max < half
                })
            {
                return value.clone();
            }
        }
        if let Some(value) = self.quotient_of_rounded_product(&expr) {
            return value.clone();
        }
        if let Some(quotient) = self.full_mul_div(cx, &expr) {
            return quotient;
        }
        // A product the context guards against wrapping has no high word.
        if let SymExprKind::BinOp(SymBinOp::MulHigh, left, right) = expr.kind()
            && self.has_non_wrapping_product(left, right)
            && !self.facts.contains(&SymBoolExpr::eq_word_const(cx, &expr, U256::ZERO))
        {
            return SymExpr::zero(cx);
        }
        if let Some((left, right, shift)) = wide_shift_quotient_operands(&expr) {
            let denominator = SymExpr::constant(cx, U256::ONE << shift);
            return SymExpr::ternop(
                cx,
                SymTernOp::MulDiv,
                left.clone(),
                right.clone(),
                denominator,
            );
        }
        if let SymExprKind::BinOp(SymBinOp::And, value, mask) = expr.kind()
            && let Some((operand, bits)) =
                mask.as_const().and_then(|mask| low_mask_bits_for_operand(value, mask))
            && (bits == 256
                || self.unsigned_bits(operand) <= bits
                // Bit widths ignore a divisor, so a share `x * w / k` with `w`'s bound at most
                // `k`'s minimum looks wider than `x`; its interval divides by `k`.
                || self.interval(operand).is_some_and(|range| range.max.bit_len() <= bits))
        {
            // `x & low_mask => x` and `(x << s) & (low_mask << s) => x << s` when the current
            // context proves `x` fits the mask (or `s + bits == 256`, covering every shifted bit).
            return value.clone();
        }
        if let SymExprKind::BinOp(SymBinOp::And, value, mask) = expr.kind()
            && mask.as_const() == Some(U256::ONE)
            && value.normalized_bool_word_condition(cx).is_some()
        {
            return value.clone();
        }
        if let SymExprKind::BinOp(SymBinOp::Or, left, right) = expr.kind()
            && ((left.as_const() == Some(U256::ONE)
                && right.normalized_bool_word_condition(cx).is_some())
                || (right.as_const() == Some(U256::ONE)
                    && left.normalized_bool_word_condition(cx).is_some()))
        {
            return SymExpr::one(cx);
        }
        if let Some((value, outer_factor)) = Self::constant_mul_operands(&expr)
            && let Some((value, inner_factor)) = Self::constant_mul_operands(value)
        {
            let factor = SymExpr::constant(cx, inner_factor.wrapping_mul(outer_factor));
            return SymExpr::binop(cx, SymBinOp::Mul, value.clone(), factor);
        }
        if let Some((value, factor)) =
            self.exact_ceil_div_factor(&expr).or_else(|| self.exact_scaled_div_factor(&expr))
        {
            let factor = SymExpr::constant(cx, factor);
            return SymExpr::binop(cx, SymBinOp::Mul, value.clone(), factor);
        }
        if let Some((denominator, other)) = Self::mul_div_operands(&expr)
            && self.interval(denominator).is_some_and(|interval| !interval.min.is_zero())
        {
            let other = match other {
                MulDivFactor::Expr(other) => other.clone(),
                MulDivFactor::Const(other) => SymExpr::constant(cx, other),
            };
            if self.mul_cannot_overflow_256(denominator, &other) {
                return other;
            }
        }
        expr
    }

    /// Decides the condition of a choice that is zero, or `nonzero`, if one of its arms is not:
    /// `ite(c, a, b) == 0 => !c && b == 0` for a nonzero `a`.
    fn exclude_arm(&self, cx: &mut SymCx, word: &SymExpr, nonzero: bool) -> Option<SymBoolExpr> {
        let SymExprKind::Ite(condition, then_value, else_value) = word.kind() else { return None };
        let [then_check, else_check] = [then_value, else_value].map(|value| {
            let check = SymBoolExpr::eq_word_const(cx, value, U256::ZERO);
            normalize_bool_for_solver(cx, check)
        });
        let (condition, check) = if self.condition_value(cx, &then_check) == Some(nonzero) {
            (condition.clone().not(cx), else_check)
        } else if self.condition_value(cx, &else_check) == Some(nonzero) {
            (condition.clone(), then_check)
        } else {
            return None;
        };
        let check = if nonzero { check.not(cx) } else { check };
        Some(SymBoolExpr::and(cx, vec![condition, check]))
    }

    /// Returns `condition` without the parts that the context decides, or `None` if there are none.
    /// The path can hold the zero check of a choice as one part for each arm, and other conditions
    /// can contain these parts again.
    fn reduce_condition(&self, cx: &mut SymCx, condition: &SymBoolExpr) -> Option<SymBoolExpr> {
        if let Some(value) = self.condition_value(cx, condition) {
            return Some(SymBoolExpr::constant(cx, value));
        }
        let (inner, negated) = match condition.kind() {
            SymBoolExprKind::Not(inner) => (inner, true),
            _ => (condition, false),
        };
        let SymBoolExprKind::And(parts) = inner.kind() else { return None };
        let mut changed = false;
        let parts = parts
            .iter()
            .map(|part| match self.condition_value(cx, part) {
                Some(value) => {
                    changed = true;
                    SymBoolExpr::constant(cx, value)
                }
                None => part.clone(),
            })
            .collect();
        if !changed {
            return None;
        }
        let reduced = SymBoolExpr::and(cx, parts);
        Some(if negated { reduced.not(cx) } else { reduced })
    }

    /// Returns the value of a condition that the context bounds, asserts or denies.
    fn condition_value(&self, cx: &mut SymCx, condition: &SymBoolExpr) -> Option<bool> {
        if let Some(value) = self.bounded_bool_value(condition) {
            return Some(value);
        }
        if self.facts.contains(condition) {
            return Some(true);
        }
        // The context asserts the canonical negation, such as `b <= ~a` for `~a < b`.
        let negated = condition.clone().not(cx);
        let negated = normalize_bool_node_for_solver(cx, negated);
        self.facts.contains(&negated).then_some(false)
    }

    fn bounded_bool_value(&self, expr: &SymBoolExpr) -> Option<bool> {
        self.bounded_bool_value_cached(expr, &mut HashMap::default())
    }

    /// Like [`Self::bounded_bool_value`]. `conjunctions` keeps the value of each conjunction, so
    /// one that several others share is decided once.
    fn bounded_bool_value_cached(
        &self,
        expr: &SymBoolExpr,
        conjunctions: &mut HashMap<SymBoolExpr, Option<bool>>,
    ) -> Option<bool> {
        match expr.kind() {
            SymBoolExprKind::Const(value) => Some(*value),
            SymBoolExprKind::Not(value) => {
                self.bounded_bool_value_cached(value, conjunctions).map(|value| !value)
            }
            SymBoolExprKind::Cmp(op, left, right) => {
                // Solmate's `mulDivDown` overflow guard `MAX / y < x` is false once `x * y`
                // cannot overflow, as `x * y <= MAX` implies `x <= MAX / y` for `y != 0`.
                if *op == SymCmpOp::Ult
                    && let Some((numerator, divisor)) = left.udiv_operands()
                    && numerator.as_const() == Some(U256::MAX)
                    && self.interval(divisor).is_some_and(|interval| !interval.min.is_zero())
                    && self.mul_cannot_overflow_256(right, divisor)
                {
                    return Some(false);
                }
                // Signed ranges decide comparisons of signed arithmetic, such as a position's
                // `size * (price - lastPrice)`, whose unsigned ranges straddle the sign bit.
                if matches!(op, SymCmpOp::Slt | SymCmpOp::Sgt)
                    && let Some(left) = self.signed_interval(left)
                    && let Some(right) = self.signed_interval(right)
                {
                    let (small, large) =
                        if *op == SymCmpOp::Slt { (left, right) } else { (right, left) };
                    if small.max < large.min {
                        return Some(true);
                    }
                    if small.min >= large.max {
                        return Some(false);
                    }
                }
                // Solc's checked signed `c * y` guard `sdiv(c * y, c) == y` holds without its
                // `c == 0` disjunct once the signed range of `c` excludes zero, as for Morpho's
                // `ADJUSTMENT_SPEED.wMulToZero(err)` with a constant left factor.
                if *op == SymCmpOp::Eq
                    && [(left, right), (right, left)].into_iter().any(|(quotient, expected)| {
                        self.exact_signed_quotient_divisor(quotient, expected).is_some_and(
                            |divisor| {
                                self.signed_interval(divisor).is_some_and(|interval| {
                                    interval.min > I256::ZERO || interval.max < I256::ZERO
                                })
                            },
                        )
                    })
                {
                    return Some(true);
                }
                let left = self.interval(left)?;
                let right = self.interval(right)?;
                if *op == SymCmpOp::Eq {
                    return if left.max < right.min || right.max < left.min {
                        Some(false)
                    } else if left.min == left.max && right.min == right.max {
                        Some(left.min == right.min)
                    } else {
                        None
                    };
                }
                if matches!(op, SymCmpOp::Slt | SymCmpOp::Sgt)
                    && (left.min.bit(255) != left.max.bit(255)
                        || right.min.bit(255) != right.max.bit(255))
                {
                    return None;
                }
                let (always, possible) =
                    if matches!(op, SymCmpOp::Ult | SymCmpOp::Ule | SymCmpOp::Slt) {
                        (op.eval(left.max, right.min), op.eval(left.min, right.max))
                    } else {
                        (op.eval(left.min, right.max), op.eval(left.max, right.min))
                    };
                if always {
                    Some(true)
                } else if !possible {
                    Some(false)
                } else {
                    None
                }
            }
            // Decides a conjunction such as unoptimized checked multiplication's
            // `x != 0 && x <= MAX / c`.
            SymBoolExprKind::And(terms) => ensure_sufficient_stack(|| {
                if let Some(value) = conjunctions.get(expr) {
                    return *value;
                }
                let mut value = Some(true);
                for term in terms.iter() {
                    match self.bounded_bool_value_cached(term, conjunctions) {
                        Some(false) => {
                            value = Some(false);
                            break;
                        }
                        Some(true) => {}
                        None => value = None,
                    }
                }
                conjunctions.insert(expr.clone(), value);
                value
            }),
        }
    }

    /// Simplifies signed addition and subtraction guards, also negated ones, once the operand
    /// ranges rule out overflow or establish their signs.
    fn normalize_signed_add_comparison(
        &self,
        cx: &mut SymCx,
        expr: &SymBoolExpr,
    ) -> Option<SymBoolExpr> {
        if let SymBoolExprKind::Not(guard) = expr.kind() {
            return self.normalize_signed_add_comparison(cx, guard).map(|guard| guard.not(cx));
        }
        let SymBoolExprKind::Cmp(op, left, right) = expr.kind() else { return None };
        let (sum, base) = match op {
            SymCmpOp::Slt => (left, right),
            SymCmpOp::Sgt => (right, left),
            _ => return None,
        };
        // `a <s a - d` is `d <s 0`, and `a - d <s a` is `0 <s d`, when the difference cannot
        // overflow, as in the overflow guard of a checked `int256` subtraction.
        if let SymExprKind::BinOp(SymBinOp::Sub, minuend, decrement) = base.kind()
            && minuend == sum
            && self.signed_difference_fits(minuend, decrement)
        {
            let zero = SymExpr::zero(cx);
            return Some(self.signed_comparison(cx, decrement.clone(), zero));
        }
        if let SymExprKind::BinOp(SymBinOp::Sub, minuend, decrement) = sum.kind()
            && minuend == base
            && self.signed_difference_fits(minuend, decrement)
        {
            let zero = SymExpr::zero(cx);
            return Some(self.signed_comparison(cx, zero, decrement.clone()));
        }
        // `base <s base + inc` is `0 <s inc` when the sum cannot overflow.
        if let Some(increment) = base.other_operand(SymBinOp::Add, sum)
            && self.signed_sum_fits(sum, increment)
        {
            let zero = SymExpr::zero(cx);
            return Some(self.signed_comparison(cx, zero, increment.clone()));
        }
        if let Some(increment) = sum.other_operand(SymBinOp::Add, base) {
            let base_range = self.interval(base);
            let increment_range = self.interval(increment);
            if let Some((base_range, increment_range)) = base_range.zip(increment_range) {
                // Opposite-sign addition cannot overflow: adding a nonnegative value cannot make
                // a negative summand smaller, and adding a negative value makes a nonnegative one
                // smaller.
                if base_range.min > SIGNED_MAX && increment_range.max <= SIGNED_MAX {
                    return Some(SymBoolExpr::constant(cx, false));
                }
                if base_range.max <= SIGNED_MAX && increment_range.min > SIGNED_MAX {
                    return Some(SymBoolExpr::constant(cx, true));
                }
            }
            // `base + inc <s base` is `inc <s 0` when the sum cannot overflow, as for a margin
            // plus a position's profit and loss.
            if self.signed_sum_fits(base, increment) {
                let zero = SymExpr::zero(cx);
                return Some(self.signed_comparison(cx, increment.clone(), zero));
            }
            // Without unsigned ranges nothing below applies either.
            base_range?;
            increment_range?;
        } else if base.as_const() != Some(U256::ZERO) {
            return None;
        }
        if base.as_const() == Some(U256::ZERO)
            && let SymExprKind::BinOp(SymBinOp::Add, left, right) = sum.kind()
        {
            for (positive, negative) in [(left, right), (right, left)] {
                if let SymExprKind::BinOp(SymBinOp::Sub, zero, amount) = negative.kind()
                    && zero.as_const() == Some(U256::ZERO)
                    && self.interval(positive).is_some_and(|range| range.max <= SIGNED_MAX)
                    && self.interval(amount).is_some_and(|range| range.max <= SIGNED_MAX)
                {
                    // For a,b in [0, int256::MAX], signed(a + (-b)) < 0 iff a < b.
                    return Some(SymBoolExpr::cmp_word_expr(
                        cx,
                        SymCmpOp::Ult,
                        positive,
                        amount.clone(),
                    ));
                }
            }
        }
        // Likewise `a - b <s 0` iff `a < b` for a,b in [0, int256::MAX], as for the sign of a
        // reward `accumulated - rewardDebt` of non-negative products.
        if base.as_const() == Some(U256::ZERO)
            && let SymExprKind::BinOp(SymBinOp::Sub, minuend, subtrahend) = sum.kind()
            && self.interval(minuend).is_some_and(|range| range.max <= SIGNED_MAX)
            && self.interval(subtrahend).is_some_and(|range| range.max <= SIGNED_MAX)
        {
            return Some(SymBoolExpr::cmp(cx, SymCmpOp::Ult, minuend.clone(), subtrahend.clone()));
        }
        // Use the sum's canonical operand order for both the overflow guard and a subsequent
        // signed-to-unsigned cast. Their conditions must normalize to the same predicate.
        let SymExprKind::BinOp(SymBinOp::Add, increment, base) = sum.kind() else {
            return None;
        };
        if self.interval(base)?.max > SIGNED_MAX || self.interval(increment)?.max > SIGNED_MAX {
            return None;
        }
        // With nonnegative summands their unsigned sum cannot wrap. It is signed-less than a
        // summand exactly when it crosses the signed maximum; equality (zero increment) is safe.
        let limit = SymExpr::constant(cx, SIGNED_MAX);
        let remaining = SymExpr::binop(cx, SymBinOp::Sub, limit, base.clone());
        Some(SymBoolExpr::cmp(cx, SymCmpOp::Ult, remaining, increment.clone()))
    }

    /// Returns whether the signed sum `a + b` cannot overflow.
    fn signed_sum_fits(&self, a: &SymExpr, b: &SymExpr) -> bool {
        self.signed_interval(a).zip(self.signed_interval(b)).is_some_and(|(a, b)| {
            a.min.checked_add(b.min).is_some() && a.max.checked_add(b.max).is_some()
        })
    }

    /// Returns whether `a - b` cannot overflow, by the signed ranges of its operands.
    fn signed_difference_fits(&self, a: &SymExpr, b: &SymExpr) -> bool {
        self.signed_interval(a).zip(self.signed_interval(b)).is_some_and(|(a, b)| {
            a.min.checked_sub(b.max).is_some() && a.max.checked_sub(b.min).is_some()
        })
    }

    /// Builds `left <s right`, decided when the signed ranges already order it.
    fn signed_comparison(&self, cx: &mut SymCx, left: SymExpr, right: SymExpr) -> SymBoolExpr {
        let comparison = SymBoolExpr::cmp(cx, SymCmpOp::Slt, left, right);
        match self.bounded_bool_value(&comparison) {
            Some(value) => SymBoolExpr::constant(cx, value),
            None => comparison,
        }
    }

    fn exact_ceil_div_factor<'a>(&self, expr: &'a SymExpr) -> Option<(&'a SymExpr, U256)> {
        let (product, denominator) = Self::ceil_div_product(expr)?;
        let (value, multiplier) = Self::constant_mul_operands(product)?;
        self.max_scaled_product(value, multiplier)?.checked_add(denominator)?;
        let factor = multiplier.checked_div(denominator)?;
        (multiplier % denominator).is_zero().then_some((value, factor))
    }

    /// Recognizes `(product + scale - 1) / scale` without assuming the arithmetic cannot wrap.
    fn ceil_div_product(expr: &SymExpr) -> Option<(&SymExpr, U256)> {
        let (numerator, denominator) = expr.udiv_operands()?;
        let scale = denominator.as_const().filter(|value| !value.is_zero())?;
        if let SymExprKind::BinOp(SymBinOp::Sub, sum, one) = numerator.kind()
            && one.as_const() == Some(U256::ONE)
            && let SymExprKind::BinOp(SymBinOp::Add, product, rounding) = sum.kind()
            && rounding.as_const() == Some(scale)
            && matches!(product.kind(), SymExprKind::BinOp(SymBinOp::Mul, _, _))
        {
            Some((product, scale))
        } else {
            None
        }
    }

    /// Rewrites `(x * m + c) / d` to `x * (m / d)` when `d` divides `m`, `c < d`, and the sum
    /// cannot wrap: `x * m + c` is then `d * (x * m / d) + c` over the integers. The offset is zero
    /// for `x * m / d`, and below one unit for half-up rounding such as Aave's `rayMul(a, RAY)`.
    fn exact_scaled_div_factor<'a>(&self, expr: &'a SymExpr) -> Option<(&'a SymExpr, U256)> {
        let (numerator, denominator) = expr.udiv_operands()?;
        let denominator = denominator.as_const().filter(|value| !value.is_zero())?;
        let ((value, multiplier), offset) = Self::scaled_offset_operands(numerator)?;
        if !(multiplier % denominator).is_zero()
            || offset >= denominator
            || self.max_scaled_product(value, multiplier)?.checked_add(offset).is_none()
        {
            return None;
        }
        Some((value, multiplier / denominator))
    }

    /// Returns the factors of `x * m` and the constant `c` of `x * m + c`, or zero for `x * m`.
    fn scaled_offset_operands(expr: &SymExpr) -> Option<((&SymExpr, U256), U256)> {
        if let SymExprKind::BinOp(SymBinOp::Add, left, right) = expr.kind() {
            let (product, offset) = const_side_bound(left, right)?;
            return Some((Self::constant_mul_operands(product)?, offset));
        }
        Some((Self::constant_mul_operands(expr)?, U256::ZERO))
    }

    fn max_scaled_product(&self, value: &SymExpr, multiplier: U256) -> Option<U256> {
        self.interval(value)?.max.checked_mul(multiplier)
    }

    fn constant_mul_operands(expr: &SymExpr) -> Option<(&SymExpr, U256)> {
        let SymExprKind::BinOp(SymBinOp::Mul, left, right) = expr.kind() else {
            return None;
        };
        const_side_bound(left, right)
    }

    fn is_exact_value_constraint(&self, constraint: &SymBoolExpr) -> bool {
        let SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right) = constraint.kind() else {
            return false;
        };
        const_side_bound(left, right)
            .is_some_and(|(expr, value)| self.exact_values.get(expr).copied() == Some(value))
    }

    fn masked_word_eq_self(&self, left: &SymExpr, right: &SymExpr) -> bool {
        self.masked_word_side_eq_self(left, right) || self.masked_word_side_eq_self(right, left)
    }

    fn masked_word_side_eq_self(&self, masked: &SymExpr, value: &SymExpr) -> bool {
        Self::masked_word_side_eq_self_shape(masked, value)
            .is_some_and(|bits| self.unsigned_bits(value) <= bits)
    }

    fn masked_word_side_eq_self_shape(masked: &SymExpr, value: &SymExpr) -> Option<usize> {
        let SymExprKind::BinOp(SymBinOp::And, left, right) = masked.kind() else {
            return None;
        };
        let (source, mask) = const_side_bound(left, right)?;
        let bits = mask_low_bits(mask)?;
        (source == value).then_some(bits)
    }

    fn record_upper_bound_constraint(&mut self, constraint: &SymBoolExpr) {
        if let Some((expr, bound)) = self.upper_bound_constraint(constraint) {
            self.record_upper_bound(expr.clone(), bound);
        }
    }

    fn record_upper_bound(&mut self, expr: SymExpr, bound: U256) -> bool {
        tighten_bound(&mut self.upper_bounds, expr, bound, U256::lt)
    }

    fn record_lower_bound_constraint(&mut self, constraint: &SymBoolExpr) {
        if let Some((expr, bound)) = self.lower_bound_constraint(constraint) {
            self.record_lower_bound(expr.clone(), bound);
        }
    }

    fn record_unsigned_lower_bound_constraint(
        &mut self,
        constraint: &SymBoolExpr,
        promote_to_interval: bool,
    ) {
        if let Some((expr, bound)) = self.unsigned_lower_bound_constraint(constraint) {
            let entry = self.unsigned_lower_bounds.entry(expr.clone()).or_default();
            *entry = (*entry).max(bound);
            // Batch normalization keeps theorem bounds separate from general intervals.
            // A rewrite supported only by other retained conjuncts may also use these bounds
            // for interval deductions.
            if promote_to_interval {
                self.record_lower_bound(expr.clone(), bound);
            }
        }
    }

    fn unsigned_lower_bound_constraint<'a>(
        &self,
        constraint: &'a SymBoolExpr,
    ) -> Option<(&'a SymExpr, U256)> {
        // `x >= c`, or `x >= c + 1` for the strict form.
        let at_least = |expr, bound: Option<U256>| bound.map(|bound| (expr, bound));
        let above = |expr, bound: Option<U256>| bound?.checked_add(U256::ONE).map(|b| (expr, b));
        match constraint.kind() {
            SymBoolExprKind::Cmp(op, left, right) => match *op {
                SymCmpOp::Eq => const_side_bound(left, right),
                SymCmpOp::Ult => above(right, left.as_const()),
                SymCmpOp::Ule => at_least(right, left.as_const()),
                SymCmpOp::Ugt => above(left, right.as_const()),
                SymCmpOp::Uge => at_least(left, right.as_const()),
                SymCmpOp::Slt | SymCmpOp::Sgt => None,
            },
            SymBoolExprKind::Not(value) => match value.kind() {
                SymBoolExprKind::Cmp(op, left, right) => match *op {
                    SymCmpOp::Ult => at_least(left, right.as_const()),
                    SymCmpOp::Ule => above(left, right.as_const()),
                    SymCmpOp::Ugt => at_least(right, left.as_const()),
                    SymCmpOp::Uge => above(right, left.as_const()),
                    _ => None,
                },
                _ => None,
            },
            _ => None,
        }
    }

    fn record_lower_bound(&mut self, expr: SymExpr, bound: U256) -> bool {
        tighten_bound(&mut self.lower_bounds, expr, bound, U256::gt)
    }

    fn propagate_order_bounds(&mut self, constraint: &SymBoolExpr) -> bool {
        match constraint.kind() {
            SymBoolExprKind::Cmp(op, left, right) => match op {
                SymCmpOp::Ult | SymCmpOp::Ule => self.propagate_less_or_equal_bounds(left, right),
                SymCmpOp::Ugt | SymCmpOp::Uge => self.propagate_less_or_equal_bounds(right, left),
                SymCmpOp::Eq => {
                    let changed = self.propagate_less_or_equal_bounds(left, right);
                    self.propagate_less_or_equal_bounds(right, left) || changed
                }
                // `x <s C` bounds a non-negative `x` by `C - 1`.
                SymCmpOp::Slt => right
                    .as_const()
                    .filter(|bound| !bound.is_zero() && *bound <= SIGNED_MAX)
                    .is_some_and(|bound| {
                        self.propagate_signed_upper_bound(left, bound - U256::ONE)
                    }),
                SymCmpOp::Sgt => false,
            },
            SymBoolExprKind::Not(value) => match value.kind() {
                SymBoolExprKind::Cmp(op, left, right) => match op {
                    SymCmpOp::Ult | SymCmpOp::Ule => {
                        self.propagate_less_or_equal_bounds(right, left)
                    }
                    SymCmpOp::Ugt | SymCmpOp::Uge => {
                        self.propagate_less_or_equal_bounds(left, right)
                    }
                    // `!(C <s x)` bounds a non-negative `x` by `C`.
                    SymCmpOp::Slt => left
                        .as_const()
                        .is_some_and(|bound| self.propagate_signed_upper_bound(right, bound)),
                    SymCmpOp::Eq | SymCmpOp::Sgt => false,
                },
                _ => false,
            },
            SymBoolExprKind::Const(_) | SymBoolExprKind::And(_) => false,
        }
    }

    /// Records the signed upper bound `expr <=s bound` as an unsigned one once `expr` is known to
    /// be non-negative. A non-negative signed word equals its unsigned value, while a signed upper
    /// bound alone admits negative words, which are huge unsigned values.
    fn propagate_signed_upper_bound(&mut self, expr: &SymExpr, bound: U256) -> bool {
        bound <= SIGNED_MAX
            && self.upper_bounds.get(expr).is_some_and(|upper| *upper <= SIGNED_MAX)
            && self.record_upper_bound(expr.clone(), bound)
    }

    /// Propagates interval bounds through the known unsigned relation `left <= right`.
    fn propagate_less_or_equal_bounds(&mut self, left: &SymExpr, right: &SymExpr) -> bool {
        let upper = self.upper_bounds.get(right).copied();
        let lower = self.lower_bounds.get(left).copied();
        let upper_changed = upper.is_some_and(|bound| self.record_upper_bound(left.clone(), bound));
        let lower_changed =
            lower.is_some_and(|bound| self.record_lower_bound(right.clone(), bound));
        upper_changed || lower_changed
    }

    fn upper_bound_constraint<'a>(
        &self,
        constraint: &'a SymBoolExpr,
    ) -> Option<(&'a SymExpr, U256)> {
        if let Some((expr, _)) = signed_non_negative_lower_bound(constraint) {
            return Some((expr, SIGNED_MAX));
        }
        // `x <= c`, or `x <= c - 1` for the strict form.
        let at_most = |expr, bound: Option<U256>| bound.map(|bound| (expr, bound));
        let below = |expr, bound: Option<U256>| {
            bound.filter(|bound| !bound.is_zero()).map(|bound| (expr, bound - U256::ONE))
        };
        match constraint.kind() {
            SymBoolExprKind::Cmp(op, left, right) => match *op {
                SymCmpOp::Eq => const_side_bound(left, right),
                SymCmpOp::Ult => below(left, right.as_const()),
                SymCmpOp::Ule => at_most(left, right.as_const()),
                SymCmpOp::Ugt => below(right, left.as_const()),
                SymCmpOp::Uge => at_most(right, left.as_const()),
                SymCmpOp::Slt | SymCmpOp::Sgt => None,
            },
            SymBoolExprKind::Not(value) => match value.kind() {
                SymBoolExprKind::Cmp(op, left, right) => match *op {
                    SymCmpOp::Ugt => at_most(left, right.as_const()),
                    SymCmpOp::Uge => below(left, right.as_const()),
                    SymCmpOp::Ult => at_most(right, left.as_const()),
                    SymCmpOp::Ule => below(right, left.as_const()),
                    // `x != MAX => x <= MAX - 1`; normalized equalities put the constant on the
                    // RHS.
                    SymCmpOp::Eq => {
                        (right.as_const() == Some(U256::MAX)).then(|| (left, U256::MAX - U256::ONE))
                    }
                    SymCmpOp::Slt | SymCmpOp::Sgt => None,
                },
                _ => None,
            },
            SymBoolExprKind::Const(_) | SymBoolExprKind::And(_) => None,
        }
    }

    fn lower_bound_constraint<'a>(
        &self,
        constraint: &'a SymBoolExpr,
    ) -> Option<(&'a SymExpr, U256)> {
        if let Some(bound) = signed_non_negative_lower_bound(constraint) {
            return Some(bound);
        }
        match constraint.kind() {
            SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right) => const_side_bound(left, right),
            SymBoolExprKind::Not(value) => match value.kind() {
                SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right) => [(left, right), (right, left)]
                    .into_iter()
                    .find(|(_, zero)| zero.as_const() == Some(U256::ZERO))
                    .map(|(expr, _)| (expr, U256::ONE)),
                _ => None,
            },
            _ => None,
        }
    }

    fn unsigned_bool_always_true(&self, expr: &SymBoolExpr) -> bool {
        let SymBoolExprKind::Cmp(op, left, right) = expr.kind() else { return false };
        if *op == SymCmpOp::Eq
            && (self.mul_div_identity(left, right) || self.mul_div_identity(right, left))
        {
            return true;
        }
        let Some((left, right)) = self.interval(left).zip(self.interval(right)) else {
            return false;
        };
        match op {
            SymCmpOp::Ult => left.max < right.min,
            SymCmpOp::Ule => left.max <= right.min,
            SymCmpOp::Ugt => left.min > right.max,
            SymCmpOp::Uge => left.min >= right.max,
            SymCmpOp::Eq | SymCmpOp::Slt | SymCmpOp::Sgt => false,
        }
    }

    fn mul_div_identity(&self, quotient: &SymExpr, expected: &SymExpr) -> bool {
        let Some((denominator, other)) = Self::mul_div_identity_operands(quotient, expected) else {
            return false;
        };

        self.interval(denominator).is_some_and(|interval| !interval.min.is_zero())
            && self.mul_cannot_overflow_256(denominator, other)
    }

    fn mul_div_identity_operands<'a>(
        quotient: &'a SymExpr,
        expected: &'a SymExpr,
    ) -> Option<(&'a SymExpr, &'a SymExpr)> {
        let (denominator, other) = Self::mul_div_operands(quotient)?;
        other.matches(expected).then_some((denominator, expected))
    }

    /// Returns the denominator `x` and the other factor of `(x * f) / x`.
    pub(super) fn mul_div_operands(quotient: &SymExpr) -> Option<(&SymExpr, MulDivFactor<'_>)> {
        let (numerator, denominator) = quotient.udiv_operands()?;
        match numerator.kind() {
            SymExprKind::BinOp(SymBinOp::Mul, ..) => {
                let other = numerator.other_operand(SymBinOp::Mul, denominator)?;
                Some((denominator, MulDivFactor::Expr(other)))
            }
            // Construction rewrites `x * 2**n` to `x << n`, as in solc's checked `x * 2` guard.
            SymExprKind::BinOp(SymBinOp::Shl, left, shift) if left == denominator => {
                let shift = shift.as_const().filter(|shift| *shift < U256::from(256))?;
                Some((denominator, MulDivFactor::Const(U256::ONE << shift.to::<usize>())))
            }
            _ => None,
        }
    }

    fn udiv_comparison_operands<'a>(
        op: SymCmpOp,
        left: &'a SymExpr,
        right: &'a SymExpr,
    ) -> Option<(&'a SymExpr, &'a SymExpr, &'a SymExpr, bool)> {
        if !matches!(op, SymCmpOp::Ult | SymCmpOp::Ule) {
            return None;
        }
        // A symbolic divisor is matched only in `n / d < k` and its negation, the shape a round
        // trip such as `ceil(x / d) * d / m < k` leaves; the rewrite then also needs `d != 0`.
        if let Some((numerator, denominator)) = left.udiv_operands()
            && denominator.as_const().map_or(op == SymCmpOp::Ult, |value| !value.is_zero())
            && !right.contains_udiv()
        {
            return Some((numerator, denominator, right, true));
        }
        if let Some((numerator, denominator)) = right.udiv_operands()
            && denominator.as_const().is_some_and(|value| !value.is_zero())
            && !left.contains_udiv()
        {
            return Some((numerator, denominator, left, false));
        }
        None
    }

    /// Returns the comparison without its division, and whether the caller must also keep the
    /// original.
    fn normalize_udiv_comparison(
        &self,
        cx: &mut SymCx,
        op: SymCmpOp,
        left: &SymExpr,
        right: &SymExpr,
    ) -> Option<(SymBoolExpr, bool)> {
        let (numerator, denominator, threshold, quotient_on_left) =
            Self::udiv_comparison_operands(op, left, right)?;
        // Folding gives `n / 0 == 0` but SMT gives all ones, and `n / d < k` agrees with
        // `n < k * d` under both only when `d != 0`, so the context must prove a symbolic divisor
        // nonzero. Its quotient may also take part in order reasoning with other conjuncts, so the
        // caller keeps the original too.
        let keep = denominator.as_const().is_none();
        if keep && !self.interval(denominator).is_some_and(|range| !range.min.is_zero()) {
            return None;
        }
        let increment_threshold =
            matches!((op, quotient_on_left), (SymCmpOp::Ule, true) | (SymCmpOp::Ult, false));
        let threshold = if increment_threshold {
            // Prove the successor cannot wrap before constructing the word addition.
            self.interval(threshold)?.max.checked_add(U256::ONE)?;
            let one = SymExpr::one(cx);
            SymExpr::binop(cx, SymBinOp::Add, threshold.clone(), one)
        } else {
            threshold.clone()
        };
        if !self.mul_cannot_overflow_256(&threshold, denominator) {
            return None;
        }

        let scaled_threshold = SymExpr::binop(cx, SymBinOp::Mul, threshold, denominator.clone());
        let normalized = if quotient_on_left {
            // `n / d < k => n < k * d`; `n / d <= k => n < (k + 1) * d`.
            SymBoolExpr::cmp_word_expr(cx, SymCmpOp::Ult, numerator, scaled_threshold)
        } else {
            // `k <= n / d => k * d <= n`; `k < n / d => (k + 1) * d <= n`.
            SymBoolExpr::cmp(cx, SymCmpOp::Ule, scaled_threshold, numerator.clone())
        };
        Some((normalized, keep))
    }

    /// Returns the inclusive unsigned range the context proves for `expr`.
    pub(super) fn word_range(&self, expr: &SymExpr) -> Option<(U256, U256)> {
        self.interval(expr).map(|interval| (interval.min, interval.max))
    }

    /// Returns the words that another conjunct asserts `small` is at most, including strict `<`.
    fn asserted_upper_bounds(&self, small: &SymExpr) -> &[SymExpr] {
        self.order_facts.get(small).map_or(&[], Vec::as_slice)
    }

    /// Returns whether a conjunct of the context itself states `small <= large` or `small <
    /// large`. Unlike [`Self::asserted_upper_bounds`], this ignores the closure over order chains,
    /// which a comparison being rewritten may take part in.
    fn literally_asserts_at_most(&self, small: &SymExpr, large: &SymExpr) -> bool {
        self.facts
            .iter()
            .filter_map(literal_order)
            .any(|(left, right, _)| left == small && right == large)
    }

    /// Orders the subtrahend and the other operand of `a - b < c`, `c < a - b`, and their `<=`
    /// forms, once other conjuncts state `b <= a` and `c <= a`. Neither subtraction wraps then,
    /// so `a - b < c` and `a - c < b` both state `a < b + c` over the integers, and `c < a - b`
    /// and `b < a - c` both state `b + c < a`. A comparison and the negation of its mirrored form
    /// then become syntactic opposites instead of a bit-vector problem for the solver.
    fn order_guarded_difference_comparison(
        &self,
        cx: &mut SymCx,
        expr: &SymBoolExpr,
    ) -> Option<SymBoolExpr> {
        let SymBoolExprKind::Cmp(op @ (SymCmpOp::Ult | SymCmpOp::Ule), left, right) = expr.kind()
        else {
            return None;
        };
        let (difference, other, difference_on_left) = match (left.kind(), right.kind()) {
            (SymExprKind::BinOp(SymBinOp::Sub, _, _), _) => (left, right, true),
            (_, SymExprKind::BinOp(SymBinOp::Sub, _, _)) => (right, left, false),
            _ => return None,
        };
        let SymExprKind::BinOp(SymBinOp::Sub, minuend, subtrahend) = difference.kind() else {
            return None;
        };
        let (first, _) = SymExpr::ordered_commutative_operands(subtrahend.clone(), other.clone());
        if first == *subtrahend
            || !self.literally_asserts_at_most(subtrahend, minuend)
            || !self.literally_asserts_at_most(other, minuend)
        {
            return None;
        }
        let difference = SymExpr::binop(cx, SymBinOp::Sub, minuend.clone(), other.clone());
        let other = subtrahend.clone();
        let ordered = if difference_on_left {
            SymBoolExpr::cmp(cx, *op, difference, other)
        } else {
            SymBoolExpr::cmp(cx, *op, other, difference)
        };
        // Only rewrite towards a conjunct that states the ordered form or its negation: the
        // solver can find either form of the comparison much harder than the other.
        let negated = ordered.clone().not(cx);
        (self.facts.contains(&ordered) || self.facts.contains(&negated)).then_some(ordered)
    }

    fn interval(&self, expr: &SymExpr) -> Option<WordInterval> {
        if !self.sealed {
            return self.interval_cached(expr, &mut IntervalWalk::new());
        }
        if let Some(interval) = self.intervals.borrow().get(expr) {
            return *interval;
        }
        let interval = self.interval_cached(expr, &mut IntervalWalk::new());
        self.intervals.borrow_mut().insert(expr.clone(), interval);
        interval
    }

    fn interval_cached(&self, expr: &SymExpr, walk: &mut IntervalWalk) -> Option<WordInterval> {
        if let Some(interval) = walk.get(expr) {
            return interval;
        }

        let lower = self.lower_bounds.get(expr).copied();
        let upper = self.upper_bounds.get(expr).copied();
        let explicit_bounds = || {
            if lower.is_none() && upper.is_none() {
                return None;
            }
            WordInterval::new(lower.unwrap_or(U256::ZERO), upper.unwrap_or(U256::MAX))
        };
        if !walk.consume_one() {
            let interval = explicit_bounds();
            walk.insert(expr.clone(), interval);
            return interval;
        }

        let known_bytes = || {
            let max = expr.known_max();
            (max != U256::MAX).then_some(WordInterval { min: U256::ZERO, max })
        };
        let interval =
            self.structural_interval(expr, walk).or_else(known_bytes).or_else(explicit_bounds);
        let interval = interval.and_then(|interval| interval.with_bounds(lower, upper));
        walk.insert(expr.clone(), interval);
        interval
    }

    fn structural_interval(&self, expr: &SymExpr, walk: &mut IntervalWalk) -> Option<WordInterval> {
        match expr.kind() {
            SymExprKind::Const(value) => Some(WordInterval::exact(*value)),
            SymExprKind::ArraySelect { is_byte: true, .. } => {
                Some(WordInterval { min: U256::ZERO, max: U256::from(0xff) })
            }
            // `~x == MAX - x`, which reverses unsigned order.
            SymExprKind::Not(value) => {
                let value = self.interval_cached(value, walk)?;
                Some(WordInterval { min: !value.max, max: !value.min })
            }
            SymExprKind::BinOp(SymBinOp::And, value, mask) => {
                let mask = mask.as_const()?;
                // `x & mask <= min(x, mask)`.
                let max =
                    self.interval_cached(value, walk).map_or(mask, |value| value.max.min(mask));
                Some(WordInterval { min: U256::ZERO, max })
            }
            SymExprKind::BinOp(SymBinOp::Or, left, right) => walk.with_or_budget(|walk| {
                let left = self.interval_cached(left, walk)?;
                let right = self.interval_cached(right, walk)?;
                let max_bits = left.max.bit_len().max(right.max.bit_len());
                let max = left.max.saturating_add(right.max).min(mask_bits(U256::MAX, max_bits));
                Some(WordInterval { min: left.min.max(right.min), max })
            }),
            SymExprKind::BinOp(SymBinOp::Add, a, b) => {
                let left = self.interval_cached(a, walk)?;
                let right = self.interval_cached(b, walk)?;
                // A checked addition's `b <= ~a` guard rules out wrapping even when the operand
                // ranges allow it, so the sum stays at least the sum of the minimums.
                let max = match left.max.checked_add(right.max) {
                    Some(max) => max,
                    None if self.sum_cannot_wrap(a, b, walk) => U256::MAX,
                    None => return None,
                };
                Some(WordInterval { min: left.min.checked_add(right.min)?, max })
            }
            SymExprKind::BinOp(SymBinOp::Sub, minuend, subtrahend) => {
                let relation = self.rounding_error_interval(minuend, subtrahend, walk);
                let left = self.interval_cached(minuend, walk);
                let right = self.interval_cached(subtrahend, walk);
                if let Some(relation) = relation {
                    // The relation proves that the subtraction does not wrap, so the operand
                    // ranges still bound the difference.
                    let Some((left, right)) = left.zip(right) else { return Some(relation) };
                    return relation.with_bounds(
                        Some(left.min.saturating_sub(right.max)),
                        Some(left.max.saturating_sub(right.min)),
                    );
                }
                // `(c + y) - r = y + (c - r)` lies between `y` and `c + y` once `r <= c` and
                // `c + y` cannot wrap.
                // When both addends qualify, the larger minimum bounds the difference.
                let addend_min = self
                    .addends_within_difference(minuend, subtrahend, walk)
                    .into_iter()
                    .flatten()
                    .map(|addend| {
                        self.interval_cached(addend, walk).map_or(U256::ZERO, |addend| addend.min)
                    })
                    .max();
                // An asserted order bounds a difference of unbounded words too, such as the span
                // `end - start` of two `uint256` timestamps.
                let ordered = self.asserted_upper_bounds(subtrahend).contains(minuend);
                let (left, right) = if ordered {
                    let full = WordInterval { min: U256::ZERO, max: U256::MAX };
                    (left.unwrap_or(full), right.unwrap_or(full))
                } else {
                    let Some((left, right)) = left.zip(right) else {
                        return WordInterval::new(
                            addend_min?,
                            left.map_or(U256::MAX, |left| left.max),
                        );
                    };
                    (left, right)
                };
                if left.max < right.min {
                    // Every subtraction wraps exactly once, so the unsigned image is contiguous.
                    return Some(WordInterval {
                        min: left.min.wrapping_sub(right.max),
                        max: left.max.wrapping_sub(right.min),
                    });
                }
                let interval = if left.min < right.max {
                    // An asserted `subtrahend <= minuend` rules out wrapping, and a strict
                    // `subtrahend < minuend` also rules out a zero difference.
                    if !ordered && addend_min.is_none() {
                        return None;
                    }
                    let strict = ordered
                        && self.strict_order_facts.contains(&(subtrahend.clone(), minuend.clone()));
                    WordInterval::new(U256::from(strict), left.max - right.min)?
                } else {
                    WordInterval { min: left.min - right.max, max: left.max - right.min }
                };
                interval.with_bounds(addend_min, None)
            }
            SymExprKind::BinOp(SymBinOp::Mul, left, right) => {
                // `(n / t) * t <= n`, and the product is zero when `t == 0`.
                let cap = rounded_down_dividend(expr)
                    .and_then(|dividend| self.interval_cached(dividend, walk))
                    .map(|dividend| dividend.max);
                let guarded = self.has_non_wrapping_product(left, right);
                let product = self
                    .interval_cached(left, walk)
                    .zip(self.interval_cached(right, walk))
                    .and_then(|(left, right)| {
                        Some(WordInterval {
                            min: left.min.checked_mul(right.min)?,
                            // A retained overflow guard correlates the factors. Their independent
                            // maxima can overflow even though every feasible product fits.
                            max: left
                                .max
                                .checked_mul(right.max)
                                .or_else(|| guarded.then_some(U256::MAX))?,
                        })
                    });
                let Some(cap) = cap else { return product };
                product.map_or(Some(WordInterval { min: U256::ZERO, max: cap }), |product| {
                    product.with_bounds(None, Some(cap))
                })
            }
            SymExprKind::BinOp(SymBinOp::UDiv, numerator_expr, denominator_expr) => {
                // Even an otherwise unbounded numerator is a uint256 word. Division by a
                // positive denominator bounds the quotient regardless of numerator wrapping.
                let numerator = self
                    .interval_cached(numerator_expr, walk)
                    .unwrap_or(WordInterval { min: U256::ZERO, max: U256::MAX });
                let denominator = self.interval_cached(denominator_expr, walk)?;
                if denominator.min.is_zero() {
                    return None;
                }
                let mut max = numerator.max / denominator.min;
                // A pro-rata share `x * y / d` with `y <= d` is at most `x`, and a wrapped product
                // only shrinks the dividend. This needs the positive `d` checked above: a bare
                // `UDiv` is emitted as `bvudiv`, all ones on zero, so `y = d = 0` would break it.
                if let SymExprKind::BinOp(SymBinOp::Mul, left, right) = numerator_expr.kind()
                    && let Some(scaled) =
                        [(left, right), (right, left)].into_iter().find_map(|(scaled, factor)| {
                            self.asserts_less_or_equal(factor, denominator_expr).then_some(scaled)
                        })
                    && let Some(scaled) = self.interval_cached(scaled, walk)
                {
                    max = max.min(scaled.max);
                }
                WordInterval::new(numerator.min / denominator.max, max)
            }
            // `a % d <= a`, and `a % d < d` for a positive `d`.
            SymExprKind::BinOp(SymBinOp::URem, dividend, divisor) => {
                // `(x * d) % d == 0` when the product cannot wrap, as in Aave's `wadToRay` then
                // `rayToWad`; a zero `d` makes the product zero.
                if let SymExprKind::BinOp(SymBinOp::Mul, left, right) = dividend.kind()
                    && (left == divisor || right == divisor)
                    && self.mul_cannot_overflow_256_cached(left, right, walk)
                {
                    return Some(WordInterval::exact(U256::ZERO));
                }
                let dividend = self.interval_cached(dividend, walk);
                let divisor =
                    self.interval_cached(divisor, walk).filter(|divisor| !divisor.min.is_zero());
                let max = match (dividend, divisor) {
                    (Some(dividend), Some(divisor)) => dividend.max.min(divisor.max - U256::ONE),
                    (Some(dividend), None) => dividend.max,
                    (None, Some(divisor)) => divisor.max - U256::ONE,
                    (None, None) => return None,
                };
                Some(WordInterval { min: U256::ZERO, max })
            }
            SymExprKind::BinOp(SymBinOp::Shr, value, shift) => {
                let shift = shift.as_const()?;
                if shift >= U256::from(256) {
                    return Some(WordInterval::exact(U256::ZERO));
                }
                // Even an otherwise unbounded word is a uint256.
                let value = self
                    .interval_cached(value, walk)
                    .unwrap_or(WordInterval { min: U256::ZERO, max: U256::MAX });
                let shift = shift.to::<usize>();
                Some(WordInterval { min: value.min >> shift, max: value.max >> shift })
            }
            // `x << s` is `x * 2**s`, as `SymExpr::binop` writes a power-of-two product, and keeps
            // its order once no set bit shifts out. Even when bits can shift out, the low `s` bits
            // are zero, so the shifted word is at most `MAX << s`.
            SymExprKind::BinOp(SymBinOp::Shl, value, shift) => {
                let shift = shift.as_const().filter(|shift| *shift < U256::from(256))?;
                let shift = shift.to::<usize>();
                match self.interval_cached(value, walk) {
                    Some(value) if value.max.leading_zeros() >= shift => {
                        Some(WordInterval { min: value.min << shift, max: value.max << shift })
                    }
                    _ if shift > 0 => {
                        Some(WordInterval { min: U256::ZERO, max: U256::MAX << shift })
                    }
                    _ => None,
                }
            }
            SymExprKind::Ite(_, left, right) => {
                let left = self.interval_cached(left, walk)?;
                let right = self.interval_cached(right, walk)?;
                Some(WordInterval { min: left.min.min(right.min), max: left.max.max(right.max) })
            }
            _ => None,
        }
    }

    /// Returns the signed range of `expr` when its signed arithmetic cannot overflow.
    fn signed_interval(&self, expr: &SymExpr) -> Option<SignedInterval> {
        let mut signed = HashMap::default();
        let mut walk = IntervalWalk::new();
        self.signed_interval_cached(expr, &mut signed, &mut walk)
    }

    fn signed_interval_cached(
        &self,
        expr: &SymExpr,
        signed: &mut HashMap<SymExpr, Option<SignedInterval>>,
        walk: &mut IntervalWalk,
    ) -> Option<SignedInterval> {
        if let Some(interval) = signed.get(expr) {
            return *interval;
        }
        let interval = if walk.consume_one() {
            self.structural_signed_interval(expr, signed, walk)
        } else {
            None
        };
        let interval = match interval {
            // Bounds a conjunct asserts on the word itself also hold, so they narrow the
            // structural range, as for a capped span `end - now`.
            Some(interval) => WordInterval::new(
                self.lower_bounds.get(expr).copied().unwrap_or(U256::ZERO),
                self.upper_bounds.get(expr).copied().unwrap_or(U256::MAX),
            )
            .and_then(SignedInterval::from_unsigned)
            .map_or(Some(interval), |explicit| {
                SignedInterval::new(interval.min.max(explicit.min), interval.max.min(explicit.max))
            }),
            None => self.interval_cached(expr, walk).and_then(SignedInterval::from_unsigned),
        };
        signed.insert(expr.clone(), interval);
        interval
    }

    fn structural_signed_interval(
        &self,
        expr: &SymExpr,
        signed: &mut HashMap<SymExpr, Option<SignedInterval>>,
        walk: &mut IntervalWalk,
    ) -> Option<SignedInterval> {
        let mut operand = |value: &SymExpr, walk: &mut IntervalWalk| {
            self.signed_interval_cached(value, signed, walk)
        };
        match expr.kind() {
            SymExprKind::BinOp(SymBinOp::Add, a, b) => {
                let (a, b) = (operand(a, walk)?, operand(b, walk)?);
                SignedInterval::new(a.min.checked_add(b.min)?, a.max.checked_add(b.max)?)
            }
            SymExprKind::BinOp(SymBinOp::Sub, a, b) => {
                let (left, right) = (operand(a, walk)?, operand(b, walk)?);
                let mut min = left.min.checked_sub(right.max)?;
                let mut max = left.max.checked_sub(right.min)?;
                // For non-negative operands unsigned order is signed order, so an asserted
                // `a <= b` or `b <= a` fixes the sign of `a - b`, as for a price move.
                if !left.min.is_negative() && !right.min.is_negative() {
                    if self.asserted_upper_bounds(a).contains(b) {
                        max = max.min(I256::ZERO);
                    }
                    if self.asserted_upper_bounds(b).contains(a) {
                        min = min.max(I256::ZERO);
                    }
                }
                SignedInterval::new(min, max)
            }
            SymExprKind::BinOp(SymBinOp::Mul, a, b) => {
                let (a, b) = (operand(a, walk)?, operand(b, walk)?);
                a.checked_mul(b)
            }
            // Truncating division by a positive constant is monotone, and cannot overflow.
            SymExprKind::BinOp(SymBinOp::SDiv, value, divisor)
                if let Some(divisor) = divisor
                    .as_const()
                    .map(I256::from_raw)
                    .filter(|divisor| divisor.is_positive()) =>
            {
                let value = operand(value, walk)?;
                SignedInterval::new(value.min / divisor, value.max / divisor)
            }
            // The negative branch of a sign extension sets every bit from the sign bit up.
            SymExprKind::BinOp(SymBinOp::Or, _, mask)
                if let Some(mask) = mask.as_const().filter(|mask| mask.bit(255)) =>
            {
                SignedInterval::new(I256::from_raw(mask), I256::MINUS_ONE)
            }
            // A sign extension such as an ABI `int128` selects one of two branches. Bounds recorded
            // for the selection itself, such as `0 < x` or a signed `x <= 0`, hold for the selected
            // branch, so clip each branch by them and join what remains.
            SymExprKind::Ite(_, a, b) => {
                let branches = [operand(a, walk)?, operand(b, walk)?];
                let mut own = self
                    .interval_cached(expr, walk)
                    .and_then(SignedInterval::from_unsigned)
                    .unwrap_or(SignedInterval { min: I256::MIN, max: I256::MAX });
                if let Some(max) = self.signed_upper_bounds.get(expr) {
                    own.max = own.max.min(*max);
                }
                branches
                    .into_iter()
                    .filter_map(|branch| {
                        SignedInterval::new(branch.min.max(own.min), branch.max.min(own.max))
                    })
                    .reduce(|a, b| SignedInterval { min: a.min.min(b.min), max: a.max.max(b.max) })
            }
            _ => None,
        }
    }
}

/// The other factor of a `(x * f) / x` quotient: an expression, or the `2**n` of a shift `x << n`.
#[derive(Clone, Copy)]
pub(super) enum MulDivFactor<'a> {
    Expr(&'a SymExpr),
    Const(U256),
}

impl MulDivFactor<'_> {
    /// Returns whether the factor is `expected`.
    pub(super) fn matches(self, expected: &SymExpr) -> bool {
        match self {
            Self::Expr(other) => other == expected,
            Self::Const(other) => expected.as_const() == Some(other),
        }
    }
}

/// Returns `x` and its least value when `constraint` is `C <s x` or `!(x <s C)` for a non-negative
/// signed constant `C`. Such an `x` is non-negative, so as an unsigned word it lies in
/// `[bound, 2^255 - 1]`; normalization already turned `>s` into `<s`.
fn signed_non_negative_lower_bound(constraint: &SymBoolExpr) -> Option<(&SymExpr, U256)> {
    match constraint.kind() {
        SymBoolExprKind::Cmp(SymCmpOp::Slt, left, right) => left
            .as_const()
            .filter(|bound| *bound < SIGNED_MAX)
            .map(|bound| (right, bound + U256::ONE)),
        SymBoolExprKind::Not(value) => match value.kind() {
            SymBoolExprKind::Cmp(SymCmpOp::Slt, left, right) => {
                right.as_const().filter(|bound| *bound <= SIGNED_MAX).map(|bound| (left, bound))
            }
            _ => None,
        },
        _ => None,
    }
}

/// Returns the smaller and larger side of a literal `a < b`, `a <= b`, or `!(b < a)` fact, and
/// whether it is strict. Other forms, such as the strict `!(b <= a)`, are not matched.
pub(super) fn literal_order(fact: &SymBoolExpr) -> Option<(&SymExpr, &SymExpr, bool)> {
    match fact.kind() {
        SymBoolExprKind::Cmp(SymCmpOp::Ult, left, right) => Some((left, right, true)),
        SymBoolExprKind::Cmp(SymCmpOp::Ule, left, right) => Some((left, right, false)),
        SymBoolExprKind::Not(inner) => match inner.kind() {
            SymBoolExprKind::Cmp(SymCmpOp::Ult, left, right) => Some((right, left, false)),
            _ => None,
        },
        _ => None,
    }
}

/// Returns `x` and its greatest signed value when `constraint` is `x <s C` or `!(C <s x)` for a
/// signed constant `C`; normalization already turned `>s` into `<s`.
fn signed_upper_bound(constraint: &SymBoolExpr) -> Option<(&SymExpr, I256)> {
    match constraint.kind() {
        SymBoolExprKind::Cmp(SymCmpOp::Slt, left, right) => right
            .as_const()
            .and_then(|bound| I256::from_raw(bound).checked_sub(I256::ONE))
            .map(|max| (left, max)),
        SymBoolExprKind::Not(value) => match value.kind() {
            SymBoolExprKind::Cmp(SymCmpOp::Slt, left, right) => {
                left.as_const().map(|bound| (right, I256::from_raw(bound)))
            }
            _ => None,
        },
        _ => None,
    }
}

fn const_side_bound<'a>(left: &'a SymExpr, right: &'a SymExpr) -> Option<(&'a SymExpr, U256)> {
    right
        .as_const()
        .map(|value| (left, value))
        .or_else(|| left.as_const().map(|value| (right, value)))
}

/// Records `bound` for `expr` unless the recorded one is at least as tight, returning whether it
/// changed.
fn tighten_bound(
    bounds: &mut HashMap<SymExpr, U256>,
    expr: SymExpr,
    bound: U256,
    tighter: fn(&U256, &U256) -> bool,
) -> bool {
    match bounds.entry(expr) {
        alloy_primitives::map::Entry::Occupied(mut entry) if tighter(&bound, entry.get()) => {
            entry.insert(bound);
            true
        }
        alloy_primitives::map::Entry::Vacant(entry) => {
            entry.insert(bound);
            true
        }
        alloy_primitives::map::Entry::Occupied(_) => false,
    }
}

/// Returns `(operand, bits)` when `value & mask` keeps the low `bits` bits of `operand` (either
/// directly for `mask == (1 << bits) - 1`, or shifted when `value` is `operand << s` and
/// `mask >> s == (1 << bits) - 1`). When `s + bits == 256`, every bit surviving the shift is kept
/// regardless of `operand`, so `bits` is returned as `256`.
fn low_mask_bits_for_operand(value: &SymExpr, mask: U256) -> Option<(&SymExpr, usize)> {
    if let Some(bits) = mask_low_bits(mask) {
        return Some((value, bits));
    }
    if let SymExprKind::BinOp(SymBinOp::Shl, inner, shift) = value.kind()
        && let Some(shift) = shift.as_const().and_then(|shift| usize::try_from(shift).ok())
        && shift < 256
        && let Some(bits) = mask_low_bits(mask >> shift)
    {
        return Some((inner, if bits + shift == 256 { 256 } else { bits }));
    }
    None
}

/// Flattens a chain of constant unsigned divisions (`UDiv` by a nonzero constant) and constant
/// right shifts (`Shr` by `< 256`) into `(base_dividend, combined_divisor)`.
///
/// Returns `None` if `expr` is not a constant unsigned quotient or shift, or if the product of
/// divisors overflows `U256`.
fn flatten_const_unsigned_quotient(expr: &SymExpr) -> Option<(&SymExpr, U256)> {
    let mut current = expr;
    let mut product = U256::ONE;
    let mut steps = 0usize;
    loop {
        let (dividend, factor) = match current.kind() {
            SymExprKind::BinOp(SymBinOp::UDiv, dividend, divisor) => {
                let Some(divisor) = divisor.as_const().filter(|value| !value.is_zero()) else {
                    break;
                };
                (dividend, divisor)
            }
            SymExprKind::BinOp(SymBinOp::Shr, dividend, shift) => {
                let Some(shift) = shift
                    .as_const()
                    .and_then(|shift| usize::try_from(shift).ok())
                    .filter(|&shift| shift < 256)
                else {
                    break;
                };
                (dividend, U256::ONE << shift)
            }
            _ => break,
        };
        product = product.checked_mul(factor)?;
        current = dividend;
        steps += 1;
    }
    (steps > 0).then_some((current, product))
}

/// Returns whether `left` and `right` are equal chains of constant unsigned divisions and right
/// shifts over the same dividend without divisor overflow, since
/// `floor(floor(x / a) / b) == floor(x / (a * b))` for nonzero constants `a, b`.
fn nested_const_quotient_eq(left: &SymExpr, right: &SymExpr) -> bool {
    flatten_const_unsigned_quotient(left)
        .is_some_and(|left| flatten_const_unsigned_quotient(right) == Some(left))
}

/// Normalizes one word expression into an equivalent, solver-friendlier form.
pub(crate) fn normalize_expr_for_solver(cx: &mut SymCx, expr: SymExpr) -> SymExpr {
    if !expr.contains_ite() {
        return expr;
    }
    // Normalizing an `ite` condition re-normalizes the words inside it, so nested `ite`s would
    // otherwise be re-traversed once per enclosing level.
    if let Some(normalized) = cx.solver_normalized_word(&expr) {
        return normalized;
    }
    if cx.timed_out() {
        return expr;
    }
    let normalized = expr.fold(cx, &mut normalize_expr_node_for_solver);
    cx.record_solver_normalized_word(expr, normalized.clone());
    normalized
}

fn normalize_expr_node_for_solver(cx: &mut SymCx, expr: SymExpr) -> SymExpr {
    match expr.kind() {
        SymExprKind::Ite(cond, left, right) => {
            normalize_ite_expr_for_solver(cx, cond.clone(), left.clone(), right.clone())
        }
        SymExprKind::BinOp(SymBinOp::Sub, minuend, subtrahend) => {
            match mul_high_operands(minuend, subtrahend) {
                Some((left, right)) => {
                    SymExpr::binop(cx, SymBinOp::MulHigh, left.clone(), right.clone())
                }
                None => expr,
            }
        }
        _ => expr,
    }
}

fn normalize_ite_expr_for_solver(
    cx: &mut SymCx,
    cond: SymBoolExpr,
    left: SymExpr,
    right: SymExpr,
) -> SymExpr {
    let cond = normalize_bool_for_solver(cx, cond);
    if left == right {
        // `ite(c, a, a) => a`.
        return left;
    }
    if left.as_const() == Some(U256::ONE)
        && right.normalized_bool_word_condition(cx).as_ref() == Some(&cond)
    {
        // `ite(c, 1, bool_word(c)) => bool_word(c)`.
        return right;
    }
    if right.as_const().is_some_and(|value| value.is_zero())
        && left.normalized_bool_word_condition(cx).as_ref() == Some(&cond)
    {
        // `ite(c, bool_word(c), 0) => bool_word(c)`.
        return left;
    }
    SymExpr::ite(cx, cond, left, right)
}

impl SymExpr {
    fn word_bool_always_true(&self, cx: &mut SymCx) -> bool {
        ConstraintContext::default().word_bool_always_true(cx, self)
    }
}

impl SymBoolExpr {
    fn normalize_udiv_for_solver(&self, cx: &mut SymCx) -> Option<Self> {
        let (inner, negated) = match self.kind() {
            SymBoolExprKind::Not(value) => (value, true),
            _ => (self, false),
        };
        let negate = |cx: &mut SymCx, value: Self| if negated { value.not(cx) } else { value };
        if let SymBoolExprKind::Cmp(op, left, right) = inner.kind()
            && let Some(normalized) = Self::normalize_const_over_self_udiv_cmp(cx, *op, left, right)
        {
            return Some(negate(cx, normalized));
        }

        match inner.kind() {
            SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right)
                if right.as_const() == Some(U256::ZERO) =>
            {
                if negated {
                    return if left.word_bool_always_true(cx) {
                        // `always_true_word != 0 => true`.
                        Some(Self::constant(cx, true))
                    } else {
                        left.normalize_zero_check_for_solver(cx, false).map(|value| value.not(cx))
                    };
                }
                if let Some(normalized) = left.normalize_bool_selected_eq_zero(cx) {
                    return Some(normalized);
                }
                left.normalized_bool_word_condition(cx).map(|value| value.not(cx)).or_else(|| {
                    if left.word_bool_always_true(cx) {
                        // `always_true_word == 0 => false`.
                        Some(Self::constant(cx, false))
                    } else if let Some(condition) = left.bitwise_bool_word_condition(cx)
                        && let Some(condition) = absorb_negated_disjuncts(cx, &condition)
                    {
                        let violated = condition.not(cx);
                        Some(normalize_bool_for_solver(cx, violated))
                    } else {
                        left.normalize_zero_check_for_solver(cx, false)
                    }
                })
            }
            SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right)
                if !negated && right.as_const() == Some(U256::ONE) =>
            {
                // `bool_word(c) == 1 => c`.
                left.normalized_bool_word_condition(cx)
            }
            SymBoolExprKind::Cmp(op, left, right) => {
                Self::normalize_add_overflow_cmp(cx, *op, left, right)
                    .or_else(|| Self::normalize_udiv_cmp(cx, *op, left, right))
                    .map(|value| negate(cx, value))
            }
            SymBoolExprKind::Const(_) | SymBoolExprKind::Not(_) | SymBoolExprKind::And(_) => None,
        }
    }

    fn normalize_add_overflow_cmp(
        cx: &mut SymCx,
        op: SymCmpOp,
        left: &SymExpr,
        right: &SymExpr,
    ) -> Option<Self> {
        if let Some(normalized) = Self::normalize_sub_underflow_cmp(cx, op, left, right) {
            return Some(normalized);
        }
        // Strict forms test overflow and non-strict forms its complement; addition wraps iff the
        // increment exceeds `~base`.
        let (base, increment, overflow) = match op {
            SymCmpOp::Ugt => {
                right.other_operand(SymBinOp::Add, left).map(|increment| (left, increment, true))
            }
            SymCmpOp::Ult => {
                left.other_operand(SymBinOp::Add, right).map(|increment| (right, increment, true))
            }
            SymCmpOp::Uge => {
                left.other_operand(SymBinOp::Add, right).map(|increment| (right, increment, false))
            }
            SymCmpOp::Ule => {
                right.other_operand(SymBinOp::Add, left).map(|increment| (left, increment, false))
            }
            SymCmpOp::Eq | SymCmpOp::Slt | SymCmpOp::Sgt => None,
        }?;
        if base.unsigned_bits().max(increment.unsigned_bits()).saturating_add(1) <= 256 {
            return Some(Self::constant(cx, !overflow));
        }

        Some(Self::add_overflow(cx, base, increment, overflow))
    }

    /// Builds `~base < addend`, which holds iff `a + b` wraps, or its negation `addend <= ~base`
    /// when `wraps` is unset.
    ///
    /// Either addend can be the base, so the canonical operand order picks it: all checks of one
    /// sum then become the same comparison or its negation. A complement is the preferred base,
    /// where it cancels, and a constant is always the addend, so that both comparisons with it
    /// reach their canonical bound on the other addend.
    fn add_overflow(cx: &mut SymCx, a: &SymExpr, b: &SymExpr, wraps: bool) -> Self {
        let [a, b] = [a, b].map(|addend| match addend.complement_operand() {
            Some(value) => SymExpr::not(cx, value.clone()),
            None => addend.clone(),
        });
        let (a, b) = SymExpr::ordered_commutative_operands(a, b);
        let (base, addend) = if b.as_const().is_some() { (a, b) } else { (b, a) };
        let limit = SymExpr::not(cx, base);
        if wraps {
            Self::cmp(cx, SymCmpOp::Ult, limit, addend)
        } else {
            Self::cmp(cx, SymCmpOp::Ule, addend, limit)
        }
    }

    fn normalize_sub_underflow_cmp(
        cx: &mut SymCx,
        op: SymCmpOp,
        left: &SymExpr,
        right: &SymExpr,
    ) -> Option<Self> {
        let (base, difference, underflow) = match op {
            SymCmpOp::Ult => (left, right, true),
            SymCmpOp::Ugt => (right, left, true),
            SymCmpOp::Ule => (right, left, false),
            SymCmpOp::Uge => (left, right, false),
            _ => return None,
        };
        let SymExprKind::BinOp(SymBinOp::Sub, minuend, subtrahend) = difference.kind() else {
            return None;
        };
        if minuend != base {
            return None;
        }
        // Unsigned modular subtraction wraps exactly when the subtrahend exceeds the minuend.
        Some(if underflow {
            Self::cmp_word_expr(cx, SymCmpOp::Ult, base, subtrahend.clone())
        } else {
            Self::cmp_word_expr(cx, SymCmpOp::Ule, subtrahend, base.clone())
        })
    }

    fn normalize_udiv_cmp(
        cx: &mut SymCx,
        op: SymCmpOp,
        left: &SymExpr,
        right: &SymExpr,
    ) -> Option<Self> {
        // `a > 0`, `a >= 1`, `1 <= a`, and `0 < a` are `a != 0`; `1 > a`, `0 >= a`, `a <= 0`, and
        // `a < 1` are `a == 0`.
        let (right_bound, left_bound, right_nonzero) = match op {
            SymCmpOp::Ugt => (U256::ZERO, U256::ONE, true),
            SymCmpOp::Uge => (U256::ONE, U256::ZERO, true),
            SymCmpOp::Ule => (U256::ZERO, U256::ONE, false),
            SymCmpOp::Ult => (U256::ONE, U256::ZERO, false),
            SymCmpOp::Eq | SymCmpOp::Slt | SymCmpOp::Sgt => return None,
        };
        let (word, nonzero) = if right.as_const() == Some(right_bound) {
            (left, right_nonzero)
        } else if left.as_const() == Some(left_bound) {
            (right, !right_nonzero)
        } else {
            return None;
        };
        word.normalize_zero_check_for_solver(cx, nonzero).or_else(|| {
            let zero = SymExpr::zero(cx);
            let zero_check = Self::eq(cx, word.clone(), zero);
            Some(if nonzero { zero_check.not(cx) } else { zero_check })
        })
    }

    fn normalize_const_over_self_udiv_cmp(
        cx: &mut SymCx,
        op: SymCmpOp,
        left: &SymExpr,
        right: &SymExpr,
    ) -> Option<Self> {
        let (value, quotient, complement) = match op {
            // `a <= c / a`.
            SymCmpOp::Ule => (left, right, false),
            // `c / a < a`, the complement of `a <= c / a`.
            SymCmpOp::Ult => (right, left, true),
            SymCmpOp::Eq | SymCmpOp::Ugt | SymCmpOp::Uge | SymCmpOp::Slt | SymCmpOp::Sgt => {
                return None;
            }
        };
        let (numerator, denominator) = word_division_operands(quotient)?;
        if denominator != value {
            return None;
        }

        let threshold = numerator.as_const()?.root(2);
        let threshold = SymExpr::constant(cx, threshold);
        Some(if complement {
            Self::cmp(cx, SymCmpOp::Ult, threshold, value.clone())
        } else {
            Self::cmp_word_expr(cx, SymCmpOp::Ule, value, threshold)
        })
    }
}

impl SymExpr {
    fn normalized_bool_word_condition(&self, cx: &mut SymCx) -> Option<SymBoolExpr> {
        self.strip_low_byte_mask()
            .bool_word_condition()
            .map(|condition| normalize_bool_for_solver(cx, condition))
    }

    /// Solady's `mul(guard, d) == 0` with the overflow guard `x == 0 || x * y / x == y`:
    /// `a * guard(x, y) == 0 => mul_high(x, y) != 0 || a == 0`.
    fn normalize_bool_selected_eq_zero(&self, cx: &mut SymCx) -> Option<SymBoolExpr> {
        // A power-of-two `d` turns `guard * d` into `guard << n`, which is zero exactly when the
        // guard is, for `n < 256`.
        if let SymExprKind::BinOp(SymBinOp::Shl, guard, shift) = self.kind()
            && shift.as_const().is_some_and(|shift| shift < U256::from(256))
            && let Some((factor, other)) = checked_product_guard_operands(guard)
        {
            let high = Self::binop(cx, SymBinOp::MulHigh, factor.clone(), other.clone());
            return Some(SymBoolExpr::eq_word_const(cx, &high, U256::ZERO).not(cx));
        }
        let SymExprKind::BinOp(SymBinOp::Mul, left, right) = self.kind() else { return None };
        let (value, (factor, other)) = [(left, right), (right, left)]
            .into_iter()
            .find_map(|(value, guard)| Some((value, checked_product_guard_operands(guard)?)))?;
        let high = Self::binop(cx, SymBinOp::MulHigh, factor.clone(), other.clone());
        let overflows = SymBoolExpr::eq_word_const(cx, &high, U256::ZERO).not(cx);
        let value = normalize_expr_for_solver(cx, value.clone());
        let zero = SymBoolExpr::eq_word_const(cx, &value, U256::ZERO);
        Some(SymBoolExpr::or(cx, vec![overflows, zero]))
    }

    /// Returns the other operand of `self` when it is `operand op other` or `other op operand`.
    pub(super) fn other_operand(&self, op: SymBinOp, operand: &Self) -> Option<&Self> {
        let SymExprKind::BinOp(found, left, right) = self.kind() else { return None };
        if *found != op {
            return None;
        }
        [(left, right), (right, left)].into_iter().find_map(|(x, y)| (x == operand).then_some(y))
    }

    /// Returns `x` when `self` is its complement, written as `~x` or `MAX - x`.
    pub(super) fn complement_operand(&self) -> Option<&Self> {
        match self.kind() {
            SymExprKind::Not(value) => Some(value),
            SymExprKind::BinOp(SymBinOp::Sub, max, value) if max.as_const() == Some(U256::MAX) => {
                Some(value)
            }
            _ => None,
        }
    }

    /// Distributes `self == 0`, or `self != 0` when `nonzero`, over a division, an `ite`, or an OR
    /// of comparisons. Without [`SymCx::split_zero_checks`], an `ite` stays whole unless the check
    /// decides an arm.
    fn normalize_zero_check_for_solver(
        &self,
        cx: &mut SymCx,
        nonzero: bool,
    ) -> Option<SymBoolExpr> {
        if let Some((numerator, denominator)) = self.udiv_operands() {
            let numerator = normalize_expr_for_solver(cx, numerator.clone());
            let denominator = normalize_expr_for_solver(cx, denominator.clone());
            let zero = Self::zero(cx);
            let denominator_zero = SymBoolExpr::eq(cx, denominator.clone(), zero);
            return Some(if nonzero {
                // `a / b != 0 => b != 0 && a >= b`.
                let denominator_nonzero = denominator_zero.not(cx);
                let at_least = SymBoolExpr::cmp(cx, SymCmpOp::Uge, numerator, denominator);
                SymBoolExpr::and(cx, vec![denominator_nonzero, at_least])
            } else {
                // `a / b == 0 => b == 0 || a < b`.
                let below = SymBoolExpr::cmp(cx, SymCmpOp::Ult, numerator, denominator);
                SymBoolExpr::or(cx, vec![denominator_zero, below])
            });
        }
        // `a ^ b | c == 0 => a == b && c == 0`. An OR without a difference usually puts the bytes
        // of a word together.
        if matches!(self.kind(), SymExprKind::BinOp(SymBinOp::Or, _, _)) {
            let terms = self.or_terms();
            if !terms.iter().any(|term| {
                matches!(term.kind(), SymExprKind::BinOp(SymBinOp::Sub | SymBinOp::Xor, _, _))
            }) {
                return None;
            }
            let zero_checks = terms
                .into_iter()
                .map(|term| {
                    let zero_check = SymBoolExpr::eq_word_const(cx, term, U256::ZERO);
                    normalize_bool_for_solver(cx, zero_check)
                })
                .collect();
            let zero_check = SymBoolExpr::and(cx, zero_checks);
            return Some(if nonzero { zero_check.not(cx) } else { zero_check });
        }
        let SymExprKind::Ite(condition, then_expr, else_expr) = self.kind() else { return None };
        // `a != 0` and `a > 0` must have the same form, as the path can hold one of them and a
        // later check the other.
        if nonzero {
            return self.normalize_zero_check_for_solver(cx, false).map(|check| check.not(cx));
        }
        // Arms can share `ite`s, such as when each word is a choice between all earlier ones.
        if let Some(check) = cx.solver_zero_check(self) {
            return check;
        }
        if cx.timed_out() {
            return None;
        }
        let branch = |cx: &mut SymCx, expr: &Self| {
            ensure_sufficient_stack(|| expr.normalize_zero_check_for_solver(cx, false))
                .unwrap_or_else(|| {
                    let expr = normalize_expr_for_solver(cx, expr.clone());
                    let zero = Self::zero(cx);
                    SymBoolExpr::eq(cx, expr, zero)
                })
        };
        let then_check = branch(cx, then_expr);
        let else_check = branch(cx, else_expr);
        let splits = cx.split_zero_checks
            || then_check.as_const().is_some()
            || else_check.as_const().is_some();
        if !splits || then_check.contains_udiv() || else_check.contains_udiv() {
            cx.record_solver_zero_check(self.clone(), None);
            return None;
        }
        // `ite(c, a, b) == 0 => (c && a == 0) || (!c && b == 0)`.
        let condition = normalize_bool_for_solver(cx, condition.clone());
        let then_condition = SymBoolExpr::and(cx, vec![condition.clone(), then_check]);
        let not_condition = condition.not(cx);
        let else_condition = SymBoolExpr::and(cx, vec![not_condition, else_check]);
        let check = SymBoolExpr::or(cx, vec![then_condition, else_condition]);
        cx.record_solver_zero_check(self.clone(), Some(check.clone()));
        Some(check)
    }
}

impl ConstraintContext {
    fn word_bool_always_true(&self, cx: &mut SymCx, expr: &SymExpr) -> bool {
        let terms = expr.or_terms();
        if terms.len() <= 1 {
            return false;
        }

        let bool_terms = terms
            .iter()
            .filter_map(|term| term.normalized_bool_word_condition(cx))
            .collect::<Vec<_>>();
        if bool_terms.iter().any(|term| {
            let negated = term.clone().not(cx);
            bool_terms.contains(&negated)
        }) {
            // `c || !c => true`.
            return true;
        }
        for zero_term in &bool_terms {
            if bool_terms
                .iter()
                .any(|term| self.checked_mul_guard_for_zero_condition(term, zero_term))
            {
                // `a == 0 || guarded_mul_div(a) => true`.
                return true;
            }
        }
        false
    }

    /// Records which choices and differences in the divisors of `constraint` the context asserts to
    /// be nonzero. The zero check of a choice with a constant arm, such as a price up to a cap,
    /// only names the other arm, and that of `a ^ b` is `a == b`, so neither bounds the word
    /// itself. A choice with a zero arm, such as EVM's `div(n, d)`, is left out: a nonzero one
    /// decides its condition.
    fn record_nonzero_divisors(&mut self, cx: &mut SymCx, constraint: &SymBoolExpr) {
        if !constraint.contains_hard_arith() {
            return;
        }
        let mut divisors = Vec::new();
        let _ = constraint.visit_exprs::<()>(&mut |word| {
            if let SymExprKind::BinOp(
                SymBinOp::UDiv | SymBinOp::URem | SymBinOp::SDiv | SymBinOp::SRem,
                _,
                divisor,
            )
            | SymExprKind::TernOp(_, _, _, divisor) = word.kind()
            {
                divisors.push(divisor.clone());
            }
            ControlFlow::Continue(())
        });
        // Divisors can contain each other, as in the steps of a square root.
        let _ = visit_unique::<()>(&divisors, std::iter::empty(), |word| {
            let has_other_zero_check = match word.kind() {
                SymExprKind::Ite(_, then_value, else_value) => [then_value, else_value]
                    .into_iter()
                    .all(|value| value.as_const() != Some(U256::ZERO)),
                SymExprKind::BinOp(op, _, _) => matches!(op, SymBinOp::Xor | SymBinOp::Sub),
                _ => false,
            };
            if has_other_zero_check {
                let zero_check = SymBoolExpr::eq_word_const(cx, word, U256::ZERO);
                let zero_check = normalize_bool_for_solver(cx, zero_check);
                if let Some(zero_check) = self.reduce_condition(cx, &zero_check)
                    && zero_check.as_const() == Some(false)
                {
                    self.record_lower_bound(word.clone(), U256::ONE);
                }
            }
            ControlFlow::Continue(())
        });
    }

    /// Records operand facts from independently justified, non-wrapping scaled zero checks.
    fn record_scaled_zero_fact(&mut self, cx: &mut SymCx, constraint: &SymBoolExpr) {
        let (condition, nonzero) = match constraint.kind() {
            SymBoolExprKind::Not(inner) => (inner, true),
            _ => (constraint, false),
        };
        if matches!(condition.kind(), SymBoolExprKind::Cmp(SymCmpOp::Ult, _, _))
            && let Some(value) = self.bounded_zero_check_operand(condition).cloned()
        {
            if nonzero {
                self.record_lower_bound(value, U256::ONE);
            } else {
                self.record_upper_bound(value.clone(), U256::ZERO);
                let zero = SymExpr::zero(cx);
                let exact = SymBoolExpr::eq(cx, value, zero);
                self.record_exact_value_constraint(&exact);
            }
        }
    }

    /// Recognizes zero checks exposed by normalizing a scaled balance division.
    fn bounded_zero_check_operand<'a>(&self, expr: &'a SymBoolExpr) -> Option<&'a SymExpr> {
        if let Some(value) = expr.zero_check_operand() {
            return Some(value);
        }
        let SymBoolExprKind::Cmp(SymCmpOp::Ult, product, limit) = expr.kind() else {
            return None;
        };
        let (value, scale) = Self::constant_mul_operands(product)?;
        // x * scale < scale iff x == 0, but only for a positive scale and no wrap.
        if scale.is_zero() || limit.as_const() != Some(scale) {
            return None;
        }
        self.max_scaled_product(value, scale)?;
        Some(value)
    }

    /// Checks a zero predicate against the actual divisor of a multiplication guard.
    fn zero_check_for_operand(&self, condition: &SymBoolExpr, operand: &SymExpr) -> bool {
        if self.bounded_zero_check_operand(condition) == Some(operand)
            || condition.is_zero_check_of(operand)
        {
            return true;
        }
        // For a nonzero d, n / d == 0 iff n < d. Normalization exposes this comparison before the
        // Solidity multiplication guard.
        if let Some((numerator, denominator)) = operand.udiv_operands()
            && let SymBoolExprKind::Cmp(SymCmpOp::Ult, left, right) = condition.kind()
            && left == numerator
            && right == denominator
        {
            return self.interval(denominator).is_some_and(|range| !range.min.is_zero());
        }
        // For a symbolic d, normalization rewrites the zero check of EVM's `div(n, d)` to
        // `d == 0 || n < d`, possibly with repeated terms.
        if let Some((numerator, denominator)) = word_division_operands(operand) {
            return Self::zero_or_condition(condition, denominator, |term| {
                matches!(
                    term.kind(),
                    SymBoolExprKind::Cmp(SymCmpOp::Ult, left, right)
                        if left == numerator && right == denominator
                )
            });
        }
        // EVM's `mod(n, d)` keeps `n % d == 0` in its zero check `d == 0 || n % d == 0`. SMT
        // `bvurem(n, 0)` is `n` but EVM `mod(n, 0)` is 0, so this needs a proven nonzero `d`; a
        // bare `URem` only appears once normalization dropped `ite(d == 0, 0, ..)` under that fact.
        if let SymExprKind::BinOp(SymBinOp::URem, _, divisor) = operand.kind()
            && self.interval(divisor).is_some_and(|range| !range.min.is_zero())
        {
            return Self::zero_or_condition(condition, divisor, |term| {
                term.zero_check_operand() == Some(operand)
            });
        }
        false
    }

    /// Returns whether `condition` is exactly `divisor == 0 || other`, possibly with repeated
    /// terms.
    fn zero_or_condition(
        condition: &SymBoolExpr,
        divisor: &SymExpr,
        other: impl Fn(&SymBoolExpr) -> bool,
    ) -> bool {
        if let SymBoolExprKind::Not(negated) = condition.kind()
            && let SymBoolExprKind::And(terms) = negated.kind()
        {
            let (mut zero, mut matched) = (false, false);
            for term in terms.iter() {
                let SymBoolExprKind::Not(term) = term.kind() else { return false };
                if term.is_zero_check_of(divisor) {
                    zero = true;
                } else if other(term) {
                    matched = true;
                } else {
                    return false;
                }
            }
            return zero && matched;
        }
        false
    }

    fn checked_mul_guard_for_zero_condition(
        &self,
        expr: &SymBoolExpr,
        zero_condition: &SymBoolExpr,
    ) -> bool {
        let SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right) = expr.kind() else {
            return false;
        };
        [(left, right), (right, left)].into_iter().any(|(quotient, expected)| {
            (matches!(quotient.kind(), SymExprKind::Ite(_, _, _))
                && self
                    .checked_quotient_factors(quotient, expected, Some(zero_condition))
                    .is_some_and(|(left, right)| self.mul_cannot_overflow_256(left, right)))
                || self.signed_checked_quotient(quotient, expected, zero_condition)
        })
    }

    /// Returns whether solc's checked signed `x * y` guard `x == 0 || sdiv(x * y, x) == y` holds
    /// because the signed ranges of `x` and `y` rule out overflow: the wrapped product is then the
    /// exact product, and dividing it by a nonzero `x` gives `y`. The `-1 * int256.min` overflow
    /// is excluded with every other one. The quotient may carry the `x == 0` selection.
    fn signed_checked_quotient(
        &self,
        quotient: &SymExpr,
        expected: &SymExpr,
        zero_condition: &SymBoolExpr,
    ) -> bool {
        let (quotient, branch_condition) = match quotient.kind() {
            SymExprKind::Ite(condition, zero, quotient) if zero.as_const() == Some(U256::ZERO) => {
                (quotient, Some(condition))
            }
            _ => (quotient, None),
        };
        self.exact_signed_quotient_divisor(quotient, expected).is_some_and(|divisor| {
            self.signed_zero_check(zero_condition, divisor)
                && branch_condition
                    .is_none_or(|condition| self.signed_zero_check(condition, divisor))
        })
    }

    /// Returns `x` when `quotient` is `sdiv(x * y, x)` with `y` equal to `expected` and the signed
    /// ranges of `x` and `y` rule out overflow, so the quotient is `y` whenever `x` is nonzero.
    fn exact_signed_quotient_divisor<'a>(
        &self,
        quotient: &'a SymExpr,
        expected: &SymExpr,
    ) -> Option<&'a SymExpr> {
        let SymExprKind::BinOp(SymBinOp::SDiv, product, divisor) = quotient.kind() else {
            return None;
        };
        let other = product.other_operand(SymBinOp::Mul, divisor)?;
        (other == expected
            && self
                .signed_interval(divisor)
                .zip(self.signed_interval(other))
                .is_some_and(|(x, y)| x.checked_mul(y).is_some()))
        .then_some(divisor)
    }

    /// Checks a zero predicate against a divisor, also when the divisor is a sign extension
    /// `ite(c, a, b)` and the predicate distributes over it as `(c && a == 0) || (!c && b == 0)`.
    fn signed_zero_check(&self, condition: &SymBoolExpr, divisor: &SymExpr) -> bool {
        if self.zero_check_for_operand(condition, divisor) {
            return true;
        }
        if let SymExprKind::Ite(selector, a, b) = divisor.kind()
            && let SymBoolExprKind::Not(inner) = condition.kind()
            && let SymBoolExprKind::And(terms) = inner.kind()
            && let [first, second] = &terms[..]
        {
            let negated = SymBoolExprKind::Not(selector.clone());
            // Each disjunct is exactly the selection and the zero check of its branch.
            let branch = |term: &SymBoolExpr, value: &SymExpr, positive: bool| {
                let SymBoolExprKind::Not(term) = term.kind() else { return false };
                let SymBoolExprKind::And(parts) = term.kind() else { return false };
                let [p, q] = &parts[..] else { return false };
                let selects = |part: &SymBoolExpr| {
                    if positive { part == selector } else { *part.kind() == negated }
                };
                (selects(p) && q.zero_check_operand() == Some(value))
                    || (selects(q) && p.zero_check_operand() == Some(value))
            };
            return (branch(first, a, true) && branch(second, b, false))
                || (branch(second, a, true) && branch(first, b, false));
        }
        false
    }

    /// Matches the quotient side shared by multiplication guard proofs and retained guard facts.
    fn checked_quotient_factors<'a>(
        &self,
        quotient: &'a SymExpr,
        expected: &'a SymExpr,
        zero_condition: Option<&SymBoolExpr>,
    ) -> Option<(&'a SymExpr, &'a SymExpr)> {
        let (quotient, branch_condition) =
            if let SymExprKind::Ite(condition, zero, quotient) = quotient.kind() {
                if zero.as_const() != Some(U256::ZERO) || zero_condition.is_none() {
                    return None;
                }
                (quotient, Some(condition))
            } else {
                (quotient, None)
            };
        let (divisor, other) = Self::mul_div_identity_operands(quotient, expected)?;
        (zero_condition.is_none_or(|condition| self.zero_check_for_operand(condition, divisor))
            && branch_condition
                .is_none_or(|condition| self.zero_check_for_operand(condition, divisor)))
        .then_some((divisor, other))
    }

    /// Learns multiplication safety from every retained successful overflow guard.
    fn record_non_wrapping_products<'a>(
        &mut self,
        cx: &mut SymCx,
        constraints: impl Clone + Iterator<Item = &'a SymBoolExpr>,
    ) {
        // One successful product guard may bound an operand used in another guard.
        for _ in 0..MAX_CONTEXTUAL_PASSES {
            let mut changed = false;
            for constraint in constraints.clone() {
                changed |= self.record_non_wrapping_product(cx, constraint);
            }
            if !changed {
                break;
            }
        }
    }

    /// Learns multiplication safety from a retained successful overflow guard.
    fn record_non_wrapping_product(&mut self, cx: &mut SymCx, constraint: &SymBoolExpr) -> bool {
        // Every guard shape below divides by a factor. The fact only holds words of the constraint,
        // and negating a term keeps its words.
        if !constraint.contains_udiv() {
            return false;
        }
        let fact = bitwise_bool_word_fact(cx, constraint).unwrap_or_else(|| constraint.clone());
        if !fact.contains_udiv() {
            return false;
        }
        let factors = if let Some(factors) = self.checked_product_factors(&fact, None) {
            Some(factors)
        } else if let Some(factors) = Self::division_guard_factors(&fact) {
            Some(factors)
        } else if let SymBoolExprKind::Not(inner) = fact.kind()
            && let SymBoolExprKind::And(terms) = inner.kind()
            && terms.len() == 2
        {
            // Only the exact two-way disjunction is a multiplication guard. An additional
            // alternative would let this predicate hold even when the product wraps.
            let first = terms[0].clone().not(cx);
            let second = terms[1].clone().not(cx);
            self.checked_product_factors(&second, Some(&first))
                .or_else(|| self.checked_product_factors(&first, Some(&second)))
                .or_else(|| {
                    // `y == 0 || x <= MAX / y`, as in Solmate's `mulDivDown`.
                    [(&first, &second), (&second, &first)].into_iter().find_map(|(guard, zero)| {
                        let (value, factor) = Self::division_guard_factors(guard)?;
                        (self.bounded_zero_check_operand(zero) == Some(&factor))
                            .then_some((value, factor))
                    })
                })
        } else {
            None
        };
        if let Some((left, right)) = factors {
            // A successful product fits in one word. A positive lower bound on either
            // factor therefore bounds the other, even if it started as a full-width word.
            // The supporting guard remains in the conjunction; it cannot prove itself.
            let mut changed = false;
            for (value, factor) in [(&left, &right), (&right, &left)] {
                if let Some(range) = self.interval(factor)
                    && !range.min.is_zero()
                {
                    changed |= self.record_upper_bound(value.clone(), U256::MAX / range.min);
                }
            }
            self.non_wrapping_products.insert((left, right)) || changed
        } else {
            false
        }
    }

    /// Returns `(x, y)` for `x <= n / y` with any numerator, as in `x <= MAX / y`, since then
    /// `x * y <= (n / y) * y <= n`. The product is zero when `y == 0`, and an EVM division that
    /// yields zero only forces `x == 0`.
    fn division_guard_factors(predicate: &SymBoolExpr) -> Option<(SymExpr, SymExpr)> {
        let SymBoolExprKind::Not(inner) = predicate.kind() else { return None };
        let SymBoolExprKind::Cmp(SymCmpOp::Ult, bound, value) = inner.kind() else { return None };
        let (_, factor) = word_division_operands(bound)?;
        Some((value.clone(), factor.clone()))
    }

    fn checked_product_factors(
        &self,
        predicate: &SymBoolExpr,
        zero_condition: Option<&SymBoolExpr>,
    ) -> Option<(SymExpr, SymExpr)> {
        let SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right) = predicate.kind() else {
            return None;
        };
        for (quotient, expected) in [(left, right), (right, left)] {
            if let Some((divisor, other)) =
                self.checked_quotient_factors(quotient, expected, zero_condition)
            {
                // For divisor > 0, (divisor * other mod 2^256) / divisor == other
                // implies the true product fits. For divisor == 0 the product is zero.
                return Some((divisor.clone(), other.clone()));
            }
        }
        None
    }

    fn has_non_wrapping_product(&self, left: &SymExpr, right: &SymExpr) -> bool {
        self.non_wrapping_products.contains(&(left.clone(), right.clone()))
            || self.non_wrapping_products.contains(&(right.clone(), left.clone()))
    }

    /// Returns the factor pairs of the products that the context keeps from wrapping, such as
    /// those of retained overflow guards.
    pub(super) fn non_wrapping_products(&self) -> impl Iterator<Item = &(SymExpr, SymExpr)> {
        self.non_wrapping_products.iter()
    }

    /// Returns the factors `(x, y)` of a product that `constraint` forces to wrap, because it
    /// denies an exact overflow guard: `x == 0 || (x * y) / x == y`, or `(x * y) / x == y` alone
    /// for an `x` the context proves nonzero.
    ///
    /// For a nonzero `x` the quotient is `y` exactly when the product fits in a word: a wrapped
    /// product is less than `x * y`, so its quotient is less than `y`. Each zero check that
    /// [`Self::checked_product_factors`] accepts holds exactly when `x == 0`, so denying it proves
    /// `x` nonzero. For an `x` that is a bare `UDiv` or `URem`, this relies on the divisor being
    /// nonzero, which normalization proved before it dropped the EVM zero-divisor selection.
    /// Denying further alternatives of the guard only adds facts.
    pub(super) fn wrapping_product_factors(
        &self,
        cx: &mut SymCx,
        constraint: &SymBoolExpr,
    ) -> Option<(SymExpr, SymExpr)> {
        let denial = bitwise_bool_word_fact(cx, constraint).unwrap_or_else(|| constraint.clone());
        // A disjunction `a || b` is `!(!a && !b)`, so its denial asserts each `!a`.
        let denied = match denial.kind() {
            SymBoolExprKind::And(terms) => &terms[..],
            _ => std::slice::from_ref(&denial),
        };
        denied.iter().enumerate().find_map(|(index, term)| {
            // The denial keeps the product check as `!(q == y)`.
            let SymBoolExprKind::Not(guard) = term.kind() else { return None };
            if let Some((divisor, other)) = self.checked_product_factors(guard, None)
                && self.interval(&divisor).is_some_and(|range| !range.min.is_zero())
            {
                return Some((divisor, other));
            }
            // Another denied alternative `!z` may deny the zero check `z` of the divisor.
            denied.iter().enumerate().find_map(|(zero_index, zero)| match zero.kind() {
                SymBoolExprKind::Not(zero) if zero_index != index => {
                    self.checked_product_factors(guard, Some(zero))
                }
                _ => None,
            })
        })
    }

    /// Returns `(x, d)` for a fact stating `x % d == 0`: `x % d == 0` itself, the exact two-way
    /// disjunction `d == 0 || x % d == 0`, or `x == (x / d) * d`. Each implies `x % d == 0` once
    /// `d` is nonzero, which every rewrite using the pair must still prove.
    fn exact_multiple_fact<'a>(fact: &'a SymBoolExpr) -> Option<(&'a SymExpr, &'a SymExpr)> {
        let remainder_operands = |operand: &'a SymExpr| match operand.kind() {
            SymExprKind::BinOp(SymBinOp::URem, value, divisor) => Some((value, divisor)),
            _ => None,
        };
        match fact.kind() {
            SymBoolExprKind::Not(inner)
                if let SymBoolExprKind::And(terms) = inner.kind()
                    && let [first, second] = &terms[..] =>
            {
                // An additional alternative would let the disjunction hold without divisibility.
                let denied_zero_check = |term: &'a SymBoolExpr| match term.kind() {
                    SymBoolExprKind::Not(check) => check.zero_check_operand(),
                    _ => None,
                };
                [(first, second), (second, first)].into_iter().find_map(|(nonzero, remainder)| {
                    let divisor = denied_zero_check(nonzero)?;
                    let (value, remainder_divisor) =
                        remainder_operands(denied_zero_check(remainder)?)?;
                    (remainder_divisor == divisor).then_some((value, divisor))
                })
            }
            SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right) => {
                if let Some(operand) = fact.zero_check_operand()
                    && let Some(operands) = remainder_operands(operand)
                {
                    return Some(operands);
                }
                [(left, right), (right, left)].into_iter().find_map(|(value, product)| {
                    let SymExprKind::BinOp(SymBinOp::Mul, a, b) = product.kind() else {
                        return None;
                    };
                    let (dividend, divisor) = rounded_product_operands(a, b)?;
                    (dividend == value).then_some((dividend, divisor))
                })
            }
            _ => None,
        }
    }

    /// Whether `expr` is the remainder `x % d` of a recorded exact multiple with a nonzero `d`.
    fn exact_multiple_remainder(&self, expr: &SymExpr) -> bool {
        !self.exact_multiples.is_empty()
            && matches!(expr.kind(), SymExprKind::BinOp(SymBinOp::URem, value, divisor)
                if self.exact_multiples.contains(&(value.clone(), divisor.clone()))
                    && self.interval(divisor).is_some_and(|range| !range.min.is_zero()))
    }

    /// Whether `value == product` holds because `product` is `(value / d) * d` for a recorded
    /// exact multiple `value` and a nonzero `d`.
    fn exact_multiple_identity(&self, value: &SymExpr, product: &SymExpr) -> bool {
        if self.exact_multiples.is_empty() {
            return false;
        }
        let SymExprKind::BinOp(SymBinOp::Mul, left, right) = product.kind() else {
            return false;
        };
        rounded_product_operands(left, right).is_some_and(|(dividend, divisor)| {
            dividend == value
                && self.exact_multiples.contains(&(value.clone(), divisor.clone()))
                && self.interval(divisor).is_some_and(|range| !range.min.is_zero())
        })
    }

    pub(super) fn mul_cannot_overflow_256(&self, left: &SymExpr, right: &SymExpr) -> bool {
        let mut walk = IntervalWalk::new();
        self.mul_cannot_overflow_256_cached(left, right, &mut walk)
    }

    /// Like [`Self::mul_cannot_overflow_256`], sharing the caller's interval walk state so a proof
    /// nested inside interval analysis does not restart its cache or budget.
    fn mul_cannot_overflow_256_cached(
        &self,
        left: &SymExpr,
        right: &SymExpr,
        walk: &mut IntervalWalk,
    ) -> bool {
        // `(a / d) * k <= a` once `k <= d`, so it never wraps. Likewise `(n / d + 1) * d <= n + d`,
        // so the next multiple of `d` never wraps once `n + d` does not. A zero `d` wraps
        // `n / d + 1` to zero, so the product is zero.
        if self.has_non_wrapping_product(left, right)
            || [(left, right), (right, left)].into_iter().any(|(quotient, factor)| {
                quotient
                    .udiv_operands()
                    .is_some_and(|(_, divisor)| self.factor_within_divisor(factor, divisor, walk))
            })
            || [(left, right), (right, left)].into_iter().any(|(successor, factor)| {
                if let SymExprKind::BinOp(SymBinOp::Add, floor, one) = successor.kind()
                    && one.as_const() == Some(U256::ONE)
                    && let Some((n, divisor)) = floor.udiv_operands()
                    && divisor == factor
                {
                    self.sum_cannot_wrap(n, factor, walk)
                } else {
                    false
                }
            })
        {
            return true;
        }
        if self
            .interval_cached(left, walk)
            .zip(self.interval_cached(right, walk))
            .is_some_and(|(left, right)| left.max.checked_mul(right.max).is_some())
        {
            return true;
        }

        let mut bit_widths = HashMap::default();
        let mut remaining = MAX_LOCAL_ANALYSIS_NODES;
        self.unsigned_bits_cached(left, &mut bit_widths, &mut remaining)
            .zip(self.unsigned_bits_cached(right, &mut bit_widths, &mut remaining))
            .is_some_and(|(left, right)| left.saturating_add(right) <= 256)
    }

    pub(super) fn unsigned_bits(&self, expr: &SymExpr) -> usize {
        let mut bit_widths = HashMap::default();
        let mut remaining = MAX_LOCAL_ANALYSIS_NODES;
        self.unsigned_bits_cached(expr, &mut bit_widths, &mut remaining).unwrap_or(256)
    }

    fn unsigned_bits_cached(
        &self,
        expr: &SymExpr,
        bit_widths: &mut HashMap<SymExpr, usize>,
        remaining: &mut usize,
    ) -> Option<usize> {
        if let Some(bits) = bit_widths.get(expr) {
            return Some(*bits);
        }
        if *remaining == 0 {
            return None;
        }
        *remaining -= 1;

        let bits = match expr.kind() {
            SymExprKind::Const(value) => value.bit_len().max(1),
            SymExprKind::ArraySelect { is_byte: true, .. } => 8,
            SymExprKind::BinOp(SymBinOp::And, left, right) if let Some(mask) = right.as_const() => {
                self.unsigned_bits_cached(left, bit_widths, remaining)?.min(mask.bit_len())
            }
            SymExprKind::BinOp(SymBinOp::Add, left, right) => self
                .unsigned_bits_cached(left, bit_widths, remaining)?
                .max(self.unsigned_bits_cached(right, bit_widths, remaining)?)
                .saturating_add(1)
                .min(256),
            SymExprKind::BinOp(SymBinOp::Mul, left, right) => {
                match rounded_product_operands(left, right) {
                    // `(a / d) * d <= a`, so the rounded product fits the dividend.
                    Some((dividend, _)) => {
                        self.unsigned_bits_cached(dividend, bit_widths, remaining)?
                    }
                    None => self
                        .unsigned_bits_cached(left, bit_widths, remaining)?
                        .saturating_add(self.unsigned_bits_cached(right, bit_widths, remaining)?)
                        .min(256),
                }
            }
            SymExprKind::BinOp(SymBinOp::Shl, value, shift)
                if let Some(shift) = shift.as_const().and_then(|shift| shift.try_into().ok()) =>
            {
                self.unsigned_bits_cached(value, bit_widths, remaining)?
                    .saturating_add(shift)
                    .min(256)
            }
            SymExprKind::BinOp(SymBinOp::Shr, value, shift)
                if let Some(shift) = shift.as_const().and_then(|shift| shift.try_into().ok()) =>
            {
                self.unsigned_bits_cached(value, bit_widths, remaining)?
                    .saturating_sub(shift)
                    .max(1)
            }
            SymExprKind::BinOp(SymBinOp::UDiv, left, _) => {
                self.unsigned_bits_cached(left, bit_widths, remaining)?
            }
            // `a % d <= a`, and `a % d < d` for a nonzero constant `d`.
            SymExprKind::BinOp(SymBinOp::URem, left, right) => {
                let bits = self.unsigned_bits_cached(left, bit_widths, remaining)?;
                match right.as_const() {
                    Some(divisor) if !divisor.is_zero() => bits.min(divisor.bit_len()),
                    _ => bits,
                }
            }
            SymExprKind::Ite(_, left, right) => self
                .unsigned_bits_cached(left, bit_widths, remaining)?
                .max(self.unsigned_bits_cached(right, bit_widths, remaining)?),
            _ => expr.known_max().bit_len().max(1),
        };

        let bits = self
            .upper_bounds
            .get(expr)
            .copied()
            .map(|bound| bits.min(bound.bit_len().max(1)))
            .unwrap_or(bits);
        bit_widths.insert(expr.clone(), bits);
        Some(bits)
    }
}
