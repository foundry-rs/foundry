// SPDX-License-Identifier: MIT OR Apache-2.0
pragma solidity ^0.8.18;

import "utils/Test.sol";

contract GasPriceReader {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    uint256 public seen;
    uint256 public nestedSeen;

    function read() external view returns (uint256) {
        return tx.gasprice;
    }

    function record() external {
        seen = tx.gasprice;
        nestedSeen = this.read();
    }

    function recordAndRevert() external view {
        revert(vm.toString(tx.gasprice));
    }

    function pin(uint256 gasPrice) external {
        vm.txGasPrice(gasPrice);
        seen = tx.gasprice;
    }

    function arm(uint256 gasPrice) external {
        vm.nextCallGasPrice(gasPrice);
    }

    function armAndRevert(uint256 gasPrice) external {
        vm.nextCallGasPrice(gasPrice);
        revert("armed");
    }

    // Reads its own gas price around a call that reads `gasPrice`.
    function recordAround(uint256 gasPrice) external {
        uint256 outer = this.read();
        vm.nextCallGasPrice(gasPrice);
        nestedSeen = this.read();
        require(this.read() == outer, "not restored");
        seen = outer;
    }
}

contract GasPriceConstructor {
    uint256 public seen;

    constructor() {
        seen = tx.gasprice;
    }
}

contract NextCallGasPriceTest is Test {
    GasPriceReader reader;

    function setUp() public {
        reader = new GasPriceReader();
    }

    function testAppliesToNextCallOnly() public {
        uint256 before = reader.read();
        vm.nextCallGasPrice(before + 7);
        vm.prank(address(0xA11CE));
        reader.record();
        assertEq(reader.seen(), before + 7);
        assertEq(reader.nestedSeen(), before + 7);
        assertEq(reader.read(), before);
    }

    function testRestoresAfterRevert() public {
        uint256 before = reader.read();
        vm.nextCallGasPrice(before + 7);
        try reader.recordAndRevert() {
            fail();
        } catch Error(string memory reason) {
            assertEq(reason, vm.toString(before + 7));
        }
        assertEq(reader.read(), before);
    }

    function testRestoresAfterCreate() public {
        uint256 before = reader.read();
        vm.nextCallGasPrice(before + 7);
        new GasPriceReader();
        assertEq(reader.read(), before);
    }

    function testTxGasPriceTakesPrecedence() public {
        vm.txGasPrice(5);
        vm.nextCallGasPrice(7);
        reader.record();
        assertEq(reader.seen(), 5);
        assertEq(reader.read(), 5);
    }

    // A handler that sets the same price persists it, rather than the restore erasing it.
    function testOverrideSetDuringCallPersists() public {
        vm.nextCallGasPrice(7);
        reader.pin(7);
        assertEq(reader.seen(), 7);
        assertEq(reader.read(), 7);

        vm.nextCallGasPrice(9);
        reader.pin(8);
        assertEq(reader.seen(), 8);
        assertEq(reader.read(), 8);
    }

    function testZeroGasPrice() public {
        uint256 before = reader.read();
        vm.nextCallGasPrice(0);
        reader.record();
        assertEq(reader.seen(), 0);
        assertEq(reader.read(), before);
    }

    // A zero gas price applies on top of a non-zero one, and the non-zero one comes back.
    function testZeroGasPriceOverNonZero() public {
        vm.nextCallGasPrice(5);
        reader.recordAround(0);
        assertEq(reader.seen(), 5);
        assertEq(reader.nestedSeen(), 0);
    }

    // A gas price a callee sets without making a call ends with it, so the nested call of a later
    // call at the same depth does not read it.
    function testDroppedWhenCalleeReturnsWithoutCall() public {
        uint256 before = reader.read();
        reader.arm(before + 7);
        reader.record();
        assertEq(reader.seen(), before);
        assertEq(reader.nestedSeen(), before);
    }

    function testDroppedWhenCalleeRevertsWithoutCall() public {
        uint256 before = reader.read();
        try reader.armAndRevert(before + 7) {
            fail();
        } catch Error(string memory reason) {
            assertEq(reason, "armed");
        }
        reader.record();
        assertEq(reader.seen(), before);
        assertEq(reader.nestedSeen(), before);
    }

    // `vm.deployCode` creates the contract as a create made by the caller.
    function testAppliesToDeployCode() public {
        uint256 before = reader.read();
        vm.nextCallGasPrice(before + 7);
        address created = vm.deployCode("cheats/NextCallGasPrice.t.sol:GasPriceConstructor");
        assertEq(GasPriceConstructor(created).seen(), before + 7);
        assertEq(reader.read(), before);
    }

    function testRevertsAboveU64() public {
        vm._expectCheatcodeRevert("gas price must be less than 2^64");
        vm.nextCallGasPrice(uint256(type(uint64).max) + 1);
    }
}

/// forge-config: default.isolate = true
contract IsolatedNextCallGasPriceTest is Test {
    GasPriceReader reader;

    function setUp() public {
        reader = new GasPriceReader();
    }

    function testAppliesToNextCallOnly() public {
        uint256 before = reader.read();
        vm.nextCallGasPrice(before + 7);
        reader.record();
        assertEq(reader.seen(), before + 7);
        assertEq(reader.nestedSeen(), before + 7);
        assertEq(reader.read(), before);
    }
}

contract NextCallGasPriceSetUpTest is Test {
    GasPriceReader reader;
    uint256 before;

    // `setUp` ends without making the call, so the test does not read the gas price.
    function setUp() public {
        reader = new GasPriceReader();
        before = reader.read();
        vm.nextCallGasPrice(before + 7);
    }

    function testDroppedAfterSetUp() public {
        reader.record();
        assertEq(reader.seen(), before);
        assertEq(reader.nestedSeen(), before);
    }
}
