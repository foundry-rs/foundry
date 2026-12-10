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

/// Pins the variables of `expr` to `values` and asserts `r = expr`.
struct Case {
    expr: SymExpr,
    values: Vec<(SymExpr, U256)>,
}

#[test]
fn int_encoding_matches_bit_vectors_on_random_expressions() {
    if !z3_available() {
        return;
    }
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
        cases.push(Case { expr, values });
    }
    assert_same_values(&mut cx, &cases, &format!("seed {seed:#x}"));
}

#[test]
fn int_encoding_matches_bit_vectors_on_boundary_operands() {
    if !z3_available() {
        return;
    }
    let mut cx = SymCx::new();
    let (x, y, z) =
        (SymExpr::var(&mut cx, "x"), SymExpr::var(&mut cx, "y"), SymExpr::var(&mut cx, "z"));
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
                    cases.push(Case { expr, values: pinned.clone() });
                }
            }
            for op in [SymBinOp::And, SymBinOp::Or, SymBinOp::Xor] {
                let expr = cx.mk_expr_kind(SymExprKind::BinOp(op, x.clone(), constant.clone()));
                cases.push(Case { expr, values: pinned.clone() });
            }
            for op in CMP_OPS {
                let cond = cx.mk_bool_kind(SymBoolExprKind::Cmp(op, x.clone(), y.clone()));
                let (one, zero) = (SymExpr::constant(&mut cx, U256::ONE), SymExpr::zero(&mut cx));
                let expr = cx.mk_expr_kind(SymExprKind::Ite(cond, one, zero));
                cases.push(Case { expr, values: pinned.clone() });
            }
        }
        for &shift in &shifts {
            let shift = cx.mk_expr_kind(SymExprKind::Const(shift));
            for op in [SymBinOp::Shl, SymBinOp::Shr, SymBinOp::Sar] {
                let expr = cx.mk_expr_kind(SymExprKind::BinOp(op, x.clone(), shift.clone()));
                cases.push(Case { expr, values: vec![(x.clone(), a)] });
            }
        }
        let expr = cx.mk_expr_kind(SymExprKind::Not(x.clone()));
        cases.push(Case { expr, values: vec![(x.clone(), a)] });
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
    let (one, zero) = (SymExpr::constant(&mut cx, U256::ONE), SymExpr::zero(&mut cx));
    let compare = |cx: &mut SymCx, op, left: &SymExpr, right: &SymExpr| {
        let cond = cx.mk_bool_kind(SymBoolExprKind::Cmp(op, left.clone(), right.clone()));
        cx.mk_expr_kind(SymExprKind::Ite(cond, one.clone(), zero.clone()))
    };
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
                        cases.push(Case { expr, values: pinned.clone() });
                    }
                    for op in ARITH_OPS {
                        let expr =
                            cx.mk_expr_kind(SymExprKind::BinOp(op, left.clone(), right.clone()));
                        cases.push(Case { expr, values: pinned.clone() });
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
                        cases.push(Case { expr, values: pinned.clone() });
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
    cases.push(Case { expr: counter, values: vec![(y.clone(), U256::from(17))] });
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
                        cases.push(Case { expr, values: pinned.clone() });
                    }
                }
            }
        }
    }
    assert_same_values(&mut cx, &cases, "boundary operands");
}

/// Returns whether z3 can run these tests. Linux CI installs z3, so there a missing z3 fails the
/// test instead of letting it pass without checking anything.
fn z3_available() -> bool {
    let available =
        Command::new("z3").arg("--version").output().is_ok_and(|output| output.status.success());
    assert!(
        available || !(cfg!(target_os = "linux") && std::env::var_os("CI").is_some()),
        "z3 is required for the integer encoding differential tests in Linux CI"
    );
    available
}

/// Evaluates every case under both encodings, in batches of z3 runs, and fails on any difference.
fn assert_same_values(cx: &mut SymCx, cases: &[Case], label: &str) {
    let r = SymExpr::var(cx, "r");
    let mut checked = Vec::new();
    for case in cases {
        let mut constraints = case
            .values
            .iter()
            .map(|(var, value)| {
                let value = cx.mk_expr_kind(SymExprKind::Const(*value));
                cx.mk_bool_kind(SymBoolExprKind::Cmp(SymCmpOp::Eq, var.clone(), value))
            })
            .collect::<Vec<_>>();
        constraints.push(cx.mk_bool_kind(SymBoolExprKind::Cmp(
            SymCmpOp::Eq,
            r.clone(),
            case.expr.clone(),
        )));
        let mut vars = SymbolicVars::default();
        for constraint in &constraints {
            constraint.collect_vars(&mut vars);
        }
        let mut int_query = String::new();
        if write_int_query(cx, &mut int_query, &vars, &constraints).is_err() {
            continue;
        }
        checked.push((case, bv_query(cx, &vars, &constraints), int_query));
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
    let mismatches = checked
        .iter()
        .map(|(case, ..)| case)
        .zip(bv.iter().zip(&int))
        .filter(|(_, (bv, int))| bv.is_none() || bv != int)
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

/// Writes the bit-vector query with plain SMT-LIB semantics, without division narrowing.
fn bv_query(cx: &SymCx, vars: &SymbolicVars, constraints: &[SymBoolExpr]) -> String {
    let mut out = String::new();
    for var in vars {
        let _ = writeln!(out, "(declare-fun {} () (_ BitVec 256))", cx.symbol_name(*var));
    }
    let plan = SmtCsePlan::new(constraints, HashMap::default());
    let writer = SmtCseWriter { cx, plan: &plan };
    for (idx, binding) in plan.bindings.iter().enumerate() {
        out.push_str("(define-fun ");
        binding.write_definition_header(&mut out, idx);
        match binding {
            SmtBinding::Expr(expr) => writer.write_expr(&mut out, expr, Some(idx), None),
            SmtBinding::Bool(expr) => writer.write_bool(&mut out, expr, None, Some(idx)),
        }
        out.push_str(")\n");
    }
    for constraint in constraints {
        out.push_str("(assert ");
        writer.write_bool(&mut out, constraint, None, None);
        out.push_str(")\n");
    }
    out
}

/// Runs a script of `(check-sat) (get-value (r))` blocks and returns `r` per block, or `None`
/// when the block was not `sat`.
fn z3_values(script: &str) -> Vec<Option<U256>> {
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
    let output = String::from_utf8(output.stdout).unwrap();
    let mut values = Vec::new();
    for line in output.lines().map(str::trim) {
        if matches!(line, "unsat" | "unknown") {
            values.push(None);
        } else if let Some(atom) = line.strip_prefix("((r ").map(|rest| rest.trim_end_matches(')'))
        {
            values.push(Some(match atom.strip_prefix("#x") {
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
                let (a, b) = match self.rng.below(3) {
                    0 => {
                        let mask = self.rng.mask();
                        (self.word(depth), self.constant(mask))
                    }
                    1 => (self.bit(depth), self.bit(depth)),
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
