//! Query-level SMT-LIB assertion emission with common-subexpression bindings.

use super::{
    normalize::{ConstraintContext, literal_order},
    *,
};
use std::cell::Cell;

mod int;

pub(super) use int::{has_nonlinear_arithmetic, write_int_query};

/// Lightweight periodic wall-clock deadline checker for SMT-LIB query construction.
pub(super) struct SmtDeadline {
    deadline: Option<Instant>,
    timeout_secs: u32,
    checks: Cell<u32>,
}

impl SmtDeadline {
    pub(super) const fn new(deadline: Option<Instant>, timeout_secs: u32) -> Self {
        Self { deadline, timeout_secs, checks: Cell::new(0) }
    }

    #[cfg(test)]
    pub(super) const fn none() -> Self {
        Self::new(None, 0)
    }

    pub(super) fn check(&self) -> Result<(), SymbolicError> {
        let Some(deadline) = self.deadline else {
            return Ok(());
        };
        let next = self.checks.get().wrapping_add(1);
        self.checks.set(next);
        if (next & 63) == 0 && Instant::now() >= deadline {
            return Err(SymbolicError::Timeout(self.timeout_secs));
        }
        Ok(())
    }

    pub(super) fn check_now(&self) -> Result<(), SymbolicError> {
        if self.deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(SymbolicError::Timeout(self.timeout_secs));
        }
        Ok(())
    }
}

/// Maximum number of nodes visited to recognize a selected power of two. `2 ** e` for an exponent
/// of up to 256 has 513.
const MAX_SELECTED_POWER_VISITS: usize = 1024;

pub(super) fn write_smt_assertions(
    cx: &SymCx,
    out: &mut String,
    vars: &SymbolicVars,
    constraints: &[SymBoolExpr],
    deadline: Option<Instant>,
    timeout_secs: u32,
) -> Result<(), SymbolicError> {
    if constraints.iter().any(SymBoolExpr::contains_gasleft) {
        return Err(SymbolicError::Unsupported("GAS/gasleft() not modeled"));
    }

    let smt_deadline = SmtDeadline::new(deadline, timeout_secs);
    smt_deadline.check_now()?;
    let narrow_symbols = narrow_symbol_widths(constraints);
    let narrow = narrow_division_widths(constraints, &smt_deadline)?;
    let plan = SmtCsePlan::try_new(constraints, narrow, &smt_deadline)?;
    let writer = SmtCseWriter { cx, plan: &plan, narrow_symbols: &narrow_symbols };
    // declare symbol_0
    // ...
    // declare symbol_n
    // define binding_0 = term_0
    // ...
    // define binding_n = term_n
    // assert constraint_0
    // ...
    // assert constraint_n
    for var in vars {
        let name = cx.symbol_name(*var);
        let width = narrow_symbols.get(var).unwrap_or(&256);
        let _ = writeln!(out, "(declare-fun {name} () (_ BitVec {width}))");
    }
    for (idx, binding) in plan.bindings.iter().enumerate() {
        smt_deadline.check()?;
        out.push_str("(define-fun ");
        binding.write_definition_header(out, idx);
        match binding {
            SmtBinding::Expr(expr) => writer.write_expr_kind(out, expr),
            SmtBinding::Bool(expr) => writer.write_bool_kind(out, expr),
        }
        out.push_str(")\n");
    }
    for constraint in constraints {
        smt_deadline.check()?;
        out.push_str("(assert ");
        writer.write_bool(out, constraint);
        out.push_str(")\n");
    }
    smt_deadline.check_now()?;
    Ok(())
}

#[derive(Default)]
struct SmtCseVisit {
    count: usize,
    binding: Option<usize>,
    collected: bool,
}

impl SmtCseVisit {
    /// Records a visit in the counting or binding pass and returns whether it is the first one.
    const fn first(&mut self, bind: bool) -> bool {
        if bind {
            !std::mem::replace(&mut self.collected, true)
        } else {
            self.count += 1;
            self.count == 1
        }
    }
}

struct SmtCsePlan {
    expr_visits: HashMap<SymExpr, SmtCseVisit>,
    bool_visits: HashMap<SymBoolExpr, SmtCseVisit>,
    bindings: Vec<SmtBinding>,
    narrow_divisions: HashMap<SymExpr, usize>,
}

impl SmtCsePlan {
    #[cfg(test)]
    fn new(constraints: &[SymBoolExpr], narrow_divisions: HashMap<SymExpr, usize>) -> Self {
        Self::try_new(constraints, narrow_divisions, &SmtDeadline::none())
            .expect("unbounded SmtCsePlan cannot time out")
    }

    fn try_new(
        constraints: &[SymBoolExpr],
        narrow_divisions: HashMap<SymExpr, usize>,
        deadline: &SmtDeadline,
    ) -> Result<Self, SymbolicError> {
        let mut plan = Self {
            expr_visits: HashMap::default(),
            bool_visits: HashMap::default(),
            bindings: Vec::new(),
            narrow_divisions,
        };
        for bind in [false, true] {
            for constraint in constraints {
                plan.walk_bool(constraint, bind, deadline)?;
            }
        }
        Ok(plan)
    }

    /// Walks `expr` once per pass: the counting pass counts its occurrences, and the binding pass
    /// binds each repeated one after its operands, so definitions precede their uses.
    fn walk_expr(
        &mut self,
        expr: &SymExpr,
        bind: bool,
        deadline: &SmtDeadline,
    ) -> Result<(), SymbolicError> {
        deadline.check()?;
        if !self.expr_visits.entry(expr.clone()).or_default().first(bind) {
            return Ok(());
        }
        ensure_sufficient_stack(|| -> Result<(), SymbolicError> {
            match expr.kind() {
                SymExprKind::Const(_)
                | SymExprKind::Var(_)
                | SymExprKind::GasLeft(_)
                | SymExprKind::Keccak { .. }
                | SymExprKind::Hash { .. } => {}
                SymExprKind::ArraySelect { index, .. } => self.walk_expr(index, bind, deadline)?,
                SymExprKind::Not(value) => self.walk_expr(value, bind, deadline)?,
                SymExprKind::BinOp(op, left, right) => {
                    self.walk_expr(left, bind, deadline)?;
                    self.walk_expr(right, bind, deadline)?;
                    // Narrow unsigned division emits the divisor again for its zero case.
                    if *op == SymBinOp::UDiv && self.narrow_divisions.contains_key(expr) {
                        self.walk_expr(right, bind, deadline)?;
                    }
                }
                SymExprKind::TernOp(_, left, right, modulus) => {
                    self.walk_expr(modulus, bind, deadline)?;
                    self.walk_expr(left, bind, deadline)?;
                    self.walk_expr(right, bind, deadline)?;
                    self.walk_expr(modulus, bind, deadline)?;
                }
                SymExprKind::Ite(cond, left, right) => {
                    self.walk_bool(cond, bind, deadline)?;
                    self.walk_expr(left, bind, deadline)?;
                    self.walk_expr(right, bind, deadline)?;
                }
            }
            Ok(())
        })?;
        if bind
            && Self::expr_can_bind(expr)
            && let Some(visit) = self.expr_visits.get_mut(expr)
            && visit.count > 1
        {
            visit.binding = Some(self.bindings.len());
            self.bindings.push(SmtBinding::Expr(expr.clone()));
        }
        Ok(())
    }

    fn walk_bool(
        &mut self,
        expr: &SymBoolExpr,
        bind: bool,
        deadline: &SmtDeadline,
    ) -> Result<(), SymbolicError> {
        deadline.check()?;
        if !self.bool_visits.entry(expr.clone()).or_default().first(bind) {
            return Ok(());
        }
        ensure_sufficient_stack(|| -> Result<(), SymbolicError> {
            match expr.kind() {
                SymBoolExprKind::Const(_) => {}
                SymBoolExprKind::Not(value) => self.walk_bool(value, bind, deadline)?,
                SymBoolExprKind::And(values) => {
                    for value in values.iter() {
                        self.walk_bool(value, bind, deadline)?;
                    }
                }
                SymBoolExprKind::Cmp(_, left, right) => {
                    self.walk_expr(left, bind, deadline)?;
                    self.walk_expr(right, bind, deadline)?;
                }
            }
            Ok(())
        })?;
        if bind
            && expr.as_const().is_none()
            && let Some(visit) = self.bool_visits.get_mut(expr)
            && visit.count > 1
        {
            visit.binding = Some(self.bindings.len());
            self.bindings.push(SmtBinding::Bool(expr.clone()));
        }
        Ok(())
    }

    fn expr_can_bind(expr: &SymExpr) -> bool {
        !matches!(
            expr.kind(),
            SymExprKind::Const(_)
                | SymExprKind::Var(_)
                | SymExprKind::GasLeft(_)
                | SymExprKind::Keccak { .. }
                | SymExprKind::Hash { .. }
        )
    }
}

enum SmtBinding {
    Expr(SymExpr),
    Bool(SymBoolExpr),
}

impl SmtBinding {
    fn write_definition_header(&self, out: &mut String, idx: usize) {
        let _ = match self {
            Self::Expr(_) => write!(out, "__sym_expr_{idx} () (_ BitVec 256) "),
            Self::Bool(_) => write!(out, "__sym_bool_{idx} () Bool "),
        };
    }
}

struct SmtCseWriter<'a> {
    cx: &'a SymCx,
    plan: &'a SmtCsePlan,
    narrow_symbols: &'a HashMap<Symbol, usize>,
}

impl SmtCseWriter<'_> {
    fn write_expr(&self, out: &mut String, expr: &SymExpr) {
        if let Some(idx) = self.plan.expr_visits.get(expr).and_then(|visit| visit.binding) {
            let _ = write!(out, "__sym_expr_{idx}");
            return;
        }
        ensure_sufficient_stack(|| self.write_expr_kind(out, expr));
    }

    fn write_expr_kind(&self, out: &mut String, expr: &SymExpr) {
        match expr.kind() {
            SymExprKind::Const(value) => {
                let _ = write!(out, "(_ bv{value} 256)");
            }
            SymExprKind::Var(symbol)
            | SymExprKind::GasLeft(symbol)
            | SymExprKind::Keccak { name: symbol, .. }
            | SymExprKind::Hash { name: symbol, .. } => {
                let name = self.cx.symbol_name(*symbol);
                if let Some(width) = self.narrow_symbols.get(symbol) {
                    let _ = write!(out, "((_ zero_extend {}) {name})", 256 - width);
                } else {
                    out.push_str(name);
                }
            }
            SymExprKind::ArraySelect { array, index, is_byte } => {
                let name = self.cx.symbol_name(*array);
                if *is_byte {
                    out.push_str("((_ zero_extend 248) (select ");
                    out.push_str(name);
                    out.push(' ');
                    self.write_expr(out, index);
                    out.push_str("))");
                } else {
                    out.push_str("(select ");
                    out.push_str(name);
                    out.push(' ');
                    self.write_expr(out, index);
                    out.push(')');
                }
            }
            SymExprKind::Not(value) => {
                out.push_str("(bvnot ");
                self.write_expr(out, value);
                out.push(')');
            }
            SymExprKind::BinOp(op, left, right) => {
                if let Some(width) = self.plan.narrow_divisions.get(expr) {
                    self.write_narrow_division(out, *op, left, right, *width);
                    return;
                }
                if *op == SymBinOp::UDiv && selects_power_of_two(right) {
                    out.push_str("(bvlshr ");
                    self.write_expr(out, left);
                    out.push(' ');
                    self.write_selected_exponent(out, right);
                    out.push(')');
                    return;
                }
                if *op == SymBinOp::MulHigh {
                    out.push_str("((_ extract 511 256) (bvmul ((_ zero_extend 256) ");
                    self.write_expr(out, left);
                    out.push_str(") ((_ zero_extend 256) ");
                    self.write_expr(out, right);
                    out.push_str(")))");
                    return;
                }
                let _ = write!(out, "({} ", op.smt());
                self.write_expr(out, left);
                out.push(' ');
                self.write_expr(out, right);
                out.push(')');
            }
            SymExprKind::TernOp(op, left, right, modulus) => {
                self.write_wide_modular_arithmetic(out, op.smt(), left, right, modulus);
            }
            SymExprKind::Ite(cond, left, right) => {
                out.push_str("(ite ");
                self.write_bool(out, cond);
                out.push(' ');
                self.write_expr(out, left);
                out.push(' ');
                self.write_expr(out, right);
                out.push(')');
            }
        }
    }

    /// Writes a division whose operands fit `width` bits over that width.
    ///
    /// `bvurem` by zero returns the dividend at any width. `bvudiv` by zero returns all ones, so
    /// that case keeps the 256-bit result.
    fn write_narrow_division(
        &self,
        out: &mut String,
        op: SymBinOp,
        left: &SymExpr,
        right: &SymExpr,
        width: usize,
    ) {
        if op == SymBinOp::UDiv {
            out.push_str("(ite (= ");
            self.write_expr(out, right);
            let _ = write!(out, " (_ bv0 256)) (_ bv{} 256) ", U256::MAX);
        }
        let _ = write!(
            out,
            "((_ zero_extend {}) ({} ((_ extract {} 0) ",
            256 - width,
            op.smt(),
            width - 1
        );
        self.write_expr(out, left);
        let _ = write!(out, ") ((_ extract {} 0) ", width - 1);
        self.write_expr(out, right);
        out.push_str(")))");
        if op == SymBinOp::UDiv {
            out.push(')');
        }
    }

    /// Writes the exponent of the power of two that `expr` selects.
    fn write_selected_exponent(&self, out: &mut String, expr: &SymExpr) {
        match expr.kind() {
            SymExprKind::Ite(cond, left, right) => {
                out.push_str("(ite ");
                self.write_bool(out, cond);
                out.push(' ');
                ensure_sufficient_stack(|| self.write_selected_exponent(out, left));
                out.push(' ');
                ensure_sufficient_stack(|| self.write_selected_exponent(out, right));
                out.push(')');
            }
            _ => {
                let exponent = expr.as_const().unwrap_or_default().trailing_zeros();
                let _ = write!(out, "(_ bv{exponent} 256)");
            }
        }
    }

    fn write_wide_modular_arithmetic(
        &self,
        out: &mut String,
        (op, reduce): (&'static str, &'static str),
        left: &SymExpr,
        right: &SymExpr,
        modulus: &SymExpr,
    ) {
        // if modulus == 0:
        //   0
        // else:
        //   low_256((zext(left) op zext(right)) reduce zext(modulus))
        out.push_str("(ite (= ");
        self.write_expr(out, modulus);
        let _ = write!(
            out,
            " (_ bv0 256)) (_ bv0 256) ((_ extract 255 0) ({reduce} ({op} ((_ zero_extend 256) "
        );
        self.write_expr(out, left);
        out.push_str(") ((_ zero_extend 256) ");
        self.write_expr(out, right);
        out.push_str(")) ((_ zero_extend 256) ");
        self.write_expr(out, modulus);
        out.push_str("))))");
    }

    fn write_bool(&self, out: &mut String, expr: &SymBoolExpr) {
        if let Some(idx) = self.plan.bool_visits.get(expr).and_then(|visit| visit.binding) {
            let _ = write!(out, "__sym_bool_{idx}");
            return;
        }
        ensure_sufficient_stack(|| self.write_bool_kind(out, expr));
    }

    fn write_bool_kind(&self, out: &mut String, expr: &SymBoolExpr) {
        match expr.kind() {
            SymBoolExprKind::Const(value) => out.push_str(if *value { "true" } else { "false" }),
            SymBoolExprKind::Not(value) => {
                out.push_str("(not ");
                self.write_bool(out, value);
                out.push(')');
            }
            SymBoolExprKind::And(values) => {
                out.push_str("(and");
                for value in values.iter() {
                    out.push(' ');
                    self.write_bool(out, value);
                }
                out.push(')');
            }
            SymBoolExprKind::Cmp(op, left, right) => {
                let _ = write!(out, "({} ", op.smt());
                self.write_expr(out, left);
                out.push(' ');
                self.write_expr(out, right);
                out.push(')');
            }
        }
    }
}

/// Returns the bit width each unsigned division can run at once the constraints bound both
/// operands, so the solver bit-blasts a narrow divider instead of a 256-bit one.
fn narrow_division_widths(
    constraints: &[SymBoolExpr],
    deadline: &SmtDeadline,
) -> Result<HashMap<SymExpr, usize>, SymbolicError> {
    let context = ConstraintContext::new(constraints);
    let mut widths = HashMap::default();
    let mut timed_out = None;
    for constraint in constraints {
        deadline.check()?;
        let _ = constraint.visit_exprs(&mut |expr| {
            if let Err(err) = deadline.check() {
                timed_out = Some(err);
                return ControlFlow::Break(());
            }
            if let SymExprKind::BinOp(op @ (SymBinOp::UDiv | SymBinOp::URem), left, right) =
                expr.kind()
            {
                let width = context.unsigned_bits(left).max(context.unsigned_bits(right));
                let shifts = *op == SymBinOp::UDiv && selects_power_of_two(right);
                if width < 256 && !shifts {
                    widths.insert(expr.clone(), width);
                }
            }
            ControlFlow::<()>::Continue(())
        });
        if let Some(err) = timed_out {
            return Err(err);
        }
    }
    Ok(widths)
}

/// Returns whether `expr` selects a constant power of two, such as the `256 ** (i % 32)` by which
/// solc divides to read an element of a packed array.
fn selects_power_of_two(expr: &SymExpr) -> bool {
    let mut pending = vec![expr];
    for _ in 0..MAX_SELECTED_POWER_VISITS {
        match pending.pop().map(SymExpr::kind) {
            None => return true,
            Some(SymExprKind::Ite(_, left, right)) => pending.extend([left, right]),
            Some(SymExprKind::Const(value)) if value.is_power_of_two() => {}
            Some(_) => return false,
        }
    }
    false
}

/// Returns the width of each symbol that `constraints` bound to less than 256 bits, in whole
/// bytes, as the model parser reads `#x` values as bytes. A product of such symbols is much smaller
/// once the solver knows from the start which of their bits are zero. Other queries do not need
/// this, and the extension to 256 bits slows some of them down.
fn narrow_symbol_widths(constraints: &[SymBoolExpr]) -> HashMap<Symbol, usize> {
    let mut widths = HashMap::default();
    if !has_nonlinear_arithmetic(constraints) {
        return widths;
    }
    for constraint in constraints {
        if let Some((value, bound, strict)) = literal_order(constraint)
            && let SymExprKind::Var(symbol) = value.kind()
            && let Some(bound) = bound.as_const()
            && let max = bound.saturating_sub(U256::from(strict))
            && let width = max.bit_len().max(1).next_multiple_of(8)
            && width < 256
        {
            let narrowest = widths.entry(*symbol).or_insert(width);
            *narrowest = width.min(*narrowest);
        }
    }
    widths
}
