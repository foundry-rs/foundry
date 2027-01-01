use super::symbolic_helpers::{
    assert_symbolic, assert_symbolic_witness, json_test_result, symbolic_contract,
    symbolic_contract_json,
};
use alloy_chains::NamedChain;
use alloy_primitives::{Address, B256, U256, bytes};
use anvil::{NodeConfig, spawn};
use foundry_test_utils::{forgetest_init, rpc, snapbox::IntoData, str, util::OutputExt};
use serde_json::{Value, json};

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

    let stdout = assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicFalsePassPrevention")))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 18 tests for test/SymbolicFalsePassPrevention.t.sol:SymbolicFalsePassPrevention
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic blake2f precompile final flag not modeled] checkBlake2fFinalFlagFailsClosed(uint8) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkBn254AddPrecompileFailsClosed(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkBn254MulPrecompileFailsClosed(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkBn254PairingPrecompileFailsClosed(uint256) ([METRICS])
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

// Merged branches, string arguments and a broadcast inherited from `setUp` share one run.
#[forgetest_init]
fn merged_branches_strings_and_setup_broadcast(prj: _, cmd: _) {
    // A merged ternary must keep both arms: each failing check below is only violated on one arm.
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

    // Merged `&&` and `||` must keep the outcomes decided by either operand.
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

    // A read of an unwritten slot at a key chosen by a merged ternary must agree with a later read
    // at an equal key, both in the test contract and under `setArbitraryStorage`, so these
    // properties hold. Reads at different keys may still differ, which the negative control reports
    // with a counterexample that replays. A key that is constant on one arm, or that the path pins
    // once a merged condition is known, must still read zero from an unwritten slot of the test
    // contract.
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

    // String arguments cover every well-formed UTF-8 string, as Forge generates them, and no other.
    // `createString` returns arbitrary bytes.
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

    prj.add_test(
        "SymbolicSetUpBroadcast.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicSetUpBroadcast is Test {
    function setUp() public {
        vm.startBroadcast(address(0xA11CE));
    }

    function who() external view returns (address) {
        return msg.sender;
    }

    function checkCaller(uint256 x) public view {
        assert(this.who() != address(0xA11CE));
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract(
        "^(MergedTernary|MergedShortCircuit|MergedKeyReads|SymbolicUtf8Strings|SymbolicSetUpBroadcast)$",
    )))
    .failure()
    .stdout_eq(
        str![[r#"
...
Ran 3 tests for test/MergedTernary.t.sol:MergedTernary
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkTernaryFallthroughArm(bool,uint256,uint256) ([METRICS])
[PASS] checkTernaryPicksAnArm(bool,uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkTernaryTakenArm(bool,uint256,uint256) ([METRICS])
Ran 6 tests for test/MergedShortCircuit.t.sol:MergedShortCircuit
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkAndFirstOperandDecides(uint48,uint48) ([METRICS])
[PASS] checkAndHolds(uint48,uint48) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkAndSecondOperandDecides(uint48,uint48) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkOrFirstOperandDecides(uint256,uint256) ([METRICS])
[PASS] checkOrHolds(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkOrSecondOperandDecides(uint256,uint256) ([METRICS])
Ran 6 tests for test/MergedKeyReads.t.sol:MergedKeyReads
[PASS] checkArbitraryTernaryKeyReadThenRead(bool,address,address) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkArbitraryTernaryKeyReadsDiffer(bool,address,address) ([METRICS])
[PASS] checkConstantBoolKeyReadsZero(uint256,uint256) ([METRICS])
[PASS] checkConstantTernaryKeyReadsZero(uint256,address) ([METRICS])
[PASS] checkShortCircuitKeyReadsZero(uint256,uint256) ([METRICS])
[PASS] checkTernaryKeyReadThenRead(bool,address,address) ([METRICS])
Ran 4 tests for test/SymbolicUtf8Strings.t.sol:SymbolicUtf8Strings
[FAIL: assertion failed: [..]; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkAssertionMessage(string) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkCreateStringNonAscii() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkNonAscii(string) ([METRICS])
[PASS] checkWellFormed(string) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic broadcast inherited from setUp] checkCaller(uint256) ([METRICS])
...
"#]]
        .unordered(),
    );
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

    assert_symbolic_witness(cmd.args(symbolic_contract("MergedToggleLoop")))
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
        .args(symbolic_contract_json("MergedTernaryKeys"))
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

#[forgetest_init]
fn symbolic_legacy_assertions_check_failed(prj: _, cmd: _) {
    prj.update_config(|config| config.legacy_assertions = true);
    prj.add_test(
        "SymbolicLegacyAssertions.t.sol",
        r#"
import "forge-std/Test.sol";

Vm constant cheats = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

contract FailedFlag {
    address owner;
    bool public failed;
    function checkFailedFlag(uint256 x) public { if (x == 7) failed = true; }
}

/// forge-config: default.legacy_assertions = false
contract NoLegacy {
    bool public failed;
    function checkNoLegacy(uint256 x) public { if (x == 7) failed = true; }
}

contract NoFailed {
    uint256 public count;
    function checkNoFailed(uint256 x) public { count = x; }
}

contract ForgeStd is Test {
    function checkForgeStd(uint256 x) public pure { assertTrue(x == x); }
}

contract SetupPrank is Test {
    function setUp() public { vm.startPrank(address(0xA11CE)); }
    function checkSetupPrank(uint256 x) public pure { assertTrue(x == x); }
}

// The code answering failed() matters, not the names in the storage layout.
contract FailedFunction {
    bool flag;
    function failed() public view returns (bool) { return flag; }
    function checkFailedFunction(uint256 x) public { if (x == 7) flag = true; }
}

contract PrivateFailedBase { bool private failed; }

contract PrivateFailed is PrivateFailedBase {
    bool other;
    function failed() public view returns (bool) { return other; }
    function checkPrivateFailed(uint256 x) public { if (x == 7) other = true; }
}

contract UnderscoreFailed {
    bool _failed;
    bool other;
    function failed() public view returns (bool) { return other; }
    function checkUnderscoreFailed(uint256 x) public { if (x == 7) other = true; }
}

contract Fallback {
    uint256 flag;
    function checkFallback(uint256 x) public { if (x == 7) flag = 1; }
    fallback() external { assembly { mstore(0, sload(flag.slot)) return(0, 32) } }
}

contract ShortFailed {
    function checkShortFailed(uint256) public pure {}
    fallback() external { assembly { mstore(0, 1) return(0, 31) } }
}

contract RevertingFailed {
    function failed() public pure returns (bool) { revert(); }
    function checkRevertingFailed(uint256) public pure {}
}

contract AssertingFailed {
    function failed() public pure returns (bool) { cheats.assertTrue(false); return true; }
    function checkAssertingFailed(uint256) public pure {}
}

contract CaughtAssertion {
    function failed() public pure returns (bool) {
        try cheats.assertTrue(false) { return false; } catch { return true; }
    }
    function checkCaughtAssertion(uint256) public pure {}
}

contract SetupState {
    bool initialized;
    uint256 sink;
    function setUp() public { initialized = true; }
    function failed() public view returns (bool) { return !initialized; }
    function checkSetupState(uint256) public pure {}
    function checkReadState(uint256) public { sink = initialized ? 1 : 2; }
    function checkRestoredState(uint256) public { initialized = false; initialized = true; }
}

contract RolledBlock {
    function failed() public view returns (bool) { return block.number < 10; }
    function checkRolledBlock(uint256) public { cheats.roll(10); }
}

contract LocalBlockhash {
    bool ready;
    function setUp() public { cheats.roll(10); cheats.setBlockhash(5, bytes32(uint256(1))); }
    function failed() public view returns (bool) { return ready && blockhash(5) != bytes32(uint256(1)); }
    function checkLocalBlockhash(uint256) public { ready = true; }
}

/// forge-config: default.allow_internal_expect_revert = true
contract ExpectedRevert {
    bool ok;
    function failed() public view returns (bool) { return !ok; }
    function checkExpectedRevert(uint256) public { cheats.expectRevert(); ok = true; revert(); }
}

contract Prank {
    function who() external view returns (address) { return msg.sender; }
    function failed() public view returns (bool) { return this.who() == address(this); }
    function checkPrank(uint256) public { cheats.startPrank(address(0xA11CE)); }
}

contract LeftOrigin {
    function start() external { cheats.startPrank(address(0xB0B)); }
    function report() external view { this.ping(); }
    function ping() external pure {}
    function failed() public view returns (bool) { return tx.origin == address(0xB0B); }
    function checkLeftOrigin(uint256) public {
        cheats.startPrank(address(this), address(0xB0B));
        this.start();
        cheats.stopPrank();
        this.report();
        assert(tx.origin == address(0xB0B));
    }
}

contract MockCall {
    function flag() external pure returns (bool) { return true; }
    function failed() public view returns (bool) { return this.flag(); }
    function checkMockCall(uint256) public {
        cheats.mockCall(address(this), abi.encodeCall(this.flag, ()), abi.encode(false));
    }
}

contract MockFailed {
    bool public failed;
    function checkMockFailed(uint256) public {
        failed = true;
        cheats.mockCall(address(this), abi.encodeCall(this.failed, ()), abi.encode(false));
    }
}

contract ExpectCall {
    function ping() external pure {}
    function failed() public view returns (bool) { this.ping(); return true; }
    function checkExpectCall(uint256) public {
        cheats.expectCall(address(this), abi.encodeCall(this.ping, ()), 1);
        this.ping();
    }
}

contract RecordedLogs {
    function failed() public returns (bool) { return cheats.getRecordedLogs().length == 0; }
    function checkRecordedLogs(uint256) public { cheats.recordLogs(); }
}

contract AssumedLogs {
    event E();
    function failed() public returns (bool) {
        cheats.assume(cheats.getRecordedLogs().length == 0);
        return true;
    }
    function checkAssumedLogs(uint256) public { cheats.recordLogs(); emit E(); }
}

contract AssumedCode {
    function setUp() public { cheats.etch(address(0xBEEF), hex"00"); }
    function failed() public view returns (bool) {
        cheats.assume(address(0xBEEF).code.length == 0);
        return true;
    }
    function checkAssumedCode(uint256) public pure {}
}

contract Accesses {
    address t;
    function failed() public returns (bool) {
        (bytes32[] memory reads,) = cheats.accesses(t);
        return reads.length == 0;
    }
    function checkAccesses(uint256 a) public {
        cheats.assume(a == uint160(address(this)));
        cheats.record();
        t = address(uint160(a));
    }
}

contract Call {
    function flag() external pure returns (bool) { return false; }
    function failed() public view returns (bool) { return this.flag(); }
    function checkCall(uint256) public pure {}
}

contract ConsoleCall {
    bool ready;
    function failed() public returns (bool) {
        if (!ready) return false;
        address consoleAddr = 0x000000000000000000636F6e736F6c652e6c6f67;
        (bool ok,) = consoleAddr.call{value: address(this).balance + 1}(abi.encodeWithSignature("log()"));
        return !ok;
    }
    function checkConsoleCall(uint256) public { ready = true; }
}

contract LegacyInvariant is Test {
    uint256 public count;
    function setUp() public { targetContract(address(this)); targetSender(address(this)); }
    function step() external { count++; }

    /// forge-config: default.symbolic.invariant_depth = 1
    /// forge-config: default.invariant.runs = 1
    /// forge-config: default.invariant.depth = 1
    function invariant_countBelowTwo() public view { assertLt(count, 2); }
}
"#,
    );

    let output = cmd.args(["test", "--symbolic", "--json"]).assert_failure();
    let stdout = &output.get_output().stdout;
    let check = |name: &str| json_test_result(stdout, &format!("check{name}(uint256)"));
    for name in [
        "NoLegacy",
        "NoFailed",
        "ForgeStd",
        "SetupPrank",
        "ShortFailed",
        "RevertingFailed",
        "AssertingFailed",
        "LeftOrigin",
    ] {
        let result = check(name);
        assert_eq!(result["symbolic"]["status"], "pass", "{name}: {result}");
    }
    for name in [
        "FailedFlag",
        "FailedFunction",
        "PrivateFailed",
        "UnderscoreFailed",
        "Fallback",
        "CaughtAssertion",
        "SetupState",
        "ReadState",
        "RestoredState",
        "RolledBlock",
        "MockFailed",
    ] {
        let result = check(name);
        assert_eq!(result["symbolic"]["status"], "fail_counterexample", "{name}: {result}");
        assert_eq!(result["symbolic"]["replay"]["status"], "confirmed", "{name}: {result}");
    }
    let incomplete = |name: &str, reason: &str| {
        let result = check(name);
        let symbolic = &result["symbolic"];
        assert_eq!(symbolic["status"], "incomplete", "{name}: {result}");
        assert_eq!(symbolic["incomplete"]["kind"], "stuck", "{name}");
        assert_eq!(
            symbolic["incomplete"]["reason"],
            format!("unsupported symbolic execution feature: legacy_assertions failed() {reason}"),
            "{name}"
        );
    };
    incomplete("ExpectedRevert", "after an expected test revert");
    for name in ["Prank", "MockCall", "ExpectCall", "Call", "ConsoleCall"] {
        incomplete(name, "call");
    }
    for name in ["RecordedLogs", "AssumedLogs", "AssumedCode", "Accesses", "LocalBlockhash"] {
        incomplete(name, "touches state Forge does not give it");
    }
    let result = json_test_result(stdout, "invariant_countBelowTwo()");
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

// Solidity before 0.8 compiles a failed `assert` to `INVALID`. As in Forge's invariant campaign, a
// handler call that itself ends in one breaks the invariant whatever `fail_on_revert` says, while
// an `INVALID` in a callee, or one that leaves an expectation unmet, only reverts the handler call.
// The campaign does not check the invariant then, so the expectation does not fail it either.
#[forgetest_init]
fn symbolic_invariant_handler_invalid_opcode(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 2;
    });
    prj.add_test(
        "SymbolicInvalidHandler.t.sol",
        r#"
import "forge-std/Test.sol";

abstract contract SelfTarget is Test {
    function setUp() public {
        targetContract(address(this));
        targetSender(address(this));
    }
}

contract DirectInvalid is SelfTarget {
    function go(uint256 x) external {
        if (x == 42) assembly { invalid() }
    }

    function invariant_direct() public pure {}

    /// forge-config: default.invariant.fail_on_revert = true
    function invariant_directFailOnRevert() public pure {}
}

contract NestedInvalid is SelfTarget {
    DirectInvalid callee = new DirectInvalid();

    function go(uint256 x) external {
        callee.go(x);
    }

    // Another exceptional halt of the call itself is no failed assertion either.
    function outOfBounds() external {
        assembly { returndatacopy(0, 0, 1) }
    }

    function invariant_nested() public pure {}
}

contract UnmetEmitInvalid is SelfTarget {
    event Ping();

    function go() external {
        vm.expectEmit();
        emit Ping();
        assembly { invalid() }
    }

    function invariant_unmetEmit() public pure {}
}

contract StaleExpectRevertInvalid is SelfTarget {
    // The expectation ends with this call, while the block number survives the revert.
    function stale() external {
        vm.roll(42);
        vm.expectRevert();
        revert();
    }

    function go() external {
        if (block.number == 42) assembly { invalid() }
    }

    function reverts() external pure { revert(); }

    // The caught revert meets an expectation that is still pending, so this check never fails.
    function invariant_staleExpectRevert() public view {
        try this.reverts() {} catch {}
    }
}
"#,
    );

    let output =
        cmd.args(symbolic_contract_json("Invalid")).assert_failure().get_output().stdout.clone();
    for (signature, handler) in [
        ("invariant_direct()", "DirectInvalid::go"),
        ("invariant_directFailOnRevert()", "DirectInvalid::go"),
        ("invariant_staleExpectRevert()", "StaleExpectRevertInvalid::go"),
    ] {
        let result = json_test_result(&output, signature);
        assert_eq!(result["symbolic"]["status"], "fail_counterexample", "{result}");
        assert_eq!(result["symbolic"]["replay"]["status"], "confirmed", "{result}");
        let failure = &result["invariant_handler_failures"][0];
        let handler = format!("test/SymbolicInvalidHandler.t.sol:{handler}");
        assert_eq!(failure["name"], handler, "{result}");
        assert_eq!(failure["reason"], "EvmError: InvalidFEOpcode", "{result}");
    }
    for signature in ["invariant_nested()", "invariant_unmetEmit()"] {
        let result = json_test_result(&output, signature);
        assert_eq!(result["symbolic"]["status"], "pass", "{result}");
    }
}

// Forge rebuilds a fork that a test rolls, also to its current block, so what the test changed on
// the fork is gone. Selecting the active fork keeps it. Both make the caller persistent, even a
// roll that fails without a fork.
#[forgetest_init]
async fn symbolic_fork_roll_to_current_block_is_incomplete(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test()).await;
    api.anvil_set_code(Address::repeat_byte(0x70), bytes!("00")).await.unwrap();
    prj.add_test(
        "SymbolicForkRoll.t.sol",
        r#"
import "forge-std/Test.sol";

contract Selector {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function select() external {
        vm.selectFork(vm.activeFork());
    }

    function roll() external {
        vm.rollFork(1);
    }
}

contract SymbolicForkRoll is Test {
    address constant TOKEN = 0x7070707070707070707070707070707070707070;

    function checkRoll(uint256 value) public {
        vm.store(TOKEN, 0, bytes32(value));
        vm.rollFork(block.number);
        assert(uint256(vm.load(TOKEN, 0)) == value);
    }

    function testRoll() public {
        checkRoll(1);
    }

    function checkRollById(uint256 value) public {
        vm.store(TOKEN, 0, bytes32(value));
        vm.rollFork(vm.activeFork(), block.number);
        assert(uint256(vm.load(TOKEN, 0)) == value);
    }

    function testRollById() public {
        checkRollById(1);
    }

    function checkSelect(uint256 value) public {
        vm.store(TOKEN, 0, bytes32(value));
        vm.selectFork(vm.activeFork());
        assert(uint256(vm.load(TOKEN, 0)) == value);
    }

    function checkSelectingContractPersists() public {
        Selector selector = new Selector();
        assert(!vm.isPersistent(address(selector)));
        selector.select();
        assert(vm.isPersistent(address(selector)));
    }

    function testSelectingContractPersists() public {
        checkSelectingContractPersists();
    }
}

// Runs without a fork.
contract SymbolicFailedForkRoll is Test {
    function rollPersists() internal returns (bool) {
        Selector selector = new Selector();
        (bool success,) = address(selector).call(abi.encodeCall(Selector.roll, ()));
        assert(!success);
        return vm.isPersistent(address(selector));
    }

    function checkPersists() public {
        assert(rollPersists());
    }

    function checkPersistsNot() public {
        assert(!rollPersists());
    }
}
"#,
    );

    let endpoint = handle.http_endpoint();
    let args = ["--fork-url", &endpoint];
    assert_symbolic(cmd.args(symbolic_contract("SymbolicForkRoll")).args(args))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 7 tests for test/SymbolicForkRoll.t.sol:SymbolicForkRoll
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic fork creation and fork block mutation must happen before symbolic execution] checkRoll(uint256) (block: 0) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic fork creation and fork block mutation must happen before symbolic execution] checkRollById(uint256) (block: 0) ([METRICS])
[PASS] checkSelect(uint256) ([METRICS])
[PASS] checkSelectingContractPersists() ([METRICS])
[FAIL: panic: assertion failed (0x01)] testRoll() (block: 0) ([GAS])
[FAIL: panic: assertion failed (0x01)] testRollById() (block: 0) ([GAS])
[PASS] testSelectingContractPersists() ([GAS])
Suite result: FAILED. 3 passed; 4 failed; 0 skipped; [ELAPSED]
...
"#]]);

    assert_symbolic(cmd.forge_fuse().args(symbolic_contract("SymbolicFailedForkRoll")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 2 tests for test/SymbolicForkRoll.t.sol:SymbolicFailedForkRoll
[PASS] checkPersists() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[]] checkPersistsNot() ([METRICS])
Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Forge answers ArbSys itself on Arbitrum chains, on a fork with the number of its L2 block.
#[forgetest_init]
async fn symbolic_arb_sys_answers_block_number(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicArbSys.t.sol",
        r#"
import "forge-std/Test.sol";

interface ArbSys {
    function arbBlockNumber() external view returns (uint256);
}

contract Seven {
    function arbBlockNumber() external pure returns (uint256) {
        return 7;
    }
}

contract SymbolicArbSys is Test {
    address constant ARB_SYS = address(100);

    function answer(bytes memory data) internal view returns (uint256) {
        (bool success, bytes memory result) = ARB_SYS.staticcall(data);
        return success && result.length == 32 ? abi.decode(result, (uint256)) : 0;
    }

    function blockNumber() internal view returns (uint256) {
        return answer(abi.encodeCall(ArbSys.arbBlockNumber, ()));
    }

    function checkNoAnswer(uint64 number) public {
        vm.roll(number);
        assert(blockNumber() == 0);
    }

    function checkAnswerIsBlockNumber(uint64 number) public {
        vm.roll(number);
        assert(blockNumber() == number);
    }

    function checkOtherChain(uint64 number) public {
        vm.roll(number);
        vm.chainId(1);
        assert(blockNumber() == 0);
    }

    function checkMock(uint64 number) public {
        vm.roll(number);
        vm.mockCall(ARB_SYS, abi.encodeCall(ArbSys.arbBlockNumber, ()), abi.encode(7));
        assert(blockNumber() == 7);
    }

    function checkDelegation(uint64 number) public {
        vm.roll(number);
        vm.etch(ARB_SYS, abi.encodePacked(hex"ef0100", address(new Seven())));
        assert(blockNumber() == 7);
    }

    function checkAnyFunction(bytes4 selector) public view {
        assert(answer(abi.encodePacked(selector)) == 0);
    }

    function checkCallerKeepsNonceAndEther(uint256 value) public {
        vm.deal(address(this), 1);
        uint64 nonce = vm.getNonce(address(this));
        (bool success,) = ARB_SYS.call{value: value}(abi.encodeCall(ArbSys.arbBlockNumber, ()));
        assert(success);
        assert(vm.getNonce(address(this)) == nonce);
        assert(address(this).balance == 1);
    }
}
"#,
    );

    // Without a fork, the block number of the test counts.
    let arbitrum = NamedChain::Arbitrum as u64;
    let chain_id = arbitrum.to_string();
    let args = ["--chain-id", &chain_id, "--block-number", "5"];
    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicArbSys")).args(args))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 7 tests for test/SymbolicArbSys.t.sol:SymbolicArbSys
[PASS] checkAnswerIsBlockNumber(uint64) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: network precompile not modeled] checkAnyFunction(bytes4) ([METRICS])
[PASS] checkCallerKeepsNonceAndEther(uint256) ([METRICS])
[PASS] checkDelegation(uint64) ([METRICS])
[PASS] checkMock(uint64) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkNoAnswer(uint64) ([METRICS])
[PASS] checkOtherChain(uint64) ([METRICS])
Suite result: FAILED. 5 passed; 2 failed; 0 skipped; [ELAPSED]
...
"#]]);

    // The contract on the chain has one invalid opcode as code.
    let (api, handle) = spawn(NodeConfig::test().with_chain_id(Some(arbitrum))).await;
    api.anvil_set_code(Address::with_last_byte(100), bytes!("fe")).await.unwrap();
    api.anvil_mine(Some(U256::from(3)), None).await.unwrap();
    let endpoint = handle.http_endpoint();
    cmd.forge_fuse().args(symbolic_contract("SymbolicArbSys")).args(["--fork-url", &endpoint]);
    assert_symbolic_witness(&mut cmd).failure().stdout_eq(str![[r#"
...
Ran 7 tests for test/SymbolicArbSys.t.sol:SymbolicArbSys
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkAnswerIsBlockNumber(uint64) (block: 3) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: network precompile not modeled] checkAnyFunction(bytes4) (block: 3) ([METRICS])
[PASS] checkCallerKeepsNonceAndEther(uint256) ([METRICS])
[PASS] checkDelegation(uint64) ([METRICS])
[PASS] checkMock(uint64) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkNoAnswer(uint64) (block: 3) ([METRICS])
[PASS] checkOtherChain(uint64) ([METRICS])
Suite result: FAILED. 4 passed; 3 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// The endpoint of a HyperEVM fork answers the read precompiles, which have no code.
#[forgetest_init]
async fn symbolic_hyperevm_read_precompile_is_incomplete(prj: _, cmd: _) {
    let (_api, handle) =
        spawn(NodeConfig::test().with_chain_id(Some(NamedChain::Hyperliquid as u64))).await;
    let price = json!(B256::from(U256::from(1234)));
    let (endpoint, _calls) =
        rpc::spawn_rpc_proxy_canned_method(handle.http_endpoint(), "eth_call", price).await;
    prj.add_test(
        "SymbolicHyperEvm.t.sol",
        r#"
import "forge-std/Test.sol";

contract Oracle {
    function price(uint32) external pure returns (uint256) {
        return 5;
    }
}

contract SymbolicHyperEvm is Test {
    address constant ORACLE_PX = 0x0000000000000000000000000000000000000807;

    function price(uint32 index) internal view returns (uint256) {
        (bool success, bytes memory result) = ORACLE_PX.staticcall(abi.encode(index));
        return success && result.length == 32 ? abi.decode(result, (uint256)) : 0;
    }

    function checkNoPrice(uint32 index) public view {
        assert(price(index) == 0);
    }

    function testNoPrice() public view {
        checkNoPrice(1);
    }

    function checkMockedPrice(uint32 index) public {
        vm.mockCall(ORACLE_PX, bytes(""), abi.encode(7));
        assert(price(index) == 7);
    }

    function checkOtherMock(uint32 index) public {
        vm.assume(index != 1);
        vm.mockCall(ORACLE_PX, abi.encode(1), abi.encode(7));
        assert(price(index) == 0);
    }

    function checkRedirectedPrice(uint32 index) public {
        address oracle = address(new Oracle());
        bytes memory data = abi.encodeCall(Oracle.price, (index));
        vm.mockFunction(oracle, ORACLE_PX, data);
        (, bytes memory result) = oracle.staticcall(data);
        assert(result.length == 0);
    }
}
"#,
    );

    let args = ["--fork-url", &endpoint];
    assert_symbolic(cmd.args(symbolic_contract("SymbolicHyperEvm")).args(args))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 5 tests for test/SymbolicHyperEvm.t.sol:SymbolicHyperEvm
[PASS] checkMockedPrice(uint32) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: network precompile not modeled] checkNoPrice(uint32) (block: 0) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: network precompile not modeled] checkOtherMock(uint32) (block: 0) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: network precompile not modeled] checkRedirectedPrice(uint32) (block: 0) ([METRICS])
[FAIL: panic: assertion failed (0x01)] testNoPrice() (block: 0) ([GAS])
Suite result: FAILED. 1 passed; 4 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// On a fork, Forge rejects the cheatcodes of a contract without access, which the test and the
// contracts it creates have.
#[forgetest_init]
async fn symbolic_fork_cheatcodes_need_access(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    prj.add_test(
        "SymbolicForkAccess.t.sol",
        r#"
import "forge-std/Test.sol";

contract Clock {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    uint256 public last;

    function set(uint256 time) external {
        vm.warp(time);
        last = time;
    }
}

contract Factory {
    function create() external returns (Clock) {
        return new Clock();
    }

    function deploy() external returns (Clock) {
        address deployer = 0x4e59b44847b379578588920cA78FbF26c0B4956C;
        bytes memory data = abi.encodePacked(bytes32(0), type(Clock).creationCode);
        (, bytes memory result) = deployer.call(data);
        return Clock(address(bytes20(result)));
    }
}

contract SymbolicForkAccess is Test {
    Clock constant ETCHED = Clock(address(0x70));
    Factory constant ETCHED_FACTORY = Factory(address(0x71));
    Clock clock;
    Factory factory;

    function setUp() public {
        vm.etch(address(ETCHED), type(Clock).runtimeCode);
        vm.etch(address(ETCHED_FACTORY), type(Factory).runtimeCode);
        clock = new Clock();
        factory = new Factory();
        targetContract(address(clock));
        bytes4[] memory selectors = new bytes4[](1);
        selectors[0] = Clock.set.selector;
        targetSelector(FuzzSelector(address(clock), selectors));
    }

    function checkEtched(uint256 time) public {
        ETCHED.set(time);
        assert(block.timestamp == time);
    }

    function testEtched() public {
        checkEtched(5);
    }

    function checkDelegated(uint256 time) public {
        (bool success,) = address(ETCHED).delegatecall(abi.encodeCall(Clock.set, (time)));
        assert(success);
    }

    function testDelegated() public {
        checkDelegated(5);
    }

    function checkCreatedByEtched(uint256 time) public {
        ETCHED_FACTORY.create().set(time);
        assert(block.timestamp == time);
    }

    function testCreatedByEtched() public {
        checkCreatedByEtched(5);
    }

    function checkDeployedByEtched(uint256 time) public {
        ETCHED_FACTORY.deploy().set(time);
        assert(block.timestamp == time);
    }

    function testDeployedByEtched() public {
        checkDeployedByEtched(5);
    }

    function checkAllowed(uint256 time) public {
        vm.allowCheatcodes(address(ETCHED));
        ETCHED.set(time);
        assert(block.timestamp == time);
    }

    // The access follows the symbolic address to the account that the path gives it.
    function checkAllowedUser(address user, uint256 time) public {
        vm.allowCheatcodes(user);
        vm.assume(user == address(ETCHED));
        ETCHED.set(time);
        assert(block.timestamp == time);
    }

    function checkCreated(uint256 time) public {
        factory.create().set(time);
        assert(block.timestamp == time);
    }

    function checkDeployed(uint256 time) public {
        factory.deploy().set(time);
        assert(block.timestamp == time);
    }

    /// forge-config: default.symbolic.invariant_depth = 2
    /// forge-config: default.invariant.runs = 0
    function invariantHandlerSetsTime() public view {
        assert(clock.last() == 0 || clock.last() == block.timestamp);
    }
}
"#,
    );

    let endpoint = handle.http_endpoint();
    let args = ["--fork-url", &endpoint];
    assert_symbolic(cmd.args(symbolic_contract("SymbolicForkAccess")).args(args))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 13 tests for test/SymbolicForkAccess.t.sol:SymbolicForkAccess
[PASS] checkAllowed(uint256) ([METRICS])
[PASS] checkAllowedUser(address,uint256) ([METRICS])
[PASS] checkCreated(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: cheatcode call on a fork without access (see vm.allowCheatcodes)] checkCreatedByEtched(uint256) (block: 0) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: cheatcode call on a fork without access (see vm.allowCheatcodes)] checkDelegated(uint256) (block: 0) ([METRICS])
[PASS] checkDeployed(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: cheatcode call on a fork without access (see vm.allowCheatcodes)] checkDeployedByEtched(uint256) (block: 0) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: cheatcode call on a fork without access (see vm.allowCheatcodes)] checkEtched(uint256) (block: 0) ([METRICS])
[PASS] invariantHandlerSetsTime() ([METRICS])
[FAIL: cheatcodes are not enabled for 0x1811C1F0e2483dA41140Dd4fD87cFbCE68306563; see `vm.allowCheatcodes(address)`] testCreatedByEtched() (block: 0) ([GAS])
[FAIL: panic: assertion failed (0x01)] testDelegated() (block: 0) ([GAS])
[FAIL: cheatcodes are not enabled for 0x[..]; see `vm.allowCheatcodes(address)`] testDeployedByEtched() (block: 0) ([GAS])
[FAIL: cheatcodes are not enabled for 0x0000000000000000000000000000000000000070; see `vm.allowCheatcodes(address)`] testEtched() (block: 0) ([GAS])
Suite result: FAILED. 5 passed; 8 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Forge does not give access to the target of an invariant either, so a handler that catches the
// rejection breaks the invariant.
#[forgetest_init]
async fn symbolic_fork_invariant_targets_need_access(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    prj.add_test(
        "SymbolicForkTargets.t.sol",
        r#"
import "forge-std/Test.sol";

contract Clock {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    bool public rejected;

    function set(uint256 time) external {
        try vm.warp(time) {}
        catch {
            rejected = true;
        }
    }
}

contract Factory {
    function create() external returns (Clock) {
        return new Clock();
    }
}

contract SymbolicForkTargets is Test {
    Clock constant ETCHED = Clock(address(0x70));
    Factory constant ETCHED_FACTORY = Factory(address(0x71));
    Clock created;

    function setUp() public {
        vm.etch(address(ETCHED), type(Clock).runtimeCode);
        vm.etch(address(ETCHED_FACTORY), type(Factory).runtimeCode);
        created = ETCHED_FACTORY.create();
        targetContract(address(created));
        string[] memory artifacts = new string[](1);
        artifacts[0] = "Clock";
        targetInterface(FuzzInterface(address(ETCHED), artifacts));
    }

    function invariantCreatedHasAccess() public view {
        assert(!created.rejected());
    }

    function invariantEtchedHasAccess() public view {
        assert(!ETCHED.rejected());
    }
}
"#,
    );

    let endpoint = handle.http_endpoint();
    let args = ["--fork-url", &endpoint];
    prj.update_config(|config| config.invariant.runs = 10);
    assert_symbolic_witness(cmd.arg("test").args(args)).failure().stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicForkTargets.t.sol:SymbolicForkTargets
[FAIL: panic: assertion failed (0x01)] invariantCreatedHasAccess
	[Sequence] (original: [..], shrunk: 1)
		[SENDER] [SENDER] calldata=set(uint256) [ARGS]

[FAIL: panic: assertion failed (0x01)] invariantEtchedHasAccess
	[Sequence] (original: [..], shrunk: 1)
		[SENDER] [SENDER] [CALLDATA] [ARGS]

SymbolicForkTargets invariants: 2/2 invariants broken
...
"#]]);

    // Without a campaign, only the symbolic search runs.
    std::fs::remove_dir_all(prj.root().join("cache/invariant")).unwrap();
    prj.update_config(|config| config.invariant.runs = 0);
    cmd.forge_fuse().args(symbolic_contract("SymbolicForkTargets")).args(args);
    cmd.assert_success().stderr_eq(str![[r#"
Warning: invariantCreatedHasAccess() is not proven: unsupported symbolic execution feature: cheatcode call on a fork without access (see vm.allowCheatcodes)
Warning: invariantEtchedHasAccess() is not proven: unsupported symbolic execution feature: cheatcode call on a fork without access (see vm.allowCheatcodes)

"#]]);
}

// Forge runs an isolated call without the base fee of the block, but with one from `vm.fee`.
#[forgetest_init]
fn symbolic_isolated_call_has_no_base_fee(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicIsolatedBaseFee.t.sol",
        r#"
import "forge-std/Test.sol";

contract Meter {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    uint256 public fee;

    constructor() {
        fee = block.basefee;
    }

    function update() external {
        fee = block.basefee;
    }

    function current() external view returns (uint256) {
        return block.basefee;
    }

    function set(uint256 value) external {
        vm.fee(value);
    }

    function restore(uint256 id) external {
        vm.revertToState(id);
        fee = block.basefee;
    }
}

contract SymbolicIsolatedBaseFee is Test {
    Meter meter;

    function setUp() public {
        meter = new Meter();
    }

    function checkCallReadsFee() public {
        meter.update();
        assert(meter.fee() == block.basefee);
    }

    function testCallReadsFee() public {
        checkCallReadsFee();
    }

    function checkCreationReadsFee() public {
        assert(new Meter().fee() == block.basefee);
    }

    function testCreationReadsFee() public {
        checkCreationReadsFee();
    }

    function checkFeeAfterCalls(uint256 value) public {
        // The static call is no transaction of its own.
        assert(block.basefee == 7 && meter.current() == 7);
        meter.update();
        assert(meter.fee() == 0 && block.basefee == 7);
        value = bound(value, 0, type(uint64).max);
        meter.set(value);
        assert(block.basefee == value);
        meter.update();
        assert(meter.fee() == value);
    }

    function testFeeAfterCalls(uint256 value) public {
        checkFeeAfterCalls(value);
    }

    // A fee restored in an isolated call stays visible in later ones.
    function checkRestoredFee() public {
        meter.restore(vm.snapshotState());
        assert(meter.fee() == 7);
        meter.update();
        assert(meter.fee() == 7 && block.basefee == 7);
    }

    function testRestoredFee() public {
        checkRestoredFee();
    }
}
"#,
    );

    let args = ["--block-base-fee-per-gas", "7"];
    assert_symbolic(cmd.args(symbolic_contract("SymbolicIsolatedBaseFee")).args(args))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 8 tests for test/SymbolicIsolatedBaseFee.t.sol:SymbolicIsolatedBaseFee
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[]] checkCallReadsFee() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[]] checkCreationReadsFee() ([METRICS])
[PASS] checkFeeAfterCalls(uint256) ([METRICS])
[PASS] checkRestoredFee() ([METRICS])
[FAIL: panic: assertion failed (0x01)] testCallReadsFee() ([GAS])
[FAIL: panic: assertion failed (0x01)] testCreationReadsFee() ([GAS])
[PASS] testFeeAfterCalls(uint256) (runs: 256, [AVG_GAS])
[PASS] testRestoredFee() ([GAS])
Suite result: FAILED. 4 passed; 4 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// On a fork, an address that the path does not fix may name an account that the run has not seen,
// whose storage it does not know.
#[forgetest_init]
async fn symbolic_fork_storage_of_free_address_is_unknown(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let token = Address::repeat_byte(0x70);
    api.anvil_set_code(token, bytes!("00")).await.unwrap();
    api.anvil_set_storage_at(token, U256::from(3), B256::from(U256::from(7))).await.unwrap();
    prj.add_test(
        "SymbolicForkStorage.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicForkStorage is Test {
    address constant TOKEN = 0x7070707070707070707070707070707070707070;
    address constant RICH = 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266;

    function slotOf(address who) internal view returns (uint256) {
        return uint256(vm.load(who, bytes32(uint256(3))));
    }

    function checkAnyAccount(address who) public view {
        assert(slotOf(who) == 0);
    }

    function checkFixedAfterRead(address who) public view {
        uint256 value = slotOf(who);
        if (who == TOKEN) assert(value == 0);
    }

    function checkFixedBeforeRead(address who) public view {
        vm.assume(who == TOKEN);
        assert(slotOf(who) == 7);
    }

    // The run read `RICH` before, so it knows this account of the fork.
    function checkBalanceOfPrankedAccount(address who) public {
        require(RICH.balance == 100 ether);
        vm.prank(who);
        this.look();
        assert(who.balance != 100 ether);
    }

    function look() external view {}
}
"#,
    );

    let endpoint = handle.http_endpoint();
    let args = ["--fork-url", &endpoint];
    assert_symbolic(cmd.args(symbolic_contract("SymbolicForkStorage")).args(args))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 4 tests for test/SymbolicForkStorage.t.sol:SymbolicForkStorage
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay] checkAnyAccount(address) (block: 0) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266]] checkBalanceOfPrankedAccount(address) (block: 0) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x7070707070707070707070707070707070707070]] checkFixedAfterRead(address) (block: 0) ([METRICS])
[PASS] checkFixedBeforeRead(address) ([METRICS])
Suite result: FAILED. 1 passed; 3 failed; 0 skipped; [ELAPSED]
...
"#]]);
}
