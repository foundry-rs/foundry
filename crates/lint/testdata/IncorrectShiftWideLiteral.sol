//@compile-flags: --only-lint incorrect-shift
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

contract IncorrectShiftWideLiteral {
    function lookups(uint256 i) external pure returns (uint256 result) {
        assembly ("memory-safe") {
            result := shr(i, 0x47fffffe87fffffe03ff678200000000)
            result := byte(0, shr(mul(8, i), 0x8421084210842108cc6318c6db6d54be))
            result := shl(add(70, shl(5, i)), 0x3ffffff)
            result := sar(i, 256)
            result := shr(i, "lookup")
            result := shr(i, 0xFFfFfFffFFfffFFfFFfFFFFFffFFFffffFfFFFfF)
        }
    }

    function suspiciousShifts(uint256 x) external pure returns (uint256 result) {
        assembly ("memory-safe") {
            result := shr(x, 8) //~WARN: the order of args in a shift operation is incorrect
            result := shl(x, 255) //~WARN: the order of args in a shift operation is incorrect
            result := shr(shr(x, 8), 0x8421084210842108cc6318c6db6d54be) //~WARN: the order of args in a shift operation is incorrect
        }
    }
}
