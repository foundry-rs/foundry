// SPDX-License-Identifier: MIT OR Apache-2.0
pragma solidity ^0.8.18;

import "utils/Test.sol";

contract B {
    function a() public returns (uint256) {
        return 100;
    }
}

contract Refunder {
    uint256 slot = 1;

    function set(uint256 value) public returns (uint256) {
        slot = value;
        return value;
    }
}

contract RefundDriver {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    Refunder refunder = new Refunder();

    function run() public returns (int64) {
        refunder.set(2);
        vm.resetGasMetering();
        // Restoring the original value refunds more than the frame spends. The frame starts after
        // the reset, so it keeps its refund.
        refunder.set(1);
        return vm.lastFrameGas().gasRefunded;
    }
}

contract Store {
    uint256 public slot;

    function set(uint256 value) external {
        slot = value;
    }
}

contract SetAndClear {
    // The second call restores the original value of the slot, so its refund is more than its gas.
    function run(Store store) external {
        store.set(1);
        store.set(0);
    }
}

// https://github.com/foundry-rs/foundry/issues/19148
contract GasMeteringRefundTest is Test {
    RefundDriver driver;

    // Deploy in an earlier transaction, so that the tests see the stored values as original.
    function setUp() public {
        driver = new RefundDriver();
    }

    function testGasMeteringResetKeepsRefundOfLaterFrame() public {
        // SSTORE_RESET - WARM_STORAGE_READ, as without the reset.
        assertEq(driver.run(), 2800);
    }

    function testGasMeteringResumeKeepsRefundOfLaterFrame() public {
        uint256 gasNormal = measureSetAndClear();

        vm.pauseGasMetering();
        vm.resumeGasMetering();

        assertEq(measureSetAndClear(), gasNormal);
    }

    function measureSetAndClear() internal returns (uint256) {
        Store store = new Store();
        SetAndClear caller = new SetAndClear();
        uint256 gasStart = gasleft();
        caller.run(store);
        return gasStart - gasleft();
    }
}

contract GasMeteringTest is Test {
    function testGasMetering() public {
        uint256 gas_start = gasleft();

        consumeGas();

        uint256 gas_end_normal = gas_start - gasleft();

        vm.pauseGasMetering();
        uint256 gas_start_not_metered = gasleft();

        consumeGas();

        uint256 gas_end_not_metered = gas_start_not_metered - gasleft();
        vm.resumeGasMetering();

        uint256 gas_start_metered = gasleft();

        consumeGas();

        uint256 gas_end_resume_metered = gas_start_metered - gasleft();

        assertEq(gas_end_normal, gas_end_resume_metered);
        assertEq(gas_end_not_metered, 0);
    }

    function testGasMeteringExternal() public {
        B b = new B();

        uint256 gas_start = gasleft();

        b.a();

        uint256 gas_end_normal = gas_start - gasleft();

        vm.pauseGasMetering();
        uint256 gas_start_not_metered = gasleft();

        b.a();

        uint256 gas_end_not_metered = gas_start_not_metered - gasleft();
        vm.resumeGasMetering();

        uint256 gas_start_metered = gasleft();

        b.a();

        uint256 gas_end_resume_metered = gas_start_metered - gasleft();

        assertEq(gas_end_normal, gas_end_resume_metered);
        assertEq(gas_end_not_metered, 0);
    }

    function testGasMeteringContractCreate() public {
        vm.pauseGasMetering();
        uint256 gas_start_not_metered = gasleft();

        B b = new B();

        uint256 gas_end_not_metered = gas_start_not_metered - gasleft();
        vm.resumeGasMetering();

        assertEq(gas_end_not_metered, 0);
    }

    function consumeGas() internal returns (uint256 x) {
        for (uint256 i; i < 10000; i++) {
            x += i;
        }
    }
}
