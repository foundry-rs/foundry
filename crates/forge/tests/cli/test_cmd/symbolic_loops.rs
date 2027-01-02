use foundry_test_utils::{TestProject, forgetest_init, str};

use super::symbolic_helpers::{
    assert_symbolic, json_test_result, symbolic_contract_json, symbolic_test_json,
};

fn add_loop_vm_helper(prj: &TestProject) {
    prj.add_source(
        "LoopVm.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

interface ILoopVm {
    function loopInvariant(bool condition) external pure;
}

interface ISymbolicLoopVm {
    function loopInvariant(bool condition) external pure;
}

abstract contract LoopVmBase {
    ILoopVm internal constant loopVm =
        ILoopVm(address(uint160(uint256(keccak256("hevm cheat code")))));
    ISymbolicLoopVm internal constant loopSvm =
        ISymbolicLoopVm(0xF3993A62377BCd56AE39D773740A5390411E8BC9);
}
"#,
    );
}

#[forgetest_init]
fn symbolic_loop_invariant_unbounded_pure_and_svm(prj: _, cmd: _) {
    add_loop_vm_helper(&prj);
    prj.add_test(
        "SymbolicLoopInvariantPure.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

import "forge-std/Test.sol";
import {LoopVmBase} from "../src/LoopVm.sol";

contract SymbolicLoopInvariantPure is Test, LoopVmBase {
    function check_unbounded_for_exact(uint256 n) external pure {
        uint256 x = 0;
        for (uint256 i = 0; i < n; i++) {
            loopVm.loopInvariant(i <= n && x == 2 * i);
            x += 2;
        }
        assert(x == 2 * n);
    }

    function check_unbounded_for_parity(uint256 n) external pure {
        uint256 x = 0;
        for (uint256 i = 0; i < n; i++) {
            loopVm.loopInvariant(x % 2 == 0);
            x += 2;
        }
        assert(x % 2 == 0);
    }

    function check_unbounded_while_true(uint256 n) external pure {
        uint256 i = 0;
        uint256 x = 0;
        while (true) {
            loopVm.loopInvariant(i <= n && x == 2 * i);
            if (i >= n) break;
            x += 2;
            i++;
        }
        assert(x == 2 * n);
    }

    function check_unbounded_svm_compat(uint256 n) external pure {
        uint256 x = 0;
        for (uint256 i = 0; i < n; i++) {
            loopSvm.loopInvariant(i <= n && x == 2 * i);
            x += 2;
        }
        assert(x == 2 * n);
    }

    function test_concrete_loop_invariant_passes() external pure {
        uint256 x = 0;
        for (uint256 i = 0; i < 5; i++) {
            loopVm.loopInvariant(x == 2 * i);
            x += 2;
        }
        assertEq(x, 10);
    }

    function test_concrete_loop_invariant_fails() external pure {
        loopVm.loopInvariant(false);
    }
}
"#,
    );

    assert_symbolic(cmd.forge_fuse().args([
        "test",
        "--symbolic",
        "--match-test",
        "^check_unbounded_",
    ]))
    .success()
    .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 4 tests for test/SymbolicLoopInvariantPure.t.sol:SymbolicLoopInvariantPure
[PASS] check_unbounded_for_exact(uint256) ([METRICS])
[PASS] check_unbounded_for_parity(uint256) ([METRICS])
[PASS] check_unbounded_svm_compat(uint256) ([METRICS])
[PASS] check_unbounded_while_true(uint256) ([METRICS])
Suite result: ok. 4 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 4 tests passed, 0 failed, 0 skipped (4 total tests)

"#]]);

    // Concrete `forge test` treats `vm.loopInvariant(cond)` as an assertion.
    cmd.forge_fuse()
        .args(["test", "--match-test", "test_concrete_loop_invariant_passes"])
        .assert_success();
    cmd.forge_fuse()
        .args(["test", "--match-test", "test_concrete_loop_invariant_fails"])
        .assert_failure();
}

#[forgetest_init]
fn symbolic_loop_invariant_storage_and_havoc(prj: _, cmd: _) {
    add_loop_vm_helper(&prj);
    prj.add_test(
        "SymbolicLoopInvariantStorage.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

import "forge-std/Test.sol";
import {LoopVmBase} from "../src/LoopVm.sol";

contract SymbolicLoopInvariantStorage is Test, LoopVmBase {
    uint256 public total;
    uint256 public step = 3;
    mapping(uint256 => uint256) public buckets;
    uint256 public sentinel = 42;

    function check_storage_accumulator(uint256 n) external {
        total = 0;
        for (uint256 i = 0; i < n; i++) {
            loopVm.loopInvariant(i <= n && total == step * i);
            total += step;
        }
        assert(total == step * n);
    }

    function check_symbolic_mapping_write_conservatively_havocs(uint256 n) external {
        require(n > 0);
        for (uint256 i = 0; i < n; i++) {
            loopVm.loopInvariant(i <= n);
            buckets[i] = i;
        }
        // Symbolic storage key write havocs this account's storage overlay, so `sentinel`
        // (not mentioned in the invariant) is NOT assumed unchanged after the loop.
        assert(sentinel == 42);
    }
}
"#,
    );

    let pass_out = cmd
        .forge_fuse()
        .args(symbolic_test_json("^check_storage_accumulator\\("))
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let pass_res = json_test_result(&pass_out, "check_storage_accumulator(uint256)");
    assert_eq!(pass_res["symbolic"]["status"], "pass", "{pass_res}");

    let havoc_out = cmd
        .forge_fuse()
        .args(symbolic_test_json("^check_symbolic_mapping_write_conservatively_havocs\\("))
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let havoc_res =
        json_test_result(&havoc_out, "check_symbolic_mapping_write_conservatively_havocs(uint256)");
    assert_ne!(havoc_res["symbolic"]["status"], "pass", "{havoc_res}");
}

#[forgetest_init]
fn symbolic_loop_invariant_negative_controls(prj: _, cmd: _) {
    add_loop_vm_helper(&prj);
    prj.add_test(
        "SymbolicLoopInvariantNegative.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

import "forge-std/Test.sol";
import {LoopVmBase} from "../src/LoopVm.sol";

contract SymbolicLoopInvariantNegative is Test, LoopVmBase {
    // (a) Base case fails: x starts at 1, violating x % 2 == 0 on entry.
    function check_bad_base_case(uint256 n) external pure {
        uint256 x = 1;
        for (uint256 i = 0; i < n; i++) {
            loopVm.loopInvariant(x % 2 == 0);
            x += 2;
        }
        assert(x % 2 == 0);
    }

    // (b) Not inductive: holds on entry (i == 0, x == 0), broken by x += 2.
    function check_not_inductive(uint256 n) external pure {
        uint256 x = 0;
        for (uint256 i = 0; i < n; i++) {
            loopVm.loopInvariant(x == 0);
            x += 2;
        }
        assert(x == 0);
    }

    // (c) Bug inside loop body: fails when x reaches 6 (n >= 3).
    function check_bug_inside_body(uint256 n) external pure {
        uint256 x = 0;
        for (uint256 i = 0; i < n; i++) {
            loopVm.loopInvariant(i <= n && x == 2 * i);
            x += 2;
            assert(x != 6);
        }
        assert(x == 2 * n);
    }

    // (d) Post-condition not implied by invariant: invariant only tracks parity,
    //     which does NOT entail `x == 2 * n` after the loop.
    function check_post_not_implied_by_invariant(uint256 n) external pure {
        uint256 x = 0;
        for (uint256 i = 0; i < n; i++) {
            loopVm.loopInvariant(x % 2 == 0);
            x += 2;
        }
        assert(x == 2 * n);
    }

    // (e) Unsupported external CALL inside loop body fails closed as Incomplete.
    function check_unsupported_external_call_in_loop(uint256 n) external {
        require(n > 0);
        uint256 x = 0;
        for (uint256 i = 0; i < n; i++) {
            loopVm.loopInvariant(x % 2 == 0);
            (bool ok,) = address(0x1234).call("");
            require(ok);
            x += 2;
        }
        assert(x % 2 == 0);
    }
}
"#,
    );

    let out = cmd
        .forge_fuse()
        .args(symbolic_contract_json("SymbolicLoopInvariantNegative$"))
        .assert_failure()
        .get_output()
        .stdout
        .clone();

    // (a) Base case failure produces a replay-confirmed counterexample.
    let base = json_test_result(&out, "check_bad_base_case(uint256)");
    assert_eq!(base["symbolic"]["status"], "fail_counterexample", "{base}");
    assert_eq!(base["symbolic"]["replay"]["status"], "confirmed", "{base}");

    // (b) Non-inductive invariant is rejected (fails closed as incomplete, never passes).
    let non_ind = json_test_result(&out, "check_not_inductive(uint256)");
    assert_eq!(non_ind["symbolic"]["status"], "incomplete", "{non_ind}");
    assert_eq!(
        non_ind["symbolic"]["incomplete"]["reason"],
        "unsupported symbolic execution feature: loop invariant is not inductive",
        "{non_ind}"
    );

    // (c) Bug inside loop body is caught with a replay-confirmed counterexample.
    let body_bug = json_test_result(&out, "check_bug_inside_body(uint256)");
    assert_eq!(body_bug["symbolic"]["status"], "fail_counterexample", "{body_bug}");
    assert_eq!(body_bug["symbolic"]["replay"]["status"], "confirmed", "{body_bug}");

    // (d) Post-condition not implied by the weak invariant is rejected (never passes).
    let weak_post = json_test_result(&out, "check_post_not_implied_by_invariant(uint256)");
    assert_ne!(weak_post["symbolic"]["status"], "pass", "{weak_post}");

    // (e) Unsupported external CALL inside loop body fails closed as incomplete.
    let ext_call = json_test_result(&out, "check_unsupported_external_call_in_loop(uint256)");
    assert_eq!(ext_call["symbolic"]["status"], "incomplete", "{ext_call}");
}

#[forgetest_init]
fn symbolic_auto_chc_unbounded_loops(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicAutoChcLoop.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

contract SymbolicAutoChcLoop is Test {
    // Proved PASS for arbitrary uint256 n WITHOUT loopInvariant or loop_bound via Z3 Spacer CHC.
    function check_auto_counter_exact(uint256 n) external pure {
        uint256 acc = 0;
        for (uint256 i = 0; i < n; i++) {
            acc += 2;
        }
        assert(acc == 2 * n);
    }

    // Proved PASS for arbitrary uint256 n WITHOUT loopInvariant or loop_bound via Z3 Spacer CHC.
    function check_auto_counter_parity(uint256 n) external pure {
        uint256 acc = 0;
        for (uint256 i = 0; i < n; i++) {
            acc += 2;
        }
        assert(acc % 2 == 0);
    }

    // Negative control 1: real bug reachable in few iterations -> confirmed counterexample.
    function check_auto_counter_small_bug(uint256 n) external pure {
        uint256 acc = 0;
        for (uint256 i = 0; i < n; i++) {
            acc += 2;
        }
        assert(acc != 10);
    }

    // Negative control 2: real bug beyond path limit -> Spacer returns unsat, fails closed.
    function check_auto_counter_deep_bug(uint256 n) external pure {
        uint256 acc = 0;
        for (uint256 i = 0; i < n; i++) {
            acc += 2;
        }
        assert(acc != 10000);
    }

    // In-loop `MSIZE` after symbolic-offset `MLOAD` exceeds 512 bytes for `n = 20` (beyond
    // `--symbolic-max-paths 8`), so automatic CHC must not prove it safe.
    function check_auto_chc_in_loop_msize_bug(uint256 n) external pure {
        vm.assume(n <= 64);
        for (uint256 i = 0; i < n; i++) {
            uint256 off = (n - 1 - i) * 32;
            uint256 curMsize;
            assembly {
                pop(mload(off))
                curMsize := msize()
            }
            if (i + 1 == n) {
                assert(curMsize <= 512);
            }
        }
    }

    // Post-loop `MSIZE` after symbolic-offset `MLOAD` inside the loop also exceeds 512 bytes
    // for `n = 20`, so automatic CHC must not prove it safe.
    function check_auto_chc_post_loop_msize_bug(uint256 n) external pure {
        vm.assume(n <= 64);
        for (uint256 i = 0; i < n; i++) {
            uint256 off = (n - 1 - i) * 32;
            assembly {
                pop(mload(off))
            }
        }
        uint256 finalMsize;
        assembly {
            finalMsize := msize()
        }
        assert(finalMsize <= 512);
    }
}
"#,
    );

    let pass_out = cmd
        .forge_fuse()
        .args(symbolic_test_json("^check_auto_counter_(exact|parity)\\("))
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let exact = json_test_result(&pass_out, "check_auto_counter_exact(uint256)");
    assert_eq!(exact["symbolic"]["status"], "pass", "{exact}");
    let parity = json_test_result(&pass_out, "check_auto_counter_parity(uint256)");
    assert_eq!(parity["symbolic"]["status"], "pass", "{parity}");

    let small_bug_out = cmd
        .forge_fuse()
        .args(symbolic_test_json("^check_auto_counter_small_bug\\("))
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let small_bug = json_test_result(&small_bug_out, "check_auto_counter_small_bug(uint256)");
    assert_eq!(small_bug["symbolic"]["status"], "fail_counterexample", "{small_bug}");
    assert_eq!(small_bug["symbolic"]["replay"]["status"], "confirmed", "{small_bug}");

    let deep_bug_out = cmd
        .forge_fuse()
        .args(symbolic_test_json("^check_auto_counter_deep_bug\\("))
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let deep_bug = json_test_result(&deep_bug_out, "check_auto_counter_deep_bug(uint256)");
    assert_ne!(deep_bug["symbolic"]["status"], "pass", "{deep_bug}");

    let msize_out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-max-paths",
            "8",
            "--json",
            "--match-test",
            "^check_auto_chc_(in|post)_loop_msize_bug\\(",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    for sig in
        ["check_auto_chc_in_loop_msize_bug(uint256)", "check_auto_chc_post_loop_msize_bug(uint256)"]
    {
        let res = json_test_result(&msize_out, sig);
        assert_ne!(res["symbolic"]["status"], "pass", "{sig} must not falsely pass: {res}");
    }
}

#[forgetest_init]
fn symbolic_loop_invariant_post_loop_assert_eq(prj: _, cmd: _) {
    add_loop_vm_helper(&prj);
    prj.add_test(
        "SymbolicLoopInvariantAssertEq.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

import "forge-std/Test.sol";
import {LoopVmBase} from "../src/LoopVm.sol";

contract SymbolicLoopInvariantAssertEq is Test, LoopVmBase {
    event LoopDone(uint256 n, uint256 x);

    function check_post_loop_assert_eq(uint256 n) external pure {
        uint256 x = 0;
        for (uint256 i = 0; i < n; i++) {
            loopVm.loopInvariant(i <= n && x == 2 * i);
            x += 2;
        }
        assertEq(x, 2 * n);
    }

    function formatUint(uint256 value) internal pure returns (string memory) {
        if (value == 0) return "0";
        uint256 temp = value;
        uint256 digits;
        while (temp != 0) {
            digits++;
            temp /= 10;
        }
        bytes memory buffer = new bytes(digits);
        while (value != 0) {
            digits -= 1;
            buffer[digits] = bytes1(uint8(48 + uint256(value % 10)));
            value /= 10;
        }
        return string(buffer);
    }

    function check_post_loop_assert_eq_with_message_and_log(uint256 n) external {
        uint256 x = 0;
        for (uint256 i = 0; i < n; i++) {
            loopVm.loopInvariant(i <= n && x == 2 * i);
            x += 2;
        }
        emit LoopDone(n, x);
        if (x != 2 * n) {
            string memory msgStr = string.concat(
                "mismatch: got ",
                formatUint(x),
                " expected ",
                formatUint(2 * n),
                " for n=",
                formatUint(n)
            );
            emit log_named_string("error", msgStr);
            assertEq(x, 2 * n, msgStr);
        }
        assertEq(x, 2 * n, "loop accumulator mismatch");
        assertEq(x % 2, 0, "loop parity mismatch");
        assertEq(x / 2, n, "loop quotient mismatch");
        assertLe(n, x, "loop lower bound mismatch");
        assertGe(x, n, "loop upper bound mismatch");
        assertTrue(x == 2 * n, "loop bool mismatch");
        assertFalse(x != 2 * n, "loop false mismatch");
        assertEqDecimal(x, 2 * n, 18, "decimal mismatch");
    }

    function check_post_loop_assert_eq_counterexample(uint256 n) external pure {
        require(n > 0);
        uint256 x = 0;
        for (uint256 i = 0; i < n; i++) {
            loopVm.loopInvariant(i <= n && x == 2 * i);
            x += 2;
        }
        assertEq(x, 2 * n + 1);
    }

    function check_nested_loop_unsupported_call_still_fails_closed(uint256 n, uint256 m) external {
        require(n > 0 && m > 0);
        uint256 x = 0;
        for (uint256 i = 0; i < n; i++) {
            loopVm.loopInvariant(i <= n);
            for (uint256 j = 0; j < m; j++) {
                (bool ok,) = address(0x1234).call("");
                require(ok);
                x += 1;
            }
        }
        assertEq(x, x);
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
            "^check_post_loop_assert_eq(\\(|_with_message_and_log\\()",
        ])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let plain = json_test_result(&pass_out, "check_post_loop_assert_eq(uint256)");
    assert_eq!(plain["symbolic"]["status"], "pass", "{plain}");
    assert_eq!(plain["symbolic"]["unbounded"], true, "{plain}");
    let with_msg =
        json_test_result(&pass_out, "check_post_loop_assert_eq_with_message_and_log(uint256)");
    assert_eq!(with_msg["symbolic"]["status"], "pass", "{with_msg}");
    assert_eq!(with_msg["symbolic"]["unbounded"], true, "{with_msg}");

    let fail_out = cmd
        .forge_fuse()
        .args(symbolic_test_json("^check_post_loop_assert_eq_counterexample\\("))
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let fail = json_test_result(&fail_out, "check_post_loop_assert_eq_counterexample(uint256)");
    assert_eq!(fail["symbolic"]["status"], "fail_counterexample", "{fail}");
    assert_eq!(fail["symbolic"]["replay"]["status"], "confirmed", "{fail}");

    let nested_out = cmd
        .forge_fuse()
        .args(symbolic_test_json("^check_nested_loop_unsupported_call_still_fails_closed\\("))
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let nested = json_test_result(
        &nested_out,
        "check_nested_loop_unsupported_call_still_fails_closed(uint256,uint256)",
    );
    assert_eq!(nested["symbolic"]["status"], "incomplete", "{nested}");
}

// CHC loop proving must not run inside nested calls where returning `Halt` would discard the
// caller's post-call assertions.
#[forgetest_init]
fn symbolic_chc_nested_call_does_not_discard_caller_assertions(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicChcNestedCall.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

contract NestedLoopCallee {
    uint256 public total;

    function run(uint256 n) external {
        uint256 s = 0;
        for (uint256 i = 0; i < n; i++) {
            s += 1;
        }
        total = s + 1;
    }
}

contract SymbolicChcNestedCall is Test {
    NestedLoopCallee sub;

    function setUp() public {
        sub = new NestedLoopCallee();
    }

    /// forge-config: default.symbolic.max_paths = 64
    function check_nested_chc_cannot_hide_caller_bug(uint256 n, uint256 m) external {
        uint256 acc = 0;
        for (uint256 j = 0; j < m; j++) {
            acc += 1;
        }
        assertEq(acc, m);
        sub.run(n);
        assertEq(sub.total(), 0);
    }
}
"#,
    );

    let out = cmd
        .forge_fuse()
        .args(symbolic_test_json("^check_nested_chc_cannot_hide_caller_bug\\("))
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let res = json_test_result(&out, "check_nested_chc_cannot_hide_caller_bug(uint256,uint256)");
    assert_ne!(res["symbolic"]["status"], "pass", "{res}");
}

// Covers observable reverts inside `loopInvariant`, havoc'd `returndatasize()`, and clear
// diagnostics when a havoc'd loop violation does not replay.
#[forgetest_init]
fn symbolic_loop_invariant_reverts_returndata_and_diagnostic(prj: _, cmd: _) {
    add_loop_vm_helper(&prj);
    prj.add_test(
        "SymbolicLoopSoundnessRegressions.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

import "forge-std/Test.sol";
import {LoopVmBase} from "../src/LoopVm.sol";

contract LoopRevertCallee is LoopVmBase {
    function run(uint256 n) external pure returns (uint256) {
        uint256 s = 0;
        for (uint256 i = 0; i < n; i++) {
            loopVm.loopInvariant(i <= n && s == i);
            require(i != 5);
            s += 1;
        }
        return s;
    }
}

contract Returns64Bytes {
    function pair() external pure returns (uint256, uint256) {
        return (1, 2);
    }
}

contract SymbolicLoopSoundnessRegressions is Test, LoopVmBase {
    LoopRevertCallee callee;
    Returns64Bytes ret64;

    function setUp() public {
        callee = new LoopRevertCallee();
        ret64 = new Returns64Bytes();
    }

    // `try/catch` observes revert inside loopInvariant body.
    function check_try_catch_observes_loop_revert(uint256 n) external view {
        vm.assume(n <= 100);
        try callee.run(n) {} catch {
            assert(false);
        }
    }

    // A low-level call observes revert inside loopInvariant body.
    function check_low_level_call_observes_loop_revert(uint256 n) external view {
        vm.assume(n <= 100);
        (bool ok,) = address(callee).staticcall(abi.encodeCall(callee.run, (n)));
        assert(ok);
    }

    // The loop havoc must cover return data, so a stale pre-loop `returndatasize()` is not kept.
    function check_returndatasize_havoc_in_loop(uint256 n) external view {
        vm.assume(n <= 100);
        ret64.pair();
        for (uint256 i = 0; i < n; i++) {
            uint256 z;
            assembly {
                z := returndatasize()
            }
            loopVm.loopInvariant(i <= n);
            if (i > 0) {
                assert(z == 64);
            }
        }
    }

    // A weak invariant causing a havoc'd failure that cannot concretely replay gives a clear
    // loop-invariant diagnostic instead of generic replay mismatch text.
    function check_weak_invariant_havoc_diagnostic(uint256 n) external pure {
        uint256 x = 0;
        for (uint256 i = 0; i < n; i++) {
            loopVm.loopInvariant(x % 2 == 0);
            x += 2;
        }
        assert(x == 2 * n);
    }
}
"#,
    );

    for extra_args in [&[][..], &["--symbolic-unbounded"][..]] {
        let mut args = vec![
            "test",
            "--symbolic",
            "--json",
            "--match-contract",
            "SymbolicLoopSoundnessRegressions$",
        ];
        args.extend_from_slice(extra_args);
        let out = cmd.forge_fuse().args(args).assert_failure().get_output().stdout.clone();

        for sig in [
            "check_try_catch_observes_loop_revert(uint256)",
            "check_low_level_call_observes_loop_revert(uint256)",
            "check_returndatasize_havoc_in_loop(uint256)",
        ] {
            let res = json_test_result(&out, sig);
            assert_ne!(res["symbolic"]["status"], "pass", "mode={extra_args:?} {res}");
        }

        let diag = json_test_result(&out, "check_weak_invariant_havoc_diagnostic(uint256)");
        assert_eq!(diag["symbolic"]["status"], "incomplete", "{diag}");
        assert_eq!(
            diag["symbolic"]["incomplete"]["reason"],
            "loop invariant violation (or body assertion failure from havoc'd loop state) did not \
             concretely replay from initial state; strengthen the loop invariant or fix the loop \
             body",
            "mode={extra_args:?} {diag}"
        );
    }
}

// `loopInvariant` helper reuse and non-fatal assertions must stay sound:
// - Calling the same `inv` helper twice in one iteration must not prune before the rest of the loop
//   body (`if (i == 5) s = 777;`).
// - Calling the same `inv` helper from a nested `for` loop must not pass.
// - Non-fatal assertion failures (`vm.assertTrue(i != 5)` / `assertTrue(i != 5)` with
//   `assertions_revert = false`) inside an annotated loop must not be lost at the back-edge.
#[forgetest_init]
fn symbolic_loop_invariant_double_call_nested_and_nonfatal_assert(prj: _, cmd: _) {
    add_loop_vm_helper(&prj);
    prj.add_test(
        "SymbolicLoopHelperReuse.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

import "forge-std/Test.sol";
import {LoopVmBase} from "../src/LoopVm.sol";

contract SymbolicLoopHelperReuse is Test, LoopVmBase {
    function inv(uint256 i, uint256 s, uint256 n) internal pure {
        loopVm.loopInvariant(i <= n && s == i);
    }

    // `inv` reached twice in the same iteration hides `if (i == 5) s = 777;`.
    function check_double_inv_in_while(uint256 n) external pure {
        uint256 i = 0;
        uint256 s = 0;
        while (true) {
            inv(i, s, n);
            if (i >= n) break;
            inv(i, s, n);
            if (i == 5) {
                s = 777;
            }
            unchecked {
                i += 1;
                s += 1;
            }
        }
        assert(s == n);
    }

    // Same `inv` helper called from a nested `for` loop.
    function check_same_inv_in_nested_for(uint256 n, uint256 m) external pure {
        uint256 s = 0;
        for (uint256 i = 0; i < n; i++) {
            inv(i, s, n);
            for (uint256 j = 0; j < m; j++) {
                inv(i, s, n);
                if (i == 3 && j == 0) {
                    s = 999;
                }
            }
            unchecked {
                s += 1;
            }
        }
        assert(s == n);
    }

    // `vm.assertTrue(i != 5)` with `assertions_revert = false` inside annotated loop.
    function check_nonfatal_vm_assert_true_in_loop(uint256 n) external pure {
        uint256 x = 0;
        for (uint256 i = 0; i < n; i++) {
            loopVm.loopInvariant(i <= n && x == 2 * i);
            vm.assertTrue(i != 5);
            unchecked {
                x += 2;
            }
        }
        assert(x == 2 * n);
    }

    // forge-std `assertTrue(i != 5)` (default `assertions_revert = false`) inside
    // annotated loop.
    function check_nonfatal_std_assert_true_in_loop(uint256 n) external {
        uint256 x = 0;
        for (uint256 i = 0; i < n; i++) {
            loopVm.loopInvariant(i <= n && x == 2 * i);
            assertTrue(i != 5);
            unchecked {
                x += 2;
            }
        }
        assert(x == 2 * n);
    }

    // Earlier loop iterations expand `MSIZE` via symbolic-offset `MLOAD` even though the final
    // exiting iteration reads offset 0; post-loop `msize() <= 256` fails concretely at `n = 20`.
    function check_downward_mload_msize_expansion(uint256 n) external pure {
        vm.assume(n <= 32);
        for (uint256 i = 0; i < n; i++) {
            loopVm.loopInvariant(i <= n);
            uint256 off = (n - 1 - i) * 32;
            assembly {
                pop(mload(off))
            }
        }
        uint256 finalMsize;
        assembly {
            finalMsize := msize()
        }
        assert(finalMsize <= 256);
    }

    // Reading `MSIZE` inside a `loopInvariant` body must fail closed even before any `MSTORE`.
    function check_msize_read_in_loop_body(uint256 n) external pure {
        vm.assume(n <= 32);
        uint256 seen;
        for (uint256 i = 0; i < n; i++) {
            loopVm.loopInvariant(i <= n);
            assembly {
                seen := msize()
            }
            uint256 off = (n - 1 - i) * 32;
            assembly {
                pop(mload(off))
            }
        }
        assert(seen <= 256);
    }
}
"#,
    );

    for extra_args in [&[][..], &["--symbolic-unbounded"][..]] {
        let mut args =
            vec!["test", "--symbolic", "--json", "--match-contract", "SymbolicLoopHelperReuse$"];
        args.extend_from_slice(extra_args);
        let out = cmd.forge_fuse().args(args).assert_failure().get_output().stdout.clone();

        for sig in [
            "check_double_inv_in_while(uint256)",
            "check_same_inv_in_nested_for(uint256,uint256)",
            "check_nonfatal_vm_assert_true_in_loop(uint256)",
            "check_nonfatal_std_assert_true_in_loop(uint256)",
            "check_downward_mload_msize_expansion(uint256)",
            "check_msize_read_in_loop_body(uint256)",
        ] {
            let res = json_test_result(&out, sig);
            assert_ne!(
                res["symbolic"]["status"], "pass",
                "sig={sig} mode={extra_args:?} must not pass: {res}"
            );
        }
    }
}

// Plain `if` branches without any loop back edge must not trigger a redundant CHC retry pass when
// hitting `max_paths`.
#[forgetest_init]
fn symbolic_loop_free_branches_do_not_trigger_chc_retry(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicLoopFreeBranches.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

contract SymbolicLoopFreeBranches {
    function check_eight_branches(
        bool b0,
        bool b1,
        bool b2,
        bool b3,
        bool b4,
        bool b5,
        bool b6,
        bool b7
    ) external pure returns (uint256 acc) {
        if (b0) acc += 1;
        if (b1) acc += 2;
        if (b2) acc += 4;
        if (b3) acc += 8;
        if (b4) acc += 16;
        if (b5) acc += 32;
        if (b6) acc += 64;
        if (b7) acc += 128;
        assert(acc <= 255);
    }
}
"#,
    );

    let out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-max-paths",
            "200",
            "--json",
            "--match-contract",
            "SymbolicLoopFreeBranches$",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let res =
        json_test_result(&out, "check_eight_branches(bool,bool,bool,bool,bool,bool,bool,bool)");
    assert_eq!(res["symbolic"]["status"], "incomplete", "{res}");
    assert_eq!(res["symbolic"]["solver"]["stats"]["paths"], 200, "{res}");
}

// Automatic CHC loop proving must fail closed when the loop body reads storage (`SLOAD`), so a
// loop-index-dependent storage read is never promoted to a loop-invariant parameter and falsely
// proven safe.
#[forgetest_init]
fn symbolic_chc_rejects_loop_index_dependent_sload(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicChcSload.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

contract SymbolicChcSload {
    function setUp() public {
        assembly {
            sstore(5, 1)
        }
    }

    function check_raw_sload_loop_not_false_pass(uint256 n) external view {
        uint256 total = 0;
        for (uint256 i = 0; i < n; i++) {
            uint256 v;
            assembly {
                v := sload(i)
            }
            unchecked {
                total += v;
            }
        }
        assert(total == 0);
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
            "SymbolicChcSload$",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let res = json_test_result(&out, "check_raw_sload_loop_not_false_pass(uint256)");
    assert_eq!(res["symbolic"]["status"], "fail_counterexample", "{res}");
    assert_eq!(res["symbolic"]["replay"]["status"], "confirmed", "{res}");
}

// Looking ahead past the exit of a loop must not record the header that a second call of the same
// helper reaches: proving the first call from there skips every state in which its loop ran, so a
// wrong assertion on its result passes.
#[forgetest_init]
fn symbolic_loop_invariant_helper_called_twice_not_false_pass(prj: _, cmd: _) {
    add_loop_vm_helper(&prj);
    prj.add_test(
        "SymbolicLoopHelperTwice.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

import {LoopVmBase} from "../src/LoopVm.sol";

contract SymbolicLoopHelperTwice is LoopVmBase {
    function count(uint256 n, uint256 step) internal pure returns (uint256 x) {
        for (uint256 i = 0; i < n; i++) {
            loopVm.loopInvariant(x % 2 == 0);
            unchecked {
                x += step;
            }
        }
    }

    function check_first_result_not_false_pass(uint256 n, uint256 k) external pure {
        uint256 first = count(n, 2);
        count(k, 4);
        assert(first == 0);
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
            "SymbolicLoopHelperTwice$",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let res = json_test_result(&out, "check_first_result_not_false_pass(uint256,uint256)");
    assert_eq!(res["symbolic"]["status"], "incomplete", "{res}");
}

// The same for automatic CHC loop proving, which needs neither a flag nor an annotation. The
// assertion fails for `n = 4500` with `add`.
#[forgetest_init]
fn symbolic_chc_helper_called_twice_not_false_pass(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicChcHelperTwice.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

contract SymbolicChcHelperTwice {
    function count(uint256 n, uint256 step, bool add) internal pure returns (uint256 x) {
        for (uint256 i = 0; i < n; i++) {
            if (add) {
                unchecked {
                    x += step;
                }
            }
        }
    }

    function check_first_result_not_false_pass(uint256 n, uint256 k, bool add) external pure {
        uint256 first = count(n, 2, add);
        count(k, 4, add);
        assert(first != 9000);
    }
}
"#,
    );

    let out = cmd
        .forge_fuse()
        .args(["test", "--symbolic", "--json", "--match-contract", "SymbolicChcHelperTwice$"])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let res = json_test_result(&out, "check_first_result_not_false_pass(uint256,uint256,bool)");
    assert_eq!(res["symbolic"]["status"], "incomplete", "{res}");
}

// A recursive helper keeps growing the abstract stack of the static loop scan, which must still
// give up quickly.
#[forgetest_init]
fn symbolic_chc_recursive_helper_stays_bounded(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicChcRecursion.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

contract SymbolicChcRecursion {
    function total(uint256 depth, uint256 n) internal pure returns (uint256 x) {
        for (uint256 i = 0; i < n; i++) {
            unchecked {
                x += 2;
            }
        }
        if (depth > 0) {
            unchecked {
                x += total(depth - 1, n);
            }
        }
    }

    function check_recursion(uint256 n) external pure {
        assert(total(1, n) != 9000);
    }
}
"#,
    );

    let out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-max-paths",
            "32",
            "--json",
            "--match-contract",
            "SymbolicChcRecursion$",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let res = json_test_result(&out, "check_recursion(uint256)");
    assert_eq!(res["symbolic"]["status"], "incomplete", "{res}");
}
