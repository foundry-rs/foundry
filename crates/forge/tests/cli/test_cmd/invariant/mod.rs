use alloy_primitives::{Address, U256, address, bytes, keccak256};
use foundry_config::fs_permissions::PathPermission;
use foundry_test_utils::{
    TestCommand, forgetest_init, snapbox::cmd::OutputAssert, str, util::OutputExt,
};
use std::{
    process::Stdio,
    thread,
    time::{Duration, Instant},
};

mod common;
mod handler;
mod snapshot;
mod storage;
mod target;

fn assert_invariant(cmd: &mut TestCommand) -> OutputAssert {
    cmd.assert_with(&[
        ("[RUNS]", r"runs: \d+, calls: \d+, reverts: \d+"),
        ("[SEQUENCE]", r"\[Sequence\].*(\n\t\t.*)*"),
        ("[STATS]", r"╭[\s\S]*?╰.*"),
    ])
}

#[forgetest_init]
fn warns_for_ignored_bool_invariant_return(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 2;
        config.invariant.depth = 2;
    });
    prj.add_test(
        "InvariantReturns.t.sol",
        r#"
contract Handler {
    uint256 public value;

    function increment() external {
        value++;
    }
}

contract BoolInvariantTest {
    Handler handler;

    function setUp() public {
        handler = new Handler();
    }

    function invariant_returnsFalse() public pure returns (bool) {
        return false;
    }
}

contract NoReturnInvariantTest {
    Handler handler;

    function setUp() public {
        handler = new Handler();
    }

    function invariant_noReturn() public pure {}
}

contract OptimizationInvariantTest {
    Handler handler;

    function setUp() public {
        handler = new Handler();
    }

    function invariant_optimization() public view returns (int256) {
        return int256(handler.value());
    }
}
   "#,
    );

    assert_invariant(cmd.args(["test", "--mc", "BoolInvariantTest"]))
        .success()
        .stdout_eq(str![[r#"
...
[PASS] invariant_returnsFalse() ([RUNS])
...
"#]])
        .stderr_eq(str![[r#"
Warning: Invariant function `invariant_returnsFalse()` returns `bool`, but its return value is ignored; use assertions or revert to indicate failure.

"#]]);

    cmd.forge_fuse()
        .args(["test", "--mc", "NoReturnInvariantTest"])
        .assert_success()
        .stderr_eq(str![""]);

    cmd.forge_fuse()
        .args(["test", "--mc", "OptimizationInvariantTest"])
        .assert_success()
        .stderr_eq(str![""]);
}

// Tests that a persisted failure doesn't fail due to assume revert if test driver is changed.
#[forgetest_init]
fn should_not_fail_replay_assume(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.fail_on_revert = true;
        config.invariant.max_assume_rejects = 10;
    });

    // Add initial test that breaks invariant.
    prj.add_test(
        "AssumeTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract AssumeHandler is Test {
    function fuzzMe(uint256 a) public {
        require(false, "Invariant failure");
    }
}

contract AssumeTest is Test {
    function setUp() public {
        AssumeHandler handler = new AssumeHandler();
    }
    function invariant_assume() public {}
}
     "#,
    );

    cmd.args(["test", "--mt", "invariant_assume"]).assert_failure().stdout_eq(str![[r#"
...
[FAIL: Invariant failure]
...
"#]]);

    // Change test to use assume instead require. Same test should fail with too many inputs
    // rejected message instead persisted failure revert.
    prj.add_test(
        "AssumeTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract AssumeHandler is Test {
    function fuzzMe(uint256 a) public {
        vm.assume(false);
    }
}

contract AssumeTest is Test {
    function setUp() public {
        AssumeHandler handler = new AssumeHandler();
    }
    function invariant_assume() public {}
}
     "#,
    );

    cmd.assert_failure().stdout_eq(str![[r#"
...
[FAIL: `vm.assume` rejected too many inputs (10 allowed)] invariant_assume() (runs: 0, calls: 0, reverts: 0)
...
"#]]);
}

// Test too many inputs rejected for `assumePrecompile`/`assumeForgeAddress`.
// <https://github.com/foundry-rs/foundry/issues/9054>
#[forgetest_init]
fn should_revert_with_assume_code(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.fail_on_revert = true;
        config.invariant.max_assume_rejects = 10;
        config.fuzz.seed = Some(U256::from(100u32));
    });

    // Add initial test that breaks invariant.
    prj.add_test(
        "AssumeTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract BalanceTestHandler is Test {
    address public ref = address(1412323);
    address alice;

    constructor(address _alice) {
        alice = _alice;
    }

    function increment(uint256 amount_, address addr) public {
        assumeNotPrecompile(addr);
        assumeNotForgeAddress(addr);
        assertEq(alice.balance, 100_000 ether);
    }
}

contract BalanceAssumeTest is Test {
    function setUp() public {
        address alice = makeAddr("alice");
        vm.deal(alice, 100_000 ether);
        targetSender(alice);
        BalanceTestHandler handler = new BalanceTestHandler(alice);
        targetContract(address(handler));
    }

    function invariant_balance() public {}
}
     "#,
    );

    cmd.args(["test", "--mt", "invariant_balance"]).assert_failure().stdout_eq(str![[r#"
...
[FAIL: `vm.assume` rejected too many inputs (10 allowed)] invariant_balance() (runs: [..], calls: [..], reverts: 0)
...
"#]]);
}

// Test proper message displayed if `targetSelector`/`excludeSelector` called with empty selectors.
// <https://github.com/foundry-rs/foundry/issues/9066>
#[forgetest_init]
fn should_not_panic_if_no_selectors(prj: _, cmd: _) {
    prj.add_test(
        "NoSelectorTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract TestHandler is Test {}

contract NoSelectorTest is Test {
    bytes4[] selectors;

    function setUp() public {
        TestHandler handler = new TestHandler();
        targetSelector(FuzzSelector({addr: address(handler), selectors: selectors}));
        excludeSelector(FuzzSelector({addr: address(handler), selectors: selectors}));
    }

    function invariant_panic() public {}
}
     "#,
    );

    cmd.args(["test", "--mt", "invariant_panic"]).assert_failure().stdout_eq(str![[r#"
...
[FAIL: failed to set up invariant testing environment: No contracts to fuzz.] invariant_panic() (runs: 0, calls: 0, reverts: 0)
...
"#]]);
}

#[forgetest_init]
fn should_not_panic_if_selectors_are_targeted_and_excluded(prj: _, cmd: _) {
    prj.add_test(
        "ContradictorySelectorTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract Target {
    function foo() public {}
}

contract ContradictorySelectorTest is Test {
    Target target;

    function setUp() public {
        target = new Target();
        bytes4[] memory selectors = new bytes4[](1);
        selectors[0] = target.foo.selector;
        targetSelector(FuzzSelector({addr: address(target), selectors: selectors}));
        excludeSelector(FuzzSelector({addr: address(target), selectors: selectors}));
    }

    function invariant_panic() public {}
}
     "#,
    );

    cmd.args(["test", "--mt", "invariant_panic"]).assert_failure().stdout_eq(str![[r#"
...
[FAIL: failed to set up invariant testing environment: No functions to fuzz.] invariant_panic() (runs: 0, calls: 0, reverts: 0)
...
"#]]);
}

// <https://github.com/foundry-rs/foundry/issues/3607>
#[forgetest_init]
fn should_show_invariant_metrics(prj: _, cmd: _) {
    prj.add_test(
        "SelectorMetricsTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract CounterTest is Test {
    function setUp() public {
        CounterHandler handler = new CounterHandler();
        AnotherCounterHandler handler1 = new AnotherCounterHandler();
        // targetContract(address(handler1));
    }

    /// forge-config: default.invariant.runs = 10
    /// forge-config: default.invariant.show-metrics = true
    function invariant_counter() public {}

    /// forge-config: default.invariant.runs = 10
    /// forge-config: default.invariant.show-metrics = true
    function invariant_counter2() public {}
}

contract CounterHandler is Test {
    function doSomething(uint256 a) public {
        vm.assume(a < 10_000_000);
        require(a < 100_000);
    }

    function doAnotherThing(uint256 a) public {
        vm.assume(a < 10_000_000);
        require(a < 100_000);
    }
}

contract AnotherCounterHandler is Test {
    function doWork(uint256 a) public {
        vm.assume(a < 10_000_000);
        require(a < 100_000);
    }

    function doWorkThing(uint256 a) public {
        vm.assume(a < 10_000_000);
        require(a < 100_000);
    }
}
     "#,
    );

    cmd.args(["test", "--mt", "invariant_"]).assert_success().stdout_eq(str![[r#"
...
[PASS]
CounterTest invariants:
[PASS] invariant_counter
[PASS] invariant_counter2
 CounterTest invariants (runs: 10, calls: 5000, reverts: [..])

╭-----------------------+----------------+-------+---------+----------╮
| Contract              | Selector       | Calls | Reverts | Discards |
+=====================================================================+
| AnotherCounterHandler | doWork         | [..]  | [..]    | [..]     |
|-----------------------+----------------+-------+---------+----------|
| AnotherCounterHandler | doWorkThing    | [..]  | [..]    | [..]     |
|-----------------------+----------------+-------+---------+----------|
| CounterHandler        | doAnotherThing | [..]  | [..]    | [..]     |
|-----------------------+----------------+-------+---------+----------|
| CounterHandler        | doSomething    | [..]  | [..]    | [..]     |
╰-----------------------+----------------+-------+---------+----------╯

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

// Tests that invariant exists with success after configured timeout.
#[forgetest_init]
fn should_apply_configured_timeout(prj: _, cmd: _) {
    prj.add_test(
        "TimeoutTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract TimeoutHandler is Test {
    uint256 public count;

    function increment() public {
        count++;
    }
}

contract TimeoutTest is Test {
    TimeoutHandler handler;

    function setUp() public {
        handler = new TimeoutHandler();
    }

    /// forge-config: default.invariant.runs = 10000
    /// forge-config: default.invariant.depth = 20000
    /// forge-config: default.invariant.timeout = 1
    function invariant_counter_timeout() public view {
        // Make sure test timeouts after one second and remaining runs are canceled. The invariant
        // must hold however many calls a fast machine makes before the timeout, since shrinking a
        // broken invariant is not bounded by the campaign timeout.
        require(handler.count() < type(uint256).max);
    }
}
     "#,
    );

    cmd.args(["test", "--mt", "invariant_counter_timeout"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/TimeoutTest.t.sol:TimeoutTest
[PASS] invariant_counter_timeout() (runs: [..], calls: [..], reverts: 0)
...
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

// Tests that a timed campaign still checks the initial state when its timeout expires during the
// check.
#[forgetest_init]
fn should_check_initial_state_of_timed_campaign(prj: _, cmd: _) {
    prj.add_test(
        "TimeoutInitialStateTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract Counter {
    uint256 public count;

    function increment() public {
        count++;
    }
}

contract TimeoutInitialStateTest is Test {
    Counter counter;

    function setUp() public {
        counter = new Counter();
        counter.increment();
    }

    /// forge-config: default.invariant.timeout = 0
    function invariant_initial_state() public view {
        // Runs long enough for the campaign deadline to be polled during the initial check.
        uint256 sum;
        for (uint256 i; i < 100; ++i) {
            sum += counter.count();
        }
        require(sum == 0, "initial state broken");
    }
}
     "#,
    );

    cmd.args(["test"]).assert_failure().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/TimeoutInitialStateTest.t.sol:TimeoutInitialStateTest
[FAIL: initial state broken] invariant_initial_state() (runs: 0, calls: 0, reverts: 0)
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/TimeoutInitialStateTest.t.sol:TimeoutInitialStateTest
[FAIL: initial state broken] invariant_initial_state() (runs: 0, calls: 0, reverts: 0)

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)
...
"#]]);
}

// Tests that the timeout interrupts a handler that loops without calls, which only the timeout
// ends.
#[forgetest_init]
fn invariant_timeout_interrupts_loop_without_calls(prj: _, cmd: _) {
    prj.add_test(
        "LoopTimeoutTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract LoopHandler {
    uint256 public acc;

    function spin() public {
        uint256 value;
        // `value` stays even, so the loop never ends.
        while (value != 1) {
            unchecked {
                value += 2;
            }
        }
        acc = value;
    }
}

contract LoopTimeoutTest is Test {
    LoopHandler handler;

    function setUp() public {
        handler = new LoopHandler();
    }

    /// forge-config: default.invariant.runs = 10
    /// forge-config: default.invariant.depth = 10
    /// forge-config: default.invariant.timeout = 1
    function invariant_loop_timeout() public view {
        require(handler.acc() == 0);
    }
}
     "#,
    );

    cmd.args(["test", "--mt", "invariant_loop_timeout", "--gas-limit", &i64::MAX.to_string()])
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/LoopTimeoutTest.t.sol:LoopTimeoutTest
[PASS] invariant_loop_timeout() (runs: 0, calls: 0, reverts: 0)
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

// Tests that selector hits are uniformly distributed
// <https://github.com/foundry-rs/foundry/issues/2986>
#[forgetest_init]
fn invariant_selectors_weight(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 10;
    });
    prj.add_source(
        "InvariantHandlers.sol",
        r#"
contract HandlerOne {
    uint256 public hit1;

    function selector1() external {
        hit1 += 1;
    }
}

contract HandlerTwo {
    uint256 public hit2;
    uint256 public hit3;
    uint256 public hit4;
    uint256 public hit5;

    function selector2() external {
        hit2 += 1;
    }

    function selector3() external {
        hit3 += 1;
    }

    function selector4() external {
        hit4 += 1;
    }

    function selector5() external {
        hit5 += 1;
    }
}
   "#,
    );

    prj.add_test(
        "InvariantSelectorsWeightTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";
import "src/InvariantHandlers.sol";

contract InvariantSelectorsWeightTest is Test {
    HandlerOne handlerOne;
    HandlerTwo handlerTwo;

    function setUp() public {
        handlerOne = new HandlerOne();
        handlerTwo = new HandlerTwo();
    }

    function afterInvariant() public {
        assertEq(handlerOne.hit1(), 2);
        assertEq(handlerTwo.hit2(), 2);
        assertEq(handlerTwo.hit3(), 2);
        assertEq(handlerTwo.hit4(), 2);
        assertEq(handlerTwo.hit5(), 2);
    }

    function invariant_selectors_weight() public view {}
}
   "#,
    );

    cmd.args(["test", "--fuzz-seed", "119", "--mt", "invariant_selectors_weight"])
        .assert_success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/InvariantSelectorsWeightTest.t.sol:InvariantSelectorsWeightTest
[PASS] invariant_selectors_weight() (runs: 1, calls: 10, reverts: 0)

╭------------+-----------+-------+---------+----------╮
| Contract   | Selector  | Calls | Reverts | Discards |
+=====================================================+
| HandlerOne | selector1 | 2     | 0       | 0        |
|------------+-----------+-------+---------+----------|
| HandlerTwo | selector2 | 2     | 0       | 0        |
|------------+-----------+-------+---------+----------|
| HandlerTwo | selector3 | 2     | 0       | 0        |
|------------+-----------+-------+---------+----------|
| HandlerTwo | selector4 | 2     | 0       | 0        |
|------------+-----------+-------+---------+----------|
| HandlerTwo | selector5 | 2     | 0       | 0        |
╰------------+-----------+-------+---------+----------╯

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Tests original and new counterexample lengths are displayed on failure.
// Tests switch from regular sequence output to solidity.
#[forgetest_init]
fn invariant_sequence_len(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    prj.update_config(|config| {
        config.fuzz.seed = Some(U256::from(10u32));
    });

    prj.add_test(
        "InvariantSequenceLenTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";
import "src/Counter.sol";

contract InvariantSequenceLenTest is Test {
    Counter public counter;

    function setUp() public {
        counter = new Counter();
        targetContract(address(counter));
    }

    function invariant_increment() public {
        require(counter.number() / 2 < 100000000000000000000000000000000, "invariant increment failure");
    }
}
   "#,
    );

    cmd.args(["test", "--mt", "invariant_increment", "--no-dynamic-test-linking"])
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: invariant increment failure]
	[Sequence] (original: [..], shrunk: 1)
...
"#]]);

    // Check regular sequence output. Shrink disabled to show several lines.
    cmd.forge_fuse().arg("clean").assert_success();
    prj.update_config(|config| {
        config.invariant.shrink_run_limit = 0;
    });
    assert_invariant(cmd.forge_fuse().args([
        "test",
        "--mt",
        "invariant_increment",
        "--no-dynamic-test-linking",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Failing tests:
Encountered 1 failing test in test/InvariantSequenceLenTest.t.sol:InvariantSequenceLenTest
[FAIL: invariant increment failure]
	[SEQUENCE]
 invariant_increment() ([RUNS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);

    // Check solidity sequence output on same failure.
    cmd.forge_fuse().arg("clean").assert_success();
    prj.update_config(|config| {
        config.invariant.show_solidity = true;
    });
    assert_invariant(cmd.forge_fuse().args([
        "test",
        "--mt",
        "invariant_increment",
        "--no-dynamic-test-linking",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Failing tests:
Encountered 1 failing test in test/InvariantSequenceLenTest.t.sol:InvariantSequenceLenTest
[FAIL: invariant increment failure]
	[SEQUENCE]
 invariant_increment() ([RUNS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);

    // Persisted failures should be able to switch output.
    prj.update_config(|config| {
        config.invariant.show_solidity = false;
    });
    assert_invariant(cmd.forge_fuse().args([
        "test",
        "--mt",
        "invariant_increment",
        "--no-dynamic-test-linking",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Failing tests:
Encountered 1 failing test in test/InvariantSequenceLenTest.t.sol:InvariantSequenceLenTest
[FAIL: invariant increment failure]
	[SEQUENCE]
 invariant_increment() ([RUNS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);
}

// Tests that persisted failure is discarded if test contract was modified.
// <https://github.com/foundry-rs/foundry/issues/9965>
#[forgetest_init]
fn invariant_replay_with_different_bytecode(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 5;
        config.invariant.depth = 5;
    });
    prj.add_source(
        "Ownable.sol",
        r#"
contract Ownable {
    address public owner = address(777);

    function backdoor(address _owner) external {
        owner = address(888);
    }

    function changeOwner(address _owner) external {
    }
}
   "#,
    );
    prj.add_test(
        "OwnableTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";
import "src/Ownable.sol";

contract OwnableTest is Test {
    Ownable ownable;

    function setUp() public {
        ownable = new Ownable();
    }

    function invariant_never_owner() public {
        require(ownable.owner() != address(888), "never owner");
    }
}
   "#,
    );

    cmd.args(["test", "--mt", "invariant_never_owner"]).assert_failure().stdout_eq(str![[r#"
...
[FAIL: never owner]
...
"#]]);

    // Should replay failure if same test.
    cmd.assert_failure().stdout_eq(str![[r#"
...
[FAIL: never owner]
...
"#]]);

    // Different test driver that should not fail the invariant.
    prj.add_test(
        "OwnableTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";
import "src/Ownable.sol";

contract OwnableTest is Test {
    Ownable ownable;

    function setUp() public {
        ownable = new Ownable();
        // Ignore selector that fails invariant.
        bytes4[] memory selectors = new bytes4[](1);
        selectors[0] = Ownable.changeOwner.selector;
        targetSelector(FuzzSelector({addr: address(ownable), selectors: selectors}));
    }

    function invariant_never_owner() public {
        require(ownable.owner() != address(888), "never owner");
    }
}
   "#,
    );
    cmd.assert_with(&[(
        "[FAILURE_PATH]",
        r#""[^"]*/cache/invariant/failures/OwnableTest/invariants/invariant_never_owner""#,
    )])
    .success()
    .stderr_eq(str![[r#"
Warning: Failure from [FAILURE_PATH] file was ignored because invariant test settings have changed: target selectors changed

"#]])
    .stdout_eq(str![[r#"
...
[PASS] invariant_never_owner() (runs: 5, calls: 25, reverts: 0)
...
"#]]);
}

#[forgetest_init]
fn invariant_replay_preserves_fail_reason(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 1;
    });
    prj.add_test(
        "InvariantReplayFailReason.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract InvariantReplayFailReason is Test {
    function setUp() public {
        targetContract(address(this));
    }

    function callTarget(uint256) external {}

    function invariant_fail_reason() public {
        fail();
    }
}
   "#,
    );

    cmd.args(["test", "--mt", "invariant_fail_reason"]).assert_failure().stdout_eq(str![[r#"
...
[FAIL: assertion failed] invariant_fail_reason() (runs: 1, calls: 1, reverts: 0)
...
"#]]);

    // Replay should preserve failure reason instead of generic replay message.
    cmd.assert_failure().stdout_eq(str![[r#"
...
[FAIL: assertion failed] invariant_fail_reason() (runs: 1, calls: 1, reverts: 0)
...
"#]]);
}

#[forgetest_init]
fn invariant_replay_preserves_custom_error_reason(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 1;
        config.invariant.fail_on_revert = true;
    });
    prj.add_test(
        "InvariantReplayCustomError.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract CustomErrorTarget {
    error InvariantCustomError(uint256, string);

    function breakInvariant() external {
        revert InvariantCustomError(111, "custom");
    }
}

contract CustomErrorHandler is Test {
    CustomErrorTarget target;

    constructor() {
        target = new CustomErrorTarget();
    }

    function callTarget() external {
        target.breakInvariant();
    }
}

contract InvariantReplayCustomError is Test {
    CustomErrorHandler handler;

    function setUp() public {
        handler = new CustomErrorHandler();
        targetContract(address(handler));
    }

    function invariant_custom_error_reason() public view {}
}
   "#,
    );

    cmd.args(["test", "--mt", "invariant_custom_error_reason"]).assert_failure().stdout_eq(str![[
        r#"
...
[FAIL: [..]custom[..]][..]
...
"#
    ]]);

    // Replay should preserve custom error string too.
    cmd.assert_failure().stdout_eq(str![[r#"
...
[FAIL: [..]custom[..]][..]
...
"#]]);
}

#[forgetest_init]
fn invariant_replay_preserves_invariant_custom_error_reason(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 1;
    });
    prj.add_test(
        "InvariantReplayInvariantCustomError.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract InvariantReplayInvariantCustomError is Test {
    error InvariantCustomError(uint256, string);

    function setUp() public {
        targetContract(address(this));
    }

    function touch(uint256) external {}

    function invariant_custom_error_reason_from_invariant() public pure {
        revert InvariantCustomError(222, "invariant custom");
    }
}
   "#,
    );

    cmd.args(["test", "--mt", "invariant_custom_error_reason_from_invariant"])
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: InvariantCustomError(222, "invariant custom")] invariant_custom_error_reason_from_invariant() (runs: 1, calls: 1, reverts: 0)
...
"#]]);

    // Replay should preserve invariant-level custom error string too.
    cmd.assert_failure().stdout_eq(str![[r#"
...
[FAIL: InvariantCustomError(222, "invariant custom")] invariant_custom_error_reason_from_invariant() (runs: 1, calls: 1, reverts: 0)
...
"#]]);
}

// <https://github.com/foundry-rs/foundry/issues/10253>
#[forgetest_init]
fn invariant_test_target(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 5;
        config.invariant.depth = 5;
    });
    prj.add_test(
        "InvariantTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract InvariantTest is Test {
    uint256 count;

    function setCount(uint256  _count) public {
        count = _count;
    }

    function setUp() public {
    }

    function invariant_check_count() public {
    }
}
   "#,
    );

    cmd.args(["test", "--mt", "invariant_check_count"]).assert_failure().stdout_eq(str![[r#"
...
[FAIL: failed to set up invariant testing environment: No contracts to fuzz.] invariant_check_count() (runs: 0, calls: 0, reverts: 0)
...
"#]]);

    prj.add_test(
        "InvariantTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract InvariantTest is Test {
    uint256 count;

    function setCount(uint256  _count) public {
        count = _count;
    }

    function setUp() public {
        targetContract(address(this));
    }

    function invariant_check_count() public {
    }
}
   "#,
    );

    cmd.forge_fuse().args(["test", "--mt", "invariant_check_count"]).assert_success().stdout_eq(
        str![[r#"
...
[PASS] invariant_check_count() (runs: 5, calls: 25, reverts: 0)
...
"#]],
    );
}

// Tests that reserved test functions are not fuzzed when test is set as target.
// <https://github.com/foundry-rs/foundry/issues/10469>
#[forgetest_init]
fn invariant_target_test_contract_selectors(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 10;
        config.invariant.depth = 100;
    });
    prj.add_test(
        "InvariantTargetTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract InvariantTargetTest is Test {
    bool fooCalled;
    bool testSanityCalled;
    bool testTableCalled;
    uint256 invariantCalledNum;
    uint256 setUpCalledNum;

    function setUp() public {
       targetContract(address(this));
    }

    function beforeTestSetup() public {
    }

    // Only this selector should be targeted.
    function foo() public {
        fooCalled = true;
    }

    function fixtureCalled() public returns (bool[] memory) {
    }

    function table_sanity(bool called) public {
        testTableCalled = called;
    }

    function test_sanity() public {
        testSanityCalled = true;
    }

    function afterInvariant() public {
    }

    function invariant_foo_called() public view {
    }

    function invariant_testSanity_considered_target() public {
    }

    function invariant_setUp_considered_target() public {
        setUpCalledNum++;
    }

    function invariant_considered_target() public {
        invariantCalledNum++;
    }
}
   "#,
    );

    cmd.args(["test", "--mc", "InvariantTargetTest", "--mt", "invariant"])
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/InvariantTargetTest.t.sol:InvariantTargetTest
[PASS]
InvariantTargetTest invariants:
[PASS] invariant_considered_target
[PASS] invariant_foo_called
[PASS] invariant_setUp_considered_target
[PASS] invariant_testSanity_considered_target
 InvariantTargetTest invariants (runs: 10, calls: 1000, reverts: 0)

╭---------------------+----------+-------+---------+----------╮
| Contract            | Selector | Calls | Reverts | Discards |
+=============================================================+
| InvariantTargetTest | foo      | 1000  | 0       | 0        |
╰---------------------+----------+-------+---------+----------╯

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

// Tests that `targetSelector` and `excludeSelector` applied on test contract selectors are
// applied.
// <https://github.com/foundry-rs/foundry/issues/11006>
#[forgetest_init]
fn invariant_target_test_include_exclude_selectors(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 10;
        config.invariant.depth = 100;
    });
    prj.add_test(
        "InvariantTargetTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract InvariantTargetIncludeTest is Test {
    bool include = true;
    function setUp() public {
       targetContract(address(this));
       bytes4[] memory selectors = new bytes4[](2);
       selectors[0] = this.shouldInclude1.selector;
       selectors[1] = this.shouldInclude2.selector;
       targetSelector(FuzzSelector({addr: address(this), selectors: selectors}));
    }

    function shouldExclude1() public {
        include = false;
    }

    function shouldInclude1() public {
        include = true;
    }

    function shouldExclude2() public {
        include = false;
    }

    function shouldInclude2() public {
        include = true;
    }

    function invariant_include() public view {
        require(include, "does not include");
    }
}

contract InvariantTargetExcludeTest is Test {
    bool include = true;
    function setUp() public {
       targetContract(address(this));
       bytes4[] memory selectors = new bytes4[](2);
       selectors[0] = this.shouldExclude1.selector;
       selectors[1] = this.shouldExclude2.selector;
       excludeSelector(FuzzSelector({addr: address(this), selectors: selectors}));
    }

    function shouldExclude1() public {
        include = false;
    }

    function shouldInclude1() public {
        include = true;
    }

    function shouldExclude2() public {
        include = false;
    }

    function shouldInclude2() public {
        include = true;
    }

    function invariant_exclude() public view {
        require(include, "does not include");
    }
}
   "#,
    );

    cmd.args(["test", "--mt", "invariant_include"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/InvariantTargetTest.t.sol:InvariantTargetIncludeTest
[PASS] invariant_include() (runs: 10, calls: 1000, reverts: 0)

╭----------------------------+----------------+-------+---------+----------╮
| Contract                   | Selector       | Calls | Reverts | Discards |
+==========================================================================+
| InvariantTargetIncludeTest | shouldInclude1 | [..]   | 0       | 0        |
|----------------------------+----------------+-------+---------+----------|
| InvariantTargetIncludeTest | shouldInclude2 | [..]   | 0       | 0        |
╰----------------------------+----------------+-------+---------+----------╯

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);

    cmd.forge_fuse().args(["test", "--mt", "invariant_exclude"]).assert_success().stdout_eq(str![
        [r#"
No files changed, compilation skipped

Ran 1 test for test/InvariantTargetTest.t.sol:InvariantTargetExcludeTest
[PASS] invariant_exclude() (runs: 10, calls: 1000, reverts: 0)

╭----------------------------+----------------+-------+---------+----------╮
| Contract                   | Selector       | Calls | Reverts | Discards |
+==========================================================================+
| InvariantTargetExcludeTest | shouldInclude1 | [..]   | 0       | 0        |
|----------------------------+----------------+-------+---------+----------|
| InvariantTargetExcludeTest | shouldInclude2 | [..]   | 0       | 0        |
╰----------------------------+----------------+-------+---------+----------╯

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]
    ]);

    cmd.forge_fuse()
        .args(["test", "--mt", "invariant_include", "--md"])
        .assert_success()
        .stdout_eq(str![[r#"
No files changed, compilation skipped

Ran 1 test for test/InvariantTargetTest.t.sol:InvariantTargetIncludeTest
[PASS] invariant_include() (runs: 10, calls: 1000, reverts: 0)

| Contract                   | Selector       | Calls | Reverts | Discards |
|----------------------------|----------------|-------|---------|----------|
| InvariantTargetIncludeTest | shouldInclude1 | [..]   | 0       | 0        |
| InvariantTargetIncludeTest | shouldInclude2 | [..]   | 0       | 0        |

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);

    cmd.forge_fuse()
        .args(["test", "--mt", "invariant_exclude", "--md"])
        .assert_success()
        .stdout_eq(str![[r#"
No files changed, compilation skipped

Ran 1 test for test/InvariantTargetTest.t.sol:InvariantTargetExcludeTest
[PASS] invariant_exclude() (runs: 10, calls: 1000, reverts: 0)

| Contract                   | Selector       | Calls | Reverts | Discards |
|----------------------------|----------------|-------|---------|----------|
| InvariantTargetExcludeTest | shouldInclude1 | [..]   | 0       | 0        |
| InvariantTargetExcludeTest | shouldInclude2 | [..]   | 0       | 0        |

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

// <https://github.com/foundry-rs/foundry/issues/11453>
#[forgetest_init]
fn corpus_dir(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    prj.update_config(|config| {
        config.invariant.runs = 10;
        config.invariant.depth = 10;
        config.invariant.corpus.corpus_dir = Some("invariant_corpus".into());

        config.fuzz.runs = 10;
        config.fuzz.corpus.corpus_dir = Some("fuzz_corpus".into());
    });
    prj.add_test(
        "CounterTests.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";
import {Counter} from "../src/Counter.sol";

contract Counter1Test is Test {
    Counter public counter;

    function setUp() public {
        counter = new Counter();
        counter.setNumber(0);
    }

    function testFuzz_SetNumber(uint256 x) public {
        counter.setNumber(x);
        assertEq(counter.number(), x);
    }

    function invariant_counter_called() public view {
    }
}

contract Counter2Test is Test {
    Counter public counter;

    function setUp() public {
        counter = new Counter();
        counter.setNumber(0);
    }

    function testFuzz_SetNumber(uint256 x) public {
        counter.setNumber(x);
        assertEq(counter.number(), x);
    }

    function invariant_counter_called() public view {
    }
}
   "#,
    );

    cmd.args(["test"]).assert_success().stdout_eq(str![[r#"
...
Ran 3 test suites [ELAPSED]: 6 tests passed, 0 failed, 0 skipped (6 total tests)

"#]]);

    assert!(prj.root().join("invariant_corpus").join("Counter1Test").exists());
    assert!(prj.root().join("invariant_corpus").join("Counter2Test").exists());
    assert!(
        !prj.root()
            .join("invariant_corpus")
            .join("Counter1Test")
            .join("invariant_counter_called")
            .exists()
    );
    assert!(
        !prj.root()
            .join("invariant_corpus")
            .join("Counter2Test")
            .join("invariant_counter_called")
            .exists()
    );
    assert!(
        prj.root().join("fuzz_corpus").join("Counter1Test").join("testFuzz_SetNumber").exists()
    );
    assert!(
        prj.root().join("fuzz_corpus").join("Counter2Test").join("testFuzz_SetNumber").exists()
    );
}

#[forgetest_init]
fn invariant_corpus_retains_coverage_winning_reverts(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 1;
        config.invariant.workers =
            foundry_config::InvariantWorkers::Fixed(std::num::NonZeroUsize::new(1).unwrap());
        config.invariant.corpus.corpus_dir = Some("invariant_corpus".into());
        config.invariant.corpus.corpus_gzip = false;
    });
    prj.add_test(
        "RevertingCorpusTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract RevertingCorpusHandler {
    uint256 public credit;

    function spend(uint256 amount) external {
        require(amount <= credit, "over credit");
        require(amount > credit, "under credit");
        credit = amount;
    }
}

contract RevertingCorpusTest is Test {
    function setUp() public {
        RevertingCorpusHandler handler = new RevertingCorpusHandler();
        targetContract(address(handler));
    }

    function invariant_ok() public pure {}
}
   "#,
    );

    cmd.args(["test", "--mc", "RevertingCorpusTest", "--fuzz-seed", "0x574"]).assert_success();

    let corpus_dir = prj.root().join("invariant_corpus/RevertingCorpusTest/worker0/corpus");
    let selector = &keccak256("spend(uint256)")[..4];
    let retained = std::fs::read_dir(corpus_dir)
        .unwrap()
        .flatten()
        .map(|entry| std::fs::read_to_string(entry.path()).unwrap())
        .map(|contents| {
            serde_json::from_str::<Vec<foundry_evm::fuzz::BasicTxDetails>>(&contents).unwrap()
        })
        .any(|sequence| {
            sequence.len() == 1 && sequence[0].call_details.calldata.starts_with(selector)
        });
    assert!(retained, "coverage-winning reverted call was not retained in the corpus");
}

#[forgetest_init]
fn invariant_corpus_ends_at_last_coverage_call(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 3;
        config.invariant.workers =
            foundry_config::InvariantWorkers::Fixed(std::num::NonZeroUsize::new(1).unwrap());
        config.invariant.corpus.corpus_dir = Some("invariant_corpus".into());
        config.invariant.corpus.corpus_gzip = false;
    });
    prj.add_test(
        "CoveragePrefixTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract CoveragePrefixHandler {
    function touch() external {}
}

contract CoveragePrefixTest is Test {
    function setUp() public {
        CoveragePrefixHandler handler = new CoveragePrefixHandler();
        targetContract(address(handler));
    }

    function invariant_ok() public pure {}
}
   "#,
    );

    cmd.args(["test", "--mc", "CoveragePrefixTest", "--fuzz-seed", "0x574"]).assert_success();

    let corpus_dir = prj.root().join("invariant_corpus/CoveragePrefixTest/worker0/corpus");
    let entry = std::fs::read_dir(corpus_dir).unwrap().next().unwrap().unwrap();
    let contents = std::fs::read_to_string(entry.path()).unwrap();
    let sequence =
        serde_json::from_str::<Vec<foundry_evm::fuzz::BasicTxDetails>>(&contents).unwrap();
    assert_eq!(sequence.len(), 1);
}

// Deploying a Solidity or Vyper contract with another immutable takes the same edges, in the
// deploying call and in later ones, so the corpus does not admit a run for each new value.
#[forgetest_init]
fn invariant_corpus_ignores_immutables_of_deployed_contracts(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.vyper.path = Some(foundry_test_utils::util::get_vyper().path);
        config.invariant.runs = 300;
        config.invariant.depth = 5;
        // The Vyper deployment must succeed for the test to cover it.
        config.invariant.fail_on_revert = true;
        config.invariant.workers =
            foundry_config::InvariantWorkers::Fixed(std::num::NonZeroUsize::new(1).unwrap());
        config.invariant.corpus.corpus_dir = Some("invariant_corpus".into());
        config.invariant.corpus.corpus_gzip = false;
    });
    prj.add_raw_source(
        "VyperChild.vy",
        r#"
X: immutable(uint256)

@deploy
def __init__(x: uint256):
    X = x

@external
@view
def poke(y: uint256) -> bool:
    return y > X
"#,
    );
    prj.add_test(
        "ImmutableChildTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract Child {
    uint256 immutable X;

    constructor(uint256 x) {
        X = x;
    }

    function poke(uint256 y) external view returns (bool) {
        return y > X;
    }
}

contract ChildFactory {
    bytes vyperChild;
    Child last;
    bool poked;

    constructor(bytes memory vyperChild_) {
        vyperChild = vyperChild_;
    }

    function deployAndPoke(uint256 x, uint256 y) external {
        last = new Child(x);
        poked = last.poke(y);
    }

    function deployVyperAndPoke(uint256 x, uint256 y) external {
        bytes memory initcode = abi.encodePacked(vyperChild, x);
        Child child;
        assembly {
            child := create(0, add(initcode, 0x20), mload(initcode))
        }
        require(address(child) != address(0));
        last = child;
        poked = last.poke(y);
    }

    function pokeLast(uint256 y) external {
        if (address(last) != address(0)) poked = last.poke(y);
    }
}

contract ImmutableChildTest is Test {
    function setUp() public {
        targetContract(address(new ChildFactory(vm.getCode("VyperChild.vy"))));
    }

    function invariant_ok() public pure {}
}
   "#,
    );

    cmd.args(["test", "--mc", "ImmutableChildTest", "--fuzz-seed", "7"]).assert_success();

    let corpus_dir = prj.root().join("invariant_corpus/ImmutableChildTest/worker0/corpus");
    let entries = std::fs::read_dir(corpus_dir).unwrap().count();
    assert!(entries < 20, "{entries} corpus entries");
}

#[forgetest_init]
fn invariant_corpus_reuses_comparison_hints(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 10;
        config.invariant.depth = 1;
        config.invariant.workers =
            foundry_config::InvariantWorkers::Fixed(std::num::NonZeroUsize::new(1).unwrap());
        config.invariant.dictionary.dictionary_weight = 0;
        config.invariant.dictionary.include_storage = false;
        config.invariant.dictionary.include_push_bytes = false;
        config.invariant.corpus.corpus_dir = Some("invariant_corpus".into());
        config.invariant.corpus.corpus_random_sequence_weight = 0;
        config.invariant.corpus.mutation_weights = foundry_config::FuzzCorpusMutationWeights {
            mutation_weight_splice: 0,
            mutation_weight_repeat: 0,
            mutation_weight_interleave: 0,
            mutation_weight_prefix: 0,
            mutation_weight_suffix: 0,
            mutation_weight_abi: 0,
            mutation_weight_cmp: 1,
        };
    });
    prj.add_test(
        "ComparisonCorpusTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ComparisonCorpusHandler {
    bool public reached;

    function compare(uint256 value) external {
        if (value >= type(uint256).max - 100) reached = true;
    }
}

contract ComparisonCorpusTest is Test {
    ComparisonCorpusHandler handler;

    function setUp() public {
        handler = new ComparisonCorpusHandler();
        targetContract(address(handler));
    }

    function invariant_comparison_is_reached() public view {
        assertFalse(handler.reached());
    }
}
   "#,
    );

    cmd.args(["test", "--mc", "ComparisonCorpusTest", "--fuzz-seed", "0x574"])
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: assertion failed]
...
"#]]);
}

// solc compiles `if (a == b)` to `SUB` + `JUMPI`, without an `EQ` opcode.
#[forgetest_init]
fn invariant_corpus_reuses_sub_equality_hints(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 100;
        config.invariant.depth = 1;
        config.invariant.workers =
            foundry_config::InvariantWorkers::Fixed(std::num::NonZeroUsize::new(1).unwrap());
        config.invariant.dictionary.dictionary_weight = 0;
        config.invariant.dictionary.include_storage = false;
        config.invariant.dictionary.include_push_bytes = false;
        config.invariant.corpus.corpus_dir = Some("invariant_corpus".into());
        config.invariant.corpus.corpus_random_sequence_weight = 0;
        config.invariant.corpus.mutation_weights = foundry_config::FuzzCorpusMutationWeights {
            mutation_weight_splice: 0,
            mutation_weight_repeat: 0,
            mutation_weight_interleave: 0,
            mutation_weight_prefix: 0,
            mutation_weight_suffix: 0,
            mutation_weight_abi: 0,
            mutation_weight_cmp: 1,
        };
    });
    prj.add_test(
        "SubEqualityCorpusTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract SubEqualityCorpusHandler {
    bool public reached;

    function compare(uint256 value) external {
        uint256 magic = uint256(keccak256(abi.encode(address(this)))) % (1 << 40);
        if (value == magic) reached = true;
    }
}

contract SubEqualityCorpusTest is Test {
    SubEqualityCorpusHandler handler;

    function setUp() public {
        handler = new SubEqualityCorpusHandler();
        targetContract(address(handler));
    }

    function invariant_equality_is_reached() public view {
        assertFalse(handler.reached());
    }
}
   "#,
    );

    cmd.args(["test", "--mc", "SubEqualityCorpusTest", "--fuzz-seed", "0x574"])
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: assertion failed]
...
"#]]);
}

// Cmp mutations solve a handler's `balance + amount == value`, where the balance is a large value
// read from another contract.
#[forgetest_init]
fn invariant_cmp_solves_balance_offset(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 20;
        config.invariant.depth = 1;
        config.invariant.workers =
            foundry_config::InvariantWorkers::Fixed(std::num::NonZeroUsize::new(1).unwrap());
        config.invariant.dictionary.dictionary_weight = 0;
        config.invariant.dictionary.include_storage = false;
        config.invariant.dictionary.include_push_bytes = false;
        config.invariant.corpus.corpus_dir = Some("invariant_corpus".into());
        config.invariant.corpus.corpus_random_sequence_weight = 0;
        config.invariant.corpus.mutation_weights = foundry_config::FuzzCorpusMutationWeights {
            mutation_weight_splice: 0,
            mutation_weight_repeat: 0,
            mutation_weight_interleave: 0,
            mutation_weight_prefix: 0,
            mutation_weight_suffix: 0,
            mutation_weight_abi: 0,
            mutation_weight_cmp: 1,
        };
    });
    prj.add_test(
        "BalanceCorpusTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract BalanceToken {
    mapping(address => uint256) public balanceOf;

    constructor(address bob) {
        balanceOf[bob] = 1e24;
    }
}

contract BalanceHandler {
    address constant BOB = address(0xB0B);
    BalanceToken token = new BalanceToken(BOB);
    bool public reached;

    // Writes storage only on a hit, so runs do not leave snapshots that later runs resume from
    // without corpus mutations.
    function deposit(uint256 amount) external {
        uint256 projected;
        unchecked {
            projected = token.balanceOf(BOB) + amount;
        }
        uint256 value = uint256(keccak256(abi.encode(address(this))));
        if (projected == value) reached = true;
    }
}

contract BalanceCorpusTest is Test {
    BalanceHandler handler;

    function setUp() public {
        handler = new BalanceHandler();
        targetContract(address(handler));
    }

    function invariant_balance_is_not_reached() public view {
        assertFalse(handler.reached());
    }
}
   "#,
    );

    cmd.args(["test", "--mc", "BalanceCorpusTest", "--fuzz-seed", "0x574"])
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: assertion failed]
...
"#]]);
}

// Cmp mutations solve a handler comparison from a reloaded corpus shared by several workers,
// whose replay already covers it.
#[forgetest_init]
fn invariant_cmp_solves_from_replayed_corpus(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 1;
        config.invariant.workers =
            foundry_config::InvariantWorkers::Fixed(std::num::NonZeroUsize::new(1).unwrap());
        config.invariant.dictionary.dictionary_weight = 0;
        config.invariant.dictionary.include_storage = false;
        config.invariant.dictionary.include_push_bytes = false;
        config.invariant.corpus.corpus_dir = Some("invariant_corpus".into());
        config.invariant.corpus.corpus_random_sequence_weight = 0;
        config.invariant.corpus.mutation_weights = foundry_config::FuzzCorpusMutationWeights {
            mutation_weight_splice: 0,
            mutation_weight_repeat: 0,
            mutation_weight_interleave: 0,
            mutation_weight_prefix: 0,
            mutation_weight_suffix: 0,
            mutation_weight_abi: 0,
            mutation_weight_cmp: 1,
        };
    });
    prj.add_test(
        "ReplayCorpusTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ReplayHandler {
    bool public reached;

    function check(uint256 x) external {
        uint256 value = uint256(keccak256(abi.encode(address(this))));
        unchecked {
            if (value - x == 7) reached = true;
        }
    }
}

contract ReplayCorpusTest is Test {
    ReplayHandler handler;

    function setUp() public {
        handler = new ReplayHandler();
        targetContract(address(handler));
    }

    function invariant_target_is_not_reached() public view {
        assertFalse(handler.reached());
    }
}
   "#,
    );

    cmd.args(["test", "--mc", "ReplayCorpusTest", "--fuzz-seed", "1"]).assert_success();
    prj.update_config(|config| {
        config.invariant.runs = 20;
        config.invariant.workers =
            foundry_config::InvariantWorkers::Fixed(std::num::NonZeroUsize::new(2).unwrap());
    });
    cmd.assert_failure().stdout_eq(str![[r#"
...
[FAIL: assertion failed]
...
"#]]);
}

#[forgetest_init]
fn parallel_invariant_corpus_uses_worker_dirs(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 2;
        config.invariant.depth = 2;
        config.invariant.workers =
            foundry_config::InvariantWorkers::Fixed(std::num::NonZeroUsize::new(2).unwrap());
        config.invariant.corpus.corpus_dir = Some("invariant_corpus".into());
    });
    prj.add_test(
        "ContractCorpusTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ContractCorpusHandler {
    function touch(uint256) external {}
}

contract ContractCorpusTest is Test {
    ContractCorpusHandler handler;

    function setUp() public {
        handler = new ContractCorpusHandler();
        targetContract(address(handler));
    }

    function invariant_a() public pure {}

    function invariant_b() public pure {}
}
   "#,
    );

    cmd.args(["test"]).assert_success().stdout_eq(str![[r#"
...
Ran 1 test for test/ContractCorpusTest.t.sol:ContractCorpusTest
...
"#]]);

    let contract_dir = prj.root().join("invariant_corpus").join("ContractCorpusTest");
    assert!(contract_dir.exists());
    assert!(!contract_dir.join("invariant_a").exists());
    assert!(!contract_dir.join("invariant_b").exists());
    for worker in ["worker0", "worker1"] {
        let worker_corpus = contract_dir.join(worker).join("corpus");
        assert!(
            std::fs::read_dir(&worker_corpus).is_ok_and(|mut entries| entries.next().is_some()),
            "expected {worker} to persist corpus entries during the campaign"
        );
    }
}

#[forgetest_init]
fn parallel_invariant_corpus_survives_external_termination(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = u32::MAX;
        config.invariant.depth = 64;
        config.invariant.workers =
            foundry_config::InvariantWorkers::Fixed(std::num::NonZeroUsize::new(2).unwrap());
        config.invariant.corpus.corpus_dir = Some("invariant_corpus".into());
        config.invariant.corpus.corpus_gzip = false;
    });
    prj.add_test(
        "InterruptedCorpusTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract InterruptedCorpusHandler {
    uint256 public value;

    function set(uint256 next) external {
        value = next;
    }
}

contract InterruptedCorpusTest is Test {
    InterruptedCorpusHandler handler;

    function setUp() public {
        handler = new InterruptedCorpusHandler();
        targetContract(address(handler));
    }

    function invariant_ok() public pure {}
}
   "#,
    );

    // Finish compilation before starting the process that will be terminated.
    cmd.args(["build", "-q"]).assert_success();
    cmd.forge_fuse().args([
        "test",
        "--mc",
        "InterruptedCorpusTest",
        "--mt",
        "invariant_ok",
        "--fuzz-seed",
        "0x574",
        "-q",
    ]);
    cmd.cmd().stdout(Stdio::null()).stderr(Stdio::null());
    let mut child = cmd.cmd().spawn().unwrap();

    let contract_dir = prj.root().join("invariant_corpus").join("InterruptedCorpusTest");
    let worker_dirs =
        [contract_dir.join("worker0").join("corpus"), contract_dir.join("worker1").join("corpus")];
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut persisted = false;
    while Instant::now() < deadline {
        persisted = worker_dirs.iter().any(|dir| {
            std::fs::read_dir(dir).is_ok_and(|mut entries| {
                entries.any(|entry| {
                    entry.is_ok_and(|entry| {
                        entry.path().extension().is_some_and(|ext| ext == "json")
                    })
                })
            })
        });
        if persisted {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }

    child.kill().unwrap();
    child.wait().unwrap();
    assert!(persisted, "parallel invariant campaign did not persist corpus before termination");

    let entries = worker_dirs
        .iter()
        .flat_map(|dir| std::fs::read_dir(dir).into_iter().flatten().flatten())
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect::<Vec<_>>();
    assert!(!entries.is_empty());
    for entry in entries {
        let contents = std::fs::read_to_string(&entry).unwrap();
        serde_json::from_str::<Vec<foundry_evm::fuzz::BasicTxDetails>>(&contents).unwrap();
    }

    // Exercise normal startup discovery and EVM replay against the corpus retained by the killed
    // campaign, rather than only checking that the files contain valid JSON.
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 1;
    });
    let replay = cmd
        .forge_fuse()
        .args([
            "test",
            "--mc",
            "InterruptedCorpusTest",
            "--mt",
            "invariant_ok",
            "--fuzz-seed",
            "0x574",
        ])
        .assert_success();
    let stdout = replay.get_output().stdout_lossy();
    assert!(!stdout.contains("failed corpus replays"), "{stdout}");
}

#[forgetest_init]
fn parallel_invariant_worker_error_stops_campaign(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = u32::MAX;
        config.invariant.depth = 64;
        config.invariant.workers =
            foundry_config::InvariantWorkers::Fixed(std::num::NonZeroUsize::new(2).unwrap());
        config.invariant.corpus.corpus_dir = Some("invariant_corpus".into());
    });
    prj.add_test(
        "CorpusSetupFailureTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract CorpusSetupFailureHandler {
    uint256 public value;

    function set(uint256 next) external {
        value = next;
    }
}

contract CorpusSetupFailureTest is Test {
    CorpusSetupFailureHandler handler;

    function setUp() public {
        handler = new CorpusSetupFailureHandler();
        targetContract(address(handler));
    }

    function invariant_ok() public pure {}
}
   "#,
    );

    // Finish compilation before timing how promptly a worker setup error stops its sibling.
    cmd.args(["build", "-q"]).assert_success();
    let worker1 =
        prj.root().join("invariant_corpus").join("CorpusSetupFailureTest").join("worker1");
    std::fs::create_dir_all(worker1.parent().unwrap()).unwrap();
    std::fs::write(&worker1, b"not a directory").unwrap();

    cmd.forge_fuse().args([
        "test",
        "--mc",
        "CorpusSetupFailureTest",
        "--mt",
        "invariant_ok",
        "--fuzz-seed",
        "0x574",
        "-q",
    ]);
    cmd.cmd().stdout(Stdio::null()).stderr(Stdio::null());
    let mut child = cmd.cmd().spawn().unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            break None;
        }
        thread::sleep(Duration::from_millis(25));
    };

    let status = status.expect("worker corpus setup error did not stop the parallel campaign");
    assert!(!status.success(), "worker corpus setup error unexpectedly succeeded");
}

#[forgetest_init]
fn optimization_invariants_use_function_level_corpus_dir(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 2;
        config.invariant.corpus.corpus_dir = Some("opt_corpus".into());
    });
    prj.add_test(
        "OptimizationCorpusTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract OptimizationCorpusHandler {
    int256 public x;

    function bump() external {
        x++;
    }
}

contract OptimizationCorpusTest is Test {
    OptimizationCorpusHandler handler;

    function setUp() public {
        handler = new OptimizationCorpusHandler();
        targetContract(address(handler));
    }

    function invariant_optimize_a() public view returns (int256) {
        return handler.x();
    }

    function invariant_optimize_b() public view returns (int256) {
        return handler.x() * 10;
    }
}
   "#,
    );

    cmd.args(["test"]).assert_success().stdout_eq(str![[r#"
...
Ran 2 tests for test/OptimizationCorpusTest.t.sol:OptimizationCorpusTest
...
"#]]);

    let contract_dir = prj.root().join("opt_corpus").join("OptimizationCorpusTest");
    assert!(contract_dir.join("invariant_optimize_a").join("optimization_best.json").exists());
    assert!(contract_dir.join("invariant_optimize_b").join("optimization_best.json").exists());
    assert!(!contract_dir.join("optimization_best.json").exists());
}

#[forgetest_init]
fn json_reports_invariant_predicate_results(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 4;
        config.invariant.depth = 2;
    });
    prj.add_test(
        "JsonInvariantReport.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract JsonInvariantHandler {
    uint256 public counter;

    function inc() external {
        counter++;
    }
}

contract JsonInvariantReportTest is Test {
    JsonInvariantHandler handler;

    function setUp() public {
        handler = new JsonInvariantHandler();
        targetContract(address(handler));
    }

    function invariant_break() public view {
        require(handler.counter() < 1, "broken");
    }

    function invariant_safe() public pure {}
}
   "#,
    );

    let output = cmd.args(["test", "--json"]).assert_failure();
    let json: serde_json::Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
    let suite = json.as_object().unwrap().values().next().unwrap();
    let tests = suite["test_results"].as_object().unwrap();
    assert_eq!(tests.len(), 1);
    let result = tests.values().next().unwrap();
    let kind = &result["kind"]["Invariant"];
    assert_eq!(kind["runs"], 4);
    assert_eq!(kind["workers"], 1);
    assert!(result.get("invariant_workers").is_none());

    cmd.forge_fuse().args(["clean"]).assert_success();

    let output =
        cmd.forge_fuse().args(["test", "--json", "--invariant-workers", "4"]).assert_failure();
    let json: serde_json::Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
    let suite = json.as_object().unwrap().values().next().unwrap();
    let tests = suite["test_results"].as_object().unwrap();
    assert_eq!(tests.len(), 1);
    let result = tests.values().next().unwrap();
    let kind = &result["kind"]["Invariant"];
    assert_eq!(kind["runs"], 4);
    assert_eq!(kind["workers"], 4);
    assert!(result.get("invariant_workers").is_none());
    let predicates = result["invariant_predicate_results"].as_array().unwrap();
    assert_eq!(predicates.len(), 2);

    let broken =
        predicates.iter().find(|predicate| predicate["name"] == "invariant_break").unwrap();
    assert_eq!(broken["status"], "Failure");
    assert_eq!(broken["reason"], "broken");

    let safe = predicates.iter().find(|predicate| predicate["name"] == "invariant_safe").unwrap();
    assert_eq!(safe["status"], "Success");
    assert!(safe.get("reason").is_none());
}

#[forgetest_init]
fn forge_test_defaults_invariant_workers_to_auto(prj: _, cmd: _) {
    prj.add_test(
        "AutoInvariantWorkers.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract AutoInvariantWorkersHandler {
    uint256 public counter;

    function inc() external {
        counter++;
    }
}

contract AutoInvariantWorkersTest is Test {
    AutoInvariantWorkersHandler handler;

    function setUp() public {
        handler = new AutoInvariantWorkersHandler();
        targetContract(address(handler));
    }

    function invariant_break() public view {
        require(handler.counter() == 0, "broken");
    }
}
   "#,
    );

    prj.update_config(|config| {
        config.invariant.workers = foundry_config::InvariantWorkers::default();
    });
    cmd.unset_env("FOUNDRY_INVARIANT_WORKERS");
    cmd.env("FOUNDRY_INVARIANT_RUNS", "20000");
    cmd.env("FOUNDRY_INVARIANT_DEPTH", "500");
    cmd.env("FOUNDRY_INVARIANT_SHRINK_RUN_LIMIT", "0");
    let output = cmd.args(["test", "--json", "--threads", "2"]).assert_failure();
    let json: serde_json::Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
    let suite = json.as_object().unwrap().values().next().unwrap();
    let result = suite["test_results"].as_object().unwrap().values().next().unwrap();
    assert_eq!(result["kind"]["Invariant"]["workers"], 2, "{json}");
}

#[forgetest_init]
fn invariant_campaign_reports_secondary_skip(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 2;
    });
    prj.add_test(
        "SkipPredicateReport.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract SkipPredicateHandler {
    uint256 public counter;

    function inc() external {
        counter++;
    }
}

contract SkipPredicateReportTest is Test {
    SkipPredicateHandler handler;

    function setUp() public {
        handler = new SkipPredicateHandler();
        targetContract(address(handler));
    }

    function invariant_live() public view {
        require(handler.counter() < 10, "live broken");
    }

    function invariant_skipped() public {
        vm.skip(true, "secondary");
    }
}
   "#,
    );

    let output = cmd.args(["test", "--mt", "invariant_"]).assert_success();
    let stdout = String::from_utf8_lossy(&output.get_output().stdout);
    assert!(
        stdout.contains("Ran 2 tests for test/SkipPredicateReport.t.sol:SkipPredicateReportTest"),
        "{stdout}"
    );
    assert!(stdout.contains("[PASS] invariant_live"), "{stdout}");
    assert!(stdout.contains("[SKIP: secondary] invariant_skipped"), "{stdout}");
    assert!(stdout.contains(" SkipPredicateReportTest invariants (runs:"), "{stdout}");
    assert!(!stdout.contains(" invariant_live() (runs:"), "{stdout}");
    assert!(stdout.contains("Suite result: ok. 1 passed; 0 failed; 1 skipped;"), "{stdout}");

    let output = cmd
        .forge_fuse()
        .args(["test", "--mt", "invariant_", "--show-progress", "-j1"])
        .assert_success();
    let stdout = String::from_utf8_lossy(&output.get_output().stdout);
    assert!(stdout.contains("SkipPredicateReportTest invariants"), "{stdout}");
    assert!(!stdout.contains(" invariant_live() (runs:"), "{stdout}");

    cmd.forge_fuse().args(["test", "--mt", "invariant_", "--summary"]).assert_success().stdout_eq(
        str![[r#"
...
╭-------------------------+--------+--------+---------╮
| Test Suite              | Passed | Failed | Skipped |
+=====================================================+
| SkipPredicateReportTest | 1      | 0      | 1       |
╰-------------------------+--------+--------+---------╯


"#]],
    );

    cmd.forge_fuse()
        .args(["test", "--mt", "invariant_", "--summary", "--json"])
        .assert_json_stdout(str![[r#"
{
  "results": [
    {
      "suite": "SkipPredicateReportTest",
      "passed": 1,
      "failed": 0,
      "skipped": 1
    }
  ]
}
"#]]);
}

#[forgetest_init]
fn junit_reports_invariant_predicates_and_handler_failures(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 2;
        config.invariant.fail_on_revert = false;
    });
    prj.add_source(
        "JunitAssertHandler.sol",
        r#"
contract JunitAssertHandler {
    function alwaysAssert() external {
        assert(false);
    }
}
   "#,
    );
    prj.add_test(
        "JunitInvariantReport.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";
import {JunitAssertHandler} from "../src/JunitAssertHandler.sol";

contract JunitInvariantReportTest is Test {
    JunitAssertHandler handler;

    function setUp() public {
        handler = new JunitAssertHandler();
        targetContract(address(handler));
    }

    function invariant_a() public pure {}

    function invariant_b() public pure {}
}
   "#,
    );

    let output = cmd.args(["test", "--junit", "--mt", "invariant_a"]).assert_failure();
    let stdout = String::from_utf8_lossy(&output.get_output().stdout);
    assert!(stdout.contains(r#"<testcase name="invariant_a()"#), "{stdout}");
    assert!(!stdout.contains(r#"<testcase name="invariant_b()"#), "{stdout}");
    assert!(stdout.contains(r#"<testcase name="handler src/JunitAssertHandler.sol:JunitAssertHandler::alwaysAssert""#), "{stdout}");
    assert!(stdout.contains("[FAIL: panic: assertion failed (0x01)] handler src/JunitAssertHandler.sol:JunitAssertHandler::alwaysAssert"), "{stdout}");
    assert!(stdout.contains("[Sequence] (original: 1, shrunk: 1)"), "{stdout}");
    assert!(stdout.contains("calldata=alwaysAssert() args=[]"), "{stdout}");
    assert!(stdout.contains("Suite result: FAILED. 0 passed; 1 failed; 0 skipped;"), "{stdout}");
}

#[forgetest_init]
fn junit_reports_invariant_predicate_counterexamples(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 3;
    });
    prj.add_test(
        "JunitInvariantCounterexample.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract JunitCounterHandler {
    uint256 public counter;

    function inc() external {
        counter++;
    }
}

contract JunitInvariantCounterexampleTest is Test {
    JunitCounterHandler handler;

    function setUp() public {
        handler = new JunitCounterHandler();
        targetContract(address(handler));
    }

    function invariant_breaks() public view {
        require(handler.counter() < 1, "broken");
    }

    function invariant_safe() public pure {}
}
   "#,
    );

    let output = cmd.args(["test", "--junit", "--mt", "invariant_breaks"]).assert_failure();
    let stdout = String::from_utf8_lossy(&output.get_output().stdout);
    assert!(stdout.contains(r#"<testcase name="invariant_breaks()"#), "{stdout}");
    assert!(stdout.contains("[FAIL: broken]"), "{stdout}");
    assert!(!stdout.contains(r#"<testcase name="invariant_safe()"#), "{stdout}");
    assert!(stdout.contains("[Sequence] (original:"), "{stdout}");
}

// Tests that check_interval=0 only asserts on the last call of each run.
#[forgetest_init]
fn check_interval_zero_only_checks_last_call(prj: _, cmd: _) {
    prj.update_config(|config| {
        // One run: later runs may resume from snapshots of earlier runs, so counter would not
        // restart at 0.
        config.invariant.runs = 1;
        config.invariant.depth = 10;
        config.invariant.check_interval = 0;
    });
    prj.add_test(
        "CheckIntervalTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract CounterHandler {
    uint256 public counter;

    function increment() public {
        counter++;
    }
}

contract CheckIntervalTest is Test {
    CounterHandler handler;

    function setUp() public {
        handler = new CounterHandler();
        targetContract(address(handler));
    }

    // This invariant would fail on intermediate calls (counter 1-9) but passes on call 10
    // With check_interval=0, only the last call is checked, so if depth=10 and counter=10
    // at the end, this should pass even though intermediate states violated the invariant.
    function invariant_counter_multiple_of_depth() public view {
        // Only passes when counter is 0 or 10 (depth). Fails for 1-9.
        require(handler.counter() == 0 || handler.counter() == 10, "not multiple of depth");
    }
}

// The first call breaks the invariant and every later call reverts.
contract BrickingHandler {
    bool public broken;

    function step() public {
        require(!broken, "bricked");
        broken = true;
    }
}

contract CheckIntervalRevertTest is Test {
    BrickingHandler handler;

    function setUp() public {
        handler = new BrickingHandler();
        targetContract(address(handler));
    }

    function invariant_not_broken() public view {
        require(!handler.broken(), "broken");
    }
}
   "#,
    );

    cmd.args(["test", "--mt", "invariant_counter"]).assert_success().stdout_eq(str![[r#"
...
[PASS] invariant_counter_multiple_of_depth() (runs: 1, calls: 10, reverts: 0)
...
"#]]);

    // The last call reverts, and its check still runs.
    cmd.forge_fuse().args(["test", "--mt", "invariant_not_broken"]).assert_failure().stdout_eq(
        str![[r#"
...
[FAIL: broken]
[..][Sequence] (original: 1, shrunk: 1)
[..]calldata=step() args=[]
 invariant_not_broken() (runs: 1, calls: 10, reverts: 9)
...
"#]],
    );
}

// Tests that check_interval=1 (default) asserts after every call.
#[forgetest_init]
fn check_interval_one_checks_every_call(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 10;
        config.invariant.check_interval = 1;
    });
    prj.add_test(
        "CheckIntervalTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract CounterHandler {
    uint256 public counter;

    function increment() public {
        counter++;
    }
}

contract CheckIntervalTest is Test {
    CounterHandler handler;

    function setUp() public {
        handler = new CounterHandler();
        targetContract(address(handler));
    }

    // This invariant fails as soon as counter > 5.
    // With check_interval=1, it should fail on call 6.
    function invariant_counter_le_five() public view {
        require(handler.counter() <= 5, "counter > 5");
    }
}

// Every call reverts, so only its time delay stays.
contract RevertingHandler {
    uint256 public writes;

    function step() public {
        writes++;
        revert("always reverts");
    }
}

contract CheckIntervalDelayTest is Test {
    RevertingHandler handler;
    uint256 start;

    function setUp() public {
        handler = new RevertingHandler();
        targetContract(address(handler));
        start = block.timestamp;
    }

    /// forge-config: default.invariant.max_time_delay = 1000
    function invariant_time_does_not_move() public view {
        require(block.timestamp == start, "time moved");
    }
}
   "#,
    );

    assert_invariant(cmd.args(["test", "--mt", "invariant_counter"])).failure().stdout_eq(str![[
        r#"
...
[FAIL: counter > 5]
	[SEQUENCE]
...
"#
    ]]);

    // A reverted call keeps its time delay, so its check still runs.
    assert_invariant(cmd.forge_fuse().args(["test", "--mt", "invariant_time"]))
        .failure()
        .stdout_eq(str![[r#"
...
[FAIL: time moved]
	[SEQUENCE]
 invariant_time_does_not_move() ([RUNS])
...
"#]]);
}

// Tests that check_interval=N checks every N calls AND always on the last call.
#[forgetest_init]
fn check_interval_n_checks_every_n_calls(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 20;
        config.invariant.check_interval = 5;
    });
    prj.add_test(
        "CheckIntervalTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract CounterHandler {
    uint256 public counter;

    function increment() public {
        counter++;
    }
}

contract CheckIntervalTest is Test {
    CounterHandler handler;

    function setUp() public {
        handler = new CounterHandler();
        targetContract(address(handler));
    }

    // With check_interval=5 and depth=20, invariant is checked at calls 5,10,15,20.
    // This passes because 5,10,15,20 are all multiples of 5.
    function invariant_counter_multiple_of_five() public view {
        require(handler.counter() % 5 == 0, "not multiple of 5");
    }
}

// The first call breaks the invariant and every later call reverts.
contract BrickingHandler {
    bool public broken;

    function step() public {
        require(!broken, "bricked");
        broken = true;
    }
}

contract CheckIntervalRevertTest is Test {
    BrickingHandler handler;

    function setUp() public {
        handler = new BrickingHandler();
        targetContract(address(handler));
    }

    function invariant_not_broken() public view {
        require(!handler.broken(), "broken");
    }
}
   "#,
    );

    cmd.args(["test", "--mt", "invariant_counter"]).assert_success().stdout_eq(str![[r#"
...
[PASS] invariant_counter_multiple_of_five() (runs: 1, calls: 20, reverts: 0)
...
"#]]);

    // Call 5 reverts, and its check still runs.
    cmd.forge_fuse().args(["test", "--mt", "invariant_not_broken"]).assert_failure().stdout_eq(
        str![[r#"
...
[FAIL: broken]
[..][Sequence] (original: 1, shrunk: 1)
[..]calldata=step() args=[]
 invariant_not_broken() (runs: 1, calls: 5, reverts: 4)
...
"#]],
    );
}

// Tests check_interval via inline config annotation.
#[forgetest_init]
fn check_interval_inline_config(prj: _, cmd: _) {
    prj.add_test(
        "CheckIntervalInlineTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract CounterHandler {
    uint256 public counter;

    function increment() public {
        counter++;
    }
}

contract CheckIntervalInlineTest is Test {
    CounterHandler handler;

    function setUp() public {
        handler = new CounterHandler();
        targetContract(address(handler));
    }

    /// forge-config: default.invariant.runs = 1
    /// forge-config: default.invariant.depth = 10
    /// forge-config: default.invariant.check_interval = 0
    function invariant_only_last_checked() public view {
        // Only passes when counter is 0 or 10. With check_interval=0, only last call is checked.
        require(handler.counter() == 0 || handler.counter() == 10, "not at boundary");
    }
}
   "#,
    );

    cmd.args(["test", "--mt", "invariant_only_last_checked"]).assert_success().stdout_eq(str![[
        r#"
...
[PASS] invariant_only_last_checked() (runs: 1, calls: 10, reverts: 0)
...
"#
    ]]);
}

// Tests that a revert between checks fails every unbroken invariant and keeps earlier failures.
#[forgetest]
fn check_interval_revert_between_checks(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 10;
        config.invariant.check_interval = 2;
        config.invariant.fail_on_revert = true;
    });
    prj.add_test(
        "CheckIntervalRevertTest.t.sol",
        r#"
contract Stepper {
    uint256 public count;
    bool public broken;

    // Call 1 breaks `invariant_a`, call 2 is checked, call 3 reverts between checks.
    function step() external {
        count++;
        if (count == 1) broken = true;
        if (count == 3) revert("boom");
    }
}

contract CheckIntervalRevertTest {
    Stepper stepper;

    function setUp() public {
        stepper = new Stepper();
    }

    function invariant_a() public view {
        require(!stepper.broken(), "A broken");
    }

    function invariant_b() public view {}
}
"#,
    );

    cmd.args(["test"]).assert_failure().stdout_eq(str![[r#"
...
CheckIntervalRevertTest invariants: 2/2 invariants broken
[FAIL: A broken] invariant_a
[FAIL: boom] invariant_b
...
"#]]);
}

#[forgetest_init]
fn invariant_campaign_merges_selected_predicates(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 10;
        config.invariant.depth = 100;
    });
    prj.add_source(
        "Counter.sol",
        r#"
contract Counter {
    uint256 public cond;

    function work(uint256 x) public {
        if (x % 2 != 0 && x < 9000) {
            cond++;
        } else {
            revert();
        }
    }
}
   "#,
    );
    prj.add_test(
        "CounterTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";
import {Counter} from "../src/Counter.sol";

contract CounterTest is Test {
    Counter public counter;

    function setUp() public {
        counter = new Counter();
    }

    function invariant_cond1() public view {
        require(counter.cond() < 10, "condition 1 met");
    }

    function invariant_cond2() public view {
        require(counter.cond() < 15, "condition 2 met");
    }

    function invariant_cond3() public view {
        require(counter.cond() < 5, "condition 3 met");
    }

    function invariant_cond4() public view {
        require(counter.cond() < 111111, "condition 4 met");
    }

    /// forge-config: default.invariant.fail-on-revert = true
    function invariant_cond5() public view {
        require(counter.cond() < 111111, "condition 5 met");
    }
}
   "#,
    );

    // A wide filter that includes the contract's canonical predicate runs one contract-level
    // campaign and reports each selected predicate separately.
    cmd.args(["test", "--mt", "invariant_cond[1-4]"]).assert_failure().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/CounterTest.t.sol:CounterTest
[FAIL: condition 1 met] invariant_cond1
	[Sequence] (original: [..], shrunk: [..])
...

[FAIL: condition 2 met] invariant_cond2
	[Sequence] (original: [..], shrunk: [..])
...
[FAIL: condition 3 met] invariant_cond3
	[Sequence] (original: [..], shrunk: [..])
...

CounterTest invariants: 3/4 invariants broken
[FAIL: condition 1 met] invariant_cond1
...
"#]]);

    // Re-running a single target replays cond3's persisted counterexample and exits without
    // running a fresh campaign — only the primary block, no secondary [FAIL]s, no
    // persisted-failures footer, no campaign roll-up. A stderr warning calls out
    // the other selected predicate with a persisted failure if it would otherwise be included.
    cmd.forge_fuse().args(["test", "--mt", "invariant_cond3"]).assert_failure().stdout_eq(str![[
        r#"
No files changed, compilation skipped
...
Ran 1 test for test/CounterTest.t.sol:CounterTest
[FAIL: condition 3 met]
	[Sequence] (original: 5, shrunk: 5)
...
 invariant_cond3() (runs: 1, calls: 5, reverts: 0)
...
"#
    ]]);
}

#[forgetest_init]
fn invariant_campaign_keeps_contract_boundary_with_no_match_test(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 5;
        config.invariant.depth = 20;
    });
    prj.add_source(
        "Counter.sol",
        r#"
contract Counter {
    uint256 public cond;

    function inc() public {
        cond++;
    }
}
   "#,
    );
    prj.add_test(
        "FilteredInvariantTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";
import {Counter} from "../src/Counter.sol";

contract FilteredInvariantTest is Test {
    Counter public counter;

    function setUp() public {
        counter = new Counter();
        targetContract(address(counter));
    }

    function invariant_a_excluded_by_filter() public view {
        require(counter.cond() < 1, "a broken");
    }

    function invariant_b_checked() public view {
        require(counter.cond() < 2, "b broken");
    }

    function invariant_c_checked() public view {
        require(counter.cond() < 3, "c broken");
    }
}
   "#,
    );

    let output = cmd.args(["test", "--nmt", "invariant_a_excluded_by_filter"]).assert_failure();
    let stdout = String::from_utf8_lossy(&output.get_output().stdout);
    assert!(
        stdout.contains("Ran 1 test for test/FilteredInvariantTest.t.sol:FilteredInvariantTest"),
        "{stdout}"
    );
    assert!(stdout.contains("FilteredInvariantTest invariants: 2/2 invariants broken"), "{stdout}");
    assert!(stdout.contains("[FAIL: b broken] invariant_b_checked"), "{stdout}");
    assert!(stdout.contains("[FAIL: c broken] invariant_c_checked"), "{stdout}");
    assert!(!stdout.contains("invariant_a_excluded_by_filter"), "{stdout}");
}

// Verifies that a single selected predicate keeps the output compact: no secondary failure
// blocks and no persisted-failures footer.
#[forgetest_init]
fn invariant_campaign_single_predicate_stays_clean(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 5;
        config.invariant.depth = 50;
    });
    prj.add_source(
        "Counter.sol",
        r#"
contract Counter {
    uint256 public cond;

    function inc() public {
        cond++;
    }
}
   "#,
    );
    prj.add_test(
        "CounterTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";
import {Counter} from "../src/Counter.sol";

contract CounterTest is Test {
    Counter public counter;

    function setUp() public {
        counter = new Counter();
    }

    function invariant_breakable() public view {
        require(counter.cond() < 3, "primary broken");
    }

    function invariant_other_breakable() public view {
        require(counter.cond() < 4, "other broken");
    }

    function invariant_safe() public view {
        require(counter.cond() < 1000000, "should never break");
    }
}
   "#,
    );

    // Only the selected predicate runs: a single [FAIL] block, no suite roll-up, and the
    // never-selected `invariant_safe` produces no output.
    let output = cmd.args(["test", "--mt", "invariant_breakable"]).assert_failure();
    let stdout = String::from_utf8_lossy(&output.get_output().stdout);
    assert!(stdout.contains("Ran 1 test for test/CounterTest.t.sol:CounterTest"), "{stdout}");
    assert!(stdout.contains("[FAIL: primary broken]"), "{stdout}");
    assert!(stdout.contains(" invariant_breakable() (runs:"), "{stdout}");
    assert!(!stdout.contains("Invariant/Property Tests:"), "{stdout}");
    assert!(!stdout.contains("invariant_other_breakable"), "{stdout}");
    assert!(!stdout.contains("invariant_safe"), "{stdout}");

    // The same isolation applies when the selected predicate is not the contract's first
    // invariant function.
    let output =
        cmd.forge_fuse().args(["test", "--mt", "invariant_other_breakable"]).assert_failure();
    let stdout = String::from_utf8_lossy(&output.get_output().stdout);
    assert!(stdout.contains("[FAIL: other broken]"), "{stdout}");
    assert!(stdout.contains(" invariant_other_breakable() (runs:"), "{stdout}");
    assert!(!stdout.contains("Invariant/Property Tests:"), "{stdout}");
    assert!(!stdout.contains("invariant_breakable"), "{stdout}");
    assert!(!stdout.contains("invariant_safe"), "{stdout}");
}

// A handler `assert(false)` is routed to the dedicated `Assertion Tests:` section instead of
// being attributed to every live invariant. The live invariants stay green; the campaign keeps
// running for its full budget. See also `handler::handler_assertion_routed_to_handler_section`.
#[forgetest_init]
fn handler_assertion_is_reported_separately(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 10;
        config.invariant.fail_on_revert = false;
    });
    prj.add_source(
        "AssertHandler.sol",
        r#"
contract AssertHandler {
    uint256 public calls;

    function alwaysAssert() external {
        calls++;
        assert(false);
    }
}
   "#,
    );
    prj.add_test(
        "AssertAllAssertTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";
import {AssertHandler} from "../src/AssertHandler.sol";

contract AssertAllAssertTest is Test {
    AssertHandler handler;

    function setUp() public {
        handler = new AssertHandler();
        targetContract(address(handler));
    }

    function invariant_a() public view {}

    function invariant_b() public view {}
}
   "#,
    );

    let output = cmd.args(["test", "--mt", "invariant_a"]).assert_failure();
    let stdout = String::from_utf8_lossy(&output.get_output().stdout);
    assert!(stdout.contains("Ran 1 test for test/AssertAllAssertTest.t.sol:AssertAllAssertTest"));
    assert!(stdout.contains("Assertion Tests: 1 assertion bug(s) found"), "{stdout}");
    assert!(
        stdout.contains(
            "[FAIL: panic: assertion failed (0x01)] src/AssertHandler.sol:AssertHandler::alwaysAssert"
        ),
        "{stdout}"
    );
    assert!(stdout.contains(" invariant_a() (runs: 1, calls: 10, reverts: 10)"), "{stdout}");
    assert!(!stdout.contains("Invariant/Property Tests:"), "{stdout}");
    assert!(!stdout.contains("invariant_b"), "{stdout}");
}

// Verifies an explicitly selected optimization invariant runs as its own campaign. Boolean
// predicates in the same contract are not mixed into optimization mode; when unfiltered they run
// as a separate boolean campaign (covered below).
#[forgetest_init]
fn selected_optimization_runs_separately(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 5;
    });
    prj.add_source(
        "OptHandler.sol",
        r#"
contract OptHandler {
    uint256 public x;
    // Every call improves the optimum, so that a best sequence always exists.
    function bump(uint256 v) public { x += v % 100 + 1; }
}
   "#,
    );
    prj.add_test(
        "OptTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";
import {OptHandler} from "../src/OptHandler.sol";

contract OptTest is Test {
    OptHandler h;
    function setUp() public { h = new OptHandler(); targetContract(address(h)); }

    /// @notice Optimization invariant — primary maximizes int256.
    function invariant_maximize() public view returns (int256) {
        return int256(h.x());
    }

    function invariant_boolean_one() public view {
        require(h.x() < 1000000, "should not exceed 1M");
    }

    function invariant_boolean_two() public view {
        require(h.x() != 42, "magic value not allowed");
    }
}
   "#,
    );

    cmd.args(["test", "--mt", "invariant_maximize"]).assert_success().stdout_eq(str![[r#"
...
[PASS]
	[Best sequence] [..]
...
 invariant_maximize() (best: [..], runs: 1, calls: 5)
...
"#]]);
}

#[forgetest_init]
fn optimization_does_not_suppress_boolean_invariants(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 2;
    });
    prj.add_test(
        "MixedInvariantTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract MixedInvariantHandler {
    uint256 public counter;

    function inc() public {
        counter++;
    }
}

contract MixedInvariantTest is Test {
    MixedInvariantHandler handler;

    function setUp() public {
        handler = new MixedInvariantHandler();
        targetContract(address(handler));
    }

    function invariant_maximize() public view returns (int256) {
        return int256(handler.counter());
    }

    function invariant_boolean() public view {
        require(handler.counter() < 1, "boolean broken");
    }
}
   "#,
    );

    assert_invariant(cmd.args(["test"])).failure().stdout_eq(str![[r#"
...
Ran 2 tests for test/MixedInvariantTest.t.sol:MixedInvariantTest
...
[FAIL: boolean broken]
	[SEQUENCE]
...
 invariant_boolean() ([RUNS])
...
[PASS]
...
 invariant_maximize() (best: [..], runs: 1, calls: 2)
...
Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Verifies that the `afterInvariant` hook keeps running on later runs even after an earlier
// invariant has already broken.
#[forgetest_init]
fn after_invariant_runs_after_earlier_failure(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 5;
        config.invariant.depth = 20;
    });
    prj.add_source(
        "Counter.sol",
        r#"
contract Counter {
    uint256 public cond;

    function inc() public {
        cond++;
    }
}
   "#,
    );
    prj.add_test(
        "AfterInvariantTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";
import {Counter} from "../src/Counter.sol";

contract AfterInvariantTest is Test {
    Counter public counter;

    function setUp() public {
        counter = new Counter();
        targetContract(address(counter));
    }

    // Breaks early in run 1.
    function invariant_first() public view {
        require(counter.cond() < 2, "first broken");
    }

    // Never breaks; keeps the campaign alive past run 1.
    function invariant_second() public view {
        require(counter.cond() < 1000000, "second broken");
    }

    // Always reverts; only reached on later runs if the hook isn't gated campaign-wide.
    function afterInvariant() public pure {
        require(false, "after_invariant_marker");
    }
}
   "#,
    );

    cmd.args(["test", "--mt", "invariant_"]).assert_failure().stdout_eq(str![[r#"
...
[FAIL: after_invariant_marker] invariant_first
...
"#]]);
}

// Verifies a stale persisted secondary failure (settings have changed since it was written) is
// not silently dropped from the campaign — the secondary is re-evaluated instead.
#[forgetest_init]
fn secondary_persisted_revalidates_on_settings_change(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 5;
        config.invariant.depth = 50;
        config.invariant.fail_on_revert = false;
    });
    prj.add_source(
        "Counter.sol",
        r#"
contract Counter {
    uint256 public cond;

    function inc() public {
        cond++;
    }
}
   "#,
    );
    prj.add_test(
        "StaleSecondaryTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";
import {Counter} from "../src/Counter.sol";

contract StaleSecondaryTest is Test {
    Counter public counter;

    function setUp() public {
        counter = new Counter();
        targetContract(address(counter));
    }

    function invariant_first() public view {
        require(counter.cond() < 2, "first broken");
    }

    function invariant_second() public view {
        require(counter.cond() < 3, "second broken");
    }
}
   "#,
    );

    // First run: both invariants break in the shared campaign and persist their counterexamples
    // under the current settings (fail_on_revert = false).
    cmd.args(["test", "--mt", "invariant_"]).assert_failure();

    // Flip a tracked InvariantSettings field so the persisted secondary cache is now stale.
    prj.update_config(|config| {
        config.invariant.fail_on_revert = true;
    });

    // Re-run the shared campaign. With the fix, the stale secondary cache is rejected
    // and `invariant_second` is re-evaluated — the suite roll-up shows 2/2 broken. With the
    // bug, the bare `.exists()` check filtered the secondary out and only the primary block
    // would render (no roll-up).
    cmd.forge_fuse().args(["test", "--mt", "invariant_"]).assert_failure().stdout_eq(str![[r#"
No files changed, compilation skipped

Ran 1 test for test/StaleSecondaryTest.t.sol:StaleSecondaryTest
[FAIL: first broken] invariant_first
	[Sequence] (original: 2, shrunk: 2)
		sender=[..] addr=[src/Counter.sol:Counter]0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f calldata=inc() args=[]
		sender=[..] addr=[src/Counter.sol:Counter]0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f calldata=inc() args=[]

[FAIL: second broken] invariant_second
	[Sequence] (original: 3, shrunk: 3)
		sender=[..] addr=[src/Counter.sol:Counter]0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f calldata=inc() args=[]
		sender=[..] addr=[src/Counter.sol:Counter]0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f calldata=inc() args=[]
		sender=[..] addr=[src/Counter.sol:Counter]0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f calldata=inc() args=[]

StaleSecondaryTest invariants: 2/2 invariants broken
[FAIL: first broken] invariant_first
[FAIL: second broken] invariant_second
2 invariant failure(s) persisted to [..]/cache/invariant/failures/StaleSecondaryTest — rerun to shrink
 StaleSecondaryTest invariants (runs: 1, calls: 3, reverts: 0)

╭----------+----------+-------+---------+----------╮
| Contract | Selector | Calls | Reverts | Discards |
+==================================================+
| Counter  | inc      | 3     | 0       | 0        |
╰----------+----------+-------+---------+----------╯

Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/StaleSecondaryTest.t.sol:StaleSecondaryTest
[FAIL: first broken] invariant_first
	[Sequence] (original: 2, shrunk: 2)
		sender=[..] addr=[src/Counter.sol:Counter]0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f calldata=inc() args=[]
		sender=[..] addr=[src/Counter.sol:Counter]0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f calldata=inc() args=[]

[FAIL: second broken] invariant_second
	[Sequence] (original: 3, shrunk: 3)
		sender=[..] addr=[src/Counter.sol:Counter]0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f calldata=inc() args=[]
		sender=[..] addr=[src/Counter.sol:Counter]0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f calldata=inc() args=[]
		sender=[..] addr=[src/Counter.sol:Counter]0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f calldata=inc() args=[]

StaleSecondaryTest invariants: 2/2 invariants broken
[FAIL: first broken] invariant_first
[FAIL: second broken] invariant_second
2 invariant failure(s) persisted to [..]/cache/invariant/failures/StaleSecondaryTest — rerun to shrink
 StaleSecondaryTest invariants (runs: 1, calls: 3, reverts: 0)

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);
}

// Verifies that a persisted secondary failure does not suppress the current predicate after its
// implementation changes.
#[forgetest_init]
fn secondary_persisted_revalidates_after_code_change(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 3;
        config.invariant.shrink_run_limit = 0;
        config.invariant.show_metrics = false;
    });
    prj.add_source(
        "Counter.sol",
        r#"
contract Counter {
    uint256 public cond;

    function inc() public {
        cond++;
    }
}
   "#,
    );
    let test = r#"
import {Test} from "forge-std/Test.sol";
import {Counter} from "../src/Counter.sol";

contract PersistedSecondaryTest is Test {
    Counter public counter;

    function setUp() public {
        counter = new Counter();
        targetContract(address(counter));
    }

    function invariant_anchor() public pure {
        require(true);
    }

    function invariant_secondary() public view {
        require(counter.cond() < 2, "old secondary");
    }
}
   "#;
    prj.add_test("PersistedSecondaryTest.t.sol", test);

    cmd.args(["test", "--mt", "invariant_"]).assert_failure();
    let persisted = prj
        .root()
        .join("cache/invariant/failures/PersistedSecondaryTest/invariants/invariant_secondary");
    let persisted_json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&persisted).unwrap()).unwrap();
    assert_eq!(persisted_json["call_sequence"].as_array().unwrap().len(), 2);

    prj.add_test(
        "PersistedSecondaryTest.t.sol",
        &test.replace(
            "counter.cond() < 2, \"old secondary\"",
            "counter.cond() != 3, \"new secondary\"",
        ),
    );

    cmd.forge_fuse().args(["test", "--mt", "invariant_"]).assert_failure().stdout_eq(str![[r#"
...
[FAIL: new secondary] invariant_secondary
...
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);

    let persisted_json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(persisted).unwrap()).unwrap();
    assert_eq!(persisted_json["call_sequence"].as_array().unwrap().len(), 3);
}

// Verifies that a compatible persisted secondary failure is replayed even when the fresh
// campaign has no budget to rediscover it.
#[forgetest_init]
fn secondary_persisted_replays_without_fresh_runs(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 2;
        config.invariant.shrink_run_limit = 0;
        config.invariant.show_metrics = false;
    });
    let test = r#"
import {Test} from "forge-std/Test.sol";

contract ReplayCounter {
    uint256 public value;

    function inc() public {
        value++;
    }
}

contract PersistedSecondaryReplayTest is Test {
    ReplayCounter public counter;

    function setUp() public {
        counter = new ReplayCounter();
        targetContract(address(counter));
    }

    function invariant_anchor() public pure {}

    function invariant_secondary() public view {
        require(counter.value() < 2, "secondary still broken");
    }
}
   "#;
    prj.add_test("PersistedSecondaryReplayTest.t.sol", test);

    cmd.args(["test", "--mt", "invariant_"]).assert_failure();

    prj.update_config(|config| {
        config.invariant.runs = 0;
    });
    cmd.forge_fuse().args(["test", "--mt", "invariant_"]).assert_failure().stdout_eq(str![[r#"
...
[FAIL: secondary still broken] invariant_secondary
...
PersistedSecondaryReplayTest invariants: 1/2 invariants broken
...
 PersistedSecondaryReplayTest invariants (runs: 0, calls: 0, reverts: 0)
...
"#]]);

    // The same sequence now asserts in the handler while the predicate passes. It is stale as a
    // predicate failure and must not be attributed to `invariant_secondary`.
    prj.add_test(
        "PersistedSecondaryReplayTest.t.sol",
        &test.replace("value++;", "assert(false);").replace(
            "require(counter.value() < 2, \"secondary still broken\");",
            "require(true, \"secondary still broken\");",
        ),
    );
    let output = cmd.forge_fuse().args(["test", "--mt", "invariant_"]).assert_success();
    let stdout = String::from_utf8_lossy(&output.get_output().stdout);
    assert!(!stdout.contains("[FAIL: secondary still broken] invariant_secondary"), "{stdout}");
}

// Verifies that a cached secondary sequence-call revert is attributed to that predicate when
// fail-on-revert is enabled and the fresh campaign has no budget.
#[forgetest_init]
fn secondary_persisted_replays_fail_on_revert(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 1;
        config.invariant.shrink_run_limit = 0;
        config.invariant.show_metrics = false;
    });
    prj.add_test(
        "PersistedSecondaryRevertTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract RevertingTarget {
    uint256 public calls;

    function fail() public {
        calls++;
        revert("secondary revert");
    }
}

contract PersistedSecondaryRevertTest is Test {
    RevertingTarget public target;

    function setUp() public {
        target = new RevertingTarget();
        targetContract(address(target));
    }

    /// forge-config: default.invariant.fail-on-revert = true
    function invariant_anchor() public pure {}

    /// forge-config: default.invariant.fail-on-revert = true
    function invariant_secondary() public pure {}
}
   "#,
    );

    cmd.args(["test", "--mt", "invariant_"]).assert_failure();
    let persisted = prj.root().join(
        "cache/invariant/failures/PersistedSecondaryRevertTest/invariants/invariant_secondary",
    );
    assert!(persisted.is_file());
    std::fs::remove_file(persisted.with_file_name("invariant_anchor")).unwrap();

    prj.update_config(|config| {
        config.invariant.runs = 0;
    });
    cmd.forge_fuse().args(["test", "--mt", "invariant_"]).assert_failure().stdout_eq(str![[r#"
...
[FAIL: secondary revert] invariant_secondary
...
PersistedSecondaryRevertTest invariants: 1/2 invariants broken
...
 PersistedSecondaryRevertTest invariants (runs: 0, calls: 0, reverts: 0)
...
"#]]);
}

// A nested callee can be recorded as the reverter for a terminal predicate failure. The
// predicate selector, rather than the reverter address, identifies the cached secondary.
#[forgetest_init]
fn secondary_persisted_replays_nested_revert(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 1;
        config.invariant.shrink_run_limit = 0;
        config.invariant.show_metrics = false;
    });
    prj.add_test(
        "PersistedSecondaryNestedRevertTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract NestedReverter {
    function fail() external pure {
        revert("nested predicate revert");
    }
}

contract NestedRevertTarget {
    bool public broken;

    function breakInvariant() external {
        broken = true;
    }
}

contract PersistedSecondaryNestedRevertTest is Test {
    NestedReverter public reverter;
    NestedRevertTarget public target;

    function setUp() public {
        reverter = new NestedReverter();
        target = new NestedRevertTarget();
        targetContract(address(target));
    }

    function invariant_anchor() public pure {}

    function invariant_secondary() public view {
        if (target.broken()) reverter.fail();
    }
}
   "#,
    );

    cmd.args(["test", "--mt", "invariant_"]).assert_failure();
    let persisted = prj.root().join(
        "cache/invariant/failures/PersistedSecondaryNestedRevertTest/invariants/invariant_secondary",
    );
    assert!(persisted.is_file());

    prj.update_config(|config| {
        config.invariant.runs = 0;
    });
    cmd.forge_fuse().args(["test", "--mt", "invariant_"]).assert_failure().stdout_eq(str![[r#"
...
[FAIL: nested predicate revert] invariant_secondary
...
PersistedSecondaryNestedRevertTest invariants: 1/2 invariants broken
...
 PersistedSecondaryNestedRevertTest invariants (runs: 0, calls: 0, reverts: 0)
...
"#]]);
}

// Cached secondaries have already been validated against their persisted failure site. A generic
// re-shrink must not replace that predicate failure with a handler assertion.
#[forgetest_init]
fn secondary_persisted_skips_generic_reshrink(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.seed = Some(U256::ONE);
        config.invariant.runs = 100;
        config.invariant.depth = 10;
        config.invariant.shrink_run_limit = 0;
        config.invariant.show_metrics = false;
    });
    prj.add_test(
        "PersistedSecondaryShrinkTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract SiteChangingTarget {
    bool public armed;
    bool public broken;

    function arm() external {
        armed = true;
    }

    function trigger() external {
        assert(armed);
        broken = true;
    }
}

contract PersistedSecondaryShrinkTest is Test {
    SiteChangingTarget public target;

    function setUp() public {
        target = new SiteChangingTarget();
        targetContract(address(target));
    }

    function invariant_anchor() public pure {}

    function invariant_secondary() public view {
        require(!target.broken(), "secondary predicate");
    }
}
   "#,
    );

    cmd.args(["test", "--mt", "invariant_"]).assert_failure();
    let failure_root = prj.root().join("cache/invariant/failures/PersistedSecondaryShrinkTest");
    let persisted = failure_root.join("invariants/invariant_secondary");
    let mut persisted_json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&persisted).unwrap()).unwrap();
    let calls = persisted_json["call_sequence"].as_array().unwrap();
    let arm = calls.iter().find(|call| call["func_name"] == "arm").unwrap().clone();
    let trigger = calls.iter().find(|call| call["func_name"] == "trigger").unwrap().clone();
    persisted_json["call_sequence"] = serde_json::json!([arm, trigger]);
    // Legacy persisted entries did not identify their failure site. Their confirmed replay must
    // still bypass generic shrinking so the predicate reason, trace, and sequence stay aligned.
    persisted_json.as_object_mut().unwrap().remove("failure_site");
    std::fs::write(&persisted, serde_json::to_vec_pretty(&persisted_json).unwrap()).unwrap();
    let _ = std::fs::remove_file(persisted.with_file_name("invariant_anchor"));
    let _ = std::fs::remove_dir_all(failure_root.join("handlers"));

    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.invariant.shrink_run_limit = 100;
    });
    let stdout = cmd
        .forge_fuse()
        .args(["test", "--mt", "invariant_"])
        .assert_failure()
        .get_output()
        .stdout_lossy();
    assert!(stdout.contains("[FAIL: secondary predicate] invariant_secondary"), "{stdout}");
    assert!(stdout.contains("[Sequence] (original: 2, shrunk: 2)"), "{stdout}");
    assert!(stdout.contains("calldata=arm()"), "{stdout}");
    assert!(stdout.contains("calldata=trigger()"), "{stdout}");
}

// Verifies that a compatible persisted secondary remains in the report while the campaign
// continues to discover another predicate failure.
#[forgetest_init]
fn secondary_persisted_continues_campaign(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 2;
        config.invariant.depth = 3;
        config.invariant.shrink_run_limit = 0;
        config.invariant.show_metrics = false;
    });
    let test = r#"
import {Test} from "forge-std/Test.sol";

contract Counter {
    uint256 public cond;

    function inc() public {
        cond++;
    }
}

contract PersistedSecondaryContinuationTest is Test {
    Counter public counter;

    function setUp() public {
        counter = new Counter();
        targetContract(address(counter));
    }

    function invariant_anchor() public pure {
        require(true);
    }

    function invariant_secondary() public view {
        require(counter.cond() < 2, "secondary broken");
    }

    function invariant_later() public view {
        require(counter.cond() < 100, "later broken");
    }
}
   "#;
    prj.add_test("PersistedSecondaryContinuationTest.t.sol", test);

    cmd.args(["test", "--mt", "invariant_"]).assert_failure();
    let persisted = prj.root().join(
        "cache/invariant/failures/PersistedSecondaryContinuationTest/invariants/invariant_secondary",
    );
    assert!(persisted.is_file());

    prj.add_test(
        "PersistedSecondaryContinuationTest.t.sol",
        &test.replace(
            "counter.cond() < 100, \"later broken\"",
            "counter.cond() != 3, \"later broken\"",
        ),
    );

    cmd.forge_fuse().args(["test", "--mt", "invariant_"]).assert_failure().stdout_eq(str![[r#"
...
[FAIL: secondary broken] invariant_secondary
...
[FAIL: later broken] invariant_later
...
PersistedSecondaryContinuationTest invariants: 2/3 invariants broken
...
"#]]);
}

// Verifies that when the campaign anchor passes but another selected predicate fails, the report
// doesn't render a hollow `[FAIL]` header for the primary and the suite roll-up counts only the
// actually-broken invariants.
#[forgetest_init]
fn secondary_only_failure_no_hollow_fail(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 5;
        config.invariant.depth = 50;
    });
    prj.add_source(
        "Counter.sol",
        r#"
contract Counter {
    uint256 public cond;

    function inc() public {
        cond++;
    }
}
   "#,
    );
    prj.add_test(
        "SecondaryOnlyTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";
import {Counter} from "../src/Counter.sol";

contract SecondaryOnlyTest is Test {
    Counter public counter;

    function setUp() public {
        counter = new Counter();
        targetContract(address(counter));
    }

    // Campaign anchor; never breaks.
    function invariant_anchor_safe() public view {
        require(counter.cond() < 1000000, "safe broken");
    }

    // Another selected predicate; breaks within the first run.
    function invariant_secondary_breakable() public view {
        require(counter.cond() < 2, "breakable broken");
    }

    function invariant_third_safe() public view {
        require(counter.cond() < 1000000, "third safe broken");
    }

    function invariant_fourth_safe() public view {
        require(counter.cond() < 1000000, "fourth safe broken");
    }
}
   "#,
    );

    let output = cmd.args(["test", "--mt", "invariant_"]).assert_failure();
    let stdout = String::from_utf8_lossy(&output.get_output().stdout);
    assert!(stdout.contains("[FAIL: breakable broken] invariant_secondary_breakable"), "{stdout}");
    assert!(stdout.contains("SecondaryOnlyTest invariants: 1/4 invariants broken"), "{stdout}");
    assert!(stdout.contains("[PASS] invariant_anchor_safe"), "{stdout}");
    assert!(stdout.contains("[PASS] invariant_third_safe"), "{stdout}");
    assert!(stdout.contains("[PASS] invariant_fourth_safe"), "{stdout}");
    assert!(stdout.contains(" SecondaryOnlyTest invariants (runs: 5, calls: 250, reverts: 0)"));
    assert_eq!(
        stdout.matches("| Contract | Selector | Calls | Reverts | Discards |").count(),
        1,
        "{stdout}"
    );
    assert!(!stdout.contains(" invariant_anchor_safe() (runs:"), "{stdout}");
    assert!(!stdout.contains("[FAIL: safe broken] invariant_anchor_safe"), "{stdout}");
}

// Verifies `forge test --rerun` records the predicate that actually failed inside a merged
// campaign, not just the campaign anchor. Otherwise a secondary-only failure would be rerun as
// the passing anchor and incorrectly succeed.
#[forgetest_init]
fn rerun_replays_non_anchor_invariant_failure(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 5;
        config.invariant.depth = 50;
    });
    prj.add_source(
        "Counter.sol",
        r#"
contract Counter {
    uint256 public cond;

    function inc() public {
        cond++;
    }
}
   "#,
    );
    prj.add_test(
        "RerunSecondaryOnlyTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";
import {Counter} from "../src/Counter.sol";

contract RerunSecondaryOnlyTest is Test {
    Counter public counter;

    function setUp() public {
        counter = new Counter();
        targetContract(address(counter));
    }

    function invariant_anchor_safe() public view {
        require(counter.cond() < 1000000, "safe broken");
    }

    function invariant_secondary_breakable() public view {
        require(counter.cond() < 2, "breakable broken");
    }
}
   "#,
    );

    cmd.args(["test", "--mt", "invariant_"]).assert_failure();

    let test_failures = std::fs::read_to_string(prj.root().join("cache/test-failures")).unwrap();
    assert!(test_failures.contains("invariant_secondary_breakable"), "{test_failures}");
    assert!(!test_failures.contains("invariant_anchor_safe"), "{test_failures}");

    let output = cmd.forge_fuse().args(["test", "--rerun"]).assert_failure();
    let stdout = String::from_utf8_lossy(&output.get_output().stdout);
    assert!(stdout.contains("[FAIL: breakable broken]"), "{stdout}");
    assert!(stdout.contains(" invariant_secondary_breakable() (runs:"), "{stdout}");
    assert!(!stdout.contains("invariant_anchor_safe"), "{stdout}");
}

// Verifies the structured JSON failure event emitted at campaign end attributes the broken
// invariant in declaration order (deterministic) instead of using arbitrary HashMap iteration.
#[forgetest_init]
fn failure_event_uses_declaration_order(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 5;
    });
    prj.add_source(
        "Counter.sol",
        r#"
contract Counter {
    uint256 public cond;

    function inc() public {
        cond++;
    }
}
   "#,
    );
    prj.add_test(
        "FailureEventTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";
import {Counter} from "../src/Counter.sol";

contract FailureEventTest is Test {
    Counter public counter;

    function setUp() public {
        counter = new Counter();
        targetContract(address(counter));
    }

    // Declaration-order: a, b, c. All break on the same call.
    function invariant_a() public view {
        require(counter.cond() < 1, "a broken");
    }

    function invariant_b() public view {
        require(counter.cond() < 1, "b broken");
    }

    function invariant_c() public view {
        require(counter.cond() < 1, "c broken");
    }
}
   "#,
    );

    // The event must name `invariant_a` (first declared broken invariant) with its matching
    // reason — not whichever entry HashMap iteration surfaces.
    cmd.args(["test", "--mt", "invariant_"]).assert_failure().stderr_eq(str![[r#"
...
{"timestamp":[..],"event":"failure","invariant":"invariant_a","target":"test/FailureEventTest.t.sol:FailureEventTest","reason":"a broken"}
...
"#]]);
}

// An invariant that already fails in the initial state must emit its failure event when the
// campaign starts, even if no other invariant breaks later.
#[forgetest_init]
fn failure_event_reports_initial_state_failure(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 2;
        config.invariant.depth = 5;
    });
    prj.add_test(
        "InitialFailureTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract Handler {
    function noop() public {}
}

contract InitialFailureTest is Test {
    function setUp() public {
        targetContract(address(new Handler()));
    }

    function invariant_initial() public pure {
        require(false, "initial broken");
    }

    function invariant_holds() public pure {}
}
   "#,
    );

    cmd.args(["test", "--mt", "invariant_"]).assert_failure().stderr_eq(str![[r#"
...
{"timestamp":[..],"event":"failure","invariant":"invariant_initial","target":"test/InitialFailureTest.t.sol:InitialFailureTest","reason":"initial broken"}
...
"#]]);
}

// Persisted corpus entries must not replay calls the current invariant settings no longer allow.
#[forgetest_init]
fn invariant_corpus_respects_current_senders_and_selectors(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 32;
        config.invariant.depth = 20;
        config.invariant.workers =
            foundry_config::InvariantWorkers::Fixed(std::num::NonZeroUsize::new(1).unwrap());
        config.invariant.corpus.corpus_dir = Some("invariant_corpus".into());
        config.invariant.corpus.corpus_gzip = false;
    });
    let add_test = |sender: &str, selector: &str| {
        let touch_targeted = selector == "touch";
        prj.add_test(
            "CorpusPolicyTest.t.sol",
            &format!(
                r#"
import {{Test}} from "forge-std/Test.sol";

contract CorpusPolicyTarget {{
    address public unexpected;

    function touch() external {{
        if (msg.sender != {sender} || !{touch_targeted}) unexpected = msg.sender;
    }}

    function other() external {{
        if (msg.sender != {sender} || {touch_targeted}) unexpected = msg.sender;
    }}
}}

contract CorpusPolicyTest is Test {{
    CorpusPolicyTarget target;

    function setUp() public {{
        target = new CorpusPolicyTarget();
        targetSender({sender});
        bytes4[] memory selectors = new bytes4[](1);
        selectors[0] = CorpusPolicyTarget.{selector}.selector;
        targetSelector(FuzzSelector({{addr: address(target), selectors: selectors}}));
    }}

    function invariant_only_current_policy() public view {{
        require(target.unexpected() == address(0), "stale corpus call");
    }}
}}
   "#
            ),
        );
    };

    add_test("address(0xA11CE)", "touch");
    cmd.args(["test", "--mc", "CorpusPolicyTest"]).assert_success();

    // Changing only the sender must not replay calls from the previous sender.
    add_test("address(0xB0B)", "touch");
    cmd.forge_fuse().args(["test", "--mc", "CorpusPolicyTest"]).assert_success();

    // Changing only the selector must not replay calls to the previous selector.
    add_test("address(0xB0B)", "other");
    cmd.forge_fuse().args(["test", "--mc", "CorpusPolicyTest"]).assert_success().stdout_eq(str![[
        r#"
...
Ran 1 test for test/CorpusPolicyTest.t.sol:CorpusPolicyTest
[PASS] invariant_only_current_policy() (runs: 32, calls: 640, reverts: 0, failed corpus replays: 2)

╭--------------------+----------+-------+---------+----------╮
| Contract           | Selector | Calls | Reverts | Discards |
+============================================================+
| CorpusPolicyTarget | other    | 640   | 0       | 0        |
╰--------------------+----------+-------+---------+----------╯

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#
    ]]);
}

// Corpus entries that share a prefix which creates a dynamic target must all replay: the shared
// prefix is executed once and its created target stays registered for every entry under it.
#[forgetest_init]
fn invariant_corpus_replays_shared_dynamic_target_prefix(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 8;
        config.invariant.depth = 5;
        config.invariant.workers =
            foundry_config::InvariantWorkers::Fixed(std::num::NonZeroUsize::new(1).unwrap());
        config.invariant.corpus.corpus_dir = Some("invariant_corpus".into());
        config.invariant.corpus.corpus_gzip = false;
    });
    prj.add_test(
        "DynamicCorpusTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract Child {
    uint256 public calls;

    function f() external {
        calls++;
    }

    function g() external {
        calls++;
    }
}

contract Factory {
    Child public child;

    function create() external {
        child = new Child();
    }
}

contract DynamicCorpusTest is Test {
    Factory factory;

    function setUp() public {
        factory = new Factory();
    }

    function invariant_dynamic_targets() public view {}
}
   "#,
    );

    // `setUp` deploys the factory from the test contract, and `create()` deploys the child from
    // the factory; both use the first nonce.
    let factory = address!("0x7FA9385bE102ac3EAc297483Dd6233D62b3e1496").create(1);
    let child = factory.create(1);
    let tx = |target: Address, selector: &str| {
        format!(
            r#"{{"sender":"0x0000000000000000000000000000000000010000","target":"{target}","calldata":"{selector}","value":"0x0"}}"#
        )
    };
    let create = tx(factory, "0xefc81a8c");
    let corpus = prj.root().join("invariant_corpus").join("DynamicCorpusTest");
    std::fs::create_dir_all(&corpus).unwrap();
    for (id, call) in [(1, "0x26121ff0"), (2, "0xe2179b8e")] {
        std::fs::write(
            corpus.join(format!("00000000-0000-0000-0000-00000000000{id}-1.json")),
            format!("[{create},{}]", tx(child, call)),
        )
        .unwrap();
    }
    assert_eq!(std::fs::read_dir(&corpus).unwrap().count(), 2);

    assert_invariant(cmd.args(["test", "--mc", "DynamicCorpusTest"])).success().stdout_eq(str![[
        r#"
...
[PASS] invariant_dynamic_targets() ([RUNS])
...
"#
    ]]);
}

// Calls hoisted from handler sub-calls must respect `targetSenders`.
#[forgetest_init]
fn invariant_corpus_hoisting_respects_target_senders(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 32;
        config.invariant.depth = 20;
        config.invariant.workers =
            foundry_config::InvariantWorkers::Fixed(std::num::NonZeroUsize::new(1).unwrap());
        config.invariant.corpus.corpus_dir = Some("invariant_corpus".into());
    });
    prj.add_test(
        "HoistSenderTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract HoistSenderToken {
    address public unexpected;

    function touch() external {
        if (tx.origin != address(0xA11CE)) unexpected = tx.origin;
    }
}

contract HoistSenderHandler {
    HoistSenderToken token;

    constructor(HoistSenderToken _token) {
        token = _token;
    }

    function poke() external {
        token.touch();
    }
}

contract HoistSenderTest is Test {
    HoistSenderToken token;

    function setUp() public {
        token = new HoistSenderToken();
        targetContract(address(token));
        targetContract(address(new HoistSenderHandler(token)));
        targetSender(address(0xA11CE));
    }

    function invariant_only_target_sender() public view {
        require(token.unexpected() == address(0), "unexpected sender");
    }
}
   "#,
    );

    cmd.args(["test", "--mc", "HoistSenderTest"]).assert_success().stdout_eq(str![[r#"
...
Ran 1 test for test/HoistSenderTest.t.sol:HoistSenderTest
[PASS] invariant_only_target_sender() (runs: 32, calls: 640, reverts: 0)
...
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Corpus metrics reported during an invariant campaign go to stderr, so `--json` stdout stays one
// JSON document.
#[forgetest_init]
fn invariant_corpus_metrics_keep_json_stdout_clean(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.depth = 10;
        config.invariant.timeout = Some(7);
        config.invariant.corpus.corpus_dir = Some("invariant_corpus".into());
    });
    prj.add_test(
        "InvariantMetrics.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract InvariantMetricsHandler {
    uint256 public counter;

    function inc() external {
        counter++;
    }
}

contract InvariantMetricsTest is Test {
    function setUp() public {
        targetContract(address(new InvariantMetricsHandler()));
    }

    function invariant_holds() public pure {}
}
   "#,
    );

    // The campaign keeps every worker busy until its timeout, so do not start one per core.
    let output = cmd.args(["test", "--json", "-j2"]).assert_success();
    serde_json::from_slice::<serde_json::Value>(&output.get_output().stdout).unwrap();
    output.stderr_eq(str![[r#"
...
{"timestamp":[..],"event":"pulse","contract":"test/InvariantMetrics.t.sol:InvariantMetricsTest",[..]}
...
"#]]);
}

// A handler call whose intrinsic gas or calldata floor is above `call_gas_limit` runs with that
// amount as its limit instead of aborting the campaign with a transaction validation error.
#[forgetest_init]
fn invariant_call_gas_limit_covers_intrinsic_gas(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 5;
        config.invariant.depth = 5;
        config.invariant.call_gas_limit = Some(40_000);
    });
    prj.add_test(
        "CallGasFloor.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract WideCalldata {
    function poke(bytes32[1024] calldata) external {}
}

contract CallGasFloorTest is Test {
    function setUp() public {
        targetContract(address(new WideCalldata()));
    }

    function invariant_wide_calls_run() public {}
}

contract Ping {
    function ping() external {}
}

contract FreshSenderTest is Test {
    function setUp() public {
        targetContract(address(new Ping()));
        targetSender(address(0xBEEF));
    }

    function invariant_fresh_sender_runs() public {}
}
   "#,
    );
    // Before Prague there is no calldata floor, and the intrinsic gas alone is above the cap. The
    // call then runs with exactly its intrinsic gas: nothing is left to execute, so it reverts,
    // but the campaign goes on.
    prj.update_config(|config| config.evm_version = "cancun".parse().unwrap());
    cmd.args(["test", "--mt", "invariant_wide_calls_run"]).assert_success().stdout_eq(str![[r#"
...
[PASS] invariant_wide_calls_run() (runs: 5, calls: 25, reverts: 25)
...
"#]]);
    // From Prague the calldata floor is the bound, and it leaves the call gas to run.
    prj.update_config(|config| config.evm_version = "prague".parse().unwrap());
    cmd.forge_fuse().args(["test", "--mt", "invariant_wide_calls_run"]).assert_success().stdout_eq(
        str![[r#"
...
[PASS] invariant_wide_calls_run() (runs: 5, calls: 25, reverts: 0)
...
"#]],
    );
    // Tempo T1 charges a nonce-zero sender for its account on top of the Ethereum intrinsic gas,
    // so the bound comes from the network's own validation. As before Prague, the call is left
    // with no gas to execute and reverts.
    cmd.forge_fuse()
        .args(["test", "--mt", "invariant_fresh_sender_runs", "--network", "tempo"])
        .args(["--hardfork", "tempo:T1"])
        .assert_success()
        .stdout_eq(str![[r#"
...
[PASS] invariant_fresh_sender_runs() (runs: 5, calls: 25, reverts: 25)
...
"#]]);
}

// Campaign calls, and the replays and shrinks of a failure, run under `call_gas_limit`, while
// `setUp` and target discovery keep the project limit.
#[forgetest_init]
fn invariant_call_gas_limit_caps_campaign_calls(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 2;
        config.invariant.depth = 2;
        config.invariant.call_gas_limit = Some(1_000_000);
    });
    prj.add_test(
        "CallGasReplay.t.sol",
        r#"
contract LowGasProbe {
    bool public lowGas;

    function record() external {
        require(msg.sender == address(0xBEEF), "wrong sender");
        lowGas = gasleft() < 2_000_000;
    }
}

contract CallGasReplayTest {
    LowGasProbe probe;
    uint256[600] pad;

    function setUp() public {
        require(gasleft() > 2_000_000, "setUp under the cap");
        probe = new LowGasProbe();
    }

    function targetContracts() public view returns (address[] memory targets) {
        targets = new address[](1);
        targets[0] = address(probe);
    }

    // Reads more cold storage than the cap allows, so discovery must keep the project limit.
    function targetSenders() public view returns (address[] memory senders) {
        uint256 sum;
        for (uint256 i; i < pad.length; ++i) {
            sum += pad[i];
        }
        senders = new address[](1 + sum);
        senders[0] = address(0xBEEF);
    }

    function invariant_never_low_gas() public view {
        require(!probe.lowGas(), "low gas");
    }
}
   "#,
    );
    // The replayed trace must show the handler under the cap: with the project limit it would
    // see enough gas, record `false`, and the printed replay would not match the failure.
    cmd.args(["test", "--mt", "invariant_never_low_gas", "-vvvv"]).assert_failure().stdout_eq(
        str![[r#"
...
[FAIL: low gas]
	[Sequence] (original: 1, shrunk: 1)
		sender=0x000000000000000000000000000000000000bEEF addr=[test/CallGasReplay.t.sol:LowGasProbe]0x[..] calldata=record() args=[]
 invariant_never_low_gas() (runs: 1, calls: 1, reverts: 0)
...
  [..] CallGasReplayTest::invariant_never_low_gas()
    ├─ [..] LowGasProbe::lowGas() [staticcall]
    │   └─ ← [Return] true
...
"#]],
    );
    // Corpus replay runs under the cap too: without the persisted failure, the corpus entry that
    // holds the `record()` call must still break the invariant.
    prj.update_config(|config| {
        config.invariant.corpus.corpus_dir = Some("invariant_corpus".into());
    });
    let failures = prj.root().join("cache").join("invariant").join("failures");
    std::fs::remove_dir_all(&failures).unwrap();
    cmd.forge_fuse().args(["test", "--mt", "invariant_never_low_gas"]).assert_failure();
    std::fs::remove_dir_all(&failures).unwrap();
    let corpus_dir = prj.root().join("invariant_corpus");
    cmd.forge_fuse()
        .args(["fuzz", "replay", "--mt", "invariant_never_low_gas", "--corpus-dir"])
        .arg(&corpus_dir)
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: corpus replay failed:
corpus entry [..] failed during replay: invariant `invariant_never_low_gas` broken] invariant_never_low_gas() ([GAS])
...
"#]]);
}

// With `max_gas_price`, each handler call reads its own fuzzed `tx.gasprice` within the maximum,
// even below the configured `gas_price`, while invariant checks keep reading the configured price
// and a `vm.txGasPrice` override wins. Failures show the price, and the persisted failure replays
// it after the setting is removed.
#[forgetest_init]
fn invariant_max_gas_price(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 10;
        config.invariant.depth = 10;
        config.invariant.max_gas_price = Some(1_000_000_000);
        config.gas_price = Some(10_000_000_000);
    });
    prj.add_test(
        "GasPrice.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract PriceProbe {
    uint256 public seen;
    bool public called;

    function poke() external {
        seen = tx.gasprice;
        called = true;
    }
}

contract ConfiguredPriceTest is Test {
    PriceProbe probe;

    function setUp() public {
        probe = new PriceProbe();
        targetContract(address(probe));
    }

    function invariant_checks_read_configured_price() public view {
        require(tx.gasprice == 10 gwei, "fuzzed gas price leaked");
        require(probe.seen() <= 1 gwei, "gas price above max");
    }

    function invariant_handler_reads_configured_price() public view {
        require(!probe.called() || probe.seen() == 10 gwei, "fuzzed gas price");
    }

    function invariant_checks_read_unset_price() public view {
        require(tx.gasprice == 0, "fuzzed gas price leaked");
    }
}

contract OverriddenPriceTest is Test {
    PriceProbe probe;

    function setUp() public {
        vm.txGasPrice(7);
        probe = new PriceProbe();
        targetContract(address(probe));
    }

    function invariant_never_called() public view {
        require(!probe.called(), "called");
    }
}
   "#,
    );

    cmd.args(["test", "--mt", "invariant_checks_read_configured_price"])
        .assert_success()
        .stdout_eq(str![[r#"
...
[PASS] invariant_checks_read_configured_price() (runs: 10, calls: 100, reverts: 0)
...
"#]]);

    // Without a configured `gas_price`, checks read the default price again after each call.
    prj.update_config(|config| config.gas_price = None);
    cmd.forge_fuse()
        .args(["test", "--mt", "invariant_checks_read_unset_price"])
        .assert_success()
        .stdout_eq(str![[r#"
...
[PASS] invariant_checks_read_unset_price() (runs: 10, calls: 100, reverts: 0)
...
"#]]);
    prj.update_config(|config| config.gas_price = Some(10_000_000_000));

    cmd.forge_fuse()
        .args(["test", "--mc", "OverriddenPriceTest"])
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: called]
	[Sequence] (original: [..], shrunk: 1)
		sender=[..] addr=[test/GasPrice.t.sol:PriceProbe]0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f calldata=poke() args=[]
...
"#]]);

    cmd.forge_fuse()
        .args(["test", "--mt", "invariant_handler_reads_configured_price"])
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: fuzzed gas price]
	[Sequence] (original: [..], shrunk: 1)
		sender=[..] addr=[test/GasPrice.t.sol:PriceProbe]0x[..] gasprice=[..] calldata=poke() args=[]
...
"#]]);

    // Without fuzzed prices a new campaign cannot break the invariant, so only the persisted
    // failure, replayed at its recorded price, still does.
    prj.update_config(|config| {
        config.invariant.max_gas_price = None;
        config.invariant.show_solidity = true;
    });
    cmd.assert_failure().stdout_eq(str![[r#"
...
[FAIL: fuzzed gas price]
	[Sequence] (original: [..], shrunk: 1)
		vm.nextCallGasPrice([..]);
		vm.prank([..]);
		PriceProbe(0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f).poke();
...
"#]]);
    std::fs::remove_dir_all(prj.root().join("cache").join("invariant")).unwrap();
    cmd.assert_success().stdout_eq(str![[r#"
...
[PASS] invariant_handler_reads_configured_price() (runs: 10, calls: 100, reverts: 0)
...
"#]]);
}

// The Solidity repro of a fuzzed gas price reproduces the campaign under `--optimize --via-ir`,
// including a handler that pins the same price with `vm.txGasPrice`: the override persists after
// the call, as in the campaign, instead of being taken for the fuzzed price and reset.
#[forgetest]
fn invariant_max_gas_price_solidity_repro(prj: _, cmd: _) {
    prj.insert_utils();
    prj.update_config(|config| {
        config.invariant.runs = 10;
        config.invariant.depth = 10;
        config.invariant.max_gas_price = Some(1_000_000_000);
        config.invariant.show_solidity = true;
    });
    prj.add_test(
        "PinnedPrice.t.sol",
        r#"
import "./utils/Test.sol";

contract Pinner {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function pin() external {
        vm.txGasPrice(tx.gasprice);
    }
}

contract PinnedPriceTest is Test {
    Pinner pinner;

    function setUp() public {
        pinner = new Pinner();
    }

    function invariant_price_not_pinned() public view {
        require(tx.gasprice == 0, "pinned");
    }
}
   "#,
    );

    let stdout = cmd
        .args(["test", "--mt", "invariant_price_not_pinned"])
        .assert_failure()
        .get_output()
        .stdout_lossy();
    let repro = stdout
        .lines()
        .skip_while(|line| !line.contains("[Sequence]"))
        .skip(1)
        .take_while(|line| line.starts_with("\t\t"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(repro.contains("vm.nextCallGasPrice("), "{stdout}");
    assert!(!repro.contains("tx.gasprice"), "{stdout}");

    prj.add_test(
        "PinnedPriceRegression.t.sol",
        &format!(
            r#"
import "./PinnedPrice.t.sol";

contract PinnedPriceRegression is PinnedPriceTest {{
    function test_regression() public {{
{repro}
        invariant_price_not_pinned();
    }}
}}
   "#
        ),
    );
    for args in [&[][..], &["--optimize", "--via-ir"][..]] {
        cmd.forge_fuse()
            .args(["test", "--mt", "test_regression"])
            .args(args)
            .assert_failure()
            .stdout_eq(str![[r#"
...
[FAIL: pinned] test_regression() ([GAS])
...
"#]]);
    }
}

// With `gas_starvation_weight`, a handler call can run again with one of its calls to another
// contract short of gas, and the starved run counts only when that call still succeeds. This
// finds a vault that ignores that its ledger ran out of gas, while a payment that reverts for
// lack of gas fails neither `fail_on_revert` nor a handler that records the failure. Failures
// show the starved call and its gas, and the persisted failure and the corpus replay them after
// the setting is removed.
#[forgetest_init]
fn invariant_gas_starvation(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.seed = Some(U256::from(7u32));
        config.invariant.runs = 10;
        config.invariant.depth = 10;
        config.fs_permissions.add(PathPermission::read_write("./journal.txt"));
    });
    let source = r#"
import {CommonBase} from "forge-std/Base.sol";
import {Test} from "forge-std/Test.sol";

uint256 constant LEDGER_SLOTS = 32;

contract Ledger {
    mapping(uint256 => uint256) internal entries;
    uint256 public records;

    // Writes new storage slots, which costs about 700k gas for 32 of them.
    function record() external {
        for (uint256 i; i < LEDGER_SLOTS; ++i) {
            entries[records * LEDGER_SLOTS + i] = 1;
        }
        ++records;
    }
}

contract Vault {
    Ledger public immutable ledger = new Ledger();
    uint256 public paid;

    // Ignores that the ledger ran out of gas.
    function payWithTry() external {
        ++paid;
        try ledger.record() {} catch {}
    }

    // Ignores that the ledger ran out of gas.
    function payWithLowLevelCall() external {
        ++paid;
        (bool recorded,) = address(ledger).call(abi.encodeCall(Ledger.record, ()));
        recorded;
    }

    function payChecked() external {
        ++paid;
        ledger.record();
    }
}

abstract contract VaultTest is Test {
    Vault vault = new Vault();

    function invariant_every_payment_is_recorded() public view {
        require(vault.paid() == vault.ledger().records(), "payment not recorded");
    }
}

contract TryHandler is Test {
    Vault vault;

    constructor(Vault vault_) {
        vault = vault_;
    }

    function pay(address payer) external {
        vm.prank(payer);
        vault.payWithTry();
    }
}

contract TryTest is VaultTest {
    function setUp() public {
        targetContract(address(new TryHandler(vault)));
    }
}

contract LowLevelCallHandler {
    Vault vault;

    constructor(Vault vault_) {
        vault = vault_;
    }

    function pay() external {
        vault.payWithLowLevelCall();
    }
}

contract LowLevelCallTest is VaultTest {
    function setUp() public {
        targetContract(address(new LowLevelCallHandler(vault)));
    }
}

// A payment that reverts for lack of gas is not a bug. The handler must not see one, and it must
// keep the gas for its own bookkeeping.
contract CheckedHandler {
    Vault vault;
    bool public paymentFailed;
    uint256[] internal ghosts;

    constructor(Vault vault_) {
        vault = vault_;
    }

    function pay() external {
        vault.payChecked();
    }

    function tryPay() external {
        try vault.payChecked() {
            for (uint256 i; i < 32; ++i) {
                ghosts.push(i);
            }
        } catch {
            paymentFailed = true;
        }
    }
}

contract CheckedTest is VaultTest {
    CheckedHandler handler;

    function setUp() public {
        handler = new CheckedHandler(vault);
        targetContract(address(handler));
    }

    /// forge-config: default.invariant.fail-on-revert = true
    function invariant_payment_never_fails() public view {
        assertFalse(handler.paymentFailed(), "payment failed");
    }
}

// Pays from its constructor.
contract Payer {
    constructor(Vault vault) {
        vault.payWithTry();
    }
}

contract CreateHandler {
    Vault vault;

    constructor(Vault vault_) {
        vault = vault_;
    }

    function pay() external {
        new Payer(vault);
    }
}

contract CreateTest is VaultTest {
    function setUp() public {
        targetContract(address(new CreateHandler(vault)));
    }
}

contract FileHandler is CommonBase {
    Vault vault;
    uint256 public lines;

    constructor(Vault vault_) {
        vault = vault_;
    }

    function log() external {
        ++lines;
        vm.writeLine("journal.txt", "entry");
        vault.payWithTry();
    }

    // Writes a line only in a run where the ledger ran out of gas.
    function logMissingRecord() external {
        vault.payWithTry();
        if (vault.paid() != vault.ledger().records()) {
            ++lines;
            vm.writeLine("journal.txt", "entry");
        }
    }
}

contract FileTest is Test {
    Vault vault = new Vault();
    FileHandler handler = new FileHandler(vault);

    function setUp() public {
        vm.writeFile("journal.txt", "");
        targetContract(address(handler));
    }

    /// forge-config: default.invariant.runs = 1
    function invariant_one_line_per_write() public view {
        uint256 lines = bytes(vm.readFile("journal.txt")).length / 6;
        assertEq(lines, handler.lines(), "line not written once");
    }
}
   "#;
    prj.add_test("GasStarvation.t.sol", source);

    // Calls run with all their gas by default.
    cmd.args(["test", "--mc", "TryTest"]).assert_success().stdout_eq(str![[r#"
...
[PASS] invariant_every_payment_is_recorded() (runs: 10, calls: 100, reverts: 0)
...
"#]]);

    prj.update_config(|config| config.invariant.gas_starvation_weight = 50);
    cmd.forge_fuse().args(["test", "--mc", "CheckedTest"]).assert_success().stdout_eq(str![[r#"
...
[PASS] invariant_every_payment_is_recorded() (runs: 10, calls: 100, reverts: 0)
...
[PASS] invariant_payment_never_fails() (runs: 10, calls: 100, reverts: 0)
...
"#]]);

    // The calls of a contract that the handler creates are not the handler's, so none is starved.
    cmd.forge_fuse().args(["test", "--mc", "CreateTest"]).assert_success().stdout_eq(str![[r#"
...
[PASS] invariant_every_payment_is_recorded() (runs: 10, calls: 100, reverts: 0)
...
"#]]);

    // A call that writes a file runs once, and a second run does not write.
    cmd.forge_fuse().args(["test", "--mc", "FileTest"]).assert_success().stdout_eq(str![[r#"
...
[PASS] invariant_one_line_per_write() (runs: 1, calls: 10, reverts: 0)
...
"#]]);

    cmd.forge_fuse().args(["test", "--mc", "LowLevelCallTest"]).assert_failure().stdout_eq(str![[
        r#"
...
[FAIL: payment not recorded]
	[Sequence] (original: [..], shrunk: 1)
		sender=[..] addr=[test/GasStarvation.t.sol:LowLevelCallHandler]0x[..] starved_call=0 starved_gas=[..] calldata=pay() args=[]
...
"#
    ]]);

    // The replayed trace shows the ledger halt for lack of gas inside a payment that succeeds.
    prj.update_config(|config| {
        config.invariant.corpus.corpus_dir = Some("invariant_corpus".into());
    });
    cmd.forge_fuse().args(["test", "--mc", "TryTest", "-vvvv"]).assert_failure().stdout_eq(str![[
        r#"
...
[FAIL: payment not recorded]
	[Sequence] (original: [..], shrunk: 1)
		sender=[..] addr=[test/GasStarvation.t.sol:TryHandler]0x[..] starved_call=0 starved_gas=[..] calldata=pay(address) args=[[..]]
...
    ├─ [..] Vault::payWithTry()
    │   ├─ [..] Ledger::record()
    │   │   └─ ← [..] EvmError: [..]
    │   └─ ← [Stop]
...
"#
    ]]);

    // Without starvation a new campaign cannot break the invariant, so only the persisted
    // failure, replayed with its starved call, still does.
    prj.update_config(|config| {
        config.invariant.gas_starvation_weight = 0;
        config.invariant.show_solidity = true;
    });
    cmd.forge_fuse().args(["test", "--mc", "TryTest"]).assert_failure().stdout_eq(str![[r#"
...
[FAIL: payment not recorded]
	[Sequence] (original: [..], shrunk: 1)
		// Gas starvation: call 0 runs with [..] gas.
		vm.prank([..]);
		TryHandler(0x[..]).pay([..]);
...
"#]]);

    // The corpus entry of the failure holds the starved call too.
    std::fs::remove_dir_all(prj.root().join("cache").join("invariant")).unwrap();
    let corpus_dir = prj.root().join("invariant_corpus");
    cmd.forge_fuse()
        .args(["fuzz", "replay", "--mc", "TryTest", "--corpus-dir"])
        .arg(&corpus_dir)
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: corpus replay failed:
corpus entry [..] failed during replay: invariant `invariant_every_payment_is_recorded` broken] invariant_every_payment_is_recorded() ([GAS])
...
"#]]);

    std::fs::remove_dir_all(&corpus_dir).unwrap();
    cmd.forge_fuse().args(["test", "--mc", "TryTest"]).assert_success().stdout_eq(str![[r#"
...
[PASS] invariant_every_payment_is_recorded() (runs: 10, calls: 100, reverts: 0)
...
"#]]);

    // A persisted gas limit replays as it is. The ledger then needs less gas than that limit, so
    // the failure no longer reproduces.
    prj.update_config(|config| {
        config.invariant.gas_starvation_weight = 50;
        config.invariant.corpus.corpus_dir = None;
    });
    cmd.forge_fuse().args(["test", "--mc", "TryTest"]).assert_failure();
    prj.update_config(|config| config.invariant.gas_starvation_weight = 0);
    prj.add_test("GasStarvation.t.sol", &source.replace("LEDGER_SLOTS = 32", "LEDGER_SLOTS = 2"));
    cmd.forge_fuse().args(["test", "--mc", "TryTest"]).assert_success().stdout_eq(str![[r#"
...
[PASS] invariant_every_payment_is_recorded() (runs: 10, calls: 100, reverts: 0)
...
"#]]);
}
