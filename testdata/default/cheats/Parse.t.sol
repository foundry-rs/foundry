// SPDX-License-Identifier: MIT OR Apache-2.0
pragma solidity ^0.8.18;

import "utils/Test.sol";

contract ParseTest is Test {
    function testParseBytes() public {
        bytes memory testBytes = hex"7109709ECfa91a80626fF3989D68f67F5b1DD12D";

        string memory stringBytes = "0x7109709ECfa91a80626fF3989D68f67F5b1DD12D";
        assertEq(testBytes, vm.parseBytes(stringBytes));

        stringBytes = "7109709ECfa91a80626fF3989D68f67F5b1DD12D";
        assertEq(testBytes, vm.parseBytes(stringBytes));
    }

    function testParseBytesFuzzed(bytes memory testBytes) public {
        string memory stringBytes = vm.toString(testBytes);
        assertEq(testBytes, vm.parseBytes(stringBytes));
    }

    function testParseAddress() public {
        address testAddress = 0x7109709ECfa91a80626fF3989D68f67F5b1DD12D;

        string memory stringAddress = "0x7109709ECfa91a80626fF3989D68f67F5b1DD12D";
        assertEq(testAddress, vm.parseAddress(stringAddress));

        stringAddress = "7109709ECfa91a80626fF3989D68f67F5b1DD12D";
        assertEq(testAddress, vm.parseAddress(stringAddress));
    }

    function testParseAddressFuzzed(address testAddress) public {
        string memory stringAddress = vm.toString(testAddress);
        assertEq(testAddress, vm.parseAddress(stringAddress));
    }

    function testParseUint() public {
        uint256 testUint256 = 420;

        string memory stringUint256 = "420";
        assertEq(testUint256, vm.parseUint(stringUint256));
    }

    function testParseUintStringBytes() public {
        uint256 testUint256 = 420;

        string memory stringUint256 = "0x1A4";
        assertEq(testUint256, vm.parseUint(stringUint256));
    }

    function testParseUintBytes() public {
        uint256 testUint256 = 420;
        bytes memory testBytes = hex"01A4";
        string memory stringUint256 = vm.toString(testBytes);
        assertEq(testUint256, vm.parseUint(stringUint256));
    }

    function testParseUintFuzzed(uint256 testUint256) public {
        string memory stringUint256 = vm.toString(testUint256);
        assertEq(testUint256, vm.parseUint(stringUint256));
    }

    function testParseInt() public {
        int256 testInt256 = 420;

        string memory stringInt256 = "420";
        assertEq(testInt256, vm.parseInt(stringInt256));
    }

    function testParseIntFuzzed(int256 testInt256) public {
        string memory stringInt256 = vm.toString(testInt256);
        assertEq(testInt256, vm.parseInt(stringInt256));
    }

    function testParseBytes32() public {
        bytes32 testBytes = "test";

        string memory stringBytes = "7465737400000000000000000000000000000000000000000000000000000000";
        assertEq(testBytes, vm.parseBytes32(stringBytes));

        stringBytes = "0x7465737400000000000000000000000000000000000000000000000000000000";
        assertEq(testBytes, vm.parseBytes32(stringBytes));
    }

    function testParseBytes32Fuzzed(bytes32 testBytes) public {
        string memory stringBytes = vm.toString(testBytes);
        assertEq(testBytes, vm.parseBytes32(stringBytes));
    }

    function testParseBool() public {
        bool testBool = true;

        string memory stringBool = "true";
        assertEq(testBool, vm.parseBool(stringBool));
    }

    function testParseBoolFuzzed(bool testBool) public {
        string memory stringBool = vm.toString(testBool);
        assertEq(testBool, vm.parseBool(stringBool));
    }

    function testParseErrorBytes() public {
        (bool success, bytes memory data) = address(vm).call(abi.encodeCall(vm.parseUint, ("ff")));
        assertTrue(!success);
        assertEq(
            data,
            abi.encodeWithSignature(
                "CheatcodeError(string)",
                "vm.parseUint: failed parsing \"ff\" as type `uint256`: missing hex prefix (\"0x\") for hex string"
            )
        );
    }

    // A digit-only string is decimal, so a failure must not be reported as a missing hex prefix.
    function testParseErrorDecimalTooLarge() public {
        string memory twoPow256 = "115792089237316195423570985008687907853269984665640564039457584007913129639936";
        string memory twoPow255 = "57896044618658097711785492504343953926634992332820282019728792003956564819968";
        string memory uintTooLarge = string.concat(
            "failed parsing \"",
            twoPow256,
            "\" as type `uint256`: parser error:\n",
            twoPow256,
            "\n                                                                              ^\nthe value is too large to fit the target type"
        );

        assertParseError(abi.encodeCall(vm.parseUint, (twoPow256)), string.concat("vm.parseUint: ", uintTooLarge));
        assertParseError(
            abi.encodeCall(vm.parseInt, (twoPow255)),
            string.concat(
                "vm.parseInt: failed parsing \"",
                twoPow255,
                "\" as type `int256`: parser error:\n",
                twoPow255,
                "\n^\nnumber too large to fit in target type"
            )
        );
        // Both a JSON string and a JSON number reach the same parser.
        assertParseError(
            abi.encodeWithSignature("parseJsonUint(string,string)", string.concat('{"a":"', twoPow256, '"}'), ".a"),
            string.concat("vm.parseJsonUint: ", uintTooLarge)
        );
        assertParseError(
            abi.encodeWithSignature("parseJsonUint(string,string)", string.concat('{"a":', twoPow256, "}"), ".a"),
            string.concat("vm.parseJsonUint: ", uintTooLarge)
        );
        assertParseError(
            abi.encodeCall(vm.parseUint, ("")),
            "vm.parseUint: failed parsing \"\" as type `uint256`: parser error:\n\n^\nexpected at least one digit"
        );
    }

    // The parser already takes hex without "0x", so these fail for their own reason, and adding the
    // prefix would not help.
    function testParseErrorBytesNoPrefixHint() public {
        assertParseErrorReason(abi.encodeCall(vm.parseBytes32, ("12")), "invalid string length");
        assertParseErrorReason(abi.encodeCall(vm.parseBytes, ("123")), "odd number of digits");
        assertParseErrorReason(abi.encodeCall(vm.parseBytes32, ("")), "parser error");
        assertParseErrorReason(
            abi.encodeWithSignature("parseJsonBytes32(string,string)", '{"a":"12"}', ".a"), "invalid string length"
        );
        // An empty `bytes` value is the one case the prefix fixes.
        assertParseError(
            abi.encodeCall(vm.parseBytes, ("")),
            "vm.parseBytes: failed parsing \"\" as type `bytes`: missing hex prefix (\"0x\") for hex string"
        );
    }

    function assertParseError(bytes memory call, string memory expected) internal {
        (bool success, bytes memory data) = address(vm).call(call);
        assertTrue(!success);
        assertEq(data, abi.encodeWithSignature("CheatcodeError(string)", expected));
    }

    function assertParseErrorReason(bytes memory call, string memory reason) internal {
        (bool success, bytes memory data) = address(vm).call(call);
        assertTrue(!success);
        bytes memory encoded = new bytes(data.length - 4);
        for (uint256 i = 0; i < encoded.length; i++) {
            encoded[i] = data[i + 4];
        }
        string memory message = abi.decode(encoded, (string));
        assertTrue(vm.contains(message, reason), message);
        assertTrue(!vm.contains(message, "missing hex prefix"), message);
    }
}
