//! Integer (`QF_NIA`) encoding of solver queries.
//!
//! Each 256-bit word becomes an `Int` in `[0, 2^256)`. Wrapping operators reduce `mod 2^256`
//! unless height-inductive unsigned bounds extracted from direct query assertions prove they
//! cannot wrap, division and remainder by zero keep the SMT-LIB bit-vector results the bit-vector
//! writer emits unless the divisor is provably nonzero, and signed operators reinterpret words
//! through `ite`. Arithmetic over sign-extended values, as Solidity emits for `intN`, is written
//! over their signed values instead, where bounds show that it cannot wrap, so the solver never
//! reads a sign back from a word. The integer query is therefore satisfiable exactly when the
//! bit-vector query is, and a model of one is a model of the other.
//! Bitwise operators are encoded only when one operand is a constant mask or a `0`/`1` word, or
//! when the operands share no bit; any other bitwise operator, and shifts by a symbolic amount,
//! make the query unsupported, and it stays bit-vector only.

use super::*;
use crate::runtime::solver::normalize::SignedInterval;
use std::{cell::RefCell, collections::BTreeMap};

/// Returns whether a query has nonlinear arithmetic between symbolic words or divides by a
/// constant that is no power of two, the shapes that bit-blasting handles poorly and the integer
/// encoding targets.
pub(in crate::runtime::solver) fn has_nonlinear_arithmetic(constraints: &[SymBoolExpr]) -> bool {
    constraints.iter().any(|constraint| {
        constraint
            .visit_exprs(&mut |expr| match expr.kind() {
                SymExprKind::BinOp(SymBinOp::Mul | SymBinOp::MulHigh, left, right)
                    if left.as_const().is_none() && right.as_const().is_none() =>
                {
                    ControlFlow::Break(())
                }
                SymExprKind::BinOp(
                    SymBinOp::UDiv | SymBinOp::URem | SymBinOp::SDiv | SymBinOp::SRem,
                    _,
                    right,
                ) if right.as_const().is_none_or(|divisor| !divisor.is_power_of_two()) => {
                    ControlFlow::Break(())
                }
                SymExprKind::TernOp(..) => ControlFlow::Break(()),
                _ => ControlFlow::Continue(()),
            })
            .is_break()
    })
}

/// Writes the declarations and assertions of the integer encoding of `constraints`, or returns
/// why the query cannot be encoded.
pub(in crate::runtime::solver) fn write_int_query(
    cx: &SymCx,
    out: &mut String,
    vars: &SymbolicVars,
    constraints: &[SymBoolExpr],
    deadline: Option<Instant>,
) -> Result<(), &'static str> {
    let smt_deadline = SmtDeadline::new(deadline, 0);
    if smt_deadline.check_now().is_err() {
        return Err("timeout");
    }
    let plan = SmtCsePlan::try_new(constraints, HashMap::default(), &smt_deadline)
        .map_err(|_| "timeout")?;
    let bounds = IntBounds::from_constraints(constraints);
    let (lut_defs, luts) = collect_shared_const_luts(&plan);
    let writer = IntWriter {
        cx,
        plan: &plan,
        bounds,
        luts,
        next_let: Cell::new(0),
        depth: Cell::new(0),
        signed_views: RefCell::new(HashMap::default()),
        deadline: &smt_deadline,
    };
    let mut body = String::new();
    for def in lut_defs {
        let _ = writeln!(body, "{def}");
    }
    for (idx, binding) in plan.bindings.iter().enumerate() {
        if smt_deadline.check().is_err() {
            return Err("timeout");
        }
        match binding {
            SmtBinding::Expr(expr) => {
                // A compound view gets its own definition, so later terms refer to it by name
                // instead of repeating it, which would grow exponentially along shared `ite`
                // chains.
                let view = writer.signed_view_kind(expr)?.map(|view| {
                    if !view.term.starts_with('(') {
                        return view;
                    }
                    let _ = writeln!(body, "(define-fun __sym_signed_{idx} () Int {})", view.term);
                    SignedView { term: format!("__sym_signed_{idx}"), ..view }
                });
                writer.signed_views.borrow_mut().insert(expr.clone(), view);
                let term = writer.expr_kind(expr)?;
                let _ = writeln!(body, "(define-fun __sym_expr_{idx} () Int {term})");
            }
            SmtBinding::Bool(expr) => {
                let term = writer.bool_kind(expr)?;
                let _ = writeln!(body, "(define-fun __sym_bool_{idx} () Bool {term})");
            }
        }
    }
    for constraint in constraints {
        if smt_deadline.check().is_err() {
            return Err("timeout");
        }
        let _ = writeln!(body, "(assert {})", writer.bool(constraint)?);
    }
    for var in vars {
        let name = cx.symbol_name(*var);
        let _ = writeln!(out, "(declare-fun {name} () Int)");
        let _ = writeln!(out, "(assert (and (<= 0 {name}) (< {name} {WORD})))");
    }
    out.push_str(&body);
    Ok(())
}

/// `2^256`.
const WORD: &str = "115792089237316195423570985008687907853269984665640564039457584007913129639936";
/// `2^255`.
const HALF: &str = "57896044618658097711785492504343953926634992332820282019728792003956564819968";

/// Maximum unshared recursion depth accepted by [`IntWriter`] before falling back to bit-vectors.
///
/// Every level copies the text of its operands, so the work grows quadratically along deep unshared
/// arithmetic chains (such as `add(div(mul(v, y), 3), x)` repeated thousands of times); `2048`
/// still encodes ~680-step unshared chains.
const MAX_INT_EXPR_DEPTH: usize = 2048;

struct DepthGuard<'a>(&'a Cell<usize>);

impl Drop for DepthGuard<'_> {
    fn drop(&mut self) {
        self.0.set(self.0.get() - 1);
    }
}

struct IntWriter<'a> {
    cx: &'a SymCx,
    plan: &'a SmtCsePlan,
    bounds: IntBounds,
    luts: HashMap<SymExpr, (usize, SymExpr)>,
    next_let: Cell<usize>,
    depth: Cell<usize>,
    signed_views: RefCell<HashMap<SymExpr, Option<SignedView>>>,
    deadline: &'a SmtDeadline,
}

/// Height-inductive unsigned range and order facts extracted from direct query assertions.
///
/// Only direct comparisons on subexpressions are recorded (never inverted arithmetic), so every
/// elided `mod 2^256` or zero-divisor guard depends strictly on lower-height subexpressions whose
/// integer encodings already equal their 256-bit word values.
struct IntBounds {
    direct_bounds: HashMap<SymExpr, (U256, U256)>,
    order_le: HashSet<(SymExpr, SymExpr)>,
    /// Addend pairs in both orders whose sum an assertion `a <= ~b` or `a < ~b` keeps below
    /// `2^256`.
    sums_fit: HashSet<(SymExpr, SymExpr)>,
    intervals: RefCell<HashMap<SymExpr, (U256, U256)>>,
}

impl IntBounds {
    fn from_constraints(constraints: &[SymBoolExpr]) -> Self {
        let mut this = Self {
            direct_bounds: HashMap::default(),
            order_le: HashSet::default(),
            sums_fit: HashSet::default(),
            intervals: RefCell::new(HashMap::default()),
        };
        for constraint in constraints {
            this.record(constraint);
        }
        this
    }

    fn tighten(&mut self, expr: &SymExpr, lo: U256, hi: U256) {
        let entry = self.direct_bounds.entry(expr.clone()).or_insert((U256::ZERO, U256::MAX));
        entry.0 = entry.0.max(lo);
        entry.1 = entry.1.min(hi);
    }

    fn record_unsigned_cmp(&mut self, op: SymCmpOp, left: &SymExpr, right: &SymExpr) {
        if matches!(op, SymCmpOp::Ult | SymCmpOp::Ule)
            && let Some(addend) = right.complement_operand()
        {
            self.sums_fit.insert((left.clone(), addend.clone()));
            self.sums_fit.insert((addend.clone(), left.clone()));
        }
        match op {
            SymCmpOp::Eq => {
                if let Some(c) = right.as_const() {
                    self.tighten(left, c, c);
                } else if let Some(c) = left.as_const() {
                    self.tighten(right, c, c);
                }
            }
            SymCmpOp::Ult => {
                self.order_le.insert((left.clone(), right.clone()));
                if let Some(c) = right.as_const()
                    && !c.is_zero()
                {
                    self.tighten(left, U256::ZERO, c - U256::ONE);
                }
                if let Some(c) = left.as_const()
                    && c < U256::MAX
                {
                    self.tighten(right, c + U256::ONE, U256::MAX);
                }
            }
            SymCmpOp::Ule => {
                self.order_le.insert((left.clone(), right.clone()));
                if let Some(c) = right.as_const() {
                    self.tighten(left, U256::ZERO, c);
                }
                if let Some(c) = left.as_const() {
                    self.tighten(right, c, U256::MAX);
                }
            }
            SymCmpOp::Ugt => self.record_unsigned_cmp(SymCmpOp::Ult, right, left),
            SymCmpOp::Uge => self.record_unsigned_cmp(SymCmpOp::Ule, right, left),
            SymCmpOp::Slt | SymCmpOp::Sgt => {}
        }
    }

    fn record(&mut self, constraint: &SymBoolExpr) {
        let mut stack = vec![constraint];
        while let Some(current) = stack.pop() {
            match current.kind() {
                SymBoolExprKind::And(items) => stack.extend(items.iter()),
                SymBoolExprKind::Cmp(op, left, right) => {
                    self.record_unsigned_cmp(*op, left, right);
                }
                SymBoolExprKind::Not(inner) => match inner.kind() {
                    SymBoolExprKind::Cmp(SymCmpOp::Ult, left, right) => {
                        self.record_unsigned_cmp(SymCmpOp::Uge, left, right);
                    }
                    SymBoolExprKind::Cmp(SymCmpOp::Ugt, left, right) => {
                        self.record_unsigned_cmp(SymCmpOp::Ule, left, right);
                    }
                    SymBoolExprKind::Cmp(SymCmpOp::Ule, left, right) => {
                        self.record_unsigned_cmp(SymCmpOp::Ugt, left, right);
                    }
                    SymBoolExprKind::Cmp(SymCmpOp::Uge, left, right) => {
                        self.record_unsigned_cmp(SymCmpOp::Ult, left, right);
                    }
                    SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right) => {
                        if right.as_const().is_some_and(|c| c.is_zero()) {
                            self.tighten(left, U256::ONE, U256::MAX);
                        } else if left.as_const().is_some_and(|c| c.is_zero()) {
                            self.tighten(right, U256::ONE, U256::MAX);
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    }

    fn is_min_of(expr: &SymExpr, a: &SymExpr) -> bool {
        let SymExprKind::Ite(cond, then_e, else_e) = expr.kind() else { return false };
        (then_e == a && IntWriter::not_cond_implies_ge(cond, a, else_e))
            || (else_e == a && IntWriter::cond_implies_ge(cond, a, then_e))
    }

    fn sub_no_underflow(&self, left: &SymExpr, right: &SymExpr) -> bool {
        if self.order_le.contains(&(right.clone(), left.clone())) || Self::is_min_of(right, left) {
            return true;
        }
        let (l_min, _) = self.interval(left);
        let (_, r_max) = self.interval(right);
        l_min >= r_max
    }

    fn add_no_overflow(&self, left: &SymExpr, right: &SymExpr) -> bool {
        if self.sums_fit.contains(&(left.clone(), right.clone())) {
            return true;
        }
        let (_, l_max) = self.interval(left);
        let (_, r_max) = self.interval(right);
        l_max.checked_add(r_max).is_some()
    }

    fn mul_no_overflow(&self, left: &SymExpr, right: &SymExpr) -> bool {
        let (_, l_max) = self.interval(left);
        let (_, r_max) = self.interval(right);
        l_max.checked_mul(r_max).is_some()
    }

    fn push_interval_children<'a>(expr: &'a SymExpr, stack: &mut Vec<(&'a SymExpr, bool)>) {
        match expr.kind() {
            SymExprKind::Not(inner) => stack.push((inner, false)),
            SymExprKind::BinOp(
                SymBinOp::And
                | SymBinOp::Or
                | SymBinOp::Xor
                | SymBinOp::UDiv
                | SymBinOp::URem
                | SymBinOp::Add
                | SymBinOp::Sub
                | SymBinOp::Mul,
                left,
                right,
            ) => {
                stack.push((right, false));
                stack.push((left, false));
            }
            SymExprKind::BinOp(SymBinOp::Shr | SymBinOp::Shl, left, right)
                if right.as_const().is_some_and(|shift| shift < U256::from(256)) =>
            {
                stack.push((left, false));
            }
            SymExprKind::TernOp(SymTernOp::AddMod | SymTernOp::MulMod, _, _, modulus) => {
                stack.push((modulus, false));
            }
            SymExprKind::TernOp(SymTernOp::MulDiv, left, right, modulus) => {
                stack.push((modulus, false));
                stack.push((right, false));
                stack.push((left, false));
            }
            SymExprKind::Ite(cond, left, right) => {
                if let SymExprKind::BinOp(SymBinOp::Sub, l, r) = right.kind()
                    && IntWriter::not_cond_implies_ge(cond, l, r)
                {
                    stack.push((r, false));
                    stack.push((l, false));
                } else {
                    stack.push((right, false));
                }
                if let SymExprKind::BinOp(SymBinOp::Sub, l, r) = left.kind()
                    && IntWriter::cond_implies_ge(cond, l, r)
                {
                    stack.push((r, false));
                    stack.push((l, false));
                } else {
                    stack.push((left, false));
                }
            }
            _ => {}
        }
    }

    fn cached_interval(&self, expr: &SymExpr) -> (U256, U256) {
        self.intervals.borrow().get(expr).copied().unwrap_or((U256::ZERO, U256::MAX))
    }

    fn compute_interval_from_cached(&self, expr: &SymExpr) -> (U256, U256) {
        let (mut lo, mut hi) = match expr.kind() {
            SymExprKind::Const(v) => (*v, *v),
            SymExprKind::Not(inner) => {
                let (i_min, i_max) = self.cached_interval(inner);
                (U256::MAX - i_max, U256::MAX - i_min)
            }
            SymExprKind::BinOp(SymBinOp::And, left, right) => {
                let (_, l_max) = self.cached_interval(left);
                let (_, r_max) = self.cached_interval(right);
                (U256::ZERO, l_max.min(r_max))
            }
            SymExprKind::BinOp(op @ (SymBinOp::Or | SymBinOp::Xor), left, right) => {
                let (l_min, l_max) = self.cached_interval(left);
                let (r_min, r_max) = self.cached_interval(right);
                let min = if *op == SymBinOp::Or { l_min.max(r_min) } else { U256::ZERO };
                (min, mask_bits(U256::MAX, l_max.max(r_max).bit_len()))
            }
            SymExprKind::BinOp(SymBinOp::Shr, left, right) => {
                if let Some(shift) = right.as_const() {
                    if shift >= U256::from(256) {
                        (U256::ZERO, U256::ZERO)
                    } else {
                        let s = shift.to::<usize>();
                        let (l_min, l_max) = self.cached_interval(left);
                        (l_min >> s, l_max >> s)
                    }
                } else {
                    (U256::ZERO, U256::MAX)
                }
            }
            SymExprKind::BinOp(SymBinOp::Shl, left, right) => {
                if let Some(shift) = right.as_const() {
                    if shift >= U256::from(256) {
                        (U256::ZERO, U256::ZERO)
                    } else {
                        let s = shift.to::<usize>();
                        let (l_min, l_max) = self.cached_interval(left);
                        if l_max.leading_zeros() >= s {
                            (l_min << s, l_max << s)
                        } else {
                            (U256::ZERO, U256::MAX)
                        }
                    }
                } else {
                    (U256::ZERO, U256::MAX)
                }
            }
            SymExprKind::BinOp(SymBinOp::UDiv, left, right) => {
                let (l_min, l_max) = self.cached_interval(left);
                let (r_min, r_max) = self.cached_interval(right);
                if r_min.is_zero() {
                    (U256::ZERO, U256::MAX)
                } else {
                    (l_min / r_max, l_max / r_min)
                }
            }
            SymExprKind::BinOp(SymBinOp::URem, left, right) => {
                let (_, l_max) = self.cached_interval(left);
                let (r_min, r_max) = self.cached_interval(right);
                if r_min.is_zero() {
                    (U256::ZERO, l_max)
                } else {
                    (U256::ZERO, l_max.min(r_max - U256::ONE))
                }
            }
            SymExprKind::BinOp(SymBinOp::Add, left, right) => {
                let (l_min, l_max) = self.cached_interval(left);
                let (r_min, r_max) = self.cached_interval(right);
                if let Some(sum_max) = l_max.checked_add(r_max) {
                    (l_min + r_min, sum_max)
                } else {
                    (U256::ZERO, U256::MAX)
                }
            }
            SymExprKind::BinOp(SymBinOp::Sub, left, right) => {
                if self.sub_no_underflow(left, right) {
                    let (l_min, l_max) = self.cached_interval(left);
                    let (r_min, r_max) = self.cached_interval(right);
                    (l_min.saturating_sub(r_max), l_max.saturating_sub(r_min))
                } else {
                    (U256::ZERO, U256::MAX)
                }
            }
            SymExprKind::BinOp(SymBinOp::Mul, left, right) => {
                let (l_min, l_max) = self.cached_interval(left);
                let (r_min, r_max) = self.cached_interval(right);
                if let Some(prod_max) = l_max.checked_mul(r_max) {
                    (l_min * r_min, prod_max)
                } else {
                    (U256::ZERO, U256::MAX)
                }
            }
            SymExprKind::TernOp(SymTernOp::AddMod | SymTernOp::MulMod, _, _, modulus) => {
                let (m_min, m_max) = self.cached_interval(modulus);
                if m_min.is_zero() {
                    (U256::ZERO, U256::MAX)
                } else {
                    (U256::ZERO, m_max - U256::ONE)
                }
            }
            SymExprKind::TernOp(SymTernOp::MulDiv, left, right, modulus) => {
                let (m_min, m_max) = self.cached_interval(modulus);
                if m_min.is_zero() {
                    (U256::ZERO, U256::MAX)
                } else {
                    let (l_min, l_max) = self.cached_interval(left);
                    let (r_min, r_max) = self.cached_interval(right);
                    if let Some(prod_max) = l_max.checked_mul(r_max) {
                        ((l_min * r_min) / m_max, prod_max / m_min)
                    } else {
                        (U256::ZERO, U256::MAX)
                    }
                }
            }
            SymExprKind::Ite(cond, left, right) => {
                let (l_min, l_max) = if let SymExprKind::BinOp(SymBinOp::Sub, l, r) = left.kind()
                    && IntWriter::cond_implies_ge(cond, l, r)
                {
                    let (a_min, a_max) = self.cached_interval(l);
                    let (b_min, b_max) = self.cached_interval(r);
                    (a_min.saturating_sub(b_max), a_max.saturating_sub(b_min))
                } else {
                    self.cached_interval(left)
                };
                let (r_min, r_max) = if let SymExprKind::BinOp(SymBinOp::Sub, l, r) = right.kind()
                    && IntWriter::not_cond_implies_ge(cond, l, r)
                {
                    let (a_min, a_max) = self.cached_interval(l);
                    let (b_min, b_max) = self.cached_interval(r);
                    (a_min.saturating_sub(b_max), a_max.saturating_sub(b_min))
                } else {
                    self.cached_interval(right)
                };
                (l_min.min(r_min), l_max.max(r_max))
            }
            _ => (U256::ZERO, U256::MAX),
        };
        if let Some(&(d_lo, d_hi)) = self.direct_bounds.get(expr) {
            lo = lo.max(d_lo);
            hi = hi.min(d_hi);
        }
        // Keep the interval valid if direct constraints are contradictory (UNSAT query).
        if lo <= hi { (lo, hi) } else { (U256::ZERO, U256::MAX) }
    }

    fn interval(&self, root: &SymExpr) -> (U256, U256) {
        if let Some(&cached) = self.intervals.borrow().get(root) {
            return cached;
        }
        let mut stack = vec![(root, false)];
        while let Some((expr, visited)) = stack.pop() {
            if self.intervals.borrow().contains_key(expr) {
                continue;
            }
            if !visited {
                stack.push((expr, true));
                Self::push_interval_children(expr, &mut stack);
                continue;
            }
            let res = self.compute_interval_from_cached(expr);
            self.intervals.borrow_mut().insert(expr.clone(), res);
        }
        self.cached_interval(root)
    }
}

/// The two's-complement value of a word as an `Int` term.
#[derive(Clone)]
struct SignedView {
    term: String,
    /// Bounds of the value, which exclude `-2^255`, so signed division cannot overflow.
    range: SignedInterval,
    /// Whether the value depends on a sign extension, the only case where the word is written
    /// through the view.
    sign_extended: bool,
}

impl IntWriter<'_> {
    fn enter_depth(&self) -> Result<DepthGuard<'_>, &'static str> {
        if self.deadline.check().is_err() {
            return Err("timeout");
        }
        let depth = self.depth.get();
        if depth >= MAX_INT_EXPR_DEPTH {
            return Err("expression depth exceeds integer encoding limit");
        }
        self.depth.set(depth + 1);
        Ok(DepthGuard(&self.depth))
    }

    fn expr(&self, expr: &SymExpr) -> Result<String, &'static str> {
        if let Some(idx) = self.plan.expr_visits.get(expr).and_then(|visit| visit.binding) {
            return Ok(format!("__sym_expr_{idx}"));
        }
        ensure_sufficient_stack(|| self.expr_kind(expr))
    }

    fn expr_kind(&self, expr: &SymExpr) -> Result<String, &'static str> {
        let _guard = self.enter_depth()?;
        if let Some((lut_id, selector)) = self.luts.get(expr) {
            return Ok(format!("(__sym_lut_{lut_id} {})", self.expr(selector)?));
        }
        if matches!(
            expr.kind(),
            SymExprKind::Ite(..)
                | SymExprKind::BinOp(
                    SymBinOp::Add | SymBinOp::Sub | SymBinOp::Mul | SymBinOp::SDiv | SymBinOp::SRem,
                    ..
                )
        ) && let Some(view) = self.signed_view(expr)?
            && view.sign_extended
        {
            return self.word_of_signed(&view);
        }
        Ok(match expr.kind() {
            SymExprKind::Const(value) => value.to_string(),
            SymExprKind::Var(symbol)
            | SymExprKind::Keccak { name: symbol, .. }
            | SymExprKind::Hash { name: symbol, .. } => self.cx.symbol_name(*symbol).to_string(),
            SymExprKind::GasLeft(_) => return Err("gasleft"),
            SymExprKind::ArraySelect { .. } => return Err("array select"),
            SymExprKind::Not(value) => format!("(- {} {})", U256::MAX, self.expr(value)?),
            SymExprKind::BinOp(op, left, right) => self.binop(*op, left, right)?,
            SymExprKind::TernOp(op, left, right, modulus) => {
                self.ternop(*op, left, right, modulus)?
            }
            SymExprKind::Ite(cond, left, right) => self.ite(cond, left, right)?,
        })
    }

    fn ternop(
        &self,
        op: SymTernOp,
        left: &SymExpr,
        right: &SymExpr,
        modulus: &SymExpr,
    ) -> Result<String, &'static str> {
        let (a, b) = (self.expr(left)?, self.expr(right)?);
        let value = |m: &str| self.ternop_nonzero(op, left, right, &a, &b, m);
        if self.bounds.interval(modulus).0.is_zero() {
            self.with_lets(&[modulus], |[m]| Ok(format!("(ite (= {m} 0) 0 {})", value(&m))))
        } else {
            Ok(value(&self.expr(modulus)?))
        }
    }

    fn ite(
        &self,
        cond: &SymBoolExpr,
        left: &SymExpr,
        right: &SymExpr,
    ) -> Result<String, &'static str> {
        // `ite(x >= y, x - y, else)` and `ite(x < y, then, x - y)` never underflow in their
        // guarded arm.
        let then_term = if let SymExprKind::BinOp(SymBinOp::Sub, l, r) = left.kind()
            && !self.plan.expr_visits.get(left).is_some_and(|v| v.binding.is_some())
            && Self::cond_implies_ge(cond, l, r)
        {
            format!("(- {} {})", self.expr(l)?, self.expr(r)?)
        } else {
            self.expr(left)?
        };
        let else_term = if let SymExprKind::BinOp(SymBinOp::Sub, l, r) = right.kind()
            && !self.plan.expr_visits.get(right).is_some_and(|v| v.binding.is_some())
            && Self::not_cond_implies_ge(cond, l, r)
        {
            format!("(- {} {})", self.expr(l)?, self.expr(r)?)
        } else {
            self.expr(right)?
        };
        Ok(format!("(ite {} {} {})", self.bool(cond)?, then_term, else_term))
    }

    fn ternop_nonzero(
        &self,
        op: SymTernOp,
        left: &SymExpr,
        right: &SymExpr,
        a: &str,
        b: &str,
        m: &str,
    ) -> String {
        match op {
            SymTernOp::AddMod => format!("(mod (+ {a} {b}) {m})"),
            SymTernOp::MulMod => format!("(mod (* {a} {b}) {m})"),
            SymTernOp::MulDiv => {
                if self.bounds.mul_no_overflow(left, right) {
                    format!("(div (* {a} {b}) {m})")
                } else {
                    format!("(mod (div (* {a} {b}) {m}) {WORD})")
                }
            }
        }
    }

    fn cond_implies_ge(cond: &SymBoolExpr, left: &SymExpr, right: &SymExpr) -> bool {
        match cond.kind() {
            SymBoolExprKind::Cmp(SymCmpOp::Uge | SymCmpOp::Ugt, l, r) => l == left && r == right,
            SymBoolExprKind::Cmp(SymCmpOp::Ule | SymCmpOp::Ult, l, r) => l == right && r == left,
            SymBoolExprKind::Not(inner) => match inner.kind() {
                SymBoolExprKind::Cmp(SymCmpOp::Ult | SymCmpOp::Ule, l, r) => {
                    l == left && r == right
                }
                SymBoolExprKind::Cmp(SymCmpOp::Ugt | SymCmpOp::Uge, l, r) => {
                    l == right && r == left
                }
                _ => false,
            },
            _ => false,
        }
    }

    fn not_cond_implies_ge(cond: &SymBoolExpr, left: &SymExpr, right: &SymExpr) -> bool {
        match cond.kind() {
            SymBoolExprKind::Cmp(SymCmpOp::Ult | SymCmpOp::Ule, l, r) => l == left && r == right,
            SymBoolExprKind::Cmp(SymCmpOp::Ugt | SymCmpOp::Uge, l, r) => l == right && r == left,
            SymBoolExprKind::Not(inner) => Self::cond_implies_ge(inner, left, right),
            _ => false,
        }
    }

    fn binop(&self, op: SymBinOp, left: &SymExpr, right: &SymExpr) -> Result<String, &'static str> {
        Ok(match op {
            SymBinOp::Add => {
                if self.bounds.add_no_overflow(left, right) {
                    format!("(+ {} {})", self.expr(left)?, self.expr(right)?)
                } else if right.as_const() == Some(U256::MAX) {
                    let (min, _) = self.bounds.interval(left);
                    if min.is_zero() {
                        self.with_lets(&[left], |[a]| {
                            Ok(format!("(ite (= {a} 0) {} (- {a} 1))", U256::MAX))
                        })?
                    } else {
                        format!("(- {} 1)", self.expr(left)?)
                    }
                } else {
                    format!("(mod (+ {} {}) {WORD})", self.expr(left)?, self.expr(right)?)
                }
            }
            SymBinOp::Sub => {
                if self.bounds.sub_no_underflow(left, right) {
                    format!("(- {} {})", self.expr(left)?, self.expr(right)?)
                } else if right.as_const() == Some(U256::ONE) {
                    self.with_lets(&[left], |[a]| {
                        Ok(format!("(ite (= {a} 0) {} (- {a} 1))", U256::MAX))
                    })?
                } else {
                    format!("(mod (- {} {}) {WORD})", self.expr(left)?, self.expr(right)?)
                }
            }
            SymBinOp::Mul => {
                if self.bounds.mul_no_overflow(left, right) {
                    format!("(* {} {})", self.expr(left)?, self.expr(right)?)
                } else {
                    format!("(mod (* {} {}) {WORD})", self.expr(left)?, self.expr(right)?)
                }
            }
            SymBinOp::MulHigh => {
                format!("(div (* {} {}) {WORD})", self.expr(left)?, self.expr(right)?)
            }
            // A proven nonzero divisor needs no zero case for `UDiv`. For `URem`, only elide the
            // zero guard on nonzero constant divisors: dropping `(ite (= d 0) ...)` on symbolic
            // `URem` divisors causes z3 5.3.2 to return unknown on `(mod (* a b) d)`.
            SymBinOp::UDiv if !self.bounds.interval(right).0.is_zero() => {
                format!("(div {} {})", self.expr(left)?, self.expr(right)?)
            }
            SymBinOp::URem if right.as_const().is_some_and(|divisor| !divisor.is_zero()) => {
                format!("(mod {} {})", self.expr(left)?, self.expr(right)?)
            }
            SymBinOp::UDiv => {
                let a = self.expr(left)?;
                self.with_lets(&[right], |[b]| {
                    Ok(format!("(ite (= {b} 0) {} (div {a} {b}))", U256::MAX))
                })?
            }
            SymBinOp::URem => {
                let mut dividend = self.expr(left)?;
                // z3 5.1.0 often times out on the remainder of a bare product by a symbolic
                // divisor, so a product that cannot wrap keeps its redundant `mod 2^256` here.
                if let SymExprKind::BinOp(SymBinOp::Mul, a, b) = left.kind()
                    && self.bounds.mul_no_overflow(a, b)
                {
                    dividend = format!("(mod {dividend} {WORD})");
                }
                self.with_terms([dividend, self.expr(right)?], |[a, b]| {
                    Ok(format!("(ite (= {b} 0) {a} (mod {a} {b}))"))
                })?
            }
            SymBinOp::SDiv | SymBinOp::SRem => self.binop_signed_div_rem(op, left, right)?,
            SymBinOp::And | SymBinOp::Or | SymBinOp::Xor => self.binop_bitwise(op, left, right)?,
            SymBinOp::Shl | SymBinOp::Shr | SymBinOp::Sar => self.binop_shift(op, left, right)?,
        })
    }

    fn binop_signed_div_rem(
        &self,
        op: SymBinOp,
        left: &SymExpr,
        right: &SymExpr,
    ) -> Result<String, &'static str> {
        match op {
            SymBinOp::SDiv => self.with_lets(&[left, right], |[a, b]| {
                let (x, y) = (signed(&a), signed(&b));
                // Truncating division: `sign(x * y) * (|x| div |y|)`.
                let q = format!("(div (abs {x}) (abs {y}))");
                Ok(format!(
                    "(ite (= {b} 0) (ite (>= {a} {HALF}) 1 {}) (mod (ite (= (>= {a} {HALF}) (>= {b} {HALF})) {q} (- {q})) {WORD}))",
                    U256::MAX
                ))
            }),
            _ => self.with_lets(&[left, right], |[a, b]| {
                let (x, y) = (signed(&a), signed(&b));
                let r = format!("(mod (abs {x}) (abs {y}))");
                Ok(format!(
                    "(ite (= {b} 0) {a} (mod (ite (>= {a} {HALF}) (- {r}) {r}) {WORD}))"
                ))
            }),
        }
    }

    fn binop_bitwise(
        &self,
        op: SymBinOp,
        left: &SymExpr,
        right: &SymExpr,
    ) -> Result<String, &'static str> {
        if let Some(mask) = right.as_const().or_else(|| left.as_const()) {
            let other = if right.as_const().is_some() { left } else { right };
            return self.with_lets(&[other], |[x]| bitwise_const(op, &x, mask));
        }
        if self.is_bit(left) && self.is_bit(right) {
            return self.with_lets(&[left, right], |[a, b]| {
                Ok(match op {
                    SymBinOp::And => format!("(ite (= {a} 1) {b} 0)"),
                    SymBinOp::Or => format!("(ite (= {a} 1) 1 {b})"),
                    _ => format!("(ite (= {a} 1) (- 1 {b}) {b})"),
                })
            });
        }
        // `bit & y` and `bit | y` for a `0`/`1` word and any word `y`.
        for (bit, word) in [(left, right), (right, left)] {
            if self.is_bit(bit) {
                return self.with_lets(&[bit, word], |[a, y]| {
                    Ok(match op {
                        SymBinOp::And => format!("(ite (= {a} 1) (mod {y} 2) 0)"),
                        SymBinOp::Or => format!("(ite (= {a} 1) (+ {y} (- 1 (mod {y} 2))) {y})"),
                        _ => format!("(ite (= {a} 1) (+ {y} (- 1 (* 2 (mod {y} 2)))) {y})"),
                    })
                });
            }
        }
        // Without a common bit there is no carry, as in a word that shifts and `|` put together.
        for (high, low) in [(left, right), (right, left)] {
            if self.bounds.interval(low).1.bit_len() <= high.known_trailing_zeros() {
                return Ok(match op {
                    SymBinOp::And => "0".to_string(),
                    _ => format!("(+ {} {})", self.expr(left)?, self.expr(right)?),
                });
            }
        }
        Err("bitwise operator between symbolic words")
    }

    fn binop_shift(
        &self,
        op: SymBinOp,
        left: &SymExpr,
        right: &SymExpr,
    ) -> Result<String, &'static str> {
        let Some(shift) = right.as_const() else {
            return Err("symbolic shift");
        };
        let x = self.expr(left)?;
        if shift >= U256::from(256) {
            return Ok(match op {
                SymBinOp::Sar => format!("(ite (>= {x} {HALF}) {} 0)", U256::MAX),
                _ => "0".to_string(),
            });
        }
        let shift_usize = usize::try_from(shift).expect("checked shift");
        let factor = U256::ONE << shift_usize;
        Ok(match op {
            SymBinOp::Shl => {
                let (_, l_max) = self.bounds.interval(left);
                if l_max.leading_zeros() >= shift_usize {
                    format!("(* {x} {factor})")
                } else {
                    format!("(mod (* {x} {factor}) {WORD})")
                }
            }
            SymBinOp::Shr => format!("(div {x} {factor})"),
            // Integer `div` floors for a positive divisor, as an arithmetic shift does.
            _ => self.with_lets(&[left], |[x]| {
                Ok(format!("(mod (div {} {factor}) {WORD})", signed(&x)))
            })?,
        })
    }

    fn bool(&self, expr: &SymBoolExpr) -> Result<String, &'static str> {
        if let Some(idx) = self.plan.bool_visits.get(expr).and_then(|visit| visit.binding) {
            return Ok(format!("__sym_bool_{idx}"));
        }
        ensure_sufficient_stack(|| self.bool_kind(expr))
    }

    fn bool_kind(&self, expr: &SymBoolExpr) -> Result<String, &'static str> {
        let _guard = self.enter_depth()?;
        Ok(match expr.kind() {
            SymBoolExprKind::Const(value) => value.to_string(),
            SymBoolExprKind::Not(value) => format!("(not {})", self.bool(value)?),
            SymBoolExprKind::And(values) => {
                let terms = values
                    .iter()
                    .map(|value| self.bool(value).map(|term| format!(" {term}")))
                    .collect::<Result<String, _>>()?;
                format!("(and{terms})")
            }
            SymBoolExprKind::Cmp(
                op @ (SymCmpOp::Eq | SymCmpOp::Slt | SymCmpOp::Sgt),
                left,
                right,
            ) if let Some(a) = self.signed_view(left)?
                && let Some(b) = self.signed_view(right)?
                && (a.sign_extended || b.sign_extended) =>
            {
                let func = match op {
                    SymCmpOp::Eq => "=",
                    SymCmpOp::Slt => "<",
                    _ => ">",
                };
                format!("({func} {} {})", a.term, b.term)
            }
            SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right) => {
                // Solidity checked-multiplication guard: `y == 0 || (x * y) / y == x` is exact
                // `x * y < 2^256`, avoiding nonlinear `div`/`mod` over wide quotients.
                if let Some((x, y)) = match_checked_mul_or_zero_eq_zero(left, right) {
                    let (a, b) = (self.expr(&x)?, self.expr(&y)?);
                    return Ok(format!("(>= (* {a} {b}) {WORD})"));
                }
                if let Some((x, y, zero_yields_zero)) = match_mul_div_check(left, right) {
                    let (a, b) = (self.expr(x)?, self.expr(y)?);
                    return if !self.bounds.interval(y).0.is_zero() {
                        Ok(format!("(< (* {a} {b}) {WORD})"))
                    } else if zero_yields_zero {
                        self.with_terms([a, b], |[a, b]| {
                            Ok(format!(
                                "(and (or (= {a} 0) (not (= {b} 0))) (< (* {a} {b}) {WORD}))"
                            ))
                        })
                    } else {
                        self.with_terms([a, b], |[a, b]| {
                            Ok(format!(
                                "(ite (= {b} 0) (= {a} {}) (< (* {a} {b}) {WORD}))",
                                U256::MAX
                            ))
                        })
                    };
                }
                let (a, b) = (self.expr(left)?, self.expr(right)?);
                format!("(= {a} {b})")
            }
            SymBoolExprKind::Cmp(op, left, right) => {
                let (a, b) = (self.expr(left)?, self.expr(right)?);
                match op {
                    SymCmpOp::Eq => format!("(= {a} {b})"),
                    SymCmpOp::Ult => format!("(< {a} {b})"),
                    SymCmpOp::Ugt => format!("(> {a} {b})"),
                    SymCmpOp::Ule => format!("(<= {a} {b})"),
                    SymCmpOp::Uge => format!("(>= {a} {b})"),
                    // `a <s b` iff `a + 2^255 < b + 2^255` modulo `2^256`, a linear form.
                    SymCmpOp::Slt => format!("(< {} {})", flip_sign(&a), flip_sign(&b)),
                    SymCmpOp::Sgt => format!("(> {} {})", flip_sign(&a), flip_sign(&b)),
                }
            }
        })
    }

    /// Binds each operand that is neither a constant, a variable nor a binding to a fresh `let`
    /// name, so a term used several times in `body` is written once.
    fn with_lets<const N: usize>(
        &self,
        operands: &[&SymExpr; N],
        body: impl FnOnce([String; N]) -> Result<String, &'static str>,
    ) -> Result<String, &'static str> {
        let terms =
            operands.iter().map(|operand| self.expr(operand)).collect::<Result<Vec<_>, _>>()?;
        self.with_terms(terms.try_into().expect("one term per operand"), body)
    }

    /// Binds each compound term to a fresh `let` name, so a term used several times in `body` is
    /// written once.
    fn with_terms<const N: usize>(
        &self,
        terms: [String; N],
        body: impl FnOnce([String; N]) -> Result<String, &'static str>,
    ) -> Result<String, &'static str> {
        let mut pairs = Vec::new();
        let mut names = Vec::with_capacity(N);
        for term in terms {
            if term.starts_with('(') {
                let idx = self.next_let.get();
                self.next_let.set(idx + 1);
                let name = format!("__int_let_{idx}");
                pairs.push(format!("({name} {term})"));
                names.push(name);
            } else {
                names.push(term);
            }
        }
        let body = body(names.try_into().expect("one name per operand"))?;
        Ok(if pairs.is_empty() { body } else { format!("(let ({}) {body})", pairs.join(" ")) })
    }

    /// Returns whether `expr` is always `0` or `1`.
    fn is_bit(&self, expr: &SymExpr) -> bool {
        let mut stack = vec![expr];
        let mut seen = HashSet::new();
        while let Some(current) = stack.pop() {
            if !seen.insert(current) {
                continue;
            }
            match current.kind() {
                SymExprKind::Const(value) if *value <= U256::ONE => {}
                SymExprKind::BinOp(SymBinOp::And, _, mask)
                    if mask.as_const() == Some(U256::ONE) => {}
                SymExprKind::BinOp(SymBinOp::Shr, _, shift)
                    if shift.as_const() == Some(U256::from(255)) => {}
                SymExprKind::Ite(_, left, right)
                | SymExprKind::BinOp(SymBinOp::And | SymBinOp::Or | SymBinOp::Xor, left, right) => {
                    stack.push(left);
                    stack.push(right);
                }
                _ => return false,
            }
        }
        true
    }

    fn signed_view(&self, expr: &SymExpr) -> Result<Option<SignedView>, &'static str> {
        if let Some(view) = self.signed_views.borrow().get(expr) {
            return Ok(view.clone());
        }
        let _guard = self.enter_depth()?;
        let view = ensure_sufficient_stack(|| self.signed_view_kind(expr))?;
        self.signed_views.borrow_mut().insert(expr.clone(), view.clone());
        Ok(view)
    }

    /// Returns the signed value of `expr` when it is a constant, a sign extension, or an `ite`,
    /// sum, difference, product, signed quotient or signed remainder of such values whose bounds
    /// show that it does not wrap.
    fn signed_view_kind(&self, expr: &SymExpr) -> Result<Option<SignedView>, &'static str> {
        let view = |term: String, min: I256, max: I256, sign_extended: bool| {
            SignedInterval::new(min, max)
                .filter(|range| range.min > I256::MIN)
                .map(|range| SignedView { term, range, sign_extended })
        };
        Ok(match expr.kind() {
            SymExprKind::Const(value) => {
                let value = I256::from_raw(*value);
                let term = if value.is_negative() {
                    format!("(- {})", value.unsigned_abs())
                } else {
                    value.to_string()
                };
                view(term, value, value, false)
            }
            SymExprKind::Ite(..) if let Some((value, sign_bit)) = sign_extension_operands(expr) => {
                // `2^256` is a multiple of `2 * sign_bit`, so the view stands in for the word.
                let x = match self.signed_view(value)? {
                    Some(value) => value.term,
                    None => self.expr(value)?,
                };
                let half = I256::from_raw(sign_bit);
                let term = format!("(- (mod (+ {x} {sign_bit}) {}) {sign_bit})", sign_bit << 1);
                view(term, -half, half - I256::ONE, true)
            }
            SymExprKind::Ite(cond, left, right) => {
                let (Some(a), Some(b)) = (self.signed_view(left)?, self.signed_view(right)?) else {
                    return Ok(None);
                };
                let term = format!("(ite {} {} {})", self.bool(cond)?, a.term, b.term);
                let (min, max) = (a.range.min.min(b.range.min), a.range.max.max(b.range.max));
                view(term, min, max, a.sign_extended || b.sign_extended)
            }
            SymExprKind::BinOp(
                op @ (SymBinOp::Add
                | SymBinOp::Sub
                | SymBinOp::Mul
                | SymBinOp::SDiv
                | SymBinOp::SRem),
                left,
                right,
            ) => {
                let (Some(a), Some(b)) = (self.signed_view(left)?, self.signed_view(right)?) else {
                    return Ok(None);
                };
                let (ra, rb) = (a.range, b.range);
                let range = match op {
                    SymBinOp::Add => ra.min.checked_add(rb.min).zip(ra.max.checked_add(rb.max)),
                    SymBinOp::Sub => ra.min.checked_sub(rb.max).zip(ra.max.checked_sub(rb.min)),
                    SymBinOp::Mul => ra.checked_mul(rb).map(|range| (range.min, range.max)),
                    // A zero divisor gives `1` or `-1`.
                    SymBinOp::SDiv => {
                        let bound = ra.min.abs().max(ra.max.abs()).max(I256::ONE);
                        Some((-bound, bound))
                    }
                    _ => Some((ra.min.min(I256::ZERO), ra.max.max(I256::ZERO))),
                };
                let Some((min, max)) = range else { return Ok(None) };
                let term = self.with_terms([a.term, b.term], |[a, b]| {
                    Ok(match op {
                        SymBinOp::Add => format!("(+ {a} {b})"),
                        SymBinOp::Sub => format!("(- {a} {b})"),
                        SymBinOp::Mul => format!("(* {a} {b})"),
                        // Truncating division, with the SMT-LIB results for a zero divisor.
                        SymBinOp::SDiv => {
                            let q = format!("(div (abs {a}) (abs {b}))");
                            format!(
                                "(ite (= {b} 0) (ite (< {a} 0) 1 (- 1)) (ite (= (< {a} 0) (< {b} 0)) {q} (- {q})))"
                            )
                        }
                        _ => {
                            let r = format!("(mod (abs {a}) (abs {b}))");
                            format!("(ite (= {b} 0) {a} (ite (< {a} 0) (- {r}) {r}))")
                        }
                    })
                })?;
                view(term, min, max, a.sign_extended || b.sign_extended)
            }
            _ => None,
        })
    }

    /// Returns the word of a signed value.
    fn word_of_signed(&self, view: &SignedView) -> Result<String, &'static str> {
        if !view.range.min.is_negative() {
            return Ok(view.term.clone());
        }
        self.with_terms([view.term.clone()], |[s]| {
            Ok(format!("(ite (< {s} 0) (+ {s} {WORD}) {s})"))
        })
    }
}

/// Reinterprets a word in `[0, 2^256)` as a two's-complement integer.
fn signed(word: &str) -> String {
    format!("(ite (>= {word} {HALF}) (- {word} {WORD}) {word})")
}

/// Returns `(word + 2^255) mod 2^256`, which orders words as signed integers.
fn flip_sign(word: &str) -> String {
    format!("(mod (+ {word} {HALF}) {WORD})")
}

/// Writes `x op mask` for a constant `mask`, as a sum over the runs of one bits it keeps.
fn bitwise_const(op: SymBinOp, x: &str, mask: U256) -> Result<String, &'static str> {
    let and = and_const(x, mask)?;
    Ok(match op {
        SymBinOp::And => and,
        // `x | c = x + c - (x & c)`.
        SymBinOp::Or => format!("(- (+ {x} {mask}) {and})"),
        // `x ^ c = x + c - 2 (x & c)`.
        _ => format!("(- (+ {x} {mask}) (* 2 {and}))"),
    })
}

fn and_const(x: &str, mask: U256) -> Result<String, &'static str> {
    if mask.is_zero() {
        return Ok("0".to_string());
    }
    let mut terms = Vec::new();
    let mut bit = 0usize;
    while bit < 256 {
        if !mask.bit(bit) {
            bit += 1;
            continue;
        }
        let start = bit;
        while bit < 256 && mask.bit(bit) {
            bit += 1;
        }
        let shifted =
            if start == 0 { x.to_string() } else { format!("(div {x} {})", U256::ONE << start) };
        let run = if bit < 256 {
            format!("(mod {shifted} {})", U256::ONE << (bit - start))
        } else {
            shifted
        };
        terms.push(if start == 0 { run } else { format!("(* {run} {})", U256::ONE << start) });
    }
    if terms.len() > 16 {
        return Err("bit mask with many runs");
    }
    Ok(if terms.len() == 1 { terms.pop().unwrap() } else { format!("(+ {})", terms.join(" ")) })
}

/// Minimum number of entries in a constant-lookup ITE chain before deduplicating repeated tables
/// into a shared `(define-fun __sym_lut_N ((__k Int)) Int ...)`.
const MIN_SHARED_LUT_ENTRIES: usize = 16;

/// Matches a sequential constant-lookup ITE chain starting at key `0`:
/// `ite(k == 0, v_0, ite(k == 1, v_1, ..., v_n))`.
fn match_const_lut(expr: &SymExpr) -> Option<(SymExpr, Vec<U256>)> {
    let mut cur = expr;
    let mut selector: Option<&SymExpr> = None;
    let mut table = Vec::new();
    let mut expected_key = 0u64;
    while let SymExprKind::Ite(cond, then_expr, else_expr) = cur.kind()
        && let SymBoolExprKind::Cmp(SymCmpOp::Eq, left, right) = cond.kind()
        && let Some((key_expr, key_const)) =
            right.as_const().map(|c| (left, c)).or_else(|| left.as_const().map(|c| (right, c)))
        && key_const == U256::from(expected_key)
        && let Some(val) = then_expr.as_const()
        && selector.is_none_or(|sel| sel == key_expr)
    {
        selector = Some(key_expr);
        table.push(val);
        expected_key = expected_key.checked_add(1)?;
        cur = else_expr;
    }
    if table.len() < MIN_SHARED_LUT_ENTRIES {
        return None;
    }
    let default_val = cur.as_const()?;
    table.push(default_val);
    Some((selector?.clone(), table))
}

/// Collects constant-lookup ITE chains whose exact table appears for two or more distinct
/// expressions in `plan`, returning shared `(define-fun __sym_lut_N ...)` definitions and a map
/// from each root `SymExpr` to `(lut_id, selector_expr)`.
fn collect_shared_const_luts(
    plan: &SmtCsePlan,
) -> (Vec<String>, HashMap<SymExpr, (usize, SymExpr)>) {
    let mut by_table: BTreeMap<Vec<U256>, Vec<(SymExpr, SymExpr)>> = BTreeMap::new();
    for expr in plan.expr_visits.keys() {
        if let Some((selector, table)) = match_const_lut(expr) {
            by_table.entry(table).or_default().push((expr.clone(), selector));
        }
    }
    let mut defs = Vec::new();
    let mut lut_map = HashMap::default();
    for (table, roots) in by_table {
        if roots.len() < 2 {
            continue;
        }
        let id = defs.len();
        let mut def = format!("(define-fun __sym_lut_{id} ((__k Int)) Int ");
        let last = table.len() - 1;
        for (idx, val) in table[..last].iter().enumerate() {
            let _ = write!(def, "(ite (= __k {idx}) {val} ");
        }
        let _ = write!(def, "{}", table[last]);
        for _ in 0..last {
            def.push(')');
        }
        def.push(')');
        defs.push(def);
        for (root, selector) in roots {
            lut_map.insert(root, (id, selector));
        }
    }
    (defs, lut_map)
}

/// Matches `((x * y) u/ y) == x` or `ite(y == 0, 0, (x * y) u/ y) == x` (in either operand order).
///
/// Returns `(x, y, zero_yields_zero)`.
fn match_mul_div_check<'a>(
    left: &'a SymExpr,
    right: &'a SymExpr,
) -> Option<(&'a SymExpr, &'a SymExpr, bool)> {
    match_mul_div_check_ordered(left, right).or_else(|| match_mul_div_check_ordered(right, left))
}

fn match_mul_div_check_ordered<'a>(
    x: &'a SymExpr,
    rhs: &'a SymExpr,
) -> Option<(&'a SymExpr, &'a SymExpr, bool)> {
    let (div_expr, guarded_zero_operand) = match rhs.kind() {
        SymExprKind::Ite(cond, then_expr, else_expr) => {
            if then_expr.as_const().is_some_and(|c| c.is_zero())
                && let Some(zero_op) = cond.zero_check_operand()
            {
                (else_expr, Some(zero_op))
            } else if else_expr.as_const().is_some_and(|c| c.is_zero())
                && let SymBoolExprKind::Not(inner) = cond.kind()
                && let Some(zero_op) = inner.zero_check_operand()
            {
                (then_expr, Some(zero_op))
            } else {
                return None;
            }
        }
        _ => (rhs, None),
    };
    let SymExprKind::BinOp(SymBinOp::UDiv, mul_expr, denom) = div_expr.kind() else {
        return None;
    };
    if let Some(zero_op) = guarded_zero_operand
        && zero_op != denom
    {
        return None;
    }
    let SymExprKind::BinOp(SymBinOp::Mul, a, b) = mul_expr.kind() else {
        return None;
    };
    let matches_operands = (a == x && b == denom) || (b == x && a == denom);
    matches_operands.then_some((x, denom, guarded_zero_operand.is_some()))
}

/// Matches Solidity's checked-multiplication assertion `((y == 0) | ((x * y) / y == x)) == 0`,
/// returning `(x, y)` so the caller can emit `(>= (* x y) 2^256)` directly.
fn match_checked_mul_or_zero_eq_zero(
    left: &SymExpr,
    right: &SymExpr,
) -> Option<(SymExpr, SymExpr)> {
    let or_expr = if right.as_const().is_some_and(|c| c.is_zero()) {
        left
    } else if left.as_const().is_some_and(|c| c.is_zero()) {
        right
    } else {
        return None;
    };
    let SymExprKind::BinOp(SymBinOp::Or, a, b) = or_expr.kind() else {
        return None;
    };
    let (ca, cb) = (a.bool_word_condition()?, b.bool_word_condition()?);
    for (zero_cond, div_cond) in [(&ca, &cb), (&cb, &ca)] {
        let Some(y_zero) = zero_cond.zero_check_operand() else {
            continue;
        };
        let SymBoolExprKind::Cmp(SymCmpOp::Eq, lhs, rhs) = div_cond.kind() else {
            continue;
        };
        if let Some((x, y, _)) = match_mul_div_check(lhs, rhs)
            && y == y_zero
        {
            return Some((x.clone(), y.clone()));
        }
    }
    None
}

#[cfg(test)]
mod tests;
