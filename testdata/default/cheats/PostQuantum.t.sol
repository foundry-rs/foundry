// SPDX-License-Identifier: MIT OR Apache-2.0
pragma solidity ^0.8.18;

import "utils/Test.sol";

// Expected keys and signatures are from OpenSSL 3.6.5: `openssl genpkey -pkeyopt hexseed:<seed>` and
// `openssl pkeyutl -sign -rawin -pkeyopt deterministic:1` with `ML-DSA-65` and `SLH-DSA-SHAKE-128s`.
contract PostQuantumTest is Test {
    uint256 constant ML_DSA_65_KEY = 0xCA5E;
    bytes constant SLH_DSA_128S_KEY =
        hex"121212121212121212121212121212121212121212121212121212121212121212121212121212121212121212121212452f9e710f06109cf7f96dc83e0a4617";
    bytes32 constant DIGEST = keccak256("post-quantum");

    function testMlDsa65() public {
        (bytes memory publicKey, address keyAddr) = vm.publicKeyMlDsa65(ML_DSA_65_KEY);
        assertEq(keccak256(publicKey), 0x4ad58a83b8907b75e92808ec8d00cb16991a3410c7368729dfe2456e37221189);
        bytes32 tag = keccak256("ml-dsa-65:address:v1");
        assertEq(keyAddr, address(uint160(uint256(keccak256(abi.encodePacked(bytes1(0x0a), tag, publicKey))))));
        // `0x0a || publicKey || signature`.
        assertEq(
            keccak256(vm.signMlDsa65(ML_DSA_65_KEY, DIGEST)),
            0xf01ba6c9db05531a905115ba2db10e4a8e6d41b4a3fb58289706dde1dd3d5634
        );
    }

    function testSlhDsa128s() public {
        (bytes32 publicKey, address keyAddr) = vm.publicKeySlhDsa128s(SLH_DSA_128S_KEY);
        assertEq(publicKey, 0x12121212121212121212121212121212452f9e710f06109cf7f96dc83e0a4617);
        bytes32 tag = keccak256("slh-dsa-shake-128s:address:v1");
        assertEq(keyAddr, address(uint160(uint256(keccak256(abi.encodePacked(bytes1(0x06), tag, publicKey))))));
        // `0x06 || publicKey || signature`.
        assertEq(
            keccak256(vm.signSlhDsa128s(SLH_DSA_128S_KEY, DIGEST)),
            0x4d2d8adc7431d07cf9c07788e5502b8c0cc701189067d9c08241ea9e591c1635
        );
    }

    function testRejectsInvalidSlhDsa128sKey() public {
        vm._expectCheatcodeRevert(
            "vm.publicKeySlhDsa128s: invalid slh-dsa-128s private key: expected 64 hex-encoded bytes"
        );
        vm.publicKeySlhDsa128s(hex"1234");

        // `PK.root` is not the one the seeds generate.
        bytes memory key = SLH_DSA_128S_KEY;
        key[63] = 0x00;
        vm._expectCheatcodeRevert(
            "vm.signSlhDsa128s: invalid slh-dsa-128s private key: its public key does not match its seeds"
        );
        vm.signSlhDsa128s(key, DIGEST);
    }
}
