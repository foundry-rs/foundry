//@compile-flags: --only-lint nested-call-after-expect-revert

// SPDX-License-Identifier: MIT
pragma solidity ^0.8.18;

interface Vm {
    function addr(uint256 key) external returns (address);
    function expectPartialRevert(bytes4 data) external;
    function expectRevert() external;
    function expectRevert(bytes4 data) external;
    function expectRevert(uint64 count) external;
    function prank(address sender) external;
}

library PublicLib {
    function double(uint256 value) external pure returns (uint256) {
        return value * 2;
    }
}

library InternalLib {
    function double(uint256 value) internal pure returns (uint256) {
        return value * 2;
    }
}

contract Empty {}

contract Target {
    error Failed();

    uint256 public value;

    constructor(uint256) {}

    function self() external view returns (Target) {
        return this;
    }

    function set(uint256) external payable {
        revert Failed();
    }

    function setHash(bytes32) external pure {
        revert Failed();
    }

    function setOwner(address) external pure {
        revert Failed();
    }

    function setData(bytes memory) external pure {
        revert Failed();
    }
}

contract NestedCallAfterExpectRevert {
    address constant VM_ADDRESS = address(uint160(uint256(keccak256("hevm cheat code"))));
    Vm constant vm = Vm(VM_ADDRESS);
    Vm notVm;
    Target target;

    function argument() public {
        vm.expectRevert(Target.Failed.selector);
        target.set(target.value()); //~WARN: `vm.expectRevert` applies to this nested call, not to the outer call
    }

    function partialRevert() public {
        vm.expectPartialRevert(Target.Failed.selector);
        target.set(target.value()); //~WARN: `vm.expectPartialRevert` applies to this nested call, not to the outer call
    }

    function count() public {
        vm.expectRevert(uint64(2));
        target.set(target.value()); //~WARN: `vm.expectRevert` applies to this nested call, not to the outer call
    }

    function receiver() public {
        vm.expectRevert();
        target.self().set(1); //~WARN: `vm.expectRevert` applies to this nested call, not to the outer call
    }

    function option() public {
        vm.expectRevert();
        target.set{value: target.value()}(1); //~WARN: `vm.expectRevert` applies to this nested call, not to the outer call
    }

    function constructorArgument() public {
        vm.expectRevert();
        new Target(target.value()); //~WARN: `vm.expectRevert` applies to this nested call, not to the outer call
    }

    function nestedCreation() public {
        vm.expectRevert();
        target.setOwner(address(new Empty())); //~WARN: `vm.expectRevert` applies to this nested call, not to the outer call
    }

    function publicLibrary() public {
        vm.expectRevert();
        target.set(PublicLib.double(1)); //~WARN: `vm.expectRevert` applies to this nested call, not to the outer call
    }

    function precompile() public {
        vm.expectRevert();
        target.setHash(sha256("data")); //~WARN: `vm.expectRevert` applies to this nested call, not to the outer call
    }

    function throughInternalFunction() public {
        vm.expectRevert();
        target.set(InternalLib.double(target.value())); //~WARN: `vm.expectRevert` applies to this nested call, not to the outer call
        vm.expectRevert();
        target.set(InternalLib.double(1) + target.value()); //~WARN: `vm.expectRevert` applies to this nested call, not to the outer call
    }

    function lowLevel() public {
        vm.expectRevert();
        (bool ok,) = address(target).call(abi.encodeCall(Target.set, (target.value()))); //~WARN: `vm.expectRevert` applies to this nested call, not to the outer call
        ok;
    }

    function tryCall() public {
        vm.expectRevert();
        try target.set(target.value()) {} catch {} //~WARN: `vm.expectRevert` applies to this nested call, not to the outer call
    }

    function onlyFirstNestedCall() public {
        vm.expectRevert();
        target.self().set(target.value()); //~WARN: `vm.expectRevert` applies to this nested call, not to the outer call
    }

    function cheatcodeBetween() public {
        vm.expectRevert();
        vm.prank(address(1));
        target.set(target.value()); //~WARN: `vm.expectRevert` applies to this nested call, not to the outer call
    }

    function cheatcodeArgument() public {
        vm.expectRevert();
        vm.prank(address(target.self())); //~WARN: `vm.expectRevert` applies to this nested call, not to the outer call
        target.set(1);
    }

    function nestedBlocks(bool flag) public {
        if (flag) {
            vm.expectRevert();
            target.set(target.value()); //~WARN: `vm.expectRevert` applies to this nested call, not to the outer call
        }
        for (uint256 i; i < 2; i++) {
            vm.expectRevert();
            target.set(target.value()); //~WARN: `vm.expectRevert` applies to this nested call, not to the outer call
        }
        unchecked {
            vm.expectRevert();
            target.set(target.value()); //~WARN: `vm.expectRevert` applies to this nested call, not to the outer call
        }
        try target.self() {
            vm.expectRevert();
            target.set(target.value()); //~WARN: `vm.expectRevert` applies to this nested call, not to the outer call
        } catch {}
    }

    function evaluatedFirst() public {
        uint256 value = target.value();
        vm.expectRevert();
        target.set(value);
    }

    function nestedInExpectation() public {
        vm.expectRevert(bytes4(uint32(target.value())));
        target.set(1);
    }

    function separateStatement() public {
        vm.expectRevert();
        uint256 value = target.value();
        target.set(value);
    }

    function afterExpectedCall() public {
        vm.expectRevert();
        target.set(1);
        target.set(target.value());
    }

    function nestedCheatcode() public {
        vm.expectRevert();
        target.setOwner(vm.addr(1));
    }

    function noCallFrame(uint256 length) public {
        vm.expectRevert();
        target.set(address(target).balance + InternalLib.double(gasleft()));
        vm.expectRevert();
        target.setHash(keccak256(abi.encode(Target(address(1)))));
        vm.expectRevert();
        target.setData(new bytes(length));
    }

    function internalCallMayRevert() public {
        vm.expectRevert();
        callTarget();
        target.set(target.value());
    }

    function internalCallArgument() public {
        vm.expectRevert();
        check(target.value());
    }

    function unknownControlFlow(bool flag) public {
        vm.expectRevert();
        if (flag) target.set(1);
        target.set(target.value());
    }

    function otherContract() public {
        notVm.expectRevert();
        target.set(target.value());
    }

    function suppressed() public {
        vm.expectRevert();
        // forge-lint: disable-next-line(nested-call-after-expect-revert)
        target.set(target.value());
    }

    function callTarget() internal {
        target.set(1);
    }

    function check(uint256) internal {
        target.set(1);
    }
}
