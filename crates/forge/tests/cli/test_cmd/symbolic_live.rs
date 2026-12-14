use super::symbolic_helpers::json_test_result;
use foundry_config::InvariantDepthMode;
use foundry_test_utils::forgetest_init;

// Two wide arithmetic gates keep this regression outside ordinary random input coverage.
// The second gate is only visible after replaying a candidate for the first gate.
pub const TWO_STEP: &str = r#"
import "forge-std/Test.sol";

contract LiveTarget {
    uint256 public stage;

    function step(uint256 x, uint256 y) external {
        unchecked {
            if (stage == 0 && x * 3 + y * 5 == 0xdeadbeef123456789abcdef01234567890) {
                stage = 1;
            } else if (stage == 1 && x * 3 + y * 5 == 0xabcdef019876543210fedcba9876543210) {
                stage = 2;
            }
        }
    }
}

contract LiveTwoStep is Test {
    LiveTarget target;

    function setUp() public {
        target = new LiveTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    function invariant_a() public pure { }

    function invariant_z() public view {
        assertLt(target.stage(), 2);
    }
}
"#;

#[forgetest_init]
fn symbolic_live_two_step(prj: _, cmd: _) {
    prj.add_test("LiveTwoStep.t.sol", TWO_STEP);
    prj.update_config(|config| {
        config.invariant.runs = 1_000;
        config.invariant.depth = 2;
        config.invariant.dictionary.dictionary_weight = 0;
        config.symbolic.timeout = Some(10);
    });
    let output = cmd
        .args(["test", "--json", "--threads", "1", "--fuzz-seed", "0x1234"])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "invariant_a()");
    assert!(result.get("symbolic_live").is_none());

    prj.update_config(|config| {
        config.invariant.runs = u32::MAX;
        config.invariant.timeout = Some(10);
    });
    let output = cmd
        .forge_fuse()
        .args(["test", "--symbolic-live", "--json", "--threads", "1", "--fuzz-seed", "0x1234"])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "invariant_a()");
    assert_eq!(result["status"], "Failure", "{result}");
    assert!(result["symbolic"].is_null());
    assert!(result["symbolic_live"]["scheduled"].as_u64().unwrap() >= 2, "{result}");
    let failures = result["invariant_failures"].as_array().unwrap();
    assert_eq!(failures.len(), 1, "{result}");
    assert_eq!(failures[0]["name"], "invariant_z");
    assert_eq!(failures[0]["counterexample"]["Sequence"][1].as_array().unwrap().len(), 2);
    // Persisted failures must replay through the ordinary invariant path without the worker.
    prj.update_config(|config| config.invariant.runs = 0);
    let output = cmd
        .forge_fuse()
        .args(["test", "--json", "--threads", "1"])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let replayed = json_test_result(&output, "invariant_a()");
    assert!(replayed.get("symbolic_live").is_none());
    assert_eq!(replayed["invariant_failures"][0]["name"], "invariant_z");
}

// Calls carry warps and rolls once delays are configured; the worker applies them concretely
// instead of rejecting the frontier.
#[forgetest_init]
fn symbolic_live_solves_delayed_calls(prj: _, cmd: _) {
    prj.add_test("LiveTwoStep.t.sol", TWO_STEP);
    prj.update_config(|config| {
        config.invariant.runs = u32::MAX;
        config.invariant.timeout = Some(10);
        config.invariant.depth = 2;
        config.invariant.max_time_delay = Some(3600);
        config.invariant.max_block_delay = Some(300);
        config.invariant.dictionary.dictionary_weight = 0;
        config.symbolic.live = true;
        config.symbolic.timeout = Some(10);
    });
    let output = cmd
        .args(["test", "--json", "--threads", "1", "--fuzz-seed", "0x1234"])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "invariant_a()");
    assert_eq!(result["invariant_failures"][0]["name"], "invariant_z", "{result}");
    assert!(result["symbolic_live"]["scheduled"].as_u64().unwrap() >= 2, "{result}");
    assert!(result["symbolic_live"]["solver_queries"].as_u64().unwrap() > 0, "{result}");
}

#[forgetest_init]
fn symbolic_live_parallel_random_depth(prj: _, cmd: _) {
    prj.add_test("LiveTwoStep.t.sol", TWO_STEP);
    prj.update_config(|config| {
        config.invariant.runs = u32::MAX;
        config.invariant.timeout = Some(10);
        config.invariant.depth = 2;
        config.invariant.min_depth = 1;
        config.invariant.depth_mode = InvariantDepthMode::Random;
        config.invariant.check_interval = 2;
        config.invariant.dictionary.dictionary_weight = 0;
        config.symbolic.live = true;
        config.symbolic.timeout = Some(10);
    });
    let output = cmd
        .args(["test", "--json", "--threads", "2", "--fuzz-seed", "0x1234"])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "invariant_a()");
    assert_eq!(result["invariant_failures"][0]["name"], "invariant_z");
    assert_eq!(
        result["invariant_failures"][0]["counterexample"]["Sequence"][1].as_array().unwrap().len(),
        2
    );
    assert!(result["symbolic_live"]["scheduled"].as_u64().unwrap() >= 2);
}

#[forgetest_init]
fn symbolic_live_one_second_budget(prj: _, cmd: _) {
    prj.add_test("LiveTwoStep.t.sol", TWO_STEP);
    prj.update_config(|config| {
        config.invariant.runs = u32::MAX;
        config.invariant.timeout = Some(3);
        config.invariant.depth = 2;
        config.invariant.dictionary.dictionary_weight = 0;
        config.symbolic.live = true;
        config.symbolic.timeout = Some(1);
    });
    let output = cmd
        .args(["test", "--json", "--threads", "1", "--fuzz-seed", "0x1234"])
        .assert()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "invariant_a()");
    assert!(result["symbolic_live"]["solver_queries"].as_u64().unwrap() > 0, "{result}");
}

// Many handlers add dispatcher comparisons whose other side fuzzing already reaches. They must
// not crowd the gates out of the worker's backlog.
#[forgetest_init]
fn symbolic_live_wide_target(prj: _, cmd: _) {
    let handlers = (0..24)
        .map(|i| {
            format!(
                "    function f{i}(uint256 a) external {{ if (a % {} == {i}) counter += 1; }}\n",
                i + 7
            )
        })
        .collect::<String>();
    let source = TWO_STEP.replacen(
        "    uint256 public stage;\n",
        &format!("    uint256 public stage;\n    uint256 public counter;\n{handlers}"),
        1,
    );
    prj.add_test("LiveWide.t.sol", &source);
    prj.update_config(|config| {
        config.invariant.runs = u32::MAX;
        config.invariant.timeout = Some(10);
        config.invariant.depth = 100;
        config.invariant.dictionary.dictionary_weight = 0;
        config.symbolic.live = true;
        config.symbolic.timeout = Some(10);
    });
    let output = cmd
        .args(["test", "--json", "--threads", "1", "--fuzz-seed", "0x1234"])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "invariant_a()");
    assert_eq!(result["invariant_failures"][0]["name"], "invariant_z", "{result}");
    assert!(result["symbolic_live"]["scheduled"].as_u64().unwrap() >= 2, "{result}");
}

// One equality guards every stage through a stored secret, so each later attempt must run from
// the state left by the previous solve even though both sides of the site were already reached.
// Random depths end some runs right after a solve, so resumed runs must also retry the gate.
#[forgetest_init]
fn symbolic_live_retries_shared_gate(prj: _, cmd: _) {
    let source = TWO_STEP
        .replacen(
            "    uint256 public stage;\n",
            "    uint256 public stage;
    uint256[3] secrets = [
        uint256(0xdeadbeef123456789abcdef01234567890),
        0xabcdef019876543210fedcba9876543210,
        0x1234567890abcdef1234567890abcdef12
    ];
",
            1,
        )
        .replacen(
            "            if (stage == 0 && x * 3 + y * 5 == 0xdeadbeef123456789abcdef01234567890) {
                stage = 1;
            } else if (stage == 1 && x * 3 + y * 5 == 0xabcdef019876543210fedcba9876543210) {
                stage = 2;
            }
",
            "            if (stage < 3 && x * 3 + y * 5 == secrets[stage]) stage++;\n",
            1,
        )
        .replacen("assertLt(target.stage(), 2)", "assertLt(target.stage(), 3)", 1);
    assert!(source.contains("stage++") && source.contains("stage(), 3"));
    prj.add_test("LiveSharedGate.t.sol", &source);
    prj.update_config(|config| {
        config.invariant.runs = u32::MAX;
        config.invariant.timeout = Some(10);
        config.invariant.depth = 3;
        config.invariant.min_depth = 1;
        config.invariant.depth_mode = InvariantDepthMode::Random;
        config.invariant.dictionary.dictionary_weight = 0;
        config.symbolic.live = true;
        config.symbolic.timeout = Some(10);
    });
    let output = cmd
        .args(["test", "--json", "--threads", "1", "--fuzz-seed", "0x1234"])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "invariant_a()");
    assert_eq!(result["invariant_failures"][0]["name"], "invariant_z", "{result}");
    assert_eq!(
        result["invariant_failures"][0]["counterexample"]["Sequence"][1].as_array().unwrap().len(),
        3,
        "{result}"
    );
}

// The frontier's model reads an unloaded mapping slot, and the campaign-wide query cap must still
// hold, as the zero storage preference only applies to counterexamples.
#[forgetest_init]
fn symbolic_live_query_cap_counts_storage_preference(prj: _, cmd: _) {
    prj.add_test(
        "LiveStoragePreference.t.sol",
        r#"
import "forge-std/Test.sol";

contract LiveStorageTarget {
    mapping(uint256 => uint256) values;
    uint256 public stage;

    function step(uint256 key, uint256 x, uint256 y) external {
        unchecked {
            if (stage == 0 && values[key] + 3 * x + 5 * y == 0xdeadbeef123456789abcdef01234567890) {
                if (y == 0) stage = 1;
                else if (y == 1) stage = 2;
                else if (y == 2) stage = 3;
                else stage = 4;
            }
        }
    }
}

contract LiveStoragePreference is Test {
    LiveStorageTarget target;

    function setUp() public {
        target = new LiveStorageTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    function invariant_stage() public view { }
}
"#,
    );
    prj.update_config(|config| {
        config.invariant.depth = 2;
        config.symbolic.max_solver_queries = 18;
    });

    let output = cmd
        .args(["test", "--symbolic-live", "--json", "--threads", "1", "--fuzz-seed", "0x1234"])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "invariant_stage()");
    let queries = result["symbolic_live"]["solver_queries"].as_u64().unwrap();
    assert!(queries <= 18, "{result}");
}
