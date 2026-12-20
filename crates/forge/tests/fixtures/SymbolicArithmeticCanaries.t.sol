// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

// Arithmetic properties from DeFi code that are false. Each test must keep failing with a
// replayed counterexample, whatever the solver or normalization changes underneath.
contract SymbolicArithmeticCanaries {
    uint256 constant WAD = 1e18;

    // Solmate mulDivUp (asm, as shipped).
    function mulDivUp(uint256 x, uint256 y, uint256 d) internal pure returns (uint256 z) {
        assembly {
            if iszero(mul(d, iszero(mul(y, gt(x, div(not(0), y)))))) { revert(0, 0) }
            z := add(gt(mod(mul(x, y), d), 0), div(mul(x, y), d))
        }
    }

    function check_c1_rampUp_cex(uint128 a, uint128 b, uint64 t0, uint64 t1, uint64 nowT) public pure {
        if (a > b || t0 >= t1 || nowT < t0 || nowT > t1) return;
        uint256 v = uint256(a) + (uint256(b) - a) * (uint256(nowT) - t0) / (uint256(t1) - t0);
        assert(v < b);
    }

    function check_c1_rampDown_cex(uint128 a, uint128 b, uint64 t0, uint64 t1, uint64 nowT) public pure {
        if (a < b || t0 >= t1 || nowT < t0 || nowT > t1) return;
        uint256 v = uint256(a) - (uint256(a) - b) * (uint256(nowT) - t0) / (uint256(t1) - t0);
        assert(v > b);
    }

    function check_c2_mulDivUp_cex(uint128 x, uint128 y, uint128 d) public pure {
        if (d == 0) return;
        uint256 p = uint256(x) * y;
        uint256 r = p / d + (p % d > 0 ? 1 : 0);
        assert(r == p / d);
    }

    function check_c2_mulDivUpAsm_cex(uint256 x, uint256 y, uint256 d) public pure {
        if (d == 0 || (x != 0 && y > type(uint256).max / x)) return;
        uint256 r;
        uint256 q;
        assembly {
            r := add(div(mul(x, y), d), gt(mod(mul(x, y), d), 0))
            q := div(mul(x, y), d)
        }
        assert(r == q);
    }

    function check_c3_roundTrip_cex(uint128 a, uint128 S, uint128 A) public pure {
        if (S == 0 || A == 0) return;
        uint256 shares = uint256(a) * S / A;
        uint256 back = shares * A / S;
        assert(back == a);
    }

    function check_c3_mintOfDeposit_cex(uint128 a, uint128 S, uint128 A) public pure {
        if (S == 0 || A == 0) return;
        uint256 shares = uint256(a) * S / A;
        uint256 p = shares * A;
        uint256 assets = p / S + (p % S > 0 ? 1 : 0);
        assert(assets < a);
    }

    function check_c3_redeemOfWithdraw_cex(uint128 a, uint128 S, uint128 A) public pure {
        if (S == 0 || A == 0) return;
        uint256 p = uint256(a) * S;
        uint256 shares = p / A + (p % A > 0 ? 1 : 0);
        uint256 assets = shares * A / S;
        assert(assets == a);
    }

    function check_c4_ltv_cex(uint128 debt, uint128 collateral, uint16 ltv) public pure {
        if (ltv > 10000) return;
        if (debt <= uint256(collateral) * ltv / 10000) {
            assert(uint256(debt) * 10000 < uint256(collateral) * ltv);
        }
    }

    function check_c4_genFwd_cex(uint128 x, uint128 y, uint128 k, uint128 d) public pure {
        if (d == 0) return;
        if (x <= uint256(y) * k / d) {
            assert(uint256(x) * d < uint256(y) * k);
        }
    }

    function check_c5_avgOz_cex(uint256 a, uint256 b) public pure {
        uint256 m = (a & b) + (a ^ b) / 2;
        uint256 lo = a < b ? a : b;
        assert(lo < m);
    }

    function check_c5_avgHalves_cex(uint256 a, uint256 b) public pure {
        uint256 m = a / 2 + b / 2 + (a % 2 + b % 2) / 2;
        uint256 hi = a < b ? b : a;
        assert(m < hi);
    }

    function check_c6_accrue_cex(uint128 principal, uint64 rate, uint32 dt) public pure {
        uint256 v = uint256(principal) * (WAD + uint256(rate) * dt) / WAD;
        assert(v > principal);
    }

    function check_c6_index_cex(uint128 index, uint64 r) public pure {
        uint256 v = uint256(index) * (WAD + r) / WAD;
        assert(v > index);
    }

    function check_c7_split_cex(uint128 fee, uint128 share, uint128 total) public pure {
        if (total == 0 || share > total) return;
        uint256 part = uint256(fee) * share / total;
        assert(part + (fee - part) < fee);
    }

    function check_c7_protocolLp_cex(uint128 fee, uint16 p) public pure {
        if (p > 10000) return;
        uint256 protocolFee = uint256(fee) * p / 10000;
        uint256 lpFee = fee - protocolFee;
        assert(protocolFee + lpFee < fee);
    }

    function check_c8_clamp_cex(uint256 x, uint256 lo, uint256 hi) public pure {
        if (lo > hi) return;
        uint256 m = x < hi ? x : hi;
        uint256 c = lo > m ? lo : m;
        assert(lo < c);
    }

    function check_c9_amountOut_cex(uint112 amountIn, uint112 reserveIn, uint112 reserveOut) public pure {
        if (amountIn == 0 || reserveIn == 0 || reserveOut == 0) return;
        uint256 amountInWithFee = uint256(amountIn) * 997;
        uint256 numerator = amountInWithFee * reserveOut;
        uint256 denominator = uint256(reserveIn) * 1000 + amountInWithFee;
        uint256 amountOut = numerator / denominator;
        assert(amountOut + 1 < reserveOut);
    }

    function check_c9_k_cex(uint112 amountIn, uint112 reserveIn, uint112 reserveOut) public pure {
        if (amountIn == 0 || reserveIn == 0 || reserveOut == 0) return;
        uint256 amountInWithFee = uint256(amountIn) * 997;
        uint256 numerator = amountInWithFee * reserveOut;
        uint256 denominator = uint256(reserveIn) * 1000 + amountInWithFee;
        uint256 amountOut = numerator / denominator;
        assert(denominator * (uint256(reserveOut) - amountOut) > uint256(reserveIn) * reserveOut * 1000);
    }

    function check_c10_proRata_cex(uint128 shares, uint128 balance, uint128 totalShares) public pure {
        if (totalShares == 0 || shares > totalShares) return;
        assert(uint256(shares) * balance / totalShares < balance);
    }

    function check_c11_rebase_cex(uint128 s, uint128 totalPooled, uint128 totalShares) public pure {
        if (totalShares == 0 || totalPooled == 0) return;
        uint256 bal = uint256(s) * totalPooled / totalShares;
        uint256 sh = bal * totalShares / totalPooled;
        assert(sh == s);
    }

    function check_c12_pctMin_cex(uint256 x, uint256 cap, uint16 bps) public pure {
        if (bps > 10000) return;
        uint256 m = x < cap ? x : cap;
        assert(m * bps / 10000 < cap);
    }

    function check_c13_util_cex(uint128 cash, uint128 borrows, uint128 reserves) public pure {
        if (borrows == 0 || reserves > cash) return;
        uint256 u = uint256(borrows) * 1e18 / (uint256(cash) + borrows - reserves);
        assert(u < 1e18);
    }

    function check_c14_scale_cex(uint128 p1, uint128 p2, uint8 decimals) public pure {
        if (decimals > 18 || p1 > p2) return;
        uint256 f = 10 ** (18 - uint256(decimals));
        assert(uint256(p1) * f < uint256(p2) * f);
    }

    function check_c14_scaleBack_cex(uint128 p, uint8 decimals) public pure {
        if (decimals > 18) return;
        uint256 f = 10 ** (18 - uint256(decimals));
        assert(uint256(p) * f / f < p);
    }

    function check_c15_fraction_cex(uint128 a, uint128 b, uint128 c) public pure {
        if (c == 0 || b > c) return;
        assert(uint256(a) * b / c < a);
    }

    function check_c16_vestMono_cex(uint128 total, uint64 start, uint64 duration, uint64 t1, uint64 t2) public pure {
        if (duration == 0 || t1 > t2 || t1 < start || uint256(t2) > uint256(start) + duration) return;
        uint256 v1 = uint256(total) * (t1 - start) / duration;
        uint256 v2 = uint256(total) * (t2 - start) / duration;
        assert(v1 < v2);
    }

    function check_c16_vestOnlyCap_cex(uint128 total, uint64 start, uint64 duration, uint64 t) public pure {
        if (duration == 0 || t < start || uint256(t) > uint256(start) + duration) return;
        uint256 v = uint256(total) * (t - start) / duration;
        assert(v < total);
    }

    function check_p1_tickSigned_cex(int24 tick, int24 spacing) public pure {
        require(spacing > 0);
        assert(tick / spacing * spacing == tick);
    }

    function check_p1_tickU24_cex(uint24 tick, uint24 spacing) public pure {
        require(spacing > 0);
        assert(tick / spacing * spacing == tick);
    }

    function check_p1_tickU256_cex(uint256 tick, uint256 spacing) public pure {
        require(spacing > 0);
        assert(tick / spacing * spacing == tick);
    }

    function check_p2_lot_cex(uint256 amount, uint128 lot) public pure {
        require(lot != 0);
        assert(amount / lot * lot == amount);
    }

    function check_p2_lotConst_cex(uint256 amount) public pure {
        uint256 lot = 1e6;
        assert(amount / lot * lot == amount);
    }

    function check_p3_granularity_cex(uint256 amount, uint256 granularity) public pure {
        require(granularity != 0);
        assert(amount == (amount / granularity) * granularity);
    }

    function check_p4_earlyReturn_cex(uint256 x, uint256 d) public pure {
        if (d == 0) return;
        if (x % d == 0) return;
        assert(x / d * d == x);
    }

    function check_p5_asm_cex(uint256 x, uint256 d) public pure {
        bool ok = true;
        assembly {
            if iszero(iszero(d)) { ok := eq(mul(div(x, d), d), x) }
        }
        assert(ok);
    }

    function check_p6_downstream_cex(uint256 x, uint256 d) public pure {
        require(d != 0);
        uint256 q = x / d;
        assert(q * d == x && q <= x);
    }

    function check_p7_converse_cex(uint256 x, uint256 d) public pure {
        require(d != 0);
        require(x / d * d <= x);
        assert(x % d == 0);
    }

    function check_p8_roundDown_cex(uint256 x, uint256 d) public pure {
        require(d != 0);
        assert(x - x % d == x / d * d + x % d);
    }

    function check_p9_roundUp_cex(uint128 x, uint128 d) public pure {
        require(d != 0);
        uint256 r = (uint256(x) + d - 1) / d * d;
        assert(r > x);
    }

    function check_p10_bound_cex(uint256 x, uint128 min, uint128 max) public pure {
        require(min <= max);
        uint256 r = uint256(min) + (x % (uint256(max) - min + 1));
        assert(r >= min && r < max);
    }

    function check_p11_roundUpMultiple_cex(uint128 x, uint128 d) public pure {
        require(d != 0);
        uint256 r = (uint256(x) + d - 1) / d * d + 1;
        assert(r % d == 0);
    }

    function check_p7_bpsNet_cex(uint128 amt, uint16 bps) public pure {
        require(bps <= 10_000);
        uint256 fee = uint256(amt) * bps / 10_000;
        assert(amt - fee > uint256(amt) * (10_000 - bps) / 10_000);
    }

    function check_p10_twap_cex(uint256 c1, uint256 c2, uint32 t1, uint32 t2, uint128 maxPrice) public pure {
        require(t1 < t2);
        require(c1 <= c2);
        uint256 dt = t2 - t1;
        assert((c2 - c1) / dt <= maxPrice);
    }

    function check_p10_divLe_cex(uint256 x, uint128 m, uint128 d) public pure {
        require(d != 0);
        assert(x / d <= m);
    }

    function check_p25_compress_cex(int24 tick, int24 tickSpacing) public pure {
        int24 compressed = tick / tickSpacing;
        if (tick < 0 && tick % tickSpacing != 0) compressed--;
        assert(int256(compressed) * tickSpacing <= tick);
    }

    function check_p26_epochNext_cex(uint64 t) public pure {
        uint256 WEEK = 7 days;
        uint256 next = (uint256(t) / WEEK + 1) * WEEK;
        assert(next - t < WEEK);
    }

    function check_p27_earned_cex(uint128 reward, uint128 bal, uint128 totalSupply) public pure {
        require(totalSupply != 0);
        uint256 rpt = uint256(reward) * 1e18 / totalSupply;
        assert(uint256(bal) * rpt / 1e18 <= reward);
    }

    function check_a_mulDivUpLe_cex(uint128 x, uint128 y) public pure {
        require(y <= WAD + 1);
        assert(mulDivUp(x, y, WAD) <= x);
    }

    function check_b_divWadUpGe_cex(uint128 x, uint128 y) public pure {
        require(y != 0);
        uint256 z = (uint256(x) * WAD + y - 1) / y;
        assert(z >= x);
    }

    function check_c_seaportUp_cex(uint128 s, uint128 e, uint64 elapsed, uint64 duration) public pure {
        require(duration != 0 && elapsed <= duration);
        uint256 remaining = duration - elapsed;
        uint256 total = uint256(s) * remaining + uint256(e) * elapsed;
        uint256 v = (total + duration - 1) / duration;
        assert(v <= e);
    }

    function check_e_baseFee_cex(uint128 base, uint64 used, uint64 target) public pure {
        require(target != 0 && used > target);
        uint256 delta = uint256(base) * (used - target) / target / 8;
        assert(delta <= base >> 3);
    }

    function check_f_signedPending_cex(uint128 amount, uint128 acc, uint128 acc0) public pure {
        int256 debt = int256(uint256(amount) * acc0 / 1e12);
        int256 accumulated = int256(uint256(amount) * acc / 1e12);
        assert(accumulated - debt >= 0);
    }

    function check_g_veBias_cex(uint128 amount, uint64 t, uint64 end) public pure {
        uint256 MAXTIME = 4 * 365 days;
        require(t <= end);
        int128 slope = int128(int256(uint256(amount) / MAXTIME));
        int128 bias = slope * int128(int256(uint256(end) - t));
        assert(bias >= 0 && uint128(bias) <= amount);
    }

    function check_h_kInvariant_cex(uint112 r0, uint112 r1, uint112 amountIn) public pure {
        require(r0 != 0 && r1 != 0 && amountIn != 0);
        uint256 inFee = uint256(amountIn) * 1000;
        uint256 out = inFee * r1 / (uint256(r0) * 997 + inFee);
        uint256 b0 = uint256(r0) + amountIn;
        uint256 b1 = uint256(r1) - out;
        assert(b0 * 1000 * b1 * 1000 >= uint256(r0) * r1 * 1000 * 1000 + 1);
    }
}
