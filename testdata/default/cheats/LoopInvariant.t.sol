// SPDX-License-Identifier: MIT OR Apache-2.0
pragma solidity ^0.8.18;

import "utils/Test.sol";

contract LoopInvariantTest is Test {
    function sum(uint256 n, uint256 step) external pure returns (uint256 total) {
        for (uint256 i = 0; i < n; i++) {
            vm.loopInvariant(total == 2 * i);
            total += step;
        }
    }

    function testLoopInvariantHolds() public {
        assertEq(this.sum(10, 2), 20);
    }

    function testLoopInvariantHoldsFuzzed(uint8 n) public {
        assertEq(this.sum(n, 2), 2 * uint256(n));
    }

    function testRevertIfLoopInvariantViolated() public {
        // The invariant holds on entry and fails after the first iteration.
        vm._expectCheatcodeRevert("assertion failed");
        vm.loopInvariant(false);

        vm.expectRevert("vm.loopInvariant: assertion failed");
        this.sum(2, 3);
    }
}
