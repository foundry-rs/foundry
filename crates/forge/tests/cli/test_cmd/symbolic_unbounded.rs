use super::symbolic_helpers::{
    assert_symbolic, assert_symbolic_witness, json_test_result, symbolic_contract_json,
    symbolic_test_json,
};
use foundry_test_utils::{forgetest_init, str};
use serde_json::Value;

fn assumption_kinds(symbolic: &Value) -> Vec<&str> {
    symbolic["assumptions"]
        .as_array()
        .expect("assumptions array")
        .iter()
        .map(|entry| entry["kind"].as_str().expect("assumption kind"))
        .collect()
}

#[forgetest_init]
fn symbolic_unbounded_pass_and_json_metadata(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicUnboundedPass.t.sol",
        r#"
contract SymbolicUnboundedPass {
    function checkLoopFree(uint256 a, uint256 b) public pure {
        unchecked {
            assert(a + b == b + a);
        }
    }

    // The Solidity precondition guarantees the loop exits within `loop = 2` on every feasible path.
    /// forge-config: default.symbolic.loop = 2
    function checkCodeBoundedLoop(uint8 n) public pure {
        require(n <= 2);
        uint256 i;
        while (i < n) {
            ++i;
        }
        assert(i == n);
    }
}
"#,
    );

    // Bounded mode preserves existing v1 JSON shape and omits optional unbounded/category fields.
    let bounded_out = cmd
        .forge_fuse()
        .args(symbolic_contract_json("SymbolicUnboundedPass"))
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let bounded = json_test_result(&bounded_out, "checkLoopFree(uint256,uint256)");
    assert_eq!(bounded["symbolic"]["status"], "pass");
    assert!(bounded["symbolic"].get("unbounded").is_none());
    assert!(bounded["symbolic"]["bounds"].get("unbounded").is_none());
    assert!(bounded["symbolic"]["solver"]["stats"].get("unbounded").is_none());
    assert_eq!(bounded["symbolic"]["assumptions"][0]["kind"], "bounded_exploration");
    assert!(bounded["symbolic"]["assumptions"][0].get("category").is_none());

    // Unbounded proof mode via CLI flag passes and emits only active semantic assumptions.
    let unbounded_out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded",
            "--json",
            "--match-contract",
            "SymbolicUnboundedPass",
        ])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    for sig in ["checkLoopFree(uint256,uint256)", "checkCodeBoundedLoop(uint8)"] {
        let result = json_test_result(&unbounded_out, sig);
        let symbolic = &result["symbolic"];
        assert_eq!(symbolic["status"], "pass");
        assert_eq!(symbolic["unbounded"], true);
        assert_eq!(symbolic["bounds"]["unbounded"], true);
        assert_eq!(symbolic["solver"]["stats"]["unbounded"], true);
        assert_eq!(
            assumption_kinds(symbolic),
            vec!["hash_model", "keccak_storage_non_aliasing", "gas_unmodeled"]
        );
        for assumption in symbolic["assumptions"].as_array().unwrap() {
            assert_eq!(assumption["category"], "semantic_assumption");
        }
    }

    // `FOUNDRY_SYMBOLIC_UNBOUNDED=true` enables unbounded proof mode identically.
    cmd.forge_fuse().env("FOUNDRY_SYMBOLIC_UNBOUNDED", "true");
    let env_out =
        cmd.args(symbolic_test_json("checkLoopFree")).assert_success().get_output().stdout.clone();
    let env_result = json_test_result(&env_out, "checkLoopFree(uint256,uint256)");
    assert_eq!(env_result["symbolic"]["status"], "pass");
    assert_eq!(env_result["symbolic"]["unbounded"], true);
}

#[forgetest_init]
fn symbolic_unbounded_loop_bound_fails_closed(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicUnboundedLoop.t.sol",
        r#"
contract SymbolicUnboundedLoop {
    /// forge-config: default.symbolic.loop = 2
    function checkTruncatedLoop(uint8 n) public pure {
        uint256 i;
        while (i < n) {
            ++i;
        }
        assert(i <= 2);
    }

    /// forge-config: default.symbolic.loop = 2
    /// forge-config: default.symbolic.unbounded = true
    function checkInlineUnboundedLoop(uint8 n) public pure {
        uint256 i;
        while (i < n) {
            ++i;
        }
        assert(i <= 2);
    }
}
"#,
    );

    // Bounded mode still passes `checkTruncatedLoop` when `--symbolic-unbounded` is off.
    assert_symbolic(cmd.forge_fuse().args([
        "test",
        "--symbolic",
        "--match-test",
        "checkTruncatedLoop",
    ]))
    .success()
    .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/SymbolicUnboundedLoop.t.sol:SymbolicUnboundedLoop
[PASS] checkTruncatedLoop(uint8) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);

    // Under `--symbolic-unbounded`, hitting `loop_bound` fails closed as `incomplete`.
    let unbounded_out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded",
            "--json",
            "--match-test",
            "checkTruncatedLoop",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&unbounded_out, "checkTruncatedLoop(uint8)");
    assert_eq!(result["symbolic"]["status"], "incomplete");
    assert_eq!(result["symbolic"]["unbounded"], true);
    assert_eq!(result["symbolic"]["incomplete"]["kind"], "stuck");
    assert_eq!(
        result["symbolic"]["incomplete"]["reason"],
        "unsupported symbolic execution feature: loop bound exceeded in unbounded proof mode"
    );

    // Inline `forge-config: default.symbolic.unbounded = true` enforces unbounded mode without CLI
    // flag.
    let inline_out = cmd
        .forge_fuse()
        .args(symbolic_test_json("checkInlineUnboundedLoop"))
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let inline_result = json_test_result(&inline_out, "checkInlineUnboundedLoop(uint8)");
    assert_eq!(inline_result["symbolic"]["status"], "incomplete");
    assert_eq!(inline_result["symbolic"]["unbounded"], true);
    assert_eq!(inline_result["symbolic"]["incomplete"]["kind"], "stuck");
    assert_eq!(
        inline_result["symbolic"]["incomplete"]["reason"],
        "unsupported symbolic execution feature: loop bound exceeded in unbounded proof mode"
    );
}

#[forgetest_init]
fn symbolic_unbounded_dynamic_inputs_fail_closed(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicUnboundedDynamic.t.sol",
        r#"
interface Svm {
    function createBytes(string calldata name) external returns (bytes memory);
    function createBytes(uint256 length, string calldata name) external returns (bytes memory);
}

contract SymbolicUnboundedDynamic {
    Svm constant svm = Svm(0xF3993A62377BCd56AE39D773740A5390411E8BC9);

    function checkDynamicBytes(bytes memory data) public pure {
        assert(data.length <= 2);
    }

    function checkDynamicArray(uint256[] memory xs) public pure {
        assert(xs.length <= 2);
    }

    function checkUnsizedSvmBytes() public {
        bytes memory data = svm.createBytes("buf");
        assert(data.length <= 2);
    }

    function checkSizedSvmBytes() public {
        bytes memory data = svm.createBytes(4, "buf");
        assert(data.length == 4);
    }

    function checkFixedArray(uint256[3] memory xs) public pure {
        assert(xs.length == 3);
    }
}
"#,
    );

    // Normal bounded mode passes all five tests.
    cmd.forge_fuse()
        .args(["test", "--symbolic", "--match-contract", "SymbolicUnboundedDynamic"])
        .assert_success();

    // Unbounded proof mode rejects bounded dynamic ABI inputs and unsized `svm.createBytes`,
    // while exact-length `svm.createBytes(4, ...)` and static fixed arrays still pass.
    let out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded",
            "--json",
            "--match-contract",
            "SymbolicUnboundedDynamic",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();

    for sig in ["checkDynamicBytes(bytes)", "checkDynamicArray(uint256[])"] {
        let result = json_test_result(&out, sig);
        assert_eq!(result["symbolic"]["status"], "incomplete");
        assert_eq!(result["symbolic"]["incomplete"]["kind"], "stuck");
        assert_eq!(
            result["symbolic"]["incomplete"]["reason"],
            "unsupported symbolic execution feature: bounded dynamic ABI input length in unbounded proof mode"
        );
    }

    let unsized_svm = json_test_result(&out, "checkUnsizedSvmBytes()");
    assert_eq!(unsized_svm["symbolic"]["status"], "incomplete");
    assert_eq!(unsized_svm["symbolic"]["incomplete"]["kind"], "stuck");
    assert_eq!(
        unsized_svm["symbolic"]["incomplete"]["reason"],
        "unsupported symbolic execution feature: bounded svm.createBytes/createString length in unbounded proof mode"
    );

    let sized = json_test_result(&out, "checkSizedSvmBytes()");
    assert_eq!(sized["symbolic"]["status"], "pass");
    assert_eq!(sized["symbolic"]["unbounded"], true);

    let fixed = json_test_result(&out, "checkFixedArray(uint256[3])");
    assert_eq!(fixed["symbolic"]["status"], "pass");
    assert_eq!(fixed["symbolic"]["unbounded"], true);
}

#[forgetest_init]
fn symbolic_unbounded_unknown_call_target_fails_closed(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicUnboundedCalls.t.sol",
        r#"
contract KnownCallee {
    function ping(uint256 x) external pure returns (uint256) {
        return x + 1;
    }
}

contract SymbolicUnboundedCalls {
    KnownCallee helper;

    function setUp() public {
        helper = new KnownCallee();
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkUnknownCallFallback(address target) public {
        require(target > address(0x100000) && target < address(0x200000));
        (bool ok,) = target.call("");
        assert(ok);
    }

    /// forge-config: default.symbolic.symbolic_call_targets = true
    function checkKnownCallOnly(address target, uint256 x) public view {
        require(target == address(helper));
        require(x < type(uint256).max);
        assert(KnownCallee(target).ping(x) == x + 1);
    }
}
"#,
    );

    // Bounded mode passes and explicitly flags `symbolic_call_targets_empty_account` as a soundness
    // gap.
    let bounded_out = cmd
        .forge_fuse()
        .args(symbolic_contract_json("SymbolicUnboundedCalls"))
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let bounded = json_test_result(&bounded_out, "checkUnknownCallFallback(address)");
    assert_eq!(bounded["symbolic"]["status"], "pass");
    assert!(
        assumption_kinds(&bounded["symbolic"]).contains(&"symbolic_call_targets_empty_account")
    );

    // Unbounded proof mode refuses the unknown empty-account fallback, while known-only targets
    // pass.
    let unbounded_out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded",
            "--json",
            "--match-contract",
            "SymbolicUnboundedCalls",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let unknown = json_test_result(&unbounded_out, "checkUnknownCallFallback(address)");
    assert_eq!(unknown["symbolic"]["status"], "incomplete");
    assert_eq!(unknown["symbolic"]["incomplete"]["kind"], "stuck");
    assert_eq!(
        unknown["symbolic"]["incomplete"]["reason"],
        "unsupported symbolic execution feature: symbolic CALL target may reach unknown external code in unbounded proof mode"
    );

    let known = json_test_result(&unbounded_out, "checkKnownCallOnly(address,uint256)");
    assert_eq!(known["symbolic"]["status"], "pass");
    assert_eq!(known["symbolic"]["unbounded"], true);
}

#[forgetest_init]
fn symbolic_unbounded_bounded_invariant_fails_closed(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 0);

    prj.add_test(
        "SymbolicUnboundedInvariant.t.sol",
        r#"
import "forge-std/Test.sol";

contract Counter {
    uint256 public count;

    function inc() external {
        count += 1;
    }
}

contract SymbolicUnboundedInvariant is Test {
    Counter counter;

    function setUp() public {
        counter = new Counter();
        targetContract(address(counter));
    }

    /// forge-config: default.symbolic.invariant_depth = 2
    function invariant_BoundedDepthNotUnbounded() public view {
        assertTrue(counter.count() <= 2);
    }
}
"#,
    );

    // Normal bounded mode passes up to `invariant_depth = 2`.
    cmd.forge_fuse()
        .args(["test", "--symbolic", "--match-test", "invariant_BoundedDepthNotUnbounded"])
        .assert_success();

    // Unbounded mode refuses to report a bounded invariant run as `pass`.
    let out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded",
            "--json",
            "--match-test",
            "invariant_BoundedDepthNotUnbounded",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&out, "invariant_BoundedDepthNotUnbounded()");
    assert_eq!(result["symbolic"]["status"], "incomplete");
    assert_eq!(result["symbolic"]["unbounded"], true);
    assert_eq!(result["symbolic"]["incomplete"]["kind"], "stuck");
    assert_eq!(
        result["symbolic"]["incomplete"]["reason"],
        "bounded invariant depth (2) does not establish an unbounded proof in unbounded proof mode"
    );
}

#[forgetest_init]
fn symbolic_unbounded_counterexample_still_replays(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicUnboundedCounterexample.t.sol",
        r#"
contract SymbolicUnboundedCounterexample {
    function checkAverageOverflow(uint256 a, uint256 b) public pure {
        uint256 avg;
        unchecked {
            avg = (a + b) / 2;
        }
        assert(avg >= (a <= b ? a : b));
    }

    // Even with a bounded dynamic input, a concrete bug found on an explored length still replays.
    function checkDynamicBytesBug(bytes memory data) public pure {
        if (data.length == 2 && data[0] == 0x42) {
            assert(false);
        }
    }
}
"#,
    );

    assert_symbolic_witness(cmd.forge_fuse().args([
        "test",
        "--symbolic",
        "--symbolic-unbounded",
        "--match-test",
        "checkAverageOverflow",
    ]))
    .failure();

    let out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded",
            "--json",
            "--match-contract",
            "SymbolicUnboundedCounterexample",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();

    for sig in ["checkAverageOverflow(uint256,uint256)", "checkDynamicBytesBug(bytes)"] {
        let result = json_test_result(&out, sig);
        assert_eq!(result["symbolic"]["status"], "fail_counterexample");
        assert_eq!(result["symbolic"]["unbounded"], true);
        assert_eq!(result["symbolic"]["replay"]["required"], true);
        assert_eq!(result["symbolic"]["replay"]["status"], "confirmed");
    }
}

#[forgetest_init]
fn symbolic_unbounded_with_unbounded_abi_passes(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicUnboundedAbiSynergy.t.sol",
        r#"
contract SymbolicUnboundedAbiSynergy {
    function checkUnboundedBytesMemory(bytes memory data) external pure {
        if (data.length >= 6) {
            bytes1 a = data[0];
            bytes1 b = data[5];
            assert(uint8(a) <= 255 && uint8(b) <= 255);
        }
    }

    function checkUnboundedBytesCalldata(bytes calldata data) external pure {
        if (data.length >= 6) {
            bytes1 a = data[0];
            bytes1 b = data[5];
            assert(uint8(a) <= 255 && uint8(b) <= 255);
        }
    }

    function checkUnboundedUintArray(uint256[] calldata xs) external pure {
        if (xs.length >= 4 && xs[0] <= 100 && xs[3] <= 100) {
            assert(xs[0] + xs[3] <= 200);
        }
    }
}
"#,
    );

    // Without `--symbolic-unbounded-abi`, `--symbolic-unbounded` fails closed because dynamic ABI
    // inputs are eagerly expanded to fixed lengths.
    let bounded_abi_out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded",
            "--json",
            "--match-contract",
            "SymbolicUnboundedAbiSynergy",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    for sig in [
        "checkUnboundedBytesMemory(bytes)",
        "checkUnboundedBytesCalldata(bytes)",
        "checkUnboundedUintArray(uint256[])",
    ] {
        let result = json_test_result(&bounded_abi_out, sig);
        assert_eq!(result["symbolic"]["status"], "incomplete");
        assert_eq!(result["symbolic"]["unbounded"], true);
        assert_eq!(
            result["symbolic"]["incomplete"]["reason"],
            "unsupported symbolic execution feature: bounded dynamic ABI input length in unbounded proof mode"
        );
    }

    // With `--symbolic-unbounded-abi`, SMT-array symbolic-length ABI encoding proves both
    // `memory` and `calldata` properties as `pass` under `--symbolic-unbounded`, explicitly
    // recording the `memory_limit` semantic assumption.
    let unbounded_abi_out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded",
            "--symbolic-unbounded-abi",
            "--json",
            "--match-contract",
            "SymbolicUnboundedAbiSynergy",
        ])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    for sig in [
        "checkUnboundedBytesMemory(bytes)",
        "checkUnboundedBytesCalldata(bytes)",
        "checkUnboundedUintArray(uint256[])",
    ] {
        let result = json_test_result(&unbounded_abi_out, sig);
        assert_eq!(result["symbolic"]["status"], "pass", "{result}");
        assert_eq!(result["symbolic"]["unbounded"], true);
        assert_eq!(result["symbolic"]["bounds"]["unbounded_dynamic_lengths"], true);
        assert!(
            assumption_kinds(&result["symbolic"]).contains(&"memory_limit"),
            "expected memory_limit assumption: {result}"
        );
    }
}

#[forgetest_init]
fn symbolic_unbounded_with_inductive_invariant_passes(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 0);

    prj.add_test(
        "SymbolicUnboundedInductiveSynergy.t.sol",
        r#"
import "forge-std/Test.sol";

contract MonotonicPair {
    uint256 public a;
    uint256 public b;

    function incBoth(uint256 delta) external {
        require(delta <= 1e18);
        require(b <= type(uint256).max - delta);
        a += delta;
        b += delta;
    }

    function incB(uint256 delta) external {
        require(delta <= 1e18);
        require(b <= type(uint256).max - delta);
        b += delta;
    }
}

contract SymbolicUnboundedInductiveSynergy is Test {
    MonotonicPair pair;

    function setUp() public {
        pair = new MonotonicPair();
        targetContract(address(pair));
        targetSender(address(0xA11CE));
    }

    function invariant_ALeB() public view {
        assertLe(pair.a(), pair.b());
    }
}
"#,
    );

    // Without `--symbolic-inductive`, `--symbolic-unbounded` fails closed because bounded
    // `invariant_depth` does not establish an unbounded proof.
    let bounded_inv_out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded",
            "--json",
            "--match-test",
            "invariant_ALeB",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let bounded_res = json_test_result(&bounded_inv_out, "invariant_ALeB()");
    assert_eq!(bounded_res["symbolic"]["status"], "incomplete");
    assert_eq!(bounded_res["symbolic"]["unbounded"], true);

    // With `--symbolic-inductive`, 2-phase k-induction proves the invariant unboundedly as `pass`
    // under `--symbolic-unbounded`.
    let inductive_out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded",
            "--symbolic-inductive",
            "--json",
            "--match-test",
            "invariant_ALeB",
        ])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let inductive_res = json_test_result(&inductive_out, "invariant_ALeB()");
    assert_eq!(inductive_res["symbolic"]["status"], "pass");
    assert_eq!(inductive_res["symbolic"]["unbounded"], true);
    assert_eq!(inductive_res["symbolic"]["bounds"]["inductive"], true);
}

#[forgetest_init]
fn symbolic_unbounded_with_cse_and_loop_invariants_passes(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicUnboundedCseLoopSynergy.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

interface ILoopVm {
    function loopInvariant(bool condition) external pure;
}

contract Accumulator {
    uint256 public total;

    function add(uint256 amount) external returns (uint256) {
        require(amount <= 1e18);
        total += amount;
        return total;
    }
}

contract LoopHelper {
    ILoopVm internal constant loopVm =
        ILoopVm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function doubleLoop(uint256 n) external pure returns (uint256) {
        require(n <= 1e18);
        uint256 x = 0;
        for (uint256 i = 0; i < n; i++) {
            loopVm.loopInvariant(i <= n && x == 2 * i);
            x += 2;
        }
        return x;
    }
}

contract SymbolicUnboundedCseLoopSynergy is Test {
    ILoopVm internal constant loopVm =
        ILoopVm(address(uint160(uint256(keccak256("hevm cheat code")))));

    Accumulator acc;
    LoopHelper helper;

    function setUp() public {
        acc = new Accumulator();
        helper = new LoopHelper();
    }

    function checkCseAndLoopInvariant(uint256 a, uint256 b, uint256 n) external {
        require(a <= 1e18 && b <= 1e18 && n <= 1e18);
        uint256 t1 = acc.add(a);
        uint256 t2 = acc.add(b);
        assert(t1 == a);
        assert(t2 == a + b);

        uint256 x = 0;
        for (uint256 i = 0; i < n; i++) {
            loopVm.loopInvariant(i <= n && x == 2 * i);
            x += 2;
        }
        assert(x == 2 * n);

        // Callee containing `loopInvariant` falls back cleanly from CSE summary extraction to
        // inline inductive loop verification.
        assert(helper.doubleLoop(n) == 2 * n);
    }

    /// forge-config: default.symbolic.max_paths = 16
    function checkChcLoopInUnboundedMode(uint256 n) external pure {
        require(n <= 1e18);
        uint256 x = 0;
        for (uint256 i = 0; i < n; i++) {
            x += 2;
        }
        assert(x == 2 * n);
    }
}
"#,
    );

    let out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded",
            "--symbolic-cse",
            "--json",
            "--match-contract",
            "SymbolicUnboundedCseLoopSynergy",
        ])
        .assert_success()
        .get_output()
        .stdout
        .clone();

    let cse_loop = json_test_result(&out, "checkCseAndLoopInvariant(uint256,uint256,uint256)");
    assert_eq!(cse_loop["symbolic"]["status"], "pass");
    assert_eq!(cse_loop["symbolic"]["unbounded"], true);
    let stats = &cse_loop["symbolic"]["solver"]["stats"];
    assert!(
        stats["summaries_built"].as_u64().unwrap_or(0) >= 1,
        "expected summaries_built >= 1: {stats}"
    );
    assert!(
        stats["summary_hits"].as_u64().unwrap_or(0) >= 1,
        "expected summary_hits >= 1: {stats}"
    );

    let chc_loop = json_test_result(&out, "checkChcLoopInUnboundedMode(uint256)");
    assert_eq!(chc_loop["symbolic"]["status"], "pass");
    assert_eq!(chc_loop["symbolic"]["unbounded"], true);
}

// In `--symbolic-unbounded`, `EXTCODESIZE` / `EXTCODEHASH` / `EXTCODECOPY` on an unknown symbolic
// address must defer `Incomplete` rather than silently assuming the unknown account has empty code.
#[forgetest_init]
fn symbolic_unbounded_unknown_extcode_queries_fail_closed(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicUnboundedExtcode.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

contract KnownCodeTarget {
    function ping() external pure returns (uint256) {
        return 1;
    }
}

contract SymbolicUnboundedExtcode is Test {
    KnownCodeTarget helper;

    function setUp() public {
        helper = new KnownCodeTarget();
    }

    function check_unknown_extcodesize(address t) external view {
        vm.assume(t > address(0x100000) && t < address(0x200000));
        vm.assume(t != address(this) && t != address(helper));
        if (t.code.length > 0) {
            assertTrue(false);
        }
    }

    function check_unknown_extcodehash(address t) external view {
        vm.assume(t > address(0x100000) && t < address(0x200000));
        vm.assume(t != address(this) && t != address(helper));
        bytes32 h = t.codehash;
        if (h != bytes32(0) && h != keccak256("")) {
            assertTrue(false);
        }
    }

    function check_known_extcodesize_passes(address t) external view {
        vm.assume(t == address(helper));
        assertTrue(t.code.length > 0);
    }
}
"#,
    );

    let out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded",
            "--json",
            "--match-contract",
            "SymbolicUnboundedExtcode$",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();

    for sig in ["check_unknown_extcodesize(address)", "check_unknown_extcodehash(address)"] {
        let res = json_test_result(&out, sig);
        assert_eq!(res["symbolic"]["status"], "incomplete", "{res}");
        assert_eq!(res["symbolic"]["unbounded"], true);
        assert_eq!(
            res["symbolic"]["incomplete"]["reason"],
            "unsupported symbolic execution feature: symbolic code query may reach unknown external account in unbounded proof mode"
        );
    }

    let known = json_test_result(&out, "check_known_extcodesize_passes(address)");
    assert_eq!(known["symbolic"]["status"], "pass", "{known}");
    assert_eq!(known["symbolic"]["unbounded"], true);
}

// `vm.deal` / `vm.setNonce` on a symbolic address aliases it to a placeholder account, which must
// NOT bypass unknown-code guards on `CALL` or `EXTCODE*`. Meanwhile, `vm.etch` installs known code
// on the placeholder so calls and code queries succeed.
#[forgetest_init]
fn symbolic_unbounded_placeholder_unknown_code_guards(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicUnboundedPlaceholderCode.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

contract KnownHelper {
    function ping() external pure returns (uint256) {
        return 7;
    }
}

contract SymbolicUnboundedPlaceholderCode is Test {
    KnownHelper helper;

    function setUp() public {
        helper = new KnownHelper();
    }

    function check_deal_then_call_unknown(address u) external {
        vm.assume(u > address(0x100000) && u < address(0x200000));
        vm.assume(u != address(this) && u != address(helper));
        vm.deal(u, 1 ether);
        (bool ok,) = u.call("");
        assert(ok);
    }

    function check_deal_then_send_unknown(address u) external {
        vm.assume(u > address(0x100000) && u < address(0x200000));
        vm.assume(u != address(this) && u != address(helper));
        vm.deal(u, 1 ether);
        vm.deal(address(this), 1);
        (bool ok,) = u.call{value: 1}("");
        assert(ok);
    }

    function check_set_nonce_then_extcodesize(address a) external {
        vm.assume(a > address(0x100000) && a < address(0x200000));
        vm.assume(a != address(this) && a != address(helper));
        vm.setNonce(a, 5);
        assert(a.code.length == 0);
    }

    function check_etch_symbolic_address_works(address u) external {
        vm.assume(u > address(0x100000) && u < address(0x200000));
        vm.assume(u != address(this) && u != address(helper));
        vm.deal(u, 1 ether);
        // Runtime bytecode: STOP (0x00)
        vm.etch(u, hex"00");
        assertEq(u.code.length, 1);
        (bool ok,) = u.call("");
        assertTrue(ok);
    }
}
"#,
    );

    // Under `--symbolic-unbounded`: `deal + call` and `setNonce + extcodesize` must report
    // `Incomplete` (not `PASS`), while `etch` on a symbolic address still passes.
    let unbounded_out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded",
            "--json",
            "--match-contract",
            "SymbolicUnboundedPlaceholderCode$",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();

    let deal_call = json_test_result(&unbounded_out, "check_deal_then_call_unknown(address)");
    assert_eq!(deal_call["symbolic"]["status"], "incomplete", "{deal_call}");
    assert_eq!(
        deal_call["symbolic"]["incomplete"]["reason"],
        "unsupported symbolic execution feature: symbolic CALL target may reach unknown external code in unbounded proof mode"
    );

    let nonce_code = json_test_result(&unbounded_out, "check_set_nonce_then_extcodesize(address)");
    assert_eq!(nonce_code["symbolic"]["status"], "incomplete", "{nonce_code}");
    assert_eq!(
        nonce_code["symbolic"]["incomplete"]["reason"],
        "unsupported symbolic execution feature: symbolic code query may reach unknown external account in unbounded proof mode"
    );

    let etched = json_test_result(&unbounded_out, "check_etch_symbolic_address_works(address)");
    assert_eq!(etched["symbolic"]["status"], "pass", "{etched}");
    assert_eq!(etched["symbolic"]["unbounded"], true);

    // Normal `--symbolic` without `symbolic_call_targets = true` models an unknown account as
    // codeless, as it is in a concrete run without a fork, but never assumes that it accepts ether.
    let normal_out = cmd
        .forge_fuse()
        .args(["test", "--symbolic", "--json", "--match-test", "check_deal_then"])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let normal_call = json_test_result(&normal_out, "check_deal_then_call_unknown(address)");
    assert_eq!(normal_call["symbolic"]["status"], "pass", "{normal_call}");
    let normal_send = json_test_result(&normal_out, "check_deal_then_send_unknown(address)");
    assert_eq!(normal_send["symbolic"]["status"], "incomplete", "{normal_send}");
    assert_eq!(
        normal_send["symbolic"]["incomplete"]["reason"],
        "unsupported symbolic execution feature: symbolic CALL target has unknown code"
    );
}

// Bit-slice folding over `abi.encodePacked` (`Shr(And(Shl(x, l), mask), r)` and `Or`-lane reads)
// must recover concrete header fields and symbolic lanes with zero SMT queries.
#[forgetest_init]
fn symbolic_packed_lane_slices_fold_without_smt(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicPackedLanes.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

contract SymbolicPackedLanes is Test {
    function _pack(uint256 lanes, uint16 countA, uint16 countB) internal pure returns (uint256) {
        bytes32 word = bytes32(
            abi.encodePacked(
                uint96(lanes >> 128),
                uint32(lanes >> 96),
                uint32(lanes >> 64),
                uint32(lanes >> 32),
                uint32(lanes),
                countB,
                countA
            )
        );
        return uint256(word);
    }

    function check_packed_lanes_roundtrip(uint256 lanes) external pure {
        uint256 word = _pack(lanes, 1, 0);
        uint256 countA = word & type(uint16).max;
        uint256 countB = (word >> 16) & type(uint16).max;
        uint256 lane0 = (word >> 32) & type(uint32).max;
        uint256 lane1 = (word >> 64) & type(uint32).max;
        uint256 lane2 = (word >> 96) & type(uint32).max;
        uint256 lane3 = (word >> 128) & type(uint32).max;

        assertEq(countA, 1);
        assertEq(countB, 0);
        assertEq(lane0, lanes & type(uint32).max);
        assertEq(lane1, (lanes >> 32) & type(uint32).max);
        assertEq(lane2, (lanes >> 64) & type(uint32).max);
        assertEq(lane3, (lanes >> 96) & type(uint32).max);
    }

    function check_packed_lanes_negative_control(uint256 lanes) external pure {
        uint256 word = _pack(lanes, 1, 0);
        uint256 lane1 = (word >> 64) & type(uint32).max;
        assert(lane1 != 42);
    }
}
"#,
    );

    let pass_out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded",
            "--json",
            "--match-test",
            "^check_packed_lanes_roundtrip\\(",
        ])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let pass = json_test_result(&pass_out, "check_packed_lanes_roundtrip(uint256)");
    assert_eq!(pass["symbolic"]["status"], "pass", "{pass}");
    assert_eq!(pass["symbolic"]["unbounded"], true);
    assert_eq!(
        pass["symbolic"]["solver"]["stats"]["smt_queries"].as_u64(),
        Some(0),
        "expected packed lane roundtrip to fold with 0 SMT queries: {pass}"
    );

    let fail_out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded",
            "--json",
            "--match-test",
            "^check_packed_lanes_negative_control\\(",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let fail = json_test_result(&fail_out, "check_packed_lanes_negative_control(uint256)");
    assert_eq!(fail["symbolic"]["status"], "fail_counterexample", "{fail}");
    assert_eq!(fail["symbolic"]["replay"]["status"], "confirmed", "{fail}");
}

// Under `--symbolic --symbolic-unbounded` (even without `--symbolic-inductive`), an invariant
// counterexample that fails concrete replay (such as a weak `vm.loopInvariant` havoc violation)
// must fail closed as `incomplete` rather than falling back to concrete fuzzing and reporting PASS.
#[forgetest_init]
fn symbolic_unbounded_invariant_fails_closed_on_unreplayable_counterexample(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicUnboundedInvariantReplayFail.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

interface ILoopInvariantVm {
    function loopInvariant(bool condition) external pure;
}

contract WeakLoopHandler {
    ILoopInvariantVm internal constant loopVm =
        ILoopInvariantVm(address(uint160(uint256(keccak256("hevm cheat code")))));
    uint256 public bad;

    function run(uint256 n) external {
        if (n > 10) return;
        uint256 x = 0;
        for (uint256 i = 0; i < n; i++) {
            // Too weak: omits `x == 0`, so havoc allows `x == 7` post-loop even though concrete
            // runs always keep `x == 0` and `bad == 0`.
            loopVm.loopInvariant(i <= n);
        }
        if (x == 7) {
            bad = 1;
        }
    }
}

contract SymbolicUnboundedInvariantReplayFailTest is Test {
    WeakLoopHandler handler;

    function setUp() public {
        handler = new WeakLoopHandler();
        targetContract(address(handler));
    }

    function invariant_never_bad() public view {
        assertEq(handler.bad(), 0);
    }
}
"#,
    );

    let out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-unbounded",
            "--json",
            "--match-contract",
            "SymbolicUnboundedInvariantReplayFailTest$",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let res = json_test_result(&out, "invariant_never_bad()");
    assert_eq!(res["status"], "Failure", "{res}");
    assert_eq!(res["symbolic"]["status"], "incomplete", "{res}");
    assert_eq!(res["symbolic"]["unbounded"], true, "{res}");
}
