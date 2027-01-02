//! Constrained Horn Clause (CHC) loop verification via Z3 Spacer.
//!
//! Encodes simple arithmetic loop transition systems as SMT-LIB2 `HORN` clauses over
//! non-negative integers bounded to `[0, 2^256)` with exact 256-bit wrapping semantics (eliding
//! `mod 2^256` only when explicit overflow guards or range facts in the same clause prove
//! wraparound cannot occur) and queries Z3 Spacer to prove safety properties for arbitrary
//! iteration counts without a manual `loopInvariant` annotation.

use super::*;

/// `2^256`.
const WORD: &str = "115792089237316195423570985008687907853269984665640564039457584007913129639936";

/// `2^255`.
const HALF: &str = "57896044618658097711785492504343953926634992332820282019728792003956564819968";

/// Default maximum wall-clock time spent on a single Z3 Spacer CHC query.
const MAX_CHC_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum expression tree depth accepted by the CHC integer encoder.
const MAX_CHC_EXPR_DEPTH: usize = 256;

/// One symbolic single-iteration transition from the loop header back to the loop header.
pub(crate) struct ChcTransition {
    /// Path constraints accumulated along this iteration (relative to the havoc'd header state).
    pub(crate) constraints: Vec<SymBoolExpr>,
    /// Next-state expressions for each state variable in `ChcProblem::state_vars` order.
    pub(crate) next_values: Vec<SymExpr>,
}

/// One symbolic bad-state query (either an assertion failure inside the loop or after exit).
pub(crate) struct ChcBadQuery {
    /// Path constraints leading to the failure (starting from the havoc'd header state).
    pub(crate) constraints: Vec<SymBoolExpr>,
}

/// A Constrained Horn Clause safety problem for a single unbounded loop.
pub(crate) struct ChcProblem {
    /// Fresh symbolic variables representing the loop-modified state at the header.
    pub(crate) state_vars: Vec<Symbol>,
    /// Maximum symbol ID created before extracting loop transitions; any fresh non-state symbol
    /// above this watermark causes CHC encoding to fail closed.
    pub(crate) max_param_symbol_id: u32,
    /// Initial values of `state_vars` upon entering the loop header.
    pub(crate) init_values: Vec<SymExpr>,
    /// Pre-loop path constraints holding when first entering the loop header.
    pub(crate) init_constraints: Vec<SymBoolExpr>,
    /// Single-iteration back-edge transitions.
    pub(crate) transitions: Vec<ChcTransition>,
    /// Unsafe states reachable from the loop (inside the body or after exiting).
    pub(crate) bad_queries: Vec<ChcBadQuery>,
}

/// Result of a Z3 Spacer CHC verification query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChcResult {
    /// Spacer synthesized an inductive invariant proving all bad queries are unreachable.
    Safe,
    /// Spacer found a counterexample trace proving a bad state is reachable.
    Unsafe,
    /// Spacer timed out, returned unknown, was unavailable, or the loop used unsupported terms.
    Unknown,
}

impl SmtLibSubprocessSolver {
    /// Solves a single-loop CHC safety problem with Z3 Spacer.
    ///
    /// Fails closed by returning [`ChcResult::Unknown`] whenever Z3 is unavailable, the solver
    /// budget or deadline is exhausted, any expression cannot be encoded soundly in integer
    /// arithmetic, or Spacer does not answer `sat` or `unsat`.
    pub(crate) fn solve_chc(&mut self, cx: &SymCx, problem: &ChcProblem) -> ChcResult {
        if problem.state_vars.is_empty()
            || problem.state_vars.len() != problem.init_values.len()
            || problem.transitions.is_empty()
            || problem.bad_queries.is_empty()
            || self.queries >= self.max_queries
        {
            return ChcResult::Unknown;
        }
        let Some(command) = self.z3_chc_command() else {
            return ChcResult::Unknown;
        };
        let timeout = self.chc_query_timeout(cx);
        if timeout.is_some_and(|dur| dur.is_zero()) {
            return ChcResult::Unknown;
        }

        let build_started = Instant::now();
        let Some(smt) = build_chc_smt(problem, timeout) else {
            return ChcResult::Unknown;
        };
        let build_elapsed = build_started.elapsed();
        self.smt_build_time += build_elapsed;

        if self.dump_smt {
            trace!(smt = %smt, "dumping CHC SMT-LIB2 query");
        }

        self.queries += 1;
        self.smt_queries += 1;
        let smt_bytes = smt.len() as u64;
        self.smt_input_bytes += smt_bytes;
        self.smt_max_query_bytes = self.smt_max_query_bytes.max(smt_bytes);

        let cancel = AtomicBool::new(false);
        let started = Instant::now();
        let (outcome, _) = run_solver_process(&command, &smt, timeout, &cancel);
        let elapsed = started.elapsed();
        self.solver_time += elapsed;
        self.smt_max_query_time = self.smt_max_query_time.max(elapsed);

        match outcome {
            SolverProcessOutcome::Output(stdout) => {
                let first = stdout.lines().map(str::trim).find(|line| !line.is_empty());
                match first {
                    Some("sat") => ChcResult::Safe,
                    Some("unsat") => ChcResult::Unsafe,
                    _ => ChcResult::Unknown,
                }
            }
            _ => ChcResult::Unknown,
        }
    }

    /// Returns a Z3 command suitable for `(set-logic HORN)` queries, if configured.
    fn z3_chc_command(&self) -> Option<SolverCommand> {
        let commands = self.commands.as_ref().ok()?;
        commands
            .iter()
            .find(|cmd| {
                cmd.is_plain_z3()
                    || std::path::Path::new(&cmd.program)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .is_some_and(|stem| stem.eq_ignore_ascii_case("z3"))
            })
            .cloned()
    }

    /// Computes the timeout for a single CHC query, bounded by both `MAX_CHC_TIMEOUT` and the
    /// remaining run deadline.
    fn chc_query_timeout(&self, cx: &SymCx) -> Option<Duration> {
        let cap = self
            .timeout
            .filter(|&seconds| seconds > 0)
            .map(|seconds| Duration::from_secs(seconds.into()).min(MAX_CHC_TIMEOUT))
            .unwrap_or(MAX_CHC_TIMEOUT);
        match cx.deadline() {
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                Some(remaining.min(cap))
            }
            None => Some(cap),
        }
    }
}

/// Clause-local overflow/underflow guards extracted from explicit Solidity checks in one clause.
struct ClauseGuards {
    /// `Add(a, b)` expressions proven not to wrap `2^256` under this clause's constraints.
    no_overflow_adds: HashSet<SymExpr>,
    /// `(expr, factor)` pairs where `expr * factor < 2^256` is proven under this clause.
    no_overflow_const_muls: HashSet<(SymExpr, U256)>,
    /// Direct unsigned upper bounds `x <= hi` asserted in this clause.
    upper_bounds: HashMap<SymExpr, U256>,
    /// Direct order pairs `(small, large)` where `small <= large` is asserted in this clause.
    order_le: HashSet<(SymExpr, SymExpr)>,
}

impl ClauseGuards {
    fn from_constraints(constraints: &[SymBoolExpr]) -> Self {
        let mut guards = Self {
            no_overflow_adds: HashSet::default(),
            no_overflow_const_muls: HashSet::default(),
            upper_bounds: HashMap::default(),
            order_le: HashSet::default(),
        };
        let mut stack = constraints.iter().collect::<Vec<_>>();
        while let Some(constraint) = stack.pop() {
            match constraint.kind() {
                SymBoolExprKind::And(items) => stack.extend(items.iter()),
                SymBoolExprKind::Cmp(op, left, right) => guards.record_cmp(*op, left, right),
                SymBoolExprKind::Not(inner) => match inner.kind() {
                    SymBoolExprKind::Cmp(SymCmpOp::Ult, left, right) => {
                        guards.record_cmp(SymCmpOp::Uge, left, right);
                    }
                    SymBoolExprKind::Cmp(SymCmpOp::Ugt, left, right) => {
                        guards.record_cmp(SymCmpOp::Ule, left, right);
                    }
                    SymBoolExprKind::Cmp(SymCmpOp::Ule, left, right) => {
                        guards.record_cmp(SymCmpOp::Ugt, left, right);
                    }
                    SymBoolExprKind::Cmp(SymCmpOp::Uge, left, right) => {
                        guards.record_cmp(SymCmpOp::Ult, left, right);
                    }
                    _ => {}
                },
                SymBoolExprKind::Const(_) => {}
            }
        }
        guards
    }

    fn record_cmp(&mut self, op: SymCmpOp, left: &SymExpr, right: &SymExpr) {
        match op {
            SymCmpOp::Ult => {
                self.order_le.insert((left.clone(), right.clone()));
                if let Some(c) = right.as_const()
                    && !c.is_zero()
                {
                    self.record_upper_bound(left, c - U256::ONE);
                }
            }
            SymCmpOp::Ule => {
                self.order_le.insert((left.clone(), right.clone()));
                if let Some(c) = right.as_const() {
                    self.record_upper_bound(left, c);
                }
            }
            SymCmpOp::Ugt => self.record_cmp(SymCmpOp::Ult, right, left),
            SymCmpOp::Uge => {
                self.order_le.insert((right.clone(), left.clone()));
                // `Add(a, b) >= a` or `Add(a, b) >= b` is Solidity's checked-add guard.
                if let SymExprKind::BinOp(SymBinOp::Add, a, b) = left.kind()
                    && (right == a || right == b)
                {
                    self.no_overflow_adds.insert(left.clone());
                }
            }
            SymCmpOp::Eq => {
                // `UDiv(Mul(a, c), c) == a` or `Shr(Shl(a, k), k) == a` guards `a * c < 2^256`.
                self.record_mul_guard(left, right);
                self.record_mul_guard(right, left);
                if let Some(c) = right.as_const() {
                    self.record_upper_bound(left, c);
                } else if let Some(c) = left.as_const() {
                    self.record_upper_bound(right, c);
                }
            }
            SymCmpOp::Slt | SymCmpOp::Sgt => {}
        }
    }

    fn record_upper_bound(&mut self, expr: &SymExpr, hi: U256) {
        self.upper_bounds.entry(expr.clone()).and_modify(|cur| *cur = (*cur).min(hi)).or_insert(hi);
    }

    fn record_mul_guard(&mut self, div_expr: &SymExpr, orig: &SymExpr) {
        match div_expr.kind() {
            SymExprKind::BinOp(SymBinOp::UDiv, num, denom) => {
                if let Some(c) = denom.as_const()
                    && !c.is_zero()
                    && let SymExprKind::BinOp(SymBinOp::Mul, a, b) = num.kind()
                    && ((a == orig && b.as_const() == Some(c))
                        || (b == orig && a.as_const() == Some(c)))
                {
                    self.no_overflow_const_muls.insert((orig.clone(), c));
                }
            }
            SymExprKind::BinOp(SymBinOp::Shr, shifted, shift_r) => {
                if let Some(k) = shift_r.as_const().and_then(|v| usize::try_from(v).ok())
                    && k > 0
                    && k < 256
                    && let SymExprKind::BinOp(SymBinOp::Shl, base, shift_l) = shifted.kind()
                    && base == orig
                    && shift_l.as_const() == Some(U256::from(k))
                {
                    let factor = U256::ONE << k;
                    self.no_overflow_const_muls.insert((orig.clone(), factor));
                }
            }
            _ => {}
        }
    }

    fn add_no_overflow(&self, expr: &SymExpr, left: &SymExpr, right: &SymExpr) -> bool {
        if self.no_overflow_adds.contains(expr) {
            return true;
        }
        if let (Some(l_hi), Some(r_hi)) = (self.upper_bound(left), self.upper_bound(right))
            && l_hi.checked_add(r_hi).is_some()
        {
            return true;
        }
        false
    }

    fn sub_no_underflow(&self, left: &SymExpr, right: &SymExpr) -> bool {
        self.order_le.contains(&(right.clone(), left.clone()))
    }

    fn const_mul_no_overflow(&self, base: &SymExpr, factor: U256) -> bool {
        if factor.is_zero() || factor == U256::ONE {
            return true;
        }
        if self.no_overflow_const_muls.contains(&(base.clone(), factor)) {
            return true;
        }
        if let Some(hi) = self.upper_bound(base)
            && hi.checked_mul(factor).is_some()
        {
            return true;
        }
        false
    }

    fn upper_bound(&self, expr: &SymExpr) -> Option<U256> {
        expr.as_const().or_else(|| self.upper_bounds.get(expr).copied())
    }
}

/// Builds an SMT-LIB2 `(set-logic HORN)` script for `problem`, or `None` if unsupported.
fn build_chc_smt(problem: &ChcProblem, timeout: Option<Duration>) -> Option<String> {
    let state_set = problem.state_vars.iter().copied().collect::<HashSet<_>>();

    // Collect loop-invariant parameters from init and transition expressions.
    let mut param_set = SymbolicVars::default();
    let collect_from_expr = |param_set: &mut SymbolicVars, expr: &SymExpr| {
        let mut vars = SymbolicVars::default();
        expr.collect_eval_vars(&mut vars);
        for var in vars {
            if !state_set.contains(&var) {
                param_set.insert(var);
            }
        }
    };
    let collect_from_bool = |param_set: &mut SymbolicVars, expr: &SymBoolExpr| {
        let mut vars = SymbolicVars::default();
        expr.collect_vars(&mut vars);
        for var in vars {
            if !state_set.contains(&var) {
                param_set.insert(var);
            }
        }
    };

    for expr in &problem.init_values {
        collect_from_expr(&mut param_set, expr);
    }
    for cond in &problem.init_constraints {
        collect_from_bool(&mut param_set, cond);
    }
    for trans in &problem.transitions {
        if trans.next_values.len() != problem.state_vars.len() {
            return None;
        }
        for cond in &trans.constraints {
            collect_from_bool(&mut param_set, cond);
        }
        for expr in &trans.next_values {
            collect_from_expr(&mut param_set, expr);
        }
    }

    let mut param_vars = param_set.into_iter().collect::<Vec<_>>();
    param_vars.sort_by_key(|sym| sym.id().get());
    if param_vars.iter().any(|sym| sym.id().get() > problem.max_param_symbol_id) {
        return None;
    }
    let mut name_map = HashMap::<Symbol, String>::default();
    for (idx, &sym) in problem.state_vars.iter().enumerate() {
        name_map.insert(sym, format!("s_{idx}"));
    }
    for (idx, &sym) in param_vars.iter().enumerate() {
        name_map.insert(sym, format!("p_{idx}"));
    }

    let inv_arity = problem.state_vars.len() + param_vars.len();
    let mut out = String::new();
    if let Some(timeout) = timeout {
        let ms = timeout.as_millis().clamp(1, u128::from(u32::MAX)) as u32;
        let _ = writeln!(out, "(set-option :timeout {ms})");
    }
    out.push_str("(set-logic HORN)\n");
    out.push_str("(declare-fun Inv (");
    for idx in 0..inv_arity {
        if idx > 0 {
            out.push(' ');
        }
        out.push_str("Int");
    }
    out.push_str(") Bool)\n");

    let write_inv_app = |buf: &mut String, state_names: &[String], param_names: &[String]| {
        buf.push_str("(Inv");
        for name in state_names.iter().chain(param_names.iter()) {
            buf.push(' ');
            buf.push_str(name);
        }
        buf.push(')');
    };

    let state_names = (0..problem.state_vars.len()).map(|i| format!("s_{i}")).collect::<Vec<_>>();
    let next_names =
        (0..problem.state_vars.len()).map(|i| format!("s_next_{i}")).collect::<Vec<_>>();
    let param_names = (0..param_vars.len()).map(|i| format!("p_{i}")).collect::<Vec<_>>();

    // Init clause: Init(V, P) => Inv(V, P).
    {
        let guards = ClauseGuards::from_constraints(&problem.init_constraints);
        let encoder = ChcEncoder { names: &name_map, guards: &guards };
        let mut conjuncts = Vec::new();
        for name in state_names.iter().chain(param_names.iter()) {
            conjuncts.push(format!("(<= 0 {name}) (< {name} {WORD})"));
        }
        for cond in &problem.init_constraints {
            conjuncts.push(encoder.encode_top_constraint(cond)?);
        }
        for (idx, init_expr) in problem.init_values.iter().enumerate() {
            let encoded = encoder.encode_expr(init_expr, 0)?;
            conjuncts.push(format!("(= {} {encoded})", state_names[idx]));
        }
        out.push_str("(assert (forall (");
        for name in state_names.iter().chain(param_names.iter()) {
            let _ = write!(out, "({name} Int) ");
        }
        out.push_str(") (=> (and ");
        for c in &conjuncts {
            out.push_str(c);
            out.push(' ');
        }
        out.push_str(") ");
        write_inv_app(&mut out, &state_names, &param_names);
        out.push_str(")))\n");
    }

    // Transition clauses: Inv(V, P) && step_cond(V, P) && V' = next(V, P) => Inv(V', P).
    for trans in &problem.transitions {
        let guards = ClauseGuards::from_constraints(&trans.constraints);
        let encoder = ChcEncoder { names: &name_map, guards: &guards };
        let mut conjuncts = Vec::new();
        let mut inv_pre = String::new();
        write_inv_app(&mut inv_pre, &state_names, &param_names);
        conjuncts.push(inv_pre);
        for name in state_names.iter().chain(param_names.iter()).chain(next_names.iter()) {
            conjuncts.push(format!("(<= 0 {name}) (< {name} {WORD})"));
        }
        for cond in &trans.constraints {
            conjuncts.push(encoder.encode_top_constraint(cond)?);
        }
        for (idx, next_expr) in trans.next_values.iter().enumerate() {
            let encoded = encoder.encode_expr(next_expr, 0)?;
            conjuncts.push(format!("(= {} {encoded})", next_names[idx]));
        }
        out.push_str("(assert (forall (");
        for name in state_names.iter().chain(param_names.iter()).chain(next_names.iter()) {
            let _ = write!(out, "({name} Int) ");
        }
        out.push_str(") (=> (and ");
        for c in &conjuncts {
            out.push_str(c);
            out.push(' ');
        }
        out.push_str(") ");
        write_inv_app(&mut out, &next_names, &param_names);
        out.push_str(")))\n");
    }

    // Query clauses: Inv(V, P) && bad(V, P, aux) => false.
    for query in &problem.bad_queries {
        let mut local_names = name_map.clone();
        let mut aux_names = Vec::new();
        for cond in &query.constraints {
            let mut vars = SymbolicVars::default();
            cond.collect_vars(&mut vars);
            for var in vars {
                local_names.entry(var).or_insert_with(|| {
                    let aux = format!("a_{}", aux_names.len());
                    aux_names.push(aux.clone());
                    aux
                });
            }
        }
        let guards = ClauseGuards::from_constraints(&query.constraints);
        let encoder = ChcEncoder { names: &local_names, guards: &guards };
        let mut conjuncts = Vec::new();
        let mut inv_pre = String::new();
        write_inv_app(&mut inv_pre, &state_names, &param_names);
        conjuncts.push(inv_pre);
        for name in state_names.iter().chain(param_names.iter()).chain(aux_names.iter()) {
            conjuncts.push(format!("(<= 0 {name}) (< {name} {WORD})"));
        }
        for cond in &query.constraints {
            conjuncts.push(encoder.encode_top_constraint(cond)?);
        }
        out.push_str("(assert (forall (");
        for name in state_names.iter().chain(param_names.iter()).chain(aux_names.iter()) {
            let _ = write!(out, "({name} Int) ");
        }
        out.push_str(") (=> (and ");
        for c in &conjuncts {
            out.push_str(c);
            out.push(' ');
        }
        out.push_str(") false)))\n");
    }

    out.push_str("(check-sat)\n");
    Some(out)
}

struct ChcEncoder<'a> {
    names: &'a HashMap<Symbol, String>,
    guards: &'a ClauseGuards,
}

impl ChcEncoder<'_> {
    /// Encodes a top-level clause constraint, translating Solidity's wrapping overflow checks into
    /// clean linear integer inequalities whenever exact equivalence holds.
    fn encode_top_constraint(&self, expr: &SymBoolExpr) -> Option<String> {
        // `Not(Ult(Add(a, b), a))` or `Uge(Add(a, b), a)` <=> `a + b < 2^256`.
        match expr.kind() {
            SymBoolExprKind::Not(inner) => {
                if let SymBoolExprKind::Cmp(SymCmpOp::Ult, left, right) = inner.kind()
                    && let SymExprKind::BinOp(SymBinOp::Add, a, b) = left.kind()
                    && (right == a || right == b)
                {
                    let a_enc = self.encode_expr(a, 1)?;
                    let b_enc = self.encode_expr(b, 1)?;
                    return Some(format!("(< (+ {a_enc} {b_enc}) {WORD})"));
                }
            }
            SymBoolExprKind::Cmp(SymCmpOp::Uge, left, right) => {
                if let SymExprKind::BinOp(SymBinOp::Add, a, b) = left.kind()
                    && (right == a || right == b)
                {
                    let a_enc = self.encode_expr(a, 1)?;
                    let b_enc = self.encode_expr(b, 1)?;
                    return Some(format!("(< (+ {a_enc} {b_enc}) {WORD})"));
                }
            }
            SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right) => {
                if let Some(linear) = self
                    .encode_mul_overflow_guard(left, right)
                    .or_else(|| self.encode_mul_overflow_guard(right, left))
                {
                    return Some(linear);
                }
            }
            _ => {}
        }
        self.encode_bool(expr, 0)
    }

    fn encode_mul_overflow_guard(&self, div_expr: &SymExpr, orig: &SymExpr) -> Option<String> {
        match div_expr.kind() {
            SymExprKind::BinOp(SymBinOp::UDiv, num, denom) => {
                let c = denom.as_const().filter(|c| !c.is_zero())?;
                if let SymExprKind::BinOp(SymBinOp::Mul, a, b) = num.kind()
                    && ((a == orig && b.as_const() == Some(c))
                        || (b == orig && a.as_const() == Some(c)))
                {
                    let orig_enc = self.encode_expr(orig, 1)?;
                    return Some(format!("(< (* {orig_enc} {c}) {WORD})"));
                }
                None
            }
            SymExprKind::BinOp(SymBinOp::Shr, shifted, shift_r) => {
                let k = shift_r.as_const().and_then(|v| usize::try_from(v).ok())?;
                if k == 0 || k >= 256 {
                    return None;
                }
                if let SymExprKind::BinOp(SymBinOp::Shl, base, shift_l) = shifted.kind()
                    && base == orig
                    && shift_l.as_const() == Some(U256::from(k))
                {
                    let factor = U256::ONE << k;
                    let orig_enc = self.encode_expr(orig, 1)?;
                    return Some(format!("(< (* {orig_enc} {factor}) {WORD})"));
                }
                None
            }
            _ => None,
        }
    }

    fn encode_bool(&self, expr: &SymBoolExpr, depth: usize) -> Option<String> {
        if depth > MAX_CHC_EXPR_DEPTH {
            return None;
        }
        stacker::maybe_grow(EXPR_WALK_STACK_RED_ZONE, EXPR_WALK_STACK_GROWTH, || {
            match expr.kind() {
                SymBoolExprKind::Const(true) => Some("true".to_string()),
                SymBoolExprKind::Const(false) => Some("false".to_string()),
                SymBoolExprKind::Not(inner) => {
                    Some(format!("(not {})", self.encode_bool(inner, depth + 1)?))
                }
                SymBoolExprKind::And(items) => {
                    if items.is_empty() {
                        return Some("true".to_string());
                    }
                    let mut buf = String::from("(and");
                    for item in items.iter() {
                        buf.push(' ');
                        buf.push_str(&self.encode_bool(item, depth + 1)?);
                    }
                    buf.push(')');
                    Some(buf)
                }
                SymBoolExprKind::Cmp(op, left, right) => {
                    let l = self.encode_expr(left, depth + 1)?;
                    let r = self.encode_expr(right, depth + 1)?;
                    Some(match op {
                        SymCmpOp::Eq => format!("(= {l} {r})"),
                        SymCmpOp::Ult => format!("(< {l} {r})"),
                        SymCmpOp::Ule => format!("(<= {l} {r})"),
                        SymCmpOp::Ugt => format!("(> {l} {r})"),
                        SymCmpOp::Uge => format!("(>= {l} {r})"),
                        SymCmpOp::Slt => {
                            let ls = signed_int_term(&l);
                            let rs = signed_int_term(&r);
                            format!("(< {ls} {rs})")
                        }
                        SymCmpOp::Sgt => {
                            let ls = signed_int_term(&l);
                            let rs = signed_int_term(&r);
                            format!("(> {ls} {rs})")
                        }
                    })
                }
            }
        })
    }

    fn encode_expr(&self, expr: &SymExpr, depth: usize) -> Option<String> {
        if depth > MAX_CHC_EXPR_DEPTH {
            return None;
        }
        stacker::maybe_grow(EXPR_WALK_STACK_RED_ZONE, EXPR_WALK_STACK_GROWTH, || {
            match expr.kind() {
                SymExprKind::Const(value) => Some(value.to_string()),
                SymExprKind::Var(symbol) => self.names.get(symbol).cloned(),
                SymExprKind::GasLeft(_)
                | SymExprKind::Keccak { .. }
                | SymExprKind::Hash { .. }
                | SymExprKind::ArraySelect { .. } => None,
                SymExprKind::Not(inner) => {
                    let inner_enc = self.encode_expr(inner, depth + 1)?;
                    Some(format!("(- {} {inner_enc})", U256::MAX))
                }
                SymExprKind::Ite(cond, then_expr, else_expr) => {
                    let c = self.encode_bool(cond, depth + 1)?;
                    let t = self.encode_expr(then_expr, depth + 1)?;
                    let e = self.encode_expr(else_expr, depth + 1)?;
                    Some(format!("(ite {c} {t} {e})"))
                }
                SymExprKind::TernOp(..) => None,
                SymExprKind::BinOp(op, left, right) => {
                    self.encode_binop(expr, *op, left, right, depth + 1)
                }
            }
        })
    }

    fn encode_binop(
        &self,
        expr: &SymExpr,
        op: SymBinOp,
        left: &SymExpr,
        right: &SymExpr,
        depth: usize,
    ) -> Option<String> {
        match op {
            SymBinOp::Add => {
                let l = self.encode_expr(left, depth)?;
                let r = self.encode_expr(right, depth)?;
                if self.guards.add_no_overflow(expr, left, right) {
                    Some(format!("(+ {l} {r})"))
                } else {
                    Some(format!("(mod (+ {l} {r}) {WORD})"))
                }
            }
            SymBinOp::Sub => {
                let l = self.encode_expr(left, depth)?;
                let r = self.encode_expr(right, depth)?;
                if self.guards.sub_no_underflow(left, right) {
                    Some(format!("(- {l} {r})"))
                } else {
                    Some(format!("(mod (- {l} {r}) {WORD})"))
                }
            }
            SymBinOp::Mul => {
                // Only support multiplication when at least one operand is constant (linear for
                // Spacer) or general integer mul with exact mod.
                if let Some(c) = right.as_const() {
                    let l = self.encode_expr(left, depth)?;
                    return if self.guards.const_mul_no_overflow(left, c) {
                        Some(format!("(* {l} {c})"))
                    } else {
                        Some(format!("(mod (* {l} {c}) {WORD})"))
                    };
                }
                if let Some(c) = left.as_const() {
                    let r = self.encode_expr(right, depth)?;
                    return if self.guards.const_mul_no_overflow(right, c) {
                        Some(format!("(* {c} {r})"))
                    } else {
                        Some(format!("(mod (* {c} {r}) {WORD})"))
                    };
                }
                let l = self.encode_expr(left, depth)?;
                let r = self.encode_expr(right, depth)?;
                Some(format!("(mod (* {l} {r}) {WORD})"))
            }
            SymBinOp::UDiv => {
                let l = self.encode_expr(left, depth)?;
                if let Some(c) = right.as_const() {
                    if c.is_zero() {
                        return Some("0".to_string());
                    }
                    return Some(format!("(div {l} {c})"));
                }
                let r = self.encode_expr(right, depth)?;
                Some(format!("(ite (= {r} 0) 0 (div {l} {r}))"))
            }
            SymBinOp::URem => {
                let l = self.encode_expr(left, depth)?;
                if let Some(c) = right.as_const() {
                    if c.is_zero() {
                        return Some("0".to_string());
                    }
                    return Some(format!("(mod {l} {c})"));
                }
                let r = self.encode_expr(right, depth)?;
                Some(format!("(ite (= {r} 0) 0 (mod {l} {r}))"))
            }
            SymBinOp::Shl => {
                let shift = right.as_const().and_then(|v| usize::try_from(v).ok())?;
                if shift >= 256 {
                    return Some("0".to_string());
                }
                let factor = U256::ONE << shift;
                let l = self.encode_expr(left, depth)?;
                if self.guards.const_mul_no_overflow(left, factor) {
                    Some(format!("(* {l} {factor})"))
                } else {
                    Some(format!("(mod (* {l} {factor}) {WORD})"))
                }
            }
            SymBinOp::Shr => {
                let shift = right.as_const().and_then(|v| usize::try_from(v).ok())?;
                if shift >= 256 {
                    return Some("0".to_string());
                }
                let factor = U256::ONE << shift;
                let l = self.encode_expr(left, depth)?;
                Some(format!("(div {l} {factor})"))
            }
            SymBinOp::And => {
                // Support low-bit masks `x & (2^k - 1)` = `x mod 2^k`.
                let (base, mask) = match (left.as_const(), right.as_const()) {
                    (_, Some(mask)) => (left, mask),
                    (Some(mask), _) => (right, mask),
                    _ => return None,
                };
                if mask == U256::MAX {
                    return self.encode_expr(base, depth);
                }
                if mask.is_zero() {
                    return Some("0".to_string());
                }
                let modulus = mask.checked_add(U256::ONE)?;
                if modulus.is_power_of_two() {
                    let b = self.encode_expr(base, depth)?;
                    return Some(format!("(mod {b} {modulus})"));
                }
                None
            }
            SymBinOp::SDiv
            | SymBinOp::SRem
            | SymBinOp::Or
            | SymBinOp::Xor
            | SymBinOp::Sar
            | SymBinOp::MulHigh => None,
        }
    }
}

fn signed_int_term(term: &str) -> String {
    format!("(ite (< {term} {HALF}) {term} (- {term} {WORD}))")
}
