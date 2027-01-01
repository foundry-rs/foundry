//! Symbolic CLI tests that run without z3.
//!
//! CI excludes the `test_cmd::symbolic*` modules on targets without z3, so keep tests that need no
//! solver here to keep running them there.

use super::{
    symbolic_helpers::{assert_symbolic_witness, json_test_result, symbolic_contract},
    symbolic_live::TWO_STEP,
};
use alloy_primitives::{hex, keccak256};
use foundry_test_utils::{forgetest_init, util::OutputExt};

#[cfg(unix)]
use std::{
    os::unix::fs::PermissionsExt,
    process::Command,
    time::{Duration, Instant},
};

#[forgetest_init]
fn symbolic_live_frontier_and_time_budgets(prj: _, cmd: _) {
    prj.add_test("LiveTwoStep.t.sol", TWO_STEP);
    for (frontiers, queries, timeout) in [(0, 100, 10), (100, 100, 0), (100, 0, 10), (1, 1, 10)] {
        prj.update_config(|config| {
            config.invariant.runs = 100;
            config.invariant.depth = 2;
            config.invariant.dictionary.dictionary_weight = 0;
            config.symbolic.frontier_limit = frontiers;
            config.symbolic.max_solver_queries = queries;
            config.symbolic.timeout = Some(timeout);
        });
        cmd.forge_fuse().env("FOUNDRY_SYMBOLIC_LIVE", "true");
        let output = cmd
            .args(["test", "--json", "--threads", "1", "--fuzz-seed", "0x1234"])
            .assert_success()
            .get_output()
            .stdout
            .clone();
        let result = json_test_result(&output, "invariant_a()");
        let stats = &result["symbolic_live"];
        assert!(stats["submitted"].as_u64().unwrap() <= frontiers as u64);
        assert!(stats["solver_queries"].as_u64().unwrap() <= queries as u64);
        if frontiers == 0 || queries == 0 || timeout == 0 {
            assert_eq!(stats["completed"], 0);
            assert_eq!(stats["scheduled"], 0);
        }
    }
}

#[cfg(unix)]
#[forgetest_init]
fn symbolic_live_bounds_solver_version_probe(prj: _, cmd: _) {
    let solver = prj.root().join("slow-version-solver");
    std::fs::write(
        &solver,
        r#"#!/bin/sh
echo $$ > "$0.pid"
exec sleep 10
"#,
    )
    .unwrap();
    std::fs::set_permissions(&solver, std::fs::Permissions::from_mode(0o755)).unwrap();
    prj.add_test("LiveTwoStep.t.sol", TWO_STEP);
    prj.update_config(|config| {
        config.invariant.runs = u32::MAX;
        config.invariant.timeout = Some(2);
        config.invariant.depth = 2;
        config.symbolic.live = true;
        config.symbolic.timeout = Some(2);
        config.symbolic.frontier_limit = 1;
        config.symbolic.solver_command = Some(solver.display().to_string());
    });
    // Keep compiler installation and compilation outside the shutdown measurement.
    cmd.arg("build").assert_success();
    let started = Instant::now();
    let output = cmd
        .forge_fuse()
        .args(["test", "--json", "--threads", "1", "--fuzz-seed", "0x1234"])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    assert!(started.elapsed() < Duration::from_secs(5), "worker shutdown exceeded its budget");
    let result = json_test_result(&output, "invariant_a()");
    assert_eq!(result["symbolic_live"]["completed"], 1);
    assert_eq!(result["symbolic_live"]["scheduled"], 0);
    let pid = std::fs::read_to_string(solver.with_extension("pid")).unwrap();
    assert!(
        !Command::new("kill").args(["-0", pid.trim()]).output().unwrap().status.success(),
        "solver version probe survived campaign shutdown"
    );
}

#[cfg(unix)]
#[forgetest_init]
fn symbolic_invariant_checks_easy_path_before_deferred_sibling(prj: _, cmd: _) {
    let solver = prj.root().join("slow-solver");
    std::fs::write(
        &solver,
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then
    printf 'mock solver\n'
    exit 0
fi
cat >"$0.query"
printf 'unknown\n'
"#,
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&solver).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&solver, permissions).unwrap();

    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.solver_command = Some(solver.display().to_string());
        config.symbolic.timeout = Some(30);
    });
    prj.add_test(
        "SymbolicInvariantDeferredSibling.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicDeferredSiblingTarget {
    uint256 public marker;

    function handler(uint256 value) external {
        if (value == 0) {
            assert(false);
            return;
        }
        if (value * value == 2) {
            marker = 1;
        }
    }
}

contract SymbolicInvariantDeferredSibling is Test {
    SymbolicDeferredSiblingTarget target;

    function setUp() public {
        target = new SymbolicDeferredSiblingTarget();
        bytes4[] memory selectors = new bytes4[](1);
        selectors[0] = target.handler.selector;
        targetSelector(FuzzSelector({addr: address(target), selectors: selectors}));
        targetContract(address(target));
    }

    /// forge-config: default.symbolic.invariant_depth = 1
    /// forge-config: default.symbolic.exploration_order = "dfs"
    function invariant_markerIsBounded() public pure {}
}
"#,
    );

    let output = cmd
        .args(["test", "--symbolic", "--json", "--match-test", "invariant_markerIsBounded"])
        .assert_failure()
        .get_output()
        .clone();
    let result = json_test_result(&output.stdout, "invariant_markerIsBounded()");
    assert_eq!(result["symbolic"]["status"], "fail_counterexample");
    assert_eq!(result["symbolic"]["replay"]["status"], "confirmed");
    assert!(!solver.with_extension("query").exists());
}

#[forgetest_init]
fn storage_hook_callbacks_do_not_leak_fuzz_guidance(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.runs = 32;
        config.fuzz.corpus.corpus_dir = Some("fuzz_corpus".into());
    });
    prj.add_test(
        "StorageHookFuzzGuidance.t.sol",
        r#"
import "forge-std/Test.sol";

interface StorageHookVm {
    function registerSstoreHook(address target, bytes4 callback) external;
}

contract StorageHookFuzzTarget {
    uint256 public value;

    function store(uint256 newValue) external {
        value = newValue;
    }
}

contract StorageHookFuzzHelper {
    function observe(uint256 value) external pure returns (uint256) {
        if (value == 7) {
            return 7;
        }
        return value;
    }
}

contract StorageHookFuzzCallback {
    StorageHookVm constant hookVm =
        StorageHookVm(address(uint160(uint256(keccak256("hevm cheat code")))));
    address constant HELPER = address(0x3000);

    uint256 public hits;

    function register(address target) external {
        hookVm.registerSstoreHook(target, this.onStore.selector);
    }

    function onStore(address, bytes32, bytes32, bytes32 newValue) external {
        require(msg.sender == address(hookVm), "only storage hook");
        hits++;
        assertEq(StorageHookFuzzHelper(HELPER).observe(uint256(newValue)), uint256(newValue));
    }

    function assertEq(uint256 left, uint256 right) internal pure {
        require(left == right);
    }
}

contract StorageHookFuzzGuidanceTest is Test {
    address constant TARGET = address(0x1000);
    address constant CALLBACK = address(0x2000);
    address constant HELPER = address(0x3000);

    function setUp() public {
        StorageHookFuzzTarget target = new StorageHookFuzzTarget();
        StorageHookFuzzCallback callback = new StorageHookFuzzCallback();
        StorageHookFuzzHelper helper = new StorageHookFuzzHelper();
        vm.etch(TARGET, address(target).code);
        vm.etch(CALLBACK, address(callback).code);
        vm.etch(HELPER, address(helper).code);
        StorageHookFuzzCallback(CALLBACK).register(TARGET);
    }

    function testFuzz_hookGuidance(uint256 value) public {
        StorageHookFuzzTarget(TARGET).store(value);
        assertEq(uint256(vm.load(CALLBACK, bytes32(0))), 1);
        if (value == 42) {
            assertEq(StorageHookFuzzTarget(TARGET).value(), 42);
        }
    }
}
"#,
    );

    cmd.forge_fuse()
        .args([
            "test",
            "--match-test",
            "testFuzz_hookGuidance",
            "--fuzz-seed",
            "0x1234",
            "--threads",
            "1",
            "--fuzz-frontier-dir",
            "fuzz_frontiers",
        ])
        .assert_success();

    let frontier_path = prj
        .root()
        .join("fuzz_frontiers")
        .join("StorageHookFuzzGuidanceTest")
        .join("testFuzz_hookGuidance")
        .join("branch-frontiers.json");
    let artifact: serde_json::Value =
        serde_json::from_slice(&std::fs::read(frontier_path).unwrap()).unwrap();
    let frontiers = artifact["frontiers"].as_array().unwrap();
    assert!(!frontiers.is_empty(), "missing user-code frontiers in {artifact:#}");
    let instrumentation_addresses = [
        "0x0000000000000000000000000000000000002000",
        "0x0000000000000000000000000000000000003000",
    ];
    assert!(
        frontiers.iter().all(|frontier| {
            let address = frontier["site"]["address"].as_str().unwrap();
            !instrumentation_addresses
                .iter()
                .any(|candidate| address.eq_ignore_ascii_case(candidate))
        }),
        "{artifact:#}"
    );

    cmd.forge_fuse()
        .args([
            "test",
            "--match-test",
            "testFuzz_hookGuidance",
            "--showmap-out",
            "showmap",
            "--showmap-corpus-dir",
            "fuzz_corpus",
            "--showmap-trial",
            "hook",
        ])
        .assert_success();

    let runtime_hash_prefix = |artifact: &str| {
        let artifact: serde_json::Value =
            serde_json::from_slice(&std::fs::read(prj.root().join(artifact)).unwrap()).unwrap();
        let bytecode = artifact["deployedBytecode"]["object"].as_str().unwrap();
        let bytecode = alloy_primitives::hex::decode(bytecode.trim_start_matches("0x")).unwrap();
        alloy_primitives::hex::encode(&alloy_primitives::keccak256(bytecode)[..8])
    };
    let callback_hash =
        runtime_hash_prefix("out/StorageHookFuzzGuidance.t.sol/StorageHookFuzzCallback.json");
    let helper_hash =
        runtime_hash_prefix("out/StorageHookFuzzGuidance.t.sol/StorageHookFuzzHelper.json");
    let target_hash =
        runtime_hash_prefix("out/StorageHookFuzzGuidance.t.sol/StorageHookFuzzTarget.json");
    let mut pending = vec![prj.root().join("showmap")];
    let mut showmap_files = 0;
    let mut saw_target_coverage = false;
    while let Some(path) = pending.pop() {
        for entry in std::fs::read_dir(path).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            let body = std::fs::read_to_string(&path).unwrap();
            assert!(!body.is_empty(), "empty showmap file: {}", path.display());
            showmap_files += 1;
            saw_target_coverage |= body.contains(&format!("evm_{target_hash}_"));
            assert!(!body.contains(&format!("evm_{callback_hash}_")), "{body}");
            assert!(!body.contains(&format!("evm_{helper_hash}_")), "{body}");
        }
    }
    assert!(showmap_files > 0, "no showmap files were produced");
    assert!(saw_target_coverage, "showmap did not contain target coverage");
}

#[forgetest_init]
fn symbolic_tests_are_ignored_without_flag(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicIgnored.t.sol",
        r#"
contract SymbolicIgnored {
    function checkWouldFail(uint256 x) public pure {
        assert(x != 42);
    }
}
"#,
    );

    cmd.args(["test", "--match-test", "checkWouldFail"]).assert_success().stderr_eq(str![[r#"
...
Warning: No tests found in project! Forge looks for functions that start with `test`
...
"#]]);
}

#[forgetest_init]
fn symbolic_single_call_artifact_replay_honors_env_fields(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicSingleCallArtifactEnv.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicSingleCallArtifactEnv is Test {
    address constant BOB = address(0xB0B);

    function setUp() public {
        vm.warp(1000);
        vm.roll(2000);
        vm.deal(BOB, 2 ether);
    }

    function checkEnv() public payable {
        if (
            msg.sender == BOB
                && msg.value == 2 ether
                && block.timestamp == 1007
                && block.number == 2011
        ) {
            revert("artifact env replayed");
        }
    }
}
"#,
    );

    let artifact_path = prj.root().join("single-call-env-artifact.json");
    let selector = keccak256(b"checkEnv()");
    let artifact = serde_json::json!({
        "schema_version": 1,
        "schema": "foundry:symbolic.counterexample@v1",
        "kind": "single_call",
        "test": {
            "contract": "test/SymbolicSingleCallArtifactEnv.t.sol:SymbolicSingleCallArtifactEnv",
            "test": "checkEnv()"
        },
        "replay": {
            "required": true,
            "status": "confirmed",
            "reason": null
        },
        "replay_semantics": {
            "fail_on_revert": false
        },
        "bounds": {
            "timeout_seconds": null,
            "loop_bound": null,
            "max_depth": 0,
            "max_paths": 0,
            "invariant_depth": 0,
            "exploration_order": "bfs",
            "max_solver_queries": 0,
            "default_dynamic_length": 0,
            "max_dynamic_length": 0,
            "array_lengths": [],
            "dynamic_lengths": {},
            "default_array_lengths": [],
            "default_bytes_lengths": [],
            "max_calldata_bytes": 0,
            "symbolic_call_targets": false,
            "storage_layout": "solidity"
        },
        "solver": {
            "name": "manual",
            "command": null,
            "portfolio": [],
            "stats": {
                "paths": 0,
                "solver_queries": 0,
                "smt_queries": 0,
                "sat_queries": 0,
                "model_queries": 0,
                "sat_cache_hits": 0,
                "model_cache_hits": 0,
                "heuristic_witnesses": 0,
                "solver_time_ms": 0,
                "smt_input_bytes": 0,
                "smt_max_query_bytes": 0,
                "smt_build_time_ms": 0,
                "smt_max_query_time_ms": 0
            }
        },
        "assumptions": [],
        "call_trace": {
            "available": false,
            "source": null,
            "format": null
        },
        "calls": [{
            "warp": "0x7",
            "roll": "0xb",
            "sender": "0x0000000000000000000000000000000000000b0b",
            "target": "0x7FA9385bE102ac3EAc297483Dd6233D62b3e1496",
            "calldata": hex::encode_prefixed(&selector[..4]),
            "value": format!("{:#x}", 3_000_000_000_000_000_000u128),
            "contract_name": "SymbolicSingleCallArtifactEnv",
            "function_name": "checkEnv",
            "signature": "checkEnv()",
            "args": "",
            "raw_args": ""
        }]
    });
    std::fs::write(&artifact_path, serde_json::to_vec_pretty(&artifact).unwrap()).unwrap();

    let stdout = cmd
        .forge_fuse()
        .args(["test", "--replay-symbolic-artifact", artifact_path.to_str().unwrap()])
        .assert_failure()
        .get_output()
        .stdout_lossy();

    assert!(stdout.contains("artifact env replayed"), "{stdout}");
}

#[forgetest_init]
fn symbolic_rejects_malformed_halmos_array_lengths(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicMalformedHalmos.t.sol",
        r#"
contract SymbolicMalformedHalmos {
    /// forge-config: default.symbolic.default_dynamic_length = 2
    /// @custom:halmos --array-lengths nope
    function checkBytes(bytes memory data) public pure {
        data;
    }
}
"#,
    );

    cmd.args(["test", "--symbolic", "--match-test", "checkBytes"]).assert_failure().stderr_eq(
        str![[r#"
...
Error: Inline config error at test/SymbolicMalformedHalmos.t.sol:5:5: invalid @custom:halmos annotation: invalid length `nope` in --array-lengths `nope`
...
"#]],
    );
}

#[forgetest_init]
fn symbolic_regression_suffix_user_contract_runs_tests(prj: _, cmd: _) {
    prj.add_test(
        "RealSymbolicRegression.t.sol",
        r#"
import "forge-std/Test.sol";

contract Real_SymbolicRegression is Test {
    function test_fails() public pure {
        assert(false);
    }
}
"#,
    );

    let stdout = cmd
        .args(["test", "--match-contract", "Real_SymbolicRegression"])
        .assert_failure()
        .get_output()
        .stdout_lossy();
    assert!(stdout.contains("test_fails()"), "{stdout}");
    assert!(stdout.contains("assertion failed"), "{stdout}");
}

#[forgetest_init]
fn symbolic_seed_corpus_warns_without_corpus_dir(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicFuzzCorpusNoDir.t.sol",
        r#"
contract SymbolicFuzzCorpusNoDir {
    function testFuzz_noop(uint256) public pure {}
}
"#,
    );

    let output = cmd
        .forge_fuse()
        .args([
            "test",
            "--match-test",
            "testFuzz_noop",
            "--symbolic-seed-corpus",
            "--fuzz-runs",
            "1",
        ])
        .assert_success()
        .get_output()
        .clone();
    let stderr = output.stderr_lossy();

    assert!(
        stderr
            .contains("`--symbolic-seed-corpus` requires `--fuzz-corpus-dir` or `fuzz.corpus_dir`"),
        "{stderr}"
    );
}

#[forgetest_init]
fn symbolic_artifact_replay_uses_stored_fail_on_revert(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.fail_on_revert = false;
    });
    prj.add_test(
        "SymbolicArtifactFailOnRevert.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicArtifactFailOnRevert is Test {
    uint256 ignored;

    function setUp() public {
        targetContract(address(this));
    }

    function step() external {
        ignored = 1;
        revert("boom");
    }

    function skip() external {
        vm.assume(false);
    }

    function invariant_noop() public pure {}
}
"#,
    );

    let artifact_path = prj.root().join("fail-on-revert-artifact.json");
    let artifact = serde_json::json!({
        "schema_version": 1,
        "schema": "foundry:symbolic.counterexample@v1",
        "kind": "sequence",
        "test": {
            "contract": "test/SymbolicArtifactFailOnRevert.t.sol:SymbolicArtifactFailOnRevert",
            "test": "invariant_noop()"
        },
        "replay": {
            "required": true,
            "status": "confirmed",
            "reason": "boom"
        },
        "replay_semantics": {
            "fail_on_revert": true
        },
        "bounds": {
            "timeout_seconds": null,
            "loop_bound": null,
            "max_depth": 0,
            "max_paths": 0,
            "invariant_depth": 1,
            "exploration_order": "bfs",
            "max_solver_queries": 0,
            "default_dynamic_length": 0,
            "max_dynamic_length": 0,
            "array_lengths": [],
            "dynamic_lengths": {},
            "default_array_lengths": [],
            "default_bytes_lengths": [],
            "max_calldata_bytes": 0,
            "symbolic_call_targets": false,
            "storage_layout": "solidity"
        },
        "solver": {
            "name": "manual",
            "command": null,
            "portfolio": [],
            "stats": {
                "paths": 0,
                "solver_queries": 0,
                "smt_queries": 0,
                "sat_queries": 0,
                "model_queries": 0,
                "sat_cache_hits": 0,
                "model_cache_hits": 0,
                "heuristic_witnesses": 0,
                "solver_time_ms": 0,
                "smt_input_bytes": 0,
                "smt_max_query_bytes": 0,
                "smt_build_time_ms": 0,
                "smt_max_query_time_ms": 0
            }
        },
        "assumptions": [],
        "call_trace": {
            "available": false,
            "source": null,
            "format": null
        },
        "calls": [
            {
                "warp": null,
                "roll": null,
                "sender": "0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38",
                "target": "0x7FA9385bE102ac3EAc297483Dd6233D62b3e1496",
                "calldata": "0x1d2aa5b3",
                "value": null,
                "contract_name": "SymbolicArtifactFailOnRevert",
                "function_name": "skip",
                "signature": "skip()",
                "args": "",
                "raw_args": ""
            },
            {
                "warp": null,
                "roll": null,
                "sender": "0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38",
                "target": "0x7FA9385bE102ac3EAc297483Dd6233D62b3e1496",
                "calldata": "0xe25fe175",
                "value": null,
                "contract_name": "SymbolicArtifactFailOnRevert",
                "function_name": "step",
                "signature": "step()",
                "args": "",
                "raw_args": ""
            }
        ]
    });
    std::fs::write(&artifact_path, serde_json::to_vec_pretty(&artifact).unwrap()).unwrap();

    let mut bare_contract_artifact = artifact.clone();
    bare_contract_artifact["test"]["contract"] = serde_json::json!("SymbolicArtifactFailOnRevert");
    std::fs::write(&artifact_path, serde_json::to_vec_pretty(&bare_contract_artifact).unwrap())
        .unwrap();
    let stderr = cmd
        .forge_fuse()
        .args(["test", "--replay-symbolic-artifact", artifact_path.to_str().unwrap()])
        .assert_failure()
        .get_output()
        .stderr_lossy();
    assert!(stderr.contains("test.contract must be `path:Contract`"), "{stderr}");
    std::fs::write(&artifact_path, serde_json::to_vec_pretty(&artifact).unwrap()).unwrap();

    let output = cmd
        .forge_fuse()
        .args(["test", "--json", "--replay-symbolic-artifact", artifact_path.to_str().unwrap()])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "invariant_noop()");
    assert_eq!(result["status"], "Failure");
    assert!(result["kind"].get("Invariant").is_some(), "{result}");
    assert_eq!(result["kind"]["Invariant"]["runs"], 1);
    assert_eq!(result["kind"]["Invariant"]["calls"], 2);
    assert_eq!(result["kind"]["Invariant"]["reverts"], 1);
    assert!(result["kind"].get("Unit").is_none(), "{result}");

    let fixed_artifact_path = prj.root().join("fixed-artifact.json");
    let mut fixed_artifact = artifact;
    fixed_artifact["replay_semantics"]["fail_on_revert"] = serde_json::json!(false);
    std::fs::write(&fixed_artifact_path, serde_json::to_vec_pretty(&fixed_artifact).unwrap())
        .unwrap();

    let output = cmd
        .forge_fuse()
        .args([
            "test",
            "--json",
            "--replay-symbolic-artifact",
            fixed_artifact_path.to_str().unwrap(),
        ])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "invariant_noop()");
    assert_eq!(result["status"], "Success");
    assert!(result["kind"].get("Invariant").is_some(), "{result}");
    assert_eq!(result["kind"]["Invariant"]["runs"], 1);
    assert_eq!(result["kind"]["Invariant"]["calls"], 2);
    assert_eq!(result["kind"]["Invariant"]["reverts"], 1);
    assert!(result["kind"].get("Unit").is_none(), "{result}");
}

#[forgetest_init]
fn symbolic_artifact_replay_matches_bracketed_path(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicArtifact[Replay].t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicArtifactBracketPath is Test {
    function setUp() public {
        targetContract(address(this));
    }

    function step() external {
        revert("boom");
    }

    function invariant_noop() public pure {}
}
"#,
    );

    let artifact_path = prj.root().join("bracketed-path-artifact.json");
    let artifact = serde_json::json!({
        "schema_version": 1,
        "schema": "foundry:symbolic.counterexample@v1",
        "kind": "sequence",
        "test": {
            "contract": "test/SymbolicArtifact[Replay].t.sol:SymbolicArtifactBracketPath",
            "test": "invariant_noop()"
        },
        "replay": {
            "required": true,
            "status": "confirmed",
            "reason": "boom"
        },
        "replay_semantics": {
            "fail_on_revert": true
        },
        "bounds": {
            "timeout_seconds": null,
            "loop_bound": null,
            "max_depth": 0,
            "max_paths": 0,
            "invariant_depth": 1,
            "exploration_order": "bfs",
            "max_solver_queries": 0,
            "default_dynamic_length": 0,
            "max_dynamic_length": 0,
            "array_lengths": [],
            "dynamic_lengths": {},
            "default_array_lengths": [],
            "default_bytes_lengths": [],
            "max_calldata_bytes": 0,
            "symbolic_call_targets": false,
            "storage_layout": "solidity"
        },
        "solver": {
            "name": "manual",
            "command": null,
            "portfolio": [],
            "stats": {
                "paths": 0,
                "solver_queries": 0,
                "smt_queries": 0,
                "sat_queries": 0,
                "model_queries": 0,
                "sat_cache_hits": 0,
                "model_cache_hits": 0,
                "heuristic_witnesses": 0,
                "solver_time_ms": 0,
                "smt_input_bytes": 0,
                "smt_max_query_bytes": 0,
                "smt_build_time_ms": 0,
                "smt_max_query_time_ms": 0
            }
        },
        "assumptions": [],
        "call_trace": {
            "available": false,
            "source": null,
            "format": null
        },
        "calls": [
            {
                "warp": null,
                "roll": null,
                "sender": "0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38",
                "target": "0x7FA9385bE102ac3EAc297483Dd6233D62b3e1496",
                "calldata": "0xe25fe175",
                "value": null,
                "contract_name": "SymbolicArtifactBracketPath",
                "function_name": "step",
                "signature": "step()",
                "args": "",
                "raw_args": ""
            }
        ]
    });
    std::fs::write(&artifact_path, serde_json::to_vec_pretty(&artifact).unwrap()).unwrap();

    let stdout = cmd
        .forge_fuse()
        .args(["test", "--replay-symbolic-artifact", artifact_path.to_str().unwrap()])
        .assert_failure()
        .get_output()
        .stdout_lossy();
    assert!(stdout.contains("invariant_noop()"), "{stdout}");
    assert!(stdout.contains("boom"), "{stdout}");
}

#[forgetest_init]
fn symbolic_artifact_replay_rejects_stale_sequence_target(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicArtifactStaleTarget.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicArtifactStaleTarget is Test {
    function setUp() public {
        targetContract(address(this));
    }

    function step() external {}

    function invariant_noop() public pure {}
}
"#,
    );

    let artifact_path = prj.root().join("stale-sequence-selector-artifact.json");
    let mut artifact = serde_json::json!({
        "schema_version": 1,
        "schema": "foundry:symbolic.counterexample@v1",
        "kind": "sequence",
        "test": {
            "contract": "test/SymbolicArtifactStaleTarget.t.sol:SymbolicArtifactStaleTarget",
            "test": "invariant_noop()"
        },
        "replay": {
            "required": true,
            "status": "confirmed",
            "reason": null
        },
        "replay_semantics": {
            "fail_on_revert": false
        },
        "bounds": {
            "timeout_seconds": null,
            "loop_bound": null,
            "max_depth": 0,
            "max_paths": 0,
            "invariant_depth": 1,
            "exploration_order": "bfs",
            "max_solver_queries": 0,
            "default_dynamic_length": 0,
            "max_dynamic_length": 0,
            "array_lengths": [],
            "dynamic_lengths": {},
            "default_array_lengths": [],
            "default_bytes_lengths": [],
            "max_calldata_bytes": 0,
            "symbolic_call_targets": false,
            "storage_layout": "solidity"
        },
        "solver": {
            "name": "manual",
            "command": null,
            "portfolio": [],
            "stats": {
                "paths": 0,
                "solver_queries": 0,
                "smt_queries": 0,
                "sat_queries": 0,
                "model_queries": 0,
                "sat_cache_hits": 0,
                "model_cache_hits": 0,
                "heuristic_witnesses": 0,
                "solver_time_ms": 0,
                "smt_input_bytes": 0,
                "smt_max_query_bytes": 0,
                "smt_build_time_ms": 0,
                "smt_max_query_time_ms": 0
            }
        },
        "assumptions": [],
        "call_trace": {
            "available": false,
            "source": null,
            "format": null
        },
        "calls": [{
            "warp": null,
            "roll": null,
            "sender": "0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38",
            "target": "0x7FA9385bE102ac3EAc297483Dd6233D62b3e1496",
            "calldata": "0xffffffff",
            "value": null,
            "contract_name": "SymbolicArtifactStaleTarget",
            "function_name": "step",
            "signature": "step()",
            "args": "",
            "raw_args": ""
        }]
    });
    std::fs::write(&artifact_path, serde_json::to_vec_pretty(&artifact).unwrap()).unwrap();

    let stdout = cmd
        .forge_fuse()
        .args(["test", "--replay-symbolic-artifact", artifact_path.to_str().unwrap()])
        .assert_failure()
        .get_output()
        .stdout_lossy();

    assert!(stdout.contains("targets unknown function"), "{stdout}");

    let stale_target_artifact_path = prj.root().join("stale-sequence-target-artifact.json");
    artifact["calls"][0]["target"] =
        serde_json::json!("0x0000000000000000000000000000000000000000");
    artifact["calls"][0]["calldata"] = serde_json::json!("0xe25fe175");
    std::fs::write(&stale_target_artifact_path, serde_json::to_vec_pretty(&artifact).unwrap())
        .unwrap();

    let stdout = cmd
        .forge_fuse()
        .args(["test", "--replay-symbolic-artifact", stale_target_artifact_path.to_str().unwrap()])
        .assert_failure()
        .get_output()
        .stdout_lossy();

    assert!(stdout.contains("targets unknown function"), "{stdout}");
}

#[forgetest_init]
fn symbolic_artifact_replay_rejects_forbidden_sequence_sender(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicArtifactForbiddenSender.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicArtifactForbiddenSender is Test {
    bool drained;
    address constant BOB = address(0xB0B);

    function setUp() public {
        targetContract(address(this));
        excludeSender(BOB);
    }

    function step() external {
        if (msg.sender == BOB) {
            drained = true;
        }
    }

    function invariant_notDrained() public view {
        assert(!drained);
    }
}
"#,
    );

    let artifact_path = prj.root().join("forbidden-sequence-sender-artifact.json");
    let artifact = serde_json::json!({
        "schema_version": 1,
        "schema": "foundry:symbolic.counterexample@v1",
        "kind": "sequence",
        "test": {
            "contract": "test/SymbolicArtifactForbiddenSender.t.sol:SymbolicArtifactForbiddenSender",
            "test": "invariant_notDrained()"
        },
        "replay": {
            "required": true,
            "status": "confirmed",
            "reason": null
        },
        "replay_semantics": {
            "fail_on_revert": false
        },
        "bounds": {
            "timeout_seconds": null,
            "loop_bound": null,
            "max_depth": 0,
            "max_paths": 0,
            "invariant_depth": 1,
            "exploration_order": "bfs",
            "max_solver_queries": 0,
            "default_dynamic_length": 0,
            "max_dynamic_length": 0,
            "array_lengths": [],
            "dynamic_lengths": {},
            "default_array_lengths": [],
            "default_bytes_lengths": [],
            "max_calldata_bytes": 0,
            "symbolic_call_targets": false,
            "storage_layout": "solidity"
        },
        "solver": {
            "name": "manual",
            "command": null,
            "portfolio": [],
            "stats": {
                "paths": 0,
                "solver_queries": 0,
                "smt_queries": 0,
                "sat_queries": 0,
                "model_queries": 0,
                "sat_cache_hits": 0,
                "model_cache_hits": 0,
                "heuristic_witnesses": 0,
                "solver_time_ms": 0,
                "smt_input_bytes": 0,
                "smt_max_query_bytes": 0,
                "smt_build_time_ms": 0,
                "smt_max_query_time_ms": 0
            }
        },
        "assumptions": [],
        "call_trace": {
            "available": false,
            "source": null,
            "format": null
        },
        "calls": [{
            "warp": null,
            "roll": null,
            "sender": "0x0000000000000000000000000000000000000b0b",
            "target": "0x7FA9385bE102ac3EAc297483Dd6233D62b3e1496",
            "calldata": "0xe25fe175",
            "value": null,
            "contract_name": "SymbolicArtifactForbiddenSender",
            "function_name": "step",
            "signature": "step()",
            "args": "",
            "raw_args": ""
        }]
    });
    std::fs::write(&artifact_path, serde_json::to_vec_pretty(&artifact).unwrap()).unwrap();

    let stdout = cmd
        .forge_fuse()
        .args(["test", "--replay-symbolic-artifact", artifact_path.to_str().unwrap()])
        .assert_failure()
        .get_output()
        .stdout_lossy();

    assert!(stdout.contains("uses forbidden sender"), "{stdout}");

    let zero_sender_artifact_path = prj.root().join("zero-sequence-sender-artifact.json");
    let mut zero_sender_artifact = artifact;
    zero_sender_artifact["calls"][0]["sender"] =
        serde_json::json!("0x0000000000000000000000000000000000000000");
    std::fs::write(
        &zero_sender_artifact_path,
        serde_json::to_vec_pretty(&zero_sender_artifact).unwrap(),
    )
    .unwrap();

    let stdout = cmd
        .forge_fuse()
        .args(["test", "--replay-symbolic-artifact", zero_sender_artifact_path.to_str().unwrap()])
        .assert_failure()
        .get_output()
        .stdout_lossy();

    assert!(stdout.contains("uses forbidden sender"), "{stdout}");
}

#[forgetest_init]
fn symbolic_artifact_replay_accepts_created_sequence_target(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicArtifactCreatedTarget.t.sol",
        r#"
import "forge-std/Test.sol";

contract CreatedTarget {
    SymbolicArtifactCreatedTarget invariantTest;

    constructor(SymbolicArtifactCreatedTarget _invariantTest) {
        invariantTest = _invariantTest;
    }

    function step() external {
        invariantTest.trip();
    }
}

contract Spawner {
    SymbolicArtifactCreatedTarget invariantTest;

    constructor(SymbolicArtifactCreatedTarget _invariantTest) {
        invariantTest = _invariantTest;
    }

    function step() external {
        new CreatedTarget(invariantTest);
    }
}

contract SymbolicArtifactCreatedTarget is Test {
    bool tripped;

    function setUp() public {
        new Spawner(this);
    }

    function trip() external {
        tripped = true;
    }

    function invariant_notTripped() public view {
        assert(!tripped);
    }
}
"#,
    );

    let artifact_path = prj.root().join("created-sequence-target-artifact.json");
    let artifact = serde_json::json!({
        "schema_version": 1,
        "schema": "foundry:symbolic.counterexample@v1",
        "kind": "sequence",
        "test": {
            "contract": "test/SymbolicArtifactCreatedTarget.t.sol:SymbolicArtifactCreatedTarget",
            "test": "invariant_notTripped()"
        },
        "replay": {
            "required": true,
            "status": "confirmed",
            "reason": null
        },
        "replay_semantics": {
            "fail_on_revert": false
        },
        "bounds": {
            "timeout_seconds": null,
            "loop_bound": null,
            "max_depth": 0,
            "max_paths": 0,
            "invariant_depth": 2,
            "exploration_order": "bfs",
            "max_solver_queries": 0,
            "default_dynamic_length": 0,
            "max_dynamic_length": 0,
            "array_lengths": [],
            "dynamic_lengths": {},
            "default_array_lengths": [],
            "default_bytes_lengths": [],
            "max_calldata_bytes": 0,
            "symbolic_call_targets": false,
            "storage_layout": "solidity"
        },
        "solver": {
            "name": "manual",
            "command": null,
            "portfolio": [],
            "stats": {
                "paths": 0,
                "solver_queries": 0,
                "smt_queries": 0,
                "sat_queries": 0,
                "model_queries": 0,
                "sat_cache_hits": 0,
                "model_cache_hits": 0,
                "heuristic_witnesses": 0,
                "solver_time_ms": 0,
                "smt_input_bytes": 0,
                "smt_max_query_bytes": 0,
                "smt_build_time_ms": 0,
                "smt_max_query_time_ms": 0
            }
        },
        "assumptions": [],
        "call_trace": {
            "available": false,
            "source": null,
            "format": null
        },
        "calls": [
            {
                "warp": null,
                "roll": null,
                "sender": "0x0000000000000000000000000000000000000b0b",
                "target": "0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f",
                "calldata": "0xe25fe175",
                "value": null,
                "contract_name": "Spawner",
                "function_name": "step",
                "signature": "step()",
                "args": "",
                "raw_args": ""
            },
            {
                "warp": null,
                "roll": null,
                "sender": "0x0000000000000000000000000000000000000b0b",
                "target": "0x104fBc016F4bb334D775a19E8A6510109AC63E00",
                "calldata": "0xe25fe175",
                "value": null,
                "contract_name": "CreatedTarget",
                "function_name": "step",
                "signature": "step()",
                "args": "",
                "raw_args": ""
            }
        ]
    });
    std::fs::write(&artifact_path, serde_json::to_vec_pretty(&artifact).unwrap()).unwrap();

    let stdout = cmd
        .forge_fuse()
        .args(["test", "--replay-symbolic-artifact", artifact_path.to_str().unwrap()])
        .assert_failure()
        .get_output()
        .stdout_lossy();

    assert!(stdout.contains("panic: assertion failed"), "{stdout}");
    assert!(!stdout.contains("targets unknown function"), "{stdout}");
}

#[forgetest_init]
fn symbolic_artifact_replay_ignores_non_target_network_passes(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicArtifactNetworkReplay.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicArtifactNetworkReplay is Test {
    function setUp() public {
        targetContract(address(this));
    }

    function step() external {}

    function invariant_noop() public pure {}

    /// forge-config: default.networks.network = "tempo"
    function test_tempo_marker() public pure {}
}
"#,
    );

    let artifact_path = prj.root().join("network-replay-artifact.json");
    let artifact = serde_json::json!({
        "schema_version": 1,
        "schema": "foundry:symbolic.counterexample@v1",
        "kind": "sequence",
        "test": {
            "contract": "test/SymbolicArtifactNetworkReplay.t.sol:SymbolicArtifactNetworkReplay",
            "test": "invariant_noop()"
        },
        "replay": {
            "required": true,
            "status": "confirmed",
            "reason": null
        },
        "replay_semantics": {
            "fail_on_revert": false
        },
        "bounds": {
            "timeout_seconds": null,
            "loop_bound": null,
            "max_depth": 0,
            "max_paths": 0,
            "invariant_depth": 1,
            "exploration_order": "bfs",
            "max_solver_queries": 0,
            "default_dynamic_length": 0,
            "max_dynamic_length": 0,
            "array_lengths": [],
            "dynamic_lengths": {},
            "default_array_lengths": [],
            "default_bytes_lengths": [],
            "max_calldata_bytes": 0,
            "symbolic_call_targets": false,
            "storage_layout": "solidity"
        },
        "solver": {
            "name": "manual",
            "command": null,
            "portfolio": [],
            "stats": {
                "paths": 0,
                "solver_queries": 0,
                "smt_queries": 0,
                "sat_queries": 0,
                "model_queries": 0,
                "sat_cache_hits": 0,
                "model_cache_hits": 0,
                "heuristic_witnesses": 0,
                "solver_time_ms": 0,
                "smt_input_bytes": 0,
                "smt_max_query_bytes": 0,
                "smt_build_time_ms": 0,
                "smt_max_query_time_ms": 0
            }
        },
        "assumptions": [],
        "call_trace": {
            "available": false,
            "source": null,
            "format": null
        },
        "calls": [{
            "warp": null,
            "roll": null,
            "sender": "0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38",
            "target": "0x7FA9385bE102ac3EAc297483Dd6233D62b3e1496",
            "calldata": "0xe25fe175",
            "value": null,
            "contract_name": "SymbolicArtifactNetworkReplay",
            "function_name": "step",
            "signature": "step()",
            "args": "",
            "raw_args": ""
        }]
    });
    std::fs::write(&artifact_path, serde_json::to_vec_pretty(&artifact).unwrap()).unwrap();

    let stdout = cmd
        .forge_fuse()
        .args(["test", "--replay-symbolic-artifact", artifact_path.to_str().unwrap()])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert!(stdout.contains("[PASS] invariant_noop()"), "{stdout}");
    assert!(!stdout.contains("was not found"), "{stdout}");
}

// Scaling by a symbolic power of ten, as ERC-4626 decimal offsets and price feeds do, makes each
// quote a selection among many constants, so every branch condition over a quote is a large
// expression. One local witness search over such conditions must stay bounded by the work it
// spends evaluating them, not only by its number of candidate assignments. A nested call also
// repeats its branch conditions on every caller path, so a search that found nothing must not run
// again. The solver answers `unknown`, so all time is spent before it and both tests end
// incomplete.
#[cfg(unix)]
#[forgetest_init]
fn symbolic_bounds_hard_arith_witness_search(prj: _, cmd: _) {
    let solver = prj.root().join("unknown-solver");
    std::fs::write(
        &solver,
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then
    printf 'mock solver\n'
    exit 0
fi
cat >/dev/null
printf 'unknown\n'
"#,
    )
    .unwrap();
    std::fs::set_permissions(&solver, std::fs::Permissions::from_mode(0o755)).unwrap();
    prj.update_config(|config| {
        config.symbolic.solver_command = Some(solver.display().to_string());
    });
    prj.add_test(
        "SymbolicFallbackBudget.t.sol",
        r#"
contract ScaledQuoter {
    function remaining(uint256 a, uint256 b, uint256 price, uint8 decimals, uint256 limit)
        external
        pure
        returns (uint256)
    {
        require(decimals <= 77);
        uint256 quoteA = a * price / 10 ** decimals;
        uint256 quoteB = b * price / 10 ** decimals;
        require(quoteA + quoteB <= limit);
        if (quoteA > limit) {
            return type(uint256).max;
        }
        return limit - quoteA;
    }
}

contract SymbolicFallbackRepeatedMiss {
    ScaledQuoter quoter;

    function setUp() public {
        quoter = new ScaledQuoter();
    }

    function checkRemaining(
        uint256 a,
        uint256 b,
        uint256 price,
        uint8 decimals,
        uint256 limit,
        bool f0,
        bool f1,
        bool f2,
        bool f3,
        bool f4
    ) public view {
        uint256 fee = 1;
        if (f0) fee += 1;
        if (f1) fee += 2;
        if (f2) fee += 4;
        if (f3) fee += 8;
        if (f4) fee += 16;
        uint256 room = quoter.remaining(a, b, price, decimals, limit);
        assert(room <= limit && fee != 0);
    }
}

contract SymbolicFallbackLargeMiss {
    function checkThreeQuotes(
        uint256 a,
        uint256 b,
        uint256 c,
        uint256 price,
        uint8 decimalsA,
        uint8 decimalsB,
        uint256 limit
    ) public pure {
        uint256 quoteA = a * price / 10 ** decimalsA;
        uint256 quoteB = b * price / 10 ** decimalsB;
        uint256 quoteC = c * price / 10 ** decimalsA;
        require(quoteA + quoteB + quoteC <= limit);
        assert(quoteA <= limit);
    }
}
"#,
    );
    // Keep compiler installation and compilation outside the measurement.
    cmd.arg("build").assert_success();
    let started = Instant::now();
    let output = cmd
        .forge_fuse()
        .args(["test", "--symbolic", "--json", "--match-contract", "SymbolicFallback"])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(30),
        "hard-arithmetic witness search exceeded its budget: {elapsed:?}"
    );
    for signature in [
        "checkRemaining(uint256,uint256,uint256,uint8,uint256,bool,bool,bool,bool,bool)",
        "checkThreeQuotes(uint256,uint256,uint256,uint256,uint8,uint8,uint256)",
    ] {
        let result = json_test_result(&output, signature);
        assert_eq!(result["status"], "Failure", "{result}");
        assert_eq!(
            result["reason"], "incomplete symbolic execution (Timeout): solver returned unknown",
            "{result}"
        );
        assert_eq!(result["symbolic"]["status"], "incomplete", "{result}");
        assert_eq!(result["symbolic"]["incomplete"]["kind"], "timeout", "{result}");
    }
}

// A query the solver leaves undecided makes the test incomplete, so the rest of its search for
// counterexamples gets one more timeout. The solver answers `unknown` after a second to each of
// the 24 branch checks, which without that bound would take 24 seconds.
#[cfg(unix)]
#[forgetest_init]
fn symbolic_bounds_search_after_solver_unknown(prj: _, cmd: _) {
    let solver = prj.root().join("slow-unknown-solver");
    std::fs::write(
        &solver,
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then
    printf 'mock solver\n'
    exit 0
fi
cat >/dev/null
sleep 1
printf 'unknown\n'
"#,
    )
    .unwrap();
    std::fs::set_permissions(&solver, std::fs::Permissions::from_mode(0o755)).unwrap();
    prj.update_config(|config| {
        config.symbolic.solver_command = Some(solver.display().to_string());
        config.symbolic.timeout = Some(2);
    });
    prj.add_test(
        "SymbolicUnknownBudget.t.sol",
        r#"
contract SymbolicUnknownBudget {
    function checkHashBits(uint256 x) public pure {
        uint256 h = uint256(keccak256(abi.encode(x)));
        uint256 found;
        for (uint256 i; i < 24; ++i) {
            if ((h >> i) & 1 == 1) {
                found += 1;
            }
        }
        assert(found < 25);
    }
}
"#,
    );
    // Keep compiler installation and compilation outside the measurement.
    cmd.arg("build").assert_success();
    let started = Instant::now();
    let output = cmd
        .forge_fuse()
        .args(["test", "--symbolic", "--json", "--match-contract", "SymbolicUnknownBudget"])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(12),
        "search after unknown exceeded its budget: {elapsed:?}"
    );
    let result = json_test_result(&output, "checkHashBits(uint256)");
    assert_eq!(
        result["reason"],
        "incomplete symbolic execution (Timeout): symbolic execution timeout exceeded (2s)",
        "{result}"
    );
    assert_eq!(result["symbolic"]["status"], "incomplete", "{result}");
    assert_eq!(result["symbolic"]["incomplete"]["kind"], "timeout", "{result}");
}

// The query is larger than a pipe holds, so writing it blocks until the solver reads it.
#[cfg(unix)]
#[forgetest_init]
fn symbolic_bounds_write_to_unresponsive_solver(prj: _, cmd: _) {
    let bin = prj.root().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let solver = bin.join("z3");
    std::fs::write(
        &solver,
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then
    printf 'mock solver\n'
    exit 0
fi
exec sleep 30
"#,
    )
    .unwrap();
    std::fs::set_permissions(&solver, std::fs::Permissions::from_mode(0o755)).unwrap();
    prj.update_config(|config| {
        config.symbolic.timeout = Some(2);
        config.symbolic.max_depth = 2_000_000;
    });
    prj.add_test(
        "SymbolicLargeQuery.t.sol",
        r#"
contract SymbolicLargeQuery {
    function checkLargeQuery(uint256 x) public pure {
        uint256 h = 14695981039346656037;
        unchecked {
            for (uint256 i; i < 3000; ++i) h = (h ^ x) * 1099511628211;
        }
        assert(h != 1);
    }
}
"#,
    );
    // Keep compiler installation and compilation outside the measurement.
    cmd.arg("build").assert_success();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    // The default command keeps one solver process for all queries, any other starts one for each.
    for command in ["z3 -in -smt2", "z3 -smt2 -in"] {
        let started = Instant::now();
        cmd.forge_fuse().env("PATH", &path);
        cmd.args(["test", "--symbolic", "--symbolic-solver-command", command])
            .assert_failure()
            .stdout_eq(str![[r#"
...
[FAIL: incomplete symbolic execution (Timeout): solver returned unknown] checkLargeQuery(uint256) ([..])
...
"#]]);
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_secs(15), "`{command}` ignored its timeout: {elapsed:?}");
    }
}

// A path the solver leaves undecided makes the run incomplete for that reason, even when every
// path it did decide reverts, or when it is the only path that skips. The solver answers
// `unknown`, and the product of two 120-bit primes leaves the local witness search nothing to
// find, so only the control reports revert-all.
#[cfg(unix)]
#[forgetest_init]
fn symbolic_reports_undecided_path_before_revert_all(prj: _, cmd: _) {
    let solver = prj.root().join("unknown-solver");
    std::fs::write(
        &solver,
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then
    printf 'mock solver\n'
    exit 0
fi
cat >/dev/null
printf 'unknown\n'
"#,
    )
    .unwrap();
    std::fs::set_permissions(&solver, std::fs::Permissions::from_mode(0o755)).unwrap();
    prj.update_config(|config| {
        config.symbolic.solver_command = Some(solver.display().to_string());
    });
    prj.add_test(
        "SymbolicUnknownNotRevertAll.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicUnknownNotRevertAll is Test {
    function checkUnknownFactor(uint256 a, uint256 b) public pure {
        require(
            a > 1 && b > 1
                && a * b == 0xce85fc3d3461961ebf9118abc232750589114169e9c5cb601b0f50a4e601
        );
        assert(false);
    }

    function checkUnknownSkip(uint128 a, uint128 b) public {
        unchecked {
            vm.skip(uint256(a) * b == 0xce85fc3d3461961ebf9118abc232750589114169e9c5cb601b0f50a4e601);
        }
        vm.assume(false);
    }

    function checkRevertAllControl(uint256 x) public pure {
        require(x > 1);
        revert();
    }
}
"#,
    );
    let output = cmd
        .args(["test", "--symbolic", "--json", "--match-contract", "SymbolicUnknownNotRevertAll"])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "checkUnknownFactor(uint256,uint256)");
    assert_eq!(
        result["reason"], "incomplete symbolic execution (Timeout): solver returned unknown",
        "{result}"
    );
    assert_eq!(result["symbolic"]["incomplete"]["kind"], "timeout", "{result}");
    let skip = json_test_result(&output, "checkUnknownSkip(uint128,uint128)");
    assert_eq!(
        skip["reason"], "incomplete symbolic execution (Timeout): solver returned unknown",
        "{skip}"
    );
    assert_eq!(skip["symbolic"]["incomplete"]["kind"], "timeout", "{skip}");
    let control = json_test_result(&output, "checkRevertAllControl(uint256)");
    assert_eq!(
        control["reason"], "incomplete symbolic execution (RevertAll): all symbolic paths reverted",
        "{control}"
    );
}

#[cfg(unix)]
#[forgetest_init]
fn symbolic_persistent_solver_sessions(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicPersistentSession.t.sol",
        r#"
contract SymbolicPersistentSession {
    // Three nonlinear semiprime branches so local fallback cannot decide them and every run issues
    // multiple SMT queries.
    function checkMultiQuery(uint256 a, uint256 b, uint8 mode) public pure {
        if (mode == 0) {
            if (
                a > 1 && b > 1
                    && a * b == 0xce85fc3d3461961ebf9118abc232750589114169e9c5cb601b0f50a4e601
            ) {
                assert(false);
            }
        } else if (mode == 1) {
            if (
                a > 1 && b > 1
                    && a * b == 0xce85fc3d3461961ebf9118abc232750589114169e9c5cb601b0f50a4e603
            ) {
                assert(false);
            }
        } else {
            if (
                a > 1 && b > 1
                    && a * b == 0xce85fc3d3461961ebf9118abc232750589114169e9c5cb601b0f50a4e607
            ) {
                assert(false);
            }
        }
    }
}
"#,
    );
    prj.update_config(|config| {
        config.symbolic.integer_encoding = foundry_config::SymbolicIntegerEncoding::Off;
    });
    cmd.arg("build").assert_success();

    let base_path = std::env::var("PATH").unwrap();

    // 1. Bitwuzla >= 0.10.0 reuses one persistent process across `(reset)` with quoted echo output.
    let bin_v10 = prj.root().join("bin-v10");
    std::fs::create_dir(&bin_v10).unwrap();
    let v10_pids = prj.root().join("bitwuzla-v10.pids");
    let bitwuzla_v10 = bin_v10.join("bitwuzla");
    std::fs::write(
        &bitwuzla_v10,
        format!(
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then
    printf '0.10.0\n'
    exit 0
fi
printf '%s\n' "$$" >> '{}'
while IFS= read -r line; do
    case "$line" in
        "(check-sat)") printf 'unsat\n' ;;
        "(echo \"foundry-query-complete\")") printf '"foundry-query-complete"\n' ;;
    esac
done
"#,
            v10_pids.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&bitwuzla_v10, std::fs::Permissions::from_mode(0o755)).unwrap();

    cmd.forge_fuse().env("PATH", format!("{}:{base_path}", bin_v10.display()));
    let output = cmd
        .args([
            "test",
            "--symbolic",
            "--json",
            "--symbolic-solver",
            "bitwuzla",
            "--match-contract",
            "SymbolicPersistentSession",
        ])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "checkMultiQuery(uint256,uint256,uint8)");
    assert_eq!(result["symbolic"]["status"], "pass", "{result}");
    let smt_queries = result["symbolic"]["solver"]["stats"]["smt_queries"].as_u64().unwrap();
    assert!(smt_queries >= 2, "expected multiple SMT queries, got {result}");
    let pids = std::fs::read_to_string(&v10_pids).unwrap();
    assert_eq!(
        pids.lines().count(),
        1,
        "expected bitwuzla >= 0.10.0 to reuse one persistent session across {smt_queries} queries, got:\n{pids}"
    );

    // 2. Bitwuzla < 0.10.0 stays one-shot per query to avoid the upstream `(reset)` UAF.
    let bin_v09 = prj.root().join("bin-v09");
    std::fs::create_dir(&bin_v09).unwrap();
    let v09_pids = prj.root().join("bitwuzla-v09.pids");
    let bitwuzla_v09 = bin_v09.join("bitwuzla");
    std::fs::write(
        &bitwuzla_v09,
        format!(
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then
    printf '0.9.1\n'
    exit 0
fi
printf '%s\n' "$$" >> '{}'
cat >/dev/null
printf 'unsat\n'
"#,
            v09_pids.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&bitwuzla_v09, std::fs::Permissions::from_mode(0o755)).unwrap();

    cmd.forge_fuse().env("PATH", format!("{}:{base_path}", bin_v09.display()));
    let output = cmd
        .args([
            "test",
            "--symbolic",
            "--json",
            "--symbolic-solver",
            "bitwuzla",
            "--match-contract",
            "SymbolicPersistentSession",
        ])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "checkMultiQuery(uint256,uint256,uint8)");
    assert_eq!(result["symbolic"]["status"], "pass", "{result}");
    let smt_queries = result["symbolic"]["solver"]["stats"]["smt_queries"].as_u64().unwrap();
    assert!(smt_queries >= 2, "expected multiple SMT queries, got {result}");
    let pids = std::fs::read_to_string(&v09_pids).unwrap();
    assert_eq!(
        pids.lines().count() as u64,
        smt_queries,
        "expected bitwuzla 0.9.1 to spawn one process per query, got:\n{pids}"
    );

    // 3. Portfolio mode reuses persistent sessions for both z3 and bitwuzla >= 0.10.0.
    let bin_port = prj.root().join("bin-port");
    std::fs::create_dir(&bin_port).unwrap();
    let port_z3_pids = prj.root().join("port-z3.pids");
    let port_bz_pids = prj.root().join("port-bz.pids");
    let mock_z3 = bin_port.join("z3");
    std::fs::write(
        &mock_z3,
        format!(
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then
    printf 'Z3 version 4.13.0\n'
    exit 0
fi
printf '%s\n' "$$" >> '{}'
while IFS= read -r line; do
    case "$line" in
        "(check-sat)") printf 'unsat\n' ;;
        "(echo \"foundry-query-complete\")") printf 'foundry-query-complete\n' ;;
    esac
done
"#,
            port_z3_pids.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&mock_z3, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mock_bz = bin_port.join("bitwuzla");
    std::fs::write(
        &mock_bz,
        format!(
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then
    printf '0.11.0\n'
    exit 0
fi
printf '%s\n' "$$" >> '{}'
while IFS= read -r line; do
    case "$line" in
        "(check-sat)") printf 'unsat\n' ;;
        "(echo \"foundry-query-complete\")") printf '"foundry-query-complete"\n' ;;
    esac
done
"#,
            port_bz_pids.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&mock_bz, std::fs::Permissions::from_mode(0o755)).unwrap();

    cmd.forge_fuse().env("PATH", format!("{}:{base_path}", bin_port.display()));
    let output = cmd
        .args([
            "test",
            "--symbolic",
            "--json",
            "--symbolic-solver-portfolio",
            "z3,bitwuzla",
            "--match-contract",
            "SymbolicPersistentSession",
        ])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "checkMultiQuery(uint256,uint256,uint8)");
    assert_eq!(result["symbolic"]["status"], "pass", "{result}");
    let smt_queries = result["symbolic"]["solver"]["stats"]["smt_queries"].as_u64().unwrap();
    assert!(smt_queries >= 2, "expected multiple SMT queries, got {result}");
    let z3_pids = std::fs::read_to_string(&port_z3_pids).unwrap();
    let bz_pids = std::fs::read_to_string(&port_bz_pids).unwrap();
    assert_eq!(
        z3_pids.lines().count(),
        1,
        "expected z3 portfolio session reuse across {smt_queries} queries, got:\n{z3_pids}"
    );
    assert_eq!(
        bz_pids.lines().count(),
        1,
        "expected bitwuzla portfolio session reuse across {smt_queries} queries, got:\n{bz_pids}"
    );

    // 4. A crashed persistent session falls back to a one-shot process cleanly.
    let bin_crash = prj.root().join("bin-crash");
    std::fs::create_dir(&bin_crash).unwrap();
    let mock_crash = bin_crash.join("bitwuzla");
    std::fs::write(
        &mock_crash,
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then
    printf '0.10.0\n'
    exit 0
fi
IFS= read -r first_line || exit 1
if [ "$first_line" = "(reset)" ]; then
    exit 1
fi
cat >/dev/null
printf 'unsat\n'
"#,
    )
    .unwrap();
    std::fs::set_permissions(&mock_crash, std::fs::Permissions::from_mode(0o755)).unwrap();

    cmd.forge_fuse().env("PATH", format!("{}:{base_path}", bin_crash.display()));
    let output = cmd
        .args([
            "test",
            "--symbolic",
            "--json",
            "--symbolic-solver",
            "bitwuzla",
            "--match-contract",
            "SymbolicPersistentSession",
        ])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "checkMultiQuery(uint256,uint256,uint8)");
    assert_eq!(result["symbolic"]["status"], "pass", "{result}");
}

#[cfg(unix)]
#[forgetest_init]
fn symbolic_portfolio_first_unsat_opt_in_and_crosscheck(prj: _, cmd: _) {
    let write_script = |name: &str, body: &str| {
        let path = prj.root().join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    };

    prj.add_test(
        "SymbolicPortfolioUnsat.t.sol",
        r#"
contract SymbolicPortfolioUnsat {
    function checkHardProduct(uint128 a, uint128 b) public pure {
        unchecked {
            assert(uint256(a) * uint256(b) != 0xce85fc3d3461961ebf9118abc232750589114169e9c5cb601b0f50a4e601);
        }
    }

    function checkSatProduct(uint128 a, uint128 b) public pure {
        unchecked {
            // 0x100000003 * 0x100000005 = 0x1000000080000000f
            assert(a <= 1 || b <= 1 || uint256(a) * uint256(b) != 0x1000000080000000f);
        }
    }

    function checkMultiQueryPromotion(uint128 a, uint128 b, uint8 mode) public pure {
        unchecked {
            if (mode == 0) {
                assert(uint256(a) * uint256(b) != 0xce85fc3d3461961ebf9118abc232750589114169e9c5cb601b0f50a4e601);
            } else if (mode == 1) {
                assert(uint256(a) * uint256(b) != 0xce85fc3d3461961ebf9118abc232750589114169e9c5cb601b0f50a4e603);
            } else if (mode == 2) {
                assert(uint256(a) * uint256(b) != 0xce85fc3d3461961ebf9118abc232750589114169e9c5cb601b0f50a4e607);
            } else if (mode == 3) {
                assert(uint256(a) * uint256(b) != 0xce85fc3d3461961ebf9118abc232750589114169e9c5cb601b0f50a4e609);
            } else {
                assert(uint256(a) * uint256(b) != 0xce85fc3d3461961ebf9118abc232750589114169e9c5cb601b0f50a4e60b);
            }
        }
    }
}
"#,
    );

    let fast_unsat = write_script(
        "fast-unsat.sh",
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then exit 0; fi\ncat >/dev/null\nprintf 'unsat\\n'\n",
    );
    let valid_sat = write_script(
        "valid-sat.sh",
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then exit 0; fi
q=$(cat)
if printf '%s' "$q" | grep -q '(get-model)'; then
    vars=$(printf '%s\n' "$q" | sed -n 's/^(declare-fun \([^ ]*\) () (_ BitVec [0-9]*))$/\1/p')
    v1=$(printf '%s\n' "$vars" | sed -n '1p')
    v2=$(printf '%s\n' "$vars" | sed -n '2p')
    printf 'sat\n(\n  (define-fun %s () (_ BitVec 256) #x0000000000000000000000000000000000000000000000000000000100000003)\n  (define-fun %s () (_ BitVec 256) #x0000000000000000000000000000000000000000000000000000000100000005)\n)\n' "$v1" "$v2"
else
    printf 'sat\n'
fi
"#,
    );

    // 1. Default (`solver_portfolio_first_unsat = false`): a fast `unsat` still launches the
    // staged second solver so a valid `sat` counterexample overrides a wrong `unsat`.
    prj.update_config(|config| {
        config.symbolic.solver_portfolio =
            vec![fast_unsat.display().to_string(), valid_sat.display().to_string()];
        config.symbolic.solver_portfolio_first_unsat = false;
        config.symbolic.timeout = Some(5);
    });
    let out = cmd
        .args([
            "test",
            "--symbolic",
            "--json",
            "--match-contract",
            "SymbolicPortfolioUnsat",
            "--match-test",
            "checkSatProduct",
        ])
        .assert_failure()
        .get_output()
        .clone();
    let res = json_test_result(&out.stdout, "checkSatProduct(uint128,uint128)");
    assert_eq!(res["symbolic"]["status"], "fail_counterexample", "{res}");
    assert_eq!(res["symbolic"]["replay"]["status"], "confirmed", "{res}");

    // 2. Opt-in (`solver_portfolio_first_unsat = true`): fast `unsat` wins immediately and never
    // launches pending staged solvers.
    let started_marker = prj.root().join("slow-staged.started");
    let slow_staged = write_script(
        "slow-staged.sh",
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then exit 0; fi\ntouch \"{}\"\ncat >/dev/null\nsleep 10\nprintf 'unsat\\n'\n",
            started_marker.display()
        ),
    );
    prj.update_config(|config| {
        config.symbolic.solver_portfolio =
            vec![fast_unsat.display().to_string(), slow_staged.display().to_string()];
        config.symbolic.solver_portfolio_first_unsat = true;
        config.symbolic.timeout = Some(2);
    });
    cmd.forge_fuse();
    let out = cmd
        .args([
            "test",
            "--symbolic",
            "--symbolic-dump-smt",
            "--json",
            "--match-contract",
            "SymbolicPortfolioUnsat",
            "--match-test",
            "checkHardProduct",
        ])
        .assert_success()
        .get_output()
        .clone();
    let res = json_test_result(&out.stdout, "checkHardProduct(uint128,uint128)");
    assert_eq!(res["symbolic"]["status"], "pass", "{res}");
    assert!(res["symbolic"]["solver"]["stats"]["smt_queries"].as_u64() > Some(0), "{res}");
    assert!(!started_marker.exists(), "staged solver should not start after fast unsat");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("unsat in") && stderr.contains("winner"), "{stderr}");
    assert!(stderr.contains("not-started"), "{stderr}");

    // 3. Opt-in: rescue `unsat` cancels an in-flight stalled leader instead of waiting for timeout.
    let stalled_leader = write_script(
        "stalled-leader.sh",
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then exit 0; fi\ncat >/dev/null\nexec sleep 10\n",
    );
    prj.update_config(|config| {
        config.symbolic.solver_portfolio =
            vec![stalled_leader.display().to_string(), fast_unsat.display().to_string()];
        config.symbolic.solver_portfolio_first_unsat = true;
        config.symbolic.timeout = Some(10);
    });
    let start = Instant::now();
    cmd.forge_fuse();
    let out = cmd
        .args([
            "test",
            "--symbolic",
            "--symbolic-dump-smt",
            "--json",
            "--match-contract",
            "SymbolicPortfolioUnsat",
            "--match-test",
            "checkHardProduct",
        ])
        .assert_success()
        .get_output()
        .clone();
    let elapsed = start.elapsed();
    let res = json_test_result(&out.stdout, "checkHardProduct(uint128,uint128)");
    assert_eq!(res["symbolic"]["status"], "pass", "{res}");
    assert!(elapsed < Duration::from_secs(5), "rescue unsat took {elapsed:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("cancelled in"), "{stderr}");
    assert!(stderr.contains("unsat in") && stderr.contains("winner"), "{stderr}");

    // 4. Opt-in: invalid `sat` model followed by `unsat` still fails closed.
    let bad_model = write_script(
        "bad-model.sh",
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then exit 0; fi\nq=$(cat)\nif printf '%s' \"$q\" | grep -q '(get-model)'; then printf 'sat\\n()\\n'; else printf 'sat\\n'; fi\n",
    );
    let model_unsat = write_script(
        "model-unsat.sh",
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then exit 0; fi\nq=$(cat)\nif printf '%s' \"$q\" | grep -q '(get-model)'; then printf 'unsat\\n'; else printf 'sat\\n'; fi\n",
    );
    prj.update_config(|config| {
        config.symbolic.solver_portfolio =
            vec![bad_model.display().to_string(), model_unsat.display().to_string()];
        config.symbolic.solver_portfolio_first_unsat = true;
        config.symbolic.timeout = Some(5);
    });
    cmd.forge_fuse();
    let out = cmd
        .args([
            "test",
            "--symbolic",
            "--json",
            "--match-contract",
            "SymbolicPortfolioUnsat",
            "--match-test",
            "checkHardProduct",
        ])
        .assert_failure()
        .get_output()
        .clone();
    let res = json_test_result(&out.stdout, "checkHardProduct(uint128,uint128)");
    assert_eq!(res["symbolic"]["status"], "incomplete", "{res}");
    assert_eq!(res["symbolic"]["incomplete"]["kind"], "error", "{res}");
    assert!(
        res["symbolic"]["incomplete"]["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("solver model does not satisfy path constraints")),
        "{res}"
    );

    // 5. Opt-in: the leader wins query 1 fast (<100ms, positive speed bonus) and stalls on query 2
    // so the rescue solver overtakes it after 120ms (zero speed bonus, score 8000). Without
    // `overtaken` decay the leader's faster query-1 win (>8000) deterministically keeps it in slot
    // #1 on query 3; with `overtaken` decay its decayed score (<=7700) drops below 8000 so the
    // rescue solver moves to slot #1 for queries 3..5 and the leader is not launched again.
    let leader_count = prj.root().join("leader-wins-then-stalls.count");
    let leader_wins_then_stalls = write_script(
        "leader-wins-then-stalls.sh",
        &format!(
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then exit 0; fi
printf 'x\n' >> "{count}"
n=$(wc -l < "{count}" | tr -d ' ')
cat >/dev/null
if [ "$n" -gt 1 ]; then
    exec sleep 10
fi
printf 'unsat\n'
"#,
            count = leader_count.display()
        ),
    );
    let rescue_count = prj.root().join("rescue-unsat.count");
    let rescue_unsat = write_script(
        "rescue-unsat.sh",
        &format!(
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then exit 0; fi
printf 'x\n' >> "{count}"
n=$(wc -l < "{count}" | tr -d ' ')
cat >/dev/null
if [ "$n" -eq 1 ]; then
    sleep 0.12
fi
printf 'unsat\n'
"#,
            count = rescue_count.display()
        ),
    );
    prj.update_config(|config| {
        config.symbolic.solver_portfolio =
            vec![leader_wins_then_stalls.display().to_string(), rescue_unsat.display().to_string()];
        config.symbolic.solver_portfolio_first_unsat = true;
        config.symbolic.timeout = Some(10);
    });
    cmd.forge_fuse();
    let out = cmd
        .args([
            "test",
            "--symbolic",
            "--json",
            "--match-contract",
            "SymbolicPortfolioUnsat",
            "--match-test",
            "checkMultiQueryPromotion",
        ])
        .assert_success()
        .get_output()
        .clone();
    let res = json_test_result(&out.stdout, "checkMultiQueryPromotion(uint128,uint128,uint8)");
    assert_eq!(res["symbolic"]["status"], "pass", "{res}");
    let smt_queries = res["symbolic"]["solver"]["stats"]["smt_queries"].as_u64().unwrap();
    assert_eq!(smt_queries, 5, "expected 5 SMT queries, got {res}");
    let launches = std::fs::read_to_string(&leader_count).unwrap().lines().count();
    assert_eq!(
        launches, 2,
        "expected leader to be demoted after 1 overtake despite faster query-1 win, launched {launches} times across {smt_queries} queries"
    );
}

// Yices before 2.7 prints a model as `(= <name> <value>)` instead of `define-fun`.
#[cfg(unix)]
#[forgetest_init]
fn symbolic_reads_models_of_old_yices(prj: _, cmd: _) {
    let bin = prj.root().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let solver = bin.join("yices-smt2");
    std::fs::write(
        &solver,
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then printf 'Yices 2.6.4\n'; exit 0; fi
query=$(cat)
printf 'sat\n'
case "$query" in *"(get-model)"*) ;; *) exit 0 ;; esac
value=909587456804492057758373331930282677
printf '%s\n' "$query" | sed -n 's/^(declare-fun \([^ ]*\) .*/\1/p' | while read -r name; do
    printf '(= %s (_ bv%s 256))\n' "$name" "$value"
    value=803833526154743382482527532547625933
done
"#,
    )
    .unwrap();
    std::fs::set_permissions(&solver, std::fs::Permissions::from_mode(0o755)).unwrap();
    prj.update_config(|config| {
        config.symbolic.integer_encoding = foundry_config::SymbolicIntegerEncoding::Off;
        config.symbolic.solver = "yices".to_string();
    });
    prj.add_test(
        "SymbolicYicesModel.t.sol",
        r#"
contract SymbolicYicesModel {
    // The local witness search does not find the two prime factors.
    function checkFactor(uint128 a, uint128 b) public pure {
        if (a > 1 && b > 1) {
            assert(uint256(a) * b != 0x69f01dced1399ee0c032eb593b5f49a20be45add27b1a1f58977263a71f1);
        }
    }
}
"#,
    );

    let path = std::env::var_os("PATH").unwrap();
    let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path)));
    cmd.env("PATH", path.unwrap());
    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicYicesModel"))).failure().stdout_eq(
        str![[r#"
...
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkFactor(uint128,uint128) ([METRICS])
...
"#]],
    );
}
