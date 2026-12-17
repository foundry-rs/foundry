//! Recognition of the 512-bit product high word and of the full-precision `mulDiv` quotient.

use super::*;

/// Newton steps that lift the `(3 * d) ^ 2` seed, an inverse modulo `2**4`, to `2**256`.
const MIN_NEWTON_STEPS: usize = 6;

/// Returns `(a, b)` when `minuend - subtrahend` is the high word of `a * b`.
pub(super) fn mul_high_operands<'a>(
    minuend: &'a SymExpr,
    subtrahend: &'a SymExpr,
) -> Option<(&'a SymExpr, &'a SymExpr)> {
    // `(mm - lo) - lt(mm, lo)`.
    if let SymExprKind::BinOp(SymBinOp::Sub, mm, lo) = minuend.kind()
        && is_less_than_word(subtrahend, mm, lo)
    {
        return wide_product_operands(mm, lo);
    }
    // `mm - (lo + lt(mm, lo))`, whose sum is built as `ite(mm < lo, lo + 1, lo)`.
    match subtrahend.kind() {
        SymExprKind::Ite(condition, incremented, lo)
            if is_less_than(condition, minuend, lo) && is_increment_of(incremented, lo) =>
        {
            wide_product_operands(minuend, lo)
        }
        SymExprKind::BinOp(SymBinOp::Add, left, right) => [(left, right), (right, left)]
            .into_iter()
            .find(|(lo, borrow)| is_less_than_word(borrow, minuend, lo))
            .and_then(|(lo, _)| wide_product_operands(minuend, lo)),
        _ => None,
    }
}

/// Returns `(a, b, d)` when `expr` is the 512-by-256-bit `mulDiv(a, b, d)` quotient.
///
/// For any `d != 0` the algorithm computes `floor(a * b / d)` modulo `2**256`, which is `mul_div`.
/// The library's own `mul_high(a, b) < d` check only keeps the quotient from being truncated.
pub(super) fn full_mul_div_operands(expr: &SymExpr) -> Option<(&SymExpr, &SymExpr, &SymExpr)> {
    let SymExprKind::BinOp(SymBinOp::Mul, left, right) = expr.kind() else {
        return None;
    };
    if let Some(inverse) = right.as_const() {
        return constant_shifted_product_operands(left, inverse);
    }
    [(left, right), (right, left)].into_iter().find_map(|(shifted, inverse)| {
        let odd = newton_inverse_operand(inverse)?;
        let (denominator, twos) = word_division_operands(odd)?;
        if !is_lowest_set_bit(twos, denominator) {
            return None;
        }
        exact_shifted_product_operands(shifted, denominator, twos)
    })
}

impl ConstraintContext {
    /// Replaces a recognized `mulDiv` quotient by `mul_div(a, b, d)` once the context proves
    /// `d != 0`, as `mul_high(a, b) < d` does.
    pub(super) fn full_mul_div(&self, cx: &mut SymCx, expr: &SymExpr) -> Option<SymExpr> {
        let (left, right, denominator) = full_mul_div_operands(expr)?;
        let nonzero = self.interval(denominator).is_some_and(|interval| !interval.min.is_zero());
        (nonzero || self.mul_div_fits(cx, left, right, denominator)).then(|| {
            SymExpr::ternop(cx, SymTernOp::MulDiv, left.clone(), right.clone(), denominator.clone())
        })
    }

    /// Returns whether the context proves `mul_high(a, b) < d`, so `d != 0` and `mul_div(a, b, d)`
    /// is `floor(a * b / d)`, not truncated to a word.
    fn mul_div_fits(
        &self,
        cx: &mut SymCx,
        left: &SymExpr,
        right: &SymExpr,
        denominator: &SymExpr,
    ) -> bool {
        let high = SymExpr::binop(cx, SymBinOp::MulHigh, left.clone(), right.clone());
        let below = SymBoolExpr::cmp(cx, SymCmpOp::Ult, high.clone(), denominator.clone());
        let not_above =
            SymBoolExpr::cmp(cx, SymCmpOp::Ule, denominator.clone(), high.clone()).not(cx);
        self.facts.contains(&below)
            || self.facts.contains(&not_above)
            || self
                .interval(&high)
                .zip(self.interval(denominator))
                .is_some_and(|(high, denominator)| high.max < denominator.min)
    }

    /// Conjoins `mul_high(a, b) == 0 && a * b < d` to `mul_div(a, b, d) == 0`, and its negation to
    /// `mul_div(a, b, d) != 0`, once the context proves `mul_high(a, b) < d`.
    ///
    /// Under that bound the quotient is not truncated, so it is zero exactly when the 512-bit
    /// product is below `d`: its high word is zero and the wrapping `a * b` is that product.
    /// Without the bound a truncated quotient is also zero for `a * b = 2**256 * d`. The zero check
    /// is kept, as later uses of the quotient need its value. Keeping it also leaves the result
    /// equivalent when the zero check is part of its own context.
    pub(super) fn normalize_mul_div_zero_check(
        &self,
        cx: &mut SymCx,
        expr: &SymBoolExpr,
    ) -> Option<SymBoolExpr> {
        let (check, negated) = match expr.kind() {
            SymBoolExprKind::Not(check) => (check, true),
            _ => (expr, false),
        };
        let SymExprKind::TernOp(SymTernOp::MulDiv, left, right, denominator) =
            check.zero_check_operand()?.kind()
        else {
            return None;
        };
        if !self.mul_div_fits(cx, left, right, denominator) {
            return None;
        }
        let high = SymExpr::binop(cx, SymBinOp::MulHigh, left.clone(), right.clone());
        let zero_high = SymBoolExpr::eq_word_const(cx, &high, U256::ZERO);
        let low = SymExpr::binop(cx, SymBinOp::Mul, left.clone(), right.clone());
        let low_below = SymBoolExpr::cmp(cx, SymCmpOp::Ult, low, denominator.clone());
        // A kept original is revisited, so only add the equivalent form while the context lacks it.
        if !negated && self.facts.contains(&zero_high) && self.facts.contains(&low_below) {
            return None;
        }
        let below = SymBoolExpr::and(cx, vec![zero_high, low_below]);
        let derived = if negated { below.not(cx) } else { below };
        if self.facts.contains(&derived) || self.bounded_bool_value(&derived) == Some(true) {
            return None;
        }
        Some(SymBoolExpr::and(cx, vec![expr.clone(), derived]))
    }

    /// Records `mul_high(a, b) == 0` as a non-wrapping product.
    pub(super) fn record_zero_mul_high(&mut self, constraint: &SymBoolExpr) {
        if let Some(word) = constraint.zero_check_operand()
            && let SymExprKind::BinOp(SymBinOp::MulHigh, left, right) = word.kind()
        {
            self.non_wrapping_products.insert((left.clone(), right.clone()));
        }
    }
}

/// Decides comparisons between `mul_high(a, b)` and one of its factors.
pub(super) fn normalize_mul_high_factor_cmp(
    cx: &mut SymCx,
    op: SymCmpOp,
    left: &SymExpr,
    right: &SymExpr,
) -> Option<SymBoolExpr> {
    let (small, large, strict) = match op {
        SymCmpOp::Ult => (left, right, true),
        SymCmpOp::Ugt => (right, left, true),
        SymCmpOp::Ule => (left, right, false),
        SymCmpOp::Uge => (right, left, false),
        SymCmpOp::Eq | SymCmpOp::Slt | SymCmpOp::Sgt => return None,
    };
    // `a * b < 2**256 * b`, so `mul_high(a, b) < b` exactly when `b != 0`.
    if is_mul_high_factor(small, large) {
        return Some(if strict {
            SymBoolExpr::eq_word_const(cx, large, U256::ZERO).not(cx)
        } else {
            SymBoolExpr::constant(cx, true)
        });
    }
    if is_mul_high_factor(large, small) {
        return Some(if strict {
            SymBoolExpr::constant(cx, false)
        } else {
            SymBoolExpr::eq_word_const(cx, small, U256::ZERO)
        });
    }
    None
}

/// Rewrites `q + c == k` and `!q == k` for a word quotient `q` to `q == k'`, where a division
/// reaches `MAX` only as `MAX / 1`.
pub(super) fn normalize_quotient_offset_eq(
    cx: &mut SymCx,
    left: &SymExpr,
    right: &SymExpr,
) -> Option<SymBoolExpr> {
    let mut target = right.as_const()?;
    let mut quotient = left;
    loop {
        match quotient.kind() {
            SymExprKind::BinOp(SymBinOp::Add, value, offset)
                if let Some(offset) = offset.as_const() =>
            {
                target = target.wrapping_sub(offset);
                quotient = value;
            }
            SymExprKind::Not(value) => {
                target = !target;
                quotient = value;
            }
            _ => break,
        }
    }
    if let Some((numerator, denominator)) = word_division_operands(quotient)
        && target == U256::MAX
    {
        let unit = SymBoolExpr::eq_word_const(cx, denominator, U256::ONE);
        let max = SymBoolExpr::eq_word_const(cx, numerator, U256::MAX);
        return Some(SymBoolExpr::and(cx, vec![unit, max]));
    }
    let is_quotient = word_division_operands(quotient).is_some()
        || matches!(quotient.kind(), SymExprKind::TernOp(SymTernOp::MulDiv, ..));
    (is_quotient && quotient != left).then(|| SymBoolExpr::eq_word_const(cx, quotient, target))
}

/// Returns `(x, y)` when `word` is the overflow check `x == 0 || (x * y) / x == y`, which holds
/// exactly when `mul_high(x, y) == 0`.
pub(super) fn checked_product_guard_operands(word: &SymExpr) -> Option<(&SymExpr, &SymExpr)> {
    let SymExprKind::BinOp(SymBinOp::Or, left, right) = word.kind() else { return None };
    [(left, right), (right, left)].into_iter().find_map(|(zero_word, quotient_word)| {
        let zero_check = bool_word_condition(zero_word)?;
        let quotient_check = bool_word_condition(quotient_word)?;
        let factor = zero_check.zero_check_operand()?;
        let SymBoolExprKind::Cmp(SymCmpOp::Eq, a, b) = quotient_check.kind() else {
            return None;
        };
        [(a, b), (b, a)].into_iter().find_map(|(quotient, other)| {
            let (product, divisor) = word_division_operands(quotient)?;
            (divisor == factor && is_product_of(product, factor, other)).then_some((factor, other))
        })
    })
}

fn bool_word_condition(word: &SymExpr) -> Option<&SymBoolExpr> {
    match word.kind() {
        SymExprKind::Ite(condition, one, zero)
            if one.as_const() == Some(U256::ONE) && zero.as_const() == Some(U256::ZERO) =>
        {
            Some(condition)
        }
        _ => None,
    }
}

fn is_mul_high_factor(high: &SymExpr, factor: &SymExpr) -> bool {
    matches!(
        high.kind(),
        SymExprKind::BinOp(SymBinOp::MulHigh, left, right) if left == factor || right == factor
    )
}

fn wide_product_operands<'a>(mm: &'a SymExpr, lo: &SymExpr) -> Option<(&'a SymExpr, &'a SymExpr)> {
    let SymExprKind::TernOp(SymTernOp::MulMod, left, right, modulus) = mm.kind() else {
        return None;
    };
    (modulus.as_const() == Some(U256::MAX) && is_product_of(lo, left, right))
        .then_some((left, right))
}

fn is_product_of(expr: &SymExpr, left: &SymExpr, right: &SymExpr) -> bool {
    if let Some((value, shift)) = shifted_operands(expr) {
        return [(left, right), (right, left)]
            .into_iter()
            .any(|(factor, power)| factor == value && is_shift_power(power, shift));
    }
    matches!(
        expr.kind(),
        SymExprKind::BinOp(SymBinOp::Mul, a, b)
            if (a == left && b == right) || (a == right && b == left)
    )
}

/// Returns `(x, n)` for `x << n`, the low word of the product `x * 2**n` for every `n`.
pub(in super::super) fn shifted_operands(expr: &SymExpr) -> Option<(&SymExpr, &SymExpr)> {
    let SymExprKind::BinOp(SymBinOp::Shl, value, shift) = expr.kind() else { return None };
    Some((value, shift))
}

/// Returns `1 << n`, the constant `2**n` for a constant `n`.
pub(in super::super) fn shift_power(cx: &mut SymCx, shift: &SymExpr) -> SymExpr {
    let one = SymExpr::one(cx);
    SymExpr::binop(cx, SymBinOp::Shl, one, shift.clone())
}

/// Returns whether `power` is the constant `2**n` for the constant shift amount `n`.
fn is_shift_power(power: &SymExpr, shift: &SymExpr) -> bool {
    power
        .as_const()
        .filter(|power| power.is_power_of_two())
        .is_some_and(|power| shift.as_const() == Some(U256::from(power.trailing_zeros())))
}

fn is_less_than_word(word: &SymExpr, left: &SymExpr, right: &SymExpr) -> bool {
    matches!(
        word.kind(),
        SymExprKind::Ite(condition, one, zero)
            if one.as_const() == Some(U256::ONE)
                && zero.as_const() == Some(U256::ZERO)
                && is_less_than(condition, left, right)
    )
}

fn is_less_than(condition: &SymBoolExpr, left: &SymExpr, right: &SymExpr) -> bool {
    match condition.kind() {
        SymBoolExprKind::Cmp(SymCmpOp::Ult, a, b) => a == left && b == right,
        SymBoolExprKind::Cmp(SymCmpOp::Ugt, a, b) => a == right && b == left,
        _ => false,
    }
}

fn is_increment_of(expr: &SymExpr, value: &SymExpr) -> bool {
    matches!(
        expr.kind(),
        SymExprKind::BinOp(SymBinOp::Add, a, one) if a == value && one.as_const() == Some(U256::ONE)
    )
}

/// Returns `d` when `expr` is at least [`MIN_NEWTON_STEPS`] of `inv * (2 - d * inv)` over the
/// `(3 * d) ^ 2` seed, the inverse of an odd `d` modulo `2**256`.
fn newton_inverse_operand(mut expr: &SymExpr) -> Option<&SymExpr> {
    let mut odd = None;
    let mut steps = 0;
    loop {
        match expr.kind() {
            SymExprKind::BinOp(SymBinOp::Xor, seed, two)
                if two.as_const() == Some(U256::from(2)) =>
            {
                let SymExprKind::BinOp(SymBinOp::Mul, value, three) = seed.kind() else {
                    return None;
                };
                let matches = three.as_const() == Some(U256::from(3))
                    && odd.is_none_or(|odd| odd == value)
                    && steps >= MIN_NEWTON_STEPS;
                return matches.then_some(value);
            }
            SymExprKind::BinOp(SymBinOp::Mul, left, right) => {
                let (previous, value) = [(left, right), (right, left)].into_iter().find_map(
                    |(previous, correction)| {
                        let SymExprKind::BinOp(SymBinOp::Sub, two, product) = correction.kind()
                        else {
                            return None;
                        };
                        let SymExprKind::BinOp(SymBinOp::Mul, a, b) = product.kind() else {
                            return None;
                        };
                        if two.as_const() != Some(U256::from(2)) {
                            return None;
                        }
                        if a == previous {
                            Some((previous, b))
                        } else if b == previous {
                            Some((previous, a))
                        } else {
                            None
                        }
                    },
                )?;
                if odd.is_some_and(|odd| odd != value) {
                    return None;
                }
                odd = Some(value);
                steps += 1;
                expr = previous;
            }
            _ => return None,
        }
    }
}

/// Returns whether `twos` is `(0 - d) & d`, the lowest set bit of `d`.
fn is_lowest_set_bit(twos: &SymExpr, denominator: &SymExpr) -> bool {
    let SymExprKind::BinOp(SymBinOp::And, left, right) = twos.kind() else {
        return false;
    };
    (left == denominator && is_negation_of(right, denominator))
        || (right == denominator && is_negation_of(left, denominator))
}

fn is_negation_of(expr: &SymExpr, value: &SymExpr) -> bool {
    matches!(
        expr.kind(),
        SymExprKind::BinOp(SymBinOp::Sub, zero, negated)
            if zero.as_const() == Some(U256::ZERO) && negated == value
    )
}

/// Returns `(a, b, d)` when `expr` is the low word of `(a * b - a * b % d) / twos`: the exact
/// low quotient `(lo - rem) / twos` joined with `(high - borrow) * (2**256 / twos)`.
fn exact_shifted_product_operands<'a>(
    expr: &'a SymExpr,
    denominator: &'a SymExpr,
    twos: &SymExpr,
) -> Option<(&'a SymExpr, &'a SymExpr, &'a SymExpr)> {
    let SymExprKind::BinOp(SymBinOp::Or, left, right) = expr.kind() else {
        return None;
    };
    [(left, right), (right, left)].into_iter().find_map(|(low, shifted_high)| {
        let (difference, low_twos) = word_division_operands(low)?;
        let SymExprKind::BinOp(SymBinOp::Mul, high_part, flip) = shifted_high.kind() else {
            return None;
        };
        if low_twos != twos {
            return None;
        }
        [(high_part, flip), (flip, high_part)].into_iter().find_map(|(high_part, flip)| {
            let (a, b) = exact_product_parts(difference, high_part, denominator)?;
            is_inverse_shift(flip, twos).then_some((a, b, denominator))
        })
    })
}

/// Returns `(a, b, d)` when `expr * inverse` is the quotient for a constant `d`, whose steps
/// construction folds: `(a * b - r) >> k` joined with `(high - borrow) << (256 - k)`, `a * b - r`
/// alone for an odd `d`, or `mul_div(a, d, 2**k)` for `d` a factor, whose remainder is zero, where
/// `r = mulmod(a, b, d)`, `k` counts the trailing zero bits of `d`, and `inverse` is the inverse
/// of `d >> k` modulo `2**256`.
fn constant_shifted_product_operands(
    expr: &SymExpr,
    inverse: U256,
) -> Option<(&SymExpr, &SymExpr, &SymExpr)> {
    let inverts = |value: U256, shift: usize| {
        value.trailing_zeros() == shift && (value >> shift).wrapping_mul(inverse) == U256::ONE
    };
    if let SymExprKind::TernOp(SymTernOp::MulDiv, a, d, power) = expr.kind() {
        let shift = power.as_const().filter(|power| power.is_power_of_two())?.trailing_zeros();
        return d.as_const().is_some_and(|value| inverts(value, shift)).then_some((a, d, d));
    }
    let (low, high, shift) = match joined_shift_parts(expr) {
        Some((low, high, shift)) => (low, Some(high), shift),
        None => (expr, None, 0),
    };
    let SymExprKind::BinOp(SymBinOp::Sub, lo, remainder) = low.kind() else { return None };
    let SymExprKind::TernOp(SymTernOp::MulMod, a, b, denominator) = remainder.kind() else {
        return None;
    };
    let value = denominator.as_const().filter(|value| !value.is_zero())?;
    if !inverts(value, shift) {
        return None;
    }
    let exact = match high {
        Some(high) => exact_product_parts(low, high, denominator).is_some(),
        None => is_product_of(lo, a, b),
    };
    exact.then_some((a, b, denominator))
}

/// Returns `(a, b, n)` when `expr` is `(mul_high(a, b) << (256 - n)) | ((a * b) >> n)` for a
/// constant `n` below 256, which is `a * b / 2**n`.
pub(super) fn wide_shift_quotient_operands(expr: &SymExpr) -> Option<(&SymExpr, &SymExpr, usize)> {
    let (low, high, shift) = joined_shift_parts(expr)?;
    let SymExprKind::BinOp(SymBinOp::MulHigh, a, b) = high.kind() else { return None };
    is_product_of(low, a, b).then_some((a, b, shift))
}

/// Returns `(low, high, k)` when `expr` is `(low >> k) | (high << (256 - k))` for a constant `k`
/// below 256.
fn joined_shift_parts(expr: &SymExpr) -> Option<(&SymExpr, &SymExpr, usize)> {
    let SymExprKind::BinOp(SymBinOp::Or, left, right) = expr.kind() else {
        return None;
    };
    [(left, right), (right, left)].into_iter().find_map(|(low, high)| {
        let SymExprKind::BinOp(SymBinOp::Shr, low, low_shift) = low.kind() else {
            return None;
        };
        let SymExprKind::BinOp(SymBinOp::Shl, high, high_shift) = high.kind() else {
            return None;
        };
        let shift = low_shift.as_const().filter(|shift| *shift < U256::from(256))?;
        (high_shift.as_const()? == U256::from(256) - shift).then_some((
            low,
            high,
            shift.to::<usize>(),
        ))
    })
}

/// Returns `(a, b)` when `low` is `a * b - r` and `high` is `mul_high(a, b) - lt(a * b, r)` for
/// `r = mulmod(a, b, d)`.
///
/// When `d` is `a` or `b`, construction folds `r` to zero, which also drops the subtraction and
/// the borrow: `low` is `a * b` and `high` is `mul_high(a, b)`.
fn exact_product_parts<'a>(
    low: &'a SymExpr,
    high: &'a SymExpr,
    denominator: &SymExpr,
) -> Option<(&'a SymExpr, &'a SymExpr)> {
    if let SymExprKind::BinOp(SymBinOp::Sub, lo, remainder) = low.kind()
        && let SymExprKind::TernOp(SymTernOp::MulMod, a, b, modulus) = remainder.kind()
        && let SymExprKind::BinOp(SymBinOp::Sub, high_word, borrow) = high.kind()
        && modulus == denominator
        && is_product_of(lo, a, b)
        && is_mul_high_of(high_word, a, b)
        && is_less_than_word(borrow, lo, remainder)
    {
        return Some((a, b));
    }
    let SymExprKind::BinOp(SymBinOp::Mul, a, b) = low.kind() else { return None };
    ((a == denominator || b == denominator) && is_mul_high_of(high, a, b)).then_some((a, b))
}

fn is_mul_high_of(expr: &SymExpr, a: &SymExpr, b: &SymExpr) -> bool {
    matches!(
        expr.kind(),
        SymExprKind::BinOp(SymBinOp::MulHigh, left, right)
            if (left == a && right == b) || (left == b && right == a)
    )
}

/// Returns whether `expr` is `(0 - twos) / twos + 1`, which is `2**256 / twos` modulo `2**256`.
fn is_inverse_shift(expr: &SymExpr, twos: &SymExpr) -> bool {
    let SymExprKind::BinOp(SymBinOp::Add, quotient, one) = expr.kind() else {
        return false;
    };
    one.as_const() == Some(U256::ONE)
        && word_division_operands(quotient)
            .is_some_and(|(negated, divisor)| divisor == twos && is_negation_of(negated, twos))
}

/// Returns `(n, d)` for `n / d`, also in the `ite(d == 0, 0, n / d)` form of the EVM `DIV`.
pub(super) fn word_division_operands(expr: &SymExpr) -> Option<(&SymExpr, &SymExpr)> {
    let division = match expr.kind() {
        SymExprKind::Ite(condition, zero, division) if zero.as_const() == Some(U256::ZERO) => {
            let (_, denominator) = division.udiv_operands()?;
            (condition.zero_check_operand() == Some(denominator)).then_some(division)?
        }
        _ => expr,
    };
    division.udiv_operands()
}

/// Returns `n` for the rounded product `(n / t) * t`. The EVM `DIV` may still carry its guard
/// selecting zero for `t == 0`.
pub(super) fn rounded_down_dividend(product: &SymExpr) -> Option<&SymExpr> {
    let SymExprKind::BinOp(SymBinOp::Mul, left, right) = product.kind() else { return None };
    [(left, right), (right, left)].into_iter().find_map(|(quotient, factor)| {
        word_division_operands(quotient).and_then(|(n, t)| (t == factor).then_some(n))
    })
}
