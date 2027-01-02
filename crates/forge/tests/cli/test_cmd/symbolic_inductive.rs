use super::symbolic_helpers::{
    assert_symbolic_engine, assert_symbolic_witness, json_test_result, read_artifact_ref,
};
use foundry_test_utils::{TestCommand, forgetest_init, str};
use serde_json::Value;

fn inductive_result(cmd: &mut TestCommand, test_name: &str, expect_success: bool) -> Value {
    let pattern = format!("^{test_name}\\(\\)$");
    let assert = cmd.args([
        "test",
        "--symbolic",
        "--symbolic-inductive",
        "--json",
        "--match-test",
        &pattern,
    ]);
    let output = if expect_success {
        assert.assert_success().get_output().stdout.clone()
    } else {
        assert.assert_failure().get_output().stdout.clone()
    };
    json_test_result(&output, &format!("{test_name}()"))
}

#[forgetest_init]
fn symbolic_inductive_proves_unbounded_vault_solvency(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicInductiveVault.t.sol",
        r#"
import "forge-std/Test.sol";

contract SolvencyVault {
    uint256 public totalAssets;
    uint256 public totalShares;

    constructor() {
        // Non-zero initial setup state ensures the inductive step symbolizes
        // mutable slots rather than freezing concrete setUp() writes.
        totalAssets = 100;
        totalShares = 100;
    }

    function deposit(uint256 amount) external {
        require(amount > 0 && amount <= 1e18);
        totalAssets += amount;
        totalShares += amount;
    }

    function donate(uint256 amount) external {
        require(amount <= 1e18);
        totalAssets += amount;
    }

    function withdraw(uint256 shares) external {
        require(shares > 0 && shares <= totalShares);
        totalShares -= shares;
        totalAssets -= shares;
    }
}

contract SymbolicInductiveVault is Test {
    SolvencyVault vault;

    function setUp() public {
        vault = new SolvencyVault();
        targetContract(address(vault));
        targetSender(address(this));
    }

    function invariant_solvency() public view {
        assertGe(vault.totalAssets(), vault.totalShares());
    }
}
"#,
    );

    let result = inductive_result(&mut cmd, "invariant_solvency", true);
    assert_eq!(result["status"], "Success");
    assert_eq!(result["symbolic"]["status"], "pass", "{}", result["symbolic"]["incomplete"]);
    assert_eq!(result["symbolic"]["bounds"]["inductive"], true);
    assert_eq!(result["symbolic"]["bounds"]["inductive_k"], 1);

    assert_symbolic_engine(cmd.forge_fuse().args([
        "test",
        "--symbolic-inductive",
        "--match-test",
        "invariant_solvency",
    ]))
    .success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicInductiveVault.t.sol:SymbolicInductiveVault
[PASS] invariant_solvency() ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);

    // Also verify FOUNDRY_SYMBOLIC_INDUCTIVE environment variable activation.
    cmd.forge_fuse().env("FOUNDRY_SYMBOLIC_INDUCTIVE", "true");
    let env_output = cmd
        .args(["test", "--json", "--match-test", "invariant_solvency"])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let env_result = json_test_result(&env_output, "invariant_solvency()");
    assert_eq!(env_result["status"], "Success");
    assert_eq!(env_result["symbolic"]["status"], "pass");
    assert_eq!(env_result["symbolic"]["bounds"]["inductive"], true);
}

#[forgetest_init]
fn symbolic_inductive_proves_ghost_state_on_test_contract(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicInductiveGhost.t.sol",
        r#"
import "forge-std/Test.sol";

contract GhostVault {
    uint256 public totalAssets;

    function deposit(uint256 amount) external {
        require(amount <= 1e18);
        totalAssets += amount;
    }

    function withdraw(uint256 amount) external {
        require(amount <= totalAssets);
        totalAssets -= amount;
    }
}

contract SymbolicInductiveGhost is Test {
    GhostVault vault;
    uint256 public ghostAssets;

    function setUp() public {
        vault = new GhostVault();
        targetContract(address(this));
        targetSender(address(this));
    }

    function handlerDeposit(uint256 amount) external {
        require(amount <= 1e18);
        vault.deposit(amount);
        ghostAssets += amount;
    }

    function handlerWithdraw(uint256 amount) external {
        require(amount <= ghostAssets);
        vault.withdraw(amount);
        ghostAssets -= amount;
    }

    function invariant_matchesGhost() public view {
        assertEq(vault.totalAssets(), ghostAssets);
    }
}
"#,
    );

    let result = inductive_result(&mut cmd, "invariant_matchesGhost", true);
    assert_eq!(result["status"], "Success");
    assert_eq!(result["symbolic"]["status"], "pass", "{}", result["symbolic"]["incomplete"]);
    assert_eq!(result["symbolic"]["bounds"]["inductive"], true);
}

#[forgetest_init]
fn symbolic_inductive_detects_base_case_violation(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicInductiveBaseCase.t.sol",
        r#"
import "forge-std/Test.sol";

contract BrokenInitTarget {
    uint256 public totalAssets = 10;
    uint256 public totalShares = 20;

    function deposit(uint256 amount) external {
        require(amount <= 1e18);
        totalAssets += amount;
        totalShares += amount;
    }
}

contract SymbolicInductiveBaseCase is Test {
    BrokenInitTarget target;

    function setUp() public {
        target = new BrokenInitTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    function invariant_solvency() public view {
        assertGe(target.totalAssets(), target.totalShares());
    }
}
"#,
    );

    let result = inductive_result(&mut cmd, "invariant_solvency", false);
    assert_eq!(result["status"], "Failure");
    assert_eq!(result["symbolic"]["status"], "fail_counterexample");
    assert_eq!(result["symbolic"]["replay"]["status"], "confirmed");
    assert_eq!(result["symbolic"]["inductive_phase"], "base_case");
}

#[forgetest_init]
fn symbolic_inductive_k2_catches_depth_one_base_case_bug(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicInductiveBaseCaseK2.t.sol",
        r#"
import "forge-std/Test.sol";

contract DepthOneBugTarget {
    uint256 public count;

    function trigger() external {
        count = 999;
    }
}

contract SymbolicInductiveBaseCaseK2 is Test {
    DepthOneBugTarget target;

    function setUp() public {
        target = new DepthOneBugTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    function invariant_countZero() public view {
        assertEq(target.count(), 0);
    }
}
"#,
    );

    let output = cmd
        .args([
            "test",
            "--symbolic",
            "--symbolic-inductive",
            "--symbolic-inductive-k",
            "2",
            "--json",
            "--match-test",
            "invariant_countZero",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "invariant_countZero()");
    assert_eq!(result["status"], "Failure");
    assert_eq!(result["symbolic"]["status"], "fail_counterexample");
    assert_eq!(result["symbolic"]["replay"]["status"], "confirmed");
    assert_eq!(result["symbolic"]["inductive_phase"], "base_case");
    assert_eq!(result["symbolic"]["bounds"]["inductive_k"], 2);
}

#[forgetest_init]
fn symbolic_inductive_detects_bug_in_inductive_step_and_replays(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicInductiveBug.t.sol",
        r#"
import "forge-std/Test.sol";

contract BuggyVault {
    uint256 public totalAssets;
    uint256 public totalShares;

    function deposit(uint256 amount) external {
        require(amount > 0 && amount <= 1e18);
        totalAssets += amount;
        totalShares += amount;
    }

    function buggyWithdraw(uint256 shares) external {
        require(shares > 0 && shares <= totalShares);
        // Bug: drains one extra asset unit when totalAssets > shares.
        require(totalAssets > shares);
        totalShares -= shares;
        totalAssets -= (shares + 1);
    }
}

contract SymbolicInductiveBug is Test {
    BuggyVault vault;

    function setUp() public {
        vault = new BuggyVault();
        targetContract(address(vault));
        targetSender(address(this));
    }

    function invariant_solvency() public view {
        assertGe(vault.totalAssets(), vault.totalShares());
    }
}
"#,
    );

    let result = inductive_result(&mut cmd, "invariant_solvency", false);
    assert_eq!(result["status"], "Failure");
    assert_eq!(result["symbolic"]["status"], "fail_counterexample");
    assert_eq!(result["symbolic"]["replay"]["status"], "confirmed");
    assert_eq!(result["symbolic"]["inductive_phase"], "inductive_step");

    let failures = result["invariant_failures"].as_array().expect("invariant failures");
    let failure = failures.first().expect("invariant failure");
    let reason = failure["reason"].as_str().expect("failure reason");
    assert!(
        reason.starts_with("inductive step counterexample"),
        "expected inductive step label in failure reason, got: {reason}"
    );

    let artifact_ref = &failure["artifact"];
    let artifact = read_artifact_ref(artifact_ref);
    assert_eq!(artifact["inductive_phase"], "inductive_step");
    assert!(
        !artifact["storage"].as_array().expect("pre-state storage").is_empty(),
        "expected concrete pre-state storage assignments in inductive artifact"
    );

    let artifact_path = artifact_ref["path"].as_str().expect("artifact path").to_string();
    assert_symbolic_witness(cmd.forge_fuse().args([
        "test",
        "--replay-symbolic-artifact",
        &artifact_path,
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicInductiveBug.t.sol:SymbolicInductiveBug
[FAIL: assertion failed: [..]]
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=buggyWithdraw(uint256) [ARGS]
 invariant_solvency() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_inductive_weak_invariant_then_strengthened(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicInductiveStrengthen.t.sol",
        r#"
import "forge-std/Test.sol";

contract PairedCounter {
    uint256 public a;
    uint256 public b;

    function step() external {
        require(a < 100);
        a += 1;
        b += 1;
    }

    function checkAndReset() external {
        if (a == b) {
            a = 0;
            b = 0;
        } else {
            // Unreachable from setUp() because a == b always holds,
            // but reachable from an arbitrary pre-state that only enforces b <= 100.
            b = 999;
        }
    }
}

contract SymbolicInductiveStrengthen is Test {
    PairedCounter target;

    function setUp() public {
        target = new PairedCounter();
        targetContract(address(target));
        targetSender(address(this));
    }

    function invariant_weakBounded() public view {
        assertLe(target.b(), 100);
    }

    function invariant_strengthenedBounded() public view {
        assertLe(target.b(), 100);
        assertEq(target.a(), target.b());
    }
}
"#,
    );

    // Weak invariant yields a confirmed inductive-step counterexample.
    let weak = inductive_result(&mut cmd, "invariant_weakBounded", false);
    assert_eq!(weak["status"], "Failure");
    assert_eq!(weak["symbolic"]["status"], "fail_counterexample");
    assert_eq!(weak["symbolic"]["replay"]["status"], "confirmed");
    assert_eq!(weak["symbolic"]["inductive_phase"], "inductive_step");

    // Strengthened invariant proves unboundedly with --symbolic-inductive.
    let strong = inductive_result(cmd.forge_fuse(), "invariant_strengthenedBounded", true);
    assert_eq!(strong["status"], "Success");
    assert_eq!(strong["symbolic"]["status"], "pass", "{}", strong["symbolic"]["incomplete"]);
    assert_eq!(strong["symbolic"]["bounds"]["inductive"], true);
}

#[forgetest_init]
fn symbolic_inductive_k_induction_depth_two(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicInductiveKTwo.t.sol",
        r#"
import "forge-std/Test.sol";

contract TwoInductiveMachine {
    uint256 public state;

    function advance() external {
        if (state == 0) {
            state = 1;
        } else if (state == 1) {
            state = 0;
        } else if (state == 3) {
            // Unreachable from setUp() (state == 0), breaks `state != 2` in 1 step,
            // but cannot survive a 2-step hypothesis `I(s0) && I(s1) => I(s2)`.
            state = 2;
        } else if (state == 2) {
            state = 2;
        } else {
            state = 0;
        }
    }
}

contract SymbolicInductiveKTwo is Test {
    TwoInductiveMachine machine;

    function setUp() public {
        machine = new TwoInductiveMachine();
        targetContract(address(machine));
        targetSender(address(this));
    }

    function invariant_neverTwo() public view {
        assertTrue(machine.state() != 2);
    }

    /// forge-config: default.symbolic.inductive = true
    /// forge-config: default.symbolic.inductive_k = 2
    function invariant_neverTwoInlineK2() public view {
        assertTrue(machine.state() != 2);
    }
}
"#,
    );

    // Fails at k = 1 with an inductive-step counterexample (state = 3 -> advance() -> state = 2).
    let k1 = inductive_result(&mut cmd, "invariant_neverTwo", false);
    assert_eq!(k1["status"], "Failure");
    assert_eq!(k1["symbolic"]["status"], "fail_counterexample");
    assert_eq!(k1["symbolic"]["replay"]["status"], "confirmed");
    assert_eq!(k1["symbolic"]["inductive_phase"], "inductive_step");
    assert_eq!(k1["symbolic"]["bounds"]["inductive_k"], 1);

    // Passes at k = 2 via CLI flag --symbolic-inductive-k 2 on the same project.
    let output = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-inductive",
            "--symbolic-inductive-k",
            "2",
            "--json",
            "--match-test",
            "invariant_neverTwo\\(\\)$",
        ])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let k2 = json_test_result(&output, "invariant_neverTwo()");
    assert_eq!(k2["status"], "Success");
    assert_eq!(k2["symbolic"]["status"], "pass", "{}", k2["symbolic"]["incomplete"]);
    assert_eq!(k2["symbolic"]["bounds"]["inductive"], true);
    assert_eq!(k2["symbolic"]["bounds"]["inductive_k"], 2);

    // Multi-step induction reports that block fields stay fixed between steps, as a semantic
    // assumption that leaves the proof a `PASS`.
    let block_env_category = |result: &Value| {
        result["symbolic"]["assumptions"]
            .as_array()
            .expect("assumptions")
            .iter()
            .find(|assumption| assumption["kind"] == "fixed_block_env")
            .map(|assumption| assumption["category"].clone())
    };
    assert_eq!(block_env_category(&k2), Some(Value::from("semantic_assumption")));
    assert_eq!(block_env_category(&k1), None);

    // Passes via inline forge-config without needing CLI flags.
    let inline_output = cmd
        .forge_fuse()
        .args(["test", "--json", "--match-test", "invariant_neverTwoInlineK2"])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let inline = json_test_result(&inline_output, "invariant_neverTwoInlineK2()");
    assert_eq!(inline["status"], "Success");
    assert_eq!(inline["symbolic"]["status"], "pass", "{}", inline["symbolic"]["incomplete"]);
    assert_eq!(inline["symbolic"]["bounds"]["inductive"], true);
    assert_eq!(inline["symbolic"]["bounds"]["inductive_k"], 2);
}

#[forgetest_init]
fn symbolic_inductive_invalid_k_and_missing_sender_report_incomplete(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicInductiveIncomplete.t.sol",
        r#"
import "forge-std/Test.sol";

contract SimpleCounter {
    uint256 public count;

    function inc() external {
        if (count < 10) {
            count += 1;
        }
    }
}

contract SymbolicInductiveIncomplete is Test {
    SimpleCounter counter;

    function setUp() public {
        counter = new SimpleCounter();
        targetContract(address(counter));
    }

    function invariant_bounded() public view {
        assertLe(counter.count(), 10);
    }
}
"#,
    );

    // Missing explicit targetSender reports incomplete rather than false PASS.
    let missing_sender = inductive_result(&mut cmd, "invariant_bounded", false);
    assert_eq!(missing_sender["status"], "Failure");
    assert_eq!(missing_sender["symbolic"]["status"], "incomplete");
    assert_eq!(
        missing_sender["symbolic"]["incomplete"]["reason"],
        "symbolic invariant execution requires explicit target senders"
    );

    // inductive_k = 0 reports incomplete.
    let output = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic-inductive",
            "--symbolic-inductive-k",
            "0",
            "--json",
            "--match-test",
            "invariant_bounded",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let zero_k = json_test_result(&output, "invariant_bounded()");
    assert_eq!(zero_k["status"], "Failure");
    assert_eq!(zero_k["symbolic"]["status"], "incomplete");
    assert_eq!(
        zero_k["symbolic"]["incomplete"]["reason"],
        "unsupported symbolic execution feature: symbolic.inductive_k must be at least 1"
    );
}

// An invariant with `fail_on_revert = true` and a reverting `loopInvariant` loop inside the handler
// must NOT return PASS under `--symbolic-inductive`.
#[forgetest_init]
fn symbolic_inductive_fail_on_revert_catches_loop_invariant_revert(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicInductiveLoopRevert.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

interface ILoopVm {
    function loopInvariant(bool condition) external pure;
}

contract RevertingLoopHandler {
    ILoopVm internal constant loopVm =
        ILoopVm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function run(uint256 n) external pure returns (uint256) {
        if (n > 100) return 0;
        uint256 s = 0;
        for (uint256 i = 0; i < n; i++) {
            loopVm.loopInvariant(i <= n && s == i);
            require(i != 5);
            s += 1;
        }
        return s;
    }
}

contract SymbolicInductiveLoopRevert is Test {
    RevertingLoopHandler handler;

    function setUp() public {
        handler = new RevertingLoopHandler();
        targetContract(address(handler));
        targetSender(address(this));
    }

    /// forge-config: default.invariant.fail_on_revert = true
    function invariant_no_revert() public pure {
        assertTrue(true);
    }
}
"#,
    );

    for extra_args in [&[][..], &["--symbolic-unbounded"][..]] {
        let mut args = vec![
            "test",
            "--symbolic",
            "--symbolic-inductive",
            "--json",
            "--match-test",
            "^invariant_no_revert\\(\\)$",
        ];
        args.extend_from_slice(extra_args);
        let out = cmd.forge_fuse().args(args).assert_failure().get_output().stdout.clone();
        let res = json_test_result(&out, "invariant_no_revert()");
        assert_ne!(res["symbolic"]["status"], "pass", "mode={extra_args:?} {res}");
    }
}

// k-induction must not leave mutable ETH balances, block environment, invariant contract storage,
// mutable contract pointers, or packed/user-named slots concrete.
#[forgetest_init]
fn symbolic_inductive_prestate_soundness_regressions(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicInductivePrestateSoundness.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

// (a) ETH balance mutation via vm.deal / balance accumulation.
contract EthBalanceTarget {
    Vm internal constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function fund() external {
        uint256 bal = address(this).balance;
        if (bal <= 10 ether) {
            vm.deal(address(this), bal + 1 ether);
        }
    }
}

contract SymbolicInductiveBalanceLeak is Test {
    EthBalanceTarget target;

    function setUp() public {
        target = new EthBalanceTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    function invariant_balance_le_one() public view {
        assertLe(address(target).balance, 1 ether);
    }
}

// (b) Block environment mutation via vm.warp.
contract WarpTarget {
    Vm internal constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function tick() external {
        if (block.timestamp < 100) {
            vm.warp(block.timestamp + 1);
        }
    }
}

contract SymbolicInductiveWarpLeak is Test {
    WarpTarget target;

    function setUp() public {
        target = new WarpTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    function invariant_timestamp_bounded() public view {
        assertLe(block.timestamp, 10);
    }
}

// (c) Callback into invariant test contract's own storage when test contract is not a direct target.
interface IBumpCallback {
    function bump() external;
}

contract CallbackTarget {
    IBumpCallback public immutable cb;

    constructor(IBumpCallback _cb) {
        cb = _cb;
    }

    function trigger() external {
        cb.bump();
    }
}

contract SymbolicInductiveCallbackLeak is Test {
    CallbackTarget target;
    uint256 public count;

    function setUp() public {
        target = new CallbackTarget(IBumpCallback(address(this)));
        targetContract(address(target));
        targetSender(address(this));
    }

    function bump() external {
        require(msg.sender == address(target));
        if (count < 10) {
            count += 1;
        }
    }

    function invariant_count_le_one() public view {
        assertLe(count, 1);
    }
}

// (d) Mutable contract pointer updated by `sw()`, causing a second handler `act()` to break the invariant.
contract PointerImpl {
    uint256 public immutable tag;

    constructor(uint256 _tag) {
        tag = _tag;
    }
}

contract MutablePointerTarget {
    PointerImpl public cur;
    PointerImpl public alt;
    bool public broken;

    constructor(PointerImpl _cur, PointerImpl _alt) {
        cur = _cur;
        alt = _alt;
    }

    function sw() external {
        cur = alt;
    }

    function act() external {
        if (address(cur) == address(alt)) {
            broken = true;
        }
    }
}

contract SymbolicInductiveMutablePointerLeak is Test {
    MutablePointerTarget target;

    function setUp() public {
        PointerImpl a = new PointerImpl(1);
        PointerImpl b = new PointerImpl(2);
        target = new MutablePointerTarget(a, b);
        targetContract(address(target));
        targetSender(address(this));
    }

    function invariant_not_broken() public view {
        assertFalse(target.broken());
    }
}

// (e) `uint8 n` packed beside `IS_TEST` in slot 0, plus user variables named `failed` and
// `_targetedCounter`.
contract SymbolicInductivePackedIsTestLeak is Test {
    uint8 public n;
    uint256 public _targetedCounter;

    function setUp() public {
        targetContract(address(this));
        targetSender(address(this));
    }

    function incPacked() external {
        if (n < 10) {
            n += 1;
        }
        if (_targetedCounter < 10) {
            _targetedCounter += 1;
        }
    }

    function invariant_packed_n_le_one() public view {
        assertLe(n, 1);
    }

    function invariant_user_targeted_le_one() public view {
        assertLe(_targetedCounter, 1);
    }
}
"#,
    );

    let cases = [
        ("SymbolicInductiveBalanceLeak", "invariant_balance_le_one()"),
        ("SymbolicInductiveWarpLeak", "invariant_timestamp_bounded()"),
        ("SymbolicInductiveCallbackLeak", "invariant_count_le_one()"),
        ("SymbolicInductiveMutablePointerLeak", "invariant_not_broken()"),
        ("SymbolicInductivePackedIsTestLeak", "invariant_packed_n_le_one()"),
        ("SymbolicInductivePackedIsTestLeak", "invariant_user_targeted_le_one()"),
    ];

    for extra_args in [&[][..], &["--symbolic-unbounded"][..]] {
        let mut args = vec![
            "test",
            "--symbolic",
            "--symbolic-inductive",
            "--json",
            "--match-path",
            "test/SymbolicInductivePrestateSoundness.t.sol",
        ];
        args.extend_from_slice(extra_args);
        let out = cmd.forge_fuse().args(args).assert_failure().get_output().stdout.clone();

        for (contract, sig) in cases {
            let res = json_test_result(&out, sig);
            assert_ne!(
                res["symbolic"]["status"], "pass",
                "contract={contract} sig={sig} mode={extra_args:?} {res}"
            );
            assert_eq!(
                res["symbolic"]["status"], "fail_counterexample",
                "expected confirmed inductive counterexample for {contract}::{sig} mode={extra_args:?}: {res}"
            );
            assert_eq!(
                res["symbolic"]["replay"]["status"], "confirmed",
                "expected confirmed replay for {contract}::{sig} mode={extra_args:?}: {res}"
            );
            assert_eq!(
                res["symbolic"]["inductive_phase"], "inductive_step",
                "expected inductive_step for {contract}::{sig} mode={extra_args:?}: {res}"
            );
        }
    }
}

// State that a transition changes outside symbolized storage must not cause a false `PASS`:
// - k-induction Phase 2 must symbolize `chain_id`, `gas_price`, and nonces AND fail closed on any
//   unmodeled state change (`new Child()` without cheatcodes at k=1 & k=2, `vm.blobhashes`,
//   `vm.mockCall`, `vm.startPrank`, `vm.etch`, `vm.store` on a codeless account).
// - `loopInvariant` storage havoc (`sstore(i, evil)`) must invalidate preserved `t_contract(...)`
//   fields so `use()` calling `g.ok()` cannot falsely pass.
// - Reverted handler calls that mutate surviving state (`vm.warp(1e30); revert();`) must recheck
//   `invariant` at k=1 and propagate into k>1.
#[forgetest_init]
fn symbolic_inductive_unmodeled_state_changes_fail_closed(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 0);

    prj.add_test(
        "SymbolicInductiveUnmodeledState.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

interface ILoopVm {
    function loopInvariant(bool condition) external pure;
}

// `new Child()` without cheatcodes (fails closed at k=1 and k=2).
contract SpawnedChild {
    function boom() external pure returns (bool) {
        return true;
    }
}

contract FactoryTarget {
    address public child;

    function deploy() external {
        child = address(new SpawnedChild());
    }

    function trigger() external view returns (bool) {
        if (child != address(0) && child.code.length > 0) {
            return SpawnedChild(child).boom();
        }
        return false;
    }
}

contract InductiveCreateChildTest is Test {
    FactoryTarget target;

    function setUp() public {
        target = new FactoryTarget();
        targetContract(address(target));
        targetSender(address(0xA11CE));
    }

    function invariant_no_boom() public view {
        assertFalse(target.trigger());
    }
}

// `vm.setNonce` leak.
contract NonceTarget {
    Vm internal constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function bump() external {
        uint64 cur = vm.getNonce(address(this));
        if (cur < 10) {
            vm.setNonce(address(this), cur + 1);
        }
    }
}

contract InductiveNonceTest is Test {
    NonceTarget target;

    function setUp() public {
        target = new NonceTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    function invariant_nonce_le_two() public view {
        assertLe(vm.getNonce(address(target)), 2);
    }
}

// `vm.chainId` leak.
contract ChainIdTarget {
    Vm internal constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function bump() external {
        if (block.chainid < 100) {
            vm.chainId(block.chainid + 1);
        }
    }
}

contract InductiveChainIdTest is Test {
    ChainIdTarget target;

    function setUp() public {
        vm.chainId(1);
        target = new ChainIdTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    function invariant_chainid_le_50() public view {
        assertLe(block.chainid, 50);
    }
}

// `vm.txGasPrice` leak.
contract GasPriceTarget {
    Vm internal constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function bump() external {
        if (tx.gasprice < 100) {
            vm.txGasPrice(tx.gasprice + 1);
        }
    }
}

contract InductiveGasPriceTest is Test {
    GasPriceTarget target;

    function setUp() public {
        target = new GasPriceTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    function invariant_gasprice_le_50() public view {
        assertLe(tx.gasprice, 50);
    }
}

// `vm.blobhashes` unmodeled mutation.
contract BlobhashTarget {
    Vm internal constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function setBlob() external {
        bytes32[] memory hashes = new bytes32[](1);
        hashes[0] = bytes32(uint256(1));
        vm.blobhashes(hashes);
    }
}

contract InductiveBlobhashesTest is Test {
    BlobhashTarget target;

    function setUp() public {
        target = new BlobhashTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    function invariant_blobhash_ok() public pure {
        assertTrue(true);
    }
}

// `vm.mockCall` unmodeled mutation.
contract MockTarget {
    Vm internal constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function installMock() external {
        vm.mockCall(address(0xBEEF), abi.encodeWithSignature("foo()"), abi.encode(uint256(1)));
    }
}

contract InductiveMockCallTest is Test {
    MockTarget target;

    function setUp() public {
        target = new MockTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    function invariant_mock_ok() public pure {
        assertTrue(true);
    }
}

// `vm.startPrank` unmodeled mutation.
contract PrankTarget {
    Vm internal constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function installPrank() external {
        vm.startPrank(address(0xCAFE));
    }
}

contract InductiveStartPrankTest is Test {
    PrankTarget target;

    function setUp() public {
        target = new PrankTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    function invariant_prank_ok() public pure {
        assertTrue(true);
    }
}

// `vm.etch` unmodeled mutation.
contract EtchTarget {
    Vm internal constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function installCode() external {
        vm.etch(address(0x123456), hex"600160005260206000f3");
    }
}

contract InductiveEtchTest is Test {
    EtchTarget target;

    function setUp() public {
        target = new EtchTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    function invariant_etch_ok() public pure {
        assertTrue(true);
    }
}

// `vm.store` on a codeless (un-symbolized) account.
contract CodelessStoreTarget {
    Vm internal constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function writeCodeless() external {
        vm.store(address(0xDEAD1234), bytes32(uint256(0)), bytes32(uint256(1)));
    }
}

contract InductiveCodelessStoreTest is Test {
    CodelessStoreTarget target;

    function setUp() public {
        target = new CodelessStoreTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    function invariant_codeless_store_ok() public pure {
        assertTrue(true);
    }
}

// `loopInvariant` havoc over a slot holding `Good g`, then `use()` calls `g.ok()`.
contract GoodCallee {
    function ok() external pure returns (bool) {
        return true;
    }
}

contract EvilCallee {
    function ok() external pure returns (bool) {
        return false;
    }
}

contract LoopHavocPointerTarget {
    ILoopVm internal constant loopVm =
        ILoopVm(address(uint160(uint256(keccak256("hevm cheat code")))));

    GoodCallee public g;
    address public immutable evil;
    bool public broken;

    constructor(GoodCallee _g, address _evil) {
        g = _g;
        evil = _evil;
    }

    function wipe(uint256 n) external {
        uint256 e = uint256(uint160(evil));
        for (uint256 i = 0; i < n; i++) {
            loopVm.loopInvariant(i <= n);
            assembly {
                sstore(i, e)
            }
        }
    }

    function use() external {
        if (!g.ok()) {
            broken = true;
        }
    }
}

contract InductiveLoopHavocPreservedFieldTest is Test {
    LoopHavocPointerTarget target;

    function setUp() public {
        GoodCallee good = new GoodCallee();
        EvilCallee evil = new EvilCallee();
        target = new LoopHavocPointerTarget(good, address(evil));
        targetContract(address(target));
        targetSender(address(0xA11CE));
    }

    function invariant_not_broken() public view {
        assertFalse(target.broken());
    }
}

// Reverted handler doing `vm.warp(1e30); revert();` against `block.timestamp < 1e20`.
contract RevertWarpTarget {
    Vm internal constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function warpAndRevert() external {
        vm.warp(1e30);
        revert("nope");
    }
}

contract InductiveRevertWarpTest is Test {
    RevertWarpTarget target;

    function setUp() public {
        target = new RevertWarpTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    function invariant_timestamp_lt_1e20() public view {
        assertLt(block.timestamp, 1e20);
    }
}
"#,
    );

    // 1. All k=1 tests under `--symbolic-inductive --symbolic-unbounded` must NEVER pass.
    let out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-inductive",
            "--symbolic-unbounded",
            "--json",
            "--match-path",
            "test/SymbolicInductiveUnmodeledState.t.sol",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();

    // Symbolized environment / nonce / revert-warp leaks must produce confirmed counterexamples.
    for sig in [
        "invariant_nonce_le_two()",
        "invariant_chainid_le_50()",
        "invariant_gasprice_le_50()",
        "invariant_timestamp_lt_1e20()",
    ] {
        let res = json_test_result(&out, sig);
        assert_eq!(res["symbolic"]["status"], "fail_counterexample", "sig={sig} {res}");
        assert_eq!(res["symbolic"]["replay"]["status"], "confirmed", "sig={sig} {res}");
        assert_eq!(res["symbolic"]["inductive_phase"], "inductive_step", "sig={sig} {res}");
    }

    // Unmodeled state mutations (`new Child()`, `blobhashes`, `mockCall`, `startPrank`, `etch`,
    // `vm.store` on codeless account) and `loopInvariant` storage havoc (over a preserved
    // contract pointer) must NEVER return `pass`.
    for sig in [
        "invariant_no_boom()",
        "invariant_blobhash_ok()",
        "invariant_mock_ok()",
        "invariant_prank_ok()",
        "invariant_etch_ok()",
        "invariant_codeless_store_ok()",
        "invariant_not_broken()",
    ] {
        let res = json_test_result(&out, sig);
        assert_ne!(res["symbolic"]["status"], "pass", "sig={sig} must not pass: {res}");
    }

    // 2. Verify `new Child()` ALSO fails closed at `k = 2`.
    let out_k2 = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-inductive",
            "--symbolic-inductive-k",
            "2",
            "--symbolic-unbounded",
            "--json",
            "--match-contract",
            "InductiveCreateChildTest$",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let k2_res = json_test_result(&out_k2, "invariant_no_boom()");
    assert_ne!(k2_res["symbolic"]["status"], "pass", "k=2 new Child() must not pass: {k2_res}");
}

// Out-of-memory halts and reverted `vm.deal` calls in invariant handlers follow concrete Forge:
// - A `try/catch` OOM pattern in an invariant handler under `--symbolic-inductive
//   --symbolic-unbounded --symbolic-unbounded-abi` must fail (not `PASS`).
// - A reverted top-level handler doing `vm.deal(...); revert();` drops the balance write just like
//   concrete Forge's `replay_persistent_writes` for failed root frames.
#[forgetest_init]
fn symbolic_inductive_unbounded_abi_oom_and_reverted_deal(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicInductiveOomAndDeal.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.25;

import "forge-std/Test.sol";

contract OomHandlerTarget {
    bool public broken;

    function al(bytes memory, uint256 n) external pure returns (bytes memory) {
        return new bytes(n);
    }

    function step(bytes memory d, uint256 n) external {
        if (n > 2 ** 40) return;
        try this.al(d, n) returns (bytes memory) {} catch {
            broken = true;
        }
    }
}

contract InductiveUnboundedAbiOomTest is Test {
    OomHandlerTarget target;

    function setUp() public {
        target = new OomHandlerTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    function invariant_not_broken() public view {
        assertFalse(target.broken());
    }
}

contract RevertDealTarget {
    Vm internal constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    address public constant VAULT = address(0xBEEF);

    function dealAndRevert() external {
        vm.deal(VAULT, 1 ether);
        revert("nope");
    }
}

contract InductiveRevertDealTest is Test {
    RevertDealTarget target;

    function setUp() public {
        target = new RevertDealTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    function invariant_vault_empty() public view {
        assertEq(target.VAULT().balance, 0);
    }
}
"#,
    );

    // The `try/catch` OOM pattern in an invariant handler MUST fail with counterexample.
    let oom_out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-inductive",
            "--symbolic-unbounded",
            "--symbolic-unbounded-abi",
            "--json",
            "--match-contract",
            "InductiveUnboundedAbiOomTest$",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let oom_res = json_test_result(&oom_out, "invariant_not_broken()");
    assert_eq!(oom_res["symbolic"]["status"], "fail_counterexample", "{oom_res}");
    assert_eq!(oom_res["symbolic"]["replay"]["status"], "confirmed", "{oom_res}");

    // Top-level `vm.deal(...); revert();` rolls back in concrete Forge, so the invariant holds
    // cleanly under `--symbolic-inductive --symbolic-unbounded`.
    let deal_out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-inductive",
            "--symbolic-unbounded",
            "--json",
            "--match-contract",
            "InductiveRevertDealTest$",
        ])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let deal_res = json_test_result(&deal_out, "invariant_vault_empty()");
    assert_eq!(deal_res["symbolic"]["status"], "pass", "{deal_res}");
}

// Under `--symbolic-inductive`, symbolic `vm.getNonce(a)` / `vm.getNonce(b)` reads must link
// equal 160-bit addresses (`a == b => getNonce(a) == getNonce(b)`) and never leak synthetic
// placeholder addresses into the serialized `inductive_prestate.nonces`.
#[forgetest_init]
fn symbolic_inductive_symbolic_nonces_link_and_avoid_placeholder_leak(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicInductiveSymbolicNonce.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

contract SymbolicNonceLinkTarget {
    Vm internal constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    bool public broken;

    function checkSameAddressSameNonce(address a, address b) external {
        uint64 na = vm.getNonce(a);
        uint64 nb = vm.getNonce(b);
        if (a == b && na != nb) {
            broken = true;
        }
    }
}

contract InductiveSymbolicNonceLinkTest is Test {
    SymbolicNonceLinkTarget target;

    function setUp() public {
        target = new SymbolicNonceLinkTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    function invariant_same_addr_same_nonce() public view {
        assertFalse(target.broken());
    }
}

contract SymbolicNonceLeakTarget {
    Vm internal constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    bool public broken;

    function trigger(address a) external {
        if (uint160(a) > 0x1000 && uint160(a) < 0x10000 && vm.getNonce(a) == 7) {
            broken = true;
        }
    }
}

contract InductiveSymbolicNonceLeakTest is Test {
    SymbolicNonceLeakTarget target;

    function setUp() public {
        target = new SymbolicNonceLeakTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    function invariant_not_triggered() public view {
        assertFalse(target.broken());
    }
}
"#,
    );

    let link_out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-inductive",
            "--symbolic-unbounded",
            "--json",
            "--match-contract",
            "InductiveSymbolicNonceLinkTest$",
        ])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let link_res = json_test_result(&link_out, "invariant_same_addr_same_nonce()");
    assert_eq!(link_res["symbolic"]["status"], "pass", "{link_res}");

    let leak_out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-inductive",
            "--symbolic-unbounded",
            "--json",
            "--match-contract",
            "InductiveSymbolicNonceLeakTest$",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let leak_res = json_test_result(&leak_out, "invariant_not_triggered()");
    assert_eq!(leak_res["symbolic"]["status"], "fail_counterexample", "{leak_res}");
    assert_eq!(leak_res["symbolic"]["replay"]["status"], "confirmed", "{leak_res}");

    // Read the written counterexample artifact and verify `inductive_prestate.nonces` records
    // `(witness_addr, 7)` and never leaks a `0xfe...` synthetic placeholder address.
    let failure = leak_res["invariant_failures"]
        .as_array()
        .and_then(|failures| failures.first())
        .expect("invariant failure");
    let artifact = read_artifact_ref(&failure["artifact"]);
    let calldata = artifact["calls"][0]["calldata"].as_str().expect("witness calldata");
    assert!(calldata.len() >= 40, "unexpected calldata: {calldata}");
    let witness_addr = format!("0x{}", &calldata[calldata.len() - 40..]).to_ascii_lowercase();
    let nonces = artifact["inductive_prestate"]["nonces"]
        .as_array()
        .expect("inductive_prestate.nonces array");
    assert!(
        nonces.iter().any(|entry| {
            entry[0].as_str().map(str::to_ascii_lowercase).as_deref() == Some(witness_addr.as_str())
                && entry[1].as_u64() == Some(7)
        }),
        "expected witness ({witness_addr}, 7) in inductive_prestate.nonces: {nonces:?}"
    );
    assert!(
        nonces.iter().all(|entry| {
            entry[0].as_str().is_some_and(|addr| !addr.to_ascii_lowercase().starts_with("0xfe"))
        }),
        "synthetic 0xfe... placeholder address leaked into inductive_prestate.nonces: {nonces:?}"
    );
}

// `afterInvariant` runs only at sequence end (depths >= `min_depth`), never on bare `setUp` or
// earlier intermediate base-case steps, matching concrete Forge and bounded symbolic execution.
#[forgetest_init]
fn symbolic_inductive_after_invariant_sequence_end_semantics(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 0);

    prj.add_test(
        "SymbolicInductiveAfterInvariant.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

contract CallCountingHandler {
    uint256 public calls;

    function inc() external {
        calls += 1;
    }
}

contract InductiveAfterInvariantPositiveTest is Test {
    CallCountingHandler handler;

    function setUp() public {
        handler = new CallCountingHandler();
        targetContract(address(handler));
        targetSender(address(0xA11CE));
    }

    function invariant_calls_ge_zero() public view {
        assertGe(handler.calls(), 0);
    }

    function afterInvariant() public view {
        require(handler.calls() > 0, "no calls made");
    }
}

contract InductiveAfterInvariantTwoCallsTest is Test {
    CallCountingHandler handler;

    function setUp() public {
        handler = new CallCountingHandler();
        targetContract(address(handler));
        targetSender(address(0xA11CE));
    }

    function invariant_calls_ge_zero() public view {
        assertGe(handler.calls(), 0);
    }

    function afterInvariant() public view {
        require(handler.calls() >= 2, "fewer than 2 calls");
    }
}

contract BreakingAfterInvariantHandler {
    bool public broken;

    function breakIt() external {
        broken = true;
    }
}

contract InductiveAfterInvariantNegativeTest is Test {
    BreakingAfterInvariantHandler handler;

    function setUp() public {
        handler = new BreakingAfterInvariantHandler();
        targetContract(address(handler));
        targetSender(address(0xA11CE));
    }

    function invariant_always_true() public pure {
        assertTrue(true);
    }

    function afterInvariant() public view {
        assertFalse(handler.broken());
    }
}
"#,
    );

    // Positive control (`k = 1` and `k = 2`): `afterInvariant` requiring `calls > 0` must pass
    // without falsely failing on the bare `setUp` state.
    for k in ["1", "2"] {
        let out = cmd
            .forge_fuse()
            .args([
                "test",
                "--symbolic",
                "--symbolic-inductive",
                "--symbolic-inductive-k",
                k,
                "--json",
                "--match-contract",
                "InductiveAfterInvariantPositiveTest$",
            ])
            .assert_success()
            .get_output()
            .stdout
            .clone();
        let res = json_test_result(&out, "invariant_calls_ge_zero()");
        assert_eq!(res["symbolic"]["status"], "pass", "k={k} {res}");
    }

    // With default fixed depth (`min_depth = 500`) and `k = 2`, step 1 is not a sequence end so
    // `afterInvariant` requiring `calls >= 2` must pass.
    let fixed_out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-inductive",
            "--symbolic-inductive-k",
            "2",
            "--json",
            "--match-contract",
            "InductiveAfterInvariantTwoCallsTest$",
        ])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let fixed_res = json_test_result(&fixed_out, "invariant_calls_ge_zero()");
    assert_eq!(fixed_res["symbolic"]["status"], "pass", "{fixed_res}");

    // Negative control: a real `afterInvariant` violation must still fail with a confirmed
    // counterexample.
    let neg_out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-inductive",
            "--json",
            "--match-contract",
            "InductiveAfterInvariantNegativeTest$",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let neg_res = json_test_result(&neg_out, "invariant_always_true()");
    assert_eq!(neg_res["symbolic"]["status"], "fail_counterexample", "{neg_res}");
    assert_eq!(neg_res["symbolic"]["replay"]["status"], "confirmed", "{neg_res}");

    // Under `depth_mode = "random"` (`min_depth = 1`), a concrete run can end after 1 call, so
    // `k = 2` must catch `require(handler.calls() >= 2)` in the base case.
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.invariant.depth_mode = foundry_config::InvariantDepthMode::Random;
    });
    let random_out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--symbolic-inductive",
            "--symbolic-inductive-k",
            "2",
            "--json",
            "--match-contract",
            "InductiveAfterInvariantTwoCallsTest$",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let random_res = json_test_result(&random_out, "invariant_calls_ge_zero()");
    assert_eq!(random_res["symbolic"]["status"], "fail_counterexample", "{random_res}");
    assert_eq!(random_res["symbolic"]["replay"]["status"], "confirmed", "{random_res}");
    assert_eq!(random_res["symbolic"]["inductive_phase"], "base_case", "{random_res}");
}
