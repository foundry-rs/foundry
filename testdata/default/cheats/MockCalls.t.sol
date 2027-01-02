// SPDX-License-Identifier: MIT OR Apache-2.0
pragma solidity ^0.8.18;

import "utils/Test.sol";

contract MockCallsTest is Test {
    function testMockCallsLastShouldPersist() public {
        address mockUser = vm.addr(vm.randomUint());
        address mockErc20 = vm.addr(vm.randomUint());
        bytes memory data = abi.encodeWithSignature("balanceOf(address)", mockUser);
        bytes[] memory mocks = new bytes[](2);
        mocks[0] = abi.encode(2 ether);
        mocks[1] = abi.encode(7.219 ether);
        vm.mockCalls(mockErc20, data, mocks);
        (, bytes memory ret1) = mockErc20.call(data);
        assertEq(abi.decode(ret1, (uint256)), 2 ether);
        (, bytes memory ret2) = mockErc20.call(data);
        assertEq(abi.decode(ret2, (uint256)), 7.219 ether);
        (, bytes memory ret3) = mockErc20.call(data);
        assertEq(abi.decode(ret3, (uint256)), 7.219 ether);
    }

    function testMockCallsWithValue() public {
        address mockUser = vm.addr(vm.randomUint());
        address mockErc20 = vm.addr(vm.randomUint());
        bytes memory data = abi.encodeWithSignature("balanceOf(address)", mockUser);
        bytes[] memory mocks = new bytes[](3);
        mocks[0] = abi.encode(2 ether);
        mocks[1] = abi.encode(1 ether);
        mocks[2] = abi.encode(6.423 ether);
        vm.deal(address(this), 3 ether);
        vm.mockCalls(mockErc20, 1 ether, data, mocks);
        (, bytes memory ret1) = mockErc20.call{value: 1 ether}(data);
        assertEq(abi.decode(ret1, (uint256)), 2 ether);
        assertEq(mockErc20.balance, 1 ether);
        (, bytes memory ret2) = mockErc20.call{value: 1 ether}(data);
        assertEq(abi.decode(ret2, (uint256)), 1 ether);
        assertEq(mockErc20.balance, 2 ether);
        (, bytes memory ret3) = mockErc20.call{value: 1 ether}(data);
        assertEq(abi.decode(ret3, (uint256)), 6.423 ether);
        assertEq(mockErc20.balance, 3 ether);
    }

    function testMockCallsFailedValueTransferKeepsQueue() public {
        address mockErc20 = vm.addr(vm.randomUint());
        bytes memory data = abi.encodeWithSignature("balanceOf(address)", address(this));
        bytes[] memory mocks = new bytes[](2);
        mocks[0] = abi.encode(2 ether);
        mocks[1] = abi.encode(1 ether);
        vm.mockCalls(mockErc20, 1 ether, data, mocks);

        vm.deal(address(this), 0);
        (bool ok,) = mockErc20.call{value: 1 ether}(data);
        assertTrue(!ok);

        vm.deal(address(this), 2 ether);
        (, bytes memory ret1) = mockErc20.call{value: 1 ether}(data);
        assertEq(abi.decode(ret1, (uint256)), 2 ether);
        (, bytes memory ret2) = mockErc20.call{value: 1 ether}(data);
        assertEq(abi.decode(ret2, (uint256)), 1 ether);
    }

    function testMockCalls() public {
        address mockUser = vm.addr(vm.randomUint());
        address mockErc20 = vm.addr(vm.randomUint());
        bytes memory data = abi.encodeWithSignature("balanceOf(address)", mockUser);
        bytes[] memory mocks = new bytes[](3);
        mocks[0] = abi.encode(2 ether);
        mocks[1] = abi.encode(1 ether);
        mocks[2] = abi.encode(6.423 ether);
        vm.mockCalls(mockErc20, data, mocks);
        (, bytes memory ret1) = mockErc20.call(data);
        assertEq(abi.decode(ret1, (uint256)), 2 ether);
        (, bytes memory ret2) = mockErc20.call(data);
        assertEq(abi.decode(ret2, (uint256)), 1 ether);
        (, bytes memory ret3) = mockErc20.call(data);
        assertEq(abi.decode(ret3, (uint256)), 6.423 ether);
    }
}

// Each test consumes the returns that `setUp` mocked from the start.
contract MockCallsInSetUpTest is Test {
    address constant MOCK = address(0x1234);

    function setUp() public {
        bytes[] memory mocks = new bytes[](3);
        for (uint256 i = 0; i < mocks.length; i++) {
            mocks[i] = abi.encode(i);
        }
        vm.mockCalls(MOCK, hex"12345678", mocks);
    }

    function testConsumeAll() public {
        for (uint256 i = 0; i < 5; i++) {
            assertEq(callMock(), i < 3 ? i : 2);
        }
    }

    function testConsumeOne() public {
        assertEq(callMock(), 0);
    }

    function testFuzzConsume(uint8 calls) public {
        for (uint256 i = 0; i < calls % 4; i++) {
            assertEq(callMock(), i < 3 ? i : 2);
        }
        vm.clearMockedCalls();
        assertEq(MOCK.code.length, 1);
    }

    function callMock() internal returns (uint256) {
        (bool success, bytes memory ret) = MOCK.call(hex"12345678");
        require(success);
        return abi.decode(ret, (uint256));
    }
}
