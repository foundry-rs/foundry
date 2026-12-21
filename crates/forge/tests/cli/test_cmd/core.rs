//! Core test functionality tests

use foundry_compilers::{
    artifacts::output_selection::ContractOutputSelection, cache::CompilerCache,
    multi::MultiCompilerSettings,
};
use foundry_test_utils::{
    TestCommand, TestProject,
    snapbox::cmd::OutputAssert,
    str,
    util::{OTHER_SOLC_VERSION, OutputExt, SOLC_VERSION, read_string},
};
use regex::Regex;
use serde_json::{Value, json};
use std::path::Path;

#[forgetest_init]
fn failing_test_after_failed_setup(prj: _, cmd: _) {
    prj.add_test(
        "FailingTestAfterFailedSetup.t.sol",
        r#"
import "forge-std/Test.sol";

contract FailingTestAfterFailedSetupTest is Test {
    function setUp() public {
        assertTrue(false);
    }

    function testAssertSuccess() public {
        assertTrue(true);
    }

    function testAssertFailure() public {
        assertTrue(false);
    }
}
"#,
    );

    cmd.arg("test").assert_failure().stdout_eq(str![[r#"
...
Ran 1 test for test/FailingTestAfterFailedSetup.t.sol:FailingTestAfterFailedSetupTest
[FAIL: assertion failed] setUp() ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/FailingTestAfterFailedSetup.t.sol:FailingTestAfterFailedSetupTest
[FAIL: assertion failed] setUp() ([GAS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

"#]]);
}

#[forgetest_init]
fn legacy_assertions(prj: _, cmd: _) {
    prj.add_test(
        "LegacyAssertions.t.sol",
        r#"
import "forge-std/Test.sol";

contract NoAssertionsRevertTest is Test {
    function testMultipleAssertFailures() public {
        vm.assertEq(uint256(1), uint256(2));
        vm.assertLt(uint256(5), uint256(4));
    }
}

/// forge-config: default.legacy_assertions = true
contract LegacyAssertionsTest {
    bool public failed;

    function setFailed() external {
        failed = true;
    }

    function testFlagNotSetSuccess() public {}

    function testFlagSetFailure() public {
        failed = true;
    }

    function testFlagSetInCallFailure() public {
        this.setFailed();
    }
}

/// forge-config: default.legacy_assertions = true
/// forge-config: default.isolate = false
contract LegacyAssertionsNonIsolatedTest is LegacyAssertionsTest {}

// Non-view on purpose: calls into it must be CALLs, which run isolated.
contract Asserter {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function fail() external {
        vm.assertTrue(false);
    }

    function failThenRevert() external {
        vm.assertTrue(false);
        revert();
    }

    // Sends 17 wei from 0x5316812db67073C4d4af8BB3000C5B86c2877e94 on chain 1.
    function broadcast() external {
        vm.broadcastRawTransaction(
            hex"f860806483030d40946fd0a0cff9a87adf51695b40b4fa267855a8f4c6118025a03ebeabbcfe43c2c982e99b376b5fb6e765059d7f215533c8751218cac99bbd80a00a56cf5c382442466770a756e81272d06005c9e90fb8dbc5b53af499d5aca856"
        );
    }
}

/// forge-config: default.assertions_revert = false
contract NonRevertingAssertionsTest is Test {
    Asserter asserter = new Asserter();

    function testBodyFailure() public {
        vm.assertTrue(false);
    }

    function testCallFailure() public {
        asserter.fail();
    }

    function testRevertedCallFailureIsDropped() public {
        try asserter.failThenRevert() {} catch {}
    }

    // A call that runs a nested transaction replaces the running state with its own.
    function testNestedTransactionKeepsFailure() public {
        vm.chainId(1);
        vm.deal(0x5316812db67073C4d4af8BB3000C5B86c2877e94, 1 ether);
        vm.assertTrue(false);
        asserter.broadcast();
    }
}

/// forge-config: default.assertions_revert = false
/// forge-config: default.isolate = false
contract NonRevertingAssertionsNonIsolatedTest is NonRevertingAssertionsTest {}
"#,
    );

    cmd.args(["test", "-j1"]).assert_failure().stdout_eq(str![[r#"
...
Ran 3 tests for test/LegacyAssertions.t.sol:LegacyAssertionsNonIsolatedTest
[PASS] testFlagNotSetSuccess() ([GAS])
[FAIL] testFlagSetFailure() ([GAS])
[FAIL] testFlagSetInCallFailure() ([GAS])
Suite result: FAILED. 1 passed; 2 failed; 0 skipped; [ELAPSED]

Ran 3 tests for test/LegacyAssertions.t.sol:LegacyAssertionsTest
[PASS] testFlagNotSetSuccess() ([GAS])
[FAIL] testFlagSetFailure() ([GAS])
[FAIL] testFlagSetInCallFailure() ([GAS])
Suite result: FAILED. 1 passed; 2 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/LegacyAssertions.t.sol:NoAssertionsRevertTest
[FAIL: assertion failed: 1 != 2] testMultipleAssertFailures() ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 4 tests for test/LegacyAssertions.t.sol:NonRevertingAssertionsNonIsolatedTest
[FAIL] testBodyFailure() ([GAS])
[FAIL] testCallFailure() ([GAS])
[FAIL] testNestedTransactionKeepsFailure() ([GAS])
[PASS] testRevertedCallFailureIsDropped() ([GAS])
Suite result: FAILED. 1 passed; 3 failed; 0 skipped; [ELAPSED]

Ran 4 tests for test/LegacyAssertions.t.sol:NonRevertingAssertionsTest
[FAIL] testBodyFailure() ([GAS])
[FAIL] testCallFailure() ([GAS])
[FAIL] testNestedTransactionKeepsFailure() ([GAS])
[PASS] testRevertedCallFailureIsDropped() ([GAS])
Suite result: FAILED. 1 passed; 3 failed; 0 skipped; [ELAPSED]

Ran 5 test suites [ELAPSED]: 4 tests passed, 11 failed, 0 skipped (15 total tests)

Failing tests:
Encountered 2 failing tests in test/LegacyAssertions.t.sol:LegacyAssertionsNonIsolatedTest
[FAIL] testFlagSetFailure() ([GAS])
[FAIL] testFlagSetInCallFailure() ([GAS])

Encountered 2 failing tests in test/LegacyAssertions.t.sol:LegacyAssertionsTest
[FAIL] testFlagSetFailure() ([GAS])
[FAIL] testFlagSetInCallFailure() ([GAS])

Encountered 1 failing test in test/LegacyAssertions.t.sol:NoAssertionsRevertTest
[FAIL: assertion failed: 1 != 2] testMultipleAssertFailures() ([GAS])

Encountered 3 failing tests in test/LegacyAssertions.t.sol:NonRevertingAssertionsNonIsolatedTest
[FAIL] testBodyFailure() ([GAS])
[FAIL] testCallFailure() ([GAS])
[FAIL] testNestedTransactionKeepsFailure() ([GAS])

Encountered 3 failing tests in test/LegacyAssertions.t.sol:NonRevertingAssertionsTest
[FAIL] testBodyFailure() ([GAS])
[FAIL] testCallFailure() ([GAS])
[FAIL] testNestedTransactionKeepsFailure() ([GAS])

Encountered a total of 11 failing tests, 4 tests succeeded

Tip: Run `forge test --rerun` to retry only the 11 failed tests
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

"#]]);
}

#[forgetest_init]
fn evm_profile_no_open_writes_profile_and_exits(prj: _, cmd: _) {
    prj.add_test(
        "EvmProfileNoOpen.t.sol",
        r#"
contract EvmProfileNoOpenTest {
    function testProfile() public {}
}
"#,
    );

    cmd.args(["test", "--match-test", "testProfile", "--evm-profile", "--no-open"])
        .assert_success()
        .stdout_eq(str![[r#"
...
Profile saved to cache/evm_profile_EvmProfileNoOpenTest_testProfile.json

"#]]);

    let profile_path = prj.root().join("cache/evm_profile_EvmProfileNoOpenTest_testProfile.json");
    let profile: Value = serde_json::from_str(&std::fs::read_to_string(profile_path).unwrap())
        .expect("profile should be valid JSON");
    assert_eq!(profile["exporter"], "foundry");
    assert_eq!(profile["profiles"][0]["type"], "evented");
}

// Trace gas is gross: the refund is only subtracted from the test's reported gas. A profile must
// use the trace's gas as is, with isolation from the config (the default) or from `--isolate`.
#[forgetest_init]
fn evm_profile_gas_matches_trace_gas_with_refund(prj: _, cmd: _) {
    prj.add_test(
        "RefundProfile.t.sol",
        r#"
contract Store {
    uint256 public x = 1;

    function clear() external {
        x = 0;
    }
}

contract RefundProfileTest {
    Store store;

    function setUp() public {
        store = new Store();
    }

    function testClear() public {
        store.clear();
    }
}
"#,
    );

    for isolate_flag in [false, true] {
        let mut args = vec!["test", "--match-test", "testClear"];
        if isolate_flag {
            args.push("--isolate");
        }

        let output = cmd
            .forge_fuse()
            .args(&args)
            .args(["--json", "-vvvv"])
            .assert_success()
            .get_output()
            .stdout_lossy();
        let results: Value = serde_json::from_str(&output).unwrap();
        let traces = &results["test/RefundProfile.t.sol:RefundProfileTest"]["test_results"]["testClear()"]
            ["traces"];
        let execution = traces
            .as_array()
            .unwrap()
            .iter()
            .find(|trace| trace[0] == "Execution")
            .expect("execution trace");
        let root = &execution[1]["arena"][0]["trace"];
        let clear = &execution[1]["arena"][1]["trace"];
        assert!(root["gas_refund_counter"].as_u64().unwrap() > 0, "the test should earn a refund");

        cmd.forge_fuse().args(&args).args(["--evm-profile", "--no-open"]).assert_success();
        let profile_path = prj.root().join("cache/evm_profile_RefundProfileTest_testClear.json");
        let file: Value =
            serde_json::from_str(&std::fs::read_to_string(profile_path).unwrap()).unwrap();
        let clear_frame = file["shared"]["frames"]
            .as_array()
            .unwrap()
            .iter()
            .position(|frame| frame["name"] == "Store.clear()")
            .expect("frame of Store.clear()");
        let profile = &file["profiles"][0];
        let events = profile["events"].as_array().unwrap();
        let clear_at = |kind: &str| {
            events
                .iter()
                .find(|event| event["type"] == kind && event["frame"] == clear_frame)
                .and_then(|event| event["at"].as_u64())
                .unwrap()
        };

        assert_eq!(profile["endValue"], root["gas_used"], "test frame, --isolate: {isolate_flag}");
        assert_eq!(
            clear_at("C") - clear_at("O"),
            clear["gas_used"].as_u64().unwrap(),
            "Store.clear() frame, --isolate: {isolate_flag}"
        );
    }
}

#[forgetest_init]
fn evm_profile_conflicts_with_early_return_outputs(cmd: _) {
    cmd.args(["test", "--evm-profile", "--json"]).assert_failure().stderr_eq(str![[r#"
error: the argument '--evm-profile [<FORMAT>]' cannot be used with '--json'

Usage: forge[..] test --evm-profile [<FORMAT>] [PATH]

For more information, try '--help'.

"#]]);

    cmd.forge_fuse().args(["test", "--evm-profile", "--junit"]).assert_failure().stderr_eq(str![[
        r#"
error: the argument '--evm-profile [<FORMAT>]' cannot be used with '--junit'

Usage: forge[..] test --evm-profile [<FORMAT>] [PATH]

For more information, try '--help'.

"#
    ]]);

    cmd.forge_fuse().args(["test", "--evm-profile", "--list"]).assert_failure().stderr_eq(str![[
        r#"
error: the argument '--evm-profile [<FORMAT>]' cannot be used with '--list'

Usage: forge[..] test --evm-profile [<FORMAT>] [PATH]

For more information, try '--help'.

"#
    ]]);
}

#[forgetest_init]
fn flame_outputs_conflict_with_early_return_outputs(cmd: _) {
    cmd.args(["test", "--flamegraph", "--json"]).assert_failure().stderr_eq(str![[r#"
error: the argument '--flamegraph' cannot be used with '--json'

Usage: forge[..] test --flamegraph [PATH]

For more information, try '--help'.

"#]]);

    cmd.forge_fuse().args(["test", "--flamechart", "--list"]).assert_failure().stderr_eq(str![[
        r#"
error: the argument '--flamechart' cannot be used with '--list'

Usage: forge[..] test --flamechart [PATH]

For more information, try '--help'.

"#
    ]]);
}

#[forgetest_init]
fn test_list_outputs_matching_tests(prj: _, cmd: _) {
    prj.add_test(
        "ListTests.t.sol",
        r#"
contract ListTests {
    function test_alpha() public pure {}
    function test_beta() public pure {}
    function testFuzz_value(uint256 value) public pure {
        value;
    }
}
"#,
    );
    prj.add_test(
        "ConstructorArgListTests.t.sol",
        r#"
contract ConstructorArgListTests {
    constructor(uint256 value) {
        value;
    }

    function test_constructor_arg() public pure {}
}
"#,
    );

    cmd.args(["test", "--list", "--match-test", "test_"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
test/ListTests.t.sol
  ListTests
    test_alpha
    test_beta


"#]]);

    // Path-filtered listing should not compile unrelated sources.
    prj.add_test("Broken.t.sol", "contract");
    cmd.forge_fuse()
        .args(["test", "--list", "--match-test", "test_alpha", "--json"])
        .arg("test/ListTests.t.sol")
        .assert_success()
        .stdout_eq("{\"test/ListTests.t.sol\":{\"ListTests\":[\"test_alpha\"]}}\n");
}

// Listing tests must not write ABI-only artifacts that later cached builds treat as fresh.
#[forgetest]
fn test_list_does_not_poison_build_cache(prj: _, cmd: _) {
    let artifact = prj.root().join("out/ListCache.t.sol/ListCacheTest.json");
    let cache = prj.root().join("cache/solidity-files-cache.json");
    // Extra output files bypass the ABI cache and exercise the uncached fallback.
    for extra_output_files in [vec![], vec![ContractOutputSelection::Metadata]] {
        prj.update_config(|config| config.extra_output_files = extra_output_files.clone());
        prj.add_test(
            "ListCache.t.sol",
            "contract ListCacheTest { function test_value() public pure { require(1 == 1); } }",
        );
        cmd.forge_fuse().arg("build").assert_success();
        let artifact_before = std::fs::read_to_string(&artifact).unwrap();
        let cache_before = std::fs::read_to_string(&cache).unwrap();

        prj.add_test(
            "ListCache.t.sol",
            "contract ListCacheTest { function test_value() public pure { require(1 == 2); } }",
        );
        cmd.forge_fuse().args(["test", "--list"]).assert_success();
        assert_eq!(std::fs::read_to_string(&artifact).unwrap(), artifact_before);
        assert_eq!(std::fs::read_to_string(&cache).unwrap(), cache_before);
        cmd.forge_fuse().arg("test").assert_failure().stdout_eq(str![[r#"
...
Ran 1 test for test/ListCache.t.sol:ListCacheTest
[FAIL: EvmError: Revert] test_value() ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)
...
"#]]);
    }
}

#[forgetest_init]
fn evm_profile_requires_execution_trace(prj: _, cmd: _) {
    prj.add_test(
        "EvmProfileNoExecutionTrace.t.sol",
        r#"
contract EvmProfileNoExecutionTraceTest {
    function setUp() public {
        revert("setUp failed");
    }

    function testProfile() public {}
}
"#,
    );

    cmd.args(["test", "--match-test", "testProfile", "--evm-profile", "--no-open"])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: cannot generate EVM profile for EvmProfileNoExecutionTraceTest::setUp: no execution trace (test may have failed in setUp/constructor or been skipped)

"#]]);
}

#[forgetest_init]
fn evm_profile_errors_when_no_tests_match(prj: _, cmd: _) {
    prj.add_test(
        "EvmProfileNoMatch.t.sol",
        r#"
contract EvmProfileNoMatchTest {
    function testProfile() public {}
}
"#,
    );

    cmd.args(["test", "--match-test", "missing", "--evm-profile", "--no-open"])
        .assert_failure()
        .stderr_eq(str![[r#"
...
Error: cannot generate EVM profile: no tests were executed

"#]]);
}

#[forgetest_init]
fn flamegraph_requires_execution_trace(prj: _, cmd: _) {
    prj.add_test(
        "FlamegraphNoExecutionTrace.t.sol",
        r#"
contract FlamegraphNoExecutionTraceTest {
    function setUp() public {
        revert("setUp failed");
    }

    function testProfile() public {}
}
"#,
    );

    cmd.args(["test", "--match-test", "testProfile", "--flamegraph"])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: cannot generate flamegraph for FlamegraphNoExecutionTraceTest::setUp: no execution trace (test may have failed in setUp/constructor or been skipped)

"#]]);
}

#[forgetest_init]
fn flame_outputs_profile_test_after_before_test_setup(prj: _, cmd: _) {
    prj.add_test(
        "FlameBeforeTestSetup.t.sol",
        r#"
contract FlameBeforeTestSetupTest {
    function beforeTestSetup(bytes4 testSelector)
        public
        view
        returns (bytes[] memory beforeTestCalldata)
    {
        if (testSelector == this.testProfile.selector) {
            beforeTestCalldata = new bytes[](1);
            beforeTestCalldata[0] = abi.encodeCall(this.beforeOnly, ());
        }
    }

    function beforeOnly() public {}

    function testProfile() public {}
}
"#,
    );

    cmd.args(["test", "--match-test", "testProfile", "--flamegraph", "--no-open"]).assert_success();
    let flamegraph = std::fs::read_to_string(
        prj.root().join("cache/flamegraph_FlameBeforeTestSetupTest_testProfile.svg"),
    )
    .unwrap();
    assert!(flamegraph.contains("FlameBeforeTestSetupTest.testProfile()"));
    assert!(!flamegraph.contains("FlameBeforeTestSetupTest.beforeOnly()"));

    cmd.forge_fuse()
        .args(["test", "--match-test", "testProfile", "--flamechart", "--no-open"])
        .assert_success();
    let flamechart = std::fs::read_to_string(
        prj.root().join("cache/flamechart_FlameBeforeTestSetupTest_testProfile.svg"),
    )
    .unwrap();
    assert!(flamechart.contains("FlameBeforeTestSetupTest.testProfile()"));
    assert!(!flamechart.contains("FlameBeforeTestSetupTest.beforeOnly()"));
}

#[forgetest_init]
fn payment_failure(prj: _, cmd: _) {
    prj.add_test(
        "PaymentFailure.t.sol",
        r#"
import "forge-std/Test.sol";

contract Payable {
    function pay() public payable {}
}

contract PaymentFailureTest is Test {
    function testCantPay() public {
        Payable target = new Payable();
        vm.prank(address(1));
        target.pay{value: 1}();
    }
}
"#,
    );

    cmd.arg("test").assert_failure().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/PaymentFailure.t.sol:PaymentFailureTest
[FAIL: EvmError: Revert] testCantPay() ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/PaymentFailure.t.sol:PaymentFailureTest
[FAIL: EvmError: Revert] testCantPay() ([GAS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

"#]]);
}

#[forgetest]
fn rerun_keeps_empty_path_selection(prj: _, cmd: _) {
    // Any fallback to compiling the whole project hits this syntax error.
    prj.add_test("Excluded.t.sol", "contract Excluded {");
    prj.create_file(
        "cache/test-failures",
        r#"{"version":1,"failures":[{"contract":"test/Gone.t.sol:Gone","test":"testGone"}]}"#,
    );

    cmd.args(["test", "--rerun", "--list", "--json", "--match-path", "test/Gone.t.sol"])
        .assert_json_stdout("{}");
    cmd.forge_fuse()
        .args(["test", "--rerun", "--list", "--json", "--no-match-path", "test/Excluded.t.sol"])
        .assert_json_stdout("{}");
    cmd.forge_fuse()
        .args(["test", "--rerun", "--json", "--match-path", "test/Gone.t.sol"])
        .assert_json_stdout("{}");
}

#[forgetest_init]
fn rerun_filters_same_named_tests_by_contract(prj: _, cmd: _) {
    prj.add_test(
        "RerunSameName.t.sol",
        r#"
import "forge-std/Test.sol";

contract FailingSameNameTest is Test {
    function testSharedName() public {
        assertTrue(false);
    }
}

contract PassingSameNameTest is Test {
    function testSharedName() public {
        assertTrue(true);
    }
}
"#,
    );

    cmd.args(["test", "-j1"]).assert_failure().stdout_eq(str![[r#"
...
Ran 1 test for test/RerunSameName.t.sol:FailingSameNameTest
[FAIL: assertion failed] testSharedName() ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/RerunSameName.t.sol:PassingSameNameTest
[PASS] testSharedName() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 2 test suites [ELAPSED]: 1 tests passed, 1 failed, 0 skipped (2 total tests)
...
"#]]);

    cmd.forge_fuse().args(["test", "--rerun", "-j1"]).assert_failure().stdout_eq(str![[r#"
No files changed, compilation skipped

Ran 1 test for test/RerunSameName.t.sol:FailingSameNameTest
[FAIL: assertion failed] testSharedName() ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)
...
"#]]);
}

pub(super) const IMPORT_DEPLOY: &str = r#"import "../script/Deploy.s.sol";"#;
const FAILING_SCRIPT: &str = r#"pragma solidity ^0.8.0;
contract Deploy { function testDeploy() public pure { revert("broken"); } }"#;
const DEPLOY_FAILURE: &str = r#"{"script/Deploy.s.sol:Deploy": {
    "test_results": {"testDeploy()": {"status":"Failure", "reason":"broken", "...":"{...}"}},
    "...":"{...}"
}}"#;
const FAILING_TEST: &str = "contract Selected { function testOther() public pure { revert(); } }";
pub(super) const SCRIPT_PROFILES: &str = r#"[profile.default]
additional_compiler_profiles = [{ name = "prod", via_ir = true }]
compilation_restrictions = [{ paths = "test/Prod*.sol", via_ir = true }]
"#;

fn add_prod_deploy(prj: &TestProject, script: &str) {
    prj.create_file("foundry.toml", SCRIPT_PROFILES);
    prj.add_script("Deploy.s.sol", script);
    prj.add_test("Prod.t.sol", IMPORT_DEPLOY);
}

fn assert_script_job(prj: &TestProject, version: &str, profile: &str) {
    let cache = CompilerCache::<MultiCompilerSettings>::read(prj.cache()).unwrap();
    let entry = &cache.files[std::path::Path::new("script/Deploy.s.sol")];
    assert_eq!(entry.artifacts_versions().count(), 1);
    assert!(entry.contains(&version.parse().unwrap(), profile));
}

fn check_deploy(prj: &TestProject, args: &[&str]) -> OutputAssert {
    prj.forge_command()
        .args(["test", "--json"])
        .args(args)
        .assert_json_stdout_with_status(false, DEPLOY_FAILURE)
}

#[forgetest]
fn filtered_tests_share_script_importers_within_each_profile(prj: _, cmd: _) {
    prj.create_file("foundry.toml", SCRIPT_PROFILES);
    let test = "function testDeploy() public pure {}";
    for name in ["Alone", "First", "Second", "Shared"] {
        prj.add_script(&format!("{name}.sol"), &format!("contract {name} {{ {test} }}"));
    }
    let first = r#"import "../script/First.sol";"#;
    let second = r#"import "../script/Second.sol";"#;
    prj.add_test("ProdA.t.sol", first);
    prj.add_test("ProdB.t.sol", second);
    // Both covers two jobs that Alternative could also build. Selected covers Shared indirectly.
    let pair = format!(r#"{second} import "../script/Alone.sol";"#);
    prj.add_test("Both.t.sol", &format!("{first} {pair}"));
    prj.add_test("Base.sol", r#"import "../script/Shared.sol"; abstract contract Base {}"#);
    let selected = format!("contract Selected is Base {{ {test} }}");
    prj.add_test("Selected.t.sol", &format!(r#"import "./Base.sol"; {selected}"#));
    prj.add_script("Invalid.sol", &format!("contract Invalid {{ constructor(uint) {{}} {test} }}"));
    let other = r#"import "../script/Shared.sol"; import "../script/Invalid.sol";"#;
    prj.add_test("Alternative.t.sol", &format!("{pair} {other} contract Alternative {{}}"));
    cmd.args(["test", "--mt", "testDeploy", "--json"]).assert_json_stdout(str![[r#"
{
  "script/Alone.sol:Alone": "{...}",
  "script/First.sol:First.default": "{...}",
  "script/First.sol:First.prod": "{...}",
  "script/Second.sol:Second.default": "{...}",
  "script/Second.sol:Second.prod": "{...}",
  "script/Shared.sol:Shared": "{...}",
  "test/Selected.t.sol:Selected": "{...}"
}
"#]]);
    assert!(!prj.artifacts().join("Alternative.t.sol").exists());
}

#[forgetest]
fn filtered_tests_qualified_script_omits_unselected_importer(prj: _) {
    add_prod_deploy(&prj, FAILING_SCRIPT);
    // Huge passes ABI discovery but fails bytecode generation.
    let params = ["uint"; 17].join(", ");
    let huge = format!("contract Huge {{ function testHuge({params}) public pure {{}} }}");
    prj.add_test("Huge.t.sol", &format!("{IMPORT_DEPLOY} {huge}"));

    for args in [["--mc", r"^Deploy\.prod$"], ["--nmc", r"^Huge|\.default$"]] {
        prj.clear();
        check_deploy(&prj, &args);
        assert_script_job(&prj, SOLC_VERSION, "prod");
    }
    check_deploy(&prj, &["--rerun", "--mc", r"^Deploy\.prod$"]);
    check_deploy(&prj, &["--rerun", "--nmc", r"^Deploy$|\.default$"]);
    // A legacy record can only identify this job by its profile suffix.
    prj.clear();
    let legacy = |suite| legacy_script(&prj, suite, "testDeploy");
    legacy("Deploy.removed");
    let missing = "Cannot rerun script/Deploy.s.sol:Deploy.removed without a matching build";
    rerun_error(&prj, &["test"], missing);
    legacy("Deploy");
    let ambiguous = "Ambiguous script failure script/Deploy.s.sol:Deploy. Run the original test selection again to record the compiler version and profile.";
    rerun_error(&prj, &["test"], ambiguous);
    legacy("Deploy.prod");
    check_deploy(&prj, &["--rerun"]);
    assert_script_job(&prj, SOLC_VERSION, "prod");
}

#[forgetest]
fn filtered_tests_script_keeps_unrelated_compiler_version(prj: _, cmd: _) {
    prj.add_script("Deploy.s.sol", FAILING_SCRIPT);
    let test = "function testKeep() public pure {}";
    let flexible =
        format!("pragma solidity >={OTHER_SOLC_VERSION} <={SOLC_VERSION}; {IMPORT_DEPLOY}");
    let pinned = format!("pragma solidity ={OTHER_SOLC_VERSION};");
    let input = prj.add_test("A.t.sol", &format!("{flexible} contract A {{ {test} }}"));
    prj.add_test("B.t.sol", &format!("{pinned} contract B {{ {test} }}"));
    // Filtering out C allows A and B to share the older compiler.
    prj.add_test("C.t.sol", "contract C { function testOther() public pure {} }");
    let mut check = |args: &[&str]| {
        prj.clear();
        cmd.forge_fuse().args(["test", "--json"]).args(args).assert_json_stdout_with_status(
            false,
            str![[r#"
{
  "script/Deploy.s.sol:Deploy": "{...}",
  "test/A.t.sol:A": "{...}",
  "test/B.t.sol:B": "{...}"
}
"#]],
        );
        assert_script_job(&prj, OTHER_SOLC_VERSION, "default");
    };
    check(&["--mt", "testKeep|testDeploy"]);
    rerun_version(&prj, &[], OTHER_SOLC_VERSION);
    check(&["--mt", "testKeep|testDeploy", "--nmc", "^Never$"]);
    check(&["--mc", "^(A|B|Deploy)$"]);

    // The selected script can also lose its profile suffix as A changes compiler.
    prj.create_file("foundry.toml", SCRIPT_PROFILES);
    prj.add_test("Prod.t.sol", IMPORT_DEPLOY);
    check(&["--mc", r"^(A|B|Deploy\.default)$"]);

    rerun_version(&prj, &["--mc", r"^Deploy\.default$"], OTHER_SOLC_VERSION);
    std::fs::rename(&input, input.with_file_name("NewA.t.sol")).unwrap();
    prj.clear_cache();
    rerun_version(&prj, &["--mp", "script/*"], OTHER_SOLC_VERSION);

    // The old input still imports the script, but only its replacement can use the saved solc.
    prj.add_test("NewA.t.sol", IMPORT_DEPLOY);
    prj.add_test("Replacement.t.sol", &flexible);
    prj.add_test("B.t.sol", "contract B {}");
    prj.clear_cache();
    rerun_version(&prj, &[], OTHER_SOLC_VERSION);
}

#[forgetest]
fn filtered_tests_script_versions_across_profiles(prj: _, cmd: _) {
    prj.create_file("foundry.toml", SCRIPT_PROFILES);
    prj.add_script("Deploy.s.sol", FAILING_SCRIPT);
    let test = "function testKeep() public pure {}";
    let flexible = format!("pragma solidity >={OTHER_SOLC_VERSION} <={SOLC_VERSION};");
    let pinned = format!("pragma solidity ={OTHER_SOLC_VERSION};");
    // Resolve the pinned input first so discovery uses the newer compiler for A.
    prj.add_test("Anchor.t.sol", FAILING_TEST);
    prj.add_test("Default.t.sol", &format!("{flexible} {IMPORT_DEPLOY} contract A {{ {test} }}"));
    prj.add_test("ProdB.t.sol", &format!("{pinned} {IMPORT_DEPLOY} contract B {{ {test} }}"));

    // Filtering out the anchor lets both profiles use the older compiler.
    cmd.args(["test", "--json", "--mt", "testKeep|testDeploy", "--nmc", r"\.prod$"])
        .assert_json_stdout_with_status(
            false,
            str![[r#"
{
  "script/Deploy.s.sol:Deploy.default": {
    "test_results": {"testDeploy()": {"status":"Failure", "reason":"broken", "...":"{...}"}},
    "...":"{...}"
  },
  "test/Default.t.sol:A": "{...}",
  "test/ProdB.t.sol:B": "{...}"
}
"#]],
        );
}

#[forgetest]
fn filtered_tests_script_versions_all_selected(prj: _, cmd: _) {
    prj.add_script("Deploy.s.sol", FAILING_SCRIPT);
    // Discover two pinned versions before the importers, which share only 0.8.30 on their own.
    prj.add_test("High.t.sol", "contract High {}");
    prj.add_test("Low.t.sol", &format!("pragma solidity ={OTHER_SOLC_VERSION}; contract Low {{}}"));
    let test = "function testKeep() public pure {}";
    for (name, range) in [
        ("Newer", format!(">=0.8.30 <={SOLC_VERSION}")),
        ("Older", format!(">={OTHER_SOLC_VERSION} <=0.8.30")),
    ] {
        prj.add_test(
            &format!("{name}.t.sol"),
            &format!("pragma solidity {range}; {IMPORT_DEPLOY} contract {name} {{ {test} }}"),
        );
    }

    cmd.args(["test", "--json", "--mt", "testKeep|testDeploy", "--nmc", "^Never$"])
        .assert_json_stdout_with_status(
            false,
            str![[r#"
{
  "script/Deploy.s.sol:Deploy": "{...}",
  "test/Newer.t.sol:Newer": "{...}",
  "test/Older.t.sol:Older": "{...}"
}
"#]],
        );
    assert_script_job(&prj, "0.8.30", "default");

    // Neither discovery version identifies the single build that actually failed.
    rerun_version(&prj, &["--mc", "^Deploy$"], "0.8.30");

    // Renamed importers must recover both original jobs even though their ranges overlap.
    cmd.forge_fuse().arg("test").assert_failure();
    let tests = &prj.paths().tests;
    for name in ["Newer", "Older"] {
        std::fs::rename(tests.join(format!("{name}.t.sol")), tests.join(format!("{name}2.t.sol")))
            .unwrap();
    }
    rerun(&prj, &["--mp", "script/*"]).assert_json_stdout_with_status(
        false,
        json!({
            format!("script/Deploy.s.sol:Deploy.{SOLC_VERSION}"): "{...}",
            format!("script/Deploy.s.sol:Deploy.{OTHER_SOLC_VERSION}"): "{...}"
        })
        .to_string(),
    );
}

#[forgetest]
fn filtered_tests_script_versions_explicit_on_selected_importer(prj: _, cmd: _) {
    prj.add_script("Deploy.s.sol", FAILING_SCRIPT);
    let test = "function testKeep() public pure {}";
    let flexible = format!("pragma solidity >={OTHER_SOLC_VERSION} <={SOLC_VERSION};");
    let pinned = format!("pragma solidity ={OTHER_SOLC_VERSION};");
    prj.add_test("Anchor.t.sol", FAILING_TEST);
    prj.add_test("Flexible.t.sol", &format!("{flexible} {IMPORT_DEPLOY} contract A {{ {test} }}"));
    prj.add_test("Older.t.sol", &format!("{pinned} {IMPORT_DEPLOY}"));
    prj.add_test("Pinned.t.sol", &format!("{pinned} contract B {{ {test} }}"));

    // A would share B's compiler without the explicit selection of the newer Deploy.
    let pattern = format!(r"^(A|B|Deploy\.{})$", regex::escape(SOLC_VERSION));
    cmd.args(["test", "--json", "--mc", &pattern]).assert_json_stdout_with_status(
        false,
        str![[r#"
{
  "script/Deploy.s.sol:Deploy": "{...}",
  "test/Flexible.t.sol:A": "{...}",
  "test/Pinned.t.sol:B": "{...}"
}
"#]],
    );
    assert_script_job(&prj, SOLC_VERSION, "default");
    rerun_version(&prj, &["--mc", &pattern], SOLC_VERSION);
}

#[forgetest]
fn filtered_tests_match_only_the_displayed_script_name(prj: _, cmd: _) {
    prj.add_script("Deploy.s.sol", FAILING_SCRIPT);
    prj.add_test("Importer.t.sol", IMPORT_DEPLOY);

    check_deploy(&prj, &["--nmc", "default"]);
    check_deploy(&prj, &["--rerun", "--nmc", "default"]);
    cmd.args(["test", "--mc", r"^Deploy\.default$", "--json"]).assert_json_stdout("{}");
}

#[forgetest]
fn filtered_tests_select_one_script_version_within_a_profile(prj: _, cmd: _) {
    prj.add_script("Deploy.s.sol", FAILING_SCRIPT);
    prj.add_test(
        "Older.t.sol",
        &format!("pragma solidity ={OTHER_SOLC_VERSION}; {IMPORT_DEPLOY} {FAILING_TEST}"),
    );
    prj.add_test("Newer.t.sol", IMPORT_DEPLOY);

    // Selected imports the older build, but only the newer script should run.
    let pattern = format!(r"^(Selected|Deploy\.{})$", regex::escape(SOLC_VERSION));
    cmd.args(["test", "--json", "--mc", &pattern]).assert_json_stdout_with_status(
        false,
        json!({
            format!("script/Deploy.s.sol:Deploy.{SOLC_VERSION}"): "{...}",
            "test/Older.t.sol:Selected": "{...}"
        })
        .to_string(),
    );
}

#[forgetest]
fn filtered_tests_use_selected_script_profile_with_warm_cache(prj: _, cmd: _) {
    add_prod_deploy(&prj, FAILING_SCRIPT);
    prj.update_config(|c| c.dynamic_test_linking = false);
    prj.add_test("Default.t.sol", &format!("{IMPORT_DEPLOY} {FAILING_TEST}"));

    let both = r#"{"script/Deploy.s.sol:Deploy.default":"{...}","script/Deploy.s.sol:Deploy.prod":"{...}"}"#;
    cmd.args(["test", "--json", "--mt", "testDeploy"]).assert_json_stdout_with_status(false, both);

    // Both inputs are built, but only the prod script was selected.
    cmd.forge_fuse()
        .args(["test", "--json", "--mc", r"^(Deploy\.prod|Selected)$"])
        .assert_json_stdout_with_status(
            false,
            r#"{"script/Deploy.s.sol:Deploy.prod":"{...}","test/Default.t.sol:Selected":"{...}"}"#,
        );
}

#[forgetest]
fn filtered_tests_separately_cached_script_profiles(prj: _, cmd: _) {
    add_prod_deploy(&prj, FAILING_SCRIPT);
    prj.update_config(|c| c.dynamic_test_linking = false);
    prj.add_test("Default.t.sol", &format!("{IMPORT_DEPLOY} {FAILING_TEST}"));
    check_deploy(&prj, &["--mc", r"^Deploy\.default$"]);
    check_deploy(&prj, &["--mc", r"^Deploy\.prod$"]);

    let saved: Value =
        foundry_common::fs::read_json_file(&prj.root().join("cache/test-failures")).unwrap();
    let script = &saved["scripts"]["script/Deploy.s.sol:Deploy"];
    assert_eq!(script["profile"], "prod");
    assert_eq!(script["input"].as_str().map(Path::new), Some(Path::new("test/Prod.t.sol")));
    assert_eq!(script["selected_as"], "Deploy.prod");
    assert_eq!(script["version"], SOLC_VERSION);
    assert_eq!(saved["failures"][0]["test"], "testDeploy()");
    // The filtered run saved the failure as Deploy, without a profile suffix.
    prj.forge_command().args(["test", "--rerun"]).assert_code(1).stdout_eq(str![[r#"
...
Ran 1 test for script/Deploy.s.sol:Deploy[..]
[FAIL: broken] testDeploy() ([GAS])
...
"#]]);

    // Separately cached profiles share a display name, but both failures must survive.
    let both = r#"{"script/Deploy.s.sol:Deploy.default":"{...}","script/Deploy.s.sol:Deploy.prod":"{...}"}"#;
    cmd.args(["test", "--json", "--mt", "testDeploy"]).assert_json_stdout_with_status(false, both);
    cmd.arg("--rerun").assert_json_stdout_with_status(false, both);

    // Both inputs are built, but only the prod script was selected.
    cmd.forge_fuse()
        .args(["test", "--json", "--mc", r"^(Deploy\.prod|Selected)$"])
        .assert_json_stdout_with_status(
            false,
            r#"{"script/Deploy.s.sol:Deploy":"{...}","test/Default.t.sol:Selected":"{...}"}"#,
        );
    rerun_error(&prj, &["test", "--nmp", "test/Prod*"], NO_INPUT);
    // A renamed importer can still build prod.
    let test = &prj.paths().tests;
    let prod = test.join("ProdRenamed.t.sol");
    std::fs::rename(test.join("Prod.t.sol"), &prod).unwrap();
    for flag in ["--nmp", "--skip"] {
        rerun_error(&prj, &["test", flag, "test/ProdRenamed*"], NO_INPUT);
    }

    // A default importer cannot restore prod, whether or not another input imports the script.
    let saved = failures(&prj);
    let other = test.join("Other.t.sol");
    std::fs::rename(&prod, &other).unwrap();
    for imports in ["", IMPORT_DEPLOY] {
        prj.add_test("Default.t.sol", &format!("{imports} {FAILING_TEST}"));
        rerun(&prj, &["--nmp", "test/Other*"])
            .assert_json_stdout_with_status(false, r#"{"test/Default.t.sol:Selected":"{...}"}"#);
        prj.create_file(FAILURES, &saved);
    }
    std::fs::rename(other, prod).unwrap();

    // Only the failure record should be needed to select prod again.
    prj.clear();
    check_deploy(&prj, &["--rerun", "--mc", r"^Deploy\.prod$"]);
    assert_script_job(&prj, SOLC_VERSION, "prod");

    // Swapping the importers' profiles must not drop either failure.
    cmd.forge_fuse().args(["test", "--mt", "testDeploy"]).assert_failure();
    prj.create_file("foundry.toml", &SCRIPT_PROFILES.replace("test/Prod", "test/Default"));
    rerun(&prj, &["--mp", "script/*"]).assert_json_stdout_with_status(false, both);
}

#[forgetest]
fn filtered_tests_keep_inline_config_across_script_names(prj: _, cmd: _) {
    add_prod_deploy(
        &prj,
        r#"
contract Deploy {
    /// forge-config: default.fuzz.runs = 3
    function testInline(uint256) public pure {}
}
"#,
    );
    prj.update_config(|c| c.dynamic_test_linking = false);
    prj.add_test("Default.t.sol", IMPORT_DEPLOY);
    let suite = json!({
        "test_results": {"testInline(uint256)": {"kind": {"Fuzz": {"runs": 3, "...": "{...}"}}, "...": "{...}"}},
        "...": "{...}"
    });
    for pattern in [r"^Deploy\.default$", r"^Deploy\.prod$"] {
        cmd.forge_fuse()
            .args(["test", "--json", "--mc", pattern])
            .assert_json_stdout(json!({"script/Deploy.s.sol:Deploy": suite}).to_string());
    }
    cmd.forge_fuse().args(["test", "--json"]).assert_json_stdout(
        json!({
            "script/Deploy.s.sol:Deploy.default": suite,
            "script/Deploy.s.sol:Deploy.prod": suite
        })
        .to_string(),
    );
}

const FAILURES: &str = "cache/test-failures";
const NO_INPUT: &str = "Cannot rerun script/Deploy.s.sol without a matching compilation input";
const COVERAGE_ONLY: &str = "No matching failures can be rerun by forge test. Run `forge coverage --rerun` to retry standalone script failures.";
const PASSING_TEST: &str = "contract Selected { function testOther() public pure {} }";
const SELECTED: &str = r#"{"test/Selected.t.sol:Selected":"{...}"}"#;

pub(super) fn legacy_script(prj: &TestProject, suite: &str, test: &str) {
    let failure = json!({"contract": format!("script/Deploy.s.sol:{suite}"), "test": test});
    prj.create_file(FAILURES, &json!({"version": 1, "failures": [failure]}).to_string());
}

fn failures(prj: &TestProject) -> String {
    read_string(prj.root().join(FAILURES))
}

fn rerun(prj: &TestProject, args: &[&str]) -> TestCommand {
    let mut cmd = prj.forge_command();
    cmd.args(["test", "--rerun", "--json"]).args(args);
    cmd
}

#[track_caller]
fn rerun_version(prj: &TestProject, args: &[&str], version: &str) {
    prj.clear_artifacts();
    rerun(prj, args).assert_json_stdout_with_status(false, DEPLOY_FAILURE);
    assert_script_job(prj, version, "default");
}

#[track_caller]
fn rerun_error(prj: &TestProject, args: &[&str], message: &str) {
    let saved = failures(prj);
    let prefix = if args.starts_with(&["coverage"]) { "...\n" } else { "" };
    let error = prj.forge_command().args(args).arg("--rerun").assert_failure();
    error.stderr_eq(format!("{prefix}Error: {message}\n"));
    assert_eq!(failures(prj), saved);
}

#[forgetest]
fn rerun_failure_in_imported_script(prj: _, cmd: _) {
    let script = r#"contract Deploy {
    function testDeploy() public pure { revert("broken"); }
    function testDeploy(uint256) public pure {}
}"#;
    prj.add_script("Deploy.s.sol", script);
    prj.update_config(|c| c.skip.push("test/Helper.t.sol".parse().unwrap()));
    prj.add_test("Helper.t.sol", IMPORT_DEPLOY);
    let smoke =
        r#"import "./Helper.t.sol"; contract Smoke { function testDeploy() public pure {} }"#;
    prj.add_test("Smoke.t.sol", smoke);
    cmd.arg("test").assert_failure();
    for flag in ["--nmp", "--skip"] {
        rerun_error(&prj, &["test", flag, "test/*"], NO_INPUT);
        rerun_error(&prj, &["test", flag, "test/*", "--mt", r"^testDeploy\(\)$"], NO_INPUT);
        rerun_error(&prj, &["test", flag, "test/*", "--nmt", "^testDeploy$"], NO_INPUT);
    }

    rerun_error(&prj, &["test", "--skip", "test/*", "--nmp", "test/Missing*"], NO_INPUT);

    // Prefer the saved input through a skipped helper, then follow its replacement.
    prj.add_test("Broken.t.sol", "contract Broken { invalid }");
    prj.add_test("Other.t.sol", &format!("{IMPORT_DEPLOY} contract Other {{}}"));
    prj.clear_artifacts();
    check_deploy(&prj, &["--rerun", "--nmp", "test/Broken.t.sol"]);
    assert!(prj.artifacts().join("Smoke.t.sol/Smoke.json").is_file());
    assert!(!prj.artifacts().join("Other.t.sol").exists());
    prj.add_test("Smoke.t.sol", "pragma solidity =0.8.99; contract Smoke {}");
    check_deploy(&prj, &["--rerun", "--mp", "script/*", "--mt", r"^testDeploy\(\)$"]);
    assert!(prj.artifacts().join("Other.t.sol/Other.json").is_file());

    // A removed import is stale even when a different file is excluded.
    let saved = failures(&prj);
    for file in ["Smoke.t.sol", "Other.t.sol", "Helper.t.sol"] {
        prj.add_test(file, "");
    }
    for flag in ["--skip", "--nmp"] {
        let path = prj.create_file(FAILURES, &saved);
        rerun(&prj, &[flag, "test/Broken.t.sol"]).assert_json_stdout("{}");
        assert!(!path.exists());
    }
}

#[forgetest]
fn rerun_preserves_imported_script_versions_and_profiles(prj: _, cmd: _) {
    prj.create_file("foundry.toml", SCRIPT_PROFILES);
    prj.add_script("Deploy.s.sol", FAILING_SCRIPT);
    // Flexible needs its own solc even though Prod imports it with an older solc.
    prj.add_test("Anchor.t.sol", "contract Anchor {}");
    let flex = format!("pragma solidity >={OTHER_SOLC_VERSION} <={SOLC_VERSION}; {IMPORT_DEPLOY}");
    let old = format!("pragma solidity ={OTHER_SOLC_VERSION};");
    let flexible = prj.add_test("Flexible.t.sol", &flex);
    let prod = prj.add_test("Prod.t.sol", &format!(r#"{old} import "./Flexible.t.sol";"#));
    let other = prj
        .add_test("Other.t.sol", &format!(r#"{old} import "./Prod.t.sol"; contract Other {{}}"#));
    cmd.arg("test").assert_failure();
    prj.clear_artifacts();
    let current = format!("script/Deploy.s.sol:Deploy.{SOLC_VERSION}.default");
    let pinned = format!("script/Deploy.s.sol:Deploy.{OTHER_SOLC_VERSION}.prod");
    let both = json!({current: "{...}", pinned: "{...}"}).to_string();
    rerun(&prj, &[]).assert_json_stdout_with_status(false, &both);
    assert!(!prj.artifacts().join("Other.t.sol").exists());
    assert!(!prj.artifacts().join("Anchor.t.sol").exists());

    // Each replacement importer must inherit only its own profile's compiler.
    for file in [flexible, prod, other] {
        std::fs::remove_file(file).unwrap();
    }
    prj.add_test("Moved.t.sol", &flex);
    prj.add_test("ProdMoved.t.sol", &format!("{old} {IMPORT_DEPLOY}"));
    rerun(&prj, &["--mp", "script/*"]).assert_json_stdout_with_status(false, both);
    prj.clear();
    let pattern = format!(r"^Deploy\.{}\.prod$", regex::escape(OTHER_SOLC_VERSION));
    check_deploy(&prj, &["--mc", &pattern]);
    check_deploy(&prj, &["--rerun", "--mc", &pattern]);
}

#[forgetest]
fn rerun_coverage_after_removing_importer(prj: _, cmd: _) {
    prj.add_script("Deploy.s.sol", FAILING_SCRIPT);
    let pinned = format!("pragma solidity ={OTHER_SOLC_VERSION}; {IMPORT_DEPLOY}");
    let old = prj.add_test("Old.t.sol", &pinned);
    cmd.arg("coverage").assert_failure();
    std::fs::remove_file(old).unwrap();

    // Coverage can build the same job directly without the former input.
    cmd.args(["--rerun", "--mp", "script/*"]).assert_failure().stdout_eq(str![[r#"
...
Ran 1 test for script/Deploy.s.sol:Deploy
[FAIL: broken] testDeploy() ([GAS])
...
"#]]);
    let record: Value = foundry_common::fs::read_json_file(&prj.root().join(FAILURES)).unwrap();
    let job = &record["scripts"]["script/Deploy.s.sol:Deploy"];
    assert_eq!(job["version"], OTHER_SOLC_VERSION);
    assert_eq!(Path::new(job["input"].as_str().unwrap()), Path::new("script/Deploy.s.sol"));

    // An empty selection must not fall back to compiling every test.
    prj.add_test("Broken.t.sol", "contract Broken { invalid }");
    cmd.args(["--skip", "script/Deploy.s.sol"]).assert_success();
}

#[forgetest]
fn rerun_preserves_external_coverage_script(prj: _, cmd: _) {
    let scripts = tempfile::tempdir().unwrap();
    prj.update_config(|c| c.script = scripts.path().to_owned());
    std::fs::write(scripts.path().join("Deploy.s.sol"), FAILING_SCRIPT).unwrap();
    prj.add_test("Selected.t.sol", FAILING_TEST);
    cmd.arg("coverage").assert_failure();
    prj.add_test("Selected.t.sol", PASSING_TEST);
    rerun(&prj, &[]).assert_json_stdout(SELECTED);
    rerun_error(&prj, &["test"], COVERAGE_ONLY);
}

#[track_caller]
fn check_coverage_rerun(prj: &TestProject, args: &[&str], n: usize) {
    prj.forge_command().args(["coverage", "--rerun"]).args(args).assert_failure().stdout_eq(
        format!("...\nRan {n} test suites [ELAPSED]: 0 tests passed, {n} failed, 0 skipped ({n} total tests)\n...\n"),
    );
}

#[forgetest]
fn rerun_coverage_script_jobs(prj: _, cmd: _) {
    // Compare the same standalone job before and after adding the pinned prod importer.
    prj.create_file("foundry.toml", &format!("{SCRIPT_PROFILES}solc = '{SOLC_VERSION}'"));
    prj.add_script("Deploy.s.sol", FAILING_SCRIPT);
    cmd.arg("coverage").assert_failure();
    let standalone = failures(&prj);
    prj.add_test("Prod.t.sol", IMPORT_DEPLOY);
    rerun_error(&prj, &["test"], COVERAGE_ONLY);
    rerun_error(&prj, &["test", "--list"], COVERAGE_ONLY);

    // A test rerun only runs prod, leaving both builds available to coverage.
    cmd.assert_failure();
    check_coverage_rerun(&prj, &["--mp", "script/*"], 2);
    check_coverage_rerun(&prj, &[], 2);
    rerun_error(&prj, &["coverage", "--nmp", "test/Prod*"], NO_INPUT);
    check_deploy(&prj, &["--rerun"])
        .stderr_eq("Warning: Skipping script failures that require a standalone coverage build.\n");
    check_deploy(&prj, &["--rerun", "--nmt", "^testDeploy$"]);
    check_coverage_rerun(&prj, &[], 2);
    let both = failures(&prj);
    check_deploy(&prj, &["--rerun", "--mc", r"^Deploy\.prod$"]);

    // A passing prod rerun must leave only the standalone default job for coverage.
    let path = prj.create_file(FAILURES, &both);
    prj.add_script("Deploy.s.sol", &FAILING_SCRIPT.replace(r#"revert("broken");"#, ""));
    rerun(&prj, &[]).assert_json_stdout(
        r#"{"script/Deploy.s.sol:Deploy":{
        "test_results":{"testDeploy()":{"status":"Success","...":"{...}"}},"...":"{...}"
    }}"#,
    );
    assert_eq!(failures(&prj), standalone);
    cmd.arg("--rerun").assert_success().stdout_eq(str![[r#"
...
Ran 1 test for script/Deploy.s.sol:Deploy
[PASS] testDeploy() ([GAS])
...
Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)
...
"#]]);
    assert!(!path.exists());
}

#[forgetest]
fn rerun_preserves_coverage_jobs_imported_by_scripts(prj: _, cmd: _) {
    prj.create_file("foundry.toml", &SCRIPT_PROFILES.replace("test/Prod", "script/Prod"));
    prj.add_script("Deploy.s.sol", FAILING_SCRIPT);
    prj.add_script("Prod.s.sol", r#"import "./Deploy.s.sol";"#);
    prj.add_test("Selected.t.sol", FAILING_TEST);
    cmd.arg("coverage").assert_failure();
    rerun_error(&prj, &["coverage", "--skip", "script/Prod.s.sol"], NO_INPUT);
    rerun(&prj, &[]).assert_json_stdout_with_status(false, SELECTED);
    check_coverage_rerun(&prj, &[], 3);
    // Even a passing test rerun must leave both standalone failures for coverage.
    prj.add_test("Selected.t.sol", PASSING_TEST);
    rerun(&prj, &[]).assert_json_stdout(SELECTED);
    check_coverage_rerun(&prj, &[], 2);
}

#[forgetest]
fn rerun_filters_script_invariant_before_importer_check(prj: _, cmd: _) {
    let script = r#"contract Target { function step() public {} }
contract Deploy {
    Target target = new Target();
    function invariant_break() public pure { revert(); }
}"#;
    add_prod_deploy(&prj, script);
    prj.add_test("Selected.t.sol", FAILING_TEST);
    cmd.arg("test").assert_failure();
    rerun_error(&prj, &["test", "--nmp", "test/Prod*"], NO_INPUT);
    rerun(&prj, &["--mt", "^testOther", "--nmp", "test/Prod*"])
        .assert_json_stdout_with_status(false, SELECTED);
}

#[forgetest]
fn rerun_legacy_profile_with_excluded_input(prj: _) {
    prj.create_file("foundry.toml", SCRIPT_PROFILES);
    prj.add_script("Deploy.s.sol", FAILING_SCRIPT);
    prj.add_test("Prod.t.sol", &format!("pragma solidity ^0.8.0; {IMPORT_DEPLOY}"));
    prj.add_test("Selected.t.sol", &format!("{IMPORT_DEPLOY} {PASSING_TEST}"));
    let legacy = |suite: &str| {
        let record = json!({"version": 1, "failures": [
            {"contract": format!("script/Deploy.s.sol:{suite}"), "test": "testDeploy"},
            {"contract": "test/Selected.t.sol:Selected", "test": "testOther"}
        ]});
        prj.create_file(FAILURES, &record.to_string());
    };

    // A version suffix is a hint for flexible inputs, including excluded ones.
    legacy(&format!("Deploy.{OTHER_SOLC_VERSION}.prod"));
    rerun_error(&prj, &["test", "--nmp", "test/Prod*"], NO_INPUT);
    check_deploy(&prj, &["--rerun", "--mp", "script/*"]);
    assert_script_job(&prj, OTHER_SOLC_VERSION, "prod");

    // Resolve bare names against the available ABI before diagnosing missing jobs.
    legacy("Deploy.prod");
    rerun_error(&prj, &["test", "--nmp", "test/Prod*"], NO_INPUT);
    rerun_error(&prj, &["coverage", "--nmp", "test/Prod*"], NO_INPUT);
    rerun(&prj, &["--skip", "test/Prod*", "--nmt", r"^testDeploy\(\)$"])
        .assert_json_stdout_with_status(true, SELECTED)
        .stderr_eq("");
}

#[forgetest]
fn rerun_filters_before_checking_script_jobs(prj: _, cmd: _) {
    add_prod_deploy(&prj, FAILING_SCRIPT);
    prj.add_test("Selected.t.sol", FAILING_TEST);
    cmd.arg("test").assert_failure();
    let original = failures(&prj);
    rerun(&prj, &["--list"]).assert_json_stdout(str![[r#"
{
  "script/Deploy.s.sol": {"Deploy": ["testDeploy"]},
  "test/Selected.t.sol": {"Selected": ["testOther"]}
}
"#]]);
    rerun(&prj, &["--mp", "script/*", "--list"])
        .assert_json_stdout(r#"{"script/Deploy.s.sol":{"Deploy":["testDeploy"]}}"#);
    rerun(&prj, &["--mt", "^testMissing", "--list"])
        .assert_json_stdout(r#"{"test/Selected.t.sol":{"Selected":["testOther"]}}"#);
    assert_eq!(failures(&prj), original);

    // Older records stored bare names even for scripts.
    prj.update_config(|c| c.compilation_restrictions.clear());
    let original = original.replace("testDeploy()", "testDeploy");
    let stale = format!(
        "Cannot rerun script/Deploy.s.sol:Deploy with compiler {SOLC_VERSION} and profile prod"
    );
    let check = |args: &[&str]| {
        prj.create_file(FAILURES, &original);
        rerun(&prj, args).assert_json_stdout_with_status(false, SELECTED)
    };
    check(&[]).stderr_eq(format!("Warning: Skipping stale failure. {stale}\n"));
    check(&["--mc", "^Selected$"]).stderr_eq("");
    check(&["--mc", "^Selected$", "--mt", "testDeploy"]).stderr_eq("");
    check(&["--nmt", "testDeploy"]).stderr_eq("");
    check(&["--mt", "testOther"]).stderr_eq("");
    check(&["--mt", "^testMissing"]).stderr_eq("");
    check(&["--nmt", r"^testDeploy\(\)$"]).stderr_eq("");

    // Neither a unit test during a fuzz-only run nor a removed test can clear a stale job.
    prj.create_file(FAILURES, &original);
    rerun_error(&prj, &["fuzz", "run", "--mt", "^testDeploy"], &stale);
    prj.add_test("Selected.t.sol", "contract Selected {}");
    rerun_error(&prj, &["test"], &stale);

    // An invalid invariant is still selected. The runner must report its signature error.
    prj.add_test("Selected.t.sol", "contract Selected { function invariantBad(uint) external {} }");
    prj.create_file(FAILURES, &original.replace("testOther", "invariantBad"));
    prj.forge_command().args(["fuzz", "run", "--rerun"]).assert_failure().stdout_eq(str![[r#"
...
[FAIL: invariant `invariantBad(uint256)` must take no parameters] invariantBad(uint256) ([GAS])
...
"#]]);
}

#[forgetest_init]
fn rerun_with_only_setup_failure_runs_failed_suite(prj: _, cmd: _) {
    prj.update_config(|config| config.test_pattern = Some(Regex::new(r"^test\w*").unwrap().into()));
    let source = r#"
import "forge-std/Test.sol";

contract OnlySetupFails is Test {
    bool constant SETUP_OK = false;

    function setUp() public {
        assertTrue(SETUP_OK);
    }

    function testA() public {
        assertTrue(true);
    }

    function invariant_excludedByConfig() public {}
}

contract HealthyContract is Test {
    function testC() public {
        assertTrue(true);
    }
}
"#;
    prj.add_test("RerunSetupFail.t.sol", source);

    cmd.args(["test", "-j1"]).assert_failure();

    // The failed `setUp()` is recorded, so `--rerun` runs only its suite again.
    cmd.forge_fuse().args(["test", "--rerun", "-j1"]).assert_failure().stdout_eq(str![[r#"
No files changed, compilation skipped

Ran 1 test for test/RerunSetupFail.t.sol:OnlySetupFails
[FAIL: assertion failed] setUp() ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)
...
"#]]);

    // Once `setUp()` passes, only the tests the configured pattern selected run again.
    prj.add_test("RerunSetupFail.t.sol", &source.replace("SETUP_OK = false", "SETUP_OK = true"));
    cmd.forge_fuse().args(["test", "--rerun", "-j1"]).assert_success().stdout_eq(str![[r#"
...
Ran 1 test for test/RerunSetupFail.t.sol:OnlySetupFails
[PASS] testA() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
    assert!(!prj.root().join("cache/test-failures").exists());
}

// A failed `setUp()` is rerun along with the failed tests of other suites.
#[forgetest_init]
fn rerun_includes_setup_failure_next_to_test_failures(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.test_pattern = Some(Regex::new(r"^testC\w*").unwrap().into())
    });
    let source = r#"
import "forge-std/Test.sol";

contract SetupFails is Test {
    bool constant SETUP_OK = false;

    function setUp() public {
        assertTrue(SETUP_OK);
    }

    function testA() public {}

    function testZ() public {}

    function invariant_excludedByFilter() public {}
}

contract TestFails is Test {
    function testB() public {
        assertTrue(false);
    }

    function testC() public {}
}
"#;
    prj.add_test("RerunMixed.t.sol", source);

    // Ordinary reruns still override an explicit test pattern.
    cmd.args(["test", "--match-test", "^test[AB]", "-j1"]).assert_failure();
    cmd.forge_fuse().args(["test", "--rerun", "--mt", "testB", "-j1"]);
    cmd.assert_failure().stdout_eq(str![[r#"
No files changed, compilation skipped

Ran 1 test for test/RerunMixed.t.sol:SetupFails
[FAIL: assertion failed] setUp() ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/RerunMixed.t.sol:TestFails
[FAIL: assertion failed] testB() ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 2 test suites [ELAPSED]: 0 tests passed, 2 failed, 0 skipped (2 total tests)
...
"#]]);

    // Once `setUp()` passes, only the tests the original run selected run again.
    prj.add_test("RerunMixed.t.sol", &source.replace("SETUP_OK = false", "SETUP_OK = true"));
    cmd.forge_fuse().args(["test", "--rerun", "-j1"]).assert_failure().stdout_eq(str![[r#"
...
Ran 1 test for test/RerunMixed.t.sol:SetupFails
[PASS] testA() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/RerunMixed.t.sol:TestFails
[FAIL: assertion failed] testB() ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 2 test suites [ELAPSED]: 1 tests passed, 1 failed, 0 skipped (2 total tests)
...
"#]]);
}

#[forgetest_init]
fn rerun_includes_all_suite_failures(prj: _, cmd: _) {
    prj.add_test(
        "RerunSuites.t.sol",
        r#"
contract ConstructorFails {
    constructor() {
        revert("constructor failed");
    }

    function testA() public {}
}

contract InvalidHook {
    function afterInvariant() public {}
    function afterinvariant() public {}
    function testB() public {}
}

contract SetupFails {
    function setUp() public {
        revert("setup failed");
    }

    function testC() public {}
}

contract Healthy {
    function testD() public {}
}

contract TestFails {
    function testE() public {
        revert("test failed");
    }

    function testF() public {}
}
"#,
    );

    cmd.args(["test", "-j1"]).assert_failure();
    cmd.forge_fuse().args(["test", "--rerun", "-j1"]).assert_failure().stdout_eq(str![[r#"
No files changed, compilation skipped

Ran 1 test for test/RerunSuites.t.sol:ConstructorFails
[FAIL: constructor failed] constructor() ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/RerunSuites.t.sol:InvalidHook
[FAIL: multiple afterInvariant functions] afterInvariant() ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/RerunSuites.t.sol:SetupFails
[FAIL: setup failed] setUp() ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/RerunSuites.t.sol:TestFails
[FAIL: test failed] testE() ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 4 test suites [ELAPSED]: 0 tests passed, 4 failed, 0 skipped (4 total tests)
...
"#]]);
}

// A suite skipped in `setUp()` is not recorded, so `--rerun` runs only the failed suite.
#[forgetest_init]
fn rerun_excludes_skipped_setup(prj: _, cmd: _) {
    prj.add_test(
        "RerunSkipped.t.sol",
        r#"
import "forge-std/Test.sol";

contract SetupSkips is Test {
    function setUp() public {
        vm.skip(true);
    }

    function testA() public {}
}

contract TestFails is Test {
    function testB() public {
        assertTrue(false);
    }
}
"#,
    );

    cmd.args(["test", "-j1"]).assert_failure();
    assert_eq!(
        std::fs::read_to_string(prj.root().join("cache/test-failures")).unwrap(),
        r#"{"version":1,"failures":[{"contract":"test/RerunSkipped.t.sol:TestFails","test":"testB"}]}"#
    );
    cmd.forge_fuse().args(["test", "--rerun", "-j1"]).assert_failure().stdout_eq(str![[r#"
No files changed, compilation skipped

Ran 1 test for test/RerunSkipped.t.sol:TestFails
[FAIL: assertion failed] testB() ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)
...
"#]]);
}

// `forge fuzz` cannot run unit tests, so a failed `setUp()` records only its fuzz tests.
#[forgetest_init]
fn rerun_fuzz_only_records_runnable_blocked_tests(prj: _, cmd: _) {
    prj.add_test(
        "RerunFuzzOnly.t.sol",
        r#"
contract SetupFails {
    function setUp() public {
        revert("setup failed");
    }

    function testUnit() public {}

    function testFuzz(uint256) public {}
}
"#,
    );

    cmd.args(["fuzz", "run", "-j1"]).assert_failure();
    assert_eq!(
        std::fs::read_to_string(prj.root().join("cache/test-failures")).unwrap(),
        r#"{"version":1,"failures":[{"contract":"test/RerunFuzzOnly.t.sol:SetupFails","test":"testFuzz"}]}"#
    );
}

#[forgetest_init]
fn rerun_cache_tracks_completed_invocation(prj: _, cmd: _) {
    let failures_file = prj.root().join("cache/test-failures");
    let recorded_failure = r#"{"version":1,"failures":[{"contract":"test/RerunLifecycle.t.sol:RerunLifecycleTest","test":"testBroken"}]}"#;
    let passing_test = r#"
contract RerunLifecycleTest {
    function testBroken() public {}
    function testOther() public {}
}
"#;

    // A compilation error does not complete a test invocation and must preserve the last record.
    std::fs::create_dir_all(failures_file.parent().unwrap()).unwrap();
    std::fs::write(&failures_file, recorded_failure).unwrap();
    prj.add_test("RerunLifecycle.t.sol", "contract Broken {");
    cmd.args(["test", "-j1"]).assert_failure();
    assert_eq!(std::fs::read_to_string(&failures_file).unwrap(), recorded_failure);

    // Passing runs clear the record in both human-readable and serialized output modes.
    for output_args in
        [vec![], vec!["--rerun"], vec!["--rerun", "--json"], vec!["--rerun", "--junit"]]
    {
        prj.add_test("RerunLifecycle.t.sol", passing_test);
        std::fs::write(&failures_file, recorded_failure).unwrap();
        cmd.forge_fuse().args(["test", "-j1"]).args(output_args).assert_success();
        assert!(!failures_file.exists());
    }

    // With no recorded failures, rerun falls back to the full test suite.
    cmd.forge_fuse().args(["test", "--rerun", "-j1"]).assert_success().stdout_eq(str![[r#"
...
Ran 2 tests for test/RerunLifecycle.t.sol:RerunLifecycleTest
[PASS] testBroken() ([GAS])
[PASS] testOther() ([GAS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 2 tests passed, 0 failed, 0 skipped (2 total tests)

"#]]);

    // A stale recorded identity that no longer matches a renamed test clears the cache.
    std::fs::write(&failures_file, recorded_failure).unwrap();
    prj.add_test(
        "RerunLifecycle.t.sol",
        r#"
contract RerunLifecycleTest {
    function testRenamed() public {}
}
"#,
    );
    cmd.forge_fuse().args(["test", "--rerun", "-j1"]).assert_success();
    assert!(!failures_file.exists());
}

#[forgetest_init]
fn rerun_cache_merges_network_pass_failures(prj: _, cmd: _) {
    prj.add_test(
        "RerunNetworks.t.sol",
        r#"
contract RerunNetworksTest {
    function testDefaultFailure() public pure {
        require(false, "default failure");
    }

    /// forge-config: default.networks.network = "tempo"
    function testTempoSuccess() public pure {}
}
"#,
    );

    cmd.args(["test", "-j1"]).assert_failure();
    let failures_file = prj.root().join("cache/test-failures");
    let failures: Value =
        serde_json::from_str(&std::fs::read_to_string(&failures_file).unwrap()).unwrap();
    assert_eq!(failures["failures"].as_array().unwrap().len(), 1);
    assert_eq!(failures["failures"][0]["test"], "testDefaultFailure");

    prj.add_test(
        "RerunNetworks.t.sol",
        r#"
contract RerunNetworksTest {
    function testDefaultFailure() public pure {
        require(false, "default failure");
    }

    /// forge-config: default.networks.network = "tempo"
    function testTempoFailure() public pure {
        require(false, "tempo failure");
    }
}
"#,
    );
    cmd.forge_fuse().args(["test", "-j1"]).assert_failure();
    let failures: Value =
        serde_json::from_str(&std::fs::read_to_string(&failures_file).unwrap()).unwrap();
    let failed_tests = failures["failures"]
        .as_array()
        .unwrap()
        .iter()
        .map(|failure| failure["test"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(failed_tests.len(), 2);
    assert!(failed_tests.contains(&"testDefaultFailure"));
    assert!(failed_tests.contains(&"testTempoFailure"));
}

#[cfg(feature = "monad")]
#[forgetest_init]
fn dynamic_inspector_records_resumed_caller(prj: _, cmd: _) {
    prj.add_test(
        "Record.t.sol",
        &include_str!("../../../../../testdata/default/cheats/Record.t.sol")
            .replace("utils/Test.sol", "forge-std/Test.sol"),
    );

    // Default verbosity, without coverage or gas instrumentation: their stepping would hide a
    // resumed frame that does not step the recorded opcodes.
    for network in ["ethereum", "monad"] {
        cmd.forge_fuse().args(["test", "--network", network]).assert_success().stdout_eq(str![[
            r#"
...
Ran 4 tests for test/Record.t.sol:RecordTest
[PASS] testRecordAccess() ([GAS])
[PASS] testRecordResumedCaller() ([GAS])
[PASS] testRecordResumedCreator() ([GAS])
[PASS] testStopRecordAccess() ([GAS])
Suite result: ok. 4 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 4 tests passed, 0 failed, 0 skipped (4 total tests)

"#
        ]]);
    }
}
