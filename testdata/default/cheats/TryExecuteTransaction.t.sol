// SPDX-License-Identifier: MIT
pragma solidity ^0.8.18;

import "utils/Test.sol";

interface ITryToken {
    error InsufficientBalance(uint256 available, uint256 required, address token);
}

contract TryExecuteTransactionTest is Test {
    event Emitted();

    uint256 internal written;

    function test_try_execute_success_returns_output() public {
        (bool success, bytes memory output) = vm.tryExecuteTransaction(signedTransaction(abi.encodeCall(this.ok, ())));
        assertTrue(success);
        assertEq(output, abi.encode(uint256(42)));
    }

    function test_try_execute_revert_returns_exact_data() public {
        bytes memory raw = signedTransaction(abi.encodeCall(this.customRevert, ()));
        uint64 nonce = vm.getNonce(vm.addr(1));
        (bool success, bytes memory output) = vm.tryExecuteTransaction(raw);
        assertTrue(!success);
        assertEq(output, abi.encodeWithSelector(ITryToken.InsufficientBalance.selector, 0, 1000000, address(0x20C0)));
        // The transaction's write is reverted, but the sender's nonce is still used.
        assertEq(written, 0);
        assertEq(vm.getNonce(vm.addr(1)), nonce + 1);
    }

    function test_try_execute_empty_revert() public {
        (bool success, bytes memory output) =
            vm.tryExecuteTransaction(signedTransaction(abi.encodeCall(this.emptyRevert, ())));
        assertTrue(!success);
        assertEq(output.length, 0);
    }

    function test_try_execute_halt_is_cheatcode_error() public {
        bytes memory raw = signedTransaction(abi.encodeCall(this.halt, ()));
        vm._expectCheatcodeRevert("transaction halted: InvalidFEOpcode");
        vm.tryExecuteTransaction(raw);
    }

    function test_try_execute_malformed_is_cheatcode_error() public {
        vm._expectCheatcodeRevert("failed to decode RLP-encoded transaction");
        vm.tryExecuteTransaction(hex"ff");
    }

    function test_try_execute_records_logs_of_successful_transaction() public {
        bytes memory raw = signedTransaction(abi.encodeCall(this.emitAndReturn, ()));
        vm.recordLogs();
        (bool success,) = vm.tryExecuteTransaction(raw);
        assertTrue(success);
        assertEq(vm.getRecordedLogs().length, 1);
    }

    function test_try_execute_drops_logs_of_reverted_transaction() public {
        bytes memory raw = signedTransaction(abi.encodeCall(this.emitAndRevert, ()));
        vm.recordLogs();
        (bool success,) = vm.tryExecuteTransaction(raw);
        assertTrue(!success);
        assertEq(vm.getRecordedLogs().length, 0);
    }

    function emitAndReturn() external {
        emit Emitted();
    }

    function emitAndRevert() external {
        emit Emitted();
        revert();
    }

    function ok() external pure returns (uint256) {
        return 42;
    }

    function customRevert() external {
        written = 1;
        revert ITryToken.InsufficientBalance(0, 1000000, address(0x20C0));
    }

    function emptyRevert() external pure {
        revert();
    }

    function halt() external pure {
        assembly {
            invalid()
        }
    }

    function signedTransaction(bytes memory data) internal returns (bytes memory) {
        uint256 privateKey = 1;
        vm.chainId(1);
        vm.deal(vm.addr(privateKey), 1 ether);
        bytes[] memory unsigned = new bytes[](9);
        unsigned[0] = trim(bytes32(uint256(vm.getNonce(vm.addr(privateKey)))));
        unsigned[1] = hex"01";
        unsigned[2] = hex"030d40";
        unsigned[3] = abi.encodePacked(address(this));
        unsigned[5] = data;
        unsigned[6] = hex"01";
        (uint8 v, bytes32 r, bytes32 s) = vm.sign(privateKey, keccak256(vm.toRlp(unsigned)));
        unsigned[6] = abi.encodePacked(v + 10);
        unsigned[7] = trim(r);
        unsigned[8] = trim(s);
        return vm.toRlp(unsigned);
    }

    function trim(bytes32 value) internal pure returns (bytes memory out) {
        uint256 offset;
        while (offset < 32 && value[offset] == bytes1(0)) {
            offset++;
        }
        out = new bytes(32 - offset);
        for (uint256 i; i < out.length; i++) {
            out[i] = value[offset + i];
        }
    }
}
