// CLI integration tests for mutation testing

use super::{OTHER_SOLC_VERSION, SOLC_VERSION, core::legacy_script};
use alloy_primitives::{U256, address};
use anvil::{NodeConfig, spawn};
use foundry_compilers::artifacts::Remapping;
use foundry_test_utils::{
    TestProject, rpc::spawn_rpc_proxy_recording_method, str, util::OutputExt,
};
use serde_json::json;
use std::{fs, str::FromStr};

#[cfg(unix)]
use std::path::Path;

fn mutation_summary(stdout: &str) -> serde_json::Value {
    serde_json::from_str::<serde_json::Value>(stdout.trim()).unwrap()["summary"].clone()
}

#[forgetest_init]
fn mutation_testing_body_survivors_do_not_skip_other_mutants(prj: _, cmd: _) {
    prj.add_source(
        "Body.sol",
        r#"pragma solidity ^0.8.13;
contract Body {
    uint public number;
    function check(bool value) public returns (bool) { number = 7; return value; }
}"#,
    );
    prj.add_test(
        "Body.t.sol",
        r#"pragma solidity ^0.8.13;
import "../src/Body.sol";
contract BodyTest {
    function testCheck() public { assert(new Body().check(true)); }
}"#,
    );
    fs::write(
        prj.root().join("foundry.toml"),
        r#"[mutation]
exclude_operators = ["assembly", "binary-op", "delete-expression", "elim-delegate", "require", "unary-op"]
"#,
    )
    .unwrap();
    // A fixed seed keeps the execution cache key, and so the persisted spans, stable across runs.
    let args = [
        "test",
        "--mutate",
        "src/Body.sol",
        "--mutate-contract",
        "^Body$",
        "--mutation-jobs",
        "1",
        "--fuzz-seed",
        "1",
        "--json",
    ];
    let expected = str![[r#"
{"summary":{"total":3,"killed":1,"survived":2,"invalid":0,"skipped":0,"timed_out":0,"mutation_score":33.33333333333333,"duration_secs":"{...}"},"survived_mutants":{"src/Body.sol":[{"line":5,"column":54,"original":"{ number = 7; return value; }","mutant":"{ return true; }"},{"line":5,"column":56,"original":"number = 7","mutant":"0"}]}}
"#]];
    cmd.args(args).assert_json_stdout(expected.clone());

    // Resume from the persisted survived spans without a complete results cache.
    for entry in fs::read_dir(prj.root().join("cache/mutation")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "results") {
            fs::remove_file(path).unwrap();
        }
    }
    cmd.forge_fuse().args(args).assert_json_stdout(expected);
}

#[forgetest_init]
async fn mutation_fork_backend_is_shared_by_baseline_and_workers(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test().with_chain_id(Some(1u64))).await;
    api.anvil_set_balance(address!("0000000000000000000000000000000000001234"), U256::from(42))
        .await
        .unwrap();
    api.anvil_mine(Some(U256::from(1)), None).await.unwrap();
    let (endpoint, blocks) =
        spawn_rpc_proxy_recording_method(handle.http_endpoint(), "eth_getBlockByNumber").await;
    prj.add_source(
        "Counter.sol",
        r#"
pragma solidity ^0.8.13;
contract Counter {
    uint256 public number;
    function increment() public { number++; }
}
"#,
    );
    prj.add_test(
        "Counter.t.sol",
        r#"
pragma solidity ^0.8.13;
import "../src/Counter.sol";
contract CounterTest {
    function testIncrement() public {
        require(address(0x1234).balance == 42, "wrong remote state");
        Counter counter = new Counter();
        counter.increment();
        assert(counter.number() == 1);
    }
}
"#,
    );
    cmd.args([
        "test",
        "--fork-url",
        &endpoint,
        "--mutate",
        "src/Counter.sol",
        "--mutation-jobs",
        "4",
        "--threads",
        "1",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
...
Running mutation tests with 4 parallel workers...
...
4 mutants killed
...
"#]]);
    assert_eq!(
        blocks.lock().unwrap().len(),
        1,
        "baseline and mutants must use one prepared backend"
    );
}

#[forgetest_init]
fn can_run_mutation_testing(prj: _, cmd: _) {
    prj.add_source(
        "Counter.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

contract Counter {
    uint256 public number;

    function setNumber(uint256 newNumber) public {
        number = newNumber;
    }

    function increment() public {
        number++;
    }
}
"#,
    );

    prj.add_test(
        "Counter.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

import "../src/Counter.sol";

contract CounterTest {
    Counter public counter;

    function setUp() public {
        counter = new Counter();
    }

    function test_Increment() public {
        counter.increment();
        assert(counter.number() == 1);
    }

    function test_SetNumber() public {
        counter.setNumber(42);
        assert(counter.number() == 42);
    }
}
"#,
    );

    // Run mutation testing
    cmd.args(["test", "--mutate", "src/Counter.sol", "--mutation-jobs", "1"]);
    cmd.assert_success().stdout_eq(str![[r#"
...
Running mutation tests with 1 parallel workers...
...
════════════════════════════════════════════════════════════
MUTATION TESTING RESULTS
════════════════════════════════════════════════════════════

╭──────────┬───────────┬────────────╮
│ Status   ┆ # Mutants ┆ % of Total │
╞══════════╪═══════════╪════════════╡
│ Survived ┆ 1         ┆ 14.3%      │
├╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌╌┤
│ Killed   ┆ 6         ┆ 85.7%      │
├╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌╌┤
│ Invalid  ┆ 0         ┆ 0.0%       │
├╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌╌┤
│ Skipped  ┆ 0         ┆ 0.0%       │
╰──────────┴───────────┴────────────╯

Legend:
  Survived - tests did not catch the mutation
  Killed - tests caught the mutation
  Invalid - mutation produced a compilation error
  Skipped - redundant mutation on the same expression
  Timed out - compile/test exceeded the configured timeout

Mutation Score: 85.7% (6/7 mutants killed); [ELAPSED]

────────────────────────────────────────────────────────────
Survived mutants
────────────────────────────────────────────────────────────

...
     number++;
     Mutation:
       - number++
       + ++number
...
────────────────────────────────────────────────────────────
6 mutants killed

════════════════════════════════════════════════════════════

"#]]);

    // Run mutation testing with --json - verify the output contains valid mutation JSON
    cmd.forge_fuse().args(["test", "--mutate", "src/Counter.sol", "--mutation-jobs", "1", "--json"]).assert_success().stdout_eq(str![[r#"
{"summary":{"total":7,"killed":6,"survived":1,"invalid":0,"skipped":0,"timed_out":0,"mutation_score":85.71428571428571,"duration_secs":[..]},"survived_mutants":{"src/Counter.sol":[{"line":13,"column":9,"original":"number++","mutant":"++number"}]}}

"#]]);
}

#[forgetest_init]
fn mutation_testing_retains_gas_distinct_bounds(prj: _, cmd: _) {
    prj.add_source(
        "Boundary.sol",
        r#"
pragma solidity ^0.8.13;

contract Boundary {
    function isZero(uint256 value) public pure returns (bool) {
        return value == 0;
    }
}
"#,
    );

    prj.add_test(
        "Boundary.t.sol",
        r#"
pragma solidity ^0.8.13;

import "../src/Boundary.sol";

contract BoundaryTest {
    Boundary private boundary = new Boundary();

    function testZero() public view {
        assert(boundary.isZero(0));
    }

    function testNonzero() public view {
        assert(!boundary.isZero(1));
    }
}
"#,
    );

    fs::write(
        prj.root().join("foundry.toml"),
        r#"
[mutation]
exclude_operators = [
    "assembly",
    "assignment",
    "delete-expression",
    "elim-delegate",
    "function-body",
    "require",
    "unary-op",
]
"#,
    )
    .unwrap();

    cmd.args(["test", "--mutate", "src/Boundary.sol", "--mutation-jobs", "1", "--json"])
        .assert_success()
        .stdout_eq(str![[r#"
{"summary":{"total":5,"killed":4,"survived":1,"invalid":0,"skipped":0,"timed_out":0,"mutation_score":80.0,"duration_secs":[..]},"survived_mutants":{"src/Boundary.sol":[{"line":7,"column":16,"original":"value == 0","mutant":"value <= 0"}]}}

"#]]);
}

#[forgetest_init]
fn mutation_testing_retains_storage_push_lvalue_mutants(prj: _, cmd: _) {
    prj.add_source(
        "StoragePush.sol",
        r#"
pragma solidity ^0.8.13;

contract StoragePush {
    int256[] private values;

    function mutate() public returns (int256) {
        return -values.push();
    }

    function value() public view returns (int256) {
        return values[0];
    }
}
"#,
    );

    prj.add_test(
        "StoragePush.t.sol",
        r#"
pragma solidity ^0.8.13;

import "../src/StoragePush.sol";

contract StoragePushTest {
    function testMutate() public {
        StoragePush target = new StoragePush();
        assert(target.mutate() == 0);
        assert(target.value() == 0);
    }
}
"#,
    );

    fs::write(
        prj.root().join("foundry.toml"),
        r#"
[mutation]
exclude_operators = [
    "assembly",
    "assignment",
    "binary-op",
    "delete-expression",
    "elim-delegate",
    "function-body",
    "require",
]
"#,
    )
    .unwrap();

    let output = cmd
        .args(["test", "--mutate", "src/StoragePush.sol", "--mutation-jobs", "1", "--json"])
        .assert_success();
    let summary = mutation_summary(&output.get_output().stdout_lossy());

    assert_eq!(summary["total"], 5);
    assert_eq!(summary["killed"], 5);
    assert_eq!(summary["invalid"], 0);
    assert_eq!(summary["skipped"], 0);
}

#[forgetest_init]
fn mutation_testing_filters_invalid_compound_assignments(prj: _, cmd: _) {
    prj.add_source(
        "CompoundAssignments.sol",
        r#"
pragma solidity ^0.8.13;

contract CompoundAssignments {
    uint256 public unsignedTotal;
    int256 public signedTotal;

    function update(uint256 unsignedAmount, int256 signedAmount) public {
        unsignedTotal += unsignedAmount;
        signedTotal += signedAmount;
    }

    function shift(int256 value, uint8 amount) public pure returns (int256) {
        value <<= amount;
        return value;
    }

    function shiftLeftLiteral(int256 value) public pure returns (int256) {
        value <<= 2;
        return value;
    }

    function shiftRightLiteral(int256 value) public pure returns (int256) {
        value >>= 3;
        return value;
    }
}
"#,
    );

    prj.add_test(
        "CompoundAssignments.t.sol",
        r#"
pragma solidity ^0.8.13;

import "../src/CompoundAssignments.sol";

contract CompoundAssignmentsTest {
    CompoundAssignments private target = new CompoundAssignments();

    function testUpdate() public {
        target.update(3, 4);
        assert(target.unsignedTotal() == 3);
        assert(target.signedTotal() == 4);
    }

    function testShift() public view {
        assert(target.shift(1, 2) == 4);
    }

    function testShiftLiterals() public view {
        assert(target.shiftLeftLiteral(32) == 128);
        assert(target.shiftRightLiteral(32) == 4);
    }
}
"#,
    );

    fs::write(
        prj.root().join("foundry.toml"),
        r#"
[mutation]
exclude_operators = [
    "assembly",
    "binary-op",
    "delete-expression",
    "elim-delegate",
    "function-body",
    "require",
    "unary-op",
]
"#,
    )
    .unwrap();

    let output = cmd
        .args(["test", "--mutate", "src/CompoundAssignments.sol", "--mutation-jobs", "1", "--json"])
        .assert_success();
    let summary = mutation_summary(&output.get_output().stdout_lossy());

    assert_eq!(summary["total"], 6);
    assert_eq!(summary["killed"], 6);
    assert_eq!(summary["survived"], 0);
    assert_eq!(summary["invalid"], 0);
    assert_eq!(summary["skipped"], 0);
}

#[forgetest_init]
fn mutation_testing_filters_invalid_fixed_bytes_unary_mutants(prj: _, cmd: _) {
    prj.add_source(
        "TypedUnary.sol",
        r#"
pragma solidity ^0.8.13;

contract TypedUnary {
    function complementWord(bytes32 word) public pure returns (bytes32) {
        return ~word;
    }

    function complementNumber(uint256 number) public pure returns (uint256) {
        return ~number;
    }
}
"#,
    );

    prj.add_test(
        "TypedUnary.t.sol",
        r#"
pragma solidity ^0.8.13;

import "../src/TypedUnary.sol";

contract TypedUnaryTest {
    TypedUnary private target = new TypedUnary();

    function testComplementWord() public view {
        assert(target.complementWord(bytes32(uint256(3))) == ~bytes32(uint256(3)));
    }

    function testComplementNumber() public view {
        assert(target.complementNumber(3) == ~uint256(3));
    }
}
"#,
    );

    fs::write(
        prj.root().join("foundry.toml"),
        r#"
[mutation]
exclude_operators = [
    "assembly",
    "assignment",
    "binary-op",
    "delete-expression",
    "elim-delegate",
    "function-body",
    "require",
]
"#,
    )
    .unwrap();

    let output = cmd
        .args(["test", "--mutate", "src/TypedUnary.sol", "--mutation-jobs", "1", "--json"])
        .assert_success();
    let summary = mutation_summary(&output.get_output().stdout_lossy());

    assert_eq!(summary["total"], 4);
    assert_eq!(summary["killed"], 4);
    assert_eq!(summary["survived"], 0);
    assert_eq!(summary["invalid"], 0);
    assert_eq!(summary["skipped"], 0);
}

#[forgetest_init]
fn mutation_testing_comparison_type_matrix(prj: _, cmd: _) {
    prj.add_source(
        "Comparisons.sol",
        r#"
pragma solidity ^0.8.13;

contract Comparisons {
    function numericEq(uint256 left, uint256 right) public pure returns (bool) {
        return left == right;
    }

    function booleanEq(bool left, bool right) public pure returns (bool) {
        return left == right;
    }

    function conjunction(bool left, bool right) public pure returns (bool) {
        return left && right;
    }
}
"#,
    );

    prj.add_test(
        "Comparisons.t.sol",
        r#"
pragma solidity ^0.8.13;

import "../src/Comparisons.sol";

contract ComparisonsTest {
    Comparisons private comparisons = new Comparisons();

    function testNumericEq() public view {
        assert(comparisons.numericEq(1, 1));
        assert(!comparisons.numericEq(1, 2));
        assert(!comparisons.numericEq(2, 1));
    }

    function testBooleanEq() public view {
        assert(comparisons.booleanEq(false, false));
        assert(!comparisons.booleanEq(false, true));
        assert(!comparisons.booleanEq(true, false));
        assert(comparisons.booleanEq(true, true));
    }

    function testConjunction() public view {
        assert(!comparisons.conjunction(false, false));
        assert(!comparisons.conjunction(false, true));
        assert(!comparisons.conjunction(true, false));
        assert(comparisons.conjunction(true, true));
    }
}
"#,
    );

    fs::write(
        prj.root().join("foundry.toml"),
        r#"
[mutation]
exclude_operators = [
    "assembly",
    "assignment",
    "delete-expression",
    "elim-delegate",
    "function-body",
    "require",
    "unary-op",
]
"#,
    )
    .unwrap();

    let output = cmd
        .args(["test", "--mutate", "src/Comparisons.sol", "--mutation-jobs", "1", "--json"])
        .assert_success();
    let summary = mutation_summary(&output.get_output().stdout_lossy());

    assert_eq!(summary["total"], 11);
    assert_eq!(summary["killed"], 11);
    assert_eq!(summary["survived"], 0);
    assert_eq!(summary["invalid"], 0);
    assert_eq!(summary["mutation_score"], 100.0);
}

#[forgetest]
fn mutation_testing_rejects_list_mode_before_compile(prj: _, cmd: _) {
    prj.add_source(
        "Broken.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

contract Broken {
    function broken() public pure returns (uint256) {
        return;
    }
}
"#,
    );

    cmd.args(["test", "--mutate", "src/Broken.sol", "--list"])
        .assert_failure()
        .stdout_eq("")
        .stderr_eq(str![[r#"
Error: `--mutate` cannot be combined with: --list. Re-run without those flags to use mutation testing.

"#]]);
}

#[forgetest_init]
fn mutation_testing_rejects_all_skipped_baseline(prj: _, cmd: _) {
    prj.add_source(
        "Counter.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

contract Counter {
    uint256 public number;

    function increment() public {
        number++;
    }
}
"#,
    );

    prj.add_test(
        "Counter.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

import "forge-std/Test.sol";
import "../src/Counter.sol";

contract CounterTest is Test {
    Counter public counter;

    function setUp() public {
        vm.skip(true);
        counter = new Counter();
    }

    function test_Increment() public {
        counter.increment();
        assertEq(counter.number(), 1);
    }
}
"#,
    );

    let output = cmd.args(["test", "--mutate", "src/Counter.sol"]).assert_failure();
    let stderr = output.get_output().stderr_lossy();

    assert!(
        stderr.contains("Mutation testing requires at least one passing baseline test"),
        "unexpected stderr:\n{stderr}"
    );
}

fn add_stack_depth_fixture(prj: &TestProject) {
    prj.add_source(
        "StackTooDeep.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

contract StackTooDeep {
    // The argument list exhausts the legacy compiler's stack, leaving just the assertion to mutate.
    function check(
        bool ok, uint256, uint256, uint256, uint256, uint256, uint256, uint256,
        uint256, uint256, uint256, uint256, uint256, uint256, uint256
    ) public pure {
        assert(ok);
    }
}
"#,
    );

    prj.add_test(
        "StackTooDeep.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "../src/StackTooDeep.sol";

contract StackTooDeepTest {
    function test_check() public {
        new StackTooDeep().check(true, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0);
    }
}
"#,
    );
}

#[forgetest]
fn mutation_testing_validates_mutation_compiler_profile(prj: _, cmd: _) {
    fs::write(prj.root().join("foundry.toml"), "[profile.default]\nvia_ir = true\n").unwrap();
    add_stack_depth_fixture(&prj);

    let output = cmd
        .args(["test", "--mutate", "src/StackTooDeep.sol", "--mutation-via-ir", "false", "--json"])
        .assert_failure();
    let stdout = output.get_output().stdout_lossy();
    let stderr = output.get_output().stderr_lossy();

    assert!(stdout.is_empty(), "unexpected stdout:\n{stdout}");

    assert!(
        stderr.contains(
            "Mutation testing compiler profile failed to compile before applying mutations"
        ),
        "unexpected stderr:\n{stderr}"
    );
}

#[forgetest]
fn mutation_testing_uses_mutation_profile_for_initial_compile(prj: _, cmd: _) {
    fs::write(
        prj.root().join("foundry.toml"),
        r#"[profile.default]
via_ir = false

[mutation]
exclude_operators = ["function-body"]
"#,
    )
    .unwrap();
    add_stack_depth_fixture(&prj);

    cmd.args(["build", "src/StackTooDeep.sol"]).assert_failure().stderr_eq(str![[r#"
...
[..]Stack too deep[..]
...
"#]]);

    let output = cmd
        .forge_fuse()
        .args([
            "test",
            "--mutate",
            "src/StackTooDeep.sol",
            "--mutation-via-ir",
            "true",
            "--mutation-jobs",
            "1",
            "--json",
        ])
        .assert_success();
    let summary = mutation_summary(&output.get_output().stdout_lossy());

    assert_eq!(summary["total"], 3, "unexpected summary:\n{summary}");
    assert_eq!(summary["killed"], 2, "unexpected summary:\n{summary}");
    assert_eq!(summary["survived"], 1, "unexpected summary:\n{summary}");
}

#[forgetest_init]
fn mutation_testing_rerun_preserves_exact_failure_filter(prj: _) {
    prj.add_source(
        "Counter.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

contract Counter {
    uint256 public number;

    function increment() public {
        number++;
    }
}
"#,
    );

    prj.add_test(
        "Counter.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "../src/Counter.sol";

contract WeakTest {
    function test_increment() public {
        Counter target = new Counter();
        target.increment();
        assert(target.number() >= 0);
    }
}

contract StrongTest {
    function test_increment() public {
        Counter target = new Counter();
        target.increment();
        assert(target.number() == 1);
    }
}
"#,
    );

    let mut weak_cmd = prj.forge_command();
    let weak_stdout = weak_cmd
        .args([
            "test",
            "--mutate",
            "src/Counter.sol",
            "--mutation-jobs",
            "1",
            "--match-contract",
            "WeakTest",
            "--match-test",
            "test_increment",
            "--json",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let weak_summary = mutation_summary(&weak_stdout);

    let failures_file = prj.root().join("cache/test-failures");
    fs::create_dir_all(failures_file.parent().unwrap()).unwrap();
    fs::write(
        failures_file,
        r#"{"version":1,"failures":[{"contract":"test/Counter.t.sol:WeakTest","test":"test_increment()"}]}"#,
    )
    .unwrap();

    let mut rerun_cmd = prj.forge_command();
    let rerun_stdout = rerun_cmd
        .args(["test", "--mutate", "src/Counter.sol", "--mutation-jobs", "1", "--rerun", "--json"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let rerun_summary = mutation_summary(&rerun_stdout);

    for key in ["total", "killed", "survived", "invalid", "skipped", "timed_out"] {
        assert_eq!(
            rerun_summary[key], weak_summary[key],
            "expected --rerun to match the exact WeakTest baseline for `{key}`: weak={weak_summary}, rerun={rerun_summary}",
        );
    }
}

const SCRIPT_PROFILES: &str = r#"[profile.default]
additional_compiler_profiles = [{ name = "prod", via_ir = true }]
compilation_restrictions = [{ paths = "test/Prod*.sol", via_ir = true }]
"#;
const IMPORT_DEPLOY: &str = r#"import "../script/Deploy.s.sol";"#;
const ID_CONTRACT: &str = "pragma solidity ^0.8.0; contract Id { function id(uint x) public pure returns (uint) { return x; } }";
const IMPORT_ID: &str = r#"import "../src/Id.sol";"#;
const KEEP: &str = "contract Keep { function testId() public { assert(new Id().id(1) == 1); } }";
const MUTATE_ID: [&str; 4] = ["test", "--mutate", "src/Id.sol", "--json"];
const ID_MUTATIONS: &str = r#"{
    "summary":{"total":2,"killed":1,"survived":1,"invalid":0,"skipped":0,"timed_out":0,"mutation_score":50.0,"duration_secs":"{...}"},
    "survived_mutants":{"src/Id.sol":[{"original":"{ return x; }","mutant":"{ return 1; }","...":"{...}"}]}
}"#;

fn add_deploy(prj: &TestProject, tests: &str) {
    let script = format!("pragma solidity ^0.8.0; {IMPORT_ID} contract Deploy {{ {tests} }}");
    prj.add_script("Deploy.s.sol", &script);
}

#[forgetest]
fn mutation_rerun_rebases_absolute_suite(prj: _, cmd: _) {
    prj.add_source("Id.sol", ID_CONTRACT);
    let path = prj.add_test("Keep.t.sol", &format!("{IMPORT_ID} {KEEP}"));
    let record = json!({
        "version": 1,
        "failures": [{"contract": format!("{}:Keep", path.display()), "test": "testId()"}]
    });
    prj.create_file("cache/test-failures", &record.to_string());
    cmd.args(MUTATE_ID).arg("--rerun").assert_json_stdout(ID_MUTATIONS);
}

#[forgetest]
fn mutation_rerun_keeps_legacy_script_overload(prj: _) {
    prj.add_source("Id.sol", ID_CONTRACT);
    prj.add_test("Importer.t.sol", IMPORT_DEPLOY);
    add_deploy(
        &prj,
        r#"function testId() public { assert(new Id().id(1) == 1); }
           function testId(uint256) public { assert(new Id().id(2) == 2); }"#,
    );

    // Only testId() leaves the constant-return mutant id(x) = 1 alive.
    let check = |suite: &str, extra: &[&str]| {
        let mut cmd = prj.forge_command();
        cmd.args(MUTATE_ID)
            .args(["--mt", r"^testId\(\)$"])
            .args(extra)
            .assert_json_stdout(ID_MUTATIONS);
        legacy_script(&prj, suite, "testId");
        cmd.arg("--rerun").assert_json_stdout(ID_MUTATIONS);
    };
    check("Deploy", &[]);

    // Filtering out the default job shortens the mutant suite name.
    prj.create_file("foundry.toml", SCRIPT_PROFILES);
    prj.add_test("Prod.t.sol", IMPORT_DEPLOY);
    check("Deploy.prod", &["--mc", r"^Deploy\.prod$"]);
}

#[forgetest]
fn mutation_keeps_script_after_filtered_test(prj: _, cmd: _) {
    prj.add_source("Id.sol", ID_CONTRACT);
    prj.create_file("foundry.toml", &format!("{SCRIPT_PROFILES}dynamic_test_linking = false\n"));
    add_deploy(&prj, "function testId() public { assert(new Id().id(1) == 1); }");
    let keep = "contract Keep { function testKeep() public pure {} }";
    prj.add_test("Keep.t.sol", &format!("{IMPORT_DEPLOY} {keep}"));
    prj.add_test("Prod.t.sol", IMPORT_DEPLOY);

    // The filtered build caches Deploy without a suffix alongside the two ABI-only jobs.
    let filter = ["--mc", r"^(Keep|Deploy\.default)$"];
    cmd.arg("test").args(filter).assert_success();
    cmd.forge_fuse().args(MUTATE_ID).args(filter).assert_json_stdout(ID_MUTATIONS);
}

#[forgetest]
fn mutation_keeps_excluded_scripts_out(prj: _, cmd: _) {
    prj.add_source("Id.sol", ID_CONTRACT);
    prj.create_file("foundry.toml", SCRIPT_PROFILES);
    add_deploy(&prj, "function testId() public { assert(new Id().id(2) == 2); }");
    prj.add_test("Keep.t.sol", &format!("{IMPORT_DEPLOY} {KEEP}"));
    prj.add_test("Prod.t.sol", IMPORT_DEPLOY);

    // Neither profile matches during discovery. Keep still imports the now unqualified
    // Deploy, which would kill the constant-return mutant that Keep leaves alive.
    for filter in [["--mc", "^(Keep|Deploy)$"], ["--nmc", r"^Deploy\."]] {
        cmd.forge_fuse().args(MUTATE_ID).args(filter).assert_json_stdout(ID_MUTATIONS);
    }
}

#[forgetest]
fn mutation_replays_source_order_fallback(prj: _, cmd: _) {
    prj.add_source("Id.sol", ID_CONTRACT);
    prj.add_test("helpers/Base.sol", r#"import "./Derived.sol"; contract Base {}"#);
    prj.add_test("helpers/Derived.sol", r#"import "./Base.sol"; contract Derived is Base {}"#);
    // Anchor restores the import order on retry (solc error 2449), but must never run.
    prj.add_test(
        "Anchor.t.sol",
        r#"import "./helpers/Derived.sol"; contract Anchor { function testOther() public pure { revert(); } }"#,
    );
    prj.add_test("Keep.t.sol", &format!("{IMPORT_ID} {KEEP}"));
    // Reuse baseline artifacts but force fresh mutation results on the second run.
    for seed in ["1", "2"] {
        cmd.forge_fuse()
            .args(MUTATE_ID)
            .args(["--mc", "Keep", "--fuzz-seed", seed])
            .assert_json_stdout(ID_MUTATIONS);
    }
}

#[forgetest]
fn mutation_keeps_script_compiler_versions(prj: _) {
    prj.add_source("Id.sol", ID_CONTRACT);
    // The solc patch byte precedes the two-byte metadata length. Each job kills a different mutant.
    let patch = OTHER_SOLC_VERSION.parse::<semver::Version>().unwrap().patch;
    let test = format!(
        r#"function testId() public {{
        bytes memory code = address(this).code;
        uint x = uint8(code[code.length - 3]) == {patch} ? 0 : 1;
        assert(new Id().id(x) == x);
    }}"#
    );
    add_deploy(&prj, &test);

    // Filtering out Anchor lets the importers share the older compiler.
    prj.add_test("Anchor.t.sol", "contract Anchor {}");
    let flexible = format!("pragma solidity >={OTHER_SOLC_VERSION} <={SOLC_VERSION};");
    prj.add_test("Flexible.t.sol", &format!("{flexible} {IMPORT_DEPLOY}"));
    let keep = "contract Keep { function testKeep() public pure {} }";
    let older = format!("pragma solidity ={OTHER_SOLC_VERSION}; {IMPORT_DEPLOY} {keep}");
    prj.add_test("Older.t.sol", &older);
    let run = |pattern: &str| {
        let mut cmd = prj.forge_command();
        cmd.args(MUTATE_ID).args(["--mc", pattern, "--evm-version", "cancun"]);
        cmd
    };
    // Separately cached jobs both display as Deploy. Keep imports the excluded older job.
    for version in [OTHER_SOLC_VERSION, SOLC_VERSION] {
        run(&format!("^Deploy\\.{}$", regex::escape(version))).assert_success();
    }
    run(&format!("^(Keep|Deploy\\.{})$", regex::escape(SOLC_VERSION)))
        .assert_json_stdout(ID_MUTATIONS);
    run("^Deploy")
        .assert_json_stdout(str![[r#"
{"summary":{"total":2,"killed":2,"survived":0,"invalid":0,"skipped":0,"timed_out":0,"mutation_score":100.0,"duration_secs":"{...}"},"survived_mutants":{}}
"#]]);
}

#[forgetest_init]
fn mutation_testing_rejects_empty_mutate_path_selection(prj: _, cmd: _) {
    prj.add_source(
        "Counter.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

contract Counter {
    uint256 public number;

    function increment() public {
        number++;
    }
}
"#,
    );

    prj.add_test(
        "Counter.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

import "../src/Counter.sol";

contract CounterTest {
    function test_Increment() public {
        Counter counter = new Counter();
        counter.increment();
        assert(counter.number() == 1);
    }
}
"#,
    );

    let output =
        cmd.args(["test", "--mutate", "--mutate-path", "src/Missing*.sol"]).assert_failure();
    let stderr = output.get_output().stderr_lossy();

    assert!(
        stderr.contains("no source matched --mutate-path pattern"),
        "unexpected stderr:\n{stderr}"
    );
}

#[forgetest_init]
fn mutation_testing_rejects_empty_mutate_contract_selection(prj: _, cmd: _) {
    prj.add_source(
        "Counter.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

contract Counter {
    uint256 public number;

    function increment() public {
        number++;
    }
}
"#,
    );

    prj.add_test(
        "Counter.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

import "../src/Counter.sol";

contract CounterTest {
    function test_Increment() public {
        Counter counter = new Counter();
        counter.increment();
        assert(counter.number() == 1);
    }
}
"#,
    );

    let output = cmd.args(["test", "--mutate", "--mutate-contract", "Missing"]).assert_failure();
    let stderr = output.get_output().stderr_lossy();

    assert!(
        stderr.contains("no source matched --mutate-contract pattern"),
        "unexpected stderr:\n{stderr}"
    );
}

#[forgetest_init]
fn mutation_testing_with_parallel_workers(prj: _, cmd: _) {
    prj.add_source(
        "Simple.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

contract Simple {
    function add(uint256 a, uint256 b) public pure returns (uint256) {
        return a + b;
    }
}
"#,
    );

    prj.add_test(
        "Simple.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

import "../src/Simple.sol";

contract SimpleTest {
    Simple public simple;

    function setUp() public {
        simple = new Simple();
    }

    function test_Add() public {
        assert(simple.add(1, 2) == 3);
    }
}
"#,
    );

    // Run mutation testing with 4 workers
    cmd.args(["test", "--mutate", "src/Simple.sol", "--mutation-jobs", "4"]);
    cmd.assert_success().stdout_eq(str![[r#"
...
Running mutation tests with 4 parallel workers...
...
════════════════════════════════════════════════════════════
MUTATION TESTING RESULTS
════════════════════════════════════════════════════════════

╭──────────┬───────────┬────────────╮
│ Status   ┆ # Mutants ┆ % of Total │
╞══════════╪═══════════╪════════════╡
│ Survived ┆ 2         ┆ 16.7%      │
├╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌╌┤
│ Killed   ┆ 10        ┆ 83.3%      │
├╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌╌┤
│ Invalid  ┆ 0         ┆ 0.0%       │
├╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌╌┤
│ Skipped  ┆ 0         ┆ 0.0%       │
╰──────────┴───────────┴────────────╯
...
Mutation Score: 83.3% (10/12 mutants killed); [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn mutation_testing_with_show_progress(prj: _, cmd: _) {
    prj.add_source(
        "Simple.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

contract Simple {
    function add(uint256 a, uint256 b) public pure returns (uint256) {
        return a + b;
    }
}
"#,
    );

    prj.add_test(
        "Simple.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

import "../src/Simple.sol";

contract SimpleTest {
    Simple public simple;

    function setUp() public {
        simple = new Simple();
    }

    function test_Add() public {
        assert(simple.add(1, 2) == 3);
    }
}
"#,
    );

    // Run mutation testing with progress display (use 4 workers like parallel test for consistency)
    cmd.args(["test", "--mutate", "src/Simple.sol", "--show-progress", "--mutation-jobs", "4"]);
    cmd.assert_success().stdout_eq(str![[r#"
...
════════════════════════════════════════════════════════════
MUTATION TESTING RESULTS
════════════════════════════════════════════════════════════

╭──────────┬───────────┬────────────╮
│ Status   ┆ # Mutants ┆ % of Total │
╞══════════╪═══════════╪════════════╡
│ Survived ┆ 2         ┆ 16.7%      │
├╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌╌┤
│ Killed   ┆ 10        ┆ 83.3%      │
├╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌╌┤
│ Invalid  ┆ 0         ┆ 0.0%       │
├╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌╌┤
│ Skipped  ┆ 0         ┆ 0.0%       │
╰──────────┴───────────┴────────────╯

Legend:
  Survived - tests did not catch the mutation
  Killed - tests caught the mutation
  Invalid - mutation produced a compilation error
  Skipped - redundant mutation on the same expression
  Timed out - compile/test exceeded the configured timeout

Mutation Score: 83.3% (10/12 mutants killed); [ELAPSED]

────────────────────────────────────────────────────────────
Survived mutants
────────────────────────────────────────────────────────────

...
     return a + b;
     Mutation:
       - a + b
...
     return a + b;
     Mutation:
       - a + b
...
────────────────────────────────────────────────────────────
10 mutants killed

════════════════════════════════════════════════════════════

"#]]);
}

#[forgetest_init]
fn mutation_result_cache_invalidates_when_tests_change(prj: _) {
    prj.add_source(
        "Calculator.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

contract Calculator {
    function add(uint256 a, uint256 b) public pure returns (uint256) {
        return a + b;
    }
}
"#,
    );

    prj.add_test(
        "Calculator.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

import "../src/Calculator.sol";

contract CalculatorTest {
    Calculator public calculator;

    function setUp() public {
        calculator = new Calculator();
    }

    function test_Add() public view {
        calculator.add(1, 2);
    }
}
"#,
    );

    let mut weak_cmd = prj.forge_command();
    let weak_stdout = weak_cmd
        .args(["test", "--mutate", "src/Calculator.sol", "--mutation-jobs", "1", "--json"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let weak_summary = mutation_summary(&weak_stdout);

    prj.add_test(
        "Calculator.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

import "../src/Calculator.sol";

contract CalculatorTest {
    Calculator public calculator;

    function setUp() public {
        calculator = new Calculator();
    }

    function test_Add() public view {
        assert(calculator.add(1, 2) == 3);
    }
}
"#,
    );

    let mut strong_cmd = prj.forge_command();
    let strong_stdout = strong_cmd
        .args(["test", "--mutate", "src/Calculator.sol", "--mutation-jobs", "1", "--json"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let strong_summary = mutation_summary(&strong_stdout);

    assert_eq!(weak_summary["total"], strong_summary["total"]);
    assert!(
        strong_summary["killed"].as_u64().unwrap() > weak_summary["killed"].as_u64().unwrap(),
        "expected changed tests to invalidate cached mutation results: weak={weak_summary}, strong={strong_summary}",
    );
}

#[forgetest_init]
fn mutation_result_cache_invalidates_when_match_test_changes(prj: _) {
    prj.add_source(
        "Calculator.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

contract Calculator {
    function add(uint256 a, uint256 b) public pure returns (uint256) {
        return a + b;
    }
}
"#,
    );

    prj.add_test(
        "Calculator.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

import "../src/Calculator.sol";

contract CalculatorTest {
    Calculator public calculator;

    function setUp() public {
        calculator = new Calculator();
    }

    function test_Weak() public view {
        calculator.add(1, 2);
    }

    function test_Strong() public view {
        assert(calculator.add(1, 2) == 3);
    }
}
"#,
    );

    let mut weak_cmd = prj.forge_command();
    let weak_stdout = weak_cmd
        .args([
            "test",
            "--mutate",
            "src/Calculator.sol",
            "--mutation-jobs",
            "1",
            "--match-test",
            "test_Weak",
            "--json",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let weak_summary = mutation_summary(&weak_stdout);

    let mut strong_cmd = prj.forge_command();
    let strong_stdout = strong_cmd
        .args([
            "test",
            "--mutate",
            "src/Calculator.sol",
            "--mutation-jobs",
            "1",
            "--match-test",
            "test_Strong",
            "--json",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let strong_summary = mutation_summary(&strong_stdout);

    assert_eq!(weak_summary["total"], strong_summary["total"]);
    assert!(
        strong_summary["killed"].as_u64().unwrap() > weak_summary["killed"].as_u64().unwrap(),
        "expected --match-test to invalidate cached mutation results: weak={weak_summary}, strong={strong_summary}",
    );
}

#[forgetest_init]
fn mutation_result_cache_invalidates_when_match_path_changes(prj: _) {
    prj.add_source(
        "Calculator.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

contract Calculator {
    function add(uint256 a, uint256 b) public pure returns (uint256) {
        return a + b;
    }
}
"#,
    );

    prj.add_test(
        "Weak.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

import "../src/Calculator.sol";

contract WeakTest {
    Calculator public calculator;

    function setUp() public {
        calculator = new Calculator();
    }

    function test_Weak() public view {
        calculator.add(1, 2);
    }
}
"#,
    );

    prj.add_test(
        "Strong.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

import "../src/Calculator.sol";

contract StrongTest {
    Calculator public calculator;

    function setUp() public {
        calculator = new Calculator();
    }

    function test_Strong() public view {
        assert(calculator.add(1, 2) == 3);
    }
}
"#,
    );

    let mut weak_cmd = prj.forge_command();
    let weak_stdout = weak_cmd
        .args([
            "test",
            "--mutate",
            "src/Calculator.sol",
            "--mutation-jobs",
            "1",
            "--match-path",
            "test/Weak.t.sol",
            "--json",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let weak_summary = mutation_summary(&weak_stdout);

    let mut strong_cmd = prj.forge_command();
    let strong_stdout = strong_cmd
        .args([
            "test",
            "--mutate",
            "src/Calculator.sol",
            "--mutation-jobs",
            "1",
            "--match-path",
            "test/Strong.t.sol",
            "--json",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let strong_summary = mutation_summary(&strong_stdout);

    assert_eq!(weak_summary["total"], strong_summary["total"]);
    assert!(
        strong_summary["killed"].as_u64().unwrap() > weak_summary["killed"].as_u64().unwrap(),
        "expected --match-path to invalidate cached mutation results: weak={weak_summary}, strong={strong_summary}",
    );
}

#[forgetest_init]
fn mutation_honors_match_path_at_compile_time(prj: _, cmd: _) {
    prj.add_source(
        "Foo.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

contract Foo {
    function add(uint256 a, uint256 b) public pure returns (uint256) {
        return a + b;
    }
}
"#,
    );

    prj.add_test(
        "FooSelected.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

import "../src/Foo.sol";

contract FooSelectedTest {
    Foo internal foo;

    function setUp() public {
        foo = new Foo();
    }

    function test_Add() public view {
        assert(foo.add(2, 3) == 5);
    }
}
"#,
    );

    prj.add_test(
        "FooBroken.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

import "../src/Foo.sol";

contract FooBrokenTest {
    function test_Broken() public pure {
        NonExistent x = NonExistent(0);
        x.doSomething();
    }
}
"#,
    );

    cmd.forge_fuse().args(["test", "--match-path", "test/FooSelected.t.sol"]).assert_success();

    cmd.forge_fuse().args([
        "test",
        "--mutate",
        "src/Foo.sol",
        "--match-path",
        "test/FooSelected.t.sol",
        "--mutation-jobs",
        "1",
        "--json",
    ]);

    let out = cmd.assert_success().get_output().stdout_lossy();
    let summary = mutation_summary(&out);

    let total = summary["total"].as_u64().unwrap_or(0);
    let invalid = summary["invalid"].as_u64().unwrap_or(u64::MAX);
    let killed = summary["killed"].as_u64().unwrap_or(0);
    let survived = summary["survived"].as_u64().unwrap_or(0);

    assert!(
        invalid < total,
        "filtered-out FooBroken.t.sol must not make every mutant Invalid; summary={summary}"
    );
    assert!(
        killed + survived >= 1,
        "expected at least one Killed/Survived mutant from arithmetic ops; summary={summary}"
    );
}

#[cfg(unix)]
#[forgetest_init]
fn mutation_uses_canonical_temp_root_for_filtered_sources(prj: _, cmd: _) {
    let temp_parent = tempfile::tempdir().unwrap();
    let real_temp = temp_parent.path().join("real");
    let aliased_temp = temp_parent.path().join("alias");
    fs::create_dir(&real_temp).unwrap();
    std::os::unix::fs::symlink(&real_temp, &aliased_temp).unwrap();
    assert_ne!(aliased_temp, dunce::canonicalize(&aliased_temp).unwrap());

    // Preserve the failing import chain: selected test -> root-style helper -> remapped dependency.
    let dependency_dir = prj.root().join("lib/local-dependency/src");
    fs::create_dir_all(&dependency_dir).unwrap();
    fs::write(
        dependency_dir.join("Dependency.sol"),
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

library Dependency {
    function expected() internal pure returns (uint256) {
        return 2;
    }
}
"#,
    )
    .unwrap();

    prj.update_config(|config| {
        config.remappings =
            vec![Remapping::from_str("dep/=lib/local-dependency/src/").unwrap().into()];
    });

    prj.add_source(
        "Target.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

contract Target {
    function addOne(uint256 value) public pure returns (uint256) {
        return value + 1;
    }
}
"#,
    );

    prj.add_test(
        "helpers/Helper.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

import {Dependency} from "dep/Dependency.sol";

library Helper {
    function expected() internal pure returns (uint256) {
        return Dependency.expected();
    }
}
"#,
    );

    prj.add_test(
        "Selected.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

import {Target} from "../src/Target.sol";
import {Helper} from "test/helpers/Helper.sol";

contract SelectedTest {
    function test_AddOne() public {
        Target target = new Target();
        assert(target.addOne(1) == Helper.expected());
    }
}
"#,
    );

    cmd.env("TMPDIR", &aliased_temp);
    let out = cmd
        .args([
            "test",
            "--mutate",
            "src/Target.sol",
            "--match-path",
            "test/Selected.t.sol",
            "--mutation-jobs",
            "1",
            "--json",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let summary = mutation_summary(&out);
    let total = summary["total"].as_u64().unwrap_or(0);
    let invalid = summary["invalid"].as_u64().unwrap_or(u64::MAX);
    let killed = summary["killed"].as_u64().unwrap_or(0);
    let survived = summary["survived"].as_u64().unwrap_or(0);

    assert!(total > 0, "expected mutation testing to generate mutants: summary={summary}");
    assert!(
        invalid < total,
        "aliased temp root must not make every mutant Invalid: summary={summary}"
    );
    assert!(
        killed + survived > 0,
        "expected at least one Killed/Survived mutant: summary={summary}"
    );
    assert!(
        fs::read_dir(&real_temp).unwrap().all(|entry| !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("forge_mutation_")),
        "mutation workspaces should be removed after the run"
    );
}

#[forgetest_init]
fn mutation_compiles_dynamic_linking_artifacts_for_selected_tests(prj: _, cmd: _) {
    prj.add_source(
        "Target.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

contract Target {
    function add(uint256 a, uint256 b) public pure returns (uint256) {
        return a + b;
    }
}
"#,
    );

    prj.add_test(
        "helpers/LinkedHelper.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

library LinkedHelper {
    function adjust(uint256 value) public pure returns (uint256) {
        return value + 1;
    }
}
"#,
    );

    prj.add_test(
        "BaseLinked.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

import "../src/Target.sol";
import "./helpers/LinkedHelper.sol";

contract BaseLinkedTest {
    Target internal target;
    uint256 internal helperValue;

    function setUp() public {
        target = new Target();
        helperValue = LinkedHelper.adjust(1);
    }
}
"#,
    );

    prj.add_test(
        "SelectedLinked.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

import "./BaseLinked.t.sol";

contract SelectedLinkedTest is BaseLinkedTest {
    function test_AddsHelperValue() public view {
        assert(target.add(helperValue, 1) == 3);
    }
}
"#,
    );

    let out = cmd
        .args([
            "test",
            "--mutate",
            "src/Target.sol",
            "--match-contract",
            "SelectedLinkedTest",
            "--mutation-jobs",
            "1",
            "--json",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let summary = mutation_summary(&out);

    let total = summary["total"].as_u64().unwrap_or(0);
    let invalid = summary["invalid"].as_u64().unwrap_or(u64::MAX);
    let killed = summary["killed"].as_u64().unwrap_or(0);
    let survived = summary["survived"].as_u64().unwrap_or(0);

    assert!(total > 0, "expected mutation testing to generate mutants: summary={summary}");
    assert!(
        invalid < total,
        "dynamic-linking helper artifacts should compile inside mutant workspaces: summary={summary}"
    );
    assert!(
        killed + survived >= 1,
        "expected at least one Killed/Survived mutant from arithmetic ops; summary={summary}"
    );
}

#[forgetest_init]
fn mutation_workspace_copies_include_paths(prj: _, cmd: _) {
    let include_dir = prj.root().join("include");
    fs::create_dir_all(&include_dir).unwrap();
    fs::write(
        include_dir.join("Shared.sol"),
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

library Shared {
    function value() internal pure returns (uint256) {
        return 1;
    }
}
"#,
    )
    .unwrap();

    prj.update_config(|config| {
        config.include_paths = vec![include_dir.clone()];
    });

    prj.add_source(
        "UsesShared.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

import "Shared.sol";

contract UsesShared {
    function value() public pure returns (uint256) {
        return Shared.value() + 1;
    }
}
"#,
    );

    prj.add_test(
        "UsesShared.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

import "../src/UsesShared.sol";

contract UsesSharedTest {
    function test_Value() public {
        UsesShared usesShared = new UsesShared();
        assert(usesShared.value() == 2);
    }
}
"#,
    );

    let out = cmd
        .args(["test", "--mutate", "src/UsesShared.sol", "--mutation-jobs", "1", "--json"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let summary = mutation_summary(&out);
    let total = summary["total"].as_u64().unwrap_or(0);
    let invalid = summary["invalid"].as_u64().unwrap_or(u64::MAX);

    assert!(total > 0, "expected mutation testing to generate mutants: summary={summary}");
    assert!(
        invalid < total,
        "include_paths imports should compile inside mutant workspaces: summary={summary}"
    );
}

#[forgetest_init]
fn mutation_workspace_preserves_external_read_only_remappings(prj: _, cmd: _) {
    let shared_dir = prj.root().parent().unwrap().join("shared-solidity");
    fs::create_dir_all(&shared_dir).unwrap();
    fs::write(
        shared_dir.join("Shared.sol"),
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

library Shared {
    function value() internal pure returns (uint256) {
        return 1;
    }
}
"#,
    )
    .unwrap();

    prj.update_config(|config| {
        config.allow_paths = vec!["../shared-solidity".into()];
        config.remappings =
            vec![Remapping::from_str("shared/=../shared-solidity/").unwrap().into()];
    });

    prj.add_source(
        "UsesShared.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

import "shared/Shared.sol";

contract UsesShared {
    function value() public pure returns (uint256) {
        return Shared.value() + 1;
    }
}
"#,
    );

    prj.add_test(
        "UsesShared.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

import "../src/UsesShared.sol";

contract UsesSharedTest {
    function test_Value() public {
        UsesShared usesShared = new UsesShared();
        assert(usesShared.value() == 2);
    }
}
"#,
    );

    let out = cmd
        .args(["test", "--mutate", "src/UsesShared.sol", "--mutation-jobs", "1", "--json"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let summary = mutation_summary(&out);
    let total = summary["total"].as_u64().unwrap_or(0);
    let invalid = summary["invalid"].as_u64().unwrap_or(u64::MAX);

    assert!(total > 0, "expected mutation testing to generate mutants: summary={summary}");
    assert!(
        invalid < total,
        "external read-only remapping should compile inside mutant workspaces: summary={summary}"
    );
}

// Test require/assert mutation for security-critical patterns
#[forgetest_init]
fn mutation_testing_require_mutator(prj: _, cmd: _) {
    fs::write(
        prj.root().join("foundry.toml"),
        "[mutation]\nexclude_operators = [\"function-body\"]\n",
    )
    .unwrap();
    // A contract with security-critical require checks (access control, input validation)
    prj.add_source(
        "Vault.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

contract Vault {
    address public owner;
    mapping(address => uint256) public balances;
    bool public paused;

    constructor() {
        owner = msg.sender;
    }

    modifier onlyOwner() {
        require(msg.sender == owner, "Not owner");
        _;
    }

    function deposit() public payable {
        require(!paused, "Contract paused");
        require(msg.value > 0, "Must send ETH");
        balances[msg.sender] += msg.value;
    }

    function withdraw(uint256 amount) public {
        require(!paused, "Contract paused");
        require(balances[msg.sender] >= amount, "Insufficient balance");
        balances[msg.sender] -= amount;
        payable(msg.sender).transfer(amount);
    }

    function pause() public onlyOwner {
        paused = true;
    }

    function unpause() public onlyOwner {
        paused = false;
    }
}
"#,
    );

    prj.add_test(
        "Vault.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

import {TestBase} from "forge-std/Base.sol";
import {StdAssertions} from "forge-std/StdAssertions.sol";
import "../src/Vault.sol";

contract VaultTest is TestBase, StdAssertions {
    Vault public vault;

    function setUp() public {
        vault = new Vault();
    }

    // === DEPOSIT TESTS ===

    function test_DepositRequiresValue() public {
        vm.expectRevert("Must send ETH");
        vault.deposit();
    }

    function test_DepositWithValue() public {
        vault.deposit{value: 1 ether}();
        assertEq(vault.balances(address(this)), 1 ether);
    }

    function test_DepositWhenPausedReverts() public {
        vault.pause();
        vm.expectRevert("Contract paused");
        vault.deposit{value: 1 ether}();
    }

    // === WITHDRAW TESTS ===

    function test_WithdrawRequiresBalance() public {
        vm.expectRevert("Insufficient balance");
        vault.withdraw(1 ether);
    }

    function test_WithdrawExactBalance() public {
        // Kills >= -> > and >= -> != mutations
        vault.deposit{value: 1 ether}();
        vault.withdraw(1 ether);
        assertEq(vault.balances(address(this)), 0);
    }

    function test_WithdrawPartialBalance() public {
        vault.deposit{value: 1 ether}();
        vault.withdraw(0.5 ether);
        assertEq(vault.balances(address(this)), 0.5 ether);
    }

    function test_WithdrawWhenPausedReverts() public {
        vault.deposit{value: 1 ether}();
        vault.pause();
        vm.expectRevert("Contract paused");
        vault.withdraw(0.5 ether);
    }

    // === PAUSE/UNPAUSE TESTS ===

    function test_OnlyOwnerCanPause() public {
        vault.pause();
        assertTrue(vault.paused());
    }

    function test_NonOwnerCannotPause() public {
        vm.prank(address(1));
        vm.expectRevert("Not owner");
        vault.pause();
    }

    function test_OnlyOwnerCanUnpause() public {
        vault.pause();
        vault.unpause();
        assertFalse(vault.paused());
    }

    function test_NonOwnerCannotUnpause() public {
        vault.pause();
        vm.prank(address(1));
        vm.expectRevert("Not owner");
        vault.unpause();
    }

    function test_UnpauseAllowsDeposit() public {
        vault.pause();
        vault.unpause();
        vault.deposit{value: 1 ether}();
        assertEq(vault.balances(address(this)), 1 ether);
    }

    // Kills >= mutation on address comparison
    function test_HigherAddressCannotPause() public {
        vm.prank(address(type(uint160).max));
        vm.expectRevert("Not owner");
        vault.pause();
    }

    receive() external payable {}
}
"#,
    );

    // The gas-distinct msg.value > 0 -> msg.value != 0 mutant remains.
    cmd.args(["test", "--mutate", "src/Vault.sol", "--mutation-jobs", "2"]);
    cmd.assert_success().stdout_eq(str![[r#"
...
Running mutation tests with 2 parallel workers...
...
════════════════════════════════════════════════════════════
MUTATION TESTING RESULTS
════════════════════════════════════════════════════════════

╭──────────┬───────────┬────────────╮
│ Status   ┆ # Mutants ┆ % of Total │
╞══════════╪═══════════╪════════════╡
│ Survived ┆ 3         ┆ 5.7%       │
├╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌╌┤
│ Killed   ┆ 50        ┆ 94.3%      │
├╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌╌┤
│ Invalid  ┆ 0         ┆ 0.0%       │
├╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌┼╌╌╌╌╌╌╌╌╌╌╌╌┤
│ Skipped  ┆ 0         ┆ 0.0%       │
╰──────────┴───────────┴────────────╯
...
Mutation Score: 94.3% (50/53 mutants killed); [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn mutation_testing_assembly_code(prj: _, cmd: _) {
    prj.add_source(
        "AsmMath.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

library AsmMath {
    function add(uint256 a, uint256 b) internal pure returns (uint256 result) {
        assembly {
            result := add(a, b)
        }
    }

    function sub(uint256 a, uint256 b) internal pure returns (uint256 result) {
        assembly {
            result := sub(a, b)
        }
    }
}
"#,
    );

    prj.add_test(
        "AsmMath.t.sol",
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

import "../src/AsmMath.sol";

contract AsmMathTest {
    using AsmMath for uint256;

    function test_Add() public pure {
        assert(uint256(2).add(3) == 5);
        assert(uint256(0).add(0) == 0);
    }

    function test_Sub() public pure {
        assert(uint256(5).sub(3) == 2);
    }
}
"#,
    );

    cmd.args(["test", "--mutate", "src/AsmMath.sol", "--mutation-jobs", "1"]);
    cmd.assert_success().stdout_eq(str![[r#"
...
Running mutation tests with 1 parallel workers...
...
════════════════════════════════════════════════════════════
MUTATION TESTING RESULTS
════════════════════════════════════════════════════════════
...
"#]]);
}

// Mutants on nested and shared spans must give the same results for every worker count and
// schedule.
#[forgetest]
fn mutation_testing_results_do_not_depend_on_worker_count(prj: _, cmd: _) {
    prj.add_source(
        "Nested.sol",
        r#"
contract Nested {
    function mix(uint256 a, uint256 b) public pure returns (uint256) {
        return (a + b) * b;
    }
}
"#,
    );
    prj.add_test(
        "Nested.t.sol",
        r#"
import "../src/Nested.sol";

contract NestedTest {
    Nested private nested = new Nested();

    function testWeak() public view {
        assert(nested.mix(2, 2) > 0);
    }
}
"#,
    );

    let mut run = |jobs: &str| {
        let output = cmd
            .forge_fuse()
            .args(["test", "--mutate", "src/Nested.sol", "--mutation-jobs", jobs, "--json"])
            .assert_success()
            .get_output()
            .stdout_lossy();
        let mut result = serde_json::from_str::<serde_json::Value>(output.trim()).unwrap();
        result["summary"].as_object_mut().unwrap().remove("duration_secs");
        result
    };
    let serial = run("1");
    assert!(serial["summary"]["survived"].as_u64().unwrap() > 0, "{serial}");
    for jobs in ["4", "8"] {
        // Each worker count must execute the mutants again.
        fs::remove_dir_all(prj.root().join("cache")).unwrap();
        assert_eq!(run(jobs), serial);
    }
}

// Mutant paths must be relative to the project root, also if a parent directory of the project
// has a well-known name such as `src`.
#[forgetest]
fn mutation_paths_are_relative_to_project_root(prj: _, cmd: _) {
    let root = prj.root().join("src/project");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("test")).unwrap();
    fs::write(root.join("foundry.toml"), "[profile.default]\n").unwrap();
    fs::write(
        root.join("src/Counter.sol"),
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

contract Counter {
    uint256 public number;

    function increment() public {
        number++;
    }
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("test/Counter.t.sol"),
        r#"
// SPDX-License-Identifier: MIT
pragma solidity ^0.8.13;

import "../src/Counter.sol";

contract CounterTest {
    function test_Increment() public {
        Counter counter = new Counter();
        counter.increment();
        assert(counter.number() == 1);
    }
}
"#,
    )
    .unwrap();

    cmd.current_dir(&root)
        .args(["test", "--mutate", "src/Counter.sol", "--mutation-jobs", "1", "--json"])
        .assert_success()
        .stdout_eq(str![[r#"
{"summary":{"total":5,"killed":4,"survived":1,"invalid":0,"skipped":0,"timed_out":0,"mutation_score":80.0,"duration_secs":[..]},"survived_mutants":{"src/Counter.sol":[{"line":9,"column":9,"original":"number++","mutant":"++number"}]}}

"#]]);
}

// `copy_project` links `lib` into each mutant workspace. A mutant of a dependency source must be
// written into the workspace, not through the link into the real dependency.
#[forgetest_init]
fn mutation_keeps_linked_dependency_sources_unchanged(prj: _, cmd: _) {
    let source = r#"pragma solidity ^0.8.13;

contract Arithmetic {
    function bucket(uint256 value) external pure returns (uint256) {
        if (value < 10) return 1;
        if (value < 100) return 2;
        return 3;
    }
}
"#;
    let dependency = prj.root().join("lib/bucket/Arithmetic.sol");
    fs::create_dir_all(dependency.parent().unwrap()).unwrap();
    fs::write(&dependency, source).unwrap();
    prj.update_config(|config| {
        config.remappings = vec![Remapping::from_str("bucket/=lib/bucket/").unwrap().into()];
    });
    prj.add_test(
        "Arithmetic.t.sol",
        r#"
pragma solidity ^0.8.13;

import {Arithmetic} from "bucket/Arithmetic.sol";

contract ArithmeticTest {
    Arithmetic private arithmetic = new Arithmetic();

    function testSmallValue() public view {
        assert(arithmetic.bucket(1) == 1);
    }
}
"#,
    );

    let output = cmd
        .args(["test", "--mutate", "lib/bucket/Arithmetic.sol", "--mutation-jobs", "4", "--json"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let summary = mutation_summary(&output);
    assert_eq!(summary["invalid"], 0, "{summary}");
    assert!(summary["survived"].as_u64().unwrap() > 0, "{summary}");
    assert_eq!(fs::read_to_string(&dependency).unwrap(), source);
}

// Direct imports and aliases at any depth must see the same mutant. Unused dangling links must
// not make mutants invalid.
#[cfg(unix)]
#[forgetest_init]
fn mutation_keeps_links_in_dependency_sources(prj: _, cmd: _) {
    let dependency = prj.root().join("lib/bucket");
    fs::create_dir_all(&dependency).unwrap();
    fs::write(
        dependency.join("Arithmetic.sol"),
        r#"pragma solidity ^0.8.13;

contract Arithmetic {
    function bucket(uint256 value) external pure returns (bool) {
        return value < 10;
    }
}
"#,
    )
    .unwrap();
    std::os::unix::fs::symlink("Arithmetic.sol", dependency.join("Alias.sol")).unwrap();
    fs::create_dir(dependency.join("nested")).unwrap();
    std::os::unix::fs::symlink("../Arithmetic.sol", dependency.join("nested/Alias.sol")).unwrap();
    std::os::unix::fs::symlink("nonexistent", dependency.join("unused")).unwrap();
    prj.update_config(|config| {
        config.remappings = vec![Remapping::from_str("bucket/=lib/bucket/").unwrap().into()];
    });
    for import in ["Arithmetic.sol", "Alias.sol", "nested/Alias.sol"] {
        prj.add_test(
            "Arithmetic.t.sol",
            &r#"
pragma solidity ^0.8.13;

import {Arithmetic} from "bucket/IMPORT";

contract ArithmeticTest {
    Arithmetic private arithmetic = new Arithmetic();

    function testBoundary() public view {
        assert(arithmetic.bucket(9));
        assert(!arithmetic.bucket(10));
        assert(!arithmetic.bucket(11));
    }
}
"#
            .replace("IMPORT", import),
        );

        cmd.forge_fuse()
            .args(["test", "--mutate", "lib/bucket/Arithmetic.sol", "--json"])
            .assert_json_stdout(str![[r#"
{
  "summary": {
    "total": 7,
    "killed": 7,
    "survived": 0,
    "invalid": 0,
    "skipped": 0,
    "timed_out": 0,
    "mutation_score": 100.0,
    "duration_secs": "{...}"
  },
  "survived_mutants": {}
}
"#]]);
    }
}

// Relative links outside the project must still resolve after isolating a dependency.
#[cfg(unix)]
#[forgetest_init]
fn mutation_keeps_external_relative_dependency_links(prj: _, cmd: _) {
    let shared = tempfile::tempdir_in(prj.root().parent().unwrap()).unwrap();
    let mutation_tmp = shared.path().join("mutants");
    fs::create_dir(&mutation_tmp).unwrap();
    cmd.env("TMPDIR", &mutation_tmp);
    fs::write(
        shared.path().join("Helper.sol"),
        "pragma solidity ^0.8.13; uint256 constant LIMIT = 10;",
    )
    .unwrap();
    let dependency = prj.root().join("lib/bucket");
    fs::create_dir_all(&dependency).unwrap();
    let source = r#"pragma solidity ^0.8.13;
import {LIMIT} from "./Helper.sol";

contract Arithmetic {
    function bucket(uint256 value) external pure returns (bool) {
        return value < LIMIT;
    }
}
"#;
    fs::write(dependency.join("Arithmetic.sol"), source).unwrap();
    let helper = Path::new("../../../").join(shared.path().file_name().unwrap()).join("Helper.sol");
    std::os::unix::fs::symlink(&helper, dependency.join("Helper.sol")).unwrap();
    prj.update_config(|config| {
        config.allow_paths = vec![shared.path().to_path_buf()];
    });
    prj.add_test(
        "Arithmetic.t.sol",
        r#"
pragma solidity ^0.8.13;
import {Arithmetic} from "../lib/bucket/Arithmetic.sol";

contract ArithmeticTest {
    Arithmetic private arithmetic = new Arithmetic();

    function testBoundary() public view {
        assert(arithmetic.bucket(9));
        assert(!arithmetic.bucket(10));
        assert(!arithmetic.bucket(11));
    }
}
"#,
    );

    cmd.args(["test", "--mutate", "lib/bucket/Arithmetic.sol", "--json"]).assert_json_stdout(str![
        [r#"
{
  "summary": {
    "total": 7,
    "killed": 7,
    "survived": 0,
    "invalid": 0,
    "skipped": 0,
    "timed_out": 0,
    "mutation_score": 100.0,
    "duration_secs": "{...}"
  },
  "survived_mutants": {}
}
"#]
    ]);
    assert_eq!(fs::read_link(dependency.join("Helper.sol")).unwrap(), helper);
    assert_eq!(fs::read_to_string(dependency.join("Arithmetic.sol")).unwrap(), source);
}

// A per-mutant timeout must not turn a run-limited invariant campaign into a time-based one.
#[forgetest]
fn mutation_timeout_keeps_invariant_run_limit(prj: _, cmd: _) {
    prj.add_source(
        "Counter.sol",
        r#"
pragma solidity ^0.8.13;

contract Counter {
    uint256 public number;

    function increment() public {
        number = number + 1;
    }
}
"#,
    );
    prj.add_test(
        "Counter.t.sol",
        r#"
pragma solidity ^0.8.13;

import "../src/Counter.sol";

contract Handler {
    Counter public counter;
    uint256 public calls;

    constructor(Counter counter_) {
        counter = counter_;
    }

    function increment() public {
        counter.increment();
        calls++;
    }
}

contract CounterInvariantTest {
    Counter counter;
    Handler handler;

    function setUp() public {
        counter = new Counter();
        handler = new Handler(counter);
    }

    function targetContracts() public view returns (address[] memory targets) {
        targets = new address[](1);
        targets[0] = address(handler);
    }

    /// forge-config: default.invariant.runs = 4
    /// forge-config: default.invariant.depth = 4
    /// forge-config: default.invariant.shrink_run_limit = 0
    function invariant_countsCalls() public view {
        require(counter.number() == handler.calls(), "count mismatch");
    }
}
"#,
    );

    let mut run = |args: &[&str]| {
        let _ = fs::remove_dir_all(prj.root().join("cache"));
        let output = cmd
            .forge_fuse()
            .args(["test", "--mutate", "src/Counter.sol", "--mutation-jobs", "4", "--json"])
            .args(args)
            .assert_success()
            .get_output()
            .stdout_lossy();
        let mut summary = mutation_summary(&output);
        summary.as_object_mut().unwrap().remove("duration_secs");
        summary
    };
    let unbounded = run(&[]);
    assert_eq!(
        unbounded,
        serde_json::json!({
            "total": 11,
            "killed": 10,
            "survived": 1,
            "invalid": 0,
            "skipped": 0,
            "timed_out": 0,
            "mutation_score": 90.9090909090909,
        })
    );
    assert_eq!(run(&["--mutation-timeout", "5"]), unbounded);
}

#[forgetest]
fn snapshot_mutate_preserves_baseline(prj: _, cmd: _) {
    prj.add_source(
        "Counter.sol",
        r#"
contract Counter {
    function inc(uint256 x) public pure returns (uint256) {
        return x + 1;
    }
}
"#,
    );
    prj.add_test(
        "Counter.t.sol",
        r#"
import "../src/Counter.sol";

contract CounterTest {
    function testInc() public {
        assert(new Counter().inc(1) == 2);
    }
}
"#,
    );
    let path = prj.root().join(".gas-snapshot");
    let baseline = b"CounterTest:testInc() (gas: 98765)";
    fs::write(&path, baseline).unwrap();

    cmd.args(["snapshot", "--mutate", "src/Counter.sol", "--mutation-jobs", "1"]).assert_success();
    assert_eq!(fs::read(path).unwrap(), baseline);

    for flag in ["--check", "--diff"] {
        cmd.forge_fuse().args(["snapshot", "--mutate", "src/Counter.sol", flag]).assert_code(2);
    }
}
