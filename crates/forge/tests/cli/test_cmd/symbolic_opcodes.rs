use foundry_test_utils::{forgetest_init, str, util::OutputExt};

use super::symbolic_helpers::assert_symbolic_witness;

#[forgetest_init]
fn symbolic_opcode_byte_and_signextend_accept_symbolic_index(prj: _, cmd: _) {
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

    let stdout =
        assert_symbolic_witness(cmd.args(["test", "--symbolic", "--match-test", "checkSymbolic"]))
            .success()
            .stdout_eq(str![[r#"
...
Ran 2 tests for test/SymbolicByteSignextend.t.sol:SymbolicByteSignextend
[PASS] checkSymbolicByteIndex(uint8) ([METRICS])
[PASS] checkSymbolicSignextendIndex(uint8) ([METRICS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]])
            .get_output()
            .stdout_lossy();

    assert!(!stdout.contains("symbolic BYTE index"), "{stdout}");
    assert!(!stdout.contains("symbolic SIGNEXTEND index"), "{stdout}");
}

#[forgetest_init]
fn symbolic_shift_opcodes_accept_symbolic_amount(prj: _, cmd: _) {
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

    let stdout = assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-test",
        "checkSymbolicShiftAmount",
    ]))
    .success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicShift.t.sol:SymbolicShift
[PASS] checkSymbolicShiftAmount(uint16) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]])
    .get_output()
    .stdout_lossy();

    assert!(!stdout.contains("symbolic shift amount"), "{stdout}");
}

#[forgetest_init]
fn symbolic_clz_opcode(prj: _, cmd: _) {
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

    assert_symbolic_witness(cmd.args(["test", "--symbolic", "--match-test", "checkClz(Witness)?\\("]))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 2 tests for test/SymbolicClz.t.sol:SymbolicClz
[PASS] checkClz(uint256) ([METRICS])
[FAIL: assertion failed; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkClzWitness(uint256) ([METRICS])
Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);

    // CLZ is an Osaka opcode, so earlier forks halt on it.
    cmd.forge_fuse();
    assert_symbolic_witness(cmd.args([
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
}

#[forgetest_init]
fn symbolic_exp_accepts_larger_bounded_symbolic_base(prj: _, cmd: _) {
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

    let stdout = assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-test",
        "checkSymbolicExpBase",
    ]))
    .success()
    .stdout_eq(str![[r#"
...
Ran 3 tests for test/SymbolicExp.t.sol:SymbolicExp
[PASS] checkSymbolicExpBase(uint8) ([METRICS])
[PASS] checkSymbolicExpBasePinnedConstantExponent(uint256) ([METRICS])
[PASS] checkSymbolicExpBasePinnedSymbolicExponent(uint256,uint8) ([METRICS])
Suite result: ok. 3 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]])
    .get_output()
    .stdout_lossy();

    assert!(!stdout.contains("symbolic EXP base"), "{stdout}");
}

#[forgetest_init]
fn symbolic_exp_accepts_bounded_symbolic_exponent(prj: _, cmd: _) {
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

    let stdout = assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-contract",
        "SymbolicExpExponent",
    ]))
    .success()
    .stdout_eq(str![[r#"
...
Ran 2 tests for test/SymbolicExpExponent.t.sol:SymbolicExpExponent
[PASS] checkRequireLeBoundsExponent(uint256) ([METRICS])
[PASS] checkSymbolicExpExponent(uint8) ([METRICS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]])
    .get_output()
    .stdout_lossy();

    assert!(!stdout.contains("symbolic EXP exponent"), "{stdout}");
}

#[forgetest_init]
fn symbolic_exp_accepts_wider_symbolic_exponent_for_concrete_base(prj: _, cmd: _) {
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

    let stdout = assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-test",
        "checkSymbolicExpWideExponent",
    ]))
    .success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicExpWideExponent.t.sol:SymbolicExpWideExponent
[PASS] checkSymbolicExpWideExponent(uint8) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]])
    .get_output()
    .stdout_lossy();

    assert!(!stdout.contains("symbolic EXP exponent"), "{stdout}");
}

// A packed field extracted with shifts, as solar emits it, bounds the exponent through the shift
// width even though the shifted operand has no bound of its own.
#[forgetest_init]
fn symbolic_exp_bounds_exponent_extracted_by_shifts(prj: _, cmd: _) {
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

    let stdout = assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-test",
        "checkShiftedFieldExponent",
    ]))
    .success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicExpShiftedExponent.t.sol:SymbolicExpShiftedExponent
[PASS] checkShiftedFieldExponent(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]])
    .get_output()
    .stdout_lossy();

    assert!(!stdout.contains("symbolic EXP exponent"), "{stdout}");
}

// A power-of-two base turns EXP into a shift, so an unbounded exponent still runs, as in the
// `exp(0x100, offset)` that legacy codegen emits for storage `bytes` writes.
#[forgetest_init]
fn symbolic_exp_power_of_two_base_unbounded_exponent(prj: _, cmd: _) {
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

    let stdout = assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-contract",
        "SymbolicExpPowerOfTwo",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 4 tests for test/SymbolicExpPowerOfTwo.t.sol:SymbolicExpPowerOfTwo
[PASS] checkBytesPush(bytes) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkPow16Witness(uint256) ([METRICS])
[PASS] checkPow256(uint256) ([METRICS])
[PASS] checkPow8(uint256) ([METRICS])
Suite result: FAILED. 3 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]])
    .get_output()
    .stdout_lossy();

    assert!(!stdout.contains("symbolic EXP exponent"), "{stdout}");
}

// The engine does not model gas consumption, so `GAS` / `gasleft()` must fail
// closed instead of returning a concrete max value or a symbolic approximation
// that can produce non-replaying counterexamples.
#[forgetest_init]
fn symbolic_gasleft_reports_unsupported(prj: _, cmd: _) {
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

    assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-test",
        "checkGasLeftIsBounded",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicGasLeftBound.t.sol:SymbolicGasLeftBound
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: GAS/gasleft() not modeled] checkGasLeftIsBounded() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_gas_can_be_used_as_call_operand(prj: _, cmd: _) {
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

    let stdout = assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-test",
        "checkGasOnlyFeedsCall",
    ]))
    .success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicGasCallOperand.t.sol:SymbolicGasCallOperand
[PASS] checkGasOnlyFeedsCall(uint128) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]])
    .get_output()
    .stdout_lossy();

    assert!(!stdout.contains("GAS/gasleft() not modeled"), "{stdout}");
}

#[forgetest_init]
fn symbolic_explicit_call_gas_reports_unsupported(prj: _, cmd: _) {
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

    assert_symbolic_witness(cmd.args(["test", "--symbolic", "--match-test", "check"]))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 7 tests for test/SymbolicExplicitCallGas.t.sol:SymbolicExplicitCallGas
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: explicit CALL gas limit not modeled] checkCallCodeGasComputed(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: explicit CALL gas limit not modeled] checkCallGasOne() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: explicit CALL gas limit not modeled] checkCallGasThirtyTwo() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: explicit CALL gas limit not modeled] checkCallGasZero() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: explicit CALL gas limit not modeled] checkDelegateCallGasSymbolic(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: explicit CALL gas limit not modeled] checkStaticCallGasLarge() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: explicit CALL gas limit not modeled] checkTransferGasCap() ([METRICS])
Suite result: FAILED. 0 passed; 7 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_gas_derived_call_operand_reports_unsupported(prj: _, cmd: _) {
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

    assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-test",
        "checkDerivedGasCallOperand",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicDerivedGasCallOperand.t.sol:SymbolicDerivedGasCallOperand
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: explicit CALL gas limit not modeled] checkDerivedGasCallOperand() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Only the bytes that actually reach the callee matter: the 31 high bytes of a word whose
// low byte depends on `gasleft()` are provably zero, so copying just those into CALL input
// must stay supported.
#[forgetest_init]
fn symbolic_gas_excluded_call_calldata_bytes_supported(prj: _, cmd: _) {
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

    assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-contract",
        "SymbolicGasExcludedCallData",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 2 tests for test/SymbolicGasExcludedCallData.t.sol:SymbolicGasExcludedCallData
[PASS] checkGasExcludedFromCallData() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: GAS/gasleft() not modeled] checkGasIncludedInCallData() ([METRICS])
Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_gas_in_call_calldata_reports_unsupported(prj: _, cmd: _) {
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

    assert_symbolic_witness(cmd.args(["test", "--symbolic", "--match-test", "checkGasInCallData"]))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicGasCallData.t.sol:SymbolicGasCallData
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: GAS/gasleft() not modeled] checkGasInCallData() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_gas_as_call_target_reports_unsupported(prj: _, cmd: _) {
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

    assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-test",
        "checkGasAsCallTarget",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicGasCallTarget.t.sol:SymbolicGasCallTarget
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: GAS/gasleft() not modeled] checkGasAsCallTarget() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_gas_as_call_input_bounds_reports_unsupported(prj: _, cmd: _) {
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

    assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-test",
        "checkGasAsCallInputOffset",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicGasCallInputBounds.t.sol:SymbolicGasCallInputBounds
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: GAS/gasleft() not modeled] checkGasAsCallInputOffset() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Plan-compliant target behavior for the `GAS` / `gasleft()` opcode: any
// symbolic path that branches on `gasleft()` should taint the result as
// Incomplete (Unsupported), because gas is not modeled symbolically and a
// bounded-symbolic approximation produces non-replaying counterexamples.
//
// The contract below has two branches gated by `gasleft()`:
//   - the `low gas` branch is concretely unreachable under any normal forge transaction gas limit;
//   - the `high gas` branch is the only one a concrete replay can ever take.
//
// A correct symbolic engine should refuse to draw conclusions: rather than
// PASS (if it silently treated `gasleft` as always high) or FAIL with a
// non-replaying counterexample (if it lets Z3 pick `gasleft = 50`), it should
// emit a `[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic
// execution feature: GAS/gasleft() not modeled]` result.
#[forgetest_init]
fn symbolic_gasleft_branch_reports_unsupported(prj: _, cmd: _) {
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

    assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-test",
        "checkGasGuardedBranch",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicGasLeftIncomplete.t.sol:SymbolicGasLeftIncomplete
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: GAS/gasleft() not modeled] checkGasGuardedBranch(uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Plan-compliant target behavior for the symbolic Keccak heuristic: any
// result reached on a path whose proof obligation reduces to a Keccak
// property (e.g. `keccak(x) != 0` by uninterpreted-output assumption)
// must surface explicit Keccak/SHA3 vocabulary — either tainted as
// Incomplete or carrying a user-facing warning — because the engine does
// not model SHA3 collision resistance as a real cryptographic proof.
#[forgetest_init]
fn symbolic_keccak_dependent_safe_result_must_taint_incomplete(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicKeccakHeuristic.t.sol",
        r#"
contract SymbolicKeccakHeuristic {
    // The engine treats keccak as an uninterpreted function whose output
    // is never zero by construction, so this assertion holds symbolically.
    // That is a modeling assumption, not a cryptographic proof — the SAFE
    // verdict must surface as Incomplete or carry a Keccak warning.
    function checkKeccakNeverZero(uint256 x) public pure {
        assert(keccak256(abi.encodePacked(x)) != bytes32(0));
    }
}
"#,
    );

    let stdout = assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-test",
        "checkKeccakNeverZero",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicKeccakHeuristic.t.sol:SymbolicKeccakHeuristic
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic Keccak counterexample model did not validate] checkKeccakNeverZero(uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]])
    .get_output()
    .stdout_lossy();

    // Require explicit Keccak/SHA3 vocabulary in the result line; a bare
    // "incomplete" for unrelated reasons (e.g. solver-error) does not
    // satisfy the plan's "heuristic paths are visible, not silently
    // presented as proof-grade" acceptance criterion.
    let lowered = stdout.to_lowercase();
    let has_keccak_signal = lowered.contains("keccak heuristic")
        || lowered.contains("sha3 heuristic")
        || lowered.contains("symbolic keccak")
        || lowered.contains("symbolic sha3")
        || lowered.contains("heuristic keccak");
    assert!(
        has_keccak_signal,
        "expected Keccak-heuristic taint or warning in output, got:\n{stdout}"
    );
}

// A failing path whose only model contradicts the symbolic Keccak heuristic leaves the run
// incomplete without hiding counterexamples that other paths find.
#[forgetest_init]
fn symbolic_keccak_invalid_model_keeps_other_counterexamples(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicKeccakInvalidModel.t.sol",
        r#"
contract SymbolicKeccakInvalidModel {
    // Breadth-first exploration reaches the hash-equality failure before the other one.
    /// forge-config: default.symbolic.exploration_order = "bfs"
    function checkOtherPathFails(string memory s, uint256 x) public pure {
        if (keccak256(bytes(s)) != keccak256("admin")) {
            assert(x != 6);
        } else {
            assert(x != 5);
        }
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-contract",
        "SymbolicKeccakInvalidModel",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicKeccakInvalidModel.t.sol:SymbolicKeccakInvalidModel
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkOtherPathFails(string,uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_amsterdam_opcodes_follow_active_spec(prj: _, cmd: _) {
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

    function setUp() public {
        vm.etch(SLOTNUM, hex"4b5f5260205ff3");
        vm.etch(DUPN, hex"5f355f5f5f5f5f5f5f5f5f5f5f5f5f5f5f5fe6805f5260205ff3");
        vm.etch(SWAPN, hex"5f355f5f5f5f5f5f5f5f5f5f5f5f5f5f5f5f5fe7805f5260205ff3");
        vm.etch(EXCHANGE, hex"5f355f5fe88e505f5260205ff3");
        vm.etch(INVALID_IMMEDIATE, hex"5f5fe65b00");
        vm.etch(JUMP_INTO_IMMEDIATE, hex"600456e65b00");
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

    assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--evm-version",
        "amsterdam",
        "--experimental",
        "--match-test",
        "checkSlotNumber|checkRollSlotTruncatesHighBits|checkStackOpcodes|checkDupnFindsCounterexample|checkImmediateEncoding",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 5 tests for test/SymbolicAmsterdamOpcodes.t.sol:SymbolicAmsterdamOpcodes
[FAIL: assertion failed; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkDupnFindsCounterexample(uint256) ([METRICS])
[PASS] checkImmediateEncoding(uint256) ([METRICS])
[PASS] checkRollSlotTruncatesHighBits(uint256) ([METRICS])
[PASS] checkSlotNumber(uint64) ([METRICS])
[PASS] checkStackOpcodes(uint256) ([METRICS])
Suite result: FAILED. 4 passed; 1 failed; 0 skipped; [ELAPSED]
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
fn symbolic_packed_word_shifted_mask_folds_constant_fields_without_solver(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicPackedWordFields.t.sol",
        r#"
contract SymbolicPackedWordFields {
    function checkPackedFieldFoldsWithoutSolver(uint224 lanes) public pure {
        uint256 word = uint256(
            bytes32(
                abi.encodePacked(
                    uint96(lanes >> 128),
                    uint32(lanes >> 96),
                    uint32(lanes >> 64),
                    uint32(lanes >> 32),
                    uint32(lanes),
                    uint16(2),
                    uint16(1)
                )
            )
        );
        uint256 low = word & type(uint16).max;
        uint256 mid = (word >> 16) & type(uint16).max;
        assert(low == 1);
        assert(mid == 2);

        uint256 sum = 0;
        for (uint256 i = 0; i < mid; ++i) {
            sum += i + 1;
        }
        assert(sum == 3);

        uint256 updated = (word & ~(uint256(type(uint16).max) << 16)) | (uint256(5) << 16);
        assert(((updated >> 16) & type(uint16).max) == 5);
        assert((updated & type(uint16).max) == 1);
    }

    function checkSymbolicPackedFieldPreserved(uint224 lanes, uint16 midIn, uint16 lowIn) public pure {
        uint256 word = (uint256(lanes) << 32) | (uint256(midIn) << 16) | uint256(lowIn);
        assert(((word >> 16) & type(uint16).max) == midIn);
        assert((word & type(uint16).max) == lowIn);
    }

    function checkSymbolicPackedFieldFindsCounterexample(uint224 lanes, uint16 midIn, uint16 lowIn) public pure {
        uint256 word = (uint256(lanes) << 32) | (uint256(midIn) << 16) | uint256(lowIn);
        assert(((word >> 16) & type(uint16).max) != 7);
    }
}
"#,
    );

    let stdout = assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-test",
        "checkPackedFieldFoldsWithoutSolver|checkSymbolicPackedFieldPreserved",
    ]))
    .success()
    .stdout_eq(str![[r#"
...
Ran 2 tests for test/SymbolicPackedWordFields.t.sol:SymbolicPackedWordFields
[PASS] checkPackedFieldFoldsWithoutSolver(uint224) ([METRICS])
[PASS] checkSymbolicPackedFieldPreserved(uint224,uint16,uint16) ([METRICS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]])
    .get_output()
    .stdout_lossy();

    assert!(
        stdout.lines().any(|line| line.contains("checkPackedFieldFoldsWithoutSolver")
            && line.contains("paths: 1,")
            && line.contains("smt: 0,")),
        "expected constant packed middle field to fold without SMT calls:\n{stdout}"
    );
    assert!(
        stdout.lines().any(|line| line.contains("checkSymbolicPackedFieldPreserved")
            && line.contains("paths: 1,")
            && line.contains("smt: 0,")),
        "expected symbolic packed middle field to simplify without SMT calls:\n{stdout}"
    );

    assert_symbolic_witness(cmd.forge_fuse().args([
        "test",
        "--symbolic",
        "--match-test",
        "checkSymbolicPackedFieldFindsCounterexample",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicPackedWordFields.t.sol:SymbolicPackedWordFields
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSymbolicPackedFieldFindsCounterexample(uint224,uint16,uint16) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_or_zero_and_bit_bounds_fold_without_solver(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicBitwiseBoolFolding.t.sol",
        r#"
contract BoolCallee {
    function isNonZero(uint256 x) external pure returns (bool) {
        return x != 0;
    }
}

contract SymbolicBitwiseBoolFolding {
    BoolCallee immutable callee;

    constructor() {
        callee = new BoolCallee();
    }

    function checkCombinedOrZeroImpliesTermZero(uint256 a, uint256 b) public pure {
        if (((a >> 32) | (b >> 32)) != 0) return;
        assert((a >> 32) == 0);
        assert((b >> 32) == 0);
    }

    function checkBoolReturnDecodeDoesNotFork(uint256 x) public view {
        bool ok = callee.isNonZero(x);
        if (x != 0) {
            assert(ok);
        } else {
            assert(!ok);
        }
    }

    function checkBitBoundedComparisonsFold(uint8 a, uint16 b) public pure {
        uint256 wideA = uint256(a);
        uint256 wideB = uint256(b);
        assert(wideA <= 0xff);
        assert(!(wideA > 0xff));
        assert(wideA != 0x100);
        assert(wideB <= 0xffff);
        assert(!(0xffff < wideB));
    }

    function checkOrZeroFindsCounterexample(uint256 a, uint256 b) public pure {
        if (((a >> 32) | (b >> 32)) == 0) return;
        assert((a >> 32) != 0);
    }
}
"#,
    );

    let stdout = assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-test",
        "checkCombinedOrZeroImpliesTermZero|checkBoolReturnDecodeDoesNotFork|checkBitBoundedComparisonsFold",
    ]))
    .success()
    .stdout_eq(str![[r#"
...
Ran 3 tests for test/SymbolicBitwiseBoolFolding.t.sol:SymbolicBitwiseBoolFolding
[PASS] checkBitBoundedComparisonsFold(uint8,uint16) ([METRICS])
[PASS] checkBoolReturnDecodeDoesNotFork(uint256) ([METRICS])
[PASS] checkCombinedOrZeroImpliesTermZero(uint256,uint256) ([METRICS])
Suite result: ok. 3 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]])
    .get_output()
    .stdout_lossy();

    for name in [
        "checkCombinedOrZeroImpliesTermZero",
        "checkBoolReturnDecodeDoesNotFork",
        "checkBitBoundedComparisonsFold",
    ] {
        assert!(
            stdout.lines().any(|line| line.contains(name) && line.contains("smt: 0,")),
            "expected {name} to fold without SMT calls:\n{stdout}"
        );
    }

    assert_symbolic_witness(cmd.forge_fuse().args([
        "test",
        "--symbolic",
        "--match-test",
        "checkOrZeroFindsCounterexample",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicBitwiseBoolFolding.t.sol:SymbolicBitwiseBoolFolding
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkOrZeroFindsCounterexample(uint256,uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}
