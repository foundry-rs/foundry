//! Integer (`QF_NIA`) encoding of solver queries.
//!
//! Each 256-bit word becomes an `Int` in `[0, 2^256)`. Wrapping operators reduce `mod 2^256`,
//! division and remainder by zero keep the SMT-LIB bit-vector results the bit-vector writer
//! emits, and signed operators reinterpret words through `ite`. The integer query is therefore
//! satisfiable exactly when the bit-vector query is, and a model of one is a model of the other.
//! Bitwise operators are encoded only when one operand is a constant mask or a `0`/`1` word;
//! any other bitwise operator, and shifts by a symbolic amount, make the query unsupported, and
//! it stays bit-vector only.

use super::*;
use std::cell::Cell;

/// Returns whether a query has nonlinear arithmetic between symbolic words, the shape that
/// bit-blasting handles poorly and the integer encoding targets.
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
                ) if right.as_const().is_none() => ControlFlow::Break(()),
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
) -> Result<(), &'static str> {
    let plan = SmtCsePlan::new(constraints, HashMap::default());
    let writer = IntWriter { cx, plan: &plan, next_let: Cell::new(0) };
    let mut body = String::new();
    for (idx, binding) in plan.bindings.iter().enumerate() {
        match binding {
            SmtBinding::Expr(expr) => {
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

struct IntWriter<'a> {
    cx: &'a SymCx,
    plan: &'a SmtCsePlan,
    next_let: Cell<usize>,
}

impl IntWriter<'_> {
    fn expr(&self, expr: &SymExpr) -> Result<String, &'static str> {
        if let Some(idx) = self.plan.expr_visits.get(expr).and_then(|visit| visit.binding) {
            return Ok(format!("__sym_expr_{idx}"));
        }
        self.expr_kind(expr)
    }

    fn expr_kind(&self, expr: &SymExpr) -> Result<String, &'static str> {
        Ok(match expr.kind() {
            SymExprKind::Const(value) => value.to_string(),
            SymExprKind::Var(symbol)
            | SymExprKind::Keccak { name: symbol, .. }
            | SymExprKind::Hash { name: symbol, .. } => self.cx.symbol_name(*symbol).to_string(),
            SymExprKind::GasLeft(_) => return Err("gasleft"),
            SymExprKind::Not(value) => format!("(- {} {})", U256::MAX, self.expr(value)?),
            SymExprKind::BinOp(op, left, right) => self.binop(*op, left, right)?,
            SymExprKind::TernOp(op, left, right, modulus)
                if modulus.as_const().is_some_and(|modulus| !modulus.is_zero()) =>
            {
                let (a, b, m) = (self.expr(left)?, self.expr(right)?, self.expr(modulus)?);
                match op {
                    SymTernOp::AddMod => format!("(mod (+ {a} {b}) {m})"),
                    SymTernOp::MulMod => format!("(mod (* {a} {b}) {m})"),
                    SymTernOp::MulDiv => format!("(mod (div (* {a} {b}) {m}) {WORD})"),
                }
            }
            SymExprKind::TernOp(op, left, right, modulus) => {
                let (a, b) = (self.expr(left)?, self.expr(right)?);
                self.with_lets(&[modulus], |[m]| {
                    let value = match op {
                        SymTernOp::AddMod => format!("(mod (+ {a} {b}) {m})"),
                        SymTernOp::MulMod => format!("(mod (* {a} {b}) {m})"),
                        SymTernOp::MulDiv => format!("(mod (div (* {a} {b}) {m}) {WORD})"),
                    };
                    Ok(format!("(ite (= {m} 0) 0 {value})"))
                })?
            }
            SymExprKind::Ite(cond, left, right) => {
                format!("(ite {} {} {})", self.bool(cond)?, self.expr(left)?, self.expr(right)?)
            }
        })
    }

    fn binop(&self, op: SymBinOp, left: &SymExpr, right: &SymExpr) -> Result<String, &'static str> {
        Ok(match op {
            SymBinOp::Add => {
                format!("(mod (+ {} {}) {WORD})", self.expr(left)?, self.expr(right)?)
            }
            SymBinOp::Sub => {
                format!("(mod (- {} {}) {WORD})", self.expr(left)?, self.expr(right)?)
            }
            SymBinOp::Mul => {
                format!("(mod (* {} {}) {WORD})", self.expr(left)?, self.expr(right)?)
            }
            SymBinOp::MulHigh => {
                format!("(div (* {} {}) {WORD})", self.expr(left)?, self.expr(right)?)
            }
            // A nonzero constant divisor needs no zero case.
            SymBinOp::UDiv | SymBinOp::URem
                if right.as_const().is_some_and(|divisor| !divisor.is_zero()) =>
            {
                let func = if op == SymBinOp::UDiv { "div" } else { "mod" };
                format!("({func} {} {})", self.expr(left)?, self.expr(right)?)
            }
            SymBinOp::UDiv => {
                let a = self.expr(left)?;
                self.with_lets(&[right], |[b]| {
                    Ok(format!("(ite (= {b} 0) {} (div {a} {b}))", U256::MAX))
                })?
            }
            SymBinOp::URem => self.with_lets(&[left, right], |[a, b]| {
                Ok(format!("(ite (= {b} 0) {a} (mod {a} {b}))"))
            })?,
            SymBinOp::SDiv => self.with_lets(&[left, right], |[a, b]| {
                let (x, y) = (signed(&a), signed(&b));
                // Truncating division: `sign(x * y) * (|x| div |y|)`.
                let q = format!("(div (abs {x}) (abs {y}))");
                Ok(format!(
                    "(ite (= {b} 0) (ite (>= {a} {HALF}) 1 {}) (mod (ite (= (>= {a} {HALF}) (>= {b} {HALF})) {q} (- {q})) {WORD}))",
                    U256::MAX
                ))
            })?,
            SymBinOp::SRem => self.with_lets(&[left, right], |[a, b]| {
                let (x, y) = (signed(&a), signed(&b));
                let r = format!("(mod (abs {x}) (abs {y}))");
                Ok(format!(
                    "(ite (= {b} 0) {a} (mod (ite (>= {a} {HALF}) (- {r}) {r}) {WORD}))"
                ))
            })?,
            SymBinOp::And | SymBinOp::Or | SymBinOp::Xor => {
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
                                SymBinOp::Or => {
                                    format!("(ite (= {a} 1) (+ {y} (- 1 (mod {y} 2))) {y})")
                                }
                                _ => format!(
                                    "(ite (= {a} 1) (+ {y} (- 1 (* 2 (mod {y} 2)))) {y})"
                                ),
                            })
                        });
                    }
                }
                return Err("bitwise operator between symbolic words");
            }
            SymBinOp::Shl | SymBinOp::Shr | SymBinOp::Sar => {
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
                let factor = U256::ONE << usize::try_from(shift).expect("checked shift");
                match op {
                    SymBinOp::Shl => format!("(mod (* {x} {factor}) {WORD})"),
                    SymBinOp::Shr => format!("(div {x} {factor})"),
                    // Integer `div` floors for a positive divisor, as an arithmetic shift does.
                    _ => self.with_lets(&[left], |[x]| {
                        Ok(format!("(mod (div {} {factor}) {WORD})", signed(&x)))
                    })?,
                }
            }
        })
    }

    fn bool(&self, expr: &SymBoolExpr) -> Result<String, &'static str> {
        if let Some(idx) = self.plan.bool_visits.get(expr).and_then(|visit| visit.binding) {
            return Ok(format!("__sym_bool_{idx}"));
        }
        self.bool_kind(expr)
    }

    fn bool_kind(&self, expr: &SymBoolExpr) -> Result<String, &'static str> {
        Ok(match expr.kind() {
            SymBoolExprKind::Const(value) => value.to_string(),
            SymBoolExprKind::Not(value) => format!("(not {})", self.bool(value)?),
            SymBoolExprKind::And(values) => {
                let mut out = String::from("(and");
                for value in values.iter() {
                    out.push(' ');
                    out.push_str(&self.bool(value)?);
                }
                out.push(')');
                out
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
        let mut pairs = Vec::new();
        let mut names = Vec::with_capacity(N);
        for operand in operands {
            let term = self.expr(operand)?;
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
        match expr.kind() {
            SymExprKind::Const(value) => *value <= U256::ONE,
            SymExprKind::Ite(_, left, right) => self.is_bit(left) && self.is_bit(right),
            SymExprKind::BinOp(SymBinOp::And, _, mask) if mask.as_const() == Some(U256::ONE) => {
                true
            }
            SymExprKind::BinOp(SymBinOp::Shr, _, shift) => {
                shift.as_const() == Some(U256::from(255))
            }
            SymExprKind::BinOp(SymBinOp::And | SymBinOp::Or | SymBinOp::Xor, left, right) => {
                self.is_bit(left) && self.is_bit(right)
            }
            _ => false,
        }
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

#[cfg(test)]
mod tests;
