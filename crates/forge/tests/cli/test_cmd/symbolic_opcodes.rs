use super::symbolic_helpers::{
    assert_symbolic, assert_symbolic_witness, json_test_result, symbolic_contract, symbolic_test,
};
use foundry_test_utils::{forgetest_init, snapbox::cmd::OutputAssert, str, util::OutputExt};

/// Asserts that the output contains each suite block, in any order of the suites.
fn assert_suites(mut output: OutputAssert, suites: &[&str]) -> OutputAssert {
    for suite in suites {
        output = output.stdout_eq(format!("...\n{suite}...\n"));
    }
    output
}

// BYTE, SIGNEXTEND, the shifts and EXP accept symbolic operands, and GAS may feed a CALL's gas
// operand.
#[forgetest_init]
fn symbolic_opcodes_accept_symbolic_operands(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicByteSignextend.t.sol",
        r#"
contract SymbolicByteSignextend {
    function checkSymbolicByteIndex(uint8 idx) public pure {
        bytes32 word = hex"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
        uint256 got;
        assembly {
            got := byte(idx, word)
        }
        if (idx < 32) {
            assert(got == idx);
        } else {
            assert(got == 0);
        }
    }

    function checkSymbolicSignextendIndex(uint8 idx) public pure {
        uint256 value = 0x80;
        uint256 got;
        assembly {
            got := signextend(idx, value)
        }
        if (idx == 0) {
            assert(got == type(uint256).max - 0x7f);
        } else {
            assert(got == 0x80);
        }
    }
}
"#,
    );
    prj.add_test(
        "SymbolicShift.t.sol",
        r#"
contract SymbolicShift {
    function checkSymbolicShiftAmount(uint16 shift) public pure {
        uint256 left;
        uint256 right;
        uint256 signed;
        assembly {
            left := shl(shift, 1)
            right := shr(shift, shl(255, 1))
            signed := sar(shift, not(0))
        }

        if (shift == 5) {
            assert(left == 32);
        }
        if (shift >= 256) {
            assert(left == 0);
            assert(right == 0);
            assert(signed == type(uint256).max);
        }
        if (shift == 255) {
            assert(right == 1);
            assert(signed == type(uint256).max);
        }
    }
}
"#,
    );
    prj.add_test(
        "SymbolicExp.t.sol",
        r#"
contract SymbolicExp {
    function checkSymbolicExpBase(uint8 x) public pure {
        uint256 y = uint256(x) ** 16;
        if (x == 2) {
            assert(y == 65536);
        }
    }

    // A base the path pins resolves like a literal, so a constant exponent above 32 and a wide
    // symbolic exponent stay supported.
    function checkSymbolicExpBasePinnedConstantExponent(uint256 b) public pure {
        require(b == 3);
        uint256 r;
        assembly {
            r := exp(b, 33)
        }
        assert(r == 5559060566555523);
    }

    function checkSymbolicExpBasePinnedSymbolicExponent(uint256 b, uint8 raw) public pure {
        require(b == 2);
        uint256 e = uint256(raw) & 63;
        uint256 r;
        assembly {
            r := exp(b, e)
        }
        if (e == 40) {
            assert(r == 1099511627776);
        }
    }
}
"#,
    );
    prj.add_test(
        "SymbolicExpExponent.t.sol",
        r#"
contract SymbolicExpExponent {
    function checkSymbolicExpExponent(uint8 raw) public pure {
        uint256 exponent = uint256(raw) & 7;
        uint256 y = uint256(3) ** exponent;
        if (exponent == 5) {
            assert(y == 243);
        }
    }

    function checkRequireLeBoundsExponent(uint256 exponent) public pure {
        require(exponent <= 6);
        assert(uint256(3) ** exponent <= 729);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicExpWideExponent.t.sol",
        r#"
contract SymbolicExpWideExponent {
    function checkSymbolicExpWideExponent(uint8 raw) public pure {
        uint256 exponent = uint256(raw) & 63;
        uint256 y = uint256(2) ** exponent;
        if (exponent == 40) {
            assert(y == 1099511627776);
        }
    }
}
"#,
    );
    // A packed field extracted with shifts, as solar emits it, bounds the exponent through the
    // shift width even though the shifted operand has no bound of its own.
    prj.add_test(
        "SymbolicExpShiftedExponent.t.sol",
        r#"
contract SymbolicExpShiftedExponent {
    function checkShiftedFieldExponent(uint256 word) public pure {
        uint256 exponent;
        assembly {
            exponent := shr(16, shr(232, shl(48, word)))
        }
        uint256 y;
        unchecked {
            y = 10 ** exponent;
        }
        if (exponent == 2) {
            assert(y == 100);
        }
    }
}
"#,
    );
    // A power-of-two base turns EXP into a shift, so an unbounded exponent still runs, as in the
    // `exp(0x100, offset)` that legacy codegen emits for storage `bytes` writes.
    prj.add_test(
        "SymbolicExpPowerOfTwo.t.sol",
        r#"
contract SymbolicExpPowerOfTwo {
    bytes stored;

    function checkPow256(uint256 x) public pure {
        uint256 r;
        unchecked {
            r = 256 ** x;
        }
        if (x < 32) {
            assert(r == 1 << (8 * x));
        } else {
            assert(r == 0);
        }
    }

    function checkPow8(uint256 x) public pure {
        uint256 r;
        unchecked {
            r = 8 ** x;
        }
        if (x < 86) {
            assert(r == 1 << (3 * x));
        } else {
            assert(r == 0);
        }
    }

    function checkPow16Witness(uint256 x) public pure {
        uint256 r;
        unchecked {
            r = 16 ** x;
        }
        assert(r != 1 << 252);
    }

    function checkBytesPush(bytes memory data) public {
        stored = data;
        stored.push(0x01);
        assert(stored.length == data.length + 1);
        assert(stored[data.length] == 0x01);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicGasCallOperand.t.sol",
        r#"
contract SymbolicGasCallOperandTarget {
    function ping(uint256 value) external pure returns (uint256) {
        return value + 1;
    }
}

contract SymbolicGasCallOperand {
    SymbolicGasCallOperandTarget target;

    function setUp() public {
        target = new SymbolicGasCallOperandTarget();
    }

    function checkGasOnlyFeedsCall(uint128 raw) public view {
        uint256 value = uint256(raw);
        bytes4 selector = SymbolicGasCallOperandTarget.ping.selector;
        address targetAddress = address(target);
        bool ok;
        uint256 out;
        assembly {
            let ptr := mload(0x40)
            mstore(ptr, selector)
            mstore(add(ptr, 4), value)
            ok := staticcall(gas(), targetAddress, ptr, 36, ptr, 32)
            out := mload(ptr)
        }

        assert(ok);
        assert(out == value + 1);
    }
}
"#,
    );

    let stdout = assert_suites(
        assert_symbolic_witness(cmd.args(symbolic_test("^check"))).failure(),
        &[
            r#"Ran 2 tests for test/SymbolicByteSignextend.t.sol:SymbolicByteSignextend
[PASS] checkSymbolicByteIndex(uint8) ([METRICS])
[PASS] checkSymbolicSignextendIndex(uint8) ([METRICS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]
"#,
            r#"Ran 1 test for test/SymbolicShift.t.sol:SymbolicShift
[PASS] checkSymbolicShiftAmount(uint16) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
"#,
            r#"Ran 3 tests for test/SymbolicExp.t.sol:SymbolicExp
[PASS] checkSymbolicExpBase(uint8) ([METRICS])
[PASS] checkSymbolicExpBasePinnedConstantExponent(uint256) ([METRICS])
[PASS] checkSymbolicExpBasePinnedSymbolicExponent(uint256,uint8) ([METRICS])
Suite result: ok. 3 passed; 0 failed; 0 skipped; [ELAPSED]
"#,
            r#"Ran 2 tests for test/SymbolicExpExponent.t.sol:SymbolicExpExponent
[PASS] checkRequireLeBoundsExponent(uint256) ([METRICS])
[PASS] checkSymbolicExpExponent(uint8) ([METRICS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]
"#,
            r#"Ran 1 test for test/SymbolicExpWideExponent.t.sol:SymbolicExpWideExponent
[PASS] checkSymbolicExpWideExponent(uint8) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
"#,
            r#"Ran 1 test for test/SymbolicExpShiftedExponent.t.sol:SymbolicExpShiftedExponent
[PASS] checkShiftedFieldExponent(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
"#,
            r#"Ran 4 tests for test/SymbolicExpPowerOfTwo.t.sol:SymbolicExpPowerOfTwo
[PASS] checkBytesPush(bytes) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkPow16Witness(uint256) ([METRICS])
[PASS] checkPow256(uint256) ([METRICS])
[PASS] checkPow8(uint256) ([METRICS])
Suite result: FAILED. 3 passed; 1 failed; 0 skipped; [ELAPSED]
"#,
            r#"Ran 1 test for test/SymbolicGasCallOperand.t.sol:SymbolicGasCallOperand
[PASS] checkGasOnlyFeedsCall(uint128) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
"#,
        ],
    )
    .get_output()
    .stdout_lossy();

    for unsupported in [
        "symbolic BYTE index",
        "symbolic SIGNEXTEND index",
        "symbolic shift amount",
        "symbolic EXP base",
        "symbolic EXP exponent",
        "GAS/gasleft() not modeled",
    ] {
        assert!(!stdout.contains(unsupported), "{stdout}");
    }
}

// Solc divides by `256 ** (i % 32)` to read an element of a packed array, which z3 only decides as
// a shift.
#[forgetest_init]
fn symbolic_divides_by_symbolic_power_of_two(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicPackedArrays.t.sol",
        r#"
contract SymbolicPackedArrays {
    uint8[] tiers;
    uint64[] times;
    uint128[] sizes;

    function setUp() public {
        for (uint256 k; k < 40; ++k) {
            tiers.push();
        }
    }

    function checkUint8(uint256 i, uint8 value) public {
        require(i < 40);
        tiers[i] = value;
        assert(tiers[i] == value);
    }

    function checkUint128(uint256 i, uint128 value) public {
        for (uint128 k; k < 3; ++k) {
            sizes.push(k);
        }
        sizes[i] = value;
        assert(sizes[i] == value);
    }

    function checkHalving(uint128 amount, uint256 n) public pure {
        require(n < 32);
        assert(uint256(amount) / 2 ** n == uint256(amount) >> n);
    }

    // `i == j`.
    function checkElementsAreDistinct(uint256 i, uint256 j, uint64 value) public {
        for (uint64 k; k < 3; ++k) {
            times.push(k);
        }
        uint64 before = times[j];
        times[i] = value;
        assert(times[j] == before);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicPackedArrays")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 4 tests for test/SymbolicPackedArrays.t.sol:SymbolicPackedArrays
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkElementsAreDistinct(uint256,uint256,uint64) ([METRICS])
[PASS] checkHalving(uint128,uint256) ([METRICS])
[PASS] checkUint128(uint256,uint128) ([METRICS])
[PASS] checkUint8(uint256,uint8) ([METRICS])
Suite result: FAILED. 3 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// The engine does not model gas consumption, so `GAS` / `gasleft()` must fail closed instead of
// returning a concrete max value or a symbolic approximation that can produce non-replaying
// counterexamples, as must an explicit gas limit of a call that runs code. Only the bytes that
// reach a callee matter, so copying the provably zero high bytes of a word whose low byte depends
// on `gasleft()` stays supported. A Keccak modeling assumption must not pass as a proof, and solc
// folds `keccak256` of a string literal into a constant whose preimage comes from the source
// literals.
#[forgetest_init]
fn symbolic_gas_and_keccak_report_unsupported(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicGasLeftBound.t.sol",
        r#"
contract SymbolicGasLeftBound {
    function checkGasLeftIsBounded() public view {
        assert(gasleft() > 2 ** 200);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicExplicitCallGas.t.sol",
        r#"
contract SymbolicExplicitCallGasTarget {
    function ping() external pure returns (uint256) {
        return 1;
    }
}

contract SymbolicExplicitCallGas {
    SymbolicExplicitCallGasTarget target;

    function setUp() public {
        target = new SymbolicExplicitCallGasTarget();
    }

    function checkCallGasZero() public {
        (bool ok,) = address(target).call{gas: 0}("");
        assert(ok);
    }

    function checkCallGasOne() public {
        (bool ok,) = address(target).call{gas: 1}("");
        assert(ok);
    }

    function checkCallGasThirtyTwo() public {
        (bool ok,) = address(target).call{gas: 32}("");
        assert(ok);
    }

    function checkStaticCallGasLarge() public view {
        address targetAddress = address(target);
        assembly {
            if iszero(staticcall(100000, targetAddress, 0, 0, 0, 0)) { revert(0, 0) }
        }
    }

    function checkDelegateCallGasSymbolic(uint256 gasLimit) public {
        address targetAddress = address(target);
        assembly {
            if iszero(delegatecall(gasLimit, targetAddress, 0, 0, 0, 0)) { revert(0, 0) }
        }
    }

    function checkCallCodeGasComputed(uint256 gasLimit) public {
        address targetAddress = address(target);
        assembly {
            if iszero(callcode(add(gasLimit, 1), targetAddress, 0, 0, 0, 0, 0)) { revert(0, 0) }
        }
    }

    function checkTransferGasCap() public {
        payable(address(1)).transfer(0);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicDerivedGasCallOperand.t.sol",
        r#"
contract SymbolicDerivedGasCallOperandTarget {
    function ping() external pure returns (uint256) {
        return 1;
    }
}

contract SymbolicDerivedGasCallOperand {
    SymbolicDerivedGasCallOperandTarget target;

    function setUp() public {
        target = new SymbolicDerivedGasCallOperandTarget();
    }

    function checkDerivedGasCallOperand() public view {
        bytes4 selector = SymbolicDerivedGasCallOperandTarget.ping.selector;
        address targetAddress = address(target);
        bool ok;
        assembly {
            let ptr := mload(0x40)
            mstore(ptr, selector)
            ok := staticcall(sub(gas(), 1), targetAddress, ptr, 4, ptr, 32)
        }
        assert(ok);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicGasExcludedCallData.t.sol",
        r#"
contract SymbolicGasExcludedCallDataTarget {
    fallback() external {}
}

contract SymbolicGasExcludedCallData {
    SymbolicGasExcludedCallDataTarget target;

    function setUp() public {
        target = new SymbolicGasExcludedCallDataTarget();
    }

    function checkGasExcludedFromCallData() public view {
        address targetAddress = address(target);
        bool ok;
        assembly {
            let ptr := mload(0x40)
            mstore(ptr, and(gas(), 0xff))
            ok := staticcall(gas(), targetAddress, ptr, 31, 0, 0)
        }
        assert(ok);
    }

    function checkGasIncludedInCallData() public view {
        address targetAddress = address(target);
        bool ok;
        assembly {
            let ptr := mload(0x40)
            mstore(ptr, and(gas(), 0xff))
            ok := staticcall(gas(), targetAddress, ptr, 32, 0, 0)
        }
        assert(ok);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicGasCallData.t.sol",
        r#"
contract SymbolicGasCallDataTarget {
    fallback() external {}
}

contract SymbolicGasCallData {
    SymbolicGasCallDataTarget target;

    function setUp() public {
        target = new SymbolicGasCallDataTarget();
    }

    function checkGasInCallData() public view {
        address targetAddress = address(target);
        bool ok;
        assembly {
            let ptr := mload(0x40)
            mstore(ptr, gas())
            ok := staticcall(gas(), targetAddress, ptr, 32, 0, 0)
        }
        assert(ok);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicGasCallTarget.t.sol",
        r#"
contract SymbolicGasCallTarget {
    function checkGasAsCallTarget() public view {
        bool ok;
        assembly {
            ok := staticcall(gas(), gas(), 0, 0, 0, 0)
        }
        assert(ok);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicGasCallInputBounds.t.sol",
        r#"
contract SymbolicGasCallInputBoundsTarget {
    fallback() external {}
}

contract SymbolicGasCallInputBounds {
    SymbolicGasCallInputBoundsTarget target;

    function setUp() public {
        target = new SymbolicGasCallInputBoundsTarget();
    }

    function checkGasAsCallInputOffset() public view {
        address targetAddress = address(target);
        bool ok;
        assembly {
            ok := staticcall(gas(), targetAddress, gas(), 0, 0, 0)
        }
        assert(ok);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicGasLeftIncomplete.t.sol",
        r#"
contract SymbolicGasLeftIncomplete {
    // The `gasleft() < 100` branch is concretely unreachable under any
    // normal forge transaction gas limit. A correct symbolic engine that
    // does not model gas must not let Z3 pick `gasleft = 50`, take this
    // branch, and report a counterexample that will never replay; the
    // result should taint as Incomplete instead.
    function checkGasGuardedBranch(uint256 input) public view {
        if (gasleft() < 100) {
            assert(input != 0xdead);
        }
    }
}
"#,
    );
    prj.add_test(
        "SymbolicKeccakHeuristic.t.sol",
        r#"
// No hash is assumed to be below 2^64, as the README states next to the other hash assumptions.
contract SymbolicKeccakHeuristic {
    function checkKeccakNeverZero(uint256 x) public pure {
        assert(keccak256(abi.encodePacked(x)) != bytes32(0));
    }

    function checkKeccakNeverSmall(uint256 x) public pure {
        uint256 hash = uint256(keccak256(abi.encode(x)));
        assert(hash > type(uint64).max && !(hash <= 1) && 1 < hash && 2 <= hash);
    }

    // Vyper hashes the slot of a mapping before the key, so the entries of `slot 2` and of a nested
    // mapping are equal only if the hash that names the inner mapping is 2.
    function checkSlotBeforeKey(address owner, address spender, uint256 value) public {
        bytes32 inner = keccak256(abi.encode(uint256(3), owner));
        bytes32 nested = keccak256(abi.encode(inner, spender));
        bytes32 other = keccak256(abi.encode(uint256(2), spender));
        uint256 loaded;
        assembly {
            sstore(other, 1)
            sstore(nested, value)
            loaded := sload(other)
        }
        assert(loaded == 1);
    }

    function checkLargerConstantIsIncomplete(uint256 x) public pure {
        assert(uint256(keccak256(abi.encode(x))) != 1 << 64);
    }
}
"#,
    );
    // A failing path whose only model contradicts the symbolic Keccak heuristic leaves the run
    // incomplete without hiding counterexamples that other paths find.
    prj.add_test(
        "SymbolicKeccakInvalidModel.t.sol",
        r#"
contract SymbolicKeccakInvalidModel {
    // Breadth-first exploration reaches the hash-equality failure before the other one.
    /// forge-config: default.symbolic.exploration_order = "bfs"
    function checkOtherPathFails(string memory s, uint256 x) public pure {
        // `keccak256("admin")`, not spelled as a literal so its preimage stays unknown.
        if (keccak256(bytes(s)) != 0xf23ec0bb4210edd5cba85afd05127efcd2fc6a781bfed49188da1081670b22d8) {
            assert(x != 6);
        } else {
            assert(x != 5);
        }
    }
}
"#,
    );
    prj.add_test(
        "SymbolicKeccakLiteral.t.sol",
        r#"
contract SymbolicKeccakLiteral {
    // Solc hashes the raw byte of an escape that is not UTF-8.
    function checkEscapedLiteralHashImpliesInput(bytes memory s) public pure {
        if (keccak256(s) == keccak256("\xff")) {
            assert(s.length == 1 && s[0] == 0xff);
        }
    }

    function checkLiteralHashImpliesInput(string memory s) public pure {
        if (keccak256(bytes(s)) == keccak256("ab")) {
            assert(bytes(s)[0] == "a" && bytes(s)[1] == "b");
        }
    }

    function checkLiteralHashFindsInput(string memory s) public pure {
        assert(keccak256(bytes(s)) != keccak256("ab"));
    }
}
"#,
    );

    assert_suites(
        assert_symbolic_witness(cmd.args(symbolic_test("^check"))).failure(),
        &[
            r#"Ran 1 test for test/SymbolicGasLeftBound.t.sol:SymbolicGasLeftBound
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: GAS/gasleft() not modeled] checkGasLeftIsBounded() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
"#,
            r#"Ran 7 tests for test/SymbolicExplicitCallGas.t.sol:SymbolicExplicitCallGas
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: explicit CALL gas limit not modeled] checkCallCodeGasComputed(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: explicit CALL gas limit not modeled] checkCallGasOne() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: explicit CALL gas limit not modeled] checkCallGasThirtyTwo() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: explicit CALL gas limit not modeled] checkCallGasZero() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: explicit CALL gas limit not modeled] checkDelegateCallGasSymbolic(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: explicit CALL gas limit not modeled] checkStaticCallGasLarge() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: explicit CALL gas limit not modeled] checkTransferGasCap() ([METRICS])
Suite result: FAILED. 0 passed; 7 failed; 0 skipped; [ELAPSED]
"#,
            r#"Ran 1 test for test/SymbolicDerivedGasCallOperand.t.sol:SymbolicDerivedGasCallOperand
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: explicit CALL gas limit not modeled] checkDerivedGasCallOperand() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
"#,
            r#"Ran 2 tests for test/SymbolicGasExcludedCallData.t.sol:SymbolicGasExcludedCallData
[PASS] checkGasExcludedFromCallData() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: GAS/gasleft() not modeled] checkGasIncludedInCallData() ([METRICS])
Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]
"#,
            r#"Ran 1 test for test/SymbolicGasCallData.t.sol:SymbolicGasCallData
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: GAS/gasleft() not modeled] checkGasInCallData() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
"#,
            r#"Ran 1 test for test/SymbolicGasCallTarget.t.sol:SymbolicGasCallTarget
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: GAS/gasleft() not modeled] checkGasAsCallTarget() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
"#,
            r#"Ran 1 test for test/SymbolicGasCallInputBounds.t.sol:SymbolicGasCallInputBounds
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: GAS/gasleft() not modeled] checkGasAsCallInputOffset() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
"#,
            r#"Ran 1 test for test/SymbolicGasLeftIncomplete.t.sol:SymbolicGasLeftIncomplete
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: GAS/gasleft() not modeled] checkGasGuardedBranch(uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
"#,
            r#"Ran 4 tests for test/SymbolicKeccakHeuristic.t.sol:SymbolicKeccakHeuristic
[PASS] checkKeccakNeverSmall(uint256) ([METRICS])
[PASS] checkKeccakNeverZero(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic Keccak counterexample model did not validate] checkLargerConstantIsIncomplete(uint256) ([METRICS])
[PASS] checkSlotBeforeKey(address,address,uint256) ([METRICS])
Suite result: FAILED. 3 passed; 1 failed; 0 skipped; [ELAPSED]
"#,
            r#"Ran 1 test for test/SymbolicKeccakInvalidModel.t.sol:SymbolicKeccakInvalidModel
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkOtherPathFails(string,uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
"#,
            r#"Ran 3 tests for test/SymbolicKeccakLiteral.t.sol:SymbolicKeccakLiteral
[PASS] checkEscapedLiteralHashImpliesInput(bytes) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkLiteralHashFindsInput(string) ([METRICS])
[PASS] checkLiteralHashImpliesInput(string) ([METRICS])
Suite result: FAILED. 2 passed; 1 failed; 0 skipped; [ELAPSED]
"#,
        ],
    );
}

// CLZ is an Osaka opcode and SLOTNUM, DUPN, SWAPN, and EXCHANGE are Amsterdam opcodes, so earlier
// forks halt on them.
#[forgetest_init]
fn symbolic_opcodes_follow_active_spec(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicClz.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract SymbolicClz is Test {
    address constant TARGET = address(0xC12);

    function setUp() public {
        // Returns clz(calldataload(0)).
        vm.etch(TARGET, hex"5f351e5f5260205ff3");
    }

    function clz(uint256 x) internal view returns (bool ok, uint256 r) {
        bytes memory out;
        (ok, out) = TARGET.staticcall(abi.encode(x));
        if (ok) r = abi.decode(out, (uint256));
    }

    function checkClz(uint256 x) public view {
        (bool ok, uint256 r) = clz(x);
        assertTrue(ok);
        if (x == 0) {
            assertEq(r, 256);
        } else {
            assertLt(r, 256);
            assertEq(x >> (255 - r), 1);
        }
    }

    function checkClzWitness(uint256 x) public view {
        (, uint256 r) = clz(x);
        assertTrue(r != 255);
    }

    function checkClzBeforeOsaka(uint256 x) public view {
        (bool ok,) = clz(x);
        assertFalse(ok);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicAmsterdamOpcodes.t.sol",
        r#"
import "forge-std/Test.sol";

interface VmSlot {
    function getSlotNumber() external view returns (uint64);
    function rollSlot(uint64 newSlotNumber) external;
}

contract SymbolicAmsterdamOpcodes is Test {
    VmSlot constant slots = VmSlot(address(vm));
    // SLOTNUM; MSTORE(0); RETURN(0, 32).
    address constant SLOTNUM = address(0x1000);
    // CALLDATALOAD(0); PUSH0 x16; DUPN 17; MSTORE(0); RETURN(0, 32).
    address constant DUPN = address(0x2000);
    // CALLDATALOAD(0); PUSH0 x17; SWAPN 17; MSTORE(0); RETURN(0, 32).
    address constant SWAPN = address(0x3000);
    // CALLDATALOAD(0); PUSH0 x2; EXCHANGE 1 2; POP; MSTORE(0); RETURN(0, 32).
    address constant EXCHANGE = address(0x4000);
    // DUPN with the invalid immediate 0x5b.
    address constant INVALID_IMMEDIATE = address(0x5000);
    // PUSH1 4; JUMP; DUPN; JUMPDEST; STOP. The JUMPDEST is the DUPN immediate.
    address constant JUMP_INTO_IMMEDIATE = address(0x6000);
    // The same programs as above with one stack item less than the opcode needs, or just enough.
    address constant SHORT_DUPN = address(0x7000);
    address constant SHORT_SWAPN = address(0x7001);
    address constant SHORT_EXCHANGE = address(0x7002);
    address constant ENOUGH_FOR_EXCHANGE = address(0x7003);

    function setUp() public {
        vm.etch(SLOTNUM, hex"4b5f5260205ff3");
        vm.etch(DUPN, hex"5f355f5f5f5f5f5f5f5f5f5f5f5f5f5f5f5fe6805f5260205ff3");
        vm.etch(SWAPN, hex"5f355f5f5f5f5f5f5f5f5f5f5f5f5f5f5f5f5fe7805f5260205ff3");
        vm.etch(EXCHANGE, hex"5f355f5fe88e505f5260205ff3");
        vm.etch(INVALID_IMMEDIATE, hex"5f5fe65b00");
        vm.etch(JUMP_INTO_IMMEDIATE, hex"600456e65b00");
        // PUSH0 x16; DUPN 17; STOP.
        vm.etch(SHORT_DUPN, hex"5f5f5f5f5f5f5f5f5f5f5f5f5f5f5f5fe68000");
        // PUSH0 x17; SWAPN 17; STOP.
        vm.etch(SHORT_SWAPN, hex"5f5f5f5f5f5f5f5f5f5f5f5f5f5f5f5f5fe78000");
        // PUSH0 x2; EXCHANGE 1 2; STOP.
        vm.etch(SHORT_EXCHANGE, hex"5f5fe88e00");
        // PUSH0 x3; EXCHANGE 1 2; STOP.
        vm.etch(ENOUGH_FOR_EXCHANGE, hex"5f5f5fe88e00");
    }

    function read(address target, uint256 x) internal returns (uint256) {
        (bool ok, bytes memory data) = target.call(abi.encode(x));
        assertTrue(ok);
        return abi.decode(data, (uint256));
    }

    function checkSlotNumber(uint64 slot) public {
        slots.rollSlot(slot);
        assertEq(slots.getSlotNumber(), slot);
        assertEq(read(SLOTNUM, 0), slot);
    }

    function checkRollSlotTruncatesHighBits(uint256) public {
        // The cheatcode decodes a `uint64`, so the high bits of a raw argument are dropped.
        uint256 raw = (uint256(1) << 64) | 7;
        (bool ok,) = address(vm).call(abi.encodeWithSelector(VmSlot.rollSlot.selector, raw));
        assertTrue(ok);
        assertEq(read(SLOTNUM, 0), 7);
    }

    function checkStackOpcodes(uint256 x) public {
        assertEq(read(DUPN, x), x);
        assertEq(read(SWAPN, x), x);
        assertEq(read(EXCHANGE, x), x);
    }

    function checkDupnFindsCounterexample(uint256 x) public {
        assertTrue(read(DUPN, x) != 42);
    }

    function checkImmediateEncoding(uint256) public {
        (bool ok,) = INVALID_IMMEDIATE.call("");
        assertFalse(ok);
        (ok,) = JUMP_INTO_IMMEDIATE.call("");
        assertTrue(ok);
    }

    function checkStackUnderflowHaltsTheFrame(uint256) public {
        (bool ok,) = SHORT_DUPN.call("");
        assertFalse(ok);
        (ok,) = SHORT_SWAPN.call("");
        assertFalse(ok);
        (ok,) = SHORT_EXCHANGE.call("");
        assertFalse(ok);
        (ok,) = ENOUGH_FOR_EXCHANGE.call("");
        assertTrue(ok);
    }

    function checkHaltBeforeAmsterdam(uint256) public {
        (bool ok,) = SLOTNUM.call("");
        assertFalse(ok);
        (ok,) = DUPN.call(abi.encode(uint256(1)));
        assertFalse(ok);
        (ok,) = address(vm).call(abi.encodeCall(VmSlot.rollSlot, (1)));
        assertFalse(ok);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_test("checkClz(Witness)?\\(")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 2 tests for test/SymbolicClz.t.sol:SymbolicClz
[PASS] checkClz(uint256) ([METRICS])
[FAIL: assertion failed; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkClzWitness(uint256) ([METRICS])
Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);

    assert_symbolic_witness(cmd.forge_fuse().args([
        "test",
        "--symbolic",
        "--evm-version",
        "prague",
        "--match-test",
        "checkClzBeforeOsaka",
    ]))
    .success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicClz.t.sol:SymbolicClz
[PASS] checkClzBeforeOsaka(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);

    assert_symbolic_witness(cmd.forge_fuse().args([
        "test",
        "--symbolic",
        "--evm-version",
        "amsterdam",
        "--experimental",
        "--match-test",
        "checkSlotNumber|checkRollSlotTruncatesHighBits|checkStackOpcodes|checkDupnFindsCounterexample|checkImmediateEncoding|checkStackUnderflow",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 6 tests for test/SymbolicAmsterdamOpcodes.t.sol:SymbolicAmsterdamOpcodes
[FAIL: assertion failed; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkDupnFindsCounterexample(uint256) ([METRICS])
[PASS] checkImmediateEncoding(uint256) ([METRICS])
[PASS] checkRollSlotTruncatesHighBits(uint256) ([METRICS])
[PASS] checkSlotNumber(uint64) ([METRICS])
[PASS] checkStackOpcodes(uint256) ([METRICS])
[PASS] checkStackUnderflowHaltsTheFrame(uint256) ([METRICS])
Suite result: FAILED. 5 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);

    assert_symbolic_witness(cmd.forge_fuse().args([
        "test",
        "--symbolic",
        "--evm-version",
        "osaka",
        "--match-test",
        "checkHaltBeforeAmsterdam",
    ]))
    .success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicAmsterdamOpcodes.t.sol:SymbolicAmsterdamOpcodes
[PASS] checkHaltBeforeAmsterdam(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_keccak_nested_preimage_hash_constraints_stay_coupled(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicNestedPreimageCoupling.t.sol",
        r#"
contract SymbolicNestedPreimageCoupling {
    // Hashes are assumed never to be smaller.
    uint256 constant MIN = 1 << 64;

    uint256 slot;

    function checkNestedPreimageCoupling(uint256 x, uint256 y) external {
        // 64-byte preimage keeps `h` out of the 32-byte bucket of `kh`, `ky`, and `kz`, so `h` is
        // coupled to the remaining path constraints only through `kh`'s preimage.
        uint256 h = uint256(keccak256(abi.encode(x, x)));
        uint256 kh = uint256(keccak256(abi.encode(h))) ^ 1;
        uint256 ky = uint256(keccak256(abi.encode(y))) ^ 1;
        uint256 kz = uint256(keccak256(abi.encode(y ^ 1))) ^ 1;
        if (h >= MIN && h < MIN + 2) {
            slot = 1;
            if (y >= MIN && y < MIN + 2) {
                slot = 2;
                if (kh != ky) {
                    slot = 3;
                    if (kh != kz) {
                        slot = 4;
                        assert(slot == 0);
                    }
                }
            }
        }
    }

    function checkNestedHashRecomputeStaysCoupled(uint256 leaf, uint256 leaf2, uint256 sib)
        external
        pure
    {
        // The roots' preimages share no variable; only their inner hashes can be congruent.
        require(leaf == leaf2);
        uint256 a = uint256(keccak256(abi.encode(keccak256(abi.encode(leaf, sib)), uint256(7))));
        uint256 b = uint256(keccak256(abi.encode(keccak256(abi.encode(leaf2, sib)), uint256(7))));
        if ((a & 1) == 0) {
            if ((b & 1) == 1) {
                assert(false);
            }
        }
    }

    function checkRangePinnedNestedHashesStayCoupled(uint256 x) external pure {
        // Ranges keep `p` and `q` out of the outer preimages, and their inner hashes never pair, so
        // only the bounds on both inner outputs can force the outer preimages equal.
        uint256 p = uint256(keccak256(abi.encode(uint256(1), x))) & 0xff;
        uint256 q = uint256(keccak256(abi.encode(uint256(2), x))) & 0xff;
        require(p >= 7 && p <= 7);
        require(q >= 7 && q <= 7);
        if ((uint256(keccak256(abi.encode(p, uint256(3)))) & 1) == 0) {
            if ((uint256(keccak256(abi.encode(q, uint256(3)))) & 1) == 1) {
                assert(false);
            }
        }
    }

    function checkSharedInputSingleHashBranchesStayCoupled(address account) external pure {
        uint256 solHash = uint256(keccak256(abi.encodePacked(bytes1(0xff), account)));
        uint256 asmHash;
        assembly {
            let ptr := mload(0x40)
            mstore(ptr, calldataload(0x04))
            mstore8(add(ptr, 0x0b), 0xff)
            asmHash := keccak256(add(ptr, 0x0b), 0x15)
        }
        if ((solHash & 1) == 0) {
            if ((asmHash & 1) == 1) {
                assert(false);
            }
        }
    }

    function checkConstPreimageCoupling(uint256 x, uint256 y) external pure {
        uint256 h = uint256(keccak256(abi.encode(x, x)));
        require(h == MIN + 5);
        require(y == MIN + 5);
        assert((uint256(keccak256(abi.encode(h))) & 1) == (uint256(keccak256(abi.encode(y))) & 1));
    }

    function checkConstPreimageSeparateBranches(uint256 x, uint256 y) external pure {
        uint256 h = uint256(keccak256(abi.encode(x, x)));
        require(h == MIN + 5);
        require(y == MIN + 5);
        if ((uint256(keccak256(abi.encode(h))) & 1) == 0) {
            if ((uint256(keccak256(abi.encode(y))) & 1) == 1) {
                assert(false);
            }
        }
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-contract",
        "SymbolicNestedPreimageCoupling",
    ]))
    .success()
    .stdout_eq(str![[r#"
...
Ran 6 tests for test/SymbolicNestedPreimageCoupling.t.sol:SymbolicNestedPreimageCoupling
[PASS] checkConstPreimageCoupling(uint256,uint256) ([METRICS])
[PASS] checkConstPreimageSeparateBranches(uint256,uint256) ([METRICS])
[PASS] checkNestedHashRecomputeStaysCoupled(uint256,uint256,uint256) ([METRICS])
[PASS] checkNestedPreimageCoupling(uint256,uint256) ([METRICS])
[PASS] checkRangePinnedNestedHashesStayCoupled(uint256) ([METRICS])
[PASS] checkSharedInputSingleHashBranchesStayCoupled(address) ([METRICS])
Suite result: ok. 6 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_independent_keccak_branches_stay_pruned(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicIndependentKeccakBranches.t.sol",
        r#"
contract SymbolicIndependentKeccakBranches {
    function checkIndependentKeccakBranches(
        uint256 x1,
        uint256 x2,
        uint256 x3,
        uint256 x4,
        uint256 x5,
        uint256 x6
    ) external pure {
        uint256 c;
        if (uint256(keccak256(abi.encode(x1))) & 1 == 0) c++;
        if (uint256(keccak256(abi.encode(x2))) & 1 == 0) c++;
        if (uint256(keccak256(abi.encode(x3))) & 1 == 0) c++;
        if (uint256(keccak256(abi.encode(x4))) & 1 == 0) c++;
        if (uint256(keccak256(abi.encode(x5))) & 1 == 0) c++;
        if (uint256(keccak256(abi.encode(x6))) & 1 == 0) c++;
        assert(c <= 6);
    }

    function checkIndependentAddressKeccakBranches(
        address x1,
        address x2,
        address x3,
        address x4
    ) external pure {
        uint256 c;
        if (uint256(keccak256(abi.encode(x1))) & 1 == 0) c++;
        if (uint256(keccak256(abi.encode(x2))) & 1 == 0) c++;
        if (uint256(keccak256(abi.encode(x3))) & 1 == 0) c++;
        if (uint256(keccak256(abi.encode(x4))) & 1 == 0) c++;
        assert(c <= 4);
    }
}
"#,
    );

    let output = cmd
        .args([
            "test",
            "--symbolic",
            "--json",
            "--match-contract",
            "SymbolicIndependentKeccakBranches",
        ])
        .assert_success()
        .get_output()
        .stdout
        .clone();

    let uint_result = json_test_result(
        &output,
        "checkIndependentKeccakBranches(uint256,uint256,uint256,uint256,uint256,uint256)",
    );
    assert_eq!(uint_result["symbolic"]["status"], "pass", "{uint_result}");
    assert_eq!(
        uint_result["symbolic"]["solver"]["stats"]["smt_queries"], 0,
        "expected 0 SMT queries, got {uint_result}"
    );
    assert_eq!(
        uint_result["symbolic"]["solver"]["stats"]["solver_queries"], 1,
        "expected 1 solver query, got {uint_result}"
    );

    let addr_result = json_test_result(
        &output,
        "checkIndependentAddressKeccakBranches(address,address,address,address)",
    );
    assert_eq!(addr_result["symbolic"]["status"], "pass", "{addr_result}");
    assert_eq!(
        addr_result["symbolic"]["solver"]["stats"]["smt_queries"], 0,
        "expected 0 SMT queries for distinct-address branches, got {addr_result}"
    );
}

// Equal roots mean equal leaves through every level of a proof, however many there are.
#[forgetest_init]
fn symbolic_merkle_proofs_compare_leaves(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicMerkleProofs.t.sol",
        r#"
contract SymbolicMerkleProofs {
    bytes32 storedRoot;

    function setUp() public {
        bytes32[16] memory proof;
        for (uint256 i; i < 16; ++i) {
            proof[i] = keccak256(abi.encode("sibling", i));
        }
        storedRoot = root(keccak256(abi.encode(address(0xA11CE), uint256(100))), 0xa5, proof);
    }

    function root(bytes32 leaf, uint256 index, bytes32[16] memory proof)
        internal
        pure
        returns (bytes32 node)
    {
        node = leaf;
        for (uint256 i; i < 16; ++i) {
            node = (index >> i) & 1 == 0
                ? keccak256(abi.encodePacked(node, proof[i]))
                : keccak256(abi.encodePacked(proof[i], node));
        }
    }

    function shaRoot(bytes32 leaf, bytes32[16] memory proof) internal pure returns (bytes32 node) {
        node = leaf;
        for (uint256 i; i < 16; ++i) {
            node = sha256(abi.encodePacked(node, proof[i]));
        }
    }

    // A proof for one amount proves no other amount.
    function checkAmount(address user, uint256 amount, uint256 other, bytes32[16] memory proof)
        public
        pure
    {
        require(amount != other);
        bytes32 leaf = keccak256(abi.encodePacked(user, amount));
        bytes32 otherLeaf = keccak256(abi.encodePacked(user, other));
        assert(root(leaf, 0xa5, proof) != root(otherLeaf, 0xa5, proof));
    }

    // The last level hashes the other child of the root, which differs only if the proofs do.
    function checkProofIsUnique(bytes32 leaf, bytes32[16] memory proof, bytes32 last) public pure {
        bytes32 node = root(leaf, 0, proof);
        proof[15] = last;
        assert(root(leaf, 0, proof) != node);
    }

    function checkShaLeaf(bytes32 leaf, bytes32 other, bytes32[16] memory proof) public pure {
        require(leaf != other);
        assert(shaRoot(leaf, proof) != shaRoot(other, proof));
    }

    // Only the leaf that `setUp` hashed has a proof for the stored root.
    function checkClaim(address user, uint256 amount, bytes32[16] memory proof) public view {
        require(root(keccak256(abi.encode(user, amount)), 0xa5, proof) == storedRoot);
        assert(user == address(0xA11CE) && amount == 100);
    }

    function checkNoClaim(address user, uint256 amount, bytes32[16] memory proof) public view {
        assert(root(keccak256(abi.encode(user, amount)), 0xa5, proof) != storedRoot);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicMerkleProofs")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 5 tests for test/SymbolicMerkleProofs.t.sol:SymbolicMerkleProofs
[PASS] checkAmount(address,uint256,uint256,bytes32[16]) ([METRICS])
[PASS] checkClaim(address,uint256,bytes32[16]) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkNoClaim(address,uint256,bytes32[16]) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkProofIsUnique(bytes32,bytes32[16],bytes32) ([METRICS])
[PASS] checkShaLeaf(bytes32,bytes32,bytes32[16]) ([METRICS])
Suite result: FAILED. 3 passed; 2 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Equal lengths and equal bytes in range make two hashes equal, whatever solver command decides it.
// Hashes that can differ must not be proved equal.
#[forgetest_init]
fn symbolic_length_keccak_congruence(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicLengthKeccak.t.sol",
        r#"
contract SymbolicLengthKeccak {
    // Two spellings of `x + y`, which only the solver finds equal.
    function sums(uint256 x, uint256 y) internal pure returns (uint256 a, uint256 b) {
        unchecked {
            (a, b) = (x + y, (x | y) + (x & y));
        }
    }

    // Only the solver finds `x`, so the engine cannot guess a counterexample.
    modifier solved(uint256 x) {
        require(x ^ (x >> 1) == 0x1234567);
        _;
    }

    function hash(uint256[4] memory words, uint256 len) internal pure returns (uint16 h) {
        assembly {
            h := and(keccak256(words, len), 0xffff)
        }
    }

    function hash(uint256 word, uint256 len) internal pure returns (uint16 h) {
        assembly {
            mstore(0, word)
            h := and(keccak256(0, len), 0xffff)
        }
    }

    function checkEqualInputs(uint256 len, uint256 x, uint256 y) external pure {
        require(len <= 32);
        (uint256 a, uint256 b) = sums(x, y);
        assert(hash(a, len) == hash(b, len));
    }

    function checkEqualInputsInTwoPairs(uint256 len, uint256 x, uint256 y) external pure {
        require(len <= 32);
        (uint256 a, uint256 b) = sums(x, y);
        assert(hash(a, len) ^ hash(~a, len) == hash(b, len) ^ hash(~b, len));
    }

    // Always 0. The first few pairs that a query compares do not include all with equal inputs.
    function zero(uint256 len, uint256 x, uint256 y) internal pure returns (uint16 h) {
        require(len <= 32);
        (uint256 a, uint256 b) = sums(x, y);
        for (uint256 i = 0; i < 4; ++i) {
            h ^= hash(a ^ i, len) ^ hash(b ^ i, len);
        }
    }

    /// forge-config: default.symbolic.max_solver_queries = 30
    function checkEqualInputsInFourPairs(uint256 len, uint256 x, uint256 y) external pure {
        assert(zero(len, x, y) == 0);
    }

    // Always panics. The other selector, of a cheatcode error, is a failure too, but no input
    // makes the hashes differ.
    function checkFindsPanicWithEqualInputs(uint256 len, uint256 x, uint256 y) external pure {
        uint256 selector = zero(len, x, y) == 0 ? 0x4e487b71 : 0xeeaa9e6f;
        assembly {
            mstore(0, shl(224, selector))
            mstore(4, 1)
            revert(0, 36)
        }
    }

    function checkEqualInputsOf128Bytes(uint256 len, uint256 x, uint256 y) external pure {
        require(len <= 128);
        (uint256 a, uint256 b) = sums(x, y);
        assert(hash([x, y, x, a], len) == hash([x, y, x, b], len));
    }

    function checkEqualLengths(uint256 x, uint256 y) external pure {
        (uint256 a, uint256 b) = sums(x, y);
        assert(hash(x, a & 31) == hash(x, b & 31));
    }

    function checkEqualToConstantLength(uint256 len, uint256 x, uint256 y) external pure {
        require(len <= 8);
        (uint256 a, uint256 b) = sums(x, y);
        // Only the solver finds that this leaves a length of 7.
        require(len % 4 == 3 && len > 4);
        assert(hash(a, len) == hash(b, 7));
    }

    function checkBytesPastTheLengthAreIgnored(uint256 len, uint256 x, uint256 y) external pure {
        require(len <= 7);
        assert(hash(x, len) == hash(x ^ (y >> 56), len));
    }

    function checkEmptyInputs(uint256 len, uint256 len2, uint256 x, uint256 y) external pure {
        require(len <= 32 && len2 <= 32 && len + len2 == 0);
        assert(hash(x, len) == hash(y, len2));
    }

    function checkManyHashesBesideConstantLengths(uint256 len, uint256 x, uint256 y) external pure {
        require(len <= 32);
        (uint256 a, uint256 b) = sums(x, y);
        uint16 h;
        for (uint256 i = 0; i < 70; ++i) {
            h ^= hash(x ^ i, len);
        }
        assert(h & hash(a, 32) == h & hash(b, 32));
    }

    function checkEqualInputsBesideConstantLengths(uint256 len, uint256 x, uint256 y) external pure {
        require(len <= 32);
        (uint256 a, uint256 b) = sums(x, y);
        require(uint256(hash(a, 32)) + hash(b, 32) + hash(~a, 32) + hash(~b, 32) > 5);
        assert(hash(a, len) == hash(b, len));
    }

    function checkFindsDifferentLastByte(uint256 len, uint256 x) external pure solved(x) {
        require(len <= 32);
        assert(hash(x, len) == hash(x ^ 1, len));
    }

    function checkFindsDifferentLength(uint256 len, uint256 x) external pure solved(x) {
        require(len < 32);
        assert(hash(x, len) == hash(x, len + 1));
    }

    function checkFindsDifferentConstantLength(uint256 len, uint256 x) external pure solved(x) {
        require(len <= 8 && len % 4 == 3);
        assert(hash(x, len) == hash(x, 7));
    }

    function checkFindsDifferentByteInUnequalBuffers(uint256 len, uint256 x) external pure solved(x) {
        require(len <= 64);
        uint16 h = hash([x, 0, 0, 0], len);
        require(len <= 33);
        assert(h == hash([x, uint256(1) << 248, 0, 0], len));
    }

    function checkFindsBugBehindManyPairs(uint256 len, uint256 x, uint256 y, uint256 z)
        external
        pure
        solved(z)
    {
        require(len <= 32);
        (uint256 a, uint256 b) = sums(x, y);
        for (uint256 i = 0; i < 2; ++i) {
            uint16 h;
            for (uint256 j = 0; j < 5; ++j) {
                unchecked {
                    h ^= hash(a + 5 * i + j, len) ^ hash(b + 5 * i + j, len);
                }
            }
            if (h != 0) return;
        }
        assert(false);
    }

    function checkBeyond128BytesIsIncomplete(uint256 len, uint256 x, uint256 y) external pure {
        require(len <= 129);
        (uint256 a, uint256 b) = sums(x, y);
        uint256[5] memory words = [x, y, x, a, 0];
        uint256 h;
        uint256 h2;
        assembly {
            h := and(keccak256(words, len), 0xffff)
            mstore(add(words, 0x60), b)
            h2 := and(keccak256(words, len), 0xffff)
        }
        assert(h == h2);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicLengthKeccakUndecided.t.sol",
        r#"
abstract contract HardHashes {
    // The axiom for these two hashes makes each query on them too hard for the timeout.
    function hashesEqual(uint256 len, uint256 x, uint256 y) internal pure returns (bool equal) {
        require(len <= 128);
        uint256[4] memory a;
        uint256[4] memory b;
        unchecked {
            for (uint256 i = 0; i < 4; ++i) {
                (a[i], b[i]) = (x + y + i, (x | y) + (x & y) + i);
            }
        }
        assembly {
            equal := eq(and(keccak256(a, len), 0xffff), and(keccak256(b, len), 0xffff))
        }
    }
}

contract HardHashesHandler is HardHashes {
    uint256 public steps;

    function step(uint256 len, uint256 x, uint256 y) external {
        if (hashesEqual(len, x, y)) ++steps;
    }
}

contract SymbolicLengthKeccakUndecided is HardHashes {
    HardHashesHandler handler;

    function setUp() public {
        handler = new HardHashesHandler();
    }

    function targetContracts() public view returns (address[] memory targets) {
        targets = new address[](1);
        targets[0] = address(handler);
    }

    function checkPassesWithoutTheAxiom(uint256 len, uint256 x, uint256 y) external pure {
        if (hashesEqual(len, x, y)) assert(len <= 128);
    }

    // The timeout bounds the whole run here, so one undecided query must not use it up.
    /// forge-config: default.symbolic.invariant_depth = 1
    /// forge-config: default.invariant.runs = 0
    function invariant_violationIsFound() public view {
        assert(handler.steps() == 0);
    }
}
"#,
    );

    // Only the default z3 command returns a model with each answer. Others need a second query.
    for solver in ["z3 -in -smt2", "z3 -smt2 -in"] {
        cmd.forge_fuse().args(symbolic_contract("SymbolicLengthKeccak$"));
        assert_symbolic_witness(cmd.args([
            "--symbolic-solver-command",
            solver,
            "--symbolic-max-solver-queries",
            "9",
        ]))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 17 tests for test/SymbolicLengthKeccak.t.sol:SymbolicLengthKeccak
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic Keccak counterexample model did not validate] checkBeyond128BytesIsIncomplete(uint256,uint256,uint256) ([METRICS])
[PASS] checkBytesPastTheLengthAreIgnored(uint256,uint256,uint256) ([METRICS])
[PASS] checkEmptyInputs(uint256,uint256,uint256,uint256) ([METRICS])
[PASS] checkEqualInputs(uint256,uint256,uint256) ([METRICS])
[PASS] checkEqualInputsBesideConstantLengths(uint256,uint256,uint256) ([METRICS])
[PASS] checkEqualInputsInFourPairs(uint256,uint256,uint256) ([METRICS])
[PASS] checkEqualInputsInTwoPairs(uint256,uint256,uint256) ([METRICS])
[PASS] checkEqualInputsOf128Bytes(uint256,uint256,uint256) ([METRICS])
[PASS] checkEqualLengths(uint256,uint256) ([METRICS])
[PASS] checkEqualToConstantLength(uint256,uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkFindsBugBehindManyPairs(uint256,uint256,uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkFindsDifferentByteInUnequalBuffers(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkFindsDifferentConstantLength(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkFindsDifferentLastByte(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkFindsDifferentLength(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkFindsPanicWithEqualInputs(uint256,uint256,uint256) ([METRICS])
[PASS] checkManyHashesBesideConstantLengths(uint256,uint256,uint256) ([METRICS])
Suite result: FAILED. 10 passed; 7 failed; 0 skipped; [ELAPSED]
...
"#]]);
    }

    cmd.forge_fuse().args(symbolic_contract("SymbolicLengthKeccakUndecided"));
    assert_symbolic_witness(cmd.args(["--symbolic-timeout", "6"])).failure().stdout_eq(str![[r#"
...
Ran 2 tests for test/SymbolicLengthKeccakUndecided.t.sol:SymbolicLengthKeccakUndecided
[PASS] checkPassesWithoutTheAxiom(uint256,uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01)]
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=step(uint256,uint256,uint256) [ARGS]
 invariant_violationIsFound() ([METRICS])
Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Assembly often tests `a != b` as `xor(a, b)`, and several comparisons at once as their OR. Both
// must reach the rules for equal hashes and words as well.
#[forgetest_init]
fn symbolic_xor_compares_hashes(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicXorHashes.t.sol",
        r#"
contract SymbolicXorHashes {
    function same(bytes32 a, bytes32 b) internal pure returns (bool result) {
        assembly {
            if iszero(xor(a, b)) { result := 1 }
        }
    }

    function hash(uint256 x) internal pure returns (bytes32) {
        return keccak256(abi.encode(x));
    }

    function checkKnownHash(uint256 x) external pure {
        if (same(hash(x), hash(7))) assert(x == 7);
    }

    function checkTwoHashes(uint256 x, uint256 y) external pure {
        if (same(hash(x), hash(y))) assert(x == y);
    }

    function checkOtherHash(uint256 x) external pure {
        assert(!same(hash(x), hash(7)));
    }

    function checkTwoPairs(uint256 x, uint256 y, uint256 u, uint256 v) external pure {
        bytes32 difference = hash(x) ^ hash(y);
        difference |= hash(u) ^ hash(v);
        if (difference == 0) assert(x == y && u == v);
    }

    function checkWrongPairs(uint256 x, uint256 y, uint256 u, uint256 v) external pure {
        if ((hash(x) ^ hash(y)) | (hash(u) ^ hash(v)) == 0) assert(x != y || u != 9);
    }

    // `lt` and `iszero` give a flag, and `sub` is another way to compare two words.
    function checkFlags(uint256 x, uint256 y, uint256 length) external pure {
        bytes32 left = hash(x);
        bytes32 right = hash(y);
        assembly {
            if or(sub(left, right), or(lt(length, 5), iszero(x))) { stop() }
        }
        assert(x == y && x != 0 && length >= 5);
    }

    function checkQuotients(uint256 a, uint256 b, uint256 c, uint256 d) external pure {
        if ((a ^ b) | (c ^ d) == 0 && c != 0) assert(a / c == b / d);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicXorHashes"))).failure().stdout_eq(str![[
        r#"
...
Ran 7 tests for test/SymbolicXorHashes.t.sol:SymbolicXorHashes
[PASS] checkFlags(uint256,uint256,uint256) ([METRICS])
[PASS] checkKnownHash(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[7]] checkOtherHash(uint256) ([METRICS])
[PASS] checkQuotients(uint256,uint256,uint256,uint256) ([METRICS])
[PASS] checkTwoHashes(uint256,uint256) ([METRICS])
[PASS] checkTwoPairs(uint256,uint256,uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[..]] checkWrongPairs(uint256,uint256,uint256,uint256) ([METRICS])
Suite result: FAILED. 5 passed; 2 failed; 0 skipped; [ELAPSED]
...
"#
    ]]);
}

// The solver gives a hash any value. Its model is refuted then, but the hash inputs in it lead to a
// counterexample if the rest of the path can follow the real hashes.
#[forgetest_init]
fn symbolic_counterexamples_follow_real_hashes(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicRealHashes.t.sol",
        r#"
import "forge-std/Test.sol";

contract Wallet {}

contract Airdrop {
    bytes32 immutable root;

    constructor(bytes32 root_) {
        root = root_;
    }

    function claim(address user, uint256 amount, bytes32 sibling) external view {
        bytes32 leaf = keccak256(bytes.concat(keccak256(abi.encode(user, amount))));
        bytes32 node = leaf < sibling
            ? keccak256(abi.encodePacked(leaf, sibling))
            : keccak256(abi.encodePacked(sibling, leaf));
        require(node == root);
    }
}

contract SymbolicRealHashes is Test {
    bytes32 known;

    function setUp() public {
        known = keccak256(abi.encode(known, known));
    }

    function checkUserIsNoWallet(address user, uint256 salt) public {
        assert(user != address(new Wallet{salt: bytes32(salt)}()));
    }

    function checkClaim(bytes32 root, address user, uint256 amount, bytes32 sibling) public {
        Airdrop airdrop = new Airdrop(root);
        try airdrop.claim(user, amount, sibling) {
            assert(amount < 1000);
        } catch {}
    }

    function checkCommitment(bytes32 commitment, uint256 secret, uint256 number) public pure {
        vm.assume(number * 3 == 27);
        assert(keccak256(abi.encode(secret, number)) != commitment);
    }

    function checkDifference(uint256 x, uint256 y) public pure {
        unchecked {
            assert(uint256(keccak256(abi.encode(x))) - y != 7);
        }
    }

    // The model may name two words whose hash the run knows.
    function checkRoot(bytes32 root, bytes32 left, bytes32 right) public pure {
        assert(keccak256(abi.encode(left, right)) != root);
    }

    // Must stay incomplete: no input with this hash is known.
    function checkUnknownInput(uint256 x) public pure {
        assert(uint256(keccak256(abi.encode(x))) != 2 ** 255 + 1);
    }
}
"#,
    );

    // The second run validates the models of a portfolio.
    for args in [&[][..], &["--symbolic-solver-portfolio", "z3 -in -smt2,z3 -smt2 -in"]] {
        cmd.forge_fuse().args(symbolic_contract("SymbolicRealHashes")).args(args);
        assert_symbolic_witness(&mut cmd).failure().stdout_eq(str![[r#"
...
Ran 6 tests for test/SymbolicRealHashes.t.sol:SymbolicRealHashes
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkClaim(bytes32,address,uint256,bytes32) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkCommitment(bytes32,uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkDifference(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkRoot(bytes32,bytes32,bytes32) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic Keccak counterexample model did not validate] checkUnknownInput(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkUserIsNoWallet(address,uint256) ([METRICS])
Suite result: FAILED. 0 passed; 6 failed; 0 skipped; [ELAPSED]
...
"#]]);
    }
}

// A hash that `setUp` stored compares by its input, whatever its length. So does an address that a
// cheatcode computed there.
#[forgetest_init]
fn symbolic_compares_with_hashes_from_setup(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicSetupHashes.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicSetupHashes is Test {
    bytes32 constant PERMIT_TYPEHASH = keccak256("Permit(address owner,uint256 value)");
    bytes32 constant DOMAIN = bytes32(uint256(5));
    bytes32 constant CODE_HASH = bytes32(uint256(6));

    bytes32 leaf;
    bytes32 indexedLeaf;
    bytes32 digest;
    bytes32 initCodeHash;
    mapping(string => uint256) limits;
    address predicted;

    function setUp() public {
        leaf = keccak256(abi.encodePacked(address(0xA11CE), uint256(100)));
        indexedLeaf = keccak256(abi.encodePacked(uint256(7), address(0xA11CE), uint256(100)));
        digest = permitDigest(address(0xA11CE), 100);
        initCodeHash = keccak256(initCode(address(0xA11CE)));
        limits["daily"] = 5;
        predicted = vm.computeCreate2Address(bytes32(uint256(2)), CODE_HASH, address(this));
    }

    function permitDigest(address owner, uint256 value) internal pure returns (bytes32) {
        bytes32 structHash = keccak256(abi.encode(PERMIT_TYPEHASH, owner, value));
        return keccak256(abi.encodePacked("\x19\x01", DOMAIN, structHash));
    }

    function initCode(address owner) internal pure returns (bytes memory) {
        return abi.encodePacked(new bytes(2000), abi.encode(owner));
    }

    function checkLeaf(address user, uint256 amount) public view {
        require(keccak256(abi.encodePacked(user, amount)) == leaf);
        assert(user == address(0xA11CE) && amount == 100);
    }

    function checkIndexedLeaf(uint256 index, address user, uint256 amount) public view {
        require(keccak256(abi.encodePacked(index, user, amount)) == indexedLeaf);
        assert(index == 7 && user == address(0xA11CE) && amount == 100);
    }

    function checkDigest(address owner, uint256 value) public view {
        require(permitDigest(owner, value) == digest);
        assert(owner == address(0xA11CE) && value == 100);
    }

    function checkInitCode(address owner) public view {
        require(keccak256(initCode(owner)) == initCodeHash);
        assert(owner == address(0xA11CE));
    }

    function checkLeafHasNoMatch(address user, uint256 amount) public view {
        assert(keccak256(abi.encodePacked(user, amount)) != leaf);
    }

    function checkLimit(bytes5 name) public view {
        string memory key = string(abi.encodePacked(name));
        assert(limits[key] != 5);
    }

    function checkPredicted(bytes32 salt) public view {
        bytes32 hash = keccak256(abi.encodePacked(hex"ff", address(this), salt, CODE_HASH));
        require(address(uint160(uint256(hash))) == predicted);
        assert(salt == bytes32(uint256(2)));
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicSetupHashes")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 7 tests for test/SymbolicSetupHashes.t.sol:SymbolicSetupHashes
[PASS] checkDigest(address,uint256) ([METRICS])
[PASS] checkIndexedLeaf(uint256,address,uint256) ([METRICS])
[PASS] checkInitCode(address) ([METRICS])
[PASS] checkLeaf(address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkLeafHasNoMatch(address,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkLimit(bytes5) ([METRICS])
[PASS] checkPredicted(bytes32) ([METRICS])
Suite result: FAILED. 5 passed; 2 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// A comparison with a known hash fixes the input of the other hash, which then is that known one in
// every other comparison too. Where only the solver finds the input of another hash, the two are
// still equal.
#[forgetest_init]
fn symbolic_hashes_with_fixed_input_are_known(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicFixedHashInput.t.sol",
        r#"
contract SymbolicFixedHashInput {
    uint256 count;
    mapping(uint256 => uint256) shares;

    function hash(uint256 value) internal pure returns (bytes32) {
        return keccak256(abi.encode(value));
    }

    function wallet(bytes32 salt) internal view returns (address) {
        bytes32 codeHash = bytes32(uint256(6));
        return address(
            uint160(
                uint256(keccak256(abi.encodePacked(bytes1(0xff), address(this), salt, codeHash)))
            )
        );
    }

    function checkHash(uint256 value, bytes32 other) public pure {
        require(other != hash(5));
        if (hash(value) == hash(5)) assert(other != hash(value));
    }

    function checkInput(uint256 value, bytes32 other) public pure {
        if (value != 5) return;
        require(other != hash(5));
        assert(other != hash(value));
    }

    function checkWallet(bytes32 salt, address other) public view {
        require(other != wallet(0));
        if (wallet(salt) == wallet(0)) assert(other != wallet(salt));
    }

    // The path fixes the nonce byte by byte.
    function checkNonce(uint96 nonce, address other) public view {
        bytes32 salt = keccak256(abi.encode(nonce));
        require(other != wallet(hash(7)));
        if (salt == hash(7)) assert(other != wallet(salt));
    }

    // The wallet of this owner is elsewhere.
    function checkOwner(address owner) public view {
        address predicted = wallet(keccak256(abi.encode(owner)));
        assert(predicted != address(uint160(0x123456789012345678901234567890)) || owner != address(5));
    }

    // The run knows the hash behind this address as the slot of `shares[5]`.
    function checkAccount(uint256 id) public pure {
        address account = address(uint160(uint256(keccak256(abi.encode(id, 1)))));
        assert((account == 0xf1c9013E9589d260bDe6380Aba3cA7E09E4df40C) == (id == 5));
    }

    // Fails for the hash of 5.
    function checkOther(uint256 value, bytes32 other) public pure {
        if (hash(value) == hash(5)) assert(other != hash(value));
    }

    function checkProduct(uint256 value, uint256 factor) public pure {
        if (value == 5 && factor < 100 && factor * 3 == 15) assert(hash(factor) >= hash(value));
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicFixedHashInput"))).failure().stdout_eq(
        str![[r#"
...
Ran 8 tests for test/SymbolicFixedHashInput.t.sol:SymbolicFixedHashInput
[PASS] checkAccount(uint256) ([METRICS])
[PASS] checkHash(uint256,bytes32) ([METRICS])
[PASS] checkInput(uint256,bytes32) ([METRICS])
[PASS] checkNonce(uint96,address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[5, 0x036b6384b5eca791c62761152d0c79bb0604c104a5fb6f4eb0703f3154bb3db0]] checkOther(uint256,bytes32) ([METRICS])
[PASS] checkOwner(address) ([METRICS])
[PASS] checkProduct(uint256,uint256) ([METRICS])
[PASS] checkWallet(bytes32,address) ([METRICS])
Suite result: FAILED. 7 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]],
    );
}
