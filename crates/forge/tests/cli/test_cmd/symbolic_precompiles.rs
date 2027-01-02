use super::symbolic_helpers::{
    assert_symbolic_witness, json_test_result, symbolic_test, symbolic_test_json,
};
use foundry_test_utils::{forgetest_init, snapbox::cmd::OutputAssert, str, util::OutputExt};

/// Asserts that the output contains each suite block, in any order of the suites.
fn assert_suites(mut output: OutputAssert, suites: &[&str]) -> OutputAssert {
    for suite in suites {
        output = output.stdout_eq(format!("...\n{suite}...\n"));
    }
    output
}

// Precompiles run on concrete inputs and accept symbolic inputs, sizes, and payloads, and the
// ecrecover checks agree with a fuzz run over the same properties. Witnesses that a precompile
// only rejects on some inputs, and hash collisions that exist, are reported as counterexamples,
// while a KZG residual that is not modeled leaves the test incomplete.
#[forgetest_init]
fn symbolic_precompiles_accept_inputs(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicPrecompiles.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicPrecompiles is Test {
    function checkHashPrecompiles(uint256) public {
        assertEq(
            sha256(bytes("abc")),
            0xba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad
        );
        assertEq(ripemd160(bytes("abc")), bytes20(hex"8eb208f7e05d987a9b044a8e98c6b087f15a0bfc"));
    }

    function checkIdentityPrecompile(uint256) public {
        (bool ok, bytes memory out) = address(4).staticcall(hex"0102030405");
        assert(ok);
        assertEq(out, hex"0102030405");
    }

    function checkModexpPrecompile(uint256) public {
        bytes memory input = abi.encodePacked(uint256(1), uint256(1), uint256(1), bytes1(0x02), bytes1(0x05), bytes1(0x0d));
        (bool ok, bytes memory out) = address(5).staticcall(input);
        assert(ok);
        assertEq(out, hex"06");
    }

    function checkBn254Precompiles(uint256) public {
        bytes memory emptyPointPair = new bytes(128);
        (bool okAdd, bytes memory addOut) = address(6).staticcall(emptyPointPair);
        assert(okAdd);
        assertEq(addOut.length, 64);
        assertEq(keccak256(addOut), keccak256(new bytes(64)));

        bytes memory emptyMul = new bytes(96);
        (bool okMul, bytes memory mulOut) = address(7).staticcall(emptyMul);
        assert(okMul);
        assertEq(mulOut.length, 64);
        assertEq(keccak256(mulOut), keccak256(new bytes(64)));

        (bool okPair, bytes memory pairOut) = address(8).staticcall("");
        assert(okPair);
        assertEq(pairOut, abi.encode(uint256(1)));
    }

    function checkBlake2fPrecompile(uint256) public {
        bytes memory input = new bytes(213);
        (bool ok, bytes memory out) = address(9).staticcall(input);
        assert(ok);
        assertEq(out.length, 64);
        assertEq(keccak256(out), 0x209b39a06473bccc5b67b4f26619611f672409e4480527289d64c51b9a382bb6);

        (bool invalidOk, bytes memory invalidOut) = address(9).staticcall(hex"00");
        assert(!invalidOk);
        assertEq(invalidOut.length, 0);
    }

    function checkKzgPointEvaluationPrecompile(uint256) public {
        bytes memory input = abi.encodePacked(
            hex"01e798154708fe7789429634053cbf9f99b619f9f084048927333fce637f549b",
            hex"73eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000000",
            hex"1522a4a7f34e1ea350ae07c29c96c7e79655aa926122e95fe69fcbd932ca49e9",
            hex"8f59a8d2a1a625a17f3fea0fe5eb8c896db3764f3185481bc22f91b4aaffcca25f26936857bc3a7c2539ea8ec3a952b7",
            hex"a62ad71d14c5719385c0686f1871430475bf3a00f0aa3f7b8dd99a9abc2160744faf0070725e00b60ad9a026a15b1a8c"
        );

        (bool ok, bytes memory out) = address(0x0a).staticcall(input);
        assert(ok);
        assertEq(
            out,
            hex"000000000000000000000000000000000000000000000000000000000000100073eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000001"
        );

        bytes memory shortInput = new bytes(191);
        (bool shortOk, bytes memory shortOut) = address(0x0a).staticcall(shortInput);
        assert(!shortOk);
        assertEq(shortOut.length, 0);

        input[0] = 0x02;
        (bool mismatchOk, bytes memory mismatchOut) = address(0x0a).staticcall(input);
        assert(!mismatchOk);
        assertEq(mismatchOut.length, 0);
    }

    function checkEcrecoverPrecompile(uint256) public {
        bytes32 digest = keccak256("foundry-symbolic-precompile");
        (uint8 v, bytes32 r, bytes32 s) = vm.sign(1, digest);
        assertEq(ecrecover(digest, v, r, s), vm.addr(1));
    }
}
"#,
    );
    prj.add_test(
        "SymbolicPrecompileInput.t.sol",
        r#"
contract SymbolicPrecompileInput {
    /// forge-config: default.symbolic.array_lengths = [2]
    function checkSymbolicHashDeterminism(bytes memory data) public {
        bytes32 shaA = sha256(data);
        bytes32 shaB = sha256(data);
        assert(shaA == shaB);

        bytes20 ripemdA = ripemd160(data);
        bytes20 ripemdB = ripemd160(data);
        assert(ripemdA == ripemdB);
    }

    function checkSymbolicEcrecoverDeterminism(
        bytes32 digest,
        uint8 v,
        bytes32 r,
        bytes32 s
    ) public {
        address first = ecrecover(digest, v, r, s);
        address second = ecrecover(digest, v, r, s);

        assert(first == second);
    }

    // The path pins `a` to 1, so the precompile runs on that value and its digest is exact.
    function checkPinnedHashInput(uint256 a) public pure {
        if (a == 1) {
            assert(
                sha256(abi.encode(a))
                    == 0xec4916dd28fc4c10d78e287ca5d9cc51ee1ae73cbfde08c6b37324cbfaac8bc5
            );
            assert(
                ripemd160(abi.encode(a)) == bytes20(hex"ae387fcfeb723c3f5964509af111cf5a67f30661")
            );
        }
    }

    // The first call stays an opaque term; the guard pins the second one to a digest.
    function checkPinnedHashMatchesEarlierCall(uint256 a) public pure {
        bytes32 first = sha256(abi.encode(a));
        bytes20 firstRipemd = ripemd160(abi.encode(a));
        address firstSigner = ecrecover(bytes32(a), 27, bytes32(a), bytes32(a));
        if (a == 1) {
            assert(first == sha256(abi.encode(a)));
            assert(firstRipemd == ripemd160(abi.encode(a)));
            assert(firstSigner == ecrecover(bytes32(a), 27, bytes32(a), bytes32(a)));
        }
    }
}
"#,
    );
    prj.add_test(
        "EcrecoverReturnData.t.sol",
        r#"
contract EcrecoverReturnData {
    function checkInvalidRecoveryId(bytes32 digest, bytes32 r, bytes32 s) public view {
        bytes memory input = abi.encode(digest, uint256(29), r, s);
        bool ok;
        uint256 size;
        uint256 output;
        assembly {
            let dest := mload(0x40)
            mstore(dest, 0x1234)
            ok := staticcall(gas(), 1, add(input, 0x20), mload(input), dest, 32)
            size := returndatasize()
            output := mload(dest)
        }
        assert(ok);
        assert(size == 0);
        assert(output == 0x1234);
    }

    function checkRecoveryOutput(bytes32 digest, uint8 v, bytes32 r, bytes32 s) public view {
        (bool ok, bytes memory output) = address(1).staticcall(abi.encode(digest, v, r, s));
        assert(ok);
        assert(output.length == 0 || output.length == 32);
        if (output.length == 32) {
            assert(uint256(bytes32(output)) >> 160 == 0);
        }
    }

    // A signature with `r = 0` or `s = 0` never recovers.
    function checkZeroScalarRecoversNothing(bytes32 digest, bytes32 r, bytes32 s) public pure {
        assert(ecrecover(digest, 27, bytes32(0), s) == address(0));
        assert(ecrecover(digest, 28, r, bytes32(0)) == address(0));
    }

    function testFuzzConformance(bytes32 digest, uint8 v, bytes32 r, bytes32 s) public view {
        checkInvalidRecoveryId(digest, r, s);
        checkRecoveryOutput(digest, v, r, s);
        checkZeroScalarRecoversNothing(digest, r, s);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicIdentityPrecompileInput.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicIdentityPrecompileInput is Test {
    /// forge-config: default.symbolic.array_lengths = [2]
    function checkSymbolicIdentity(bytes memory data) public {
        (bool ok, bytes memory out) = address(4).staticcall(data);
        assert(ok);
        assert(out.length == data.length);
        for (uint256 i; i < data.length; ++i) {
            assert(out[i] == data[i]);
        }
    }
}
"#,
    );
    prj.add_test(
        "SymbolicAdvancedPrecompileInput.t.sol",
        r#"
import "forge-std/Test.sol";

/// Before Osaka, so EIP-7823 does not reject large modexp lengths before gas is charged.
/// forge-config: default.evm_version = "cancun"
contract SymbolicAdvancedPrecompileInput is Test {
    function checkSymbolicModexp(bytes1 base) public {
        bytes memory input = abi.encodePacked(
            uint256(1),
            uint256(1),
            uint256(1),
            base,
            bytes1(0x05),
            bytes1(0x0d)
        );
        (bool okA, bytes memory outA) = address(5).staticcall(input);
        (bool okB, bytes memory outB) = address(5).staticcall(input);

        assert(okA);
        assert(okB);
        assertEq(outA.length, 1);
        assertEq(outA.length, outB.length);
        assertEq(keccak256(outA), keccak256(outB));
    }

    function checkSymbolicBlake2f(bytes1 tweak) public {
        bytes memory input = new bytes(213);
        input[10] = tweak;

        (bool okA, bytes memory outA) = address(9).staticcall(input);
        (bool okB, bytes memory outB) = address(9).staticcall(input);

        assert(okA);
        assert(okB);
        assertEq(outA.length, 64);
        assertEq(outA.length, outB.length);
        assertEq(keccak256(outA), keccak256(outB));
    }

    // A 2^28-byte exponent costs about 1.1e10 gas under EIP-2565, more than a call can forward.
    function checkModexpOutOfGas(uint256 base) public view {
        (bool ok,) = address(5).staticcall(abi.encodePacked(uint256(32), uint256(1 << 28), uint256(32), base));
        assert(!ok);
    }

    // An exponent length of 2^255 must run out of gas, not abort the run.
    function checkModexpHugeExponentLength() public view {
        (bool ok,) = address(5).staticcall(
            abi.encodePacked(uint256(1), uint256(1) << 255, uint256(1), uint8(2), uint256(0), uint8(5))
        );
        assert(!ok);
    }

    // 2^32 - 1 rounds cost 4.29e9 gas.
    function checkBlake2fOutOfGas(uint256 m0) public view {
        (bool ok,) = address(9).staticcall(
            abi.encodePacked(type(uint32).max, new bytes(64), m0, new bytes(96), uint64(3), uint64(0), uint8(1))
        );
        assert(!ok);
    }

    // With zero rounds BLAKE2f ignores the state words, so different inputs collide.
    function checkBlake2fZeroRoundsCollide(bytes32 a, bytes32 b) public view {
        require(a != b);
        assert(blake2fZeroRounds(a) != blake2fZeroRounds(b));
    }

    function blake2fZeroRounds(bytes32 h0) internal view returns (bytes32) {
        (bool ok, bytes memory out) = address(9).staticcall(
            abi.encodePacked(uint32(0), h0, new bytes(160), uint64(0), uint64(0), uint8(1))
        );
        require(ok);
        return abi.decode(out, (bytes32));
    }

    function modexp(uint256 b, uint256 e, uint256 m) internal view returns (uint256 r) {
        bytes memory input = abi.encode(uint256(32), uint256(32), uint256(32), b, e, m);
        (bool ok, bytes memory out) = address(5).staticcall(input);
        require(ok);
        r = abi.decode(out, (uint256));
    }

    // modexp is not injective: x^2 == (7 - x)^2 mod 7 for every x.
    function checkModexpOutputsMayCollide(uint256 x) public view {
        require(x > 0 && x < 7);
        assert(modexp(x, 2, 7) != modexp(7 - x, 2, 7));
    }
}

/// forge-config: default.evm_version = "osaka"
contract SymbolicModexpOsakaLimit {
    // EIP-7823: from Osaka, an input longer than 1024 bytes makes the call fail.
    function checkSymbolicModexpLengthLimit(uint256 base) public view {
        (bool ok,) = address(5).staticcall(
            abi.encodePacked(uint256(32), uint256(32), uint256(1025), base, uint256(1), new bytes(1025))
        );
        assert(!ok);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicPrecompileInputSize.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicPrecompileInputSize is Test {
    function checkSymbolicIdentityInputSize(uint256 size) public {
        vm.assume(size <= 4);

        bool ok;
        uint256 rdsize;
        bytes32 word;
        assembly {
            let inPtr := mload(0x40)
            let outPtr := add(inPtr, 0x40)
            mstore(inPtr, 0x0102030400000000000000000000000000000000000000000000000000000000)
            mstore(outPtr, 0)
            ok := staticcall(gas(), 4, inPtr, size, outPtr, 4)
            rdsize := returndatasize()
            word := mload(outPtr)
        }

        bytes32 expected;
        if (size > 0) expected |= bytes32(uint256(0x01) << 248);
        if (size > 1) expected |= bytes32(uint256(0x02) << 240);
        if (size > 2) expected |= bytes32(uint256(0x03) << 232);
        if (size > 3) expected |= bytes32(uint256(0x04) << 224);

        assert(ok);
        assertEq(rdsize, size);
        assertEq(word, expected);
    }

    function checkSymbolicShaInputSize(uint256 size) public {
        vm.assume(size <= 4);

        bool okA;
        bool okB;
        bytes32 outA;
        bytes32 outB;
        assembly {
            let inPtr := mload(0x40)
            let outPtrA := add(inPtr, 0x40)
            let outPtrB := add(inPtr, 0x80)
            mstore(inPtr, 0x0102030400000000000000000000000000000000000000000000000000000000)
            okA := staticcall(gas(), 2, inPtr, size, outPtrA, 32)
            okB := staticcall(gas(), 2, inPtr, size, outPtrB, 32)
            outA := mload(outPtrA)
            outB := mload(outPtrB)
        }

        assert(okA);
        assert(okB);
        assertEq(outA, outB);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicKzgPrecompileInput.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicKzgPrecompileInput is Test {
    function checkSymbolicKzgInvalidWitnessReturnsCounterexample(bytes32 z) public {
        bytes memory input = abi.encodePacked(
            hex"01e798154708fe7789429634053cbf9f99b619f9f084048927333fce637f549b",
            z,
            hex"1522a4a7f34e1ea350ae07c29c96c7e79655aa926122e95fe69fcbd932ca49e9",
            hex"8f59a8d2a1a625a17f3fea0fe5eb8c896db3764f3185481bc22f91b4aaffcca25f26936857bc3a7c2539ea8ec3a952b7",
            hex"a62ad71d14c5719385c0686f1871430475bf3a00f0aa3f7b8dd99a9abc2160744faf0070725e00b60ad9a026a15b1a8c"
        );

        (bool ok,) = address(0x0a).staticcall(input);
        assert(ok);
    }

    function checkSymbolicKzgSuccessWitnessReturnsCounterexample(
        bytes32 versionedHash,
        bytes32 z,
        bytes32 y,
        bytes32 commitmentPrefix,
        bytes16 commitmentSuffix,
        bytes32 proofPrefix,
        bytes16 proofSuffix
    ) public {
        bytes memory input = abi.encodePacked(
            versionedHash,
            z,
            y,
            commitmentPrefix,
            commitmentSuffix,
            proofPrefix,
            proofSuffix
        );

        (bool ok,) = address(0x0a).staticcall(input);
        if (ok) assert(false);
    }

    function checkSymbolicKzgVersionedHashMismatchReturnsCounterexample(bytes31 digestTail) public {
        bytes memory input = abi.encodePacked(
            bytes1(0x01),
            digestTail,
            hex"73eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000000",
            hex"1522a4a7f34e1ea350ae07c29c96c7e79655aa926122e95fe69fcbd932ca49e9",
            hex"8f59a8d2a1a625a17f3fea0fe5eb8c896db3764f3185481bc22f91b4aaffcca25f26936857bc3a7c2539ea8ec3a952b7",
            hex"a62ad71d14c5719385c0686f1871430475bf3a00f0aa3f7b8dd99a9abc2160744faf0070725e00b60ad9a026a15b1a8c"
        );

        (bool ok,) = address(0x0a).staticcall(input);
        assert(ok);
    }

    function checkSymbolicKzgProofInvalidWitnessReturnsCounterexample(
        bytes32 proofPrefix,
        bytes16 proofSuffix
    ) public {
        bytes memory input = abi.encodePacked(
            hex"01e798154708fe7789429634053cbf9f99b619f9f084048927333fce637f549b",
            hex"73eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000000",
            hex"1522a4a7f34e1ea350ae07c29c96c7e79655aa926122e95fe69fcbd932ca49e9",
            hex"8f59a8d2a1a625a17f3fea0fe5eb8c896db3764f3185481bc22f91b4aaffcca25f26936857bc3a7c2539ea8ec3a952b7",
            proofPrefix,
            proofSuffix
        );

        (bool ok,) = address(0x0a).staticcall(input);
        assert(ok);
    }

    function checkSymbolicKzgCommitmentMismatchReturnsCounterexample(
        bytes32 commitmentPrefix,
        bytes16 commitmentSuffix
    ) public {
        bytes memory input = abi.encodePacked(
            hex"01e798154708fe7789429634053cbf9f99b619f9f084048927333fce637f549b",
            hex"73eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000000",
            hex"1522a4a7f34e1ea350ae07c29c96c7e79655aa926122e95fe69fcbd932ca49e9",
            commitmentPrefix,
            commitmentSuffix,
            hex"a62ad71d14c5719385c0686f1871430475bf3a00f0aa3f7b8dd99a9abc2160744faf0070725e00b60ad9a026a15b1a8c"
        );

        (bool ok,) = address(0x0a).staticcall(input);
        assert(ok);
    }

    function checkSymbolicKzgKnownVersionMismatchFails(bytes32 z) public {
        bytes memory input = abi.encodePacked(
            hex"02e798154708fe7789429634053cbf9f99b619f9f084048927333fce637f549b",
            z,
            hex"1522a4a7f34e1ea350ae07c29c96c7e79655aa926122e95fe69fcbd932ca49e9",
            hex"8f59a8d2a1a625a17f3fea0fe5eb8c896db3764f3185481bc22f91b4aaffcca25f26936857bc3a7c2539ea8ec3a952b7",
            hex"a62ad71d14c5719385c0686f1871430475bf3a00f0aa3f7b8dd99a9abc2160744faf0070725e00b60ad9a026a15b1a8c"
        );

        (bool ok, bytes memory out) = address(0x0a).staticcall(input);
        assert(!ok);
        assertEq(out.length, 0);
    }

    function checkTaikoStylePackedBytes1ArrayKzgCallReturnsCounterexample(uint256) public {
        bytes1[48] memory commitment;
        bytes1[48] memory proof;
        bytes memory commitmentBytes =
            hex"8f59a8d2a1a625a17f3fea0fe5eb8c896db3764f3185481bc22f91b4aaffcca25f26936857bc3a7c2539ea8ec3a952b7";
        bytes memory proofBytes =
            hex"a62ad71d14c5719385c0686f1871430475bf3a00f0aa3f7b8dd99a9abc2160744faf0070725e00b60ad9a026a15b1a8c";

        for (uint256 i; i < 48; ++i) {
            commitment[i] = commitmentBytes[i];
            proof[i] = proofBytes[i];
        }

        (bool ok,) = address(0x0a).staticcall(
            abi.encodePacked(
                hex"01e798154708fe7789429634053cbf9f99b619f9f084048927333fce637f549b",
                uint256(0x73eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000000),
                uint256(0x1522a4a7f34e1ea350ae07c29c96c7e79655aa926122e95fe69fcbd932ca49e9),
                commitment,
                proof
            )
        );

        assert(ok);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicKzgInvalidLength.t.sol",
        r#"
contract SymbolicKzgInvalidLength {
    function checkKzgInvalidLengthIsNotDropped(uint8 size) public {
        bytes memory input = abi.encodePacked(
            hex"01e798154708fe7789429634053cbf9f99b619f9f084048927333fce637f549b",
            hex"73eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000000",
            hex"1522a4a7f34e1ea350ae07c29c96c7e79655aa926122e95fe69fcbd932ca49e9",
            hex"8f59a8d2a1a625a17f3fea0fe5eb8c896db3764f3185481bc22f91b4aaffcca25f26936857bc3a7c2539ea8ec3a952b7",
            hex"a62ad71d14c5719385c0686f1871430475bf3a00f0aa3f7b8dd99a9abc2160744faf0070725e00b60ad9a026a15b1a8c"
        );

        bool ok;
        assembly {
            ok := staticcall(gas(), 0x0a, add(input, 0x20), size, 0, 0)
        }

        if (!ok) assert(size == 0);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicKzgResidual.t.sol",
        r#"
contract SymbolicKzgResidual {
    function checkUnmodeledKzgResidual(bytes32 z) public {
        bytes memory input = abi.encodePacked(
            hex"01e798154708fe7789429634053cbf9f99b619f9f084048927333fce637f549b",
            z,
            hex"1522a4a7f34e1ea350ae07c29c96c7e79655aa926122e95fe69fcbd932ca49e9",
            hex"8f59a8d2a1a625a17f3fea0fe5eb8c896db3764f3185481bc22f91b4aaffcca25f26936857bc3a7c2539ea8ec3a952b7",
            hex"a62ad71d14c5719385c0686f1871430475bf3a00f0aa3f7b8dd99a9abc2160744faf0070725e00b60ad9a026a15b1a8c"
        );

        address(0x0a).staticcall(input);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicNestedSha256.t.sol",
        r#"
contract SymbolicNestedSha256 {
    function nested(bytes32 x) internal pure returns (bytes32) {
        return sha256(abi.encode(sha256(abi.encode(x))));
    }

    function checkNestedSha256Injective(bytes32 a, bytes32 b) public pure {
        if (nested(a) == nested(b)) assert(a == b);
    }

    function checkNestedSha256EqualOnEqualInputs(bytes32 a, bytes32 b) public pure {
        assert(nested(a) != nested(b));
    }

    function checkSha256OverKeccakInjective(bytes32 a, bytes32 b) public pure {
        bytes32 left = sha256(abi.encode(keccak256(abi.encode(a))));
        bytes32 right = sha256(abi.encode(keccak256(abi.encode(b))));
        if (left == right) assert(a == b);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicSha256Known.t.sol",
        r#"
contract SymbolicSha256Known {
    function checkSha256KnownPreimage(uint256 x) public pure {
        assert(sha256(abi.encode(x)) != sha256(abi.encode(uint256(42))));
    }

    function checkSha256KnownPreimageDiffers(uint256 x, uint256 y) public pure {
        bytes32 known = sha256(abi.encode(uint256(42)));
        assert(x == 42 || sha256(abi.encode(x)) != known);
        assert(sha256(abi.encode(x)) != sha256(abi.encode(x, y)));
    }

    // Pinning the input runs the precompile, whose output must keep fixing the earlier term even
    // when a constant input already recorded it.
    function checkSha256PinnedKeepsEarlierTerm(uint256 a) public pure {
        sha256(abi.encode(uint256(1)));
        bytes32 first = sha256(abi.encode(a));
        if (a == 1) {
            sha256(abi.encode(a));
            assert(uint256(first) != 0);
        }
    }

    // A hash the code compared with a known output keeps that value.
    function checkSha256KnownKeepsValue(uint256 a) public pure {
        bytes32 h = sha256(abi.encode(a));
        require(h == sha256(abi.encode(uint256(1))));
        assert(uint256(h) != 0);
    }
}
"#,
    );

    cmd.args(["test", "--match-test", "testFuzzConformance", "--fuzz-runs", "16"])
        .assert_success()
        .stdout_eq(str![[r#"
...
[PASS] testFuzzConformance(bytes32,uint8,bytes32,bytes32) (runs: 16, [..])
...
"#]]);

    let stdout = assert_suites(
        assert_symbolic_witness(cmd.forge_fuse().args(symbolic_test("^check"))).failure(),
        &[
            r#"Ran 7 tests for test/SymbolicPrecompiles.t.sol:SymbolicPrecompiles
[PASS] checkBlake2fPrecompile(uint256) ([METRICS])
[PASS] checkBn254Precompiles(uint256) ([METRICS])
[PASS] checkEcrecoverPrecompile(uint256) ([METRICS])
[PASS] checkHashPrecompiles(uint256) ([METRICS])
[PASS] checkIdentityPrecompile(uint256) ([METRICS])
[PASS] checkKzgPointEvaluationPrecompile(uint256) ([METRICS])
[PASS] checkModexpPrecompile(uint256) ([METRICS])
Suite result: ok. 7 passed; 0 failed; 0 skipped; [ELAPSED]
"#,
            r#"Ran 4 tests for test/SymbolicPrecompileInput.t.sol:SymbolicPrecompileInput
[PASS] checkPinnedHashInput(uint256) ([METRICS])
[PASS] checkPinnedHashMatchesEarlierCall(uint256) ([METRICS])
[PASS] checkSymbolicEcrecoverDeterminism(bytes32,uint8,bytes32,bytes32) ([METRICS])
[PASS] checkSymbolicHashDeterminism(bytes) ([METRICS])
Suite result: ok. 4 passed; 0 failed; 0 skipped; [ELAPSED]
"#,
            r#"[PASS] checkInvalidRecoveryId(bytes32,bytes32,bytes32) ([METRICS])
[PASS] checkRecoveryOutput(bytes32,uint8,bytes32,bytes32) ([METRICS])
[PASS] checkZeroScalarRecoversNothing(bytes32,bytes32,bytes32) ([METRICS])
"#,
            r#"Ran 1 test for test/SymbolicIdentityPrecompileInput.t.sol:SymbolicIdentityPrecompileInput
[PASS] checkSymbolicIdentity(bytes) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
"#,
            r#"Ran 7 tests for test/SymbolicAdvancedPrecompileInput.t.sol:SymbolicAdvancedPrecompileInput
[PASS] checkBlake2fOutOfGas(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkBlake2fZeroRoundsCollide(bytes32,bytes32) ([METRICS])
[PASS] checkModexpHugeExponentLength() ([METRICS])
[PASS] checkModexpOutOfGas(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkModexpOutputsMayCollide(uint256) ([METRICS])
[PASS] checkSymbolicBlake2f(bytes1) ([METRICS])
[PASS] checkSymbolicModexp(bytes1) ([METRICS])
Suite result: FAILED. 5 passed; 2 failed; 0 skipped; [ELAPSED]
"#,
            r#"[PASS] checkSymbolicModexpLengthLimit(uint256) ([METRICS])
"#,
            r#"Ran 2 tests for test/SymbolicPrecompileInputSize.t.sol:SymbolicPrecompileInputSize
[PASS] checkSymbolicIdentityInputSize(uint256) ([METRICS])
[PASS] checkSymbolicShaInputSize(uint256) ([METRICS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]
"#,
            r#"Ran 7 tests for test/SymbolicKzgPrecompileInput.t.sol:SymbolicKzgPrecompileInput
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSymbolicKzgCommitmentMismatchReturnsCounterexample(bytes32,bytes16) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSymbolicKzgInvalidWitnessReturnsCounterexample(bytes32) ([METRICS])
[PASS] checkSymbolicKzgKnownVersionMismatchFails(bytes32) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSymbolicKzgProofInvalidWitnessReturnsCounterexample(bytes32,bytes16) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSymbolicKzgSuccessWitnessReturnsCounterexample(bytes32,bytes32,bytes32,bytes32,bytes16,bytes32,bytes16) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSymbolicKzgVersionedHashMismatchReturnsCounterexample(bytes31) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkTaikoStylePackedBytes1ArrayKzgCallReturnsCounterexample(uint256) ([METRICS])
Suite result: FAILED. 1 passed; 6 failed; 0 skipped; [ELAPSED]
"#,
            r#"Ran 1 test for test/SymbolicKzgInvalidLength.t.sol:SymbolicKzgInvalidLength
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkKzgInvalidLengthIsNotDropped(uint8) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
"#,
            r#"Ran 3 tests for test/SymbolicNestedSha256.t.sol:SymbolicNestedSha256
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkNestedSha256EqualOnEqualInputs(bytes32,bytes32) ([METRICS])
[PASS] checkNestedSha256Injective(bytes32,bytes32) ([METRICS])
[PASS] checkSha256OverKeccakInjective(bytes32,bytes32) ([METRICS])
"#,
            r#"Ran 4 tests for test/SymbolicSha256Known.t.sol:SymbolicSha256Known
[PASS] checkSha256KnownKeepsValue(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSha256KnownPreimage(uint256) ([METRICS])
[PASS] checkSha256KnownPreimageDiffers(uint256,uint256) ([METRICS])
[PASS] checkSha256PinnedKeepsEarlierTerm(uint256) ([METRICS])
"#,
        ],
    )
    .get_output()
    .stdout_lossy();
    let residual = stdout
        .lines()
        .find(|line| line.starts_with("[FAIL: ") && line.contains("checkUnmodeledKzgResidual"))
        .unwrap_or_else(|| panic!("{stdout}"));
    assert!(
        residual.contains("symbolic KZG point-evaluation precompile residual not modeled"),
        "{stdout}"
    );
}

// Whether a symbolic signature or curve point is valid is opaque, so both cases are explored. The
// calls fail for coordinates outside the field, and their outputs may collide.
#[forgetest_init]
fn symbolic_curve_precompiles_explore_validity(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCurvePrecompiles.t.sol",
        r#"
import "forge-std/Test.sol";

contract PasskeyWallet {
    uint256 public nonce;

    function execute(uint256 value, uint256 usedNonce, bytes32 r, bytes32 s) external {
        bytes32 digest = sha256(abi.encode(value, usedNonce, address(this)));
        (, bytes memory out) =
            address(0x100).staticcall(abi.encode(digest, r, s, uint256(0x1234), uint256(0x5678)));
        require(out.length == 32 && abi.decode(out, (uint256)) == 1, "signature");
        require(usedNonce == nonce++, "nonce");
    }
}

contract SymbolicCurvePrecompiles is Test {
    uint256 constant FIELD = 0x30644e72e131a029b85045b68181585d97816a916871ca8d3c208c16d87cfd47;

    PasskeyWallet wallet;

    function setUp() public {
        wallet = new PasskeyWallet();
    }

    function checkPasskeyReplay(uint256 value, uint256 nonce, bytes32 r, bytes32 s) public {
        wallet.execute(value, nonce, r, s);
        (bool ok,) = address(wallet).call(abi.encodeCall(wallet.execute, (value, nonce, r, s)));
        assert(!ok);
    }

    function checkP256Output(bytes32[5] memory input) public view {
        (bool ok, bytes memory out) = address(0x100).staticcall(abi.encode(input));
        assert(ok && (out.length == 0 || (out.length == 32 && uint256(bytes32(out)) == 1)));
    }

    function checkP256ShortInput(bytes32[4] memory input) public view {
        (bool ok, bytes memory out) = address(0x100).staticcall(abi.encode(input));
        assert(ok && out.length == 0);
    }

    function checkP256NeverInvalid(bytes32[5] memory input) public view {
        (, bytes memory out) = address(0x100).staticcall(abi.encode(input));
        assert(out.length == 32);
    }

    // No model names a signature that is valid.
    function checkP256NeverValid(bytes32[5] memory input) public view {
        (, bytes memory out) = address(0x100).staticcall(abi.encode(input));
        assert(out.length == 0);
    }

    function checkBn254Output(uint256[12] memory input) public view {
        for (uint160 i = 6; i <= 8; i++) {
            (bool ok, bytes memory out) = address(i).staticcall(abi.encode(input));
            assert(out.length == (!ok ? 0 : i == 8 ? 32 : 64));
            assert(!ok || i != 8 || uint256(bytes32(out)) <= 1);

            (bool okAgain, bytes memory outAgain) = address(i).staticcall(abi.encode(input));
            assert(ok == okAgain && keccak256(out) == keccak256(outAgain));
        }
    }

    function checkBn254OutsideField(uint256 x, uint256 y) public view {
        vm.assume(x >= FIELD || y >= FIELD);
        for (uint160 i = 6; i <= 8; i++) {
            (bool ok,) = address(i).staticcall(abi.encode(x, y, 0, 0, 0, 0));
            assert(!ok);
        }
    }

    function checkBn254PairingLength(uint256[5] memory input) public view {
        (bool ok,) = address(8).staticcall(abi.encode(input));
        assert(!ok);
    }

    // A scalar may be larger than the field, and short input is padded with zeros.
    function checkBn254LargeScalar(uint256 scalar) public view {
        vm.assume(scalar >= FIELD);
        (bool ok,) = address(7).staticcall(abi.encode(0, 0, scalar));
        assert(!ok);
    }

    function checkBn254ShortInput(uint256 x) public view {
        (bool ok,) = address(6).staticcall(abi.encode(x));
        assert(!ok);
    }

    function checkBn254OutputsDiffer(uint256 a, uint256 b) public view {
        vm.assume(a != b);
        (, bytes memory left) = address(7).staticcall(abi.encode(0, 0, a));
        (, bytes memory right) = address(7).staticcall(abi.encode(0, 0, b));
        assert(keccak256(left) != keccak256(right));
    }

    function checkBn254PairingNeverOne(uint256 x) public view {
        (bool ok, bytes memory out) = address(8).staticcall(abi.encode(x, 0, 0, 0, 0, 0));
        assert(!ok || uint256(bytes32(out)) == 0);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--evm-version",
        "osaka",
        "--match-contract",
        "SymbolicCurvePrecompiles",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 12 tests for test/SymbolicCurvePrecompiles.t.sol:SymbolicCurvePrecompiles
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkBn254LargeScalar(uint256) ([METRICS])
[PASS] checkBn254Output(uint256[12]) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkBn254OutputsDiffer(uint256,uint256) ([METRICS])
[PASS] checkBn254OutsideField(uint256,uint256) ([METRICS])
[PASS] checkBn254PairingLength(uint256[5]) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkBn254PairingNeverOne(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkBn254ShortInput(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkP256NeverInvalid(bytes32[5]) ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay] checkP256NeverValid(bytes32[5]) ([METRICS])
[PASS] checkP256Output(bytes32[5]) ([METRICS])
[PASS] checkP256ShortInput(bytes32[4]) ([METRICS])
[PASS] checkPasskeyReplay(uint256,uint256,bytes32,bytes32) ([METRICS])
Suite result: FAILED. 6 passed; 6 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Precompiles follow the active spec: the KZG address is an empty account before Cancun, and from
// Osaka the BLS12-381 and P256 precompiles are active, while account code and code hashes stay
// observable at precompile addresses. A constructor can set the active spec with
// `vm.setEvmVersion`, also for a test function with inline configuration.
#[forgetest_init]
fn symbolic_precompiles_follow_active_spec(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicPreCancunKzg.t.sol",
        r#"
contract SymbolicPreCancunKzg {
    function checkAddress0aIsEmptyAccountBeforeCancun(uint256) public {
        bytes memory input = new bytes(191);
        (bool ok, bytes memory out) = address(0x0a).staticcall(input);

        assert(ok);
        assert(out.length == 0);

        uint256 codeSize;
        bytes32 codeHash;
        assembly {
            codeSize := extcodesize(0x0a)
            codeHash := extcodehash(0x0a)
        }

        assert(codeSize == 0);
        assert(codeHash == bytes32(0));
    }
}
"#,
    );
    prj.add_test(
        "PrecompileAccounts.t.sol",
        r#"
import "forge-std/Test.sol";

contract PrecompileAccounts is Test {
    function setUp() public {
        vm.deal(address(2), 1);
        vm.setNonce(address(3), 1);
        vm.etch(address(0x1234), hex"602a60005260206000f3");
        vm.cloneAccount(address(0x1234), address(0x0b));
        vm.cloneAccount(address(0x1234), address(0x100));
    }

    function checkPrecompileAccounts() public {
        assertPrecompileAccounts();
    }

    function testPrecompileAccounts() public {
        assertPrecompileAccounts();
    }

    function checkSymbolicCodehashAfterCodeQuery(address who) public {
        vm.assume(who == address(1));
        assert(address(1).code.length == 0);
        assert(who.codehash == bytes32(0));
    }

    function assertPrecompileAccounts() internal {
        for (uint160 i = 1; i <= 10; ++i) {
            address target = address(i);
            assert(target.code.length == 0);
            assert(target.codehash == (i == 2 || i == 3 ? keccak256("") : bytes32(0)));
        }

        (bool ok, bytes memory out) = address(4).staticcall(hex"010203");
        assert(ok);
        assert(keccak256(out) == keccak256(hex"010203"));
        assert(address(4).codehash == bytes32(0));

        vm.deal(address(4), 1);
        assert(address(4).codehash == keccak256(""));
        vm.setNonce(address(5), 1);
        assert(address(5).codehash == keccak256(""));

        // Account code remains observable even when calls dispatch to a precompile.
        address[2] memory targets = [address(0x0b), address(0x100)];
        for (uint256 i; i < targets.length; ++i) {
            address target = targets[i];
            assert(target.code.length == 10);
            assert(target.codehash == keccak256(hex"602a60005260206000f3"));
            assert(keccak256(target.code) == keccak256(hex"602a60005260206000f3"));
        }

        (bool blsOk, bytes memory blsOut) = address(0x0b).staticcall("");
        assert(!blsOk);
        assert(blsOut.length == 0);
        (bool p256Ok, bytes memory p256Out) = address(0x100).staticcall("");
        assert(p256Ok);
        assert(p256Out.length == 0);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicOsakaPrecompiles.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicOsakaPrecompiles {
    function checkBlsAndP256Precompiles(uint256) public {
        // BLS12-381 G1ADD rejects empty input instead of acting as an empty account.
        (bool blsOk, bytes memory blsOut) = address(0x0b).staticcall("");
        assert(!blsOk);
        assert(blsOut.length == 0);

        // P256VERIFY returns no output for an invalid signature.
        (bool p256Ok, bytes memory p256Out) = address(0x100).staticcall(new bytes(160));
        assert(p256Ok);
        assert(p256Out.length == 0);
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkSymbolicTargetIncludesBlsPrecompiles(address target) public virtual {
        // Every address in this range is a precompile or an empty account.
        if (uint160(target) <= 0x0a || uint160(target) > 0x100) return;
        (bool ok,) = target.call("");
        assert(ok);
    }
}

contract ConstructorSetsOsaka is SymbolicOsakaPrecompiles, Test {
    constructor() {
        vm.setEvmVersion("osaka");
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkSymbolicTargetIncludesBlsPrecompiles(address target) public override {
        super.checkSymbolicTargetIncludesBlsPrecompiles(target);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.forge_fuse().args([
        "test",
        "--symbolic",
        "--evm-version",
        "shanghai",
        "--match-contract",
        "SymbolicPreCancunKzg",
    ]))
    .success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicPreCancunKzg.t.sol:SymbolicPreCancunKzg
[PASS] checkAddress0aIsEmptyAccountBeforeCancun(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);

    assert_symbolic_witness(cmd.forge_fuse().args([
        "test",
        "--symbolic",
        "--evm-version",
        "shanghai",
        "--match-contract",
        "ConstructorSetsOsaka",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 2 tests for test/SymbolicOsakaPrecompiles.t.sol:ConstructorSetsOsaka
[PASS] checkBlsAndP256Precompiles(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSymbolicTargetIncludesBlsPrecompiles(address) ([METRICS])
...
"#]]);

    cmd.forge_fuse()
        .args([
            "test",
            "--json",
            "--evm-version",
            "osaka",
            "--match-test",
            "testPrecompileAccounts",
        ])
        .assert_json_stdout(str![[r#"
{
  "test/PrecompileAccounts.t.sol:PrecompileAccounts": {
    "test_results": {
      "testPrecompileAccounts()": {
        "status": "Success",
        "...": "{...}"
      }
    },
    "...": "{...}"
  }
}
"#]]);

    cmd.forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--json",
            "--evm-version",
            "osaka",
            "--match-test",
            "checkPrecompileAccounts|checkSymbolicCodehashAfterCodeQuery",
        ])
        .assert_json_stdout(str![[r#"
{
  "test/PrecompileAccounts.t.sol:PrecompileAccounts": {
    "test_results": {
      "checkPrecompileAccounts()": {
        "status": "Success",
        "symbolic": {
          "status": "pass",
          "...": "{...}"
        },
        "...": "{...}"
      },
      "checkSymbolicCodehashAfterCodeQuery(address)": {
        "status": "Success",
        "symbolic": {
          "status": "pass",
          "...": "{...}"
        },
        "...": "{...}"
      }
    },
    "...": "{...}"
  }
}
"#]]);

    assert_symbolic_witness(cmd.forge_fuse().args([
        "test",
        "--symbolic",
        "--evm-version",
        "osaka",
        "--match-contract",
        "SymbolicOsakaPrecompiles",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 2 tests for test/SymbolicOsakaPrecompiles.t.sol:SymbolicOsakaPrecompiles
[PASS] checkBlsAndP256Precompiles(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSymbolicTargetIncludesBlsPrecompiles(address) ([METRICS])
...
"#]]);
}

// Precompiles follow the configured network, hardfork, and chain, for calls and for cheatcodes. A
// call that may run a precompile the engine does not model leaves the test incomplete, instead of
// acting as a call to an empty account.
#[forgetest_init]
fn symbolic_precompiles_follow_network(prj: _, cmd: _) {
    prj.add_test(
        "NetworkPrecompiles.t.sol",
        r#"
import "forge-std/Test.sol";

abstract contract Precompiles is Test {
    // Returns whether `0x100` verifies a valid P256 signature.
    function verifiesP256() internal view returns (bool) {
        (, bytes memory out) = address(0x100).staticcall(
            hex"4cee90eb86eaa050036147a12d49004b6b9c72bd725d39d4785011fe190f0b4d"
            hex"a73bd4903f0ce3b639bbbf6e8e80d16931ff4bcf5993d58468e8fb19086e8cac"
            hex"36dbcd03009df8c59286b162af3bd7fcc0450c9aa81be5d10d312af6c66b1d60"
            hex"4aebd3099c618202fcfe16ae7770b0c49ab5eadf74b754204a3bb6060e44eff3"
            hex"7618b065f9832de4ca6ca971a7a1adc826d0f7c00181a5fb2ddf79ae00b4e10e"
        );
        return out.length == 32;
    }

    // Returns whether `vm.etch` accepts `target`, which it does not for a precompile.
    function etches(address target) internal returns (bool ok) {
        (ok,) = address(vm).call(abi.encodeWithSignature("etch(address,bytes)", target, hex"00"));
    }
}

/// forge-config: default.networks.network = "optimism"
contract OptimismPrecompiles is Precompiles {
    /// forge-config: default.hardfork = "optimism:Ecotone"
    function checkEcotone() public {
        assert(!verifiesP256());
        assert(etches(address(0x100)));
    }

    /// forge-config: default.hardfork = "optimism:Fjord"
    function checkFjordHasNoP256() public view {
        assert(!verifiesP256());
    }

    /// forge-config: default.hardfork = "optimism:Granite"
    function checkGranite() public {
        assert(verifiesP256());
        assert(!etches(address(0x100)));
        // Granite limits the input of the BN254 pairing to 112,687 bytes.
        (bool ok,) = address(8).staticcall(new bytes(588 * 192));
        assert(!ok);
    }
}

/// forge-config: default.evm_version = "prague"
contract BscPrecompiles is Precompiles {
    function setUp() public {
        vm.chainId(56);
        vm.warp(1_780_000_000);
    }

    function checkBsc() public {
        assert(verifiesP256());
        assert(!etches(address(0x100)));
    }

    function restoreAndVerify(uint256 snapshot) external returns (bool) {
        vm.revertToState(snapshot);
        vm.warp(1_780_000_000);
        return verifiesP256();
    }

    // The isolated call keeps the precompiles of the time at which it starts.
    function checkRestoredTime() public {
        uint256 snapshot = vm.snapshotState();
        vm.warp(1);
        assert(this.restoreAndVerify(snapshot));
    }
}

/// forge-config: default.evm_version = "prague"
contract EthereumPrecompiles is Precompiles {
    function checkAnyTime(uint64 time) public {
        vm.warp(time);
        assert(!verifiesP256());
    }

    // The chain may become BSC, which has `P256VERIFY` before Osaka.
    function checkAnyChain(uint64 chainId) public {
        vm.chainId(chainId);
        vm.warp(1_780_000_000);
        assert(!verifiesP256());
    }

    // BSC has no precompile above `0x100`.
    function checkAnyChainWithOtherTarget(uint64 chainId, address target) public {
        vm.assume(target.code.length == 0 && uint160(target) > 0x100 && target != CONSOLE);
        vm.chainId(chainId);
        vm.etch(target, hex"00");
        (bool ok,) = target.call("");
        assert(ok);
    }
}

/// forge-config: default.networks.network = "tempo"
/// forge-config: default.hardfork = "tempo:T1"
contract TempoT1Precompiles is Precompiles {
    function checkT1(bytes32 base) public {
        assert(!verifiesP256());
        assert(etches(address(0x100)));
        // Osaka's limit on the lengths does not apply yet either.
        (bool ok,) = address(5).staticcall(abi.encode(1025, 1, 1, base, new bytes(1025)));
        assert(ok);
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkWrittenTargetMayBeToken(address target) public {
        vm.assume(target.code.length == 0 && uint160(target) > 0x1000 && target != CONSOLE);
        vm.deal(target, 1);
        (bool ok,) = target.call("");
        assert(ok);
    }
}

/// forge-config: default.networks.network = "tempo"
contract TempoPrecompiles is Precompiles {
    // Calls to a token run native code, so etched code would never run.
    function checkEtchToken() public {
        vm.etch(0x20C0000000000000000000000000000000000000, hex"00");
    }

    // Every concrete suffix names a token, so the etch can never succeed and may not pass.
    function checkEtchSuffix(uint16 i) public {
        address t = address((uint160(0x20c0) << 144) | 0x12340000 | i);
        assert(etches(t));
    }

    // Every address with this prefix is a precompile, which fails without a token.
    function checkToken() public {
        address token = 0x20c0000000000000000000000000000012345678;
        assert(token.code.length == 0);
        (bool ok,) = token.call("");
        assert(ok);
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkTargetMayBeToken(address target) public {
        vm.assume(target.code.length == 0 && uint160(target) > 0x1000 && target != CONSOLE);
        (bool ok,) = target.call("");
        assert(ok);
    }
}
"#,
    );
    prj.add_test(
        "CeloPrecompiles.t.sol",
        r#"
import {Precompiles} from "./NetworkPrecompiles.t.sol";

contract CeloPrecompiles is Precompiles {
    address constant TRANSFER = address(0xfd);

    function checkAccount() public {
        assert(TRANSFER.code.length == 0);
        assert(TRANSFER.codehash == 0);
        assert(!etches(TRANSFER));
    }

    function checkCall() public {
        (bool ok,) = TRANSFER.call{value: 1}("");
        assert(ok);
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkSymbolicTarget(address target) public {
        vm.assume(target == TRANSFER || target == address(4));
        (bool ok,) = target.call("");
        assert(ok);
    }
}
"#,
    );

    assert_suites(
        assert_symbolic_witness(
            cmd.args(symbolic_test("^check")).args(["--no-match-contract", "Celo"]),
        )
        .failure(),
        &[
            r#"Ran 3 tests for test/NetworkPrecompiles.t.sol:OptimismPrecompiles
[PASS] checkEcotone() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkFjordHasNoP256() ([METRICS])
[PASS] checkGranite() ([METRICS])
"#,
            r#"Ran 2 tests for test/NetworkPrecompiles.t.sol:BscPrecompiles
[PASS] checkBsc() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: network precompile not modeled] checkRestoredTime() ([METRICS])
"#,
            r#"Ran 3 tests for test/NetworkPrecompiles.t.sol:EthereumPrecompiles
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: network precompile not modeled] checkAnyChain(uint64) ([METRICS])
[PASS] checkAnyChainWithOtherTarget(uint64,address) ([METRICS])
[PASS] checkAnyTime(uint64) ([METRICS])
"#,
            r#"Ran 2 tests for test/NetworkPrecompiles.t.sol:TempoT1Precompiles
[PASS] checkT1(bytes32) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: network precompile not modeled] checkWrittenTargetMayBeToken(address) ([METRICS])
"#,
            r#"Ran 4 tests for test/NetworkPrecompiles.t.sol:TempoPrecompiles
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic cheatcode address with too many alias candidates] checkEtchSuffix(uint16) ([METRICS])
[FAIL: vm.etch: cannot etch precompile 0x20C0000000000000000000000000000000000000: calls to it run native code and ignore etched code; use `vm.mockCall` or `vm.mockCallRevert` to change results; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkEtchToken() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: network precompile not modeled] checkTargetMayBeToken(address) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: network precompile not modeled] checkToken() ([METRICS])
"#,
        ],
    );

    assert_symbolic_witness(cmd.forge_fuse().args(symbolic_test("^check")).args([
        "--celo",
        "--match-contract",
        "Celo",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 3 tests for test/CeloPrecompiles.t.sol:CeloPrecompiles
[PASS] checkAccount() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: network precompile not modeled] checkCall() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: network precompile not modeled] checkSymbolicTarget(address) ([METRICS])
...
"#]]);
}

// A handler call can run a network's precompile as well. Celo's transfer precompile rejects every
// caller but the token.
#[forgetest_init]
fn symbolic_invariant_reports_network_precompile(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 1;
    });
    prj.add_test(
        "CeloInvariant.t.sol",
        r#"
import "forge-std/Test.sol";

interface ITransfer {
    function transfer(address from, address to, uint256 value) external;
}

contract Buggy {
    bool public broken;

    function breakIt(uint256 x) external {
        if (x == 7) broken = true;
    }
}

contract CeloInvariant is Test {
    Buggy buggy = new Buggy();

    function setUp() public {
        string[] memory artifacts = new string[](1);
        artifacts[0] = "ITransfer";
        targetInterface(FuzzInterface(address(0xfd), artifacts));
        targetContract(address(buggy));
        targetSender(address(1234));
    }

    /// forge-config: default.invariant.fail_on_revert = true
    function invariant_transferSucceeds() public {}

    // The calls to the precompile do not hide the counterexample of another target.
    function invariant_notBroken() public view {
        assertFalse(buggy.broken());
    }
}
"#,
    );

    let output = cmd
        .args(symbolic_test_json("^invariant_"))
        .arg("--celo")
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "invariant_transferSucceeds()");
    assert_eq!(
        result["symbolic"]["incomplete"]["reason"],
        "unsupported symbolic execution feature: network precompile not modeled",
        "{result}"
    );
    let result = json_test_result(&output, "invariant_notBroken()");
    assert_eq!(result["symbolic"]["status"], "fail_counterexample", "{result}");
    assert_eq!(result["symbolic"]["replay"]["status"], "confirmed", "{result}");
}

// The BLS12-381 precompiles fail for an input of any other length than they expect, whatever it
// holds, so they do not stand in the way of a call with a selector and one word to any address.
#[forgetest_init]
fn symbolic_bls_precompiles_reject_other_lengths(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicBlsLength.t.sol",
        r#"
interface IReceiver {
    function onReceived(uint256 amount) external;
}

contract SymbolicBlsLength {
    uint256 kept = 1;

    function checkOtherLength(uint256 x) public {
        for (uint160 i = 0x0b; i <= 0x11; ++i) {
            (bool ok, bytes memory out) = address(i).call(abi.encodeCall(IReceiver.onReceived, (x)));
            assert(!ok && out.length == 0);
        }
    }

    function checkNoMultiple(uint256 x) public view {
        (bool ok,) = address(0x0c).staticcall(abi.encode(x, x, x, x, x, x));
        assert(!ok);
    }

    // The call of a smart account, whose target may be any address, except for the CREATE2 factory,
    // which would run the end of the word as init code.
    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkAnyTarget(address target, uint256 x) public {
        if (target == 0x4e59b44847b379578588920cA78FbF26c0B4956C) return;
        target.call(abi.encodeCall(IReceiver.onReceived, (x)));
        assert(kept == 1);
    }

    // Must stay incomplete: whether these calls succeed depends on the words.
    function checkMultiple(uint256 x) public view {
        (bool ok,) = address(0x0c).staticcall(abi.encode(x, x, x, x, x, x, x, x, x, x));
        assert(!ok);
    }

    function checkFieldElement(uint256 x) public view {
        (bool ok,) = address(0x10).staticcall(abi.encode(x, x));
        assert(!ok);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_test("^check"))).failure().stdout_eq(str![[r#"
...
Ran 5 tests for test/SymbolicBlsLength.t.sol:SymbolicBlsLength
[PASS] checkAnyTarget(address,uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic precompile input] checkFieldElement(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic precompile input] checkMultiple(uint256) ([METRICS])
[PASS] checkNoMultiple(uint256) ([METRICS])
[PASS] checkOtherLength(uint256) ([METRICS])
Suite result: FAILED. 3 passed; 2 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Base runs Ethereum's precompiles as well, and one for each token address, which it does not list.
#[cfg(feature = "base")]
#[forgetest_init]
fn symbolic_precompiles_follow_base(prj: _, cmd: _) {
    prj.add_test(
        "BasePrecompiles.t.sol",
        r#"
import "forge-std/Test.sol";

contract BasePrecompiles is Test {
    function checkHash() public pure {
        assert(sha256("abc") == 0xba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad);
    }

    // A token's precompile fails before the factory creates the token.
    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkToken(address token) public {
        vm.assume(uint160(token) >> 72 == 0xb200000000000000000000);
        (bool ok,) = token.call("");
        assert(ok);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_test("^check")).args([
        "--network",
        "base",
        "--hardfork",
        "base:Beryl",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 2 tests for test/BasePrecompiles.t.sol:BasePrecompiles
[PASS] checkHash() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: network precompile not modeled] checkToken(address) ([METRICS])
...
"#]]);
}
