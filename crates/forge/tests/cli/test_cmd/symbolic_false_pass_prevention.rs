use super::symbolic_helpers::{assert_symbolic_witness, json_test_result};
use anvil::{NodeConfig, spawn};
use foundry_test_utils::{forgetest_init, str, util::OutputExt};
use serde_json::Value;

#[forgetest_init]
fn symbolic_false_pass_prevention(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicFalsePassPrevention.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicFalsePassPrevention is Test {
    function checkConcreteAddmodMulmodUseUnboundedIntermediate() public pure {
        uint256 max = type(uint256).max;
        uint256 addResult;
        uint256 mulResult;

        assembly {
            addResult := addmod(max, 1, max)
            mulResult := mulmod(shl(255, 1), 2, max)
        }

        assert(addResult == 1);
        assert(mulResult == 1);
    }

    function checkSymbolicAddmodFailsClosed(uint256 a) public {
        vm.assume(a == type(uint256).max);

        uint256 result;
        assembly {
            result := addmod(a, 1, not(0))
        }

        assert(result == 0);
    }

    function checkSymbolicMulmodFailsClosed(uint256 a) public {
        vm.assume(a == (uint256(1) << 255));

        uint256 result;
        assembly {
            result := mulmod(a, 2, not(0))
        }

        assert(result == 0);
    }

    function checkKzgPrecompileInvalidWitnessCounterexample(bytes32 z) public {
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

    function checkBn254AddPrecompileFailsClosed(uint256 x) public view {
        (bool ok,) = address(0x06).staticcall(abi.encode(x, uint256(0), uint256(0), uint256(0)));
        assert(ok);
    }

    function checkBn254MulPrecompileFailsClosed(uint256 x) public view {
        (bool ok,) = address(0x07).staticcall(abi.encode(x, uint256(0), uint256(0)));
        assert(ok);
    }

    function checkBn254PairingPrecompileFailsClosed(uint256 x) public view {
        bytes memory input = new bytes(192);
        assembly {
            mstore(add(input, 32), x)
        }
        (bool ok,) = address(0x08).staticcall(input);
        assert(ok);
    }

    function checkBlake2fFinalFlagFailsClosed(uint8 flag) public {
        vm.assume(flag > 1);
        bytes memory input = new bytes(213);
        input[212] = bytes1(flag);

        (bool ok,) = address(0x09).staticcall(input);
        assert(ok);
    }

    function checkSetEvmVersionFailsClosed() public {
        vm.setEvmVersion("london");
    }

    function checkGetEvmVersionFailsClosed() public view {
        assertEq(vm.getEvmVersion(), "cancun");
    }

    function checkExpectSafeMemoryFailsClosed() public {
        vm.expectSafeMemory(0x80, 0xA0);
    }

    function checkExpectSafeMemoryCallFailsClosed() public {
        vm.expectSafeMemoryCall(0x80, 0xA0);
    }

    function checkStopExpectSafeMemoryFailsClosed() public {
        vm.stopExpectSafeMemory();
    }

    function checkLastCallGasFailsClosed() public view {
        Vm.Gas memory gas = vm.lastCallGas();
        assert(gas.gasTotalUsed == 0);
    }

    function checkLastFrameGasFailsClosed() public view {
        (bool success, bytes memory data) = address(vm).staticcall(abi.encodeWithSignature("lastFrameGas()"));
        assert(success && data.length != 0);
    }

    function checkSnapshotGasLastCallFailsClosed() public {
        uint256 gasUsed = vm.snapshotGasLastCall("name");
        assert(gasUsed == 0);
    }

    function checkSnapshotGasLastFrameFailsClosed() public {
        (bool success, bytes memory data) =
            address(vm).call(abi.encodeWithSignature("snapshotGasLastFrame(string)", "name"));
        assert(success && data.length != 0);
    }

    function checkStopSnapshotGasFailsClosed() public {
        uint256 gasUsed = vm.stopSnapshotGas();
        assert(gasUsed == 0);
    }
}
"#,
    );

    let stdout = assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-contract",
        "SymbolicFalsePassPrevention",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 18 tests for test/SymbolicFalsePassPrevention.t.sol:SymbolicFalsePassPrevention
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic blake2f precompile final flag not modeled] checkBlake2fFinalFlagFailsClosed(uint8) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic bn254 precompile validity not modeled] checkBn254AddPrecompileFailsClosed(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic bn254 precompile validity not modeled] checkBn254MulPrecompileFailsClosed(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic bn254 precompile validity not modeled] checkBn254PairingPrecompileFailsClosed(uint256) ([METRICS])
[PASS] checkConcreteAddmodMulmodUseUnboundedIntermediate() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.expectSafeMemoryCall not modeled] checkExpectSafeMemoryCallFailsClosed() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.expectSafeMemory not modeled] checkExpectSafeMemoryFailsClosed() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.getEvmVersion not modeled] checkGetEvmVersionFailsClosed() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkKzgPrecompileInvalidWitnessCounterexample(bytes32) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.lastCallGas not modeled] checkLastCallGasFailsClosed() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.lastFrameGas not modeled] checkLastFrameGasFailsClosed() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.setEvmVersion not modeled] checkSetEvmVersionFailsClosed() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.snapshotGasLastCall not modeled] checkSnapshotGasLastCallFailsClosed() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.snapshotGasLastFrame not modeled] checkSnapshotGasLastFrameFailsClosed() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.stopExpectSafeMemory not modeled] checkStopExpectSafeMemoryFailsClosed() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.stopSnapshotGas not modeled] checkStopSnapshotGasFailsClosed() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSymbolicAddmodFailsClosed(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSymbolicMulmodFailsClosed(uint256) ([METRICS])
Suite result: FAILED. 1 passed; 17 failed; 0 skipped; [ELAPSED]
...
"#]])
    .get_output()
    .stdout_lossy();

    assert!(!stdout.contains("symbolic KZG point-evaluation precompile"), "{stdout}");
}

// A merged ternary must keep both arms: each failing check below is only violated on one arm.
#[forgetest_init]
fn merged_ternary_keeps_both_arms(prj: _, cmd: _) {
    prj.add_test(
        "MergedTernary.t.sol",
        r#"
import "forge-std/Test.sol";

contract MergedTernary is Test {
    function checkTernaryTakenArm(bool c, uint256 a, uint256 b) public pure {
        uint256 r = c ? a : b;
        assert(!c || r != 7);
    }

    function checkTernaryFallthroughArm(bool c, uint256 a, uint256 b) public pure {
        uint256 r = c ? a : b;
        assert(c || r != 7);
    }

    /// forge-config: default.symbolic.max_paths = 1
    function checkTernaryPicksAnArm(bool c, uint256 a, uint256 b) public pure {
        uint256 r = c ? a : b;
        assert(c ? r == a : r == b);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(["test", "--symbolic", "--match-contract", "MergedTernary"]))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 3 tests for test/MergedTernary.t.sol:MergedTernary
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkTernaryFallthroughArm(bool,uint256,uint256) ([METRICS])
[PASS] checkTernaryPicksAnArm(bool,uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkTernaryTakenArm(bool,uint256,uint256) ([METRICS])
...
"#]]);
}

// Merged `&&` and `||` must keep the outcomes decided by either operand.
#[forgetest_init]
fn merged_short_circuit_keeps_both_arms(prj: _, cmd: _) {
    prj.add_test(
        "MergedShortCircuit.t.sol",
        r#"
import "forge-std/Test.sol";

contract MergedShortCircuit is Test {
    function checkAndFirstOperandDecides(uint48 since, uint48 time) public pure {
        bool ok = since != 0 && since <= time;
        assert(ok || since != 0);
    }

    function checkAndSecondOperandDecides(uint48 since, uint48 time) public pure {
        bool ok = since != 0 && since <= time;
        assert(ok || since == 0);
    }

    /// forge-config: default.symbolic.max_paths = 2
    function checkAndHolds(uint48 since, uint48 time) public pure {
        bool ok = since != 0 && since <= time;
        if (ok) {
            assert(since != 0);
            assert(since <= time);
        } else {
            assert(since == 0 || since > time);
        }
    }

    function checkOrFirstOperandDecides(uint256 a, uint256 b) public pure {
        bool ok = a < 10 || b > 20;
        assert(!ok || a >= 10);
    }

    function checkOrSecondOperandDecides(uint256 a, uint256 b) public pure {
        bool ok = a < 10 || b > 20;
        assert(!ok || a < 10);
    }

    /// forge-config: default.symbolic.max_paths = 2
    function checkOrHolds(uint256 a, uint256 b) public pure {
        bool ok = a < 10 || b > 20;
        if (ok) {
            assert(a < 10 || b > 20);
        } else {
            assert(a >= 10);
            assert(b <= 20);
        }
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--match-contract",
        "MergedShortCircuit",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 6 tests for test/MergedShortCircuit.t.sol:MergedShortCircuit
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkAndFirstOperandDecides(uint48,uint48) ([METRICS])
[PASS] checkAndHolds(uint48,uint48) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkAndSecondOperandDecides(uint48,uint48) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkOrFirstOperandDecides(uint256,uint256) ([METRICS])
[PASS] checkOrHolds(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkOrSecondOperandDecides(uint256,uint256) ([METRICS])
...
"#]]);
}

// A loop that merges a toggled flag on every iteration must stay exact and bounded: the merged flag
// refers to its previous value twice, so its size as a tree doubles per iteration until merging
// stops and the remaining iterations fork. The flags start from an input bit, since a toggle of a
// constant flag leaves the constants `0` and `1`, which fork.
#[forgetest_init]
fn merged_toggle_loop_stays_bounded(prj: _, cmd: _) {
    prj.add_test(
        "MergedToggleLoop.t.sol",
        r#"
import "forge-std/Test.sol";

contract MergedToggleLoop is Test {
    /// forge-config: default.symbolic.max_paths = 1
    function checkToggledParity(uint256 x) public pure {
        bool p = (x >> 8) & 1 == 1;
        for (uint256 i; i < 8; i++) {
            if ((x >> i) & 1 == 1) p = !p;
        }
        bool parity = (x >> 8) & 1 == 1;
        for (uint256 i; i < 8; i++) {
            parity = parity != ((x >> i) & 1 == 1);
        }
        assert(p == parity);
    }

    /// forge-config: default.symbolic.exploration_order = "dfs"
    /// forge-config: default.symbolic.max_paths = 64
    function checkLongToggle(uint256 x) public pure {
        bool p = (x >> 64) & 1 == 1;
        for (uint256 i; i < 64; i++) {
            if ((x >> i) & 1 == 1) p = !p;
        }
        assert(!p);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(["test", "--symbolic", "--match-contract", "MergedToggleLoop"]))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 2 tests for test/MergedToggleLoop.t.sol:MergedToggleLoop
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkLongToggle(uint256) ([METRICS])
[PASS] checkToggledParity(uint256) ([METRICS])
...
"#]]);
}

// A storage key chosen by a merged ternary must keep replayable counterexamples: each check is
// violated when the key aliases the slot it reads, which replay reproduces, while a violation
// through a nonzero unwritten slot would not replay.
#[forgetest_init]
fn merged_ternary_storage_keys_replay(prj: _, cmd: _) {
    prj.add_test(
        "MergedTernaryKeys.t.sol",
        r#"
import "forge-std/Test.sol";

contract KeyStore {
    mapping(address => uint256) public values;
    mapping(address => mapping(address => uint256)) public allowances;

    function bump(address key) external {
        values[key] += 1;
    }

    function approve(address owner, address spender, uint256 amount) external {
        allowances[owner][spender] = amount;
    }
}

contract MergedTernaryKeys is Test {
    mapping(address => uint256) values;
    mapping(uint256 => uint256) words;
    KeyStore store;

    function setUp() public {
        store = new KeyStore();
    }

    function checkTernaryKeyWrite(bool c, address a, address b, uint256 v) public {
        values[c ? a : b] = v;
        assert(values[a] == 0);
    }

    function checkTernaryKeyRead(bool c, address a, address b, uint256 v) public {
        values[a] = v;
        assert(values[c ? a : b] == 0);
    }

    function checkTernaryKeyBump(bool c, address a, address b) public {
        store.bump(a);
        store.bump(c ? a : b);
        assert(store.values(a) == 1);
    }

    function checkTernaryWordKeyWrite(bool c, uint256 a, uint256 b, uint256 v) public {
        vm.assume(a != b);
        words[c ? a : b] = v;
        assert(words[a] == 0);
    }

    function checkTernaryNestedKeyWrite(bool c, address o, address a, address b, uint256 v) public {
        store.approve(o, c ? a : b, v);
        assert(store.allowances(o, a) == 0);
    }
}
"#,
    );

    let output = cmd
        .args(["test", "--symbolic", "--json", "--match-contract", "MergedTernaryKeys"])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    for signature in [
        "checkTernaryKeyWrite(bool,address,address,uint256)",
        "checkTernaryKeyRead(bool,address,address,uint256)",
        "checkTernaryKeyBump(bool,address,address)",
        "checkTernaryWordKeyWrite(bool,uint256,uint256,uint256)",
        "checkTernaryNestedKeyWrite(bool,address,address,address,uint256)",
    ] {
        let result = json_test_result(&output, signature);
        assert_eq!(result["symbolic"]["status"], "fail_counterexample", "{signature}");
        assert_eq!(result["symbolic"]["replay"]["status"], "confirmed", "{signature}");
    }
}

// A read of an unwritten slot at a key chosen by a merged ternary must agree with a later read at
// an equal key, both in the test contract and under `setArbitraryStorage`, so these properties
// hold. Reads at different keys may still differ, which the negative control reports with a
// counterexample that replays. A key that is constant on one arm, or that the path pins once a
// merged condition is known, must still read zero from an unwritten slot of the test contract.
#[forgetest_init]
fn merged_ternary_storage_key_reads_agree(prj: _, cmd: _) {
    prj.add_test(
        "MergedKeyReads.t.sol",
        r#"
import "forge-std/Test.sol";

contract ReadStore {
    mapping(address => uint256) public values;
}

contract MergedKeyReads is Test {
    mapping(address => uint256) values;
    mapping(bool => uint256) flags;
    ReadStore store;

    function setUp() public {
        store = new ReadStore();
        vm.setArbitraryStorage(address(store));
    }

    function checkTernaryKeyReadThenRead(bool c, address a, address b) public view {
        uint256 x = values[c ? a : b];
        uint256 y = values[a];
        assert(!c || x == y);
    }

    function checkArbitraryTernaryKeyReadThenRead(bool c, address a, address b) public view {
        uint256 x = store.values(c ? a : b);
        uint256 y = store.values(a);
        assert(!c || x == y);
    }

    function checkArbitraryTernaryKeyReadsDiffer(bool c, address a, address b) public view {
        uint256 x = store.values(c ? a : b);
        uint256 y = store.values(a);
        assert(c || x == y);
    }

    function checkConstantTernaryKeyReadsZero(uint256 x, address a) public view {
        address key = x > 5 ? a : address(0x1234);
        if (x <= 5) assert(values[key] == 0);
    }

    function checkConstantBoolKeyReadsZero(uint256 x, uint256 y) public view {
        bool key = x > 5 ? true : y > 3;
        if (x > 5) assert(flags[key] == 0);
    }

    function checkShortCircuitKeyReadsZero(uint256 s, uint256 t) public view {
        bool key = s != 0 && s <= t;
        if (s == 0) assert(flags[key] == 0);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(["test", "--symbolic", "--match-contract", "MergedKeyReads"]))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 6 tests for test/MergedKeyReads.t.sol:MergedKeyReads
[PASS] checkArbitraryTernaryKeyReadThenRead(bool,address,address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkArbitraryTernaryKeyReadsDiffer(bool,address,address) ([METRICS])
[PASS] checkConstantBoolKeyReadsZero(uint256,uint256) ([METRICS])
[PASS] checkConstantTernaryKeyReadsZero(uint256,address) ([METRICS])
[PASS] checkShortCircuitKeyReadsZero(uint256,uint256) ([METRICS])
[PASS] checkTernaryKeyReadThenRead(bool,address,address) ([METRICS])
...
"#]]);
}

// Every property in the corpus is false. Changes to simplification, normalization, witness search
// and solving must keep finding a replayed counterexample for each of them, with and without the
// optimizer.
#[forgetest_init]
fn symbolic_arithmetic_counterexample_canaries(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicArithmeticCanaries.t.sol",
        include_str!("../../fixtures/SymbolicArithmeticCanaries.t.sol"),
    );
    for optimized in [false, true] {
        prj.update_config(|config| config.optimizer = Some(optimized));
        let output = cmd
            .forge_fuse()
            .args([
                "test",
                "--symbolic",
                "--json",
                "--symbolic-timeout",
                "30",
                "--match-contract",
                "SymbolicArithmeticCanaries",
            ])
            .assert_failure()
            .get_output()
            .stdout
            .clone();
        let json: Value = serde_json::from_slice(&output).expect("forge test --json output");
        let results = json["test/SymbolicArithmeticCanaries.t.sol:SymbolicArithmeticCanaries"]
            ["test_results"]
            .as_object()
            .expect("canary results");
        assert_eq!(results.len(), 54, "optimized={optimized}");
        for (signature, result) in results {
            assert_eq!(
                result["symbolic"]["status"], "fail_counterexample",
                "{signature} optimized={optimized}: {result}"
            );
            assert_eq!(
                result["symbolic"]["replay"]["status"], "confirmed",
                "{signature} optimized={optimized}: {result}"
            );
            // A witness that reverts before the property, such as a division by zero, must not
            // count as a counterexample to it.
            assert_eq!(
                result["reason"], "panic: assertion failed (0x01)",
                "{signature} optimized={optimized}: {result}"
            );
        }
    }
}

// Under `legacy_assertions`, Forge also calls the test contract's `failed()`, so a path where it
// returns true fails, whatever code answers the call.
#[forgetest_init]
fn symbolic_legacy_assertions_check_failed(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicLegacyAssertions.t.sol",
        r#"
import "forge-std/Test.sol";

/// forge-config: default.legacy_assertions = true
contract SymbolicLegacyFailedFlag {
    address owner;
    bool public failed;

    function checkFailedFlag(uint256 x) public {
        if (x == 7) failed = true;
    }
}

/// forge-config: default.legacy_assertions = true
contract SymbolicLegacyNoFailed {
    uint256 public count;

    function checkNoFailed(uint256 x) public {
        count = x;
    }
}

/// forge-config: default.legacy_assertions = true
contract SymbolicLegacyForgeStd is Test {
    function checkForgeStd(uint256 x) public pure {
        assertTrue(x == x);
    }
}

/// forge-config: default.legacy_assertions = true
contract SymbolicLegacyFailedFunction {
    bool flag;

    function failed() public view returns (bool) {
        return flag;
    }

    function checkFailedFunction(uint256 x) public {
        if (x == 7) flag = true;
    }
}

contract SymbolicLegacyPrivateFailedBase {
    bool private failed;
}

/// forge-config: default.legacy_assertions = true
contract SymbolicLegacyPrivateFailed is SymbolicLegacyPrivateFailedBase {
    bool other;

    function failed() public view returns (bool) {
        return other;
    }

    function checkPrivateFailed(uint256 x) public {
        if (x == 7) other = true;
    }
}

/// forge-config: default.legacy_assertions = true
contract SymbolicLegacyUnderscoreFailed {
    bool _failed;
    bool other;

    function failed() public view returns (bool) {
        return other;
    }

    function checkUnderscoreFailed(uint256 x) public {
        if (x == 7) other = true;
    }
}

/// forge-config: default.legacy_assertions = true
contract SymbolicLegacyFallback {
    uint256 flag;

    function checkFallback(uint256 x) public {
        if (x == 7) flag = 1;
    }

    fallback() external {
        assembly {
            mstore(0, sload(flag.slot))
            return(0, 32)
        }
    }
}

/// forge-config: default.legacy_assertions = true
contract SymbolicLegacyAssertionsInvariant is Test {
    uint256 public count;

    function setUp() public {
        targetContract(address(this));
        targetSender(address(this));
    }

    function step() external {
        count++;
    }

    /// forge-config: default.symbolic.invariant_depth = 1
    /// forge-config: default.invariant.runs = 1
    /// forge-config: default.invariant.depth = 1
    function invariant_countBelowTwo() public view {
        assertLt(count, 2);
    }
}

/// forge-config: default.legacy_assertions = true
contract SymbolicLegacyRevertingFailed {
    function failed() public pure returns (bool) {
        revert();
    }

    function checkRevertingFailed(uint256 x) public pure {}
}

/// forge-config: default.legacy_assertions = true
contract SymbolicLegacyShortFailed {
    function checkShortFailed(uint256 x) public pure {}

    fallback() external {
        assembly {
            mstore(0, 1)
            return(0, 31)
        }
    }
}

/// forge-config: default.legacy_assertions = true
contract SymbolicLegacySetUpState {
    bool ready;

    function setUp() public {
        ready = true;
    }

    function failed() public view returns (bool) {
        return !ready;
    }

    function checkSetUpState(uint256 x) public pure {}
}

/// forge-config: default.legacy_assertions = true
contract SymbolicLegacyRolledBlock {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function failed() public view returns (bool) {
        return block.number < 10;
    }

    function checkRolledBlock(uint256 x) public {
        vm.roll(10);
    }
}

/// forge-config: default.legacy_assertions = true
/// forge-config: default.allow_internal_expect_revert = true
contract SymbolicLegacyExpectedRevert {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    bool ok;

    function failed() public view returns (bool) {
        return !ok;
    }

    function checkExpectedRevert(uint256 x) public {
        vm.expectRevert();
        ok = true;
        revert();
    }
}

/// forge-config: default.legacy_assertions = true
contract SymbolicLegacyAssertingFailed {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function failed() public pure returns (bool) {
        vm.assertTrue(false);
        return true;
    }

    function checkAssertingFailed(uint256 x) public pure {}
}

/// forge-config: default.legacy_assertions = true
contract SymbolicLegacyReadState {
    bool initialized;
    uint256 sink;

    function setUp() public {
        initialized = true;
    }

    function failed() public view returns (bool) {
        return !initialized;
    }

    function checkReadState(uint256 x) public {
        sink = initialized ? 1 : 2;
    }
}

/// forge-config: default.legacy_assertions = true
contract SymbolicLegacyRestoredState {
    bool initialized;

    function setUp() public {
        initialized = true;
    }

    function failed() public view returns (bool) {
        return !initialized;
    }

    function checkRestoredState(uint256 x) public {
        initialized = false;
        initialized = true;
    }
}

/// forge-config: default.legacy_assertions = true
contract SymbolicLegacyPrank {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function who() external view returns (address) {
        return msg.sender;
    }

    function failed() public view returns (bool) {
        return this.who() == address(this);
    }

    function checkPrank(uint256 x) public {
        vm.startPrank(address(0xA11CE));
    }
}

/// forge-config: default.legacy_assertions = true
contract SymbolicLegacyMockCall {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function flag() external pure returns (bool) {
        return true;
    }

    function failed() public view returns (bool) {
        return this.flag();
    }

    function checkMockCall(uint256 x) public {
        vm.mockCall(address(this), abi.encodeCall(this.flag, ()), abi.encode(false));
    }
}

/// forge-config: default.legacy_assertions = true
contract SymbolicLegacyExpectCall {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function ping() external pure {}

    function failed() public view returns (bool) {
        this.ping();
        return true;
    }

    function checkExpectCall(uint256 x) public {
        vm.expectCall(address(this), abi.encodeCall(this.ping, ()), 1);
        this.ping();
    }
}

/// forge-config: default.legacy_assertions = true
contract SymbolicLegacyRecordedLogs {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function failed() public returns (bool) {
        return vm.getRecordedLogs().length == 0;
    }

    function checkRecordedLogs(uint256 x) public {
        vm.recordLogs();
    }
}

/// forge-config: default.legacy_assertions = true
contract SymbolicLegacyAssumedLogs {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    event E();

    function failed() public returns (bool) {
        vm.assume(vm.getRecordedLogs().length == 0);
        return true;
    }

    function checkAssumedLogs(uint256 x) public {
        vm.recordLogs();
        emit E();
    }
}

/// forge-config: default.legacy_assertions = true
contract SymbolicLegacyAssumedCode {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function setUp() public {
        vm.etch(address(0xBEEF), hex"00");
    }

    function failed() public view returns (bool) {
        vm.assume(address(0xBEEF).code.length == 0);
        return true;
    }

    function checkAssumedCode(uint256 x) public pure {}
}

/// forge-config: default.legacy_assertions = true
contract SymbolicLegacyAccesses {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    address t;

    function failed() public returns (bool) {
        (bytes32[] memory reads,) = vm.accesses(t);
        return reads.length == 0;
    }

    function checkAccesses(uint256 a) public {
        vm.assume(a == uint160(address(this)));
        vm.record();
        t = address(uint160(a));
    }
}

/// forge-config: default.legacy_assertions = true
contract SymbolicLegacySetUpPrank is Test {
    function setUp() public {
        vm.startPrank(address(0xA11CE));
    }

    function checkSetUpPrank(uint256 x) public pure {
        assertTrue(x == x);
    }
}

/// forge-config: default.legacy_assertions = true
contract SymbolicLegacyCall {
    function flag() external pure returns (bool) {
        return false;
    }

    function failed() public view returns (bool) {
        return this.flag();
    }

    function checkCall(uint256 x) public pure {}
}

/// forge-config: default.legacy_assertions = true
contract SymbolicLegacyConsoleCall {
    address constant CONSOLE = 0x000000000000000000636F6e736F6c652e6c6f67;

    bool ready;

    function failed() public returns (bool) {
        if (!ready) return false;
        (bool ok,) =
            CONSOLE.call{value: address(this).balance + 1}(abi.encodeWithSignature("log()"));
        return !ok;
    }

    function checkConsoleCall(uint256 x) public {
        ready = true;
    }
}

contract SymbolicNoLegacyAssertions {
    bool public failed;

    function checkFailedFlag(uint256 x) public {
        if (x == 7) failed = true;
    }
}
"#,
    );

    for (contract, passes, output) in [
        (
            "SymbolicLegacyFailedFlag",
            false,
            str![[r#"
...
[FAIL; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkFailedFlag(uint256) ([METRICS])
...
"#]],
        ),
        (
            "SymbolicLegacyNoFailed",
            true,
            str![[r#"
...
[PASS] checkNoFailed(uint256) ([METRICS])
...
"#]],
        ),
        (
            "SymbolicLegacyForgeStd",
            true,
            str![[r#"
...
[PASS] checkForgeStd(uint256) ([METRICS])
...
"#]],
        ),
        (
            "SymbolicLegacyFailedFunction",
            false,
            str![[r#"
...
[FAIL; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkFailedFunction(uint256) ([METRICS])
...
"#]],
        ),
        (
            "SymbolicLegacyPrivateFailed",
            false,
            str![[r#"
...
[FAIL; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkPrivateFailed(uint256) ([METRICS])
...
"#]],
        ),
        (
            "SymbolicLegacyUnderscoreFailed",
            false,
            str![[r#"
...
[FAIL; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkUnderscoreFailed(uint256) ([METRICS])
...
"#]],
        ),
        (
            "SymbolicLegacyFallback",
            false,
            str![[r#"
...
[FAIL; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkFallback(uint256) ([METRICS])
...
"#]],
        ),
        (
            "SymbolicLegacyRevertingFailed",
            true,
            str![[r#"
...
[PASS] checkRevertingFailed(uint256) ([METRICS])
...
"#]],
        ),
        (
            "SymbolicLegacyShortFailed",
            true,
            str![[r#"
...
[PASS] checkShortFailed(uint256) ([METRICS])
...
"#]],
        ),
        (
            "SymbolicLegacySetUpState",
            false,
            str![[r#"
...
[FAIL; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSetUpState(uint256) ([METRICS])
...
"#]],
        ),
        (
            "SymbolicLegacyRolledBlock",
            false,
            str![[r#"
...
[FAIL; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkRolledBlock(uint256) ([METRICS])
...
"#]],
        ),
        (
            "SymbolicLegacyExpectedRevert",
            false,
            str![[r#"
...
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: legacy_assertions failed() after an expected test revert] checkExpectedRevert(uint256) ([METRICS])
...
"#]],
        ),
        (
            "SymbolicLegacyAssertingFailed",
            true,
            str![[r#"
...
[PASS] checkAssertingFailed(uint256) ([METRICS])
...
"#]],
        ),
        (
            "SymbolicLegacyReadState",
            false,
            str![[r#"
...
[FAIL; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkReadState(uint256) ([METRICS])
...
"#]],
        ),
        (
            "SymbolicLegacyRestoredState",
            false,
            str![[r#"
...
[FAIL; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkRestoredState(uint256) ([METRICS])
...
"#]],
        ),
        (
            "SymbolicLegacyPrank",
            false,
            str![[r#"
...
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: legacy_assertions failed() call] checkPrank(uint256) ([METRICS])
...
"#]],
        ),
        (
            "SymbolicLegacyMockCall",
            false,
            str![[r#"
...
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: legacy_assertions failed() call] checkMockCall(uint256) ([METRICS])
...
"#]],
        ),
        (
            "SymbolicLegacyExpectCall",
            false,
            str![[r#"
...
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: legacy_assertions failed() call] checkExpectCall(uint256) ([METRICS])
...
"#]],
        ),
        (
            "SymbolicLegacyRecordedLogs",
            false,
            str![[r#"
...
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: legacy_assertions failed() touches state Forge does not give it] checkRecordedLogs(uint256) ([METRICS])
...
"#]],
        ),
        (
            "SymbolicLegacyAssumedLogs",
            false,
            str![[r#"
...
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: legacy_assertions failed() touches state Forge does not give it] checkAssumedLogs(uint256) ([METRICS])
...
"#]],
        ),
        (
            "SymbolicLegacyAssumedCode",
            false,
            str![[r#"
...
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: legacy_assertions failed() touches state Forge does not give it] checkAssumedCode(uint256) ([METRICS])
...
"#]],
        ),
        (
            "SymbolicLegacyAccesses",
            false,
            str![[r#"
...
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: legacy_assertions failed() touches state Forge does not give it] checkAccesses(uint256) ([METRICS])
...
"#]],
        ),
        (
            "SymbolicLegacySetUpPrank",
            true,
            str![[r#"
...
[PASS] checkSetUpPrank(uint256) ([METRICS])
...
"#]],
        ),
        (
            "SymbolicLegacyCall",
            false,
            str![[r#"
...
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: legacy_assertions failed() call] checkCall(uint256) ([METRICS])
...
"#]],
        ),
        (
            "SymbolicLegacyConsoleCall",
            false,
            str![[r#"
...
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: legacy_assertions failed() call] checkConsoleCall(uint256) ([METRICS])
...
"#]],
        ),
        (
            "SymbolicNoLegacyAssertions",
            true,
            str![[r#"
...
[PASS] checkFailedFlag(uint256) ([METRICS])
...
"#]],
        ),
    ] {
        let assert = assert_symbolic_witness(cmd.forge_fuse().args([
            "test",
            "--symbolic",
            "--match-contract",
            &format!("^{contract}$"),
        ]));
        let assert = if passes { assert.success() } else { assert.failure() };
        assert.stdout_eq(output);
    }

    let output = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--json",
            "--match-contract",
            "SymbolicLegacyAssertionsInvariant",
        ])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "invariant_countBelowTwo()");
    assert_eq!(result["symbolic"]["status"], "incomplete");
}

// On a fork, Forge calls `failed()` on a state without the fork, which neither reads the fork's
// block hashes nor sees the environment overrides set on it.
#[forgetest_init]
async fn symbolic_legacy_assertions_failed_on_fork(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test()).await;
    api.evm_mine(None).await.unwrap();
    prj.add_test(
        "SymbolicLegacyFork.t.sol",
        r#"
import {Vm} from "forge-std/Vm.sol";

/// forge-config: default.legacy_assertions = true
contract SymbolicLegacyForkBlobhash {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    bool ready;

    function setUp() public {
        bytes32[] memory hashes = new bytes32[](1);
        hashes[0] = bytes32(uint256(1));
        vm.blobhashes(hashes);
    }

    function failed() public view returns (bool) {
        return ready && blobhash(0) == bytes32(0);
    }

    function checkBlobhash() public {
        ready = true;
    }
}

/// forge-config: default.legacy_assertions = true
contract SymbolicLegacyForkBlockhash {
    bytes32 forkHash;

    function failed() public view returns (bool) {
        return forkHash != 0 && blockhash(block.number - 1) != forkHash;
    }

    function checkBlockhash() public {
        forkHash = blockhash(block.number - 1);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args([
        "test",
        "--symbolic",
        "--fork-url",
        &handle.http_endpoint(),
        "--match-contract",
        "SymbolicLegacyFork",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: legacy_assertions failed() touches state Forge does not give it] checkBlobhash() (block: 1) ([METRICS])
...
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: legacy_assertions failed() touches state Forge does not give it] checkBlockhash() (block: 1) ([METRICS])
...
"#]]);
}

// String arguments cover every well-formed UTF-8 string, as Forge generates them, and no other.
// `createString` returns arbitrary bytes.
#[forgetest_init]
fn symbolic_string_args_cover_utf8(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicUtf8Strings.t.sol",
        r#"
interface Svm {
    function createString(uint256 len, string calldata name) external returns (string memory);
}

contract SymbolicUtf8Strings {
    function checkCreateStringNonAscii() public {
        string memory s = Svm(0xF3993A62377BCd56AE39D773740A5390411E8BC9).createString(1, "s");
        assert(uint8(bytes(s)[0]) < 0x80);
    }

    /// forge-config: default.symbolic.dynamic_lengths = { s = [2] }
    function checkNonAscii(string memory s) public pure {
        assert(uint8(bytes(s)[0]) < 0x80);
    }

    /// forge-config: default.symbolic.dynamic_lengths = { s = [4] }
    function checkWellFormed(string memory s) public pure {
        bytes memory b = bytes(s);
        // Invalid lead bytes, a lead without room for its continuation, a surrogate, and an
        // overlong encoding.
        assert(uint8(b[0]) != 0xc0 && uint8(b[0]) != 0xff);
        assert(uint8(b[3]) < 0xc2 || uint8(b[3]) > 0xf4);
        assert(uint8(b[0]) != 0xed || uint8(b[1]) < 0xa0);
        assert(uint8(b[0]) != 0xe0 || uint8(b[1]) >= 0xa0);
    }

    /// forge-config: default.symbolic.dynamic_lengths = { s = [2] }
    function checkAssertionMessage(string memory s) public pure {
        require(uint8(bytes(s)[0]) >= 0x80);
        if (uint8(bytes(s)[0]) >= 0xd0) revert(string.concat("assertion failed: ", s));
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(["test", "--symbolic", "--match-contract", "SymbolicUtf8Strings"]))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 4 tests for test/SymbolicUtf8Strings.t.sol:SymbolicUtf8Strings
[FAIL: assertion failed: [..]; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkAssertionMessage(string) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkCreateStringNonAscii() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkNonAscii(string) ([METRICS])
[PASS] checkWellFormed(string) ([METRICS])
...
"#]]);
}
