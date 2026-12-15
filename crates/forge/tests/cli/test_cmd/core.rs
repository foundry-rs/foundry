//! Core test functionality tests

use foundry_compilers::{
    artifacts::output_selection::ContractOutputSelection, cache::CompilerCache,
    multi::MultiCompilerSettings,
};
use foundry_test_utils::{
    TestProject, str,
    util::{OTHER_SOLC_VERSION, OutputExt, SOLC_VERSION},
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

const IMPORT_DEPLOY: &str = r#"import "../script/Deploy.s.sol";"#;

const SCRIPT_PROFILES: &str = r#"[profile.default]
additional_compiler_profiles = [{ name = "prod", via_ir = true }]
compilation_restrictions = [{ paths = "test/Prod*.sol", via_ir = true }]
"#;

const FAILING_SCRIPT: &str = r#"pragma solidity ^0.8.0;
contract Deploy { function testDeploy() public pure { revert("broken"); } }"#;

fn assert_compiler_job(prj: &TestProject, source: &str, version: &str, profile: &str) {
    let cache = CompilerCache::<MultiCompilerSettings>::read(prj.cache()).unwrap();
    let entry = &cache.files[Path::new(source)];
    assert_eq!(entry.artifacts_versions().count(), 1);
    assert!(entry.contains(&version.parse().unwrap(), profile));
}

fn rerun_deploy(prj: &TestProject, suffixes: &[&str], args: &[&str]) {
    let mut suites = json!({});
    for suffix in suffixes {
        suites[format!("script/Deploy.s.sol:Deploy{suffix}")] = json!({
            "test_results": {"testDeploy()": {"status":"Failure", "reason":"broken", "...":"{...}"}},
            "...":"{...}"
        });
    }
    prj.forge_command()
        .args(["test", "--rerun", "--json"])
        .args(args)
        .assert_json_stdout_with_status(false, suites.to_string());
}

#[forgetest]
fn rerun_failure_in_imported_script(prj: _, cmd: _) {
    // Prevent an empty selection from falling back to a full build.
    prj.add_source("App.sol", "contract App {}");
    prj.add_script("Deploy.s.sol", FAILING_SCRIPT);
    prj.update_config(|config| config.skip.push("test/Helper.t.sol".parse().unwrap()));
    prj.add_test("Helper.t.sol", IMPORT_DEPLOY);
    let smoke = "contract Smoke { function testDeploy() public pure {} }";
    prj.add_test("Smoke.t.sol", &format!(r#"import "./Helper.t.sol"; {smoke}"#));
    cmd.arg("test").assert_failure();

    // Excluding the only input must not silently clear a still-selected failure.
    for flag in ["--nmp", "--skip"] {
        cmd.forge_fuse().args(["test", "--rerun", flag, "test/*"]).assert_failure().stderr_eq(
            "Error: Cannot rerun script/Deploy.s.sol without a matching compilation input\n",
        );
    }

    // Keep Smoke through the skipped helper even though a nearer importer now exists.
    prj.add_test("Broken.t.sol", "contract Broken { invalid }");
    prj.add_test("Other.t.sol", &format!("{IMPORT_DEPLOY} contract Other {{}}"));
    prj.clear_artifacts();
    rerun_deploy(&prj, &[""], &["--nmp", "test/Broken.t.sol"]);
    assert!(prj.artifacts().join("Smoke.t.sol/Smoke.json").is_file());
    assert!(!prj.artifacts().join("Other.t.sol").exists());
}

#[forgetest]
fn rerun_stale_script_with_unrelated_exclusions(prj: _, cmd: _) {
    prj.add_script("Deploy.s.sol", FAILING_SCRIPT);
    prj.add_test("Smoke.t.sol", IMPORT_DEPLOY);
    cmd.arg("test").assert_failure();
    let failures = prj.root().join("cache/test-failures");
    let original = std::fs::read(&failures).unwrap();
    prj.add_test("Smoke.t.sol", "contract Smoke { function testSmoke() public pure {} }");
    prj.add_test("Unrelated.t.sol", "contract Broken { invalid }");
    for flag in ["--skip", "--nmp"] {
        std::fs::write(&failures, &original).unwrap();
        cmd.forge_fuse()
            .args(["test", "--rerun", flag, "test/Unrelated.t.sol", "--json"])
            .assert_json_stdout("{}");
        assert!(!failures.exists());
    }
}

fn add_huge_importer(prj: &TestProject) {
    // Huge passes ABI discovery but fails bytecode generation.
    let params = ["uint"; 17].join(", ");
    let huge = format!("contract Huge {{ function testHuge({params}) public pure {{}} }}");
    prj.add_test("Huge.t.sol", &format!("{IMPORT_DEPLOY} {huge}"));
}

#[forgetest]
fn filtered_tests_select_one_importer_per_script(prj: _, cmd: _) {
    prj.add_script("Deploy.s.sol", "contract Deploy { function testDeploy() public pure {} }");
    prj.add_test("A.t.sol", &format!("{IMPORT_DEPLOY} contract A {{}}"));
    add_huge_importer(&prj);
    // Selected already covers Shared indirectly. Invalid cannot run at all.
    prj.add_script("Shared.sol", "contract Shared { function testDeploy() public pure {} }");
    prj.add_test("Base.sol", r#"import "../script/Shared.sol"; abstract contract Base {}"#);
    let selected = "contract Selected is Base { function testDeploy() public pure {} }";
    prj.add_test("Selected.t.sol", &format!(r#"import "./Base.sol"; {selected}"#));
    prj.add_script(
        "Invalid.sol",
        "contract Invalid { constructor(uint) {} function testDeploy() public pure {} }",
    );
    prj.add_test(
        "Other.t.sol",
        r#"import "../script/Invalid.sol"; import "../script/Shared.sol"; contract Other {}"#,
    );
    cmd.args(["test", "--match-test", "testDeploy", "--json"]).assert_json_stdout(str![[r#"
{
  "script/Deploy.s.sol:Deploy": "{...}",
  "script/Shared.sol:Shared": "{...}",
  "test/Selected.t.sol:Selected": "{...}"
}
"#]]);
    assert!(prj.artifacts().join("A.t.sol/A.json").is_file());
    for file in ["Huge.t.sol", "Other.t.sol", "Invalid.sol"] {
        assert!(!prj.artifacts().join(file).exists(), "{file}");
    }
}

#[forgetest]
fn filtered_tests_share_script_importers_within_each_profile(prj: _, cmd: _) {
    prj.create_file("foundry.toml", SCRIPT_PROFILES);
    prj.add_source("App.sol", "contract App {}");
    prj.add_script("Alone.sol", "contract Alone { function testDeploy() public pure {} }");
    prj.add_script("First.s.sol", "contract First { function testDeploy() public pure {} }");
    prj.add_script("Second.s.sol", "contract Second { function testDeploy() public pure {} }");
    let first = r#"import "../script/First.s.sol";"#;
    let second = r#"import "../script/Second.s.sol";"#;
    let shared = format!(r#"{second} import "../script/Alone.sol";"#);
    prj.add_test("ProdFirst.t.sol", first);
    prj.add_test("ProdSecond.t.sol", second);
    prj.add_test("Both.t.sol", &format!("{first}\n{shared}"));
    // Both covers Alone and Second.default even though Alternative sorts first.
    prj.add_test("Alternative.t.sol", &format!("{shared} contract Alternative {{}}"));
    cmd.args(["test", "--match-test", "testDeploy", "--json"]).assert_json_stdout(str![[r#"
{
  "script/Alone.sol:Alone": "{...}",
  "script/First.s.sol:First.default": "{...}",
  "script/First.s.sol:First.prod": "{...}",
  "script/Second.s.sol:Second.default": "{...}",
  "script/Second.s.sol:Second.prod": "{...}"
}
"#]]);
    assert!(!prj.artifacts().join("Alternative.t.sol").exists());

    for (flag, pattern) in [
        ("--match-contract", r"^First\.prod$"),
        ("--no-match-contract", r"^Second|^Alone|\.default$"),
    ] {
        prj.clear();
        cmd.forge_fuse()
            .args(["test", "--match-test", "testDeploy", flag, pattern, "--json"])
            .assert_json_stdout(r#"{"script/First.s.sol:First": "{...}"}"#);
        assert_compiler_job(&prj, "script/First.s.sol", SOLC_VERSION, "prod");
    }
}

#[forgetest]
fn filtered_tests_qualified_script_omits_unselected_importer(prj: _, cmd: _) {
    prj.create_file("foundry.toml", SCRIPT_PROFILES);
    prj.add_source("App.sol", "contract App {}");
    prj.add_script("Deploy.s.sol", FAILING_SCRIPT);
    prj.add_test("ProdA.t.sol", IMPORT_DEPLOY);
    add_huge_importer(&prj);

    cmd.args(["test", "--mc", r"^Deploy\.prod$", "--json"])
        .assert_json_stdout_with_status(false, r#"{"script/Deploy.s.sol:Deploy":"{...}"}"#);
    assert_compiler_job(&prj, "script/Deploy.s.sol", SOLC_VERSION, "prod");

    // The new failure file now contains the shortened name.
    rerun_deploy(&prj, &[""], &["--mc", r"^Deploy\.prod$"]);

    // Legacy records only have the qualified name.
    prj.clear();
    prj.create_file(
        "cache/test-failures",
        r#"{"version":1,"failures":[{"contract":"script/Deploy.s.sol:Deploy.prod","test":"testDeploy"}]}"#,
    );
    rerun_deploy(&prj, &[""], &[]);
    assert_compiler_job(&prj, "script/Deploy.s.sol", SOLC_VERSION, "prod");
}

#[forgetest]
fn filtered_tests_script_keeps_unrelated_compiler_version(prj: _, cmd: _) {
    prj.create_file("foundry.toml", "[profile.default]\n");
    prj.add_script("Deploy.s.sol", FAILING_SCRIPT);
    let test = "function testKeep() public pure {}";
    let flexible = format!("pragma solidity >={OTHER_SOLC_VERSION} <={SOLC_VERSION};");
    let pinned = format!("pragma solidity ={OTHER_SOLC_VERSION};");
    prj.add_test("A.t.sol", &format!("{flexible} {IMPORT_DEPLOY} contract A {{ {test} }}"));
    prj.add_test("B.t.sol", &format!("{pinned} contract B {{ {test} }}"));
    // Filtering out C allows A and B to share the older compiler.
    prj.add_test("C.t.sol", "contract C { function testOther() public pure {} }");
    cmd.args(["test", "--mt", "testKeep|testDeploy", "--json"]).assert_json_stdout_with_status(
        false,
        str![[r#"
{
  "script/Deploy.s.sol:Deploy": "{...}",
  "test/A.t.sol:A": "{...}",
  "test/B.t.sol:B": "{...}"
}
"#]],
    );
    assert_compiler_job(&prj, "test/A.t.sol", OTHER_SOLC_VERSION, "default");

    // ABI discovery sees C again, but the rerun still needs the saved older build.
    prj.clear_artifacts();
    rerun_deploy(&prj, &[""], &[]);
    assert_compiler_job(&prj, "script/Deploy.s.sol", OTHER_SOLC_VERSION, "default");
}

#[forgetest]
fn rerun_preserves_imported_script_versions_and_profiles(prj: _, cmd: _) {
    prj.create_file("foundry.toml", SCRIPT_PROFILES);
    prj.add_script("Deploy.s.sol", FAILING_SCRIPT);
    // Anchor pins the newer compiler. After filtering it out, Flexible can also build
    // with the older compiler as a dependency of Prod, but must keep its own version.
    prj.add_test("Anchor.t.sol", "contract Anchor {}");
    prj.add_test(
        "Flexible.t.sol",
        &format!("pragma solidity >={OTHER_SOLC_VERSION} <={SOLC_VERSION}; {IMPORT_DEPLOY}"),
    );
    let old = format!("pragma solidity ={OTHER_SOLC_VERSION};");
    prj.add_test("Prod.t.sol", &format!(r#"{old} import "./Flexible.t.sol";"#));
    prj.add_test("Other.t.sol", &format!(r#"{old} import "./Prod.t.sol"; contract Other {{}}"#));
    cmd.arg("test").assert_failure();
    prj.clear_artifacts();
    let current = format!(".{SOLC_VERSION}.default");
    let pinned = format!(".{OTHER_SOLC_VERSION}.prod");
    rerun_deploy(&prj, &[&current, &pinned], &[]);
    rerun_deploy(&prj, &[&current, &pinned], &["--mp", "script/Deploy.s.sol"]);
    assert!(!prj.artifacts().join("Anchor.t.sol").exists());
    assert!(!prj.artifacts().join("Other.t.sol").exists());

    // Legacy records lack compiler metadata. Add a closer importer using the same solc.
    prj.clear();
    prj.add_test("ProdSame.t.sol", IMPORT_DEPLOY);
    let record = |suffix: &str| {
        let contract = format!("script/Deploy.s.sol:Deploy{suffix}");
        json!({"version":1, "failures":[{"contract":contract, "test":"testDeploy"}]}).to_string()
    };
    let ambiguous = record("");
    let failures = prj.create_file("cache/test-failures", &ambiguous);
    cmd.forge_fuse().args(["test", "--rerun"]).assert_failure().stderr_eq(str![[r#"
Error: Ambiguous script failure script/Deploy.s.sol:Deploy. Run the original test selection again to record the compiler version and profile.

"#]]);
    assert_eq!(std::fs::read_to_string(failures).unwrap(), ambiguous);

    // The selected version and profile must survive even when both suffixes disappear.
    prj.create_file("cache/test-failures", &record(&current));
    rerun_deploy(&prj, &[""], &[]);
    assert_compiler_job(&prj, "script/Deploy.s.sol", SOLC_VERSION, "default");

    // Excluding every input must not fall back to compiling a broken test.
    prj.create_file("cache/test-failures", &ambiguous);
    prj.add_test("Broken.t.sol", "contract Broken { invalid }");
    cmd.forge_fuse().args(["test", "--rerun", "--nmp", "test/*"]).assert_failure().stderr_eq(
        "Error: Cannot rerun scripts because --no-match-path excluded all compilation inputs\n",
    );
}

fn run_filtered_script(prj: &TestProject, version: &str) {
    prj.add_script("Deploy.s.sol", FAILING_SCRIPT);
    prj.add_test("Default.t.sol", &format!("{IMPORT_DEPLOY} contract Default {{}}"));
    let prod = "contract Prod { function testDeploy() public pure {} }";
    prj.add_test("Prod.t.sol", &format!("pragma solidity ={version}; {IMPORT_DEPLOY} {prod}"));
    // Start with only the imported Prod job, whose suite has no suffix.
    prj.forge_command().args(["test", "--nmp", "test/Default.t.sol"]).assert_failure();
    assert!(!prj.artifacts().join("Default.t.sol").exists());
}

#[forgetest]
fn rerun_filtered_script_profile(prj: _, cmd: _) {
    prj.create_file("foundry.toml", SCRIPT_PROFILES);
    run_filtered_script(&prj, SOLC_VERSION);
    rerun_deploy(&prj, &[""], &["--mp", "script/Deploy.s.sol"]);
    assert!(!prj.artifacts().join("Default.t.sol").exists());

    // Leave the cached artifact but remove the only input assigned to prod.
    let failures = prj.root().join("cache/test-failures");
    let original = std::fs::read(&failures).unwrap();
    prj.update_config(|config| config.compilation_restrictions.clear());
    cmd.args(["test", "--rerun"]).assert_failure().stderr_eq(format!(
        "Error: Cannot rerun [..]Deploy.s.sol[..] with compiler {SOLC_VERSION} and profile prod\n"
    ));
    assert_eq!(std::fs::read(failures).unwrap(), original);
}

#[forgetest]
fn rerun_filtered_script_version(prj: _, cmd: _) {
    run_filtered_script(&prj, OTHER_SOLC_VERSION);
    cmd.args(["coverage", "--rerun"]).assert_failure().stdout_eq(format!(
        r#"...
Ran 1 test for script/Deploy.s.sol:Deploy.{OTHER_SOLC_VERSION}
[FAIL: broken] testDeploy() ([GAS])
...
Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)
...
"#
    ));
    // The same job loses its version suffix on a filtered rebuild.
    prj.clear_artifacts();
    rerun_deploy(&prj, &[""], &[]);
    assert!(prj.artifacts().join("Prod.t.sol/Prod.json").is_file());
    assert!(!prj.artifacts().join("Default.t.sol").exists());
}

#[forgetest]
fn rerun_coverage_script_jobs(prj: _, cmd: _) {
    prj.create_file("foundry.toml", SCRIPT_PROFILES);
    prj.add_source("App.sol", "contract App {}");
    prj.add_script("Deploy.s.sol", FAILING_SCRIPT);
    prj.add_test("Prod.t.sol", IMPORT_DEPLOY);

    // Coverage builds Deploy directly and through Prod. Only Prod is a test input.
    cmd.arg("coverage").assert_failure();
    let failures = prj.root().join("cache/test-failures");
    let record: Value = serde_json::from_slice(&std::fs::read(&failures).unwrap()).unwrap();
    assert_eq!(record["scripts"]["script/Deploy.s.sol:Deploy"]["input"], "script/Deploy.s.sol");
    assert_eq!(record["scripts"]["script/Deploy.s.sol:Deploy.prod"]["input"], "test/Prod.t.sol");
    cmd.forge_fuse()
        .args(["test", "--rerun", "--json"])
        .assert_json_stdout_with_status(false, r#"{"script/Deploy.s.sol:Deploy":"{...}"}"#)
        .stderr_eq("Warning: Skipping script failures that require a standalone coverage build.\n");
    let record: Value = serde_json::from_slice(&std::fs::read(&failures).unwrap()).unwrap();
    assert_eq!(record["scripts"]["script/Deploy.s.sol:Deploy"]["profile"], "default");
    assert_eq!(record["scripts"]["script/Deploy.s.sol:Deploy.prod"]["profile"], "prod");
    rerun_deploy(&prj, &[""], &["--nmt", "^testDeploy$"]);

    // Both jobs must survive the shortened display name and be retryable by coverage.
    cmd.forge_fuse().args(["coverage", "--rerun"]).assert_failure().stdout_eq(str![[r#"
...
Ran 2 test suites [ELAPSED]: 0 tests passed, 2 failed, 0 skipped (2 total tests)
...
"#]]);
    rerun_deploy(&prj, &[""], &["--mc", r"^Deploy\.prod$"]);

    // A standalone failure must not bind to the imported suite with the same display name.
    cmd.forge_fuse().args(["coverage", "--mc", "^Deploy$"]).assert_failure();
    let original = std::fs::read(&failures).unwrap();
    cmd.forge_fuse().args(["test", "--rerun"]).assert_failure().stderr_eq(
        "Error: No matching failures can be rerun by forge test. Run `forge coverage --rerun` to retry standalone script failures.\n",
    );
    assert_eq!(std::fs::read(&failures).unwrap(), original);
    cmd.forge_fuse().args(["coverage", "--rerun"]).assert_failure().stdout_eq(str![[r#"
...
Ran 1 test for script/Deploy.s.sol:Deploy
[FAIL: broken] testDeploy() ([GAS])
...
Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)
...
"#]]);
}

#[forgetest]
fn rerun_standalone_script_without_test_inputs(prj: _, cmd: _) {
    prj.add_script("Deploy.s.sol", FAILING_SCRIPT);
    cmd.arg("coverage").assert_failure();
    let failures = prj.root().join("cache/test-failures");
    let original = std::fs::read(&failures).unwrap();
    prj.add_test("Broken.t.sol", "contract Broken { invalid }");
    cmd.forge_fuse().args(["test", "--rerun", "--mp", "script/*"]).assert_failure().stderr_eq(
        "Error: No matching failures can be rerun by forge test. Run `forge coverage --rerun` to retry standalone script failures.\n",
    );
    assert_eq!(std::fs::read(failures).unwrap(), original);
}

#[forgetest]
fn rerun_keeps_test_inputs_in_overlapping_script_dir(prj: _, cmd: _) {
    prj.create_file("foundry.toml", &format!("{SCRIPT_PROFILES}script = 'test'\n"));
    prj.add_source("App.sol", "contract App {}");
    prj.add_test("Prod.t.sol", FAILING_SCRIPT);
    cmd.arg("test").assert_failure();
    let failures = prj.root().join("cache/test-failures");
    let original = std::fs::read(&failures).unwrap();
    prj.update_config(|config| config.compilation_restrictions.clear());
    cmd.forge_fuse().args(["test", "--rerun"]).assert_failure().stderr_eq(format!(
        "Error: Cannot rerun test/Prod.t.sol:Deploy with compiler {SOLC_VERSION} and profile prod\n"
    ));
    assert_eq!(std::fs::read(failures).unwrap(), original);
}

#[forgetest]
fn rerun_script_path_ignores_unrelated_tests(prj: _, cmd: _) {
    prj.create_file("foundry.toml", "[profile.default]\n");
    prj.add_source("App.sol", IMPORT_DEPLOY);
    prj.add_script("Deploy.s.sol", FAILING_SCRIPT);
    cmd.arg("test").assert_failure();
    prj.add_test("Broken.t.sol", "contract Broken { invalid }");
    let args = ["--mp", "script/Deploy.s.sol"];
    rerun_deploy(&prj, &[""], &args);

    // The saved importer can change. Follow the new import through a helper.
    prj.add_source("App.sol", "contract App {}");
    prj.add_script("Helper.sol", IMPORT_DEPLOY);
    prj.add_test("Smoke.t.sol", r#"import "../script/Helper.sol"; contract Smoke {}"#);
    rerun_deploy(&prj, &[""], &["--mp", "script/Deploy.s.sol", "--mt", r"^testDeploy\(\)$"]);
    assert!(prj.artifacts().join("Smoke.t.sol/Smoke.json").is_file());

    // A former importer that no longer reaches Deploy must stay outside the build.
    prj.add_test("Smoke.t.sol", "contract Broken { invalid }");
    prj.add_test("Replacement.t.sol", IMPORT_DEPLOY);
    rerun_deploy(&prj, &[""], &args);

    // A changed pragma can also move the saved job to another input.
    prj.add_test(
        "Replacement.t.sol",
        &format!("pragma solidity ={OTHER_SOLC_VERSION}; {IMPORT_DEPLOY}"),
    );
    prj.add_test("Current.t.sol", &format!("{IMPORT_DEPLOY} contract Current {{}}"));
    prj.clear_artifacts();
    rerun_deploy(&prj, &[""], &args);
    assert!(prj.artifacts().join("Current.t.sol/Current.json").is_file());
    assert_compiler_job(&prj, "script/Deploy.s.sol", SOLC_VERSION, "default");
}

#[forgetest]
fn rerun_filters_before_checking_script_jobs(prj: _, cmd: _) {
    prj.create_file("foundry.toml", SCRIPT_PROFILES);
    prj.add_script("Deploy.s.sol", FAILING_SCRIPT);
    prj.add_test("Prod.t.sol", IMPORT_DEPLOY);
    prj.add_test(
        "Selected.t.sol",
        "contract Selected { function testOther() public pure { revert(); } }",
    );
    cmd.arg("test").assert_failure();
    let failures = prj.root().join("cache/test-failures");
    let original = std::fs::read(&failures).unwrap();
    prj.update_config(|config| config.compilation_restrictions.clear());
    // A stale job must not block other failures, including on a cache hit.
    cmd.forge_fuse()
        .args(["test", "--rerun", "--json"])
        .assert_json_stdout_with_status(false, r#"{"test/Selected.t.sol:Selected":"{...}"}"#)
        .stderr_eq(format!(
            "Warning: Skipping stale failure. Cannot rerun script/Deploy.s.sol:Deploy with compiler {SOLC_VERSION} and profile prod\n"
        ));
    for args in [
        ["--mc", "^Selected$"],
        ["--nmt", "testDeploy"],
        ["--mt", "testOther"],
        ["--nmt", r"^testDeploy\(\)$"],
    ] {
        std::fs::write(&failures, &original).unwrap();
        cmd.forge_fuse()
            .args(["test", "--rerun", "--json"])
            .args(args)
            .assert_json_stdout_with_status(false, r#"{"test/Selected.t.sol:Selected":"{...}"}"#);
    }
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

    cmd.args(["test", "--match-test", "^test[AB]", "-j1"]).assert_failure();

    // Ordinary reruns override both configured and explicit test patterns, even on a partial match.
    for args in [vec![], vec!["--mt", "testZ"], vec!["--mt", "testB"]] {
        cmd.forge_fuse().args(["test", "--rerun", "-j1"]).args(args).assert_failure().stdout_eq(
            str![[r#"
No files changed, compilation skipped

Ran 1 test for test/RerunMixed.t.sol:SetupFails
[FAIL: assertion failed] setUp() ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/RerunMixed.t.sol:TestFails
[FAIL: assertion failed] testB() ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 2 test suites [ELAPSED]: 0 tests passed, 2 failed, 0 skipped (2 total tests)
...
"#]],
        );
    }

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
