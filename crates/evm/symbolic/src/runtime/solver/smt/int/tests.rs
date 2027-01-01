//! Differential tests of the integer encoding against the bit-vector writer.
//!
//! Each case pins the variables of an expression to words and asks z3 for the value of the
//! expression under both encodings; any difference is an unsound encoding. PR CI runs a fixed
//! sample; `SYMBOLIC_INT_DIFFERENTIAL=<samples>` runs a larger one from a random seed.

use super::*;

const DEFAULT_SAMPLES: usize = 400;
const DEFAULT_SEED: u64 = 0x9e37_79b9_7f4a_7c15;
const DEPTH: u32 = 4;
/// Cases per z3 process, so large samples keep each process small.
const BATCH: usize = 500;

const ARITH_OPS: [SymBinOp; 8] = [
    SymBinOp::Add,
    SymBinOp::Sub,
    SymBinOp::Mul,
    SymBinOp::MulHigh,
    SymBinOp::UDiv,
    SymBinOp::URem,
    SymBinOp::SDiv,
    SymBinOp::SRem,
];
const CMP_OPS: [SymCmpOp; 7] = [
    SymCmpOp::Eq,
    SymCmpOp::Ult,
    SymCmpOp::Ugt,
    SymCmpOp::Ule,
    SymCmpOp::Uge,
    SymCmpOp::Slt,
    SymCmpOp::Sgt,
];

/// Words where wrapping, sign and zero-divisor cases change: `0`, small values, powers of two
/// and their neighbors, and values around `2^255` and `2^256`.
fn boundary_words() -> Vec<U256> {
    let pow = |k: usize| U256::ONE << k;
    vec![
        U256::ZERO,
        U256::ONE,
        U256::from(2),
        U256::from(3),
        U256::from(255),
        pow(128) - U256::ONE,
        pow(128),
        pow(255) - U256::ONE,
        pow(255),
        pow(255) + U256::ONE,
        U256::MAX - U256::ONE,
        U256::MAX,
    ]
}

/// Evaluates `expr` under optional symbolic `assumptions`, then pins the variables to `values`
/// after encoding so `IntBounds` only sees `assumptions` (never the concrete pins).
struct Case {
    expr: SymExpr,
    assumptions: Vec<SymBoolExpr>,
    values: Vec<(SymExpr, U256)>,
}

impl Case {
    fn new(expr: SymExpr, values: Vec<(SymExpr, U256)>) -> Self {
        Self { expr, assumptions: Vec::new(), values }
    }

    fn with_assumptions(
        expr: SymExpr,
        assumptions: Vec<SymBoolExpr>,
        values: Vec<(SymExpr, U256)>,
    ) -> Self {
        Self { expr, assumptions, values }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Z3Outcome {
    Sat(U256),
    Unsat,
    Unknown,
}

#[test]
fn int_encoding_matches_bit_vectors_on_random_expressions() {
    let (samples, seed) = match std::env::var("SYMBOLIC_INT_DIFFERENTIAL") {
        Ok(samples) => (
            samples.parse().expect("SYMBOLIC_INT_DIFFERENTIAL is a sample count"),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos() as u64 | 1,
        ),
        Err(_) => (DEFAULT_SAMPLES, DEFAULT_SEED),
    };
    let mut cx = SymCx::new();
    let vars = ["x0", "x1", "x2", "x3"].map(|name| SymExpr::var(&mut cx, name)).to_vec();
    let mut generator = Generator { cx: &mut cx, rng: Rng(seed), vars: vars.clone() };
    let mut cases = Vec::with_capacity(samples);
    while cases.len() < samples {
        let expr = generator.word(DEPTH);
        let values = vars.iter().map(|var| (var.clone(), generator.rng.word())).collect();
        cases.push(Case::new(expr, values));
    }
    assert_same_values(&mut cx, &cases, &format!("seed {seed:#x}"));
}

#[test]
fn int_encoding_matches_bit_vectors_on_checked_mul_and_shared_luts() {
    let mut cx = SymCx::new();
    let (x, y) = (SymExpr::var(&mut cx, "x"), SymExpr::var(&mut cx, "y"));
    let zero = SymExpr::zero(&mut cx);
    let one = SymExpr::one(&mut cx);
    let words = boundary_words();

    // 1. Checked-multiplication overflow patterns (guarded EVM DIV, bare UDiv, and full `y == 0 |
    // (x * y) / y == x == 0` guard) must match bit-vectors on every boundary pair including 0 and
    // `U256::MAX`.
    let prod = cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::Mul, x.clone(), y.clone()));
    let bare_div = cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::UDiv, prod, y.clone()));
    let y_is_zero = cx.mk_bool_kind(SymBoolExprKind::Cmp(SymCmpOp::Eq, y.clone(), zero.clone()));
    let evm_div =
        cx.mk_expr_kind(SymExprKind::Ite(y_is_zero.clone(), zero.clone(), bare_div.clone()));

    let bare_eq = cx.mk_bool_kind(SymBoolExprKind::Cmp(SymCmpOp::Eq, bare_div, x.clone()));
    let evm_eq = cx.mk_bool_kind(SymBoolExprKind::Cmp(SymCmpOp::Eq, evm_div, x.clone()));
    let evm_eq_word = cx.mk_expr_kind(SymExprKind::Ite(evm_eq.clone(), one.clone(), zero.clone()));
    let y_zero_word = cx.mk_expr_kind(SymExprKind::Ite(y_is_zero, one.clone(), zero.clone()));
    let or_word = cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::Or, evm_eq_word, y_zero_word));
    let full_overflow = cx.mk_bool_kind(SymBoolExprKind::Cmp(SymCmpOp::Eq, or_word, zero.clone()));

    // Verify the rewritten integer query emits linear-in-product `< (* x y) 2^256` without `div`.
    let mut smt_out = String::new();
    let mut vars = SymbolicVars::default();
    full_overflow.collect_vars(&mut vars);
    write_int_query(&cx, &mut smt_out, &vars, std::slice::from_ref(&full_overflow), None)
        .expect("encodes checked-mul query");
    assert!(smt_out.contains("(>= (* x y)"), "expected direct overflow bound: {smt_out}");
    assert!(!smt_out.contains("(div "), "unexpected div in rewritten checked-mul: {smt_out}");

    let bare_word = cx.mk_expr_kind(SymExprKind::Ite(bare_eq, one.clone(), zero.clone()));
    let evm_word = cx.mk_expr_kind(SymExprKind::Ite(evm_eq, one.clone(), zero.clone()));
    let overflow_word = cx.mk_expr_kind(SymExprKind::Ite(full_overflow, one, zero));

    let mut cases = Vec::new();
    for &a in &words {
        for &b in &words {
            let pinned = vec![(x.clone(), a), (y.clone(), b)];
            cases.push(Case::new(bare_word.clone(), pinned.clone()));
            cases.push(Case::new(evm_word.clone(), pinned.clone()));
            cases.push(Case::new(overflow_word.clone(), pinned));
        }
    }

    // 2. Repeated constant-lookup ITE tables (such as `10 ** e1` and `10 ** e2`) must share one
    // `(define-fun __sym_lut_0 ...)` and evaluate identically to bit-vectors.
    let build_pow10_lut = |cx: &mut SymCx, sel: &SymExpr, max_exp: usize| {
        let mut cur = SymExpr::constant(cx, U256::from(10u64).wrapping_pow(U256::from(max_exp)));
        for k in (0..max_exp).rev() {
            let k_expr = SymExpr::constant(cx, U256::from(k));
            let cond = cx.mk_bool_kind(SymBoolExprKind::Cmp(SymCmpOp::Eq, sel.clone(), k_expr));
            let val = SymExpr::constant(cx, U256::from(10u64).wrapping_pow(U256::from(k)));
            cur = cx.mk_expr_kind(SymExprKind::Ite(cond, val, cur));
        }
        cur
    };
    let lut_x = build_pow10_lut(&mut cx, &x, 20);
    let lut_y = build_pow10_lut(&mut cx, &y, 20);
    let lut_sum = cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::Add, lut_x, lut_y));
    let lut_bound = SymExpr::constant(&mut cx, U256::from(10u64).wrapping_pow(U256::from(21)));
    let lut_cmp = cx.mk_bool_kind(SymBoolExprKind::Cmp(SymCmpOp::Ult, lut_sum.clone(), lut_bound));
    let mut lut_out = String::new();
    let mut lut_vars = SymbolicVars::default();
    lut_cmp.collect_vars(&mut lut_vars);
    write_int_query(&cx, &mut lut_out, &lut_vars, &[lut_cmp], None)
        .expect("encodes shared LUT query");
    assert_eq!(
        lut_out.matches("(define-fun __sym_lut_0").count(),
        1,
        "expected one shared LUT definition: {lut_out}"
    );
    assert_eq!(
        lut_out.matches("(__sym_lut_0 ").count(),
        2,
        "expected two calls to shared LUT: {lut_out}"
    );
    for (a, b) in [(0u64, 0u64), (3, 12), (19, 20), (20, 25)] {
        cases.push(Case::new(
            lut_sum.clone(),
            vec![(x.clone(), U256::from(a)), (y.clone(), U256::from(b))],
        ));
    }

    assert_same_values(&mut cx, &cases, "checked-mul and shared LUT");
}

#[test]
fn int_encoding_matches_bit_vectors_on_boundary_operands() {
    let mut cx = SymCx::new();
    let [x, y, z] = ["x", "y", "z"].map(|name| SymExpr::var(&mut cx, name));
    let (one, zero) = (SymExpr::one(&mut cx), SymExpr::zero(&mut cx));
    let compare = |cx: &mut SymCx, op, left: &SymExpr, right: &SymExpr| {
        let cond = cx.mk_bool_kind(SymBoolExprKind::Cmp(op, left.clone(), right.clone()));
        cx.mk_expr_kind(SymExprKind::Ite(cond, one.clone(), zero.clone()))
    };
    let words = boundary_words();
    let shifts = [0u64, 1, 8, 128, 255, 256, 300].map(U256::from);
    let mut cases = Vec::new();
    for &a in &words {
        for &b in &words {
            let pinned = vec![(x.clone(), a), (y.clone(), b)];
            let constant = cx.mk_expr_kind(SymExprKind::Const(b));
            for op in ARITH_OPS {
                // Symbolic and constant right operands take different encodings.
                for right in [&y, &constant] {
                    let expr = cx.mk_expr_kind(SymExprKind::BinOp(op, x.clone(), right.clone()));
                    cases.push(Case::new(expr, pinned.clone()));
                }
            }
            for op in [SymBinOp::And, SymBinOp::Or, SymBinOp::Xor] {
                let expr = cx.mk_expr_kind(SymExprKind::BinOp(op, x.clone(), constant.clone()));
                cases.push(Case::new(expr, pinned.clone()));
            }
            // `(x << n) | (y >> (256 - n))` and the like, whose parts share no bit, alone and in a
            // product that reads their bounds.
            for op in [SymBinOp::And, SymBinOp::Or, SymBinOp::Xor] {
                for high_shift in [1u64, 8, 255] {
                    let shift = cx.mk_expr_kind(SymExprKind::Const(U256::from(high_shift)));
                    let high = cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::Shl, x.clone(), shift));
                    let shift = cx.mk_expr_kind(SymExprKind::Const(U256::from(256 - high_shift)));
                    let low = cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::Shr, y.clone(), shift));
                    let word = cx.mk_expr_kind(SymExprKind::BinOp(op, high.clone(), low.clone()));
                    let swapped = cx.mk_expr_kind(SymExprKind::BinOp(op, low, high));
                    let shift = cx.mk_expr_kind(SymExprKind::Const(U256::from(192)));
                    let part = cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::Shr, word, shift));
                    let product =
                        cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::Mul, part.clone(), part));
                    for expr in [swapped, product] {
                        cases.push(Case::new(expr, pinned.clone()));
                    }
                }
            }
            for op in CMP_OPS {
                let expr = compare(&mut cx, op, &x, &y);
                cases.push(Case::new(expr, pinned.clone()));
            }
        }
        for &shift in &shifts {
            let shift = cx.mk_expr_kind(SymExprKind::Const(shift));
            for op in [SymBinOp::Shl, SymBinOp::Shr, SymBinOp::Sar] {
                let expr = cx.mk_expr_kind(SymExprKind::BinOp(op, x.clone(), shift.clone()));
                cases.push(Case::new(expr, vec![(x.clone(), a)]));
            }
        }
        let expr = cx.mk_expr_kind(SymExprKind::Not(x.clone()));
        cases.push(Case::new(expr, vec![(x.clone(), a)]));
    }
    // Arithmetic and comparisons over sign-extended operands, as Solidity emits for `intN`, read
    // their signed values: words around the bounds of `int24`, of `int248` and of a word.
    let pow = |k: usize| U256::ONE << k;
    let signed_words = [
        U256::ZERO,
        U256::ONE,
        pow(23) - U256::ONE,
        pow(23),
        pow(247),
        pow(255) - U256::ONE,
        pow(255),
        pow(255) + U256::ONE,
        U256::MAX,
    ];
    for &a in &signed_words {
        for &b in &signed_words {
            let pinned = vec![(x.clone(), a), (y.clone(), b)];
            let constant = cx.mk_expr_kind(SymExprKind::Const(b));
            for byte in [2u64, 30].map(U256::from) {
                let sx = crate::runtime::evm::signextend_word(&mut cx, byte, x.clone());
                let sy = crate::runtime::evm::signextend_word(&mut cx, byte, y.clone());
                for (left, right) in [(&sx, &sy), (&sx, &constant), (&constant, &sy)] {
                    for op in [SymCmpOp::Eq, SymCmpOp::Slt, SymCmpOp::Sgt] {
                        let expr = compare(&mut cx, op, left, right);
                        cases.push(Case::new(expr, pinned.clone()));
                    }
                    for op in ARITH_OPS {
                        let expr =
                            cx.mk_expr_kind(SymExprKind::BinOp(op, left.clone(), right.clone()));
                        cases.push(Case::new(expr, pinned.clone()));
                    }
                }
                // A sum, difference or product with a large constant must not claim a signed
                // value that wrapped, which a signed comparison or division would then read.
                for op in [SymBinOp::Add, SymBinOp::Sub, SymBinOp::Mul] {
                    let value =
                        cx.mk_expr_kind(SymExprKind::BinOp(op, sx.clone(), constant.clone()));
                    let compared = compare(&mut cx, SymCmpOp::Slt, &value, &sy);
                    let divided =
                        cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::SDiv, value, sy.clone()));
                    for expr in [compared, divided] {
                        cases.push(Case::new(expr, pinned.clone()));
                    }
                }
            }
        }
    }
    // A counter that guarded writes build, `v = ite(y < i, v + 1, v)`, shares each step twice, so
    // its signed view must be named rather than repeated.
    let mut counter = zero.clone();
    for i in 0..40u64 {
        let bound = SymExpr::constant(&mut cx, U256::from(i));
        let cond = cx.mk_bool_kind(SymBoolExprKind::Cmp(SymCmpOp::Ult, y.clone(), bound));
        let next = cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::Add, counter.clone(), one.clone()));
        counter = cx.mk_expr_kind(SymExprKind::Ite(cond, next, counter));
    }
    cases.push(Case::new(counter, vec![(y.clone(), U256::from(17))]));
    // Ternary operators over a smaller domain, with symbolic and constant moduli.
    let small = [0usize, 1, 3, 6, 8, 11].map(|index| words[index]);
    for &a in &small {
        for &b in &small {
            for &m in &small {
                let pinned = vec![(x.clone(), a), (y.clone(), b), (z.clone(), m)];
                let constant = cx.mk_expr_kind(SymExprKind::Const(m));
                for op in [SymTernOp::AddMod, SymTernOp::MulMod, SymTernOp::MulDiv] {
                    for modulus in [&z, &constant] {
                        let expr = cx.mk_expr_kind(SymExprKind::TernOp(
                            op,
                            x.clone(),
                            y.clone(),
                            modulus.clone(),
                        ));
                        cases.push(Case::new(expr, pinned.clone()));
                    }
                }
            }
        }
    }
    assert_same_values(&mut cx, &cases, "boundary operands");
}

#[test]
fn int_encoding_matches_bit_vectors_with_symbolic_bounds() {
    let mut cx = SymCx::new();
    let [a, b, d, r] = ["a", "b", "d", "r"].map(|name| SymExpr::var(&mut cx, name));
    let max127 = cx.mk_expr_kind(SymExprKind::Const((U256::ONE << 127) - U256::ONE));
    let pow128 = cx.mk_expr_kind(SymExprKind::Const(U256::ONE << 128));
    let zero = SymExpr::zero(&mut cx);
    let one = SymExpr::one(&mut cx);
    let eight = cx.mk_expr_kind(SymExprKind::Const(U256::from(8)));

    let a_small = cx.mk_bool_kind(SymBoolExprKind::Cmp(SymCmpOp::Ule, a.clone(), max127.clone()));
    let b_small = cx.mk_bool_kind(SymBoolExprKind::Cmp(SymCmpOp::Ule, b.clone(), max127));
    let d_zero = cx.mk_bool_kind(SymBoolExprKind::Cmp(SymCmpOp::Eq, d.clone(), zero.clone()));
    let d_nonzero = cx.mk_bool_kind(SymBoolExprKind::Not(d_zero));
    let a_ge_b = cx.mk_bool_kind(SymBoolExprKind::Cmp(SymCmpOp::Uge, a.clone(), b.clone()));

    let encode = |cx: &SymCx, constraints: &[SymBoolExpr]| -> String {
        let mut vars = SymbolicVars::default();
        for c in constraints {
            c.collect_vars(&mut vars);
        }
        let mut out = String::new();
        write_int_query(cx, &mut out, &vars, constraints, None).expect("encodable");
        out
    };

    // Bounded Add, Sub, Mul, Shl, UDiv, MulDiv, and guarded Ite/min subtractions omit
    // `(mod ... 2^256)` and `(ite (= d 0) ...)`.
    let result_eq =
        |cx: &mut SymCx, expr| cx.mk_bool_kind(SymBoolExprKind::Cmp(SymCmpOp::Eq, r.clone(), expr));
    let prod = cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::Mul, a.clone(), b.clone()));
    let sum = cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::Add, prod.clone(), a.clone()));
    let shifted = cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::Shl, b.clone(), eight.clone()));
    let quot = cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::UDiv, sum, d.clone()));
    let diff = cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::Sub, a.clone(), b.clone()));
    let muldiv =
        cx.mk_expr_kind(SymExprKind::TernOp(SymTernOp::MulDiv, a.clone(), b.clone(), d.clone()));
    let a_lt_b = cx.mk_bool_kind(SymBoolExprKind::Cmp(SymCmpOp::Ult, a.clone(), b.clone()));
    let min_ab = cx.mk_expr_kind(SymExprKind::Ite(a_lt_b, a.clone(), b.clone()));
    let sub_min = cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::Sub, a.clone(), min_ab));
    let d_ge_a = cx.mk_bool_kind(SymBoolExprKind::Cmp(SymCmpOp::Uge, d.clone(), a.clone()));
    let d_minus_a = cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::Sub, d.clone(), a.clone()));
    let guarded_ite = cx.mk_expr_kind(SymExprKind::Ite(d_ge_a, d_minus_a, zero));
    let bounded_assumptions = vec![a_small, b_small, d_nonzero.clone(), a_ge_b];
    for expr in [&quot, &diff, &muldiv, &sub_min, &guarded_ite, &shifted] {
        let mut constraints = bounded_assumptions.clone();
        constraints.push(result_eq(&mut cx, expr.clone()));
        let query = encode(&cx, &constraints);
        assert!(!query.contains("(mod "), "unexpected mod 2^256 in:\n{query}");
        assert!(!query.contains("(ite (= d 0)"), "unexpected zero-divisor guard in:\n{query}");
    }

    // An asserted `a <= ~b`, `a < ~b`, or `b <= MAX - a` keeps `a + b` from wrapping, while
    // `~b <= a` allows it.
    let max_const = cx.mk_expr_kind(SymExprKind::Const(U256::MAX));
    let sum_ab = cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::Add, a.clone(), b.clone()));
    let not_b = cx.mk_expr_kind(SymExprKind::Not(b.clone()));
    let max_minus_a =
        cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::Sub, max_const.clone(), a.clone()));
    let sum_guards = [
        cx.mk_bool_kind(SymBoolExprKind::Cmp(SymCmpOp::Ule, a.clone(), not_b.clone())),
        cx.mk_bool_kind(SymBoolExprKind::Cmp(SymCmpOp::Ult, a.clone(), not_b.clone())),
        cx.mk_bool_kind(SymBoolExprKind::Cmp(SymCmpOp::Ule, b.clone(), max_minus_a)),
    ];
    let sum_eq = result_eq(&mut cx, sum_ab.clone());
    for guard in &sum_guards {
        let query = encode(&cx, &[guard.clone(), sum_eq.clone()]);
        assert!(!query.contains("(mod (+ a b)"), "unexpected mod 2^256 in:\n{query}");
    }
    let sum_may_wrap = cx.mk_bool_kind(SymBoolExprKind::Cmp(SymCmpOp::Ule, not_b, a.clone()));
    let query = encode(&cx, &[sum_may_wrap.clone(), sum_eq]);
    assert!(query.contains("(mod (+ a b)"), "`~b <= a` allows `a + b` to wrap:\n{query}");

    // Symbolic URem divisors keep their zero guard even when proven nonzero (dropping it degrades
    // z3 on `(mod (* a b) d)`), while nonzero constant divisors omit it.
    let urem_sym = cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::URem, a.clone(), d.clone()));
    let urem_sym_eq = result_eq(&mut cx, urem_sym.clone());
    let urem_sym_query = encode(&cx, &[d_nonzero, urem_sym_eq]);
    assert!(
        urem_sym_query.contains("(ite (= d 0)"),
        "symbolic URem divisor must keep zero guard:\n{urem_sym_query}"
    );
    // A product that cannot wrap keeps `mod 2^256` as the dividend of a symbolic URem divisor,
    // where z3 5.1.0 often times out on the bare product.
    let urem_prod = cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::URem, prod.clone(), d.clone()));
    let mut urem_prod_constraints = bounded_assumptions.clone();
    urem_prod_constraints.push(result_eq(&mut cx, urem_prod.clone()));
    let urem_prod_query = encode(&cx, &urem_prod_constraints);
    assert!(
        urem_prod_query.contains(&format!("(mod (* a b) {WORD})")),
        "product under a symbolic URem divisor must keep mod 2^256:\n{urem_prod_query}"
    );
    let urem_const = cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::URem, a.clone(), eight));
    let urem_const_eq = result_eq(&mut cx, urem_const);
    let urem_const_query = encode(&cx, &[urem_const_eq]);
    assert!(
        !urem_const_query.contains("(ite (= "),
        "constant nonzero URem divisor should omit zero guard:\n{urem_const_query}"
    );

    // Overflowing or possibly-zero boundary cases MUST keep `mod 2^256` and the zero guard.
    let a_wrap = cx.mk_bool_kind(SymBoolExprKind::Cmp(SymCmpOp::Ule, a.clone(), pow128.clone()));
    let b_wrap = cx.mk_bool_kind(SymBoolExprKind::Cmp(SymCmpOp::Ule, b.clone(), pow128));
    let wrap_eq = result_eq(&mut cx, prod.clone());
    let wrap_query = encode(&cx, &[a_wrap.clone(), b_wrap.clone(), wrap_eq]);
    assert!(
        wrap_query.contains(&format!("(mod (* a b) {WORD})")),
        "2^128 * 2^128 can wrap:\n{wrap_query}"
    );
    let div_maybe_zero = cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::UDiv, a.clone(), d.clone()));
    let div_eq = result_eq(&mut cx, div_maybe_zero);
    let div_query = encode(&cx, &[div_eq]);
    assert!(
        div_query.contains("(ite (= d 0)"),
        "unguarded divisor must keep zero check:\n{div_query}"
    );

    // Differential soundness on boundary assignments with symbolic range/order assumptions encoded
    // before concrete pins are appended, so `IntBounds` exercises actual range reasoning.
    let mut cases = Vec::new();
    let add_max = cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::Add, a.clone(), max_const));
    let sub_one = cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::Sub, a.clone(), one.clone()));
    let sample_vals = [
        U256::ZERO,
        U256::ONE,
        U256::from(2),
        (U256::ONE << 127) - U256::ONE,
        U256::ONE << 128,
        U256::MAX,
    ];
    let wrap_assumptions = vec![a_wrap, b_wrap];
    for &av in &sample_vals {
        for &bv in &sample_vals {
            for &dv in &[U256::ZERO, U256::ONE, U256::from(3), U256::MAX] {
                let pinned = vec![(a.clone(), av), (b.clone(), bv), (d.clone(), dv)];
                for expr in [&sub_min, &guarded_ite, &muldiv, &shifted, &add_max, &sub_one] {
                    cases.push(Case::new(expr.clone(), pinned.clone()));
                }
                for expr in
                    [&quot, &diff, &muldiv, &sub_min, &guarded_ite, &shifted, &urem_sym, &urem_prod]
                {
                    cases.push(Case::with_assumptions(
                        expr.clone(),
                        bounded_assumptions.clone(),
                        pinned.clone(),
                    ));
                }
                for guard in sum_guards.iter().chain([&sum_may_wrap]) {
                    cases.push(Case::with_assumptions(
                        sum_ab.clone(),
                        vec![guard.clone()],
                        pinned.clone(),
                    ));
                }
                cases.push(Case::with_assumptions(prod.clone(), wrap_assumptions.clone(), pinned));
            }
        }
    }
    assert_same_values(&mut cx, &cases, "symbolic bounds and guarded subtractions");

    // Contradictory direct bounds (`a <= 5 && a >= 10`) must remain UNSAT without panicking.
    let five = cx.mk_expr_kind(SymExprKind::Const(U256::from(5)));
    let ten = cx.mk_expr_kind(SymExprKind::Const(U256::from(10)));
    let b_div_a = cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::UDiv, b, a.clone()));
    let contra = vec![
        cx.mk_bool_kind(SymBoolExprKind::Cmp(SymCmpOp::Ule, a.clone(), five)),
        cx.mk_bool_kind(SymBoolExprKind::Cmp(SymCmpOp::Uge, a, ten)),
        result_eq(&mut cx, b_div_a),
    ];
    let query = encode(&cx, &contra);
    let script = format!("(set-logic QF_NIA)\n{query}(check-sat)\n");
    assert_eq!(z3_output(&script).trim(), "unsat");

    // Deep arithmetic chains must not overflow the stack in `IntBounds` or `write_int_query`, and
    // moderate chains within the recursion budget still encode cleanly.
    let x = SymExpr::var(&mut cx, "deep_x");
    let y = SymExpr::var(&mut cx, "deep_y");
    let three = cx.mk_expr_kind(SymExprKind::Const(U256::from(3)));
    let mut medium = x.clone();
    for _ in 0..500 {
        let prod = cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::Mul, medium, y.clone()));
        let quot = cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::UDiv, prod, three.clone()));
        medium = cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::Add, quot, x.clone()));
    }
    let deep_r = SymExpr::var(&mut cx, "deep_r");
    let medium_eq =
        cx.mk_bool_kind(SymBoolExprKind::Cmp(SymCmpOp::Eq, deep_r.clone(), medium.clone()));
    let mut medium_vars = SymbolicVars::default();
    medium_eq.collect_vars(&mut medium_vars);
    let mut medium_out = String::new();
    assert!(
        write_int_query(&cx, &mut medium_out, &medium_vars, &[medium_eq], None).is_ok(),
        "500-step chain (~1500 levels) should fit within MAX_INT_EXPR_DEPTH"
    );

    let mut deep = medium;
    for _ in 0..1_500 {
        let prod = cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::Mul, deep, y.clone()));
        let quot = cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::UDiv, prod, three.clone()));
        deep = cx.mk_expr_kind(SymExprKind::BinOp(SymBinOp::Add, quot, x.clone()));
    }
    let deep_bounds = IntBounds::from_constraints(&[]);
    assert_eq!(deep_bounds.interval(&deep), (U256::ZERO, U256::MAX));
    let bounded_deep = IntBounds::from_constraints(&[
        cx.mk_bool_kind(SymBoolExprKind::Cmp(SymCmpOp::Ule, x, one.clone())),
        cx.mk_bool_kind(SymBoolExprKind::Cmp(SymCmpOp::Ule, y, one)),
    ]);
    assert_eq!(bounded_deep.interval(&deep), (U256::ZERO, U256::ONE));
    let deep_eq = cx.mk_bool_kind(SymBoolExprKind::Cmp(SymCmpOp::Eq, deep_r, deep));
    let mut deep_vars = SymbolicVars::default();
    deep_eq.collect_vars(&mut deep_vars);
    let mut deep_out = String::new();
    assert!(
        write_int_query(&cx, &mut deep_out, &deep_vars, &[deep_eq], None).is_err(),
        "deep unshared chain should fall back to bit-vector encoding instead of overflowing stack"
    );
}

/// Evaluates every case under both encodings, in batches of z3 runs, and fails on any difference.
fn assert_same_values(cx: &mut SymCx, cases: &[Case], label: &str) {
    let r = SymExpr::var(cx, "r");
    let mut checked = Vec::new();
    for case in cases {
        let mut constraints = case.assumptions.clone();
        constraints.push(cx.mk_bool_kind(SymBoolExprKind::Cmp(
            SymCmpOp::Eq,
            r.clone(),
            case.expr.clone(),
        )));
        let mut vars = SymbolicVars::default();
        for constraint in &constraints {
            constraint.collect_vars(&mut vars);
        }
        for (var, _) in &case.values {
            let SymExprKind::Var(symbol) = var.kind() else {
                panic!("case pin must be a variable");
            };
            vars.insert(*symbol);
        }
        let mut int_query = String::new();
        if write_int_query(cx, &mut int_query, &vars, &constraints, None).is_err() {
            continue;
        }
        let mut bv = bv_query(cx, &vars, &constraints);
        // Append concrete pins after encoding so `IntBounds` only sees `case.assumptions` and
        // never collapses variable intervals to singletons during encoding.
        for (var, value) in &case.values {
            let SymExprKind::Var(symbol) = var.kind() else {
                panic!("case pin must be a variable");
            };
            let name = cx.symbol_name(*symbol);
            let _ = writeln!(bv, "(assert (= {name} (_ bv{value} 256)))");
            let _ = writeln!(int_query, "(assert (= {name} {value}))");
        }
        checked.push((case, bv, int_query));
    }
    assert!(checked.len() * 2 > cases.len(), "{label}: most cases must be encodable");
    let (mut bv, mut int) = (Vec::new(), Vec::new());
    for batch in checked.chunks(BATCH) {
        let script = |logic: &str, queries: &mut dyn Iterator<Item = &String>| {
            let mut script = format!("(set-logic {logic})\n");
            for query in queries {
                let _ = write!(script, "(push)\n{query}(check-sat)\n(get-value (r))\n(pop)\n");
            }
            z3_values(&script)
        };
        bv.extend(script("QF_BV", &mut batch.iter().map(|(_, bv, _)| bv)));
        int.extend(script("QF_NIA", &mut batch.iter().map(|(_, _, int)| int)));
    }
    assert_eq!(bv.len(), checked.len(), "{label}: bit-vector answers");
    assert_eq!(int.len(), checked.len(), "{label}: integer answers");
    let sat_with_assumptions = checked
        .iter()
        .zip(&bv)
        .filter(|((case, ..), outcome)| {
            !case.assumptions.is_empty() && matches!(outcome, Z3Outcome::Sat(_))
        })
        .count();
    if checked.iter().any(|(case, ..)| !case.assumptions.is_empty()) {
        assert!(sat_with_assumptions > 0, "{label}: expected satisfiable assumed cases");
    }
    let mismatches = checked
        .iter()
        .map(|(case, ..)| case)
        .zip(bv.iter().zip(&int))
        .filter(|(case, (bv, int))| {
            **bv == Z3Outcome::Unknown
                || **int == Z3Outcome::Unknown
                || (case.assumptions.is_empty() && !matches!(bv, Z3Outcome::Sat(_)))
                || bv != int
        })
        .map(|(case, (bv, int))| {
            format!("{:?} with {:?}: bit-vector {bv:?}, integer {int:?}", case.expr, case.values)
        })
        .collect::<Vec<_>>();
    assert!(
        mismatches.is_empty(),
        "{label}: {} mismatches:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}

/// Writes the bit-vector query with plain SMT-LIB semantics, without narrow divisions or symbols.
fn bv_query(cx: &SymCx, vars: &SymbolicVars, constraints: &[SymBoolExpr]) -> String {
    let mut out = String::new();
    for var in vars {
        let _ = writeln!(out, "(declare-fun {} () (_ BitVec 256))", cx.symbol_name(*var));
    }
    let plan = SmtCsePlan::new(constraints, HashMap::default());
    let writer = SmtCseWriter { cx, plan: &plan, narrow_symbols: &HashMap::default() };
    for (idx, binding) in plan.bindings.iter().enumerate() {
        out.push_str("(define-fun ");
        binding.write_definition_header(&mut out, idx);
        match binding {
            SmtBinding::Expr(expr) => writer.write_expr_kind(&mut out, expr),
            SmtBinding::Bool(expr) => writer.write_bool_kind(&mut out, expr),
        }
        out.push_str(")\n");
    }
    for constraint in constraints {
        out.push_str("(assert ");
        writer.write_bool(&mut out, constraint);
        out.push_str(")\n");
    }
    out
}

fn z3_output(script: &str) -> String {
    let mut child = Command::new("z3")
        .args(["-in", "-smt2"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("z3 starts");
    // Write from another thread: z3 answers while it reads, and a full stdout pipe would block it.
    let mut stdin = child.stdin.take().unwrap();
    let script = script.to_string();
    let writer = std::thread::spawn(move || stdin.write_all(script.as_bytes()));
    let output = child.wait_with_output().expect("z3 finishes");
    writer.join().unwrap().unwrap();
    String::from_utf8(output.stdout).unwrap()
}

/// Runs a script of `(check-sat) (get-value (r))` blocks and returns the outcome per block.
fn z3_values(script: &str) -> Vec<Z3Outcome> {
    let output = z3_output(script);
    let mut values = Vec::new();
    for line in output.lines().map(str::trim) {
        if line == "unsat" {
            values.push(Z3Outcome::Unsat);
        } else if line == "unknown" {
            values.push(Z3Outcome::Unknown);
        } else if let Some(atom) = line.strip_prefix("((r ").map(|rest| rest.trim_end_matches(')'))
        {
            values.push(Z3Outcome::Sat(match atom.strip_prefix("#x") {
                Some(hex) => U256::from_str_radix(hex, 16).unwrap(),
                None => U256::from_str_radix(atom, 10).unwrap(),
            }));
        }
    }
    values
}

/// A xorshift generator, so a seed reproduces a failing sample.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len() as u64) as usize]
    }

    fn word(&mut self) -> U256 {
        let pow = |k: u64| U256::ONE << k as usize;
        match self.below(8) {
            0..=2 => self.pick(&boundary_words()),
            3 => U256::from(self.below(1000)),
            4 => pow(self.below(256)),
            5 => pow(self.below(256)) - U256::ONE,
            6 => U256::from_limbs([self.next(), self.next(), 0, 0]),
            _ => U256::from_limbs([self.next(), self.next(), self.next(), self.next()]),
        }
    }

    fn mask(&mut self) -> U256 {
        let pow = |k: u64| U256::ONE << k as usize;
        match self.below(5) {
            0 => pow(self.below(256)) - U256::ONE,
            1 => !(pow(self.below(256)) - U256::ONE),
            2 => pow(self.below(256)),
            3 => (pow(1 + self.below(56)) - U256::ONE) << self.below(200) as usize,
            _ => self.word(),
        }
    }
}

/// Builds raw expressions without simplification, as the solver receives normalized ones.
struct Generator<'a> {
    cx: &'a mut SymCx,
    rng: Rng,
    vars: Vec<SymExpr>,
}

impl Generator<'_> {
    fn constant(&mut self, value: U256) -> SymExpr {
        self.cx.mk_expr_kind(SymExprKind::Const(value))
    }

    fn binop(&mut self, op: SymBinOp, left: SymExpr, right: SymExpr) -> SymExpr {
        self.cx.mk_expr_kind(SymExprKind::BinOp(op, left, right))
    }

    fn leaf(&mut self) -> SymExpr {
        if self.rng.chance(60) {
            let index = self.rng.below(self.vars.len() as u64) as usize;
            self.vars[index].clone()
        } else {
            let value = self.rng.word();
            self.constant(value)
        }
    }

    /// A word that is always `0` or `1`.
    fn bit(&mut self, depth: u32) -> SymExpr {
        match self.rng.below(3) {
            0 => {
                let cond = self.boolean(depth);
                let (one, zero) = (self.constant(U256::ONE), self.constant(U256::ZERO));
                self.cx.mk_expr_kind(SymExprKind::Ite(cond, one, zero))
            }
            1 => {
                let (x, one) = (self.word(depth), self.constant(U256::ONE));
                self.binop(SymBinOp::And, x, one)
            }
            _ => {
                let (x, shift) = (self.word(depth), self.constant(U256::from(255)));
                self.binop(SymBinOp::Shr, x, shift)
            }
        }
    }

    fn word(&mut self, depth: u32) -> SymExpr {
        if depth == 0 || self.rng.chance(20) {
            return self.leaf();
        }
        let depth = depth - 1;
        match self.rng.below(12) {
            0 => {
                let x = self.word(depth);
                self.cx.mk_expr_kind(SymExprKind::Not(x))
            }
            1 => {
                let op = self.rng.pick(&[SymTernOp::AddMod, SymTernOp::MulMod, SymTernOp::MulDiv]);
                let (a, b, m) = (self.word(depth), self.word(depth), self.word(depth));
                self.cx.mk_expr_kind(SymExprKind::TernOp(op, a, b, m))
            }
            2 => {
                let cond = self.boolean(depth);
                let (a, b) = (self.word(depth), self.word(depth));
                self.cx.mk_expr_kind(SymExprKind::Ite(cond, a, b))
            }
            3 => {
                // `signextend` as the executor builds it, over signed arithmetic as Solidity
                // emits it for `intN` values.
                let byte = U256::from(self.rng.pick(&[0u64, 1, 2, 7, 15, 30]));
                let op = self.rng.pick(&[
                    SymBinOp::Add,
                    SymBinOp::Sub,
                    SymBinOp::Mul,
                    SymBinOp::SDiv,
                    SymBinOp::SRem,
                ]);
                let (mut a, mut b) = (self.word(depth), self.word(depth));
                // Signed division of sign-extended operands, often behind Solidity's zero check.
                if matches!(op, SymBinOp::SDiv | SymBinOp::SRem) && self.rng.chance(50) {
                    a = crate::runtime::evm::signextend_word(self.cx, byte, a);
                    b = crate::runtime::evm::signextend_word(self.cx, byte, b);
                }
                let mut value = self.binop(op, a, b.clone());
                if self.rng.chance(30) {
                    let zero = self.constant(U256::ZERO);
                    let is_zero =
                        self.cx.mk_bool_kind(SymBoolExprKind::Cmp(SymCmpOp::Eq, b, zero.clone()));
                    value = self.cx.mk_expr_kind(SymExprKind::Ite(is_zero, zero, value));
                }
                crate::runtime::evm::signextend_word(self.cx, byte, value)
            }
            4 => {
                let shift = U256::from(self.rng.pick(&[0u64, 1, 8, 128, 255, 256, 300]));
                let op = self.rng.pick(&[SymBinOp::Shl, SymBinOp::Shr, SymBinOp::Sar]);
                let (x, shift) = (self.word(depth), self.constant(shift));
                self.binop(op, x, shift)
            }
            5 | 6 => {
                let op = self.rng.pick(&[SymBinOp::And, SymBinOp::Or, SymBinOp::Xor]);
                let (a, b) = match self.rng.below(4) {
                    0 => {
                        let mask = self.rng.mask();
                        (self.word(depth), self.constant(mask))
                    }
                    1 => (self.bit(depth), self.bit(depth)),
                    2 => {
                        let bits = self.rng.pick(&[1u64, 8, 128, 255]);
                        let (high, low) = (self.word(depth), self.word(depth));
                        let shift = self.constant(U256::from(bits));
                        let high = self.binop(SymBinOp::Shl, high, shift);
                        let shift = self.constant(U256::from(256 - bits));
                        (high, self.binop(SymBinOp::Shr, low, shift))
                    }
                    _ => (self.bit(depth), self.word(depth)),
                };
                if self.rng.chance(50) { self.binop(op, a, b) } else { self.binop(op, b, a) }
            }
            _ => {
                let op = self.rng.pick(&ARITH_OPS);
                let (a, b) = (self.word(depth), self.word(depth));
                self.binop(op, a, b)
            }
        }
    }

    fn boolean(&mut self, depth: u32) -> SymBoolExpr {
        let inner = depth.saturating_sub(1);
        match self.rng.below(6) {
            0 if depth > 0 => {
                let value = self.boolean(inner);
                self.cx.mk_bool_kind(SymBoolExprKind::Not(value))
            }
            1 if depth > 0 => {
                let (a, b) = (self.boolean(inner), self.boolean(inner));
                self.cx.mk_bool_kind(SymBoolExprKind::And(Arc::from(vec![a, b])))
            }
            _ => {
                let op = self.rng.pick(&CMP_OPS);
                let (a, b) = (self.word(inner), self.word(inner));
                self.cx.mk_bool_kind(SymBoolExprKind::Cmp(op, a, b))
            }
        }
    }
}
