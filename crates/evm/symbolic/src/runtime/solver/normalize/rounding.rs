//! Rounding relations between a rounded multiple and its original dividend.
//!
//! These bounds describe mathematical differences, not wrapping EVM subtractions.
//! They are consumed only where the sign or a non-wrapping product is established.

use super::{
    ConstraintContext, HashMap, MAX_LOCAL_ANALYSIS_NODES, SymBinOp, SymBoolExpr, SymBoolExprKind,
    SymCmpOp, SymExpr, SymExprKind, U256, WordInterval, euclidean_sum_dividend,
    rounded_down_dividend,
};

/// `anchor - below <= rounded <= anchor + above` over mathematical integers.
struct RoundingBounds<'a> {
    anchor: &'a SymExpr,
    below: U256,
    above: U256,
}

impl ConstraintContext {
    /// Matches `(dividend / d) * d` for a positive constant `d`.
    pub(super) fn rounded_product_operands(expr: &SymExpr) -> Option<(&SymExpr, U256)> {
        let (quotient, factor) = Self::constant_mul_operands(expr)?;
        let (dividend, divisor) = quotient.udiv_operands()?;
        (divisor.as_const() == Some(factor) && !factor.is_zero()).then_some((dividend, factor))
    }

    // Requesting an anchor preserves the raw dividend relation even when a safe
    // offset also exposes a relation to the pre-offset value. With no requested
    // anchor, prefer the shifted relation for quotient cancellation.
    fn rounding_bounds<'a>(
        &self,
        expr: &'a SymExpr,
        anchor: Option<&SymExpr>,
    ) -> Option<RoundingBounds<'a>> {
        let mut remaining = MAX_LOCAL_ANALYSIS_NODES;
        self.rounding_bounds_cached(expr, anchor, &mut HashMap::default(), &mut remaining)
    }

    fn rounding_bounds_cached<'a>(
        &self,
        expr: &'a SymExpr,
        anchor: Option<&SymExpr>,
        intervals: &mut HashMap<SymExpr, Option<WordInterval>>,
        remaining: &mut usize,
    ) -> Option<RoundingBounds<'a>> {
        let (dividend, divisor) = Self::rounded_product_operands(expr)?;
        // Euclidean division: q*d = dividend - remainder, 0 <= remainder < d.
        // In particular, q*d <= dividend <= MAX, so the rescaling cannot wrap.
        let width = divisor - U256::ONE;
        let raw = RoundingBounds { anchor: dividend, below: width, above: U256::ZERO };
        if anchor == Some(dividend) {
            return Some(raw);
        }
        let offset = match dividend.kind() {
            SymExprKind::BinOp(SymBinOp::Add, anchor, bias)
                if let Some(bias) = bias.as_const()
                    && bias <= width =>
            {
                Some((anchor, bias, bias))
            }
            SymExprKind::BinOp(SymBinOp::Sub, sum, one)
                if one.as_const() == Some(U256::ONE)
                    && let SymExprKind::BinOp(SymBinOp::Add, anchor, bias) = sum.kind()
                    && bias.as_const() == Some(divisor) =>
            {
                // Preserve the intermediate addition in `(anchor + d) - 1`.
                Some((anchor, width, divisor))
            }
            _ => None,
        };
        if let Some((anchor, bias, addition)) = offset
            && self
                .interval_cached(anchor, intervals, remaining)
                .is_some_and(|range| range.max.checked_add(addition).is_some())
        {
            // For dividend = anchor + bias, the error is bias - remainder.
            return Some(RoundingBounds { anchor, below: width - bias, above: bias });
        }
        // An unproved offset remains opaque. A bound on a wrapped sum cannot
        // justify removing that sum from the relation.
        Some(raw)
    }

    /// A nonnegative rounding error smaller than a divisor preserves its quotient.
    pub(super) fn quotient_of_rounded_product<'a>(&self, expr: &'a SymExpr) -> Option<&'a SymExpr> {
        let (numerator, divisor) = expr.udiv_operands()?;
        let bounds = self.rounding_bounds(numerator, None)?;
        let minimum =
            divisor.as_const().or_else(|| self.unsigned_lower_bounds.get(divisor).copied())?;
        if !bounds.below.is_zero() || bounds.above >= minimum {
            return None;
        }
        let SymExprKind::BinOp(SymBinOp::Mul, left, right) = bounds.anchor.kind() else {
            return None;
        };
        let value = if left == divisor {
            right
        } else if right == divisor {
            left
        } else {
            return None;
        };
        // The anchor is an EVM word. Cancelling a factor requires independent
        // evidence that its mathematical product did not wrap.
        self.mul_cannot_overflow_256(value, divisor).then_some(value)
    }

    pub(super) fn rounding_comparison_value(&self, expr: &SymBoolExpr) -> Option<bool> {
        if let SymBoolExprKind::Not(inner) = expr.kind() {
            return self.rounding_comparison_value(inner).map(|value| !value);
        }
        let SymBoolExprKind::Cmp(op, left, right) = expr.kind() else { return None };
        for (rounded, anchor, op) in [
            (left, right, *op),
            (
                right,
                left,
                match op {
                    SymCmpOp::Ult => SymCmpOp::Ugt,
                    SymCmpOp::Ule => SymCmpOp::Uge,
                    SymCmpOp::Ugt => SymCmpOp::Ult,
                    SymCmpOp::Uge => SymCmpOp::Ule,
                    other => *other,
                },
            ),
        ] {
            if let Some(bounds) = self.rounding_bounds(rounded, Some(anchor))
                && bounds.anchor == anchor
            {
                match op {
                    SymCmpOp::Uge if bounds.below.is_zero() => return Some(true),
                    SymCmpOp::Ult if bounds.below.is_zero() => return Some(false),
                    SymCmpOp::Ule if bounds.above.is_zero() => return Some(true),
                    SymCmpOp::Ugt if bounds.above.is_zero() => return Some(false),
                    _ => {}
                }
            }
        }
        None
    }

    /// Decides a comparison between a division result and one of its operands.
    ///
    /// With a nonzero divisor, `a % d < d` and `a / d <= a`. For every divisor, `a % d <= a` and
    /// `(a / d) * k <= a` once `k <= d`. With a nonzero `k`, `x * y / k <= x` once `y <= k`, even
    /// if `x * y` wraps. With a nonzero `y + z` that cannot wrap, `x * y / (y + z) <= x`, strictly
    /// for nonzero `x` and `z`. The Euclidean sum `(a / d) * d + a % d` is `a`, so each summand is
    /// at most the other's complement. With a nonzero divisor, `a / d <= (a - 1) / d + 1`, also
    /// when selected by `a != 0`, and `(x * y - 1) / d + 1 <= x` once `y <= d` and `x * y` is
    /// nonzero or selected away when zero, even if `x * y` wraps, and so is Solmate's and Solady's
    /// `x * y / d + (x * y % d != 0)`. With a nonzero divisor, `(x * y + c) / d <= x` once
    /// `y <= d` and `c < d`, also with `x * y` rounded down to a multiple `(x * y / t) * t` and
    /// with `x` replaced by a factor proved at most `x`.
    /// Another conjunct's cross-multiplied `x * k <= y * l` also decides `x <= y` once `k` is
    /// positive, `l <= k`, and `x * k` cannot wrap.
    /// A shift `x >> k <= x`, and a shifted product `(x * y) >> k <= x` once `y <= 2**k`, even
    /// when `x * y` wraps.
    /// A weighted sum `p * u + q * (k - u)` is at least `b * k` for a lower bound `b` on `p` and
    /// `q` once neither product nor the sum can wrap.
    /// The shares `w * a / k + w * b / k <= w` once `a + b <= k`, and `n <= ceil(n / d) * d` for a
    /// nonzero `d` once the multiple cannot wrap. With a nonzero `d` and an `n + d` that cannot
    /// wrap, `n / d <= (n + d - 1) / d <= n / d + 1`, and `(n + e) / d <= n / d + 1` for any
    /// `e <= d` once `n / d + 1` cannot wrap, since a wrapped `n + e` only shrinks the dividend.
    /// A difference `a - b` is at most `x` once `b <= a` and `a <= x`. An interpolation
    /// `a + (c - a) * t / d` is at most `c`, and a decay `c - (c - a) * t / d` is at least `a`,
    /// once `a <= c` and the quotient is at most `c - a`.
    /// A weighted average `(p * u + q * v) / k` with `u + v <= k` is at most a bound on `p` and
    /// `q`, also rounded up as `(p * u + q * v + (k - 1)) / k`. Another conjunct's `x <= m * d`
    /// bounds `x / d` by `m` for a nonzero `d`, and also `x` rounded up as `(x - 1) / d + 1`,
    /// `x / d + (x % d != 0)`, `(x + d - 1) / d` or `(x + e) / d` with `e < d`. A virtual-share
    /// conversion `x * (a + 1) / (b + k)` is at most `a` once `x <= b`, the constant `k` is at
    /// least 1, and `b + k` cannot wrap.
    /// The next multiple of a nonzero `d` after `n` is above `n`, and at most `d` above it, once
    /// `n + d` cannot wrap.
    /// A remainder `x % (s + 1)` is at most `s`, so `a + x % (c - a + 1)` is at most `c` once
    /// `a <= c`.
    /// A sum minus part of one addend, `(c + y) - p`, is at least `y` once `p <= c` and `c + y`
    /// cannot wrap.
    /// A capped multiple `x * m / k` is at most `x * c` for constants `c` and `k` once
    /// `m <= c * k` and `x * c` cannot wrap.
    pub(super) fn division_comparison_value(&self, expr: &SymBoolExpr) -> Option<bool> {
        if let SymBoolExprKind::Not(inner) = expr.kind() {
            return self.division_comparison_value(inner).map(|value| !value);
        }
        let SymBoolExprKind::Cmp(op, left, right) = expr.kind() else { return None };
        let mut intervals = HashMap::default();
        let mut remaining = MAX_LOCAL_ANALYSIS_NODES;
        let mut order = |small, large| {
            self.division_order(small, large, &mut intervals, &mut remaining).or_else(|| {
                self.asserts_scaled_order(small, large, &mut intervals, &mut remaining)
                    .then_some(false)
            })
        };
        if let Some(strict) = order(left, right) {
            return match op {
                SymCmpOp::Ule => Some(true),
                SymCmpOp::Ugt => Some(false),
                SymCmpOp::Ult if strict => Some(true),
                SymCmpOp::Uge if strict => Some(false),
                _ => None,
            };
        }
        if let Some(strict) = order(right, left) {
            return match op {
                SymCmpOp::Uge => Some(true),
                SymCmpOp::Ult => Some(false),
                SymCmpOp::Ugt if strict => Some(true),
                SymCmpOp::Ule if strict => Some(false),
                _ => None,
            };
        }
        // Guards in both directions can bound each side by the other, so only try the direction
        // whose non-strict bound decides the operator.
        let (small, large, value) = match op {
            SymCmpOp::Ule => (left, right, true),
            SymCmpOp::Ugt => (left, right, false),
            SymCmpOp::Uge => (right, left, true),
            SymCmpOp::Ult => (right, left, false),
            _ => return None,
        };
        self.asserts_quotient_bound(small, large, &mut intervals, &mut remaining).then_some(value)
    }

    /// Returns whether a division shape proves `small <= large`, and whether the order is strict.
    ///
    /// Intervals share the caller's cache and node budget, so a chain of nested subtractions is
    /// analyzed once instead of once per level.
    fn division_order(
        &self,
        small: &SymExpr,
        large: &SymExpr,
        intervals: &mut HashMap<SymExpr, Option<WordInterval>>,
        remaining: &mut usize,
    ) -> Option<bool> {
        // The overflow rewrite turns a checked `a + b` into `~a < b` before `d != 0` resolves the
        // division guards, so a symbolic divisor's Euclidean sum is not folded to `x`. That sum is
        // `x` and cannot wrap, so `b <= ~a`. Two shares of one whole cannot wrap either.
        if let SymExprKind::Not(base) = large.kind()
            && (euclidean_sum_dividend(base, small).is_some()
                || self.shares_whole(base, small, None, intervals, remaining).is_some())
        {
            return Some(false);
        }
        // `ceil(x * y / d) <= x` for `y <= d`, as for Balancer's `mulUp` fee on an amount. A
        // nonzero `p = x * y` is at most `x * d` over the integers, a wrapped product only shrinks,
        // so `(p - 1) / d + 1 <= x`. The product must be nonzero, or selected away when zero:
        // `ceil_div_operands` only accepts an `Ite` that selects zero for a zero product, or the
        // exact mod-based ceiling of Solmate's `mulDivUp`, which is zero for a zero product.
        if let Some((product, divisor)) = ceil_div_operands(small)
            && let SymExprKind::BinOp(SymBinOp::Mul, left, right) = product.kind()
            && let Some(factor) =
                (left == large).then_some(right).or((right == large).then_some(left))
            && (matches!(small.kind(), SymExprKind::Ite(..))
                || self
                    .interval_cached(product, intervals, remaining)
                    .is_some_and(|range| !range.min.is_zero()))
            && self
                .interval_cached(divisor, intervals, remaining)
                .is_some_and(|range| !range.min.is_zero())
            && self.factor_within_divisor(factor, divisor, intervals, remaining)
        {
            return Some(false);
        }
        // Two shares sum to at most their whole.
        if let SymExprKind::BinOp(SymBinOp::Add, first, second) = small.kind()
            && self.shares_whole(first, second, Some(large), intervals, remaining).is_some()
        {
            return Some(false);
        }
        // A weighted sum rounded up as `(s + (k - 1)) / k`, as Seaport 1.0's reference
        // `AmountDeriver` does for consideration amounts, adds less than `k` to a dividend at most
        // `b * k`, so the quotient stays at most `b`. A wrapped sum only lowers the dividend, and
        // `k - 1`, which optimized solc emits as `k + MAX`, is exact for the nonzero `k`. The whole
        // dividend is tried first, so an unrounded sum with a `k - 1` product is kept whole.
        if let Some((dividend, divisor)) = small.udiv_operands()
            && (self.weighted_within(dividend, divisor, large, intervals, remaining)
                || matches!(dividend.kind(), SymExprKind::BinOp(SymBinOp::Add, a, b)
                if [(a, b), (b, a)].into_iter().any(|(sum, rounding)| {
                    rounding.constant_difference(divisor) == Some(U256::MAX)
                        && self.weighted_within(sum, divisor, large, intervals, remaining)
                })))
        {
            return Some(false);
        }
        // `b * k <= p * u + q * (k - u)` once `b <= p`, `b <= q`, and neither product nor the sum
        // wraps, so an interpolation stays at least its lower endpoint, as for Seaport's offer
        // amounts rounded down. Over the integers the sum is at least `b * u + b * (k - u)` when
        // `u <= k`, and at least `p * u >= b * u >= b * k` otherwise; a wrapped `b * k` is smaller.
        if let SymExprKind::BinOp(SymBinOp::Mul, x, y) = small.kind()
            && let SymExprKind::BinOp(SymBinOp::Add, first, second) = large.kind()
            && let (
                SymExprKind::BinOp(SymBinOp::Mul, p1, u1),
                SymExprKind::BinOp(SymBinOp::Mul, q1, v1),
            ) = (first.kind(), second.kind())
            && [(x, y), (y, x)].into_iter().any(|(bound, k)| {
                [(p1, u1, q1, v1), (u1, p1, q1, v1), (p1, u1, v1, q1), (u1, p1, v1, q1)]
                    .into_iter()
                    .any(|(p, u, q, v)| {
                        [(u, v), (v, u)].into_iter().any(|(u, v)| {
                            matches!(v.kind(), SymExprKind::BinOp(SymBinOp::Sub, total, part)
                                if total == k && part == u)
                        }) && self.factor_within_divisor(bound, p, intervals, remaining)
                            && self.factor_within_divisor(bound, q, intervals, remaining)
                    })
            })
            && self.mul_cannot_overflow_256_cached(p1, u1, intervals, remaining)
            && self.mul_cannot_overflow_256_cached(q1, v1, intervals, remaining)
            && self.sum_cannot_wrap(first, second, intervals, remaining)
        {
            return Some(false);
        }
        // `x * (a + 1) / (b + k) <= a` once `x <= b`, the constant `k` is at least 1, and `b + k`
        // cannot wrap, as in Morpho Blue's `toAssetsDown` virtual-share conversion, or an ERC4626
        // `mulDiv` whose product fits in a word: over the integers
        // `x * (a + 1) <= b * (a + 1) < (b + k) * (a + 1)`. A wrapped product only shrinks the
        // dividend, and a wrapped `a + 1` needs `a == MAX`, which bounds every word.
        if let Some((dividend, divisor)) = small.udiv_operands()
            && let SymExprKind::BinOp(SymBinOp::Mul, p, q) = dividend.kind()
            && let SymExprKind::BinOp(SymBinOp::Add, b, k) = divisor.kind()
            && k.as_const().is_some_and(|k| !k.is_zero())
            && [(p, q), (q, p)].into_iter().any(|(x, scale)| {
                matches!(scale.kind(), SymExprKind::BinOp(SymBinOp::Add, a, one)
                    if a == large && one.as_const() == Some(U256::ONE))
                    && self.factor_within_divisor(x, b, intervals, remaining)
            })
            && self.sum_cannot_wrap(b, k, intervals, remaining)
        {
            return Some(false);
        }
        // The same sum compared with `(b + 1) * k`, as written in the source or as
        // `normalize_udiv_comparison` cross-multiplies the quotient form, is at most `b * k`, so
        // strictly below it once `b + 1` and that product do not wrap. So is a pro-rata share of
        // `b * k`, and a capped multiple `x * m` of `b = x * c` with `m <= c * k`.
        if let SymExprKind::BinOp(SymBinOp::Mul, x, y) = large.kind()
            && [(x, y), (y, x)].into_iter().any(|(multiplier, divisor)| {
                matches!(multiplier.kind(), SymExprKind::BinOp(SymBinOp::Add, bound, one)
                    if one.as_const() == Some(U256::ONE)
                        && self
                            .interval_cached(bound, intervals, remaining)
                            .is_some_and(|bound| bound.max < U256::MAX)
                        && self.mul_cannot_overflow_256_cached(
                            multiplier, divisor, intervals, remaining,
                        )
                        && (self.weighted_within(small, divisor, bound, intervals, remaining)
                            || self.share_within(small, bound, divisor, intervals, remaining)
                            || self.capped_multiple(small, bound, divisor, intervals, remaining)))
            })
        {
            return Some(true);
        }
        // `n <= ceil(n / d) * d` for a nonzero `d`, rounding up as `(n + d - 1) / d`, as
        // OpenZeppelin's `ceilDiv`, or as the mod-based `n / d + (n % d != 0)`. Over the integers
        // the multiple lies in `[n, n + d - 1]`, so it cannot wrap once `n + d` does not, from
        // value ranges or a checked addition's `d <= ~n` guard. A checked product also covers
        // `ceilDiv`, whose zero `n` makes the bound trivial.
        if let SymExprKind::BinOp(SymBinOp::Mul, left, right) = large.kind()
            && let Some(divisor) =
                [(left, right), (right, left)].into_iter().find_map(|(ceiling, divisor)| {
                    let fits = if ceil_div_operands(ceiling) == Some((small, divisor)) {
                        self.mul_cannot_overflow_256_cached(ceiling, divisor, intervals, remaining)
                            || self.sum_cannot_wrap(small, divisor, intervals, remaining)
                    } else {
                        ceil_sum_operands(ceiling) == Some((small, divisor))
                            && self.sum_cannot_wrap(small, divisor, intervals, remaining)
                    };
                    fits.then_some(divisor)
                })
            && self
                .interval_cached(divisor, intervals, remaining)
                .is_some_and(|range| !range.min.is_zero())
        {
            return Some(false);
        }
        // The next multiple `(q + 1) * d` after `n = q * d + r` with `r < d` is strictly above
        // `n`, as for the next epoch boundary. Over the integers it is `n - r + d <= n + d`, so it
        // cannot wrap once `n + d` does not, and `(n + d) / d` is then `q + 1`. SMT's `n / 0` is
        // all ones, so `d` must be nonzero.
        if let Some(divisor) = next_multiple_divisor(large, small)
            && self
                .interval_cached(divisor, intervals, remaining)
                .is_some_and(|range| !range.min.is_zero())
            && self.sum_cannot_wrap(small, divisor, intervals, remaining)
        {
            return Some(true);
        }
        // With `n = q * d + r` and `r < d`, `(n + d - 1) / d` is `q` or `q + 1`, so it lies between
        // `n / d` and `n / d + 1`. A wrapped `n + d` breaks the lower bound and lets `n / d + 1`
        // wrap at `n = MAX`, `d = 1`. A zero `d` makes both quotients all ones, which breaks the
        // upper bound. Any addend `e <= d` keeps `n + e < (q + 2) * d`, so half-up rounding as in
        // Aave's WadRayMath, `(n + d / 2) / d`, is also at most `n / d + 1` once `n / d + 1` does
        // not wrap, which needs `d >= 2` or `n < MAX`. A wrapped `n + e` only shrinks the
        // dividend. `e <= d` comes from equality, another conjunct, or value ranges, and otherwise
        // from a recursion charged to the budget.
        let ceiling = match large.kind() {
            SymExprKind::BinOp(SymBinOp::Add, quotient, one)
                if one.as_const() == Some(U256::ONE) =>
            {
                quotient.udiv_operands().and_then(|(n, d)| {
                    if ceil_sum_operands(small) == Some((n, d)) {
                        return Some((n, d, None));
                    }
                    let sum = small.udiv_operands().filter(|&(_, x)| x == d)?.0;
                    let SymExprKind::BinOp(SymBinOp::Add, a, b) = sum.kind() else { return None };
                    let addend = (a == n).then_some(b).or((b == n).then_some(a))?;
                    Some((n, d, Some(addend)))
                })
            }
            _ => ceil_sum_operands(large)
                .filter(|&floor| small.udiv_operands() == Some(floor))
                .map(|(n, d)| (n, d, None)),
        };
        if let Some((n, d, addend)) = ceiling
            && let Some(range) =
                self.interval_cached(d, intervals, remaining).filter(|range| !range.min.is_zero())
            && match addend {
                None => self.sum_cannot_wrap(n, d, intervals, remaining),
                Some(e) => {
                    (range.min >= U256::from(2)
                        || self
                            .interval_cached(n, intervals, remaining)
                            .is_some_and(|n| n.max < U256::MAX))
                        && (self.factor_within_divisor(e, d, intervals, remaining)
                            || remaining.checked_sub(1).is_some_and(|left| {
                                *remaining = left;
                                self.division_order(e, d, intervals, remaining).is_some()
                            }))
                }
            }
        {
            return Some(false);
        }
        // A sum minus at most one of its addends is at least the other addend.
        if let SymExprKind::BinOp(SymBinOp::Sub, sum, part) = large.kind()
            && self
                .addends_within_difference(sum, part, intervals, remaining)
                .contains(&Some(small))
        {
            return Some(false);
        }
        // Linear decay `e <= s - (s - e) * t / d`, as in a Dutch auction price or a descending
        // ramp.
        if let SymExprKind::BinOp(SymBinOp::Sub, start, quotient) = large.kind()
            && self.offset_within_span(small, start, quotient, intervals, remaining)
        {
            return Some(false);
        }
        let nonzero = |range: Option<WordInterval>| range.is_some_and(|range| !range.min.is_zero());
        let mut interval = |expr: &SymExpr| self.interval_cached(expr, intervals, remaining);
        match small.kind() {
            SymExprKind::BinOp(SymBinOp::URem, dividend, divisor) => {
                if dividend == large {
                    return Some(false);
                }
                if divisor == large && nonzero(interval(divisor)) {
                    return Some(true);
                }
                // `x % (s + 1) <= s`, as when a value is bounded into a range. A wrapped `s + 1`
                // needs `s == MAX`, which bounds every word.
                matches!(divisor.kind(), SymExprKind::BinOp(SymBinOp::Add, span, one)
                    if span == large && one.as_const() == Some(U256::ONE))
                .then_some(false)
            }
            SymExprKind::BinOp(SymBinOp::UDiv, dividend, divisor) => {
                if dividend == large {
                    return nonzero(interval(divisor)).then_some(false);
                }
                // `x / d <= (x - 1) / d + 1` for `d >= 1`, as in OpenZeppelin's `ceilDiv`: for
                // `x >= 1` the quotients differ by at most one and the sum cannot wrap, and
                // `0 / d` is zero. SMT's `x / 0` is all ones, so `d` must be nonzero.
                if ceil_div_operands(large) == Some((dividend, divisor)) {
                    return nonzero(interval(divisor)).then_some(false);
                }
                // When `y + z` is nonzero and does not wrap, `x * y / (y + z) <= x`, strictly once
                // `x` and `z` are nonzero, since `x * y < x * (y + z)`. A wrapped product only
                // shrinks the dividend. `UDiv` by zero is all ones, so the divisor must be nonzero.
                // A checked addition's guard rules out the wrap, as in Uniswap V2's `getAmountOut`.
                if let SymExprKind::BinOp(SymBinOp::Mul, left, right) = dividend.kind()
                    && let SymExprKind::BinOp(SymBinOp::Add, a, b) = divisor.kind()
                    && let Some(other) = [(left, right), (right, left)]
                        .into_iter()
                        .find_map(|(x, y)| (x == large).then_some(y))
                    && let Some(rest) =
                        [(a, b), (b, a)].into_iter().find_map(|(y, z)| (y == other).then_some(z))
                    && self.sum_cannot_wrap(other, rest, intervals, remaining)
                    && nonzero(self.interval_cached(divisor, intervals, remaining))
                {
                    return Some(
                        nonzero(self.interval_cached(large, intervals, remaining))
                            && nonzero(self.interval_cached(rest, intervals, remaining)),
                    );
                }
                // Rounding up adds at most `d - 1`, so `(x * y + c) / d <= x` still holds once
                // `c <= d - 1`; a wrapped product or sum only shrinks the dividend. The quotient is
                // at most the scaled factor, so the factor may also be one proved at most `x`, like
                // a fee `x * a / k` split into shares. Each recursion is charged to the budget,
                // because cached intervals are free and chained products that share factors would
                // otherwise be walked as a tree. A failed search stops at half the budget.
                let mut bounded = |dividend: &SymExpr, addend: Option<&SymExpr>| {
                    let SymExprKind::BinOp(SymBinOp::Mul, left, right) = dividend.kind() else {
                        return None;
                    };
                    self.interval_cached(divisor, intervals, remaining)
                        .filter(|range| !range.min.is_zero())?;
                    if !addend.is_none_or(|addend| {
                        self.addend_below_divisor(addend, divisor, intervals, remaining)
                    }) {
                        return None;
                    }
                    let factors = [(left, right), (right, left)].map(|(factor, other)| {
                        self.factor_within_divisor(other, divisor, intervals, remaining)
                            .then_some(factor)
                    });
                    if factors.contains(&Some(large)) {
                        return Some(false);
                    }
                    factors.into_iter().flatten().find_map(|factor| {
                        if *remaining <= MAX_LOCAL_ANALYSIS_NODES / 2 {
                            return None;
                        }
                        *remaining -= 1;
                        self.division_order(factor, large, intervals, remaining)
                    })
                };
                // `round_down(n, t) <= n` (zero when `t == 0`), so a rounded product of `x * y`
                // is bounded as well, as when a share amount rounded down is converted back.
                let mut bounded = |dividend: &SymExpr, addend: Option<&SymExpr>| {
                    bounded(dividend, addend).or_else(|| {
                        rounded_down_dividend(dividend).and_then(|n| bounded(n, addend))
                    })
                };
                let rounded_up = match dividend.kind() {
                    SymExprKind::BinOp(SymBinOp::Add, a, b) => [(a, b), (b, a)]
                        .into_iter()
                        .find_map(|(product, addend)| bounded(product, Some(addend))),
                    // `(x * y + d) - 1`. A wrapped sum is smaller, and a sum that wraps to zero
                    // gives `MAX == x * y + d - 1` exactly.
                    SymExprKind::BinOp(SymBinOp::Sub, sum, one)
                        if one.as_const() == Some(U256::ONE)
                            && let SymExprKind::BinOp(SymBinOp::Add, a, b) = sum.kind()
                            && let Some(product) =
                                (a == divisor).then_some(b).or((b == divisor).then_some(a)) =>
                    {
                        bounded(product, None)
                    }
                    _ => None,
                };
                rounded_up.or_else(|| bounded(dividend, None))
            }
            // `x >> k <= x`, as for a half `d / 2` added before dividing by `d`.
            SymExprKind::BinOp(SymBinOp::Shr, value, _) if value == large => Some(false),
            // `(x * y) >> k` is `x * y / 2**k`, as in Q96 and Q128 fixed-point math, so it is at
            // most `x` once `y <= 2**k`. A wrapped product only shrinks the dividend.
            SymExprKind::BinOp(SymBinOp::Shr, value, shift)
                if let Some(shift) = shift.as_const().filter(|shift| *shift < U256::from(256))
                    && let SymExprKind::BinOp(SymBinOp::Mul, left, right) = value.kind()
                    && let Some(other) = [(left, right), (right, left)]
                        .into_iter()
                        .find_map(|(x, y)| (x == large).then_some(y)) =>
            {
                let scale = U256::ONE << shift.to::<usize>();
                interval(other).is_some_and(|other| other.max <= scale).then_some(false)
            }
            // `(x / d) * k <= x` once `k <= d`.
            SymExprKind::BinOp(SymBinOp::Mul, left, right) => [(left, right), (right, left)]
                .into_iter()
                .any(|(quotient, factor)| {
                    quotient.udiv_operands().is_some_and(|(dividend, divisor)| {
                        dividend == large
                            && self.factor_within_divisor(factor, divisor, intervals, remaining)
                    })
                })
                .then_some(false),
            // Linear interpolation `a + (c - a) * t / d <= c`, as in a lerp, a price ramp, or a fee
            // `x + (cap - x) * bps / k`.
            SymExprKind::BinOp(SymBinOp::Add, x, y) => [(x, y), (y, x)]
                .into_iter()
                .any(|(a, quotient)| {
                    self.offset_within_span(a, large, quotient, intervals, remaining)
                })
                .then_some(false),
            // A payout minus its fee, `a - b <= a <= large` once `b <= a`, which also keeps the
            // subtraction from wrapping. Each recursion is charged to the budget, because cached
            // intervals cost nothing and subtractions that share operands would otherwise be walked
            // as a tree. A chain of deductions ends at `large` itself.
            SymExprKind::BinOp(SymBinOp::Sub, a, b) => {
                // The next multiple of a nonzero `d` after `n` is `n - r + d` for `r = n % d`, so
                // it is at most `d` above `n` once `n + d` cannot wrap, as in Liquity's loss per
                // unit staked rounded up.
                if next_multiple_divisor(a, b) == Some(large)
                    && self
                        .interval_cached(large, intervals, remaining)
                        .is_some_and(|range| !range.min.is_zero())
                    && self.sum_cannot_wrap(b, large, intervals, remaining)
                {
                    return Some(false);
                }
                let mut order = |small, large| {
                    if small == large {
                        return Some(false);
                    }
                    *remaining = remaining.checked_sub(1)?;
                    self.division_order(small, large, intervals, remaining)
                };
                if !self.asserts_less_or_equal(b, a) {
                    order(b, a)?;
                }
                order(a, large)
            }
            _ => None,
        }
    }

    /// Returns whether another conjunct asserts `small * k <= large * l` with `l <= k` and a
    /// positive `k`, as in a cross-multiplied collateral check. When `small * k` does not wrap,
    /// `small > large` would give `small * k > large * k >= large * l`, using `k > 0` and
    /// `l <= k`, and a wrapped `large * l` is only smaller. The reverse, deciding a scaled fact
    /// from `small <= large`, must never remove a conjunct, or the two could justify each other.
    fn asserts_scaled_order(
        &self,
        small: &SymExpr,
        large: &SymExpr,
        intervals: &mut HashMap<SymExpr, Option<WordInterval>>,
        remaining: &mut usize,
    ) -> bool {
        let factor = |product: &'_ SymExpr, operand: &SymExpr| match product.kind() {
            SymExprKind::BinOp(SymBinOp::Mul, left, right) if left == operand => {
                Some(right.clone())
            }
            SymExprKind::BinOp(SymBinOp::Mul, left, right) if right == operand => {
                Some(left.clone())
            }
            _ => None,
        };
        self.facts.iter().any(|fact| {
            let (scaled_small, scaled_large) = match fact.kind() {
                SymBoolExprKind::Cmp(SymCmpOp::Ult | SymCmpOp::Ule, left, right) => (left, right),
                SymBoolExprKind::Not(inner) => match inner.kind() {
                    SymBoolExprKind::Cmp(SymCmpOp::Ult, left, right) => (right, left),
                    _ => return false,
                },
                _ => return false,
            };
            let (Some(k), Some(l)) = (factor(scaled_small, small), factor(scaled_large, large))
            else {
                return false;
            };
            self.interval_cached(&k, intervals, remaining)
                .zip(self.interval_cached(&l, intervals, remaining))
                .is_some_and(|(k, l)| !k.min.is_zero() && l.max <= k.min)
                && self.mul_cannot_overflow_256(small, &k)
        })
    }

    /// Returns whether another conjunct asserts `x <= m * d` for `large = m`, a nonzero `d`, and
    /// `small` the quotient `x / d` or `x` rounded up, as in a rate limit or a scaled balance. `x`
    /// is at most the wrapped product, which is at most `m * d` over the integers, so
    /// `ceil(x / d) <= m`. The ceiling may be OpenZeppelin's `(x - 1) / d + 1` for a nonzero `x`
    /// or with zero selected for a zero `x`, Solmate's and Solady's `x / d + (x % d != 0)`,
    /// `(x + d - 1) / d`, or `(x + e) / d` with `e < d`, as the optimizer folds a constant
    /// `d - 1`; a wrapped sum only shrinks the dividend. `x / 0` is all ones, so `d != 0`. The
    /// bound is only non-strict, so it is tried after every other order proof, only in the
    /// direction that decides the comparison, and not inside the recursive order search, where it
    /// could end the search before a strict proof.
    fn asserts_quotient_bound(
        &self,
        small: &SymExpr,
        large: &SymExpr,
        intervals: &mut HashMap<SymExpr, Option<WordInterval>>,
        remaining: &mut usize,
    ) -> bool {
        let bounded = |x: &SymExpr, d: &SymExpr| {
            self.asserted_upper_bounds(x).iter().any(|bound| {
                matches!(bound.kind(), SymExprKind::BinOp(SymBinOp::Mul, a, b)
                    if (a == large && b == d) || (a == d && b == large))
            })
        };
        let (divisor, nonzero) = if let Some((x, d)) = ceil_div_operands(small) {
            // `(x - 1) / d + 1` is the ceiling only for a nonzero `x`, unless it selects zero. The
            // mod-based ceiling is an `Ite` too and exact for every `x`.
            let selected = matches!(small.kind(), SymExprKind::Ite(..));
            (bounded(x, d).then_some(d), (!selected).then_some(x))
        } else if let Some((dividend, d)) = small.udiv_operands() {
            let rounded = bounded(dividend, d)
                || ceil_sum_operands(small).is_some_and(|(x, _)| bounded(x, d))
                || matches!(dividend.kind(), SymExprKind::BinOp(SymBinOp::Add, a, b)
                if [(a, b), (b, a)].into_iter().any(|(x, bias)| {
                    bounded(x, d) && self.addend_below_divisor(bias, d, intervals, remaining)
                }));
            (rounded.then_some(d), None)
        } else {
            (None, None)
        };
        let Some(divisor) = divisor else { return false };
        let mut positive = |expr: &SymExpr| {
            self.interval_cached(expr, intervals, remaining)
                .is_some_and(|range| !range.min.is_zero())
        };
        positive(divisor) && nonzero.is_none_or(positive)
    }

    /// Returns `w` for the shares `w * a / k` and `w * b / k` of a nonzero `k` once `a + b <= k`,
    /// only matching `whole` when given. Their floors sum to at most `w * (a + b) / k <= w`, so the
    /// sum cannot wrap, and a wrapped product only shrinks its share.
    fn shares_whole<'a>(
        &self,
        first: &'a SymExpr,
        second: &'a SymExpr,
        whole: Option<&SymExpr>,
        intervals: &mut HashMap<SymExpr, Option<WordInterval>>,
        remaining: &mut usize,
    ) -> Option<&'a SymExpr> {
        let (first, divisor) = first.udiv_operands()?;
        let (second, other_divisor) = second.udiv_operands()?;
        if divisor != other_divisor {
            return None;
        }
        let (SymExprKind::BinOp(SymBinOp::Mul, w1, a1), SymExprKind::BinOp(SymBinOp::Mul, w2, b2)) =
            (first.kind(), second.kind())
        else {
            return None;
        };
        let (found, a, b) =
            [(w1, a1, w2, b2), (w1, a1, b2, w2), (a1, w1, w2, b2), (a1, w1, b2, w2)]
                .into_iter()
                .find_map(|(found, a, other, b)| {
                    (found == other && whole.is_none_or(|whole| whole == found))
                        .then_some((found, a, b))
                })?;
        let min = self.interval_cached(divisor, intervals, remaining)?.min;
        if min.is_zero() {
            return None;
        }
        self.weights_fit(a, b, divisor, min, intervals, remaining).then_some(found)
    }

    /// Returns whether `a + b <= k` over the integers for a divisor `k` at least `min`: from `b`
    /// being `k - a`, possibly masked, with `a <= k`, either way round, from value ranges, or from
    /// `k` being `a + b` or an asserted `a + b <= k` once the sum cannot wrap.
    fn weights_fit(
        &self,
        a: &SymExpr,
        b: &SymExpr,
        divisor: &SymExpr,
        min: U256,
        intervals: &mut HashMap<SymExpr, Option<WordInterval>>,
        remaining: &mut usize,
    ) -> bool {
        // `a <= k` keeps `k - a` exact, and a mask only lowers it.
        let difference = |u: &SymExpr, v: &SymExpr| {
            let unmasked = match v.kind() {
                SymExprKind::BinOp(SymBinOp::And, value, mask) if mask.as_const().is_some() => {
                    value
                }
                _ => v,
            };
            matches!(unmasked.kind(), SymExprKind::BinOp(SymBinOp::Sub, total, part)
                if total == divisor && part == u)
        };
        if [(a, b), (b, a)].into_iter().any(|(u, v)| {
            difference(u, v) && self.factor_within_divisor(u, divisor, intervals, remaining)
        }) {
            return true;
        }
        // Whether another conjunct asserts `x <= y`, including strict `<`.
        let asserted = |accept: &dyn Fn(&SymExpr, &SymExpr) -> bool| {
            self.facts.iter().any(|fact| match fact.kind() {
                SymBoolExprKind::Cmp(SymCmpOp::Ult | SymCmpOp::Ule, left, right) => {
                    accept(left, right)
                }
                SymBoolExprKind::Not(inner) => matches!(
                    inner.kind(),
                    SymBoolExprKind::Cmp(SymCmpOp::Ult, left, right) if accept(right, left)
                ),
                _ => false,
            })
        };
        // `a + b` must not wrap for `a + b <= k` to hold over the integers: from value ranges, or
        // from a checked addition's `b <= ~a` guard, which older compilers write as `b <= MAX - a`.
        let sum_max = self
            .interval_cached(a, intervals, remaining)
            .and_then(|a| a.max.checked_add(self.interval_cached(b, intervals, remaining)?.max));
        let complement = |x: &SymExpr, y: &SymExpr| match y.kind() {
            SymExprKind::Not(inner) => inner == x,
            SymExprKind::BinOp(SymBinOp::Sub, max, inner) => {
                max.as_const() == Some(U256::MAX) && inner == x
            }
            _ => false,
        };
        if sum_max.is_none()
            && !asserted(&|x, y| (x == b && complement(a, y)) || (x == a && complement(b, y)))
        {
            return false;
        }
        let is_sum = |expr: &SymExpr| {
            matches!(expr.kind(), SymExprKind::BinOp(SymBinOp::Add, x, y)
                if (x == a && y == b) || (x == b && y == a))
        };
        sum_max.is_some_and(|max| max <= min)
            || is_sum(divisor)
            || asserted(&|x, y| is_sum(x) && y == divisor)
    }

    /// Returns whether `(p * u + q * v) / k <= b`, as in a weighted average or an EMA: both
    /// multipliers are at most `b` and the weights fit in a nonzero `k`. Over the integers the
    /// dividend is then at most `b * k`, and a wrapped product or sum only lowers it. Once `b * k`
    /// wraps, every word divided by `k` is at most `b`, so callers that compare the dividend with a
    /// multiple of `k` must rule out that wrap themselves.
    fn weighted_within(
        &self,
        dividend: &SymExpr,
        divisor: &SymExpr,
        bound: &SymExpr,
        intervals: &mut HashMap<SymExpr, Option<WordInterval>>,
        remaining: &mut usize,
    ) -> bool {
        let SymExprKind::BinOp(SymBinOp::Add, first, second) = dividend.kind() else {
            return false;
        };
        let (SymExprKind::BinOp(SymBinOp::Mul, p1, u1), SymExprKind::BinOp(SymBinOp::Mul, q1, v1)) =
            (first.kind(), second.kind())
        else {
            return false;
        };
        let Some(k_min) = self.interval_cached(divisor, intervals, remaining).map(|k| k.min) else {
            return false;
        };
        if k_min.is_zero() {
            return false;
        }
        [(p1, u1, q1, v1), (u1, p1, q1, v1), (p1, u1, v1, q1), (u1, p1, v1, q1)].into_iter().any(
            |(p, u, q, v)| {
                self.factor_within_divisor(p, bound, intervals, remaining)
                    && self.factor_within_divisor(q, bound, intervals, remaining)
                    && self.weights_fit(u, v, divisor, k_min, intervals, remaining)
            },
        )
    }

    /// Returns whether `(b * k / t) * w <= b * k` for a nonzero `k` once `w <= t`, as for
    /// Synthetix's `earned`, a balance times a per-token rate. The product is at most
    /// `(b * k / t) * t`, so it does not wrap, and a zero `t` forces a zero `w`. A zero `k` makes
    /// both sides of the caller's strict `share < (b + 1) * k` zero, so it is ruled out here.
    /// The caller's proof that `(b + 1) * k` does not wrap also rules out a wrapped `b * k`.
    fn share_within(
        &self,
        share: &SymExpr,
        bound: &SymExpr,
        scale: &SymExpr,
        intervals: &mut HashMap<SymExpr, Option<WordInterval>>,
        remaining: &mut usize,
    ) -> bool {
        let SymExprKind::BinOp(SymBinOp::Mul, a, b) = share.kind() else { return false };
        if !self.interval_cached(scale, intervals, remaining).is_some_and(|k| !k.min.is_zero()) {
            return false;
        }
        [(a, b), (b, a)].into_iter().any(|(quotient, weight)| {
            quotient.udiv_operands().is_some_and(|(dividend, divisor)| {
                matches!(dividend.kind(), SymExprKind::BinOp(SymBinOp::Mul, x, y)
                    if (x, y) == (bound, scale) || (x, y) == (scale, bound))
                    && self.factor_within_divisor(weight, divisor, intervals, remaining)
            })
        })
    }

    /// Returns whether `x * m <= (x * c) * k` for constants `c` and `k` once `m <= c * k`, as for
    /// Frax's lock multiplier capped at `lock_max_multiplier`. Over the integers
    /// `x * m <= x * c * k`, which fits in a word when `x * c` does not wrap and the caller has
    /// shown `(x * c + 1) * k` does not, so `x * m` does not wrap either. A constant `k` is
    /// nonzero, since `(b + 1) * 0` folds to zero, so the caller's strict order holds.
    fn capped_multiple(
        &self,
        small: &SymExpr,
        bound: &SymExpr,
        scale: &SymExpr,
        intervals: &mut HashMap<SymExpr, Option<WordInterval>>,
        remaining: &mut usize,
    ) -> bool {
        let Some((x, multiplier, c, cap)) = Self::capped_multiple_operands(small, bound, scale)
        else {
            return false;
        };
        self.interval_cached(multiplier, intervals, remaining)
            .is_some_and(|multiplier| multiplier.max <= cap)
            && (self
                .interval_cached(x, intervals, remaining)
                .is_some_and(|x| x.max.checked_mul(c).is_some())
                || matches!(bound.kind(), SymExprKind::BinOp(SymBinOp::Mul, base, factor)
                    if self.mul_cannot_overflow_256_cached(base, factor, intervals, remaining)))
    }

    /// Returns `(x, m, c, c * k)` when `small` is `x * m` and `bound` is `x * c` for constants `c`
    /// and `k` whose product does not wrap. A power-of-two `c` arrives as `x << s`.
    pub(super) fn capped_multiple_operands<'a>(
        small: &'a SymExpr,
        bound: &'a SymExpr,
        scale: &SymExpr,
    ) -> Option<(&'a SymExpr, &'a SymExpr, U256, U256)> {
        let SymExprKind::BinOp(SymBinOp::Mul, a, b) = small.kind() else { return None };
        let (x, c) = match bound.kind() {
            SymExprKind::BinOp(SymBinOp::Mul, x, c) => (x, c.as_const()?),
            SymExprKind::BinOp(SymBinOp::Shl, x, shift) => {
                let shift = shift.as_const().filter(|shift| *shift < U256::from(256))?;
                (x, U256::ONE << shift.to::<usize>())
            }
            _ => return None,
        };
        let cap = c.checked_mul(scale.as_const()?)?;
        let multiplier = if a == x {
            b
        } else if b == x {
            a
        } else {
            return None;
        };
        Some((x, multiplier, c, cap))
    }

    /// Returns whether `a + b` cannot wrap, from value ranges or a checked addition's `b <= ~a`
    /// guard.
    pub(super) fn sum_cannot_wrap(
        &self,
        a: &SymExpr,
        b: &SymExpr,
        intervals: &mut HashMap<SymExpr, Option<WordInterval>>,
        remaining: &mut usize,
    ) -> bool {
        let complement = |x: &SymExpr, y: &SymExpr| {
            self.asserted_upper_bounds(x)
                .iter()
                .any(|bound| matches!(bound.kind(), SymExprKind::Not(inner) if inner == y))
        };
        self.interval_cached(a, intervals, remaining)
            .zip(self.interval_cached(b, intervals, remaining))
            .is_some_and(|(a, b)| a.max.checked_add(b.max).is_some())
            || complement(a, b)
            || complement(b, a)
    }

    /// Returns the addends `y` of `sum = c + y` that `sum - part` cannot fall below: once
    /// `part <= c` and `c + y` cannot wrap, `(c + y) - part = y + (c - part)`. Another conjunct may
    /// assert `part <= c`, or the division rules may prove it, as for a fee that Morpho Blue takes
    /// out of the interest it just added to the total supply. Both addends qualify once `part` is
    /// at most each of them.
    pub(super) fn addends_within_difference<'a>(
        &self,
        sum: &'a SymExpr,
        part: &SymExpr,
        intervals: &mut HashMap<SymExpr, Option<WordInterval>>,
        remaining: &mut usize,
    ) -> [Option<&'a SymExpr>; 2] {
        let SymExprKind::BinOp(SymBinOp::Add, a, b) = sum.kind() else { return [None; 2] };
        [(a, b), (b, a)].map(|(c, y)| {
            (self.sum_cannot_wrap(c, y, intervals, remaining)
                && (self.asserted_upper_bounds(part).contains(c)
                    || remaining.checked_sub(1).is_some_and(|left| {
                        *remaining = left;
                        self.division_order(part, c, intervals, remaining).is_some()
                    })))
            .then_some(y)
        })
    }

    /// Returns whether other conjuncts assert `small <= large`, including strict `<`. Once
    /// `s <= t`, a difference `t - s` cannot wrap, so it is at most `t`, and at most `d` once
    /// `t <= d + s`. A wrapped `d + s` would be below `s <= t`, so the two facts cannot both hold.
    /// It is also at most `u - r` once `t <= u` is asserted and `r` is `s` or asserted at most
    /// `s`, as `u - r` cannot wrap either and `t - s <= u - s <= u - r`.
    pub(super) fn asserts_less_or_equal(&self, small: &SymExpr, large: &SymExpr) -> bool {
        if self.asserted_upper_bounds(small).contains(large) {
            return true;
        }
        let SymExprKind::BinOp(SymBinOp::Sub, end, start) = small.kind() else { return false };
        self.asserted_upper_bounds(start).contains(end)
            && (end == large
                || self.asserted_upper_bounds(end).iter().any(|sum| {
                    matches!(sum.kind(), SymExprKind::BinOp(SymBinOp::Add, a, b)
                        if (a == large && b == start) || (a == start && b == large))
                })
                || matches!(large.kind(), SymExprKind::BinOp(SymBinOp::Sub, end2, start2)
                    if (start2 == start || self.asserted_upper_bounds(start2).contains(start))
                        && self.asserted_upper_bounds(end).contains(end2)))
    }

    /// Returns whether `factor <= divisor`, by equality, another conjunct, a divisor
    /// `factor + y` whose sum cannot wrap, as in Balancer's `divUp(b, b + a)`, a divisor that is
    /// a sum minus part of its other addend, or value ranges, so
    /// `(n / divisor) * factor` is at most `(n / divisor) * divisor <= n`. SMT's `n / 0` is all
    /// ones, but a zero divisor then forces a zero factor and product.
    pub(super) fn factor_within_divisor(
        &self,
        factor: &SymExpr,
        divisor: &SymExpr,
        intervals: &mut HashMap<SymExpr, Option<WordInterval>>,
        remaining: &mut usize,
    ) -> bool {
        factor == divisor
            || self.asserts_less_or_equal(factor, divisor)
            || matches!(divisor.kind(), SymExprKind::BinOp(SymBinOp::Add, a, b)
                if (a == factor || b == factor) && self.sum_cannot_wrap(a, b, intervals, remaining))
            || matches!(divisor.kind(), SymExprKind::BinOp(SymBinOp::Sub, sum, part)
                if self.addends_within_difference(sum, part, intervals, remaining)
                    .contains(&Some(factor)))
            || self
                .interval_cached(factor, intervals, remaining)
                .zip(self.interval_cached(divisor, intervals, remaining))
                .is_some_and(|(factor, divisor)| factor.max <= divisor.min)
    }

    /// Returns whether `addend < divisor`, from the addend being `divisor - 1` or from value
    /// ranges. The caller proves the divisor nonzero, or `divisor - 1` would wrap.
    fn addend_below_divisor(
        &self,
        addend: &SymExpr,
        divisor: &SymExpr,
        intervals: &mut HashMap<SymExpr, Option<WordInterval>>,
        remaining: &mut usize,
    ) -> bool {
        matches!(addend.kind(), SymExprKind::BinOp(SymBinOp::Sub, value, one)
            if value == divisor && one.as_const() == Some(U256::ONE))
            || self
                .interval_cached(addend, intervals, remaining)
                .zip(self.interval_cached(divisor, intervals, remaining))
                .is_some_and(|(addend, divisor)| addend.max < divisor.min)
    }

    /// Bounds a subtraction only when the relation proves it cannot underflow.
    pub(super) fn rounding_error_interval(
        &self,
        left: &SymExpr,
        right: &SymExpr,
        intervals: &mut HashMap<SymExpr, Option<WordInterval>>,
        remaining: &mut usize,
    ) -> Option<WordInterval> {
        if let Some(bounds) = self.rounding_bounds_cached(left, Some(right), intervals, remaining)
            && bounds.anchor == right
            && bounds.below.is_zero()
        {
            return Some(WordInterval { min: U256::ZERO, max: bounds.above });
        }
        if let Some(bounds) = self.rounding_bounds_cached(right, Some(left), intervals, remaining)
            && bounds.anchor == left
            && bounds.above.is_zero()
        {
            return Some(WordInterval { min: U256::ZERO, max: bounds.below });
        }
        // A division shape such as `d - x % d` proves `right <= left`.
        if self.division_order(right, left, intervals, remaining).is_some()
            && let Some(left) = self.interval_cached(left, intervals, remaining)
        {
            return Some(WordInterval { min: U256::ZERO, max: left.max });
        }
        None
    }

    /// Returns whether a quotient `q` of `(c - a) * t / d`, or a remainder `q` of
    /// `x % (c - a + 1)`, fits in the span from `a` to `c`, so
    /// `a + q <= c` and `a <= c - q`: once `a <= c`, `c - a` cannot wrap, and once `q <= c - a`,
    /// neither can `a + q` nor `c - q`. The order prover decides `q <= c - a`, including whether a
    /// wrapped product still keeps the quotient below the span. Each recursion is charged to the
    /// budget, as for a difference in `division_order`.
    fn offset_within_span(
        &self,
        a: &SymExpr,
        c: &SymExpr,
        quotient: &SymExpr,
        intervals: &mut HashMap<SymExpr, Option<WordInterval>>,
        remaining: &mut usize,
    ) -> bool {
        let is_span = |factor: &&SymExpr| {
            matches!(factor.kind(), SymExprKind::BinOp(SymBinOp::Sub, end, start)
                if end == c && start == a)
        };
        let span = match quotient.kind() {
            SymExprKind::BinOp(SymBinOp::URem, _, divisor) => match divisor.kind() {
                SymExprKind::BinOp(SymBinOp::Add, span, one)
                    if one.as_const() == Some(U256::ONE) =>
                {
                    Some(span).filter(is_span)
                }
                _ => None,
            },
            _ => quotient.udiv_operands().and_then(|(product, _)| match product.kind() {
                SymExprKind::BinOp(SymBinOp::Mul, left, right) => {
                    [left, right].into_iter().find(is_span)
                }
                _ => None,
            }),
        };
        let Some(span) = span else { return false };
        let mut order = |small, large| {
            let Some(rest) = remaining.checked_sub(1) else { return false };
            *remaining = rest;
            self.division_order(small, large, intervals, remaining).is_some()
        };
        order(quotient, span) && (a == c || self.asserts_less_or_equal(a, c) || order(a, c))
    }
}

/// Returns `(n, d)` for OpenZeppelin's `ceilDiv`, `(n - 1) / d + 1`. v5 selects zero for `n == 0`.
/// Also accepts Solmate's and Solady's `n / d + (n % d != 0)`, the exact ceiling for a nonzero `d`.
fn ceil_div_operands(ceiling: &SymExpr) -> Option<(&SymExpr, &SymExpr)> {
    if let Some(operands) = mod_ceil_operands(ceiling) {
        return Some(operands);
    }
    let (ceiling, selector) = match ceiling.kind() {
        SymExprKind::Ite(condition, value, zero)
            if zero.as_const() == Some(U256::ZERO)
                && let SymBoolExprKind::Not(inner) = condition.kind()
                && let Some(selector) = inner.zero_check_operand() =>
        {
            (value, Some(selector))
        }
        _ => (ceiling, None),
    };
    let SymExprKind::BinOp(SymBinOp::Add, quotient, increment) = ceiling.kind() else {
        return None;
    };
    let (predecessor, divisor) = quotient.udiv_operands()?;
    let SymExprKind::BinOp(SymBinOp::Sub, value, decrement) = predecessor.kind() else {
        return None;
    };
    (increment.as_const() == Some(U256::ONE)
        && decrement.as_const() == Some(U256::ONE)
        && selector.is_none_or(|selector| selector == value))
    .then_some((value, divisor))
}

/// Returns `(n, d)` for `n` rounded up as `(n + d - 1) / d`.
fn ceil_sum_operands(ceiling: &SymExpr) -> Option<(&SymExpr, &SymExpr)> {
    let (numerator, divisor) = ceiling.udiv_operands()?;
    let SymExprKind::BinOp(SymBinOp::Sub, sum, decrement) = numerator.kind() else { return None };
    let SymExprKind::BinOp(SymBinOp::Add, a, b) = sum.kind() else { return None };
    let n = if b == divisor {
        a
    } else if a == divisor {
        b
    } else {
        return None;
    };
    (decrement.as_const() == Some(U256::ONE)).then_some((n, divisor))
}

/// Returns `d` for the multiple of `d` after `n`, written `(n / d + 1) * d`, `n / d * d + d`, or
/// `(n + d) / d * d`. Unlike a ceiling, it is `n + d` rather than `n` for a multiple `n`.
fn next_multiple_divisor<'a>(next: &'a SymExpr, n: &SymExpr) -> Option<&'a SymExpr> {
    let floor = |quotient: &SymExpr, d: &SymExpr| quotient.udiv_operands() == Some((n, d));
    let sum = |sum: &SymExpr, d: &SymExpr| {
        matches!(sum.kind(), SymExprKind::BinOp(SymBinOp::Add, a, b)
            if (a == n && b == d) || (a == d && b == n))
    };
    let SymExprKind::BinOp(op, a, b) = next.kind() else { return None };
    [(a, b), (b, a)].into_iter().find_map(|(x, d)| {
        let found = match (op, x.kind()) {
            (SymBinOp::Mul, SymExprKind::BinOp(SymBinOp::Add, quotient, one)) => {
                one.as_const() == Some(U256::ONE) && floor(quotient, d)
            }
            (SymBinOp::Mul, _) => x.udiv_operands().is_some_and(|(s, y)| y == d && sum(s, d)),
            (SymBinOp::Add, SymExprKind::BinOp(SymBinOp::Mul, p, q)) => {
                (floor(p, d) && q == d) || (floor(q, d) && p == d)
            }
            _ => false,
        };
        found.then_some(d)
    })
}

/// Returns `(n, d)` for `ite(n % d != 0, n / d + 1, n / d)`, whose condition may also require
/// `d != 0`. For a nonzero `d` it is `ceil(n / d)`: `n / d + 1` wraps only for `d == 1`, which
/// leaves no remainder. Callers must prove `d` nonzero, since SMT's `n / 0` is all ones.
fn mod_ceil_operands(ceiling: &SymExpr) -> Option<(&SymExpr, &SymExpr)> {
    let SymExprKind::Ite(condition, then_value, floor) = ceiling.kind() else { return None };
    let (n, d) = floor.udiv_operands()?;
    if !matches!(then_value.kind(), SymExprKind::BinOp(SymBinOp::Add, q, one)
        if q == floor && one.as_const() == Some(U256::ONE))
    {
        return None;
    }
    let terms = match condition.kind() {
        SymBoolExprKind::And(terms) => &**terms,
        _ => std::slice::from_ref(condition),
    };
    let mut has_remainder = false;
    for term in terms {
        let SymBoolExprKind::Not(inner) = term.kind() else { return None };
        let operand = inner.zero_check_operand()?;
        if matches!(operand.kind(), SymExprKind::BinOp(SymBinOp::URem, a, b) if a == n && b == d) {
            has_remainder = true;
        } else if operand != d {
            return None;
        }
    }
    has_remainder.then_some((n, d))
}
