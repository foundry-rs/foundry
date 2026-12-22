//! Core test functionality tests

use foundry_compilers::{
    artifacts::output_selection::ContractOutputSelection, cache::CompilerCache,
    multi::MultiCompilerSettings,
};
use foundry_test_utils::{
    TestProject, str,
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

fn check_deploy(prj: &TestProject, args: &[&str]) {
    let expected = r#"{"script/Deploy.s.sol:Deploy": {
        "test_results": {"testDeploy()": {"status":"Failure", "reason":"broken", "...":"{...}"}},
        "...":"{...}"
    }}"#;
    prj.forge_command()
        .args(["test", "--json"])
        .args(args)
        .assert_json_stdout_with_status(false, expected);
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
    // Listing sees both jobs, but the recorded failure belongs to the prod build.
    prj.forge_command()
        .args(LIST_RERUN)
        .assert_json_stdout(r#"{"script/Deploy.s.sol":{"Deploy.prod":["testDeploy"]}}"#);
    // Reruns compile both inputs, so make the default importer buildable.
    prj.add_test("Huge.t.sol", IMPORT_DEPLOY);
    let prod = r#"{"script/Deploy.s.sol:Deploy.prod":"{...}"}"#;
    for filter in [["--mc", r"^Deploy\.prod$"], ["--nmc", r"^Deploy$|\.default$"]] {
        prj.forge_command()
            .args(["test", "--rerun", "--json"])
            .args(filter)
            .assert_json_stdout_with_status(false, prod);
    }
    // A legacy record can only identify this job by its profile suffix.
    prj.clear();
    let legacy = |suite| legacy_script(&prj, suite, "testDeploy");
    legacy("Deploy.removed");
    let missing = "Cannot rerun script/Deploy.s.sol:Deploy.removed without a matching build";
    rerun_error(&prj, missing);
    legacy("Deploy.prod");
    prj.forge_command()
        .args(["test", "--rerun", "--json"])
        .assert_json_stdout_with_status(false, prod);
}

#[forgetest]
fn filtered_tests_script_keeps_unrelated_compiler_version(prj: _, cmd: _) {
    prj.add_script("Deploy.s.sol", FAILING_SCRIPT);
    let test = "function testKeep() public pure {}";
    let flexible =
        format!("pragma solidity >={OTHER_SOLC_VERSION} <={SOLC_VERSION}; {IMPORT_DEPLOY}");
    let pinned = format!("pragma solidity ={OTHER_SOLC_VERSION};");
    prj.add_test("A.t.sol", &format!("{flexible} contract A {{ {test} }}"));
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
    check(&["--mt", "testKeep|testDeploy", "--nmc", "^Never$"]);
    check(&["--mc", "^(A|B|Deploy)$"]);

    // The selected script can also lose its profile suffix as A changes compiler.
    prj.create_file("foundry.toml", SCRIPT_PROFILES);
    prj.add_test("Prod.t.sol", IMPORT_DEPLOY);
    check(&["--mc", r"^(A|B|Deploy\.default)$"]);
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
}

#[forgetest]
fn rerun_keeps_both_profiles_when_each_loses_its_suffix(prj: _, cmd: _) {
    add_prod_deploy(&prj, FAILING_SCRIPT);
    prj.add_test("Default.t.sol", IMPORT_DEPLOY);
    let both = r#"{"script/Deploy.s.sol:Deploy.default":"{...}","script/Deploy.s.sol:Deploy.prod":"{...}"}"#;
    cmd.args(["test", "--json"]).assert_json_stdout_with_status(false, both);
    // Both jobs display as Deploy when built alone, but must keep distinct failure records.
    for importer in ["test/Prod.t.sol", "test/Default.t.sol"] {
        check_deploy(&prj, &["--rerun", "--no-cache", "--nmp", importer]);
    }
    cmd.arg("--rerun").assert_json_stdout_with_status(false, both);
}

#[forgetest]
fn rerun_binds_legacy_script_to_matching_profiles(prj: _, cmd: _) {
    add_prod_deploy(&prj, FAILING_SCRIPT);
    prj.add_test("Default.t.sol", IMPORT_DEPLOY);
    prj.update_config(|c| c.dynamic_test_linking = false);
    let both = r#"{"script/Deploy.s.sol:Deploy.default":"{...}","script/Deploy.s.sol:Deploy.prod":"{...}"}"#;
    let prod = r#"{"script/Deploy.s.sol:Deploy.prod":"{...}"}"#;
    for filter in [&[][..], &["--mc", r"^Deploy\.prod$"], &["--nmc", r"\.default$"]] {
        legacy_script(&prj, "Deploy", "testDeploy");
        cmd.forge_fuse()
            .args(["test", "--rerun", "--json"])
            .args(filter)
            .assert_json_stdout_with_status(false, if filter.is_empty() { both } else { prod });
        // The excluded build and the failing build must keep separate records.
        cmd.forge_fuse()
            .args(["test", "--rerun", "--json"])
            .assert_json_stdout_with_status(false, both);
    }
    // Even the only remaining cached build can have a profile suffix.
    legacy_script(&prj, "Deploy", "testDeploy");
    cmd.forge_fuse()
        .args(["test", "--rerun", "--json"])
        .args(["--nmp", "test/Default.t.sol", "--mc", r"^Deploy\.prod$"])
        .assert_json_stdout_with_status(false, prod);
}

#[forgetest]
fn rerun_keeps_script_profile_suffix(prj: _, cmd: _) {
    add_prod_deploy(&prj, FAILING_SCRIPT);
    prj.add_test("Default.t.sol", IMPORT_DEPLOY);
    prj.create_file(
        "cache/test-failures",
        r#"{"version":1,"failures":[{"contract":"script/Deploy.s.sol:Deploy.prod","test":"testDeploy"}]}"#,
    );

    // A build of only the prod importer would record `Deploy`, which also selects the default job.
    for _ in 0..2 {
        cmd.forge_fuse().args(["test", "--rerun", "--json"]).assert_json_stdout_with_status(
            false,
            r#"{"script/Deploy.s.sol:Deploy.prod":"{...}"}"#,
        );
    }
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
const LIST_RERUN: [&str; 4] = ["test", "--rerun", "--list", "--json"];

pub(super) fn legacy_script(prj: &TestProject, suite: &str, test: &str) {
    let failure = json!({"contract": format!("script/Deploy.s.sol:{suite}"), "test": test});
    prj.create_file(FAILURES, &json!({"version": 1, "failures": [failure]}).to_string());
}

#[track_caller]
fn rerun_error(prj: &TestProject, message: &str) {
    let file = prj.root().join(FAILURES);
    let saved = read_string(&file);
    prj.forge_command()
        .args(["test", "--rerun"])
        .assert_failure()
        .stderr_eq(format!("Error: {message}\n"));
    assert_eq!(read_string(file), saved);
}

#[forgetest]
fn rerun_filters_before_checking_script_jobs(prj: _, cmd: _) {
    add_prod_deploy(&prj, FAILING_SCRIPT);
    prj.add_test("Selected.t.sol", FAILING_TEST);
    cmd.arg("test").assert_failure();
    let file = prj.root().join(FAILURES);
    let original = read_string(&file);
    cmd.forge_fuse().args(LIST_RERUN).assert_json_stdout(str![[r#"
{
  "script/Deploy.s.sol": {"Deploy": ["testDeploy"]},
  "test/Selected.t.sol": {"Selected": ["testOther"]}
}
"#]]);
    // Listing ordinary failures must not compile unrelated standalone scripts.
    prj.add_script("Broken.s.sol", "contract Broken {");
    for filter in [["--mt", "^testMissing"], ["--mc", "^Selected$"]] {
        cmd.forge_fuse()
            .args(LIST_RERUN)
            .args(filter)
            .assert_json_stdout(r#"{"test/Selected.t.sol":{"Selected":["testOther"]}}"#);
    }
    assert_eq!(read_string(file), original);
}

#[forgetest]
fn rerun_preserves_unresolved_scripts_and_runs_other_failures(prj: _, cmd: _) {
    prj.add_script("Deploy.s.sol", FAILING_SCRIPT);
    prj.add_test("Importer.t.sol", IMPORT_DEPLOY);
    prj.add_test("Selected.t.sol", FAILING_TEST);
    cmd.arg("test").assert_failure();
    let path = prj.root().join(FAILURES);
    let original = read_string(&path);
    let saved: Value = serde_json::from_str(&original).unwrap();
    let missing = "Cannot rerun script/Deploy.s.sol:Deploy without a matching build";
    let warning = format!("Warning: {missing}. Keeping the failure for the next rerun.\n");
    let other = r#"{"test/Selected.t.sol:Selected":"{...}"}"#;

    for (importer, version, scripts) in [
        ("contract Importer {}", SOLC_VERSION, "script"),
        (IMPORT_DEPLOY, OTHER_SOLC_VERSION, "script"),
        ("contract Importer {}", SOLC_VERSION, "scripts"),
    ] {
        prj.create_file(FAILURES, &original);
        prj.add_test("Importer.t.sol", &format!("pragma solidity ^0.8.0; {importer}"));
        prj.update_config(|config| {
            config.solc = Some(version.into());
            config.script = scripts.into();
        });
        // A still-failing test and a subsequently passing one must both leave the script intact.
        for (test, success) in
            [(FAILING_TEST, false), ("contract Selected { function testOther() public {} }", true)]
        {
            prj.add_test("Selected.t.sol", &format!("pragma solidity ^0.8.0; {test}"));
            cmd.forge_fuse()
                .args(["test", "--rerun", "--json"])
                .assert_json_stdout_with_status(success, other)
                .stderr_eq(warning.clone());
            let record: Value = foundry_common::fs::read_json_file(&path).unwrap();
            assert_eq!(record["scripts"], saved["scripts"]);
            assert_eq!(record["failures"].as_array().unwrap().len(), if success { 1 } else { 2 });
            assert_eq!(
                record["failures"][0],
                json!({"contract":"script/Deploy.s.sol:Deploy","test":"testDeploy()"})
            );
        }
        // With only the unresolved job left, fail without rewriting the file.
        rerun_error(&prj, missing);
    }
}

#[forgetest]
fn rerun_ignores_excluded_importer_after_source_order_retry(prj: _, cmd: _) {
    prj.add_script("Deploy.s.sol", FAILING_SCRIPT);
    prj.add_test("helpers/Base.sol", r#"import "./Derived.sol"; contract Base {}"#);
    prj.add_test("helpers/Derived.sol", r#"import "./Base.sol"; contract Derived is Base {}"#);
    // Solc needs Anchor to compile this cycle, but it is excluded from the rerun.
    prj.add_test("Anchor.t.sol", &format!(r#"{IMPORT_DEPLOY} import "./helpers/Derived.sol";"#));
    prj.add_test("Selected.t.sol", FAILING_TEST);
    cmd.arg("test").assert_failure();
    cmd.forge_fuse()
        .args(["test", "--rerun", "--no-cache", "--nmp", "test/Anchor.t.sol", "--json"])
        .assert_json_stdout_with_status(false, r#"{"test/Selected.t.sol:Selected":"{...}"}"#);
}

#[forgetest]
fn rerun_preserves_missing_script_when_only_abstract_test_remains(prj: _) {
    // Before Solidity 0.6, an abstract contract needed no explicit modifier.
    prj.add_test(
        "Selected.t.sol",
        "pragma solidity 0.5.17; contract Selected { function testOther() public; }",
    );
    prj.create_file(
        FAILURES,
        r#"{"version":1,"failures":[
        {"contract":"script/Deploy.s.sol:Deploy","test":"testDeploy()"},
        {"contract":"test/Selected.t.sol:Selected","test":"testOther"}
    ]}"#,
    );
    rerun_error(&prj, "Cannot rerun script/Deploy.s.sol:Deploy without a matching build");
}

#[forgetest]
fn rerun_keeps_script_failures_excluded_by_test_pattern(prj: _, cmd: _) {
    prj.add_script("Deploy.s.sol", FAILING_SCRIPT);
    prj.add_test("Importer.t.sol", IMPORT_DEPLOY);
    prj.add_test("Selected.t.sol", FAILING_TEST);
    cmd.arg("test").assert_failure();
    prj.add_test("Selected.t.sol", "contract Selected { function testOther() public {} }");
    cmd.forge_fuse()
        .args(["test", "--rerun", "--mt", "testOther", "--json"])
        .assert_json_stdout(r#"{"test/Selected.t.sol:Selected":"{...}"}"#);
    check_deploy(&prj, &["--rerun"]);
}

#[forgetest]
fn rerun_selects_signatures_within_each_script_suite(prj: _, cmd: _) {
    let script = r#"contract Deploy {
        function testDrop() public {}
        function testKeep() public {}
        function testMore() public {}
        function testOther() public {}
    }
    contract Second is Deploy {}"#;
    prj.add_script("Deploy.s.sol", script);
    prj.add_test("Importer.t.sol", IMPORT_DEPLOY);
    let record = r#"{"version":1,"failures":[
        {"contract":"script/Deploy.s.sol:Deploy","test":"testDrop()"},
        {"contract":"script/Deploy.s.sol:Deploy","test":"testKeep()"},
        {"contract":"script/Deploy.s.sol:Deploy","test":"testMore()"},
        {"contract":"script/Deploy.s.sol:Second","test":"testKeep()"},
        {"contract":"script/Deploy.s.sol:Deploy","test":"testOther()"}
    ]}"#;
    prj.create_file(FAILURES, record);
    let expected = r#"{"script/Deploy.s.sol":{
        "Deploy":["testKeep","testMore","testOther"], "Second":["testKeep"]
    }}"#;
    cmd.args(LIST_RERUN).args(["--nmt", "testDrop"]).assert_json_stdout(expected);
}

fn check_deploy_list(prj: &TestProject, test: &str, args: &[&str]) {
    legacy_script(prj, "Deploy", test);
    let file = prj.root().join(FAILURES);
    let record = read_string(&file);
    prj.forge_command()
        .args(LIST_RERUN)
        .args(args)
        .assert_json_stdout(r#"{"script/Deploy.s.sol":{"Deploy":["testDeploy"]}}"#);
    assert_eq!(read_string(file), record);
}

#[forgetest]
fn rerun_respects_explicit_exclusions_without_losing_importers(prj: _) {
    prj.add_script("Deploy.s.sol", FAILING_SCRIPT);
    prj.add_test("Fixture.t.sol", IMPORT_DEPLOY);
    prj.add_source("Broken.sol", "contract Broken {");
    prj.add_test("Broken.sol", "contract Broken {");
    // The importer is outside --mp. Only nested test directories match */test/*.
    let exclude = "{src/Broken.sol,test/Broken.sol,*/test/*}";
    check_deploy_list(&prj, "testDeploy()", &["--mp", "script/*", "--nmp", exclude]);
    check_deploy(&prj, &["--rerun", "--mp", "script/*", "--nmp", exclude]);
}

#[forgetest]
fn rerun_filters_legacy_script_overloads_by_signature(prj: _, cmd: _) {
    let script = r#"contract Deploy {
        function testDeploy() public pure { revert(); }
        function testDeploy(uint256) public pure {}
    }"#;
    prj.add_script("Deploy.s.sol", script);
    prj.add_test("Importer.t.sol", IMPORT_DEPLOY);
    let filter = ["--mt", r"^testDeploy\(uint256\)$"];
    check_deploy_list(&prj, "testDeploy", &filter);
    cmd.args(["test", "--rerun", "--json"]).args(filter).assert_json_stdout(
        r#"{"script/Deploy.s.sol:Deploy":{
            "test_results":{"testDeploy(uint256)":{"status":"Success","...":"{...}"}},
            "...":"{...}"
        }}"#,
    );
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
