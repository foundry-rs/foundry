use super::symbolic_helpers::{
    assert_symbolic, assert_symbolic_engine, assert_symbolic_engine_witness,
    assert_symbolic_witness, json_test_result, read_artifact_ref, symbolic_contract,
    symbolic_contract_json, symbolic_test, symbolic_test_json,
};
use alloy_primitives::address;
use foundry_config::{InvariantDepthMode, SymbolicStorageLayout};
use foundry_test_utils::{TestCommand, forgetest_init, str, util::OutputExt};
use serde_json::Value;
use std::ffi::OsStr;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

#[forgetest_init]
fn symbolic_invariant_runs_before_fuzz_campaign(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 0);

    prj.add_test(
        "SymbolicInvariantRuns.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicInvariantTarget {
    uint256 public counter;

    function bump(uint8 amount) external {
        if (amount == 7) {
            counter = 1;
        }
    }
}

contract SymbolicInvariantRuns is Test {
    SymbolicInvariantTarget target;

    function setUp() public {
        target = new SymbolicInvariantTarget();
        targetContract(address(target));
    }

    /// forge-config: default.symbolic.invariant_depth = 1
    function invariant_counterStaysZero() public view {
        assertEq(target.counter(), 0);
    }
}
"#,
    );

    assert_symbolic_engine_witness(cmd.args(symbolic_test("invariant_counterStaysZero")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicInvariantRuns.t.sol:SymbolicInvariantRuns
[FAIL: assertion failed: 1 != 0]
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=bump(uint8) [ARGS]
 invariant_counterStaysZero() (runs: 1, calls: 1, reverts: 0)
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/SymbolicInvariantRuns.t.sol:SymbolicInvariantRuns
...
"#]]);
}

#[forgetest_init]
fn symbolic_invariant_ignores_bool_return(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 0);

    prj.add_test(
        "SymbolicInvariantBoolReturn.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicBoolReturnTarget {
    uint256 public counter;

    function bump() external {
        counter = 1;
    }
}

contract SymbolicInvariantBoolReturn is Test {
    function setUp() public {
        targetContract(address(new SymbolicBoolReturnTarget()));
        targetSender(address(this));
    }

    /// forge-config: default.symbolic.invariant_depth = 1
    function invariant_alwaysFalseButNeverAsserts() public pure returns (bool) {
        return false;
    }
}
"#,
    );

    let result = invariant_result(&mut cmd, "invariant_alwaysFalseButNeverAsserts", true);
    assert_eq!(result["status"], "Success");
    assert_eq!(result["symbolic"]["status"], "pass", "{}", result["symbolic"]["incomplete"]);
}

#[forgetest_init]
fn symbolic_invariant_safe_still_runs_fuzz_campaign(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicInvariantSafeRunsFuzz.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicSafeThenFuzzTarget {
    uint256 public count;

    function step() external {
        count++;
    }
}

contract SymbolicInvariantSafeRunsFuzz is Test {
    SymbolicSafeThenFuzzTarget target;

    function setUp() public {
        target = new SymbolicSafeThenFuzzTarget();
        bytes4[] memory selectors = new bytes4[](1);
        selectors[0] = target.step.selector;
        targetSelector(FuzzSelector({addr: address(target), selectors: selectors}));
        targetContract(address(target));
        targetSender(address(this));
    }

    // Symbolic checks the one-call prefix; invariant fuzzing must still run the two-call case.
    /// forge-config: default.symbolic.invariant_depth = 1
    /// forge-config: default.invariant.runs = 1
    /// forge-config: default.invariant.depth = 2
    function invariant_countBelowTwo() public view {
        assertLt(target.count(), 2);
    }
}
"#,
    );

    let result = invariant_result(&mut cmd, "invariant_countBelowTwo", false);
    assert_eq!(result["status"], "Failure");
    assert_eq!(result["symbolic"]["status"], "pass");
    assert_eq!(result["kind"]["Invariant"]["runs"], 1);
    assert_eq!(result["kind"]["Invariant"]["calls"], 2);
    assert_eq!(result["kind"]["Invariant"]["reverts"], 0);
}

#[forgetest_init]
fn symbolic_invariant_replays_setup_arbitrary_storage(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 0);

    prj.add_test(
        "SymbolicInvariantSetupStorage.t.sol",
        r#"
import "forge-std/Test.sol";

interface ArbitraryStorageVm {
    function setArbitraryStorage(address target) external;
}

contract ExternalStore {
    uint256 public value;
}

contract StorageBackedTarget {
    ExternalStore store;
    bool public hit;

    constructor(ExternalStore store_) {
        store = store_;
    }

    function useStore() external {
        require(store.value() == 42);
        hit = true;
    }
}

contract SymbolicInvariantSetupStorage is Test {
    ExternalStore store;
    StorageBackedTarget target;

    function setUp() public {
        store = new ExternalStore();
        target = new StorageBackedTarget(store);
        ArbitraryStorageVm(address(vm)).setArbitraryStorage(address(store));
        targetContract(address(target));
    }

    /// forge-config: default.symbolic.invariant_depth = 1
    function invariant_notHit() public view {
        require(!target.hit(), "hit");
    }
}
"#,
    );

    let result = invariant_result(&mut cmd, "invariant_notHit", false);
    assert_eq!(result["status"], "Failure");
    assert_eq!(result["symbolic"]["status"], "fail_counterexample");

    let failures = result["invariant_failures"].as_array().expect("invariant failures");
    let failure = failures.first().expect("invariant failure");
    let artifact_ref = &failure["artifact"];
    let artifact = read_artifact_ref(artifact_ref);
    assert_eq!(artifact["invariant_failure"]["kind"], "predicate");
    assert_eq!(artifact["invariant_failure"]["name"], "invariant_notHit");
    assert!(artifact["invariant_failure"]["site"].is_object());
    assert_eq!(artifact["storage"].as_array().expect("storage assignments").len(), 1);
    assert_eq!(artifact["storage"][0]["value"], "0x2a");

    let persisted_failure_path = prj
        .root()
        .join("cache/invariant/failures/SymbolicInvariantSetupStorage/invariants/invariant_notHit");

    assert_symbolic_witness(cmd.forge_fuse().args([
        "fuzz",
        "replay",
        "--mc",
        "SymbolicInvariantSetupStorage",
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicInvariantSetupStorage.t.sol:SymbolicInvariantSetupStorage
[FAIL: hit]
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=useStore() [ARGS]
 invariant_notHit() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
    let persisted_failure: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&persisted_failure_path).unwrap()).unwrap();
    assert_eq!(persisted_failure["failure_site"], artifact["invariant_failure"]["site"]);

    cmd.forge_fuse().args(["test", "--rerun"]);
    assert_symbolic_witness(&mut cmd).failure().stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicInvariantSetupStorage.t.sol:SymbolicInvariantSetupStorage
[FAIL: hit]
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=useStore() [ARGS]
 invariant_notHit() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);

    let artifact_path = artifact_ref["path"].as_str().expect("artifact path").to_string();
    assert_symbolic_witness(cmd.forge_fuse().args([
        "test",
        "--replay-symbolic-artifact",
        &artifact_path,
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicInvariantSetupStorage.t.sol:SymbolicInvariantSetupStorage
[FAIL: hit]
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=useStore() [ARGS]
 invariant_notHit() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_secondary_replay_preserves_storage(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 0);

    prj.add_test(
        "SymbolicSecondaryStorage.t.sol",
        r#"
import "forge-std/Test.sol";

interface ArbitraryStorageVm {
    function setArbitraryStorage(address target) external;
}

contract SecondaryExternalStore {
    uint256 public value;
}

contract SecondaryStorageTarget {
    SecondaryExternalStore store;
    bool public hit;
    bool public anchorHit;

    constructor(SecondaryExternalStore store_) {
        store = store_;
    }

    function useStore() external {
        require(store.value() == 42);
        hit = true;
    }

    function breakAnchor() external {
        anchorHit = true;
    }
}

contract SymbolicSecondaryStorage is Test {
    SecondaryExternalStore store;
    SecondaryStorageTarget target;

    function setUp() public {
        store = new SecondaryExternalStore();
        target = new SecondaryStorageTarget(store);
        ArbitraryStorageVm(address(vm)).setArbitraryStorage(address(store));
        targetContract(address(target));
    }

    function invariant_anchor() public view {
        require(!target.anchorHit(), "anchor hit");
    }

    /// forge-config: default.symbolic.invariant_depth = 1
    function invariant_secondary() public view {
        require(!target.hit(), "hit");
    }
}
"#,
    );

    let result = invariant_result(&mut cmd, "invariant_secondary", false);
    let artifact_ref = &result["invariant_failures"][0]["artifact"];
    let original_artifact = read_artifact_ref(artifact_ref);
    assert_eq!(original_artifact["invariant_failure"]["kind"], "predicate");
    assert_eq!(original_artifact["invariant_failure"]["name"], "invariant_secondary");
    assert!(original_artifact["invariant_failure"]["site"].is_object());

    let persisted = prj
        .root()
        .join("cache/invariant/failures/SymbolicSecondaryStorage/invariants/invariant_secondary");
    let persisted_anchor = prj
        .root()
        .join("cache/invariant/failures/SymbolicSecondaryStorage/invariants/invariant_anchor");
    let original: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&persisted).unwrap()).unwrap();
    assert_eq!(original["storage"].as_array().expect("storage assignments").len(), 1);
    assert_eq!(original["storage"][0]["value"], "0x2a");

    for _ in 0..2 {
        let output = cmd
            .forge_fuse()
            .args(symbolic_test_json("invariant_"))
            .assert_failure()
            .get_output()
            .stdout
            .clone();
        let result = json_test_result(&output, "invariant_anchor()");
        assert_eq!(result["symbolic"]["status"], "fail_counterexample");
        let failures = result["invariant_failures"].as_array().expect("invariant failures");
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0]["name"], "invariant_anchor");
        assert_eq!(failures[0]["reason"], "anchor hit");

        let result = json_test_result(&output, "invariant_secondary()");
        assert_eq!(result["status"], "Failure");
        assert_eq!(result["reason"], "hit");
        assert_eq!(result["counterexample"]["Sequence"][1][0]["func_name"], "useStore");

        let replayed: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&persisted).unwrap()).unwrap();
        assert_eq!(replayed, original);

        let replayed_artifact = read_artifact_ref(artifact_ref);
        assert_eq!(replayed_artifact["invariant_failure"], original_artifact["invariant_failure"]);

        std::fs::remove_file(&persisted_anchor).unwrap();
    }
}

#[forgetest_init]
fn symbolic_predicate_artifact_rejects_handler_assertion_replay(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 0);

    let test_path = prj.add_test(
        "SymbolicPredicateArtifactOrigin.t.sol",
        r#"
import "forge-std/Test.sol";

contract PredicateArtifactTarget {
    bool public hit;

    function trigger() external {
        hit = true;
    }
}

contract SymbolicPredicateArtifactOrigin is Test {
    PredicateArtifactTarget target;

    function setUp() public {
        target = new PredicateArtifactTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    /// forge-config: default.symbolic.invariant_depth = 1
    function invariant_notHit() public view {
        require(!target.hit(), "hit");
    }
}
"#,
    );

    let result = invariant_result(&mut cmd, "invariant_notHit", false);
    assert_eq!(result["symbolic"]["status"], "fail_counterexample");
    let artifact_path = result["invariant_failures"][0]["artifact"]["path"]
        .as_str()
        .expect("predicate artifact path")
        .to_string();
    let artifact = read_artifact_ref(&result["invariant_failures"][0]["artifact"]);

    let mut missing_site_artifact = artifact.clone();
    missing_site_artifact["invariant_failure"]
        .as_object_mut()
        .expect("predicate failure object")
        .remove("site");
    std::fs::write(&artifact_path, serde_json::to_vec_pretty(&missing_site_artifact).unwrap())
        .unwrap();
    let missing_site_result = json_result(
        &mut cmd,
        ["test", "--json", "--replay-symbolic-artifact", &artifact_path],
        false,
        "invariant_notHit()",
    );
    assert!(
        missing_site_result["reason"]
            .as_str()
            .expect("missing-site replay mismatch reason")
            .contains("does not identify an exact predicate failure site"),
        "{missing_site_result}"
    );
    std::fs::write(&artifact_path, serde_json::to_vec_pretty(&artifact).unwrap()).unwrap();

    std::fs::write(
        test_path,
        r#"
import "forge-std/Test.sol";

contract PredicateArtifactTarget {
    bool public hit;

    function trigger() external {
        hit = !hit;
        assert(false);
    }
}

contract SymbolicPredicateArtifactOrigin is Test {
    PredicateArtifactTarget target;

    function setUp() public {
        target = new PredicateArtifactTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    function invariant_notHit() public view {
        require(!target.hit(), "hit");
    }
}
"#,
    )
    .unwrap();

    let replay_result = json_result(
        &mut cmd,
        ["test", "--json", "--replay-symbolic-artifact", &artifact_path],
        false,
        "invariant_notHit()",
    );
    assert!(
        replay_result["reason"]
            .as_str()
            .expect("replay mismatch reason")
            .contains("different failure origin than the stored predicate"),
        "{replay_result}"
    );
}

#[forgetest_init]
fn symbolic_invariant_handler_failure_stays_handler(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.invariant.fail_on_revert = false;
        config.invariant.corpus.corpus_dir = Some("inv_corpus".into());
    });
    prj.add_test(
        "SymbolicInvariantHandlerFailure.t.sol",
        r#"
pragma solidity ^0.8.20;

import "forge-std/Test.sol";

interface ArbitraryStorageVm {
    function setArbitraryStorage(address target) external;
}

contract HandlerStore {
    uint256 public value;
}

contract NestedHandlerAssertion {
    function boom() external pure {
        assert(false);
    }
}

contract SymbolicInvariantHandlerFailureTarget {
    HandlerStore store;
    NestedHandlerAssertion nested;
    uint256 sink;

    constructor(HandlerStore store_) {
        store = store_;
        nested = new NestedHandlerAssertion();
    }

    function boom(uint8 x) external {
        sink = x;
        if (x == 7 && store.value() == 42) {
            nested.boom();
        }
    }
}

contract SymbolicInvariantHandlerFailure is Test {
    HandlerStore store;
    SymbolicInvariantHandlerFailureTarget target;

    function setUp() public {
        store = new HandlerStore();
        target = new SymbolicInvariantHandlerFailureTarget(store);
        ArbitraryStorageVm(address(vm)).setArbitraryStorage(address(store));
        bytes4[] memory selectors = new bytes4[](1);
        selectors[0] = target.boom.selector;
        targetSelector(FuzzSelector({addr: address(target), selectors: selectors}));
        targetContract(address(target));
    }

    /// forge-config: default.symbolic.invariant_depth = 1
    function invariant_ok() public pure {}
}
"#,
    );

    let result = invariant_result(&mut cmd, "invariant_ok", false);
    assert_eq!(result["status"], "Failure");
    assert_eq!(result["symbolic"]["status"], "fail_counterexample");
    assert!(result["kind"].get("Invariant").is_some());
    assert!(result["kind"].get("Symbolic").is_none());
    assert!(
        result
            .get("invariant_failures")
            .and_then(|value| value.as_array())
            .is_none_or(Vec::is_empty)
    );

    let handler_failures =
        result["invariant_handler_failures"].as_array().expect("handler failures");
    assert_eq!(handler_failures.len(), 1);
    let handler_failure = &handler_failures[0];
    assert_eq!(handler_failure["kind"], "handler");
    assert!(
        handler_failure["name"]
            .as_str()
            .expect("handler name")
            .ends_with("SymbolicInvariantHandlerFailureTarget::boom"),
        "{handler_failure}"
    );
    assert!(
        handler_failure["reason"].as_str().expect("handler reason").contains("assertion failed"),
        "{handler_failure}"
    );
    let artifact_ref = &handler_failure["artifact"];
    let artifact_path = artifact_ref["path"].as_str().expect("artifact path").to_string();
    let artifact = read_artifact_ref(artifact_ref);
    assert_eq!(artifact["invariant_failure"]["kind"], "handler");
    assert!(
        artifact["invariant_failure"]["name"]
            .as_str()
            .expect("artifact handler name")
            .ends_with("SymbolicInvariantHandlerFailureTarget::boom"),
        "{artifact}"
    );
    assert_eq!(artifact["storage"].as_array().expect("storage assignments").len(), 1);
    assert_eq!(artifact["storage"][0]["value"], "0x2a");

    let rerun_result =
        json_result(&mut cmd, ["test", "--json", "--rerun"], false, "invariant_ok()");
    assert!(
        rerun_result
            .get("invariant_failures")
            .and_then(|value| value.as_array())
            .is_none_or(Vec::is_empty),
        "{rerun_result}"
    );
    let rerun_handler_failures =
        rerun_result["invariant_handler_failures"].as_array().expect("rerun handler failures");
    assert_eq!(rerun_handler_failures.len(), 1);
    assert_eq!(rerun_handler_failures[0]["kind"], "handler");

    let replay_result = json_result(
        &mut cmd,
        ["test", "--json", "--replay-symbolic-artifact", &artifact_path],
        false,
        "invariant_ok()",
    );
    assert!(
        replay_result
            .get("invariant_failures")
            .and_then(|value| value.as_array())
            .is_none_or(Vec::is_empty),
        "{replay_result}"
    );
    let replay_handler_failures =
        replay_result["invariant_handler_failures"].as_array().expect("replay handler failures");
    assert_eq!(replay_handler_failures.len(), 1);
    assert_eq!(replay_handler_failures[0]["kind"], "handler");

    // Artifacts produced before handler identities were canonicalized stored the innermost
    // reverter. They remain replayable when that exact legacy reverter is observed again.
    let mut legacy_artifact = artifact;
    let outer: alloy_primitives::Address = legacy_artifact["calls"][0]["target"]
        .as_str()
        .expect("outer handler target")
        .parse()
        .unwrap();
    let selector: alloy_primitives::Selector =
        legacy_artifact["invariant_failure"]["selector"].as_str().unwrap().parse().unwrap();
    let legacy_reverter = outer.create(1);
    let mut identity = [0u8; 24];
    identity[..20].copy_from_slice(legacy_reverter.as_slice());
    identity[20..].copy_from_slice(selector.as_slice());
    legacy_artifact["invariant_failure"]["reverter"] =
        serde_json::Value::String(legacy_reverter.to_string());
    legacy_artifact["invariant_failure"]["fingerprint"] =
        serde_json::Value::String(format!("{:#x}", alloy_primitives::keccak256(identity)));
    std::fs::write(&artifact_path, serde_json::to_vec_pretty(&legacy_artifact).unwrap()).unwrap();

    let legacy_replay_result = json_result(
        &mut cmd,
        ["test", "--json", "--replay-symbolic-artifact", &artifact_path],
        false,
        "invariant_ok()",
    );
    let legacy_handler_failures = legacy_replay_result["invariant_handler_failures"]
        .as_array()
        .expect("legacy handler failures");
    assert_eq!(legacy_handler_failures.len(), 1);
    assert!(
        legacy_handler_failures[0]["name"]
            .as_str()
            .expect("legacy handler name")
            .ends_with("SymbolicInvariantHandlerFailureTarget::boom")
    );

    let unrelated_reverter = outer.create(2);
    identity[..20].copy_from_slice(unrelated_reverter.as_slice());
    legacy_artifact["invariant_failure"]["reverter"] =
        serde_json::Value::String(unrelated_reverter.to_string());
    legacy_artifact["invariant_failure"]["fingerprint"] =
        serde_json::Value::String(format!("{:#x}", alloy_primitives::keccak256(identity)));
    std::fs::write(&artifact_path, serde_json::to_vec_pretty(&legacy_artifact).unwrap()).unwrap();
    let unrelated_result = json_result(
        &mut cmd,
        ["test", "--json", "--replay-symbolic-artifact", &artifact_path],
        false,
        "invariant_ok()",
    );
    assert!(
        unrelated_result["reason"].as_str().unwrap().contains("different handler failure site"),
        "{unrelated_result}"
    );
}

#[forgetest_init]
fn symbolic_invariant_suite_checks_each_predicate_after_failure(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 1;
    });

    prj.add_test(
        "SymbolicInvariantMultiPredicate.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicInvariantMultiPredicateTarget {
    uint256 public value;

    function set(uint8 x) external {
        if (x == 7) {
            value = 1;
        }
    }
}

contract SymbolicInvariantMultiPredicate is Test {
    SymbolicInvariantMultiPredicateTarget target;

    function setUp() public {
        target = new SymbolicInvariantMultiPredicateTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    function invariant_anchorBreak() public view {
        assertEq(target.value(), 0);
    }

    function invariant_stillCheckedAfterFailure() public pure {
        assertTrue(true);
    }
}
"#,
    );

    cmd.args(symbolic_contract_json("SymbolicInvariantMultiPredicate"))
        .assert_json_stdout_with_status(
            false,
            str![[r#"
{
  "test/SymbolicInvariantMultiPredicate.t.sol:SymbolicInvariantMultiPredicate": {
    "test_results": {
      "invariant_anchorBreak()": {
        "status": "Failure",
        "symbolic": {
          "status": "fail_counterexample",
          "replay": { "required": true, "status": "confirmed", "reason": null },
          "...": "{...}"
        },
        "...": "{...}"
      },
      "invariant_stillCheckedAfterFailure()": {
        "status": "Success",
        "symbolic": { "status": "pass", "...": "{...}" },
        "kind": { "Invariant": { "runs": 0, "calls": 0, "...": "{...}" } },
        "...": "{...}"
      }
    },
    "...": "{...}"
  }
}
"#]],
        );
}

#[forgetest_init]
fn symbolic_invariant_replays_copied_arbitrary_storage(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 0);

    prj.add_test(
        "SymbolicInvariantCopiedStorage.t.sol",
        r#"
import "forge-std/Test.sol";

interface ArbitraryStorageVm {
    function setArbitraryStorage(address target) external;
    function copyStorage(address from, address to) external;
}

contract ExternalStore {
    uint256 public value;
}

contract StorageBackedTarget {
    ExternalStore store;
    bool public hit;

    constructor(ExternalStore store_) {
        store = store_;
    }

    function useStore() external {
        require(store.value() == 42);
        hit = true;
    }
}

contract SymbolicInvariantCopiedStorage is Test {
    ExternalStore source;
    ExternalStore copy;
    StorageBackedTarget target;

    function setUp() public {
        source = new ExternalStore();
        copy = new ExternalStore();
        target = new StorageBackedTarget(copy);
        ArbitraryStorageVm(address(vm)).setArbitraryStorage(address(source));
        ArbitraryStorageVm(address(vm)).copyStorage(address(source), address(copy));
        targetContract(address(target));
    }

    /// forge-config: default.symbolic.invariant_depth = 1
    function invariant_notHit() public view {
        require(!target.hit(), "hit");
    }
}
"#,
    );

    let stdout = assert_symbolic_engine_witness(cmd.args(symbolic_test("invariant_notHit")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicInvariantCopiedStorage.t.sol:SymbolicInvariantCopiedStorage
[FAIL: hit]
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=useStore() [ARGS]
 invariant_notHit() (runs: 1, calls: 1, reverts: 0)
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]])
        .get_output()
        .stdout_lossy();

    assert!(!stdout.contains("symbolic invariant counterexample did not replay"), "{stdout}");
}

// A copy read in a later call still draws its slot and writes it into the source, over the value
// the handler wrote there: Forge drops the values that invariant checks draw, and a copy slot an
// earlier call wrote back to zero is cold and zero again.
#[forgetest_init]
fn symbolic_invariant_copy_reads_draw_again(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 0);

    prj.add_test(
        "SymbolicInvariantCopyDraws.t.sol",
        r#"
import "forge-std/Test.sol";

interface ArbitraryStorageVm {
    function setArbitraryStorage(address target) external;
    function copyStorage(address from, address to) external;
}

contract Words {
    function readWord(uint256 key) external view returns (uint256 value) {
        assembly {
            value := sload(key)
        }
    }

    function writeWord(uint256 key, uint256 value) external {
        assembly {
            sstore(key, value)
        }
    }
}

contract Handler {
    Words words;
    Words copy;
    bool zeroCopy;
    uint256 public calls;

    constructor(Words words_, Words copy_, bool zeroCopy_) {
        words = words_;
        copy = copy_;
        zeroCopy = zeroCopy_;
    }

    function step() external {
        ++calls;
        if (calls == 1 && zeroCopy) {
            copy.writeWord(5, 7);
            copy.writeWord(5, 0);
        }
        if (calls == 2) {
            words.writeWord(5, 9);
            copy.readWord(5);
        }
    }
}

abstract contract CopyDrawsBase is Test {
    Words words;
    Handler handler;

    function zeroCopy() internal pure virtual returns (bool);

    function setUp() public {
        words = new Words();
        Words copy = new Words();
        handler = new Handler(words, copy, zeroCopy());
        ArbitraryStorageVm(address(vm)).setArbitraryStorage(address(words));
        ArbitraryStorageVm(address(vm)).copyStorage(address(words), address(copy));
        targetContract(address(handler));
    }

    /// forge-config: default.symbolic.invariant_depth = 2
    function invariant_sourceKeepsWrite() public view {
        uint256 value = words.readWord(5);
        if (handler.calls() >= 2) require(value == 9, "overwritten");
    }
}

contract SymbolicInvariantCopyDraws is CopyDrawsBase {
    function zeroCopy() internal pure override returns (bool) {
        return false;
    }
}

contract SymbolicInvariantZeroedCopy is CopyDrawsBase {
    function zeroCopy() internal pure override returns (bool) {
        return true;
    }
}
"#,
    );

    for name in ["SymbolicInvariantCopyDraws", "SymbolicInvariantZeroedCopy"] {
        let stdout = assert_symbolic_engine_witness(cmd.forge_fuse().args([
            "test",
            "--symbolic",
            "--match-contract",
            name,
        ]))
        .failure()
        .stdout_eq(format!(
            "...\nRan 1 test for test/SymbolicInvariantCopyDraws.t.sol:{name}\n[FAIL: overwritten]\n...\n"
        ))
        .get_output()
        .stdout_lossy();

        assert!(!stdout.contains("did not replay"), "{stdout}");
    }
}

#[forgetest_init]
fn symbolic_invariant_replays_initial_state_failure(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.sender = address!("0x000000000000000000000000000000000000ABCD");
    });

    prj.add_test(
        "SymbolicInvariantInitialState.t.sol",
        r#"
import "forge-std/Test.sol";

contract RepairTarget {
    uint256 public x;

    function fix() external {
        x = 1;
    }
}

contract SymbolicInvariantInitialState is Test {
    address constant CALLER = 0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38;
    RepairTarget target;

    function setUp() public {
        target = new RepairTarget();
        targetContract(address(target));
    }

    // Forge calls the predicate from CALLER, not the configured sender, and checks it right
    // after setUp, where the only handler has not repaired `x` yet.
    /// forge-config: default.symbolic.invariant_depth = 1
    function invariant_xIsOne() public view {
        assertEq(msg.sender, CALLER);
        assertEq(tx.origin, CALLER);
        assertEq(target.x(), 1);
    }
}
"#,
    );

    let output = assert_symbolic_engine(cmd.args(symbolic_test_json("invariant_xIsOne")))
        .failure()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "invariant_xIsOne()");
    assert_eq!(result["status"], "Failure");
    assert_eq!(result["symbolic"]["status"], "fail_counterexample");
    assert_eq!(result["symbolic"]["replay"]["status"], "confirmed");
    assert_eq!(result["invariant_failures"][0]["counterexample"]["Sequence"][0], 0);
    assert!(
        result["invariant_failures"][0]["counterexample"]["Sequence"][1]
            .as_array()
            .unwrap()
            .is_empty()
    );
    // An empty sequence has no calls to persist, so no artifact is written.
    assert!(result["invariant_failures"][0].get("artifact").is_none());
    assert!(result["symbolic"].get("artifact").is_none());
}

#[forgetest_init]
fn symbolic_after_invariant_runs_only_at_terminal_depth(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 0);

    prj.add_test(
        "SymbolicAfterInvariantTerminal.t.sol",
        r#"
import "forge-std/Test.sol";

contract ToggleTarget {
    bool public active;

    function step() external {
        active = !active;
    }
}

contract SymbolicAfterInvariantTerminal is Test {
    ToggleTarget target;

    function setUp() public {
        target = new ToggleTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    /// forge-config: default.symbolic.invariant_depth = 2
    /// forge-config: default.invariant.check_interval = 1
    function invariant_ok() public pure {}

    function afterInvariant() public view {
        assertFalse(target.active());
    }
}
"#,
    );

    let result = invariant_result(&mut cmd, "invariant_ok", true);
    assert_eq!(result["status"], "Success");
    assert_eq!(result["symbolic"]["status"], "pass");
}

// Runs of random length can end before `symbolic.invariant_depth` calls, so the checks at the end
// of a run also apply to shorter sequences.
#[forgetest_init]
fn symbolic_invariant_checks_shorter_runs_of_random_length(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.invariant.depth_mode = InvariantDepthMode::Random;
        config.symbolic.invariant_depth = 3;
    });

    prj.add_test(
        "SymbolicInvariantRunLength.t.sol",
        r#"
import "forge-std/Test.sol";

contract RunLengthTarget {
    uint256 public calls;
    uint256 public last;

    function step(uint256 value) external {
        ++calls;
        last = value;
    }
}

abstract contract RunLengthBase is Test {
    RunLengthTarget target;

    function setUp() public {
        target = new RunLengthTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    // Fails only after a single call.
    function checkLast() internal view {
        if (target.last() == 7) assertGt(target.calls(), 1);
    }
}

contract AfterInvariantRunLength is RunLengthBase {
    /// forge-config: default.invariant.min_depth = 0
    function invariant_fromOneCall() public pure {}

    /// forge-config: default.invariant.min_depth = 2
    function invariant_fromTwoCalls() public pure {}

    function afterInvariant() public view {
        // No run ends before its first call, even with a `min_depth` of 0.
        assertGt(target.calls(), 0);
        checkLast();
    }
}

contract FinalCheckRunLength is RunLengthBase {
    // With a `min_depth` above `depth`, every run makes `depth` calls.
    /// forge-config: default.invariant.check_interval = 0
    /// forge-config: default.invariant.depth = 1
    /// forge-config: default.invariant.min_depth = 2
    function invariant_onlyAtEnd() public view {
        checkLast();
    }
}
"#,
    );

    let output =
        cmd.args(symbolic_contract_json("RunLength")).assert_failure().get_output().stdout.clone();
    for name in ["invariant_fromOneCall()", "invariant_onlyAtEnd()"] {
        let result = json_test_result(&output, name);
        assert_eq!(result["symbolic"]["status"], "fail_counterexample", "{name}: {result}");
        let sequence = &result["invariant_failures"][0]["counterexample"]["Sequence"];
        assert_eq!(sequence[0], 1, "{name}: {result}");
    }
    let result = json_test_result(&output, "invariant_fromTwoCalls()");
    assert_eq!(result["symbolic"]["status"], "pass", "{result}");
    // The two paths of `afterInvariant` after two calls do not split the sequence of three calls.
    assert_eq!(result["symbolic"]["solver"]["stats"]["paths"], 11, "{result}");
}

#[forgetest_init]
fn symbolic_invariant_storage_hooks_end_with_check(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 0);

    prj.add_test(
        "SymbolicInvariantStorageHookRegistration.t.sol",
        r#"
import "forge-std/Test.sol";

interface StorageHookVm {
    function registerSstoreHook(address target, bytes4 callback) external;
    function registerMappingSstoreHook(address target, bytes32 root, bytes4 callback) external;
}

contract MappingHookRegistrationTarget {
    mapping(uint256 => uint256) public values;

    function step(uint256 newValue) external {
        values[newValue] = newValue;
    }
}

contract StorageHookRegistrationTarget {
    uint256 public value;
    uint256 public steps;
    MappingHookRegistrationTarget public mappingTarget;

    constructor(MappingHookRegistrationTarget mappingTarget_) {
        mappingTarget = mappingTarget_;
    }

    function step(uint256 newValue) external {
        value = newValue;
        steps++;
        mappingTarget.step(newValue);
    }
}

contract SymbolicInvariantStorageHookRegistration is Test {
    StorageHookVm constant hookVm =
        StorageHookVm(address(uint160(uint256(keccak256("hevm cheat code")))));

    StorageHookRegistrationTarget target;
    MappingHookRegistrationTarget mappingTarget;
    uint256 ghost;
    uint256 mappingGhost;

    modifier onlyStorageHook() {
        require(msg.sender == address(hookVm), "only storage hook");
        _;
    }

    function setUp() public {
        mappingTarget = new MappingHookRegistrationTarget();
        target = new StorageHookRegistrationTarget(mappingTarget);
        hookVm.registerSstoreHook(address(target), this.initialHook.selector);
        hookVm.registerMappingSstoreHook(address(mappingTarget), bytes32(0), this.initialMappingHook.selector);
        targetContract(address(target));
        targetSender(address(this));
    }

    function initialHook(address, bytes32, bytes32, bytes32) external onlyStorageHook {
        ghost = 1;
    }

    function replacementHook(address, bytes32, bytes32, bytes32) external onlyStorageHook {
        ghost = 2;
    }

    function afterInvariantHook(address, bytes32, bytes32, bytes32) external onlyStorageHook {
        ghost = 3;
    }

    function initialMappingHook(address, bytes32, bytes32, bytes32[] calldata, bytes32, bytes32)
        external
        onlyStorageHook
    {
        mappingGhost = 1;
    }

    function replacementMappingHook(address, bytes32, bytes32, bytes32[] calldata, bytes32, bytes32)
        external
        onlyStorageHook
    {
        mappingGhost = 2;
    }

    function afterInvariantMappingHook(address, bytes32, bytes32, bytes32[] calldata, bytes32, bytes32)
        external
        onlyStorageHook
    {
        mappingGhost = 3;
    }

    // Checks do not commit cheatcode state, so the hooks that this one registers run neither in
    // later handler calls nor in `afterInvariant`.
    /// forge-config: default.symbolic.invariant_depth = 2
    /// forge-config: default.invariant.check_interval = 1
    /// forge-config: default.invariant.runs = 1
    /// forge-config: default.invariant.depth = 2
    function invariant_hookReplacementEnds() public {
        if (target.steps() == 2) {
            assertEq(ghost, 1);
            assertEq(mappingGhost, 1);
        }
        hookVm.registerSstoreHook(address(target), this.replacementHook.selector);
        hookVm.registerMappingSstoreHook(
            address(mappingTarget), bytes32(0), this.replacementMappingHook.selector
        );
    }

    function afterInvariant() public {
        target.step(3);
        assertEq(ghost, 1);
        assertEq(mappingGhost, 1);
        hookVm.registerSstoreHook(address(target), this.afterInvariantHook.selector);
        hookVm.registerMappingSstoreHook(
            address(mappingTarget), bytes32(0), this.afterInvariantMappingHook.selector
        );
        target.step(3);
        assertEq(ghost, 3);
        assertEq(mappingGhost, 3);
    }
}
"#,
    );

    let result = invariant_result(&mut cmd, "invariant_hookReplacementEnds", true);
    assert_eq!(result["status"], "Success");
    assert_eq!(result["symbolic"]["status"], "pass");
    assert_eq!(result["kind"]["Invariant"]["calls"], 2);
}

// An assertion that fails in a storage hook callback fails the handler call, as in concrete
// invariant campaigns, also when the handler catches the revert of the access. A cheatcode that
// fails there only reverts the access, and the other inputs of the handler still run.
#[forgetest_init]
fn symbolic_invariant_storage_hook_assertion_fails_handler(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 1;
    });

    prj.add_test(
        "SymbolicInvariantStorageHookAssertion.t.sol",
        r#"
import "forge-std/Test.sol";

contract HookedCounter {
    uint256 public number;

    function set(uint256 newNumber) external {
        number = newNumber;
    }
}

contract HookedHandler is Test {
    HookedCounter counter = new HookedCounter();
    HookedCounter nonceCounter = new HookedCounter();
    uint256 number;
    uint256 public last;

    constructor() {
        vm.registerSstoreHook(address(this), this.onStore.selector);
        vm.registerSstoreHook(address(counter), this.onCounterStore.selector);
        vm.registerSstoreHook(address(nonceCounter), this.onNonceCounterStore.selector);
    }

    function onStore(address, bytes32, bytes32, bytes32 newValue) external pure {
        assert(uint256(newValue) != 5);
    }

    function onCounterStore(address, bytes32, bytes32, bytes32 newValue) external pure {
        vm.assertNotEq(uint256(newValue), 5);
    }

    function onNonceCounterStore(address, bytes32, bytes32, bytes32 newValue) external {
        if (uint256(newValue) == 5) {
            vm.expectRevert("expected");
            this.failOther();
        }
    }

    function failOther() external pure {
        revert("other");
    }

    function set(uint256 newNumber) external {
        number = newNumber;
    }

    function trySet(uint256 newNumber) external {
        try counter.set(newNumber) {} catch {}
    }

    function setNonceCounter(uint256 newNumber) external {
        nonceCounter.set(newNumber);
        last = newNumber;
    }
}

abstract contract StorageHookAssertion is Test {
    HookedHandler handler;

    function targetHandler(bytes4 selector) internal {
        handler = new HookedHandler();
        bytes4[] memory selectors = new bytes4[](1);
        selectors[0] = selector;
        targetSelector(FuzzSelector({addr: address(handler), selectors: selectors}));
        targetContract(address(handler));
        targetSender(address(0x1234));
    }

    function invariant_holds() public view {
        assertNotEq(handler.last(), 6);
    }
}

contract RootStorageHookAssertion is StorageHookAssertion {
    function setUp() public {
        targetHandler(HookedHandler.set.selector);
    }
}

contract CaughtStorageHookAssertion is StorageHookAssertion {
    function setUp() public {
        targetHandler(HookedHandler.trySet.selector);
    }
}

contract StorageHookCheatcodeError is StorageHookAssertion {
    function setUp() public {
        targetHandler(HookedHandler.setNonceCounter.selector);
    }
}
"#,
    );

    for contract in [
        "^RootStorageHookAssertion$",
        "^CaughtStorageHookAssertion$",
        "^StorageHookCheatcodeError$",
    ] {
        let result =
            json_result(&mut cmd, symbolic_contract_json(contract), false, "invariant_holds()");
        assert_eq!(result["symbolic"]["status"], "fail_counterexample", "{result}");
        assert_eq!(result["symbolic"]["replay"]["status"], "confirmed", "{result}");
    }
}

#[forgetest_init]
fn symbolic_invariant_respects_excluded_fallback_sender(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 0);

    prj.add_test(
        "SymbolicExcludedFallbackSender.t.sol",
        r#"
import "forge-std/Test.sol";

contract SenderTarget {
    address public excluded;
    bool public broken;

    constructor(address excluded_) {
        excluded = excluded_;
    }

    function breakIfExcluded() external {
        if (msg.sender == excluded) {
            broken = true;
        }
    }
}

contract SymbolicExcludedFallbackSender is Test {
    SenderTarget target;

    function setUp() public {
        address excluded = msg.sender;
        target = new SenderTarget(excluded);
        targetContract(address(target));
        excludeSender(excluded);
    }

    /// forge-config: default.symbolic.invariant_depth = 1
    function invariant_notBroken() public view {
        assertFalse(target.broken());
    }
}
"#,
    );

    let result = invariant_result(&mut cmd, "invariant_notBroken", true);
    assert_eq!(result["status"], "Success");
    assert_eq!(result["symbolic"]["status"], "incomplete");
}

#[forgetest_init]
fn symbolic_invariant_replay_mismatch_falls_back_to_fuzz(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicInvariantReplayMismatch.t.sol",
        r#"
import "forge-std/Test.sol";

contract MemoryHungryTarget {
    bool public hit;

    function useIt(uint256 id) external {
        require(id < 2);
        assembly {
            mstore(0x2000000, 1)
        }
        hit = true;
    }
}

// The model does not charge gas, so the call that expands memory to 32 MiB sets `hit` there, while
// concrete execution runs out of gas and the modeled call does not replay.
contract SymbolicInvariantReplayMismatch is Test {
    MemoryHungryTarget target;

    function setUp() public {
        target = new MemoryHungryTarget();
        targetContract(address(target));
    }

    /// forge-config: default.symbolic.invariant_depth = 1
    /// forge-config: default.invariant.runs = 1
    /// forge-config: default.invariant.depth = 1
    function invariant_notHit() public view {
        require(!target.hit(), "hit");
    }
}
"#,
    );

    let result = invariant_result(&mut cmd, "invariant_notHit", true);
    assert_eq!(result["status"], "Success");
    assert_eq!(result["symbolic"]["status"], "incomplete");
    assert_eq!(result["symbolic"]["replay"]["status"], "mismatch");
    assert_eq!(result["kind"]["Invariant"]["runs"], 1);
    assert_eq!(result["kind"]["Invariant"]["calls"], 1);
}

#[forgetest_init]
fn symbolic_invariant_incomplete_still_runs_fuzz_campaign(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicInvariantIncompleteRunsFuzz.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicIncompleteThenFuzzTarget {
    uint256 public count;

    function step() external {
        count++;
    }
}

contract SymbolicInvariantIncompleteRunsFuzz is Test {
    SymbolicIncompleteThenFuzzTarget target;

    function setUp() public {
        target = new SymbolicIncompleteThenFuzzTarget();
        bytes4[] memory selectors = new bytes4[](1);
        selectors[0] = target.step.selector;
        targetSelector(FuzzSelector({addr: address(target), selectors: selectors}));
        targetContract(address(target));
    }

    /// forge-config: default.symbolic.invariant_depth = 1
    /// forge-config: default.symbolic.max_paths = 0
    /// forge-config: default.invariant.runs = 1
    /// forge-config: default.invariant.depth = 2
    function invariant_countBelowTwo() public view {
        assertLt(target.count(), 2);
    }
}
"#,
    );

    let result = invariant_result(&mut cmd, "invariant_countBelowTwo", false);
    assert_eq!(result["status"], "Failure");
    assert_eq!(result["symbolic"]["status"], "incomplete");
    assert_eq!(result["symbolic"]["incomplete"]["kind"], "stuck");
    assert_eq!(result["kind"]["Invariant"]["runs"], 1);
    assert_eq!(result["kind"]["Invariant"]["calls"], 2);
}

// A limit stops a run only when more work remains, and the result then reports the limit and the
// paths completed so far.
#[forgetest_init]
fn symbolic_invariant_limits_report_completed_paths(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 1;
    });

    prj.add_test(
        "SymbolicInvariantLimits.t.sol",
        r#"
import "forge-std/Test.sol";

contract LimitTarget {
    uint256 public count;

    function increment() external {
        ++count;
    }
}

// The runs need three paths: the check after `setUp`, the handler call, and the check after it.
contract PathLimits is Test {
    LimitTarget target;

    function setUp() public {
        target = new LimitTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    /// forge-config: default.symbolic.max_paths = 3
    function invariant_enoughPaths() public view {
        assertLt(target.count(), 2);
    }

    /// forge-config: default.symbolic.max_paths = 2
    function invariant_tooFewPaths() public view {
        assertLt(target.count(), 2);
    }

    /// forge-config: default.symbolic.max_paths = 3
    /// forge-config: default.symbolic.invariant_depth = 2
    function invariant_tooFewPathsForSecondCall() public view {
        assertLt(target.count(), 2);
    }
}

// A run may end after one call, and the fourth path checks its end.
contract RunEndLimits is Test {
    function setUp() public {
        targetContract(address(new LimitTarget()));
        targetSender(address(this));
    }

    /// forge-config: default.invariant.depth_mode = "random"
    /// forge-config: default.symbolic.max_paths = 3
    /// forge-config: default.symbolic.invariant_depth = 2
    function invariant_tooFewPathsForRunEnd() public pure {}

    // A run makes two calls, so nothing checked the end of a run yet.
    /// forge-config: default.symbolic.max_paths = 3
    /// forge-config: default.symbolic.invariant_depth = 2
    function invariant_tooFewPathsForFixedRunEnd() public pure {}

    function afterInvariant() public pure {}
}
"#,
    );

    let output =
        cmd.args(symbolic_contract_json("Limits")).assert_success().get_output().stdout.clone();
    let result = json_test_result(&output, "invariant_enoughPaths()");
    assert_eq!(result["symbolic"]["status"], "pass", "{result}");
    assert_eq!(result["symbolic"]["solver"]["stats"]["paths"], 3, "{result}");
    for (name, reason, paths) in [
        ("invariant_tooFewPaths()", "symbolic path limit exceeded (2)", 2),
        (
            "invariant_tooFewPathsForSecondCall()",
            "symbolic path limit exceeded (3) after fully exploring invariant depth 1",
            3,
        ),
        ("invariant_tooFewPathsForRunEnd()", "symbolic path limit exceeded (3)", 3),
        ("invariant_tooFewPathsForFixedRunEnd()", "symbolic path limit exceeded (3)", 3),
    ] {
        let result = json_test_result(&output, name);
        assert_eq!(result["symbolic"]["incomplete"]["reason"], reason, "{name}: {result}");
        assert_eq!(result["symbolic"]["solver"]["stats"]["paths"], paths, "{name}: {result}");
    }
}

// A sequence that continues after a reverted call finds only what the same sequence without the
// call finds, so failed `require` guards do not use up the path limit.
#[forgetest_init]
fn symbolic_invariant_drops_reverted_calls_without_effects(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 3;
    });

    prj.add_test(
        "SymbolicInvariantReverts.t.sol",
        r#"
import "forge-std/Test.sol";

contract GuardedVault {
    uint256 public assets = 100;
    uint256 public shares = 100;
    uint256 public locked = 1;

    function deposit(uint256 amount) external {
        require(amount > 0, "zero");
        require(amount <= 1e18, "too much");
        assets += amount;
        shares += amount;
    }

    function withdraw(uint256 amount) external {
        require(amount > 0, "zero");
        require(amount <= shares, "shares");
        assets -= amount;
        shares -= amount;
    }

    function lock(uint256 value) external {
        require(value != locked, "same");
        locked = value;
    }
}

contract NoisyHandler is Test {
    event Ping();

    // The next call starts without the met expectation, and a revert leaves the block hash.
    function succeed() external {
        vm.setBlockhash(0, keccak256("hash"));
        vm.expectEmit();
        emit Ping();
        this.ping();
    }

    function ping() external {
        emit Ping();
    }

    function fail_() external pure {
        revert();
    }
}

contract NoisyInvariant is Test {
    function setUp() public {
        NoisyHandler handler = new NoisyHandler();
        bytes4[] memory selectors = new bytes4[](2);
        selectors[0] = handler.succeed.selector;
        selectors[1] = handler.fail_.selector;
        targetSelector(FuzzSelector({addr: address(handler), selectors: selectors}));
        targetContract(address(handler));
        targetSender(address(this));
    }

    function invariant_noisy() public pure {}
}

contract OneShotTarget {
    bool public broken;

    function breakOnce() external {
        require(!broken);
        broken = true;
    }
}

contract OneShotInvariant is Test {
    OneShotTarget target;

    function setUp() public {
        target = new OneShotTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    function invariant_oneShot() public pure {}

    // Only a sequence whose other calls revert gets this far.
    function afterInvariant() public view {
        assertFalse(target.broken());
    }
}

contract GuardedVaultInvariant is Test {
    GuardedVault vault;

    function setUp() public {
        vault = new GuardedVault();
        targetContract(address(vault));
        targetSender(address(this));
    }

    function invariant_backed() public view {
        assertEq(vault.assets(), vault.shares());
    }
}
"#,
    );

    let result = invariant_result(&mut cmd, "invariant_backed", true);
    assert_eq!(result["symbolic"]["status"], "pass", "{result}");
    assert_eq!(result["symbolic"]["solver"]["stats"]["paths"], 144, "{result}");

    // The check after `setUp`, and for each of the three calls both handlers and one check.
    let result = invariant_result(&mut prj.forge_command(), "invariant_noisy", true);
    assert_eq!(result["symbolic"]["status"], "pass", "{result}");
    assert_eq!(result["symbolic"]["solver"]["stats"]["paths"], 10, "{result}");

    let result = invariant_result(&mut prj.forge_command(), "invariant_oneShot", false);
    assert_eq!(result["symbolic"]["status"], "fail_counterexample", "{result}");
}

// Handlers often return early instead of reverting, which is no reason to explore what follows
// again. A call that changed only the environment still is.
#[forgetest_init]
fn symbolic_invariant_drops_successful_calls_without_effects(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 0);

    prj.add_test(
        "SymbolicInvariantEarlyReturn.t.sol",
        r#"
import "forge-std/Test.sol";

contract LenientVault {
    uint256 public assets = 100;
    uint256 public shares = 100;
    uint256 public locked = 1;

    function deposit(uint256 amount) external {
        if (amount == 0 || amount > 1e18) return;
        assets += amount;
        shares += amount;
    }

    function withdraw(uint256 amount) external {
        if (amount == 0 || amount > shares) return;
        assets -= amount;
        shares -= amount;
    }

    function lock(uint256 value) external {
        if (value == locked) return;
        locked = value;
    }
}

contract LenientVaultInvariant is Test {
    LenientVault vault;

    function setUp() public {
        vault = new LenientVault();
        targetContract(address(vault));
        targetSender(address(this));
    }

    /// forge-config: default.symbolic.invariant_depth = 4
    function invariant_backed() public view {
        assertEq(vault.assets(), vault.shares());
    }
}

contract EnvironmentHandler is Test {
    function deal() external {
        vm.deal(address(0x1000), 1);
    }

    function etch() external {
        vm.etch(address(0x2000), hex"00");
    }

    function fee() external {
        vm.fee(0x3000);
    }

    function mock() external {
        vm.mockCall(address(0x4000), bytes(hex"01"), bytes(hex"02"));
    }

    function nonce() external {
        vm.setNonce(address(0x5000), 1);
    }

    function roll() external {
        vm.roll(0x6000);
    }

    function warp() external {
        vm.warp(0x7000);
    }
}

contract EnvironmentInvariant is Test {
    function setUp() public {
        targetContract(address(new EnvironmentHandler()));
        targetSender(address(this));
    }

    function invariant_deal() public view {
        assert(address(0x1000).balance == 0);
    }

    function invariant_etch() public view {
        assert(address(0x2000).code.length == 0);
    }

    function invariant_fee() public view {
        assert(block.basefee != 0x3000);
    }

    function invariant_mock() public view {
        (, bytes memory data) = address(0x4000).staticcall(hex"01");
        assert(data.length == 0);
    }

    function invariant_nonce() public view {
        assert(vm.getNonce(address(0x5000)) == 0);
    }

    function invariant_roll() public view {
        assert(block.number != 0x6000);
    }

    function invariant_warp() public view {
        assert(block.timestamp != 0x7000);
    }
}
"#,
    );

    let result = invariant_result(&mut cmd, "invariant_backed", true);
    assert_eq!(result["symbolic"]["status"], "pass", "{result}");

    for change in ["deal", "etch", "fee", "mock", "nonce", "roll", "warp"] {
        let name = format!("invariant_{change}");
        let result = invariant_result(&mut cmd, &name, false);
        assert_eq!(result["symbolic"]["status"], "fail_counterexample", "{result}");
    }
}

// EIP-1153 transient storage is per-transaction scratch space. The symbolic
// invariant runner must clear `state.world.transient_storage` at the boundary
// of every top-level sequence step. The target below has two entry points:
// `poke` writes a symbolic sentinel into transient slot 0, and `peek` reverts
// if transient slot 0 is non-zero. Because each call is a fresh top-level
// transaction, `peek` must always observe zero — regardless of how many
// `poke(sentinel)` calls preceded it.
#[forgetest_init]
fn symbolic_transient_storage_clears_between_sequence_steps(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 0);

    prj.add_test(
        "SymbolicTransientStorageInvariant.t.sol",
        r#"
import "forge-std/Test.sol";

contract TransientTarget {
    function poke(uint256 sentinel) external {
        assembly { tstore(0, sentinel) }
    }

    function peek() external view {
        uint256 v;
        assembly { v := tload(0) }
        // Must hold at the start of every top-level call: transient storage
        // from a prior step must have been cleared.
        require(v == 0, "transient storage leaked across top-level steps");
    }
}

contract SymbolicTransientStorageInvariant is Test {
    TransientTarget target;

    function setUp() public {
        target = new TransientTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    /// forge-config: default.symbolic.invariant_depth = 2
    function invariant_transientClearsBetweenSteps() public view {
        target.peek();
    }
}
"#,
    );

    let result = invariant_result(&mut cmd, "invariant_transientClearsBetweenSteps", true);
    assert_eq!(result["symbolic"]["status"], "pass", "{result}");
}

// Each call of a sequence, including every invariant check, has the whole `symbolic.loop` bound.
#[forgetest_init]
fn symbolic_invariant_loop_bound_applies_to_each_call(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 2;
        config.symbolic.loop_bound = Some(3);
    });

    prj.add_test(
        "SymbolicInvariantLoopBound.t.sol",
        r#"
import "forge-std/Test.sol";

contract LoopTarget {
    uint256[3] public values;

    function incrementAll(uint256 skipped) external {
        for (uint256 i; i < 3; ++i) if (i != skipped) ++values[i];
    }
}

contract SymbolicInvariantLoopBound is Test {
    LoopTarget target;

    function setUp() public {
        target = new LoopTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    function invariant_sumBelowSix() public view {
        uint256 sum;
        for (uint256 i; i < 3; ++i) sum += target.values(i);
        assertLt(sum, 6);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_test("invariant_sumBelowSix"))).failure().stdout_eq(
        str![[r#"
...
[FAIL: assertion failed: 6 >= 6]
	[Sequence] (original: 2, shrunk: 2)
		[SENDER] [SENDER] calldata=incrementAll(uint256) [ARGS]
		[SENDER] [SENDER] calldata=incrementAll(uint256) [ARGS]
 invariant_sumBelowSix() ([METRICS])
...
"#]],
    );
}

// A target function that branches symbolically into a revert path and a
// state-mutating path. With `fail_on_revert = false` and `invariant_depth = 2`,
// the engine must continue exploring non-reverting symbolic branches even when
// other branches of the same function revert; otherwise it would silently
// under-approximate and miss the counter increment below.
#[forgetest_init]
fn symbolic_revert_branches_do_not_swallow_non_revert_paths(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicRevertBranchInvariant.t.sol",
        r#"
import "forge-std/Test.sol";

contract RevertBranchTarget {
    uint256 public counter;

    function step(uint8 mode) external {
        if (mode == 0) {
            revert("symbolic revert branch");
        }
        unchecked { counter += 1; }
    }
}

contract SymbolicRevertBranchInvariant is Test {
    RevertBranchTarget target;

    function setUp() public {
        target = new RevertBranchTarget();
        targetContract(address(target));
    }

    /// forge-config: default.symbolic.invariant_depth = 2
    /// forge-config: default.invariant.fail_on_revert = false
    function invariant_counterStaysZero() public view {
        assertEq(target.counter(), 0);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_test("invariant_counterStaysZero")))
        .failure()
        .stdout_eq(str![[r#"
...
Failing tests:
Encountered 1 failing test in test/SymbolicRevertBranchInvariant.t.sol:SymbolicRevertBranchInvariant
[FAIL: assertion failed: 1 != 0]
...
 invariant_counterStaysZero() ([METRICS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --symbolic --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);
}

// Reverted calls still consume invariant depth. With end-only checking, the
// symbolic runner must carry the reverted branch forward and check the unchanged
// state at the configured sequence end.
#[forgetest_init]
fn symbolic_revert_branch_preserves_end_only_invariant_check(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 0);

    prj.add_test(
        "SymbolicTerminalRevertInvariant.t.sol",
        r#"
import "forge-std/Test.sol";

contract TerminalRevertTarget {
    bool public broken;

    function breakIt() external {
        require(!broken, "already broken");
        broken = true;
    }

    function alwaysRevert() external pure {
        revert("always");
    }
}

contract SymbolicTerminalRevertInvariant is Test {
    TerminalRevertTarget target;

    function setUp() public {
        target = new TerminalRevertTarget();
        bytes4[] memory selectors = new bytes4[](2);
        selectors[0] = target.breakIt.selector;
        selectors[1] = target.alwaysRevert.selector;
        targetSelector(FuzzSelector({addr: address(target), selectors: selectors}));
        targetContract(address(target));
        targetSender(address(this));
    }

    /// forge-config: default.symbolic.invariant_depth = 2
    /// forge-config: default.invariant.check_interval = 0
    function invariant_neverBroken() public view {
        require(!target.broken(), "broken");
    }
}

contract SymbolicTerminalRevertAfterInvariant is Test {
    TerminalRevertTarget target;

    function setUp() public {
        target = new TerminalRevertTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    /// forge-config: default.symbolic.invariant_depth = 2
    function invariant_checkedAtEnd() public pure {}

    function afterInvariant() public view {
        require(!target.broken(), "broken");
    }
}
"#,
    );

    for name in ["invariant_neverBroken", "invariant_checkedAtEnd"] {
        let result = invariant_result(cmd.forge_fuse(), name, false);
        assert_eq!(result["status"], "Failure");
        assert_eq!(result["symbolic"]["status"], "fail_counterexample");
    }
}

// Handler calls and checks whose paths are all dropped, here by `symbolic.loop`, prove nothing, and
// neither do end-of-sequence checks that a sequence ends too early for. A handler that can run only
// once, or that always reverts, still allows a pass.
#[forgetest_init]
fn symbolic_invariant_without_completed_paths_is_incomplete(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 2;
    });

    prj.add_test(
        "SymbolicInvariantCoverage.t.sol",
        r#"
import "forge-std/Test.sol";

contract CoverageHandler is Test {
    uint256[] public values;
    uint256 iterations;
    uint256 branches;
    bool initialized;

    function pushOne() external {
        values.push(1);
    }

    // Each iteration branches, as `symbolic.loop` bounds no other loops.
    function pushThree(uint256 mask) external {
        for (uint256 i; i < 3; ++i) if (mask >> i & 1 != 0) values.push(1);
    }

    function initialize() external {
        vm.assume(!initialized);
        initialized = true;
    }

    function beforeInitialize() external view {
        vm.assume(!initialized);
    }

    function pushUpToTwo() external {
        vm.assume(values.length < 2);
        values.push(1);
    }

    function toggleIterations() external {
        iterations = iterations == 0 ? 3 : 0;
    }

    function alwaysReverts() external pure {
        revert();
    }

    function iterate() external {
        branch(iterations);
    }

    function sum() external {
        branch(values.length);
    }

    function branch(uint256 times) internal {
        uint256 mask = vm.randomUint();
        for (uint256 i; i < times; ++i) if (mask >> i & 1 != 0) ++branches;
    }
}

abstract contract CoverageBase is Test {
    CoverageHandler handler = new CoverageHandler();

    function target(bytes4 selector) internal {
        bytes4[] memory selectors = new bytes4[](1);
        selectors[0] = selector;
        targetSelector(FuzzSelector({addr: address(handler), selectors: selectors}));
        targetContract(address(handler));
        targetSender(address(this));
    }
}

contract HandlerLoopCoverage is CoverageBase {
    function setUp() public {
        target(handler.pushThree.selector);
    }

    /// forge-config: default.symbolic.loop = 2
    function invariant_handlerLoop() public pure {}
}

contract CheckLoopCoverage is CoverageBase {
    function setUp() public {
        handler.pushOne();
        handler.pushOne();
        target(handler.pushOne.selector);
    }

    // The state after `setUp` already exceeds the bound.
    /// forge-config: default.symbolic.invariant_depth = 0
    /// forge-config: default.symbolic.loop = 1
    function invariant_initialCheckLoop() public {
        handler.sum();
    }

    // Only the state after two calls exceeds the bound.
    /// forge-config: default.symbolic.loop = 3
    function invariant_laterCheckLoop() public {
        handler.sum();
    }
}

contract OneShotCoverage is CoverageBase {
    function setUp() public {
        target(handler.initialize.selector);
    }

    function invariant_oneShot() public pure {}

    /// forge-config: default.invariant.check_interval = 0
    function invariant_oneShotFinalCheck() public pure {}
}

contract AfterInvariantCoverage is CoverageBase {
    function setUp() public {
        target(handler.initialize.selector);
    }

    function invariant_oneShotAfterInvariant() public pure {}

    // A run can end after one call.
    /// forge-config: default.invariant.depth_mode = "random"
    function invariant_oneShotRandomDepth() public pure {}

    function afterInvariant() public pure {}
}

contract DeadEndCoverage is CoverageBase {
    function setUp() public {
        target(handler.initialize.selector);
        bytes4[] memory selectors = new bytes4[](1);
        selectors[0] = handler.beforeInitialize.selector;
        targetSelector(FuzzSelector({addr: address(handler), selectors: selectors}));
    }

    // Only the sequences that call `initialize` end before the hook.
    function invariant_deadEndAfterInvariant() public pure {}

    function afterInvariant() public pure {}
}

contract IntervalCoverage is CoverageBase {
    function setUp() public {
        target(handler.pushUpToTwo.selector);
    }

    // The interval checks the invariant after the last call that completes.
    /// forge-config: default.symbolic.invariant_depth = 4
    /// forge-config: default.invariant.check_interval = 2
    function invariant_checkedDeadEnd() public pure {}

    /// forge-config: default.symbolic.invariant_depth = 4
    /// forge-config: default.invariant.check_interval = 3
    function invariant_uncheckedDeadEnd() public pure {}
}

contract ShorterRunCoverage is CoverageBase {
    function setUp() public {
        target(handler.toggleIterations.selector);
    }

    // Only the hook after one call exceeds the bound.
    /// forge-config: default.symbolic.loop = 2
    /// forge-config: default.invariant.depth_mode = "random"
    function invariant_shorterRunLoop() public pure {}

    function afterInvariant() public {
        handler.iterate();
    }
}

contract RevertCoverage is CoverageBase {
    function setUp() public {
        target(handler.alwaysReverts.selector);
    }

    /// forge-config: default.invariant.check_interval = 0
    function invariant_allRevert() public pure {}
}
"#,
    );

    let output =
        cmd.args(symbolic_contract_json("Coverage")).assert_success().get_output().stdout.clone();
    for (name, reason) in [
        ("invariant_handlerLoop()", "symbolic loop bound exceeded (2)"),
        ("invariant_initialCheckLoop()", "symbolic loop bound exceeded (1)"),
        ("invariant_laterCheckLoop()", "symbolic loop bound exceeded (3)"),
        ("invariant_shorterRunLoop()", "symbolic loop bound exceeded (2)"),
        ("invariant_oneShotFinalCheck()", "no successful symbolic paths"),
        ("invariant_oneShotAfterInvariant()", "no successful symbolic paths"),
        ("invariant_deadEndAfterInvariant()", "no successful symbolic paths"),
        ("invariant_uncheckedDeadEnd()", "no successful symbolic paths"),
    ] {
        let result = json_test_result(&output, name);
        assert_eq!(result["symbolic"]["status"], "incomplete", "{name}: {result}");
        assert_eq!(result["symbolic"]["incomplete"]["reason"], reason, "{name}: {result}");
    }
    for name in [
        "invariant_oneShot()",
        "invariant_oneShotRandomDepth()",
        "invariant_checkedDeadEnd()",
        "invariant_allRevert()",
    ] {
        let result = json_test_result(&output, name);
        assert_eq!(result["symbolic"]["status"], "pass", "{name}: {result}");
    }
}

// Foundry cheatcode effects are not journaled with EVM state. A top-level revert
// therefore rolls back contract storage but keeps effects such as `vm.mockCall`
// for the next invariant call.
#[forgetest_init]
fn symbolic_reverted_handler_effect_replays_counterexample(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicRevertedCheatcodeEffects.t.sol",
        r#"
import "forge-std/Test.sol";

contract MockedValue {
    function read() external pure returns (uint256) {
        return 0;
    }
}

contract SymbolicRevertedCheatcodeEffects is Test {
    MockedValue source;
    uint256 calls;
    bool hooked;
    bool broken;

    function setUp() public {
        source = new MockedValue();
        bytes4[] memory selectors = new bytes4[](2);
        selectors[0] = this.mockAndRevert.selector;
        selectors[1] = this.breakIfMocked.selector;
        targetSelector(FuzzSelector({addr: address(this), selectors: selectors}));
        targetSender(address(this));
    }

    function mockAndRevert() external {
        vm.mockCall(address(source), abi.encodeCall(source.read, ()), abi.encode(uint256(42)));
        vm.registerSstoreHook(address(this), this.onStore.selector);
        revert("after mock");
    }

    function onStore(address, bytes32, bytes32, bytes32) external {
        hooked = true;
    }

    function breakIfMocked() external {
        calls++;
        if (source.read() == 42 && hooked) broken = true;
    }

    /// forge-config: default.symbolic.invariant_depth = 2
    /// forge-config: default.invariant.fail_on_revert = false
    function invariant_notBroken() public view {
        require(!broken, "broken after reverted mock");
    }
}
"#,
    );

    // Concrete confirmation must preserve the mock and hook installed by the reverted handler call.
    let result = invariant_result(&mut cmd, "invariant_notBroken", false);
    assert_eq!(result["status"], "Failure");
    assert_eq!(result["symbolic"]["status"], "fail_counterexample", "{result}");
    assert_eq!(result["symbolic"]["replay"]["status"], "confirmed", "{result}");
}

// Recorded logs follow chain semantics: a reverted handler call keeps its cheatcode effects, but
// the logs it emitted are discarded.
#[forgetest_init]
fn symbolic_reverted_handler_discards_recorded_logs(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 10);

    prj.add_test(
        "SymbolicRevertedHandlerLogs.t.sol",
        r#"
import "forge-std/Test.sol";

contract RevertedLogHandler {
    Vm constant VM = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    event Marker();

    function startRecording() external {
        VM.recordLogs();
    }

    function emitAndRevert() external {
        emit Marker();
        revert("after emit");
    }
}

contract SymbolicRevertedHandlerLogs is Test {
    RevertedLogHandler handler;

    function setUp() public {
        handler = new RevertedLogHandler();
        targetContract(address(handler));
        targetSender(address(this));
    }

    /// forge-config: default.symbolic.invariant_depth = 2
    /// forge-config: default.invariant.fail_on_revert = false
    function invariant_noRevertedLogs() public {
        assertEq(vm.getRecordedLogs().length, 0);
    }
}
"#,
    );

    let result = invariant_result(&mut cmd, "invariant_noRevertedLogs", true);
    assert_eq!(result["status"], "Success", "{result}");
    assert_eq!(result["symbolic"]["status"], "pass", "{result}");
}

// A reverted handler call that only changes the `recordLogs` filter still changes what later calls
// record, so it is not dropped from the sequence.
#[forgetest_init]
fn symbolic_reverted_handler_keeps_record_logs_filter(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 10);

    prj.add_test(
        "SymbolicRevertedHandlerFilter.t.sol",
        r#"
import "forge-std/Test.sol";

interface FilterVm {
    function recordLogs(address[] calldata emitters, bytes32[] calldata selectors) external;
}

contract FilterHandler {
    Vm constant VM = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    event Marker();

    function clearFilterAndRevert() external {
        VM.recordLogs();
        revert("after clear");
    }

    function emitMarker() external {
        emit Marker();
    }
}

contract SymbolicRevertedHandlerFilter is Test {
    function setUp() public {
        FilterHandler handler = new FilterHandler();
        targetContract(address(handler));
        targetSender(address(this));

        bytes32[] memory selectors = new bytes32[](1);
        selectors[0] = keccak256("Other()");
        FilterVm(address(vm)).recordLogs(new address[](0), selectors);
    }

    /// forge-config: default.symbolic.invariant_depth = 2
    /// forge-config: default.invariant.fail_on_revert = false
    function invariant_markerIsFiltered() public {
        assertEq(vm.getRecordedLogs().length, 0);
    }
}
"#,
    );

    let result = invariant_result(&mut cmd, "invariant_markerIsFiltered", false);
    assert_eq!(result["status"], "Failure", "{result}");
    assert_eq!(result["symbolic"]["status"], "fail_counterexample", "{result}");
    assert_eq!(result["symbolic"]["replay"]["status"], "confirmed", "{result}");
}

#[forgetest_init]
fn symbolic_invariant_does_not_inherit_prank_into_nested_call(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicSetupMappingStorageInvariant.t.sol",
        r#"
import "forge-std/Test.sol";

contract SetupToken {
    mapping(address => uint256) public balanceOf;
    mapping(address => mapping(address => uint256)) public allowance;

    function setBalance(address account, uint256 amount) external {
        balanceOf[account] = amount;
    }

    function approve(address spender, uint256 amount) external {
        allowance[msg.sender][spender] = amount;
    }

    function transferFrom(address from, address to, uint256 amount) external returns (bool) {
        require(allowance[from][msg.sender] >= amount, "insufficient allowance");
        require(balanceOf[from] >= amount, "insufficient balance");

        allowance[from][msg.sender] -= amount;
        balanceOf[from] -= amount;
        balanceOf[to] += amount;
        return true;
    }
}

contract SetupSpender {
    function pull(SetupToken token, address from, uint8 amount) external {
        token.transferFrom(from, address(this), amount);
    }
}

contract SetupReceiver {
    function sender() external view returns (address) {
        return msg.sender;
    }
}

// A setUp prank of the test contract does not apply to this handler's calls.
contract SetupPoker {
    SetupReceiver receiver;
    bool public bad;

    constructor(SetupReceiver receiver_) {
        receiver = receiver_;
    }

    function poke() external {
        if (receiver.sender() != address(0xABC)) bad = true;
    }
}

contract SymbolicSetupMappingStorageInvariant is Test {
    SetupToken token;
    SetupSpender spender;
    SetupPoker poker;

    function setUp() public {
        token = new SetupToken();
        spender = new SetupSpender();
        poker = new SetupPoker(new SetupReceiver());
        token.setBalance(address(this), 10);
        token.approve(address(spender), type(uint256).max);
        targetContract(address(this));
        targetContract(address(poker));
        vm.startPrank(address(0xABC));
        // Apply the prank once so `pull` may override it.
        token.setBalance(address(this), 10);
    }

    function pull(uint8 amount) external {
        if (amount == 7) {
            vm.startPrank(address(this));
            spender.pull(token, address(this), amount);
            vm.stopPrank();
        }
    }

    /// forge-config: default.symbolic.invariant_depth = 1
    function invariant_balanceStaysInitialized() public view {
        assertEq(token.balanceOf(address(this)), 10);
    }

    /// forge-config: default.symbolic.invariant_depth = 1
    function invariant_pokerIsNotPranked() public view {
        assert(!poker.bad());
    }
}
"#,
    );

    prj.add_test(
        "SymbolicHandlerPrankInvariant.t.sol",
        r#"
import "forge-std/Test.sol";

contract SenderReporter {
    function who() external view returns (address) {
        return msg.sender;
    }
}

contract PrankingHandler {
    Vm constant VM = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    bool public called;

    function act() external {
        VM.startPrank(address(0x777));
        called = true;
    }
}

contract RepeatPrankingHandler {
    Vm constant VM = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    SenderReporter reporter;
    uint256 calls;
    bool public violated;

    constructor(SenderReporter reporter_) {
        reporter = reporter_;
    }

    function act() external {
        if (calls++ == 0) {
            VM.startPrank(address(0x777));
            return;
        }
        violated = reporter.who() == address(0x777);
    }
}

contract SymbolicHandlerPrankInvariant is Test {
    PrankingHandler handler;
    SenderReporter reporter;

    function setUp() public {
        handler = new PrankingHandler();
        reporter = new SenderReporter();
        targetContract(address(handler));
    }

    // Concretely the prank does not reach the predicate, so one act() breaks this. No fuzz
    // runs, so only the symbolic phase can find it.
    /// forge-config: default.symbolic.invariant_depth = 1
    /// forge-config: default.invariant.runs = 0
    function invariant_prankEndsWithHandlerCall() public view {
        assert(!handler.called() || reporter.who() == address(0x777));
    }
}

contract StartingHandler {
    Vm constant VM = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    SenderReporter reporter;
    bool started;
    bool public violated;

    constructor(SenderReporter reporter_) {
        reporter = reporter_;
    }

    function start() external {
        started = true;
        VM.startPrank(address(0x777));
    }

    function query() external {
        if (started && reporter.who() != address(0x777)) {
            violated = true;
        }
    }
}

contract StoppingHandler {
    Vm constant VM = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function stop() external {
        VM.stopPrank();
    }
}

contract OneShotPrankingHandler {
    Vm constant VM = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    SenderReporter reporter;
    bool armed;
    bool queried;
    bool public violated;

    constructor(SenderReporter reporter_) {
        reporter = reporter_;
    }

    function arm() external {
        if (!armed) {
            armed = true;
            VM.prank(address(0x777));
        }
    }

    function query() external {
        if (armed && !queried) {
            queried = true;
            violated = reporter.who() != address(0x777);
        }
    }
}

contract CallingHandler {
    SenderReporter reporter;
    address public lastSender;

    constructor(SenderReporter reporter_) {
        reporter = reporter_;
    }

    function ping() external {
        lastSender = reporter.who();
    }
}

contract SymbolicRepeatHandlerPrankInvariant is Test {
    RepeatPrankingHandler handler;

    function setUp() public {
        handler = new RepeatPrankingHandler(new SenderReporter());
        targetContract(address(handler));
    }

    // Concretely the prank stays with the handler, so its second act() breaks this. No fuzz
    // runs, so only the symbolic phase can find it.
    /// forge-config: default.symbolic.invariant_depth = 2
    /// forge-config: default.invariant.runs = 0
    function invariant_prankStaysWithHandler() public view {
        assert(!handler.violated());
    }
}

contract SymbolicStoppedPrankInvariant is Test {
    StartingHandler starter;

    function setUp() public {
        starter = new StartingHandler(new SenderReporter());
        targetContract(address(starter));
        targetContract(address(new StoppingHandler()));
    }

    // Concretely root frames share one prank slot, so another handler's stopPrank ends the
    // prank. No fuzz runs, so only the symbolic phase can find it.
    /// forge-config: default.symbolic.invariant_depth = 3
    /// forge-config: default.invariant.runs = 0
    function invariant_stoppedPrankStaysStopped() public view {
        assert(!starter.violated());
    }
}

contract RevertingPrankingHandler {
    Vm constant VM = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    SenderReporter reporter;
    bool public violated;

    constructor(SenderReporter reporter_) {
        reporter = reporter_;
    }

    function arm() external {
        VM.startPrank(address(0x777));
        revert("boom");
    }

    function query() external {
        if (reporter.who() == address(0x777)) violated = true;
    }
}

contract SymbolicRevertedPrankInvariant is Test {
    RevertingPrankingHandler handler;

    function setUp() public {
        handler = new RevertingPrankingHandler(new SenderReporter());
        targetContract(address(handler));
    }

    // Concretely cheatcode state is not journaled, so a prank set by a reverted handler call
    // stays with the handler. No fuzz runs, so only the symbolic phase can find it.
    /// forge-config: default.symbolic.invariant_depth = 2
    /// forge-config: default.invariant.runs = 0
    function invariant_revertedPrankStaysWithHandler() public view {
        assert(!handler.violated());
    }
}

contract SymbolicConsumedPrankInvariant is Test {
    OneShotPrankingHandler handler;

    function setUp() public {
        SenderReporter reporter = new SenderReporter();
        handler = new OneShotPrankingHandler(reporter);
        targetContract(address(handler));
        targetContract(address(new CallingHandler(reporter)));
    }

    // A root call from another handler consumes an unused one-shot prank.
    /// forge-config: default.symbolic.invariant_depth = 3
    /// forge-config: default.invariant.runs = 0
    function invariant_oneShotPrankEndsAfterOtherHandlerCalls() public view {
        assert(!handler.violated());
    }
}

contract StoppedPranker {
    Vm constant VM = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function act() external {
        VM.startPrank(address(0xB0B));
        VM.stopPrank();
    }
}

contract NestingHandler {
    StoppedPranker nested = new StoppedPranker();
    bool public violated;

    function nest() external {
        try nested.act() {}
        catch {
            violated = true;
        }
    }
}

contract SymbolicNestedPrankInvariant is Test {
    NestingHandler handler;

    function setUp() public {
        handler = new NestingHandler();
        targetContract(address(handler));
        targetContract(address(new PrankingHandler()));
    }

    // Concretely the unused prank of another handler also blocks one in a nested call. No fuzz
    // runs, so only the symbolic phase can find it.
    /// forge-config: default.symbolic.invariant_depth = 2
    /// forge-config: default.invariant.runs = 0
    function invariant_otherHandlerPrankBlocksNestedPrank() public view {
        assert(!handler.violated());
    }
}

contract SymbolicPrankOriginInvariant is Test {
    SenderReporter reporter;

    function setUp() public {
        reporter = new SenderReporter();
        targetContract(address(new PrankingHandler()));
        targetSender(address(0xB0B));
    }

    // Concretely every call at the depth of a prank restores the origin the prank was set under,
    // here the sender of the handler. No fuzz runs, so only the symbolic phase can find it.
    /// forge-config: default.symbolic.invariant_depth = 1
    /// forge-config: default.invariant.runs = 0
    function invariant_prankRestoresHandlerOrigin() public view {
        reporter.who();
        assert(tx.origin == msg.sender);
    }
}

contract OriginReadingHandler {
    Vm constant VM = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    SenderReporter reporter = new SenderReporter();
    bool public violated;

    function act() external {
        if (tx.origin != msg.sender) violated = true;
        VM.prank(address(0x777), address(0x888));
        reporter.who();
    }
}

contract SymbolicRestoredOriginInvariant is Test {
    OriginReadingHandler handler;

    function setUp() public {
        handler = new OriginReadingHandler();
        targetContract(address(handler));
        targetSender(address(0xB0B));
        targetSender(address(0xA11CE));
    }

    // The origin that a prank restores ends with its handler call, so a later one by another
    // sender has its own.
    /// forge-config: default.symbolic.invariant_depth = 2
    /// forge-config: default.invariant.runs = 0
    function invariant_restoredOriginEndsWithHandlerCall() public view {
        assert(!handler.violated());
    }
}

contract OriginHandler {
    Vm constant VM = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function act(address origin) external {
        VM.startPrank(address(this), origin);
        this.start();
        VM.stopPrank();
        this.report();
    }

    function start() external {
        VM.startPrank(address(0xB0B));
    }

    function report() external view {
        this.ping();
    }

    function ping() external pure {}
}

contract SymbolicLeftOriginInvariant is Test {
    function setUp() public {
        targetContract(address(new OriginHandler()));
        targetSender(address(0xB0B));
    }

    // Concretely ping() restores the origin that start() set its prank under, which stays for the
    // predicate. The symbolic phase does not model that for a symbolic origin.
    /// forge-config: default.symbolic.invariant_depth = 1
    /// forge-config: default.invariant.runs = 0
    function invariant_handlerLeavesNoOrigin() public view {
        assert(tx.origin == msg.sender);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicSetupMappingStorageInvariant")))
    .failure()
    .stdout_eq(str![[r#"
...
Failing tests:
Encountered 2 failing tests in test/SymbolicSetupMappingStorageInvariant.t.sol:SymbolicSetupMappingStorageInvariant
[FAIL: assertion failed: 3 != 10]
	[Sequence] (original: [..], shrunk: 1)
		[SENDER] [SENDER] calldata=pull(uint8) [ARGS]
 invariant_balanceStaysInitialized() ([METRICS])
[FAIL: panic: assertion failed (0x01)]
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=poke() [ARGS]
 invariant_pokerIsNotPranked() ([METRICS])

Encountered a total of 2 failing tests, 0 tests succeeded

Tip: Run `forge test --symbolic --rerun` to retry only the 2 failed tests

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);

    assert_symbolic_witness(
        prj.forge_command().args(symbolic_test("invariant_prankEndsWithHandlerCall")),
    )
    .failure()
    .stdout_eq(str![[r#"
...
Failing tests:
Encountered 1 failing test in test/SymbolicHandlerPrankInvariant.t.sol:SymbolicHandlerPrankInvariant
[FAIL: panic: assertion failed (0x01)]
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=act() [ARGS]
 invariant_prankEndsWithHandlerCall() ([METRICS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --symbolic --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);

    assert_symbolic_witness(prj.forge_command().args(symbolic_test("invariant_prankStaysWithHandler")))
    .failure()
    .stdout_eq(str![[r#"
...
Failing tests:
Encountered 1 failing test in test/SymbolicHandlerPrankInvariant.t.sol:SymbolicRepeatHandlerPrankInvariant
[FAIL: panic: assertion failed (0x01)]
	[Sequence] (original: 2, shrunk: 2)
		[SENDER] [SENDER] calldata=act() [ARGS]
		[SENDER] [SENDER] calldata=act() [ARGS]
 invariant_prankStaysWithHandler() ([METRICS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --symbolic --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);

    assert_symbolic_witness(
        prj.forge_command().args(symbolic_test("invariant_stoppedPrankStaysStopped")),
    )
    .failure()
    .stdout_eq(str![[r#"
...
Failing tests:
Encountered 1 failing test in test/SymbolicHandlerPrankInvariant.t.sol:SymbolicStoppedPrankInvariant
[FAIL: panic: assertion failed (0x01)]
	[Sequence] (original: 3, shrunk: 3)
		[SENDER] [SENDER] calldata=start() [ARGS]
		[SENDER] [SENDER] calldata=stop() [ARGS]
		[SENDER] [SENDER] calldata=query() [ARGS]
 invariant_stoppedPrankStaysStopped() ([METRICS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --symbolic --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);

    assert_symbolic_witness(prj.forge_command().args(symbolic_test("invariant_revertedPrankStaysWithHandler")))
    .failure()
    .stdout_eq(str![[r#"
...
Failing tests:
Encountered 1 failing test in test/SymbolicHandlerPrankInvariant.t.sol:SymbolicRevertedPrankInvariant
[FAIL: panic: assertion failed (0x01)]
	[Sequence] (original: 2, shrunk: 2)
		[SENDER] [SENDER] calldata=arm() [ARGS]
		[SENDER] [SENDER] calldata=query() [ARGS]
 invariant_revertedPrankStaysWithHandler() ([METRICS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --symbolic --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);

    assert_symbolic_witness(prj.forge_command().args(symbolic_test("invariant_oneShotPrankEndsAfterOtherHandlerCalls")))
    .failure()
    .stdout_eq(str![[r#"
...
Failing tests:
Encountered 1 failing test in test/SymbolicHandlerPrankInvariant.t.sol:SymbolicConsumedPrankInvariant
[FAIL: panic: assertion failed (0x01)]
	[Sequence] (original: 3, shrunk: 3)
		[SENDER] [SENDER] calldata=arm() [ARGS]
		[SENDER] [SENDER] calldata=ping() [ARGS]
		[SENDER] [SENDER] calldata=query() [ARGS]
 invariant_oneShotPrankEndsAfterOtherHandlerCalls() ([METRICS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --symbolic --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);

    assert_symbolic_witness(
        prj.forge_command().args(symbolic_test("invariant_otherHandlerPrankBlocksNestedPrank")),
    )
    .failure()
    .stdout_eq(str![[r#"
...
Failing tests:
Encountered 1 failing test in test/SymbolicHandlerPrankInvariant.t.sol:SymbolicNestedPrankInvariant
[FAIL: panic: assertion failed (0x01)]
	[Sequence] (original: 2, shrunk: 2)
		[SENDER] [SENDER] calldata=act() [ARGS]
		[SENDER] [SENDER] calldata=nest() [ARGS]
 invariant_otherHandlerPrankBlocksNestedPrank() ([METRICS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --symbolic --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);

    assert_symbolic_witness(
        prj.forge_command().args(symbolic_test("invariant_prankRestoresHandlerOrigin")),
    )
    .failure()
    .stdout_eq(str![[r#"
...
Failing tests:
Encountered 1 failing test in test/SymbolicHandlerPrankInvariant.t.sol:SymbolicPrankOriginInvariant
[FAIL: panic: assertion failed (0x01)]
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=act() [ARGS]
 invariant_prankRestoresHandlerOrigin() ([METRICS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --symbolic --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);

    let result = invariant_result(&mut cmd, "invariant_restoredOriginEndsWithHandlerCall", true);
    assert_eq!(result["symbolic"]["status"], "pass", "{result}");

    let result = invariant_result(&mut cmd, "invariant_handlerLeavesNoOrigin", true);
    assert_eq!(result["symbolic"]["status"], "incomplete", "{result}");
    assert_eq!(
        result["symbolic"]["incomplete"]["reason"],
        "unsupported symbolic execution feature: symbolic tx.origin left by an earlier call",
        "{result}"
    );
}

#[forgetest_init]
fn symbolic_invariant_zeroes_created_account_storage(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 0);

    prj.add_test(
        "SymbolicCreatedStorageInvariant.t.sol",
        r#"
import "forge-std/Test.sol";

contract FreshStorage {
    function read(uint256 slot) external view returns (uint256 value) {
        assembly {
            value := sload(slot)
        }
    }
}

contract SymbolicCreatedStorageTarget {
    FreshStorage public fresh;
    bool public impossible;

    function deployFresh() external {
        fresh = new FreshStorage();
    }

    function readFresh(uint256 slot) external {
        require(address(fresh) != address(0), "missing fresh");
        if (fresh.read(slot) != 0) {
            impossible = true;
        }
    }
}

contract SymbolicCreatedStorageInvariant is Test {
    SymbolicCreatedStorageTarget target;

    function setUp() public {
        target = new SymbolicCreatedStorageTarget();
        bytes4[] memory selectors = new bytes4[](2);
        selectors[0] = target.deployFresh.selector;
        selectors[1] = target.readFresh.selector;
        targetSelector(FuzzSelector({addr: address(target), selectors: selectors}));
        targetContract(address(target));
        targetSender(address(this));
    }

    /// forge-config: default.symbolic.invariant_depth = 2
    function invariant_noImpossibleCreatedStorage() public view {
        assertFalse(target.impossible());
    }
}
"#,
    );

    let result = invariant_result(&mut cmd, "invariant_noImpossibleCreatedStorage", true);
    assert_eq!(result["status"], "Success");
    assert_eq!(result["symbolic"]["status"], "pass");
}

#[forgetest_init]
fn symbolic_invariant_aliases_concrete_mapping_write_to_symbolic_read(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 0);

    prj.add_test(
        "SymbolicMappingAliasInvariant.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicMappingAliasTarget {
    mapping(uint8 => uint256) public messages;
    bool public accepted;

    function seedZeroRoot() external {
        messages[0] = 1;
    }

    function accept(uint8 root) external {
        if (messages[root] != 0) {
            accepted = true;
        }
    }
}

contract SymbolicMappingAliasInvariant is Test {
    SymbolicMappingAliasTarget target;

    function setUp() public {
        target = new SymbolicMappingAliasTarget();
        bytes4[] memory selectors = new bytes4[](2);
        selectors[0] = target.seedZeroRoot.selector;
        selectors[1] = target.accept.selector;
        targetSelector(FuzzSelector({addr: address(target), selectors: selectors}));
        targetContract(address(target));
    }

    /// forge-config: default.symbolic.invariant_depth = 2
    /// forge-config: default.symbolic.storage_layout = "zero_init"
    function invariant_notAccepted() public view {
        assertFalse(target.accepted());
    }
}
"#,
    );

    let result = invariant_result(&mut cmd, "invariant_notAccepted", false);
    assert_eq!(result["status"], "Failure");
    assert_eq!(result["symbolic"]["status"], "fail_counterexample");
}

#[forgetest_init]
fn symbolic_invariant_solves_multicall_hard_arithmetic(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicInvariantHardArithmetic.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicHardArithmeticMarket {
    bool public borrowed;
    uint256 public supplyAssets;
    uint256 public supplyShares;
    uint256 public collateralAssets;
    uint256 public borrowAssets;
    uint256 public borrowShares;

    function supply(uint8 assets) external {
        require(assets != 0, "zero supply");
        uint256 shares = mulDivDown(assets, supplyShares + 1_000_000, supplyAssets + 1);
        supplyAssets += assets;
        supplyShares += shares;
    }

    function supplyCollateral(uint8 assets) external {
        require(assets != 0, "zero collateral");
        collateralAssets += assets;
    }

    function borrow(uint8 assets) external {
        require(assets != 0, "zero borrow");
        uint256 shares = mulDivUp(assets, borrowShares + 1_000_000, borrowAssets + 1);
        borrowAssets += assets;
        borrowShares += shares;
        require(borrowAssets <= supplyAssets, "insufficient liquidity");
        require(borrowAssets <= collateralAssets, "insufficient collateral");
        borrowed = true;
    }

    function mulDivDown(uint256 x, uint256 y, uint256 d) internal pure returns (uint256) {
        return (x * y) / d;
    }

    function mulDivUp(uint256 x, uint256 y, uint256 d) internal pure returns (uint256) {
        return (x * y + (d - 1)) / d;
    }
}

contract SymbolicInvariantHardArithmetic is Test {
    SymbolicHardArithmeticMarket target;

    function setUp() public {
        target = new SymbolicHardArithmeticMarket();
        bytes4[] memory selectors = new bytes4[](3);
        selectors[0] = target.supply.selector;
        selectors[1] = target.supplyCollateral.selector;
        selectors[2] = target.borrow.selector;
        targetSelector(FuzzSelector({addr: address(target), selectors: selectors}));
        targetContract(address(target));
    }

    /// forge-config: default.symbolic.invariant_depth = 3
    function invariant_notBorrowed() public view {
        assertEq(target.borrowed(), false);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_test("invariant_notBorrowed")))
    .failure()
    .stdout_eq(str![[r#"
...
Failing tests:
Encountered 1 failing test in test/SymbolicInvariantHardArithmetic.t.sol:SymbolicInvariantHardArithmetic
[FAIL: assertion failed: true != false]
	[Sequence] (original: 3, shrunk: 3)
		[SENDER] [SENDER] calldata=supply(uint8) [ARGS]
		[SENDER] [SENDER] calldata=supplyCollateral(uint8) [ARGS]
		[SENDER] [SENDER] calldata=borrow(uint8) [ARGS]
 invariant_notBorrowed() ([METRICS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --symbolic --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);
}

// Top-level invariant sequence calls must look up code through the symbolic
// world overlay so that prior-step `vm.etch` writes are visible. The target
// below deploys a `Counter` whose `value()` returns 0, then exposes an
// `etchCounter` step that overwrites that address with bytecode that returns
// 42 for any call. If the engine fetched code from the backend instead of the
// overlay, the etch effect would be invisible at the next step and the
// (intentionally false) invariant would silently hold.
#[forgetest_init]
fn symbolic_invariant_sees_etched_code_via_overlay(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicOverlayCodeInvariant.t.sol",
        r#"
import "forge-std/Test.sol";

contract Counter {
    function value() external pure returns (uint256) {
        return 0;
    }
}

contract AlwaysReturns42 {
    fallback() external {
        assembly {
            mstore(0, 42)
            return(0, 32)
        }
    }
}

contract OverlayTarget is Test {
    Counter public c;
    address etched;

    constructor() {
        c = new Counter();
        etched = address(new AlwaysReturns42());
    }

    function etchCounter() external {
        vm.etch(address(c), etched.code);
    }

    function callCounter() external view returns (uint256) {
        return c.value();
    }
}

contract SymbolicOverlayCodeInvariant is Test {
    OverlayTarget t;

    function setUp() public {
        t = new OverlayTarget();
        targetContract(address(t));
    }

    /// forge-config: default.symbolic.invariant_depth = 2
    function invariant_counterAlwaysReturnsZero() public view {
        assertEq(t.callCounter(), 0);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_test("invariant_counterAlwaysReturnsZero")))
        .failure()
        .stdout_eq(str![[r#"
...
Failing tests:
Encountered 1 failing test in test/SymbolicOverlayCodeInvariant.t.sol:SymbolicOverlayCodeInvariant
[FAIL: assertion failed: 42 != 0]
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=etchCounter() [ARGS]
 invariant_counterAlwaysReturnsZero() ([METRICS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --symbolic --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);
}

// A handler call to an account with an EIP-7702 delegation runs the code of the delegate with the
// address and storage of the account, as a nested call does.
#[forgetest_init]
fn symbolic_invariant_runs_delegated_target(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 1;
    });

    prj.add_test(
        "SymbolicInvariantDelegatedTarget.t.sol",
        r#"
import "forge-std/Test.sol";

contract DelegatedCounter {
    address immutable self = address(this);
    uint256 public count;

    function bump(uint256 key) external {
        uint256 size;
        assembly {
            size := codesize()
        }
        bool delegated = address(this) != self && address(this).code.length == 23;
        if (key == 7 && delegated && size == self.code.length) count++;
    }
}

contract SymbolicInvariantDelegatedTarget is Test {
    DelegatedCounter account = DelegatedCounter(address(0xB0B));

    function setUp() public {
        address delegate = address(new DelegatedCounter());
        vm.etch(address(account), abi.encodePacked(hex"ef0100", delegate));
        string[] memory artifacts = new string[](1);
        artifacts[0] = "DelegatedCounter";
        targetInterface(FuzzInterface({addr: address(account), artifacts: artifacts}));
        targetContract(address(account));
        targetSender(address(0x1234));
    }

    function invariant_countZero() public view {
        assertEq(account.count(), 0);
    }
}
"#,
    );

    let result = invariant_result(&mut cmd, "invariant_countZero", false);
    assert_eq!(result["symbolic"]["status"], "fail_counterexample", "{result}");
    assert_eq!(result["symbolic"]["replay"]["status"], "confirmed", "{result}");
}

// Mocks and `vm.expectCall` also apply to the call of a handler, a predicate, `afterInvariant` or a
// stateless test itself.
#[forgetest_init]
fn symbolic_root_calls_apply_mocks(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 2;
    });

    prj.add_test(
        "SymbolicRootCallMocks.t.sol",
        r#"
import "forge-std/Test.sol";

contract MockedTarget {
    uint256 public value;
    uint256 public ticks;
    bool public redirected;

    function set(uint256 x) external {
        value = x;
    }

    function tick() external returns (uint256) {
        ticks++;
        return 0;
    }

    function redirect() external virtual {}
}

contract MockedTargetImpl is MockedTarget {
    function redirect() external override {
        redirected = true;
    }
}

contract SymbolicRootCallMocks is Test {
    MockedTarget target = new MockedTarget();
    uint256 reads;
    uint256 read;

    function setUp() public {
        targetContract(address(target));
        targetContract(address(this));
        bytes4[] memory selectors = new bytes4[](1);
        selectors[0] = this.readTick.selector;
        targetSelector(FuzzSelector({addr: address(this), selectors: selectors}));
        targetSender(address(0x1234));

        vm.mockCall(address(target), abi.encodeCall(MockedTarget.set, (5)), "");
        vm.mockFunction(address(target), address(new MockedTargetImpl()), abi.encodeCall(MockedTarget.redirect, ()));
        bytes[] memory ticks = new bytes[](2);
        (ticks[0], ticks[1]) = (abi.encode(1), abi.encode(2));
        vm.mockCalls(address(target), abi.encodeCall(MockedTarget.tick, ()), ticks);
        vm.mockCallRevert(address(this), abi.encodeCall(this.invariant_reverted, ()), "");
        bytes memory panic = abi.encodeWithSignature("Panic(uint256)", 1);
        vm.mockCallRevert(address(this), abi.encodePacked(this.checkPanicked.selector), panic);
        vm.expectCall(address(this), abi.encodeCall(this.invariant_counted, ()), 0);
    }

    function readTick() external {
        reads++;
        read = target.tick();
    }

    function invariant_mocked() public view {
        assertNotEq(target.value(), 5);
        assertEq(target.ticks(), 0);
    }

    function invariant_redirected() public view {
        assertFalse(target.redirected());
    }

    function invariant_queued() public view {
        assertTrue(reads != 1 || read == 1);
    }

    function invariant_reverted() public pure {}

    function invariant_counted() public pure {}

    function checkPanicked(uint256) public pure {}
}

contract SymbolicAfterInvariantMock is Test {
    function setUp() public {
        targetContract(address(new MockedTarget()));
        targetSender(address(0x1234));
        vm.mockCallRevert(address(this), abi.encodeCall(this.afterInvariant, ()), "");
        // No call can match this expectation, so none needs its gas.
        vm.expectCallMinGas(address(0x1234), 0, 1, "", 0);
    }

    function invariant_after() public pure {}

    function afterInvariant() public pure {}
}

// The nested call exceeds the count, which reverts the handler and then the predicate.
contract SymbolicExceededCount is Test {
    MockedTarget target = new MockedTarget();

    function setUp() public {
        targetContract(address(this));
        targetSender(address(0x1234));
        vm.expectCall(address(target), abi.encodeCall(MockedTarget.tick, ()), 0);
    }

    function exceed() external {
        target.tick();
    }

    /// forge-config: default.invariant.check_interval = 0
    function invariant_exceeded() public pure {}
}

// The mock runs a precompile, which rejects the input.
contract SymbolicPrecompileMock is Test {
    function setUp() public {
        address target = address(new MockedTarget());
        targetContract(target);
        targetSender(address(0x1234));
        vm.mockFunction(target, address(9), abi.encodeCall(MockedTarget.redirect, ()));
    }

    /// forge-config: default.invariant.fail_on_revert = true
    function invariant_precompile() public pure {}
}
"#,
    );

    let output =
        cmd.args(["test", "--symbolic", "--json"]).assert_failure().get_output().stdout.clone();
    for (signature, status, replay) in [
        ("invariant_redirected()", "fail_counterexample", "confirmed"),
        ("invariant_mocked()", "pass", "not_required"),
        ("invariant_queued()", "fail_counterexample", "confirmed"),
        ("invariant_reverted()", "fail_counterexample", "confirmed"),
        ("invariant_counted()", "fail_counterexample", "confirmed"),
        ("invariant_after()", "fail_counterexample", "confirmed"),
        ("invariant_exceeded()", "fail_counterexample", "confirmed"),
        ("invariant_precompile()", "incomplete", "not_required"),
        ("checkPanicked(uint256)", "fail_counterexample", "confirmed"),
    ] {
        let result = json_test_result(&output, signature);
        assert_eq!(result["symbolic"]["status"], status, "{signature}: {result}");
        assert_eq!(result["symbolic"]["replay"]["status"], replay, "{signature}: {result}");
    }
}

#[forgetest_init]
fn symbolic_predicate_assumptions_report_incomplete(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 1;
    });

    prj.add_test(
        "SymbolicPredicateAssumptions.t.sol",
        r#"
import "forge-std/Test.sol";

contract AssumptionTarget {
    bool public value;

    function set(bool next) external {
        value = next;
    }
}

abstract contract PredicateAssumptionBase is Test {
    AssumptionTarget internal target;

    function setUp() public {
        target = new AssumptionTarget();
        targetContract(address(target));
        targetSender(address(this));
    }
}

contract ConstantPredicateAssumption is PredicateAssumptionBase {
    function invariant_condition() public {
        vm.assume(false);
    }
}

contract MixedPredicateAssumption is PredicateAssumptionBase {
    function invariant_condition() public {
        vm.assume(!target.value());
    }
}

contract BranchedPredicateAssumption is PredicateAssumptionBase {
    function invariant_condition() public {
        if (target.value()) vm.assume(false);
    }
}

contract CaughtPredicateAssumption is PredicateAssumptionBase {
    function reject() external {
        vm.assume(false);
    }

    function invariant_condition() public {
        try this.reject() {} catch {}
    }
}

contract AfterPredicateAssumption is PredicateAssumptionBase {
    function invariant_condition() public pure {}

    function afterInvariant() public {
        vm.assume(!target.value());
    }
}
"#,
    );

    cmd.args(symbolic_test_json("invariant_condition"))
        .assert_json_stdout_with_status(
            false,
            str![[r#"
{
  "test/SymbolicPredicateAssumptions.t.sol:ConstantPredicateAssumption": {
    "test_results": {
      "invariant_condition()": {
        "status": "Failure",
        "symbolic": {
          "status": "incomplete",
          "incomplete": {
            "kind": "stuck",
            "reason": "unsupported symbolic execution feature: vm.assume may reject an invariant predicate"
          },
          "...": "{...}"
        },
        "...": "{...}"
      }
    },
    "...": "{...}"
  },
  "test/SymbolicPredicateAssumptions.t.sol:MixedPredicateAssumption": {
    "test_results": {
      "invariant_condition()": {
        "status": "Success",
        "symbolic": {
          "status": "incomplete",
          "incomplete": {
            "kind": "stuck",
            "reason": "unsupported symbolic execution feature: vm.assume may reject an invariant predicate"
          },
          "...": "{...}"
        },
        "...": "{...}"
      }
    },
    "...": "{...}"
  },
  "test/SymbolicPredicateAssumptions.t.sol:BranchedPredicateAssumption": {
    "test_results": {
      "invariant_condition()": {
        "status": "Success",
        "symbolic": {
          "status": "incomplete",
          "incomplete": {
            "kind": "stuck",
            "reason": "unsupported symbolic execution feature: vm.assume may reject an invariant predicate"
          },
          "...": "{...}"
        },
        "...": "{...}"
      }
    },
    "...": "{...}"
  },
  "test/SymbolicPredicateAssumptions.t.sol:CaughtPredicateAssumption": {
    "test_results": {
      "invariant_condition()": {
        "status": "Success",
        "symbolic": {
          "status": "incomplete",
          "incomplete": {
            "kind": "stuck",
            "reason": "unsupported symbolic execution feature: vm.assume may reject an invariant predicate"
          },
          "...": "{...}"
        },
        "...": "{...}"
      }
    },
    "...": "{...}"
  },
  "test/SymbolicPredicateAssumptions.t.sol:AfterPredicateAssumption": {
    "test_results": {
      "invariant_condition()": {
        "status": "Success",
        "symbolic": {
          "status": "incomplete",
          "incomplete": {
            "kind": "stuck",
            "reason": "unsupported symbolic execution feature: vm.assume may reject an invariant predicate"
          },
          "...": "{...}"
        },
        "...": "{...}"
      }
    },
    "...": "{...}"
  }
}
"#]],
        );
}

#[forgetest_init]
fn symbolic_predicate_assumptions_preserve_handler_filtering(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 2;
    });

    prj.add_test(
        "SymbolicHandlerAssumptions.t.sol",
        r#"
import "forge-std/Test.sol";

contract FilteredAssumptionTarget is Test {
    uint256 public value;

    function set(uint256 next) external {
        vm.assume(next < 10);
        value = next;
    }
}

contract SymbolicHandlerAssumptions is Test {
    FilteredAssumptionTarget internal target;

    function setUp() public {
        target = new FilteredAssumptionTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    function acceptBound() external {
        vm.assume(target.value() < 10);
    }

    function invariant_condition() public {
        this.acceptBound();
    }

    function afterInvariant() public {
        this.acceptBound();
    }
}
"#,
    );

    cmd.args(symbolic_test_json("invariant_condition")).assert_json_stdout(str![[r#"
{
  "test/SymbolicHandlerAssumptions.t.sol:SymbolicHandlerAssumptions": {
    "test_results": {
      "invariant_condition()": {
        "status": "Success",
        "symbolic": {
          "status": "pass",
          "incomplete": null,
          "...": "{...}"
        },
        "...": "{...}"
      }
    },
    "...": "{...}"
  }
}
"#]]);
}

#[forgetest_init]
fn symbolic_invariant_replays_generic_storage(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 0);
    prj.add_test(
        "SymbolicGenericReplay.t.sol",
        r#"
import "forge-std/Test.sol";

contract GenericStorageTarget {
    uint256 value;
    mapping(uint256 => uint256) values;

    function read(uint256 key) external {
        require(key > 0 && key < 4);
        require(value == 42);
        require(values[key] == 17);
        assert(false);
    }
}

contract SymbolicGenericReplay is Test {
    function setUp() public {
        targetContract(address(new GenericStorageTarget()));
    }

    /// forge-config: default.symbolic.storage_layout = "generic"
    /// forge-config: default.symbolic.invariant_depth = 1
    function invariant_ok() public pure {}
}
"#,
    );

    for mode in ["--symbolic", "--rerun"] {
        assert_symbolic_witness(cmd.forge_fuse().args([
            "test",
            mode,
            "--match-contract",
            "SymbolicGenericReplay",
        ]))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicGenericReplay.t.sol:SymbolicGenericReplay
Assertion Tests: 1 assertion bug(s) found
[FAIL: panic: assertion failed (0x01)] test/SymbolicGenericReplay.t.sol:GenericStorageTarget::read
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=read(uint256) [ARGS]
 invariant_ok() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
    }
}

// Arbitrary storage keeps slots that setUp wrote with `vm.store`, so neither the model nor replay
// may give them other values, which would report a handler failure concrete execution cannot reach.
#[forgetest_init]
fn symbolic_invariant_replay_keeps_stored_arbitrary_slots(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 0);
    prj.add_test(
        "SymbolicStoredSlotReplay.t.sol",
        r#"
import "forge-std/Test.sol";

contract StoredSlotTarget {
    mapping(uint256 => uint256) values;
    uint256 pokes;

    function poke(uint256 key) external {
        pokes = 1;
        assert(!(key < 2 && values[key] == 777));
    }
}

contract SymbolicStoredSlotReplay is Test {
    function setUp() public {
        StoredSlotTarget target = new StoredSlotTarget();
        vm.setArbitraryStorage(address(target), true);
        vm.store(address(target), keccak256(abi.encode(uint256(0), uint256(0))), bytes32(uint256(5)));
        vm.store(address(target), keccak256(abi.encode(uint256(1), uint256(0))), bytes32(uint256(5)));
        targetContract(address(target));
        targetSender(address(0x1234));
    }

    /// forge-config: default.symbolic.invariant_depth = 1
    function invariant_ok() public pure {}
}
"#,
    );

    let result = json_result(
        &mut cmd,
        symbolic_contract_json("SymbolicStoredSlotReplay"),
        true,
        "invariant_ok()",
    );
    assert_eq!(result["symbolic"]["status"], "pass", "{result}");
    assert_eq!(result["symbolic"]["replay"]["status"], "not_required", "{result}");
}

// Concrete invariant checks do not commit predicate writes, so `afterInvariant` must see the
// post-handler state rather than the predicate's.
#[forgetest_init]
fn symbolic_after_invariant_ignores_predicate_writes(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 1;
    });

    prj.add_test(
        "SymbolicAfterInvariantState.t.sol",
        r#"
import "forge-std/Test.sol";

contract AfterInvariantTarget {
    uint256 public x;

    function poke() external {
        x = 1;
    }
}

abstract contract AfterInvariantStateBase is Test {
    AfterInvariantTarget target;
    uint256 predicateRan;

    function setUp() public {
        target = new AfterInvariantTarget();
        targetContract(address(target));
        targetSender(address(0x1234));
    }

    function invariant_marks() public {
        predicateRan = 1;
    }
}

contract AfterInvariantSeesHandlerState is AfterInvariantStateBase {
    function afterInvariant() public view {
        require(predicateRan == 0, "predicate state leaked");
    }
}

contract AfterInvariantExpectsPredicateState is AfterInvariantStateBase {
    function afterInvariant() public view {
        require(predicateRan == 1, "predicate state not visible");
    }
}
"#,
    );

    cmd.args(symbolic_test_json("invariant_marks")).assert_json_stdout_with_status(
        false,
        str![[r#"
{
  "test/SymbolicAfterInvariantState.t.sol:AfterInvariantSeesHandlerState": {
    "test_results": {
      "invariant_marks()": {
        "status": "Success",
        "symbolic": {
          "status": "pass",
          "...": "{...}"
        },
        "...": "{...}"
      }
    },
    "...": "{...}"
  },
  "test/SymbolicAfterInvariantState.t.sol:AfterInvariantExpectsPredicateState": {
    "test_results": {
      "invariant_marks()": {
        "status": "Failure",
        "symbolic": {
          "status": "fail_counterexample",
          "replay": {
            "status": "confirmed",
            "...": "{...}"
          },
          "...": "{...}"
        },
        "...": "{...}"
      }
    },
    "...": "{...}"
  }
}
"#]],
    );
}

// An unmet `vm.expectRevert` bubbled out of a handler is a handler revert, not a failure, as in
// concrete invariant campaigns without `fail_on_revert`.
#[forgetest_init]
fn symbolic_invariant_handler_unmet_expect_revert_is_revert(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 1;
    });

    prj.add_test(
        "SymbolicHandlerUnmetExpectRevert.t.sol",
        r#"
import "forge-std/Test.sol";

contract UnmetCounter {
    uint256 public value;

    function set(uint256 x) external {
        value = x;
    }
}

contract UnmetHandler is Test {
    UnmetCounter public counter = new UnmetCounter();

    function poke(uint256 x) external {
        vm.expectRevert();
        counter.set(x);
    }
}

contract SymbolicHandlerUnmetExpectRevert is Test {
    UnmetHandler handler;

    function setUp() public {
        handler = new UnmetHandler();
        targetContract(address(handler));
        targetSender(address(0x1234));
    }

    function invariant_holds() public pure {}
}
"#,
    );

    cmd.args(symbolic_test_json("invariant_holds")).assert_json_stdout_with_status(
        true,
        str![[r#"
{
  "test/SymbolicHandlerUnmetExpectRevert.t.sol:SymbolicHandlerUnmetExpectRevert": {
    "test_results": {
      "invariant_holds()": {
        "status": "Success",
        "symbolic": {
          "status": "pass",
          "...": "{...}"
        },
        "...": "{...}"
      }
    },
    "...": "{...}"
  }
}
"#]],
    );
}

// As in Forge's invariant campaign, a pending `vm.expectRevert` is settled when a call of the
// sequence ends, also by a revert or a halt, and `vm.assumeNoRevert` ends with the call. Other
// unmet expectations stay pending for the next call.
#[forgetest_init]
fn symbolic_invariant_settles_pending_expectations(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 2;
    });

    prj.add_test(
        "SymbolicPendingExpectations.t.sol",
        r#"
import "forge-std/Test.sol";

contract PendingCallee {
    function fails() external pure returns (uint256) {
        revert();
    }
}

abstract contract PendingBase is Test {
    event Ping();

    PendingCallee callee = new PendingCallee();
    bool reached;

    function setUp() public {
        targetContract(address(this));
        targetSender(address(0x1234));
    }

    // The block number that `leave` sets survives its revert. The caught revert would meet an
    // expectation that is still pending.
    function go() external virtual {
        if (block.number == 42) {
            try callee.fails() {} catch { reached = true; }
        }
    }

    // The caught reverts meet an expectation that is still pending, which else fails this check.
    function check() internal view {
        try callee.fails() {} catch {}
        try callee.fails() {} catch {}
        assertFalse(reached);
    }
}

// The revert does not meet the expectation, which ends with it.
contract DroppedExpectation is PendingBase {
    function leave() external {
        vm.roll(42);
        vm.expectRevert(uint64(2));
        revert();
    }

    function invariant_dropped() public view {
        check();
    }
}

// The revert is the second of three expected ones.
contract KeptExpectation is PendingBase {
    function leave() external {
        vm.roll(42);
        vm.expectRevert(uint64(3));
        callee.fails();
        revert();
    }

    function go() external override {
        if (block.number == 42) {
            callee.fails();
            reached = true;
        }
    }

    function invariant_kept() public view {
        check();
    }
}

// A revert that meets the expectation is a success without effects, also in a predicate.
contract MetExpectation is PendingBase {
    function leave() external {
        vm.expectRevert(uint64(2));
        callee.fails();
        reached = true;
        revert();
    }

    /// forge-config: default.invariant.fail_on_revert = true
    function invariant_met() public {
        assertFalse(reached);
        vm.expectRevert(uint64(2));
        callee.fails();
        revert();
    }

    function afterInvariant() public {
        vm.expectRevert(uint64(2));
        callee.fails();
        revert();
    }
}

// Only one value meets the expectation and leaves a count, which fails the invariant.
contract AmbiguousExpectation is PendingBase {
    error Reason(uint256);

    function leave(uint256 x) external {
        vm.expectRevert(abi.encodeWithSelector(Reason.selector, 1), uint64(3));
        this.failWith(1);
        failWith(x);
    }

    function failWith(uint256 x) public pure {
        revert Reason(x);
    }

    function invariant_ambiguous() public pure {}
}

// A call that returns without meeting the expectation reverts, but Forge keeps its writes.
contract ReturnedExpectation is PendingBase {
    function leave() external {
        vm.expectRevert();
        reached = true;
    }

    function invariant_returned() public view {
        assertFalse(reached);
    }
}

contract RejectedAssumption is PendingBase {
    function leave() external {
        vm.roll(42);
        vm.expectRevert();
        vm.assume(false);
    }

    function invariant_rejected() public view {
        check();
    }
}

// An `INVALID` fails an assertion only without a pending expectation.
contract HaltedExpectation is PendingBase {
    function leave() external {
        vm.roll(42);
        vm.expectRevert();
        assembly { invalid() }
    }

    function go() external override {
        if (block.number == 42) assembly { invalid() }
    }

    function invariant_halted() public view {
        check();
    }
}

contract EndedAssumption is PendingBase {
    function leave() external {
        if (!reached) vm.assumeNoRevert();
        reached = true;
    }

    function go() external override {
        if (reached) callee.fails();
    }

    /// forge-config: default.invariant.fail_on_revert = true
    function invariant_ended() public pure {}
}

contract UnmetEmit is PendingBase {
    function leave() external {
        vm.expectEmit();
        emit Ping();
        revert();
    }

    /// forge-config: default.invariant.check_interval = 0
    function invariant_unmet() public pure {}
}

// Unlike a revert, an exceptional halt ends an expectation that no log is emitted.
contract HaltedEmit is PendingBase {
    function leave() external {
        vm.expectEmit(address(this), 0);
        emit Ping();
        assembly { returndatacopy(0, 0, 1000) }
    }

    /// forge-config: default.invariant.check_interval = 2
    function invariant_haltedEmit() public {
        emit Ping();
    }
}
"#,
    );

    let output =
        cmd.args(["test", "--symbolic", "--json"]).assert_failure().get_output().stdout.clone();
    for (signature, status, replay) in [
        ("invariant_dropped()", "fail_counterexample", "confirmed"),
        ("invariant_kept()", "fail_counterexample", "confirmed"),
        ("invariant_met()", "pass", "not_required"),
        ("invariant_ambiguous()", "incomplete", "not_required"),
        ("invariant_returned()", "fail_counterexample", "confirmed"),
        ("invariant_rejected()", "fail_counterexample", "confirmed"),
        ("invariant_halted()", "fail_counterexample", "confirmed"),
        ("invariant_ended()", "fail_counterexample", "confirmed"),
        ("invariant_unmet()", "fail_counterexample", "confirmed"),
        ("invariant_haltedEmit()", "pass", "not_required"),
    ] {
        let result = json_test_result(&output, signature);
        assert_eq!(result["symbolic"]["status"], status, "{signature}: {result}");
        assert_eq!(result["symbolic"]["replay"]["status"], replay, "{signature}: {result}");
    }
}

#[forgetest_init]
fn symbolic_invariant_suite_checks_non_anchor_predicate(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 1;
    });

    prj.add_test(
        "SymbolicSuite.t.sol",
        r#"
import "forge-std/Test.sol";

contract SuiteTarget {
    bool public broken;

    function step(uint256 value) external {
        if (value == 123456789012345678901234567890) broken = true;
    }
}

contract SymbolicSuite is Test {
    SuiteTarget target;

    function setUp() public {
        target = new SuiteTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    function invariant_a() public pure {}

    function invariant_z() public view {
        assertFalse(target.broken());
    }
}
"#,
    );

    cmd.args(symbolic_contract_json("SymbolicSuite")).assert_json_stdout_with_status(
        false,
        str![[r#"
{
  "test/SymbolicSuite.t.sol:SymbolicSuite": {
    "test_results": {
      "invariant_a()": {
        "status": "Success",
        "symbolic": { "status": "pass", "...": "{...}" },
        "kind": { "Invariant": { "runs": 0, "calls": 0, "...": "{...}" } },
        "...": "{...}"
      },
      "invariant_z()": {
        "status": "Failure",
        "symbolic": {
          "status": "fail_counterexample",
          "replay": { "required": true, "status": "confirmed", "reason": null },
          "...": "{...}"
        },
        "...": "{...}"
      }
    },
    "...": "{...}"
  }
}
"#]],
    );
}

#[forgetest_init]
fn symbolic_invariant_suite_preserves_predicate_bounds(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.enabled = true;
    });

    prj.add_test(
        "SymbolicSuiteBounds.t.sol",
        r#"
import "forge-std/Test.sol";

contract SuiteCounter {
    uint256 public count;

    function step() external {
        count++;
    }
}

contract SymbolicSuiteBounds is Test {
    SuiteCounter target;

    function setUp() public {
        target = new SuiteCounter();
        targetContract(address(target));
        targetSender(address(this));
    }

    /// forge-config: default.symbolic.invariant_depth = 1
    function invariant_a() public view {
        assertLt(target.count(), 2);
    }

    /// forge-config: default.symbolic.invariant_depth = 2
    function invariant_z() public view {
        assertLt(target.count(), 2);
    }
}
"#,
    );

    cmd.args(["test", "--json", "--match-contract", "SymbolicSuiteBounds"])
        .assert_json_stdout_with_status(
            false,
            str![[r#"
{
  "test/SymbolicSuiteBounds.t.sol:SymbolicSuiteBounds": {
    "test_results": {
      "invariant_a()": {
        "status": "Success",
        "symbolic": {
          "status": "pass",
          "bounds": { "invariant_depth": 1, "...": "{...}" },
          "...": "{...}"
        },
        "kind": { "Invariant": { "runs": 0, "calls": 0, "...": "{...}" } },
        "...": "{...}"
      },
      "invariant_z()": {
        "status": "Failure",
        "symbolic": {
          "status": "fail_counterexample",
          "bounds": { "invariant_depth": 2, "...": "{...}" },
          "replay": { "required": true, "status": "confirmed", "reason": null },
          "...": "{...}"
        },
        "...": "{...}"
      }
    },
    "...": "{...}"
  }
}
"#]],
        );
}

#[forgetest_init]
fn symbolic_invariant_suite_honors_non_anchor_inline_enable(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 1;
    });

    prj.add_test(
        "SymbolicSuiteInline.t.sol",
        r#"
import "forge-std/Test.sol";

contract InlineSuiteTarget {
    bool public broken;

    function step(bool value) external {
        broken = value;
    }
}

contract SymbolicSuiteInline is Test {
    InlineSuiteTarget target;

    function setUp() public {
        target = new InlineSuiteTarget();
        targetContract(address(target));
        targetSender(address(this));
    }

    function invariant_a() public pure {}

    /// forge-config: default.symbolic.enabled = true
    function invariant_z() public view {
        assertFalse(target.broken());
    }
}
"#,
    );

    cmd.args(["test", "--json", "--match-contract", "SymbolicSuiteInline"])
        .assert_json_stdout_with_status(
            false,
            str![[r#"
{
  "test/SymbolicSuiteInline.t.sol:SymbolicSuiteInline": {
    "test_results": {
      "invariant_a()": {
        "status": "Success",
        "kind": { "Invariant": { "runs": 0, "calls": 0, "...": "{...}" } },
        "...": "{...}"
      },
      "invariant_z()": {
        "status": "Failure",
        "symbolic": {
          "status": "fail_counterexample",
          "replay": { "required": true, "status": "confirmed", "reason": null },
          "...": "{...}"
        },
        "...": "{...}"
      }
    },
    "...": "{...}"
  }
}
"#]],
        );
}

// Confirming the solver's witness runs cheatcodes as the campaign does, so a handler that reads the
// clock still confirms it, even with shrinking disabled.
#[forgetest_init]
fn symbolic_invariant_confirms_witness_with_host_reads(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.invariant.shrink_run_limit = 0;
    });

    prj.add_test(
        "SymbolicHostReads.t.sol",
        r#"
import "forge-std/Test.sol";

contract ClockTarget is Test {
    bool public flag;

    function set(uint256 x) external {
        uint256 time = vm.unixTime();
        if (x == 42 && time > 0) flag = true;
    }
}

contract SymbolicHostReads is Test {
    ClockTarget target;

    function setUp() public {
        target = new ClockTarget();
        targetContract(address(target));
    }

    /// forge-config: default.symbolic.invariant_depth = 1
    function invariant_flagUnset() public view {
        assertFalse(target.flag());
    }
}
"#,
    );

    cmd.args(symbolic_test("invariant_flagUnset")).assert_failure().stdout_eq(str![[r#"
...
[FAIL: assertion failed]
	[Sequence] (original: 1, shrunk: 1)
		sender=[..] calldata=set(uint256) args=[42]
...
"#]]);
}

// A timed campaign's shrink deadline passes during minimization, which must keep the candidates it
// confirmed before then. Only a later shrink candidate stalls, so finding and identifying the
// original failure does not depend on executing a busy loop within the campaign's timeout.
#[forgetest_init]
fn symbolic_invariant_keeps_minimization_at_shrink_deadline(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.timeout = Some(1);
        config.invariant.workers =
            foundry_config::InvariantWorkers::Fixed(std::num::NonZeroUsize::new(1).unwrap());
        // Leave the failure to the timed campaign, whose shrink deadline minimization shares.
        config.symbolic.invariant_depth = 0;
    });

    prj.add_test(
        "SymbolicShrinkDeadline.t.sol",
        r#"
import "forge-std/Test.sol";

contract SlowTarget {
    uint256 public value;

    function step(uint256 x) external {
        value = x;
    }
}

contract SymbolicShrinkDeadline is Test {
    SlowTarget target;

    function setUp() public {
        target = new SlowTarget();
        targetContract(address(target));
    }

    function invariant_notBroken() public {
        // Stop at the deadline, not at an out-of-gas failure that could finish minimization.
        vm.pauseGasMetering();
        while (target.value() == 1001) {}
        assertFalse(target.value() > 1000);
    }
}
"#,
    );

    let result = json_result(
        &mut cmd,
        ["test", "--symbolic", "--json", "--fuzz-seed", "1"],
        false,
        "invariant_notBroken()",
    );
    let failure = &result["invariant_failures"][0];
    let accepted = failure["minimization"]["accepted"].as_u64();
    assert!(accepted.is_some_and(|accepted| accepted > 0), "{result}");
    // The stalled candidate must not replace a failure confirmed before the deadline.
    assert_ne!(failure["counterexample"]["Sequence"][1][0]["args"], "1001", "{result}");
}

// A `vm.skip(true)` in a handler reverts the call, as in concrete invariant campaigns, so it fails
// an invariant under `fail_on_revert` instead of discarding the sequence.
#[forgetest_init]
fn symbolic_invariant_handler_skip_is_revert(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.invariant.fail_on_revert = true;
        config.symbolic.invariant_depth = 1;
    });

    prj.add_test(
        "SymbolicHandlerSkip.t.sol",
        r#"
import "forge-std/Test.sol";

contract SkipHandler is Test {
    function skipIt() external {
        vm.skip(true);
    }
}

contract SymbolicHandlerSkip is Test {
    SkipHandler handler;

    function setUp() public {
        handler = new SkipHandler();
        targetContract(address(handler));
        targetSender(address(0x1234));
    }

    function invariant_holds() public pure {}
}
"#,
    );

    let result = invariant_result(&mut cmd, "invariant_holds", false);
    assert_eq!(result["symbolic"]["status"], "fail_counterexample", "{result}");
    assert_eq!(result["symbolic"]["replay"]["status"], "confirmed", "{result}");
}

// A handler call that leaves `vm.expectCall` unmet is a revert, as in concrete invariant campaigns
// without `fail_on_revert`, so the campaign goes on to find the real counterexample.
#[forgetest_init]
fn symbolic_invariant_handler_unmet_expect_call_is_revert(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 1;
    });

    prj.add_test(
        "SymbolicHandlerUnmetExpectCall.t.sol",
        r#"
import "forge-std/Test.sol";

contract ExpectTarget {
    function ping() external {}
}

contract ExpectHandler is Test {
    ExpectTarget public target = new ExpectTarget();
    uint256 public count;

    function expectPing() external {
        vm.expectCall(address(target), abi.encodeCall(ExpectTarget.ping, ()));
    }

    // Targets run in name order, so this one runs after the handler that leaves the expectation.
    function zBump() external {
        count++;
    }
}

contract SymbolicHandlerUnmetExpectCall is Test {
    ExpectHandler handler;

    function setUp() public {
        handler = new ExpectHandler();
        targetContract(address(handler));
        targetSender(address(0x1234));
    }

    function invariant_countZero() public view {
        assertEq(handler.count(), 0);
    }
}
"#,
    );

    let result = invariant_result(&mut cmd, "invariant_countZero", false);
    assert_eq!(result["symbolic"]["status"], "fail_counterexample", "{result}");
    assert_eq!(result["symbolic"]["replay"]["status"], "confirmed", "{result}");
}

#[forgetest_init]
fn symbolic_invariant_retries_deferred_nested_arithmetic(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 1;
        config.symbolic.timeout = Some(5);
    });

    prj.add_test(
        "SymbolicInvariantDeferredArithmetic.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicInvariantSquareTarget {
    bool immutable skipSquare;
    uint256 public total;

    constructor(bool skipSquare_) {
        skipSquare = skipSquare_;
    }

    function add(uint256 base) external {
        // A square cannot equal two, but interval bounds alone cannot establish that.
        require(base * base != 2);
        if (skipSquare && base * base == 961) return;
        total += base;
    }
}

contract SymbolicInvariantSquareHandler {
    SymbolicInvariantSquareTarget public target;
    uint256 public ghost;

    constructor(SymbolicInvariantSquareTarget target_) {
        target = target_;
    }

    function add(uint256 base) external {
        if (base == 0 || base >= 1_000) return;
        target.add(base);
        ghost += base;
    }
}

abstract contract SymbolicInvariantDeferredBase is Test {
    SymbolicInvariantSquareTarget target;
    SymbolicInvariantSquareHandler handler;

    function skipSquare() internal pure virtual returns (bool);

    function setUp() public {
        target = new SymbolicInvariantSquareTarget(skipSquare());
        handler = new SymbolicInvariantSquareHandler(target);
        targetContract(address(handler));
        targetSender(address(this));
    }

    function invariant_ghostMatchesTotal() public view {
        assert(handler.ghost() == target.total());
    }
}

contract SymbolicInvariantDeferredArithmetic is SymbolicInvariantDeferredBase {
    function skipSquare() internal pure override returns (bool) {
        return false;
    }
}

contract SymbolicInvariantDeferredArithmeticBug is SymbolicInvariantDeferredBase {
    function skipSquare() internal pure override returns (bool) {
        return true;
    }
}
"#,
    );

    let result = json_result(
        &mut cmd,
        symbolic_contract_json("^SymbolicInvariantDeferredArithmetic$"),
        true,
        "invariant_ghostMatchesTotal()",
    );
    assert_eq!(result["symbolic"]["status"], "pass", "{}", result["symbolic"]["incomplete"]);
    assert!(result["symbolic"]["solver"]["stats"]["smt_queries"].as_u64().unwrap() > 0);
    // The retry does not count the paths that the first pass completed.
    assert_eq!(result["symbolic"]["solver"]["stats"]["paths"], 5, "{result}");

    // The branch the first pass deferred hides the bug.
    let result = json_result(
        &mut cmd,
        symbolic_contract_json("SymbolicInvariantDeferredArithmeticBug"),
        false,
        "invariant_ghostMatchesTotal()",
    );
    assert_eq!(result["symbolic"]["status"], "fail_counterexample", "{result}");
    assert_eq!(result["symbolic"]["replay"]["status"], "confirmed", "{result}");
}

// Without `targetContract`, Forge also targets project contracts that a sequence creates or
// touches and its artifact filters target. A run that reaches none passes, while one whose
// handler creates a targeted contract stays incomplete.
#[forgetest_init]
fn symbolic_invariant_without_target_contract(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 0);

    prj.add_test(
        "SymbolicInvariantImplicitTargets.t.sol",
        r#"
import "forge-std/Test.sol";

contract ImplicitCounter {
    uint256 public x;

    function set(uint256 v) external {
        if (v < 10) x = v;
    }
}

contract ImplicitFactory {
    ImplicitCounter public last;

    function create() external {
        last = new ImplicitCounter();
    }
}

contract ExcludedHelper {
    uint256 public y;

    function poke() external {
        y = 1;
    }
}

contract ExcludedFactory {
    ExcludedHelper public last;

    function create() external {
        last = new ExcludedHelper();
    }
}

contract SymbolicInvariantImplicitTargets is Test {
    ImplicitCounter counter;

    function setUp() public {
        counter = new ImplicitCounter();
        targetSender(address(0xA11CE));
    }

    /// forge-config: default.symbolic.invariant_depth = 2
    function invariant_implicitSmall() public view {
        assert(counter.x() < 10);
    }
}

contract SymbolicInvariantDiscoveredTarget is Test {
    ImplicitCounter counter;
    ImplicitFactory factory;

    function setUp() public {
        counter = new ImplicitCounter();
        factory = new ImplicitFactory();
        targetSender(address(0xA11CE));
    }

    /// forge-config: default.symbolic.invariant_depth = 2
    function invariant_discoveredSmall() public view {
        assert(counter.x() < 10);
    }
}

contract SymbolicInvariantExcludedDiscovery is Test {
    ImplicitCounter counter;
    ExcludedFactory factory;

    function setUp() public {
        counter = new ImplicitCounter();
        factory = new ExcludedFactory();
        targetSender(address(0xA11CE));
        excludeArtifact("test/SymbolicInvariantImplicitTargets.t.sol:ExcludedHelper");
    }

    /// forge-config: default.symbolic.invariant_depth = 2
    function invariant_excludedSmall() public view {
        assert(counter.x() < 10);
    }
}
"#,
    );

    let result = invariant_result(&mut cmd, "invariant_implicitSmall", true);
    assert_eq!(result["symbolic"]["status"], "pass", "{}", result["symbolic"]["incomplete"]);

    let result = invariant_result(&mut cmd, "invariant_excludedSmall", true);
    assert_eq!(result["symbolic"]["status"], "pass", "{}", result["symbolic"]["incomplete"]);

    let result = invariant_result(&mut cmd, "invariant_discoveredSmall", true);
    assert_eq!(result["symbolic"]["status"], "incomplete", "{result}");
    assert_eq!(
        result["symbolic"]["incomplete"]["reason"],
        "symbolic invariant execution does not model targets discovered during the run",
        "{result}"
    );
}

// Forge touches the sender of a handler call, the beneficiary of its block, a pranked account, and
// the beneficiary of a self-destruct, even of one without ether. Without `targetContract`, a
// contract with project code that `setUp` placed there becomes a target of later calls, which only
// `excludeContract` prevents.
#[forgetest_init]
fn symbolic_invariant_targets_touched_contracts(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 2;
    });

    prj.add_test(
        "SymbolicInvariantTouchedTargets.t.sol",
        r#"
import "forge-std/Test.sol";

contract TouchedVault {
    uint256 public total;

    function add() external {
        ++total;
    }
}

contract TouchedCounter {
    uint256 public calls;

    function poke() external {
        ++calls;
    }
}

contract TouchedPranker is Test {
    uint256 public calls;

    function prank(address account) external {
        vm.prank(account);
        ++calls;
    }
}

// Sends nothing to the vault, but touches it.
contract TouchedDestroyer {
    uint256 public calls;

    function destroy() external {
        ++calls;
        selfdestruct(payable(0x4200000000000000000000000000000000000011));
    }
}

contract TouchedDestroyerCaller {
    TouchedDestroyer immutable destroyer;

    constructor(TouchedDestroyer destroyer_) {
        destroyer = destroyer_;
    }

    function destroy() external {
        destroyer.destroy();
    }
}

abstract contract TouchedTargetTest is Test {
    TouchedVault constant vault = TouchedVault(0x4200000000000000000000000000000000000011);
    TouchedCounter counter;

    function setUp() public virtual {
        vm.etch(address(vault), type(TouchedVault).runtimeCode);
        counter = new TouchedCounter();
    }

    function invariant_calls() public view {
        assert(counter.calls() < 3);
    }

    function afterInvariant() public view {
        assert(vault.total() == 0);
    }
}

contract AnySenderTest is TouchedTargetTest {}

contract ExcludedTest is TouchedTargetTest {
    function setUp() public override {
        super.setUp();
        excludeContract(address(vault));
    }
}

contract OtherSenderTest is TouchedTargetTest {
    function setUp() public virtual override {
        super.setUp();
        targetSender(address(0xA11CE));
    }
}

contract SenderTest is OtherSenderTest {
    function setUp() public override {
        super.setUp();
        targetSender(address(vault));
    }
}

contract BeneficiaryTest is OtherSenderTest {
    function setUp() public override {
        super.setUp();
        vm.coinbase(address(vault));
    }
}

contract PrankedTest is OtherSenderTest {
    function setUp() public override {
        super.setUp();
        new TouchedPranker();
    }
}

contract DestroyedTest is OtherSenderTest {
    function setUp() public override {
        super.setUp();
        new TouchedDestroyer();
    }
}

// No call of the run follows the one that touches the vault.
/// forge-config: default.symbolic.invariant_depth = 1
contract LastCallTest is DestroyedTest {}

// The handler's call runs as a transaction of its own, which only keeps the accounts it changed.
contract DestroyedInCallTest is OtherSenderTest {
    function setUp() public override {
        super.setUp();
        TouchedDestroyer destroyer = new TouchedDestroyer();
        excludeContract(address(destroyer));
        new TouchedDestroyerCaller(destroyer);
    }
}
"#,
    );

    for (contract, status) in [
        ("AnySenderTest", "incomplete"),
        ("ExcludedTest", "pass"),
        ("OtherSenderTest", "pass"),
        ("SenderTest", "incomplete"),
        ("BeneficiaryTest", "incomplete"),
        ("PrankedTest", "incomplete"),
        ("DestroyedTest", "incomplete"),
        ("LastCallTest", "pass"),
        ("DestroyedInCallTest", "pass"),
    ] {
        let pattern = format!("^{contract}$");
        let args = symbolic_contract_json(&pattern);
        let result = json_result(&mut cmd, args, true, "invariant_calls()");
        assert_eq!(result["symbolic"]["status"], status, "{contract}: {result}");
        if status == "incomplete" {
            assert_eq!(
                result["symbolic"]["incomplete"]["reason"],
                "symbolic invariant execution does not model targets discovered during the run",
                "{contract}: {result}"
            );
        }
    }
}

// Forge never calls an address named with `targetContract` whose functions it does not know. An
// invariant that only such a call breaks is not proven. A contract without a function to call does
// not matter, nor does an excluded one.
#[forgetest_init]
fn symbolic_invariant_with_dropped_target_contract(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 0);

    prj.add_test(
        "SymbolicInvariantDroppedTargets.t.sol",
        r#"
import "forge-std/Test.sol";

contract DroppedCounter {
    uint256 public num;

    function add(uint256 x) external {
        require(x <= 2);
        num += x;
    }
}

contract DroppedProxy {
    address immutable implementation;

    constructor(address target) {
        implementation = target;
    }

    fallback() external payable {
        (bool ok, bytes memory data) = implementation.delegatecall(msg.data);
        assembly {
            if iszero(ok) { revert(add(data, 32), mload(data)) }
            return(add(data, 32), mload(data))
        }
    }
}

contract KnownTarget {
    uint256 public calls;

    function poke() external {
        calls = 1;
    }
}

contract ViewOnlyTarget {
    function value() external pure returns (uint256) {
        return 1;
    }
}

abstract contract DroppedTargetsBase is Test {
    DroppedCounter counter;

    function target(address account) internal {
        counter = DroppedCounter(account);
        targetContract(account);
        targetContract(address(new KnownTarget()));
        targetSender(address(0xA11CE));
    }

    function checkCounter() internal view {
        assert(counter.num() != 3);
    }

    function testBreaks() public {
        counter.add(2);
        counter.add(1);
        assert(counter.num() == 3);
    }
}

contract EtchedTargetTest is DroppedTargetsBase {
    function setUp() public {
        address account = address(0xC0DE7);
        vm.etch(account, type(DroppedCounter).runtimeCode);
        target(account);
    }

    /// forge-config: default.symbolic.invariant_depth = 2
    function invariant_etched() public view {
        checkCounter();
    }
}

contract ProxyTargetTest is DroppedTargetsBase {
    function setUp() public {
        target(address(new DroppedProxy(address(new DroppedCounter()))));
    }

    /// forge-config: default.symbolic.invariant_depth = 2
    function invariant_proxy() public view {
        checkCounter();
    }
}

contract InterfaceTargetTest is DroppedTargetsBase {
    function setUp() public {
        address proxy = address(new DroppedProxy(address(new DroppedCounter())));
        target(proxy);
        string[] memory names = new string[](1);
        names[0] = "DroppedCounter";
        targetInterface(FuzzInterface(proxy, names));
    }

    /// forge-config: default.symbolic.invariant_depth = 2
    function invariant_interface() public view {
        checkCounter();
    }
}

contract UncallableTargetTest is DroppedTargetsBase {
    function setUp() public {
        address proxy = address(new DroppedProxy(address(new DroppedCounter())));
        target(proxy);
        excludeContract(proxy);
        targetContract(address(new ViewOnlyTarget()));
        targetContract(address(0xBEEF));
    }

    /// forge-config: default.symbolic.invariant_depth = 2
    function invariant_uncallable() public view {
        checkCounter();
    }
}
"#,
    );

    cmd.args(["test", "--match-test", "testBreaks"]).assert_success();

    for name in ["invariant_etched", "invariant_proxy"] {
        let result = invariant_result(&mut cmd, name, true);
        assert_eq!(result["symbolic"]["status"], "incomplete", "{result}");
        assert_eq!(
            result["symbolic"]["incomplete"]["reason"],
            "Forge calls no state-changing function of a `targetContract` address; name them with \
             `targetInterface`",
            "{result}"
        );
    }

    let result = invariant_result(&mut cmd, "invariant_interface", false);
    assert_eq!(result["symbolic"]["status"], "fail_counterexample", "{result}");

    let result = invariant_result(&mut cmd, "invariant_uncallable", true);
    assert_eq!(result["symbolic"]["status"], "pass", "{result}");
}

// Without `targetSender`, Forge draws a random sender for each handler call. Sequences from the
// default sender prove an invariant only if no call can tell that sender from another one.
#[forgetest_init]
fn symbolic_invariant_without_target_senders(prj: _, cmd: _) {
    prj.update_config(|config| {
        // Predicates and `afterInvariant` still run from Forge's own default sender.
        config.sender = address!("0x000000000000000000000000000000000000ABCD");
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 2;
    });

    prj.add_test(
        "SymbolicInvariantSenders.t.sol",
        r#"
import "forge-std/Test.sol";

Vm constant VM = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

contract Probe {
    address public origin = tx.origin;

    function sender() external view returns (address) {
        return msg.sender;
    }

    function nothing() external pure {}

    function leavePrank() external {
        VM.startPrank(address(0xA11CE));
    }
}

contract Target {
    uint256 public value;
    Probe probe = new Probe();

    function step(uint8 amount) external virtual {
        if (value + amount < 5) value += amount;
    }
}

contract NestedSenderTarget is Target {
    function step(uint8) external override {
        if (probe.sender() != address(this)) value = 5;
    }
}

contract ProxyTarget is Target {
    function step(uint8) external override {
        (bool ok,) = address(probe).delegatecall(abi.encodeCall(Probe.nothing, ()));
        require(ok);
    }
}

contract OwnedTarget is Target {
    function step(uint8) external override {
        if (msg.sender == address(0xB0B)) value = 5;
    }
}

contract OriginTarget is Target {
    function step(uint8) external override {
        if (new Probe().origin() == address(0xB0B)) value = 5;
    }
}

contract CallersTarget is Target {
    function step(uint8) external override {
        (, address sender,) = VM.readCallers();
        if (sender == address(0xB0B)) value = 5;
    }
}

contract LeftPrankTarget is Target {
    function step(uint8) external override {
        probe.leavePrank();
    }
}

contract PrankedProxyTarget is Target {
    function step(uint8) external override {
        bytes memory data = abi.encodeCall(Probe.nothing, ());
        VM.startPrank(address(0xA11CE));
        (bool ok,) = address(probe).delegatecall(data);
        VM.stopPrank();
        require(ok);
    }
}

contract LeftOriginTarget is Target {
    function step(uint8) external override {
        VM.startPrank(address(0xA11CE));
    }
}

abstract contract SenderInvariant is Test {
    Target target;

    constructor(Target _target) {
        target = _target;
    }

    function setUp() public virtual {
        targetContract(address(target));
        vm.store(address(0x7777), 0, bytes32(uint256(5)));
    }

    function invariant_holds() public virtual {
        assertLt(target.value(), 5);
    }
}

contract Plain is SenderInvariant(new Target()) {}

contract NestedSender is SenderInvariant(new NestedSenderTarget()) {}

contract Proxy is SenderInvariant(new ProxyTarget()) {}

contract PredicateSender is SenderInvariant(new Target()) {
    function invariant_holds() public view override {
        assertEq(msg.sender, DEFAULT_SENDER);
    }

    function afterInvariant() public view {
        assertEq(msg.sender, DEFAULT_SENDER);
    }
}

contract TargetStorage is SenderInvariant(new Target()) {
    function invariant_holds() public view override {
        assertLt(uint256(vm.load(address(target), 0)), 5);
    }
}

contract Owned is SenderInvariant(new OwnedTarget()) {}

contract Origin is SenderInvariant(new OriginTarget()) {}

contract Callers is SenderInvariant(new CallersTarget()) {}

contract LeftPrank is SenderInvariant(new LeftPrankTarget()) {}

contract LeftOrigin is SenderInvariant(new LeftOriginTarget()) {
    function invariant_holds() public view override {
        // After this call, Forge restores the origin of the handler call that left the prank.
        target.value();
        assertTrue(tx.origin != address(0xB0B));
    }
}

contract PrankedProxy is SenderInvariant(new PrankedProxyTarget()) {}

contract ActivePrank is SenderInvariant(new ProxyTarget()) {
    function setUp() public override {
        super.setUp();
        vm.startPrank(address(0xA11CE));
    }
}

contract EmptyStorage is SenderInvariant(new Target()) {
    function invariant_holds() public view override {
        assertEq(uint256(vm.load(address(0x7777), 0)), 5);
    }
}

contract EtchedStorage is SenderInvariant(new Target()) {
    function invariant_holds() public override {
        vm.etch(address(0x7777), address(target).code);
        assertEq(Target(address(0x7777)).value(), 5);
    }
}

contract MockedStorage is SenderInvariant(new Target()) {
    function invariant_holds() public override {
        vm.mockCall(address(0x7777), new bytes(0), new bytes(0));
        assertEq(uint256(vm.load(address(0x7777), 0)), 5);
    }
}

contract MockedFunction is SenderInvariant(new Target()) {
    function setUp() public override {
        super.setUp();
        vm.mockFunction(address(0x7777), address(target), abi.encodeWithSignature("value()"));
    }

    function invariant_holds() public view override {
        assertEq(Target(address(0x7777)).value(), 5);
    }
}
"#,
    );

    cmd.args(symbolic_test_json("invariant_holds"));
    let json: Value = serde_json::from_slice(&cmd.assert_success().get_output().stdout)
        .expect("forge test --json output");
    let symbolic = |contract: &str| {
        &json[format!("test/SymbolicInvariantSenders.t.sol:{contract}")]["test_results"]["invariant_holds()"]
            ["symbolic"]
    };
    for contract in
        ["Plain", "NestedSender", "Proxy", "PredicateSender", "LeftPrank", "TargetStorage"]
    {
        let symbolic = symbolic(contract);
        assert_eq!(symbolic["status"], "pass", "{contract}: {symbolic}");
    }
    for contract in [
        "Owned",
        "Origin",
        "Callers",
        "LeftOrigin",
        "PrankedProxy",
        "ActivePrank",
        "EmptyStorage",
        "EtchedStorage",
        "MockedStorage",
        "MockedFunction",
    ] {
        let symbolic = symbolic(contract);
        assert_eq!(symbolic["status"], "incomplete", "{contract}: {symbolic}");
        assert_eq!(
            symbolic["incomplete"]["reason"],
            "symbolic invariant execution requires explicit target senders",
            "{contract}: {symbolic}"
        );
    }
}

// The fuzz campaign decides the status of an invariant whose symbolic run is incomplete. If it
// passes, a warning says that the invariant is not proven.
#[forgetest_init]
fn symbolic_invariant_warns_when_not_proven(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 1;
    });

    prj.add_test(
        "SymbolicInvariantNotProven.t.sol",
        r#"
import "forge-std/Test.sol";

contract KeyHandler is Test {
    address public last;

    function set(uint256 key) external {
        last = vm.addr((key >> 8) | 1);
    }
}

contract SymbolicInvariantNotProven is Test {
    KeyHandler handler;

    function setUp() public {
        handler = new KeyHandler();
        targetContract(address(handler));
    }

    function invariant_a() public view {
        assertTrue(handler.last() != address(handler));
    }

    function invariant_b() public view {
        assertTrue(handler.last() != address(this));
    }

    function invariant_broken() public view {
        assertEq(handler.last(), address(0));
    }

    /// forge-config: default.symbolic.invariant_depth = 0
    function invariant_proven() public view {
        assertTrue(handler.last() != address(this));
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicInvariantNotProven")))
        .failure()
        .stdout_eq(str![[r#"
...
[PASS] invariant_a() ([METRICS])
...
[PASS] invariant_b() ([METRICS])
...
 invariant_broken() ([METRICS])
...
[PASS] invariant_proven() ([METRICS])
...
"#]])
        .stderr_eq(str![[r#"
...
Warning: invariant_a() is not proven: unsupported symbolic execution feature: symbolic vm.addr
Warning: invariant_b() is not proven: unsupported symbolic execution feature: symbolic vm.addr
Warning: Counterexample artifact: [..]/invariant_broken[..]
Warning: Counterexample artifact: [..]/original__invariant_broken[..]

"#]]);
}

// The paths that the first call completed say nothing about the loop that the bound cuts in the
// second call.
#[forgetest_init]
fn symbolic_invariant_loop_bound_reports_later_call(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 2;
        config.symbolic.loop_bound = Some(2);
    });

    prj.add_test(
        "SymbolicInvariantLoopBound.t.sol",
        r#"
import "forge-std/Test.sol";

contract SearchHandler {
    uint256 calls;
    bool public hit;

    function search(uint256 x) external {
        uint256 length = ++calls == 1 ? 2 : 3;
        for (uint256 i; i < length; ++i) {
            if (x == i) return;
        }
        if (calls == 2) hit = true;
    }
}

contract SymbolicInvariantLoopBound is Test {
    SearchHandler handler;

    function setUp() public {
        handler = new SearchHandler();
        targetContract(address(handler));
        targetSender(address(this));
    }

    function invariant_noHit() public view {
        assertFalse(handler.hit());
    }
}
"#,
    );

    let result = invariant_result(&mut cmd, "invariant_noHit", true);
    assert_eq!(result["symbolic"]["status"], "incomplete", "{result}");
    assert_eq!(
        result["symbolic"]["incomplete"]["reason"], "symbolic loop bound exceeded (2)",
        "{result}"
    );
}

// A check does not change the state that the run goes on from, so the paths of the check that
// `symbolic.loop` drops do not hide this state from later handler calls and `afterInvariant`. The
// run is incomplete if the later calls depend on what the paths of the check recorded.
#[forgetest_init]
fn symbolic_invariant_continues_after_cut_check_loop(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 2;
        config.symbolic.loop_bound = Some(3);
    });

    prj.add_test(
        "SymbolicInvariantCutCheckLoop.t.sol",
        r#"
import "forge-std/Test.sol";

contract CountHandler {
    uint256 public count;
    bool public tripped;

    function set(uint256 count_) external {
        count = count_;
    }

    function trip() external {
        if (count == 10) tripped = true;
    }
}

abstract contract CutCheckLoop is Test {
    CountHandler handler;

    function setUp() public {
        handler = new CountHandler();
        targetContract(address(handler));
        targetSender(address(this));
    }

    function visitAll() internal view returns (uint256 sum) {
        for (uint256 i; i < handler.count(); ++i) sum += i;
    }
}

contract SymbolicInvariantLaterCall is CutCheckLoop {
    function invariant_laterCall() public view {
        visitAll();
        assertFalse(handler.tripped());
    }
}

contract SymbolicInvariantAfterInvariant is CutCheckLoop {
    function invariant_afterInvariant() public view {
        visitAll();
    }

    function afterInvariant() public view {
        assertTrue(handler.count() != 10);
    }
}

// The replay needs what the first check records, so it does not share the handler states of the
// second one.
contract SymbolicInvariantRecordedCheck is CutCheckLoop {
    function invariant_recordedCheck() public {
        vm.randomUint();
        visitAll();
        assertFalse(handler.tripped());
    }

    function invariant_recordedCheckSibling() public pure {}
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_test("invariant_laterCall"))).failure().stdout_eq(
        str![[r#"
...
[FAIL: assertion failed]
	[Sequence] (original: 2, shrunk: 2)
		[SENDER] [SENDER] calldata=set(uint256) [ARGS]
		[SENDER] [SENDER] calldata=trip() [ARGS]
 invariant_laterCall() ([METRICS])
...
"#]],
    );
    assert_symbolic_witness(cmd.forge_fuse().args(symbolic_test("invariant_afterInvariant")))
        .failure()
        .stdout_eq(str![[r#"
...
[FAIL: assertion failed]
	[Sequence] (original: 2, shrunk: 1)
		[SENDER] [SENDER] calldata=set(uint256) [ARGS]
 invariant_afterInvariant() ([METRICS])
...
"#]]);
    assert_symbolic_witness(cmd.forge_fuse().args(symbolic_test("invariant_recordedCheck")))
        .failure()
        .stdout_eq(str![[r#"
...
[FAIL: assertion failed]
	[Sequence] (original: 2, shrunk: 2)
		[SENDER] [SENDER] calldata=set(uint256) [ARGS]
		[SENDER] [SENDER] calldata=trip() [ARGS]
 invariant_recordedCheck() ([METRICS])
[PASS] invariant_recordedCheckSibling() ([METRICS])
...
"#]]);
}

// Replay reads an unwritten balance as zero, so a violation that needs another value of it does not
// end the search for one that replays.
#[forgetest_init]
fn symbolic_invariant_searches_past_unwritten_storage(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 2;
    });

    prj.add_test(
        "SymbolicInvariantUnwritten.t.sol",
        r#"
import "forge-std/Test.sol";

contract Bank {
    mapping(address => uint256) public balances;
    uint256 public total;
    address public last;

    function deposit(address user, uint8 amount) external {
        balances[user] += amount;
        total += amount;
        last = user;
    }

    // Does not lower the balance.
    function withdraw(address user, uint8 amount) external {
        require(amount <= balances[user]);
        total -= amount;
        last = user;
    }
}

contract Minter {
    mapping(address => uint256) public balances;
    uint256 public calls;

    function mint(address user, uint8 amount) external {
        balances[user] += amount;
        calls++;
    }
}

contract SymbolicInvariantUnwrittenBalance is Test {
    Bank bank;

    function setUp() public {
        bank = new Bank();
        targetContract(address(bank));
        targetSender(address(this));
    }

    function invariant_balanceWithinTotal() public view {
        assertLe(bank.balances(bank.last()), bank.total());
    }
}

/// forge-config: default.invariant.fail_on_revert = true
contract SymbolicInvariantUnwrittenOverflow is Test {
    Minter minter;

    function setUp() public {
        minter = new Minter();
        targetContract(address(minter));
        targetSender(address(this));
    }

    function invariant_atMostTwoCalls() public view {
        assertLe(minter.calls(), 2);
    }

    function invariant_fewerThanTwoCalls() public view {
        assertLt(minter.calls(), 2);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicInvariantUnwrittenBalance")))
        .failure()
        .stdout_eq(str![[r#"
...
[FAIL: assertion failed: 1 > 0]
	[Sequence] (original: 2, shrunk: 2)
		[SENDER] [SENDER] calldata=deposit(address,uint8) [ARGS]
		[SENDER] [SENDER] calldata=withdraw(address,uint8) [ARGS]
 invariant_balanceWithinTotal() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
    assert_symbolic_witness(
        cmd.forge_fuse().args(symbolic_contract("SymbolicInvariantUnwrittenOverflow")),
    )
    .failure()
    .stdout_eq(str![[r#"
...
[PASS] invariant_atMostTwoCalls() ([METRICS])
[FAIL: assertion failed: 2 >= 2]
	[Sequence] (original: 2, shrunk: 2)
		[SENDER] [SENDER] calldata=mint(address,uint8) [ARGS]
		[SENDER] [SENDER] calldata=mint(address,uint8) [ARGS]
 invariant_fewerThanTwoCalls() ([METRICS])
Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]])
    .stderr_eq(str![[r#"
Warning: invariant_atMostTwoCalls() is not proven: symbolic invariant counterexample did not replay: it needs a nonzero value in storage that was never written, which `symbolic.storage_layout = "zero_init"` reads as zero
Warning: Counterexample artifact: [..]
Warning: Counterexample artifact: [..]

"#]]);
}

// The slot is cut from the hash of a symbolic key, and the solver cannot name a key with the hash
// that its model needs. Such a failing path does not end the search for a failing sequence.
#[forgetest_init]
fn symbolic_invariant_searches_past_unvalidated_hashes(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 1;
        config.symbolic.storage_layout = SymbolicStorageLayout::ZeroInit;
    });

    prj.add_test(
        "SymbolicInvariantRows.t.sol",
        r#"
import "forge-std/Test.sol";

contract Rows {
    mapping(uint256 => uint256) rows;
    bool public flipped;

    function set(uint256 key, uint256 value) public {
        assembly {
            mstore(0, key)
            mstore(32, rows.slot)
            sstore(and(keccak256(0, 64), 0xffffffffffffffff), value)
        }
    }

    function setChecked(uint256 key, uint256 value) external {
        bool before = flipped;
        set(key, value);
        assert(flipped == before);
    }

    function flip() external {
        flipped = true;
    }
}

abstract contract SymbolicRowsTest is Test {
    Rows rows = new Rows();

    function target(bytes4 first) internal {
        bytes4[] memory selectors = new bytes4[](2);
        selectors[0] = first;
        selectors[1] = Rows.flip.selector;
        targetContract(address(rows));
        targetSelector(FuzzSelector({addr: address(rows), selectors: selectors}));
        targetSender(address(this));
    }

    function invariant_notFlipped() public view {
        assertFalse(rows.flipped());
    }
}

contract SymbolicRows is SymbolicRowsTest {
    function setUp() public {
        target(Rows.set.selector);
    }
}

contract SymbolicRowsSuite is SymbolicRowsTest {
    function setUp() public {
        target(Rows.set.selector);
    }

    function invariant_holds() public pure {}
}

contract SymbolicRowsHandler is SymbolicRowsTest {
    function setUp() public {
        target(Rows.setChecked.selector);
    }
}
"#,
    );

    for contract in ["^SymbolicRows$", "SymbolicRowsHandler"] {
        assert_symbolic_witness(cmd.forge_fuse().args(symbolic_contract(contract)))
            .failure()
            .stdout_eq(str![[r#"
...
[FAIL: assertion failed]
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=flip() [ARGS]
 invariant_notFlipped() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
    }
    assert_symbolic_witness(cmd.forge_fuse().args(symbolic_contract("SymbolicRowsSuite")))
        .failure()
        .stdout_eq(str![[r#"
...
[PASS] invariant_holds() ([METRICS])
[FAIL: assertion failed]
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=flip() [ARGS]
 invariant_notFlipped() ([METRICS])
Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Verifies that compatible boolean symbolic invariants in a contract share one bounded handler
// exploration across depths (1x handler solver queries instead of Nx) while keeping per-predicate
// verdicts isolated (passing, incomplete `vm.assume`, and depth-2 counterexample replay).
#[cfg(unix)]
#[forgetest_init]
fn symbolic_invariant_suite_shares_handler_exploration(prj: _, cmd: _) {
    let query_log = prj.root().join("solver-queries.log");
    let solver = prj.root().join("counting-unsat.sh");
    std::fs::write(
        &solver,
        format!(
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then
    exit 0
fi
printf 'q\n' >> '{}'
cat >/dev/null
printf 'unsat\n'
"#,
            query_log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&solver, std::fs::Permissions::from_mode(0o755)).unwrap();

    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 2;
        config.symbolic.solver_command = Some(solver.display().to_string());
    });

    prj.add_test(
        "SymbolicSharedExploration.t.sol",
        r#"
import "forge-std/Test.sol";

contract SharedExplorationHandler {
    uint256 public value;
    uint256 public armed;
    uint256 public tripped;

    function step(uint128 a, uint128 b) external {
        unchecked {
            if (
                a > 1 && b > 1
                    && uint256(a) * uint256(b)
                        == 0xce85fc3d3461961ebf9118abc232750589114169e9c5cb601b0f50a4e601
            ) {
                value = 1;
            }
        }
    }

    function poke(uint8 x) external {
        if (armed == 1) {
            tripped = 1;
        } else if (x == 5) {
            armed = 1;
        }
    }
}

contract SymbolicSharedExploration is Test {
    SharedExplorationHandler handler;

    function setUp() public {
        handler = new SharedExplorationHandler();
        targetContract(address(handler));
        targetSender(address(0x1234));
    }

    function invariant_a() public view {
        assertEq(handler.value(), 0);
    }

    function invariant_b() public view {
        assertTrue(handler.value() < 2);
    }

    function invariant_assume() public view {
        vm.assume(handler.armed() == 0);
        assertEq(handler.value(), 0);
    }

    function invariant_broken() public view {
        assertEq(handler.tripped(), 0);
    }
}
"#,
    );

    cmd.arg("build").assert_success();

    // Baseline: single predicate run at depth 2.
    let single_out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--json",
            "--match-contract",
            "SymbolicSharedExploration",
            "--match-test",
            "invariant_a",
        ])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    assert_eq!(json_test_result(&single_out, "invariant_a()")["symbolic"]["status"], "pass");
    let single_queries = std::fs::read_to_string(&query_log).unwrap().lines().count();
    assert!(single_queries >= 1, "expected handler branch to query solver");
    std::fs::remove_file(&query_log).unwrap();

    // Merged suite: all four predicates share one depth-2 handler exploration so solver queries
    // stay at 1x while each predicate keeps its own pass / incomplete / counterexample verdict.
    let suite_out = cmd
        .forge_fuse()
        .args(["test", "--symbolic", "--json", "--match-contract", "SymbolicSharedExploration"])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    for sig in ["invariant_a()", "invariant_b()"] {
        let res = json_test_result(&suite_out, sig);
        assert_eq!(res["status"], "Success", "{sig}: {res}");
        assert_eq!(res["symbolic"]["status"], "pass", "{sig}: {res}");
    }
    let assumed = json_test_result(&suite_out, "invariant_assume()");
    assert_eq!(assumed["status"], "Success", "{assumed}");
    assert_eq!(assumed["symbolic"]["status"], "incomplete", "{assumed}");
    assert_eq!(
        assumed["symbolic"]["incomplete"]["reason"],
        "unsupported symbolic execution feature: vm.assume may reject an invariant predicate",
        "{assumed}"
    );

    let broken = json_test_result(&suite_out, "invariant_broken()");
    assert_eq!(broken["status"], "Failure", "{broken}");
    assert_eq!(broken["symbolic"]["status"], "fail_counterexample", "{broken}");
    assert_eq!(broken["symbolic"]["replay"]["status"], "confirmed", "{broken}");

    let suite_queries = std::fs::read_to_string(&query_log).unwrap().lines().count();
    assert_eq!(
        suite_queries, single_queries,
        "expected 4-predicate depth-2 suite to share handler exploration ({single_queries} queries), got {suite_queries}"
    );
}

// Verifies that batched predicates under a capped worker pool each keep their own
// `symbolic.timeout` allowance (not a single shared deadline across queued predicates), and that
// concrete fallback, persisted replay, and handler assertion replay match normal invariant runs.
#[cfg(unix)]
#[forgetest_init]
fn symbolic_invariant_suite_per_predicate_timeout_and_fallback(prj: _, cmd: _) {
    let query_log = prj.root().join("slow-queries.log");
    let slow_solver = prj.root().join("slow-unsat.sh");
    std::fs::write(
        &slow_solver,
        format!(
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then
    exit 0
fi
printf 'q\n' >> '{}'
cat >/dev/null
sleep 0.6
printf 'unsat\n'
"#,
            query_log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&slow_solver, std::fs::Permissions::from_mode(0o755)).unwrap();

    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 1;
        config.symbolic.timeout = Some(2);
        config.symbolic.solver_command = Some(slow_solver.display().to_string());
    });

    prj.add_test(
        "SymbolicSuiteTimeout.t.sol",
        r#"
import "forge-std/Test.sol";

contract TimeoutTarget {
    uint128 public a;
    uint128 public b;

    function set(uint128 _a, uint128 _b) external {
        if (_a > 1 && _b > 1) {
            a = _a;
            b = _b;
        }
    }
}

contract SymbolicSuiteTimeout is Test {
    TimeoutTarget target;

    function setUp() public {
        target = new TimeoutTarget();
        targetContract(address(target));
        targetSender(address(0x1234));
    }

    function invariant_p1() public view {
        unchecked {
            assert(uint256(target.a()) * uint256(target.b()) != 0xce85fc3d3461961ebf9118abc232750589114169e9c5cb601b0f50a4e601);
        }
    }

    function invariant_p2() public view {
        unchecked {
            assert(uint256(target.a()) * uint256(target.b()) != 0xce85fc3d3461961ebf9118abc232750589114169e9c5cb601b0f50a4e603);
        }
    }

    function invariant_p3() public view {
        unchecked {
            assert(uint256(target.a()) * uint256(target.b()) != 0xce85fc3d3461961ebf9118abc232750589114169e9c5cb601b0f50a4e607);
        }
    }

    function invariant_p4() public view {
        unchecked {
            assert(uint256(target.a()) * uint256(target.b()) != 0xce85fc3d3461961ebf9118abc232750589114169e9c5cb601b0f50a4e609);
        }
    }
}
"#,
    );

    // With 1 worker (`RAYON_NUM_THREADS=1`), all 4 predicates are batched sequentially (~2.4s >
    // timeout=2s total wall time). Each predicate gets its own 2s budget and passes instead of
    // timing out behind queued siblings.
    cmd.env("RAYON_NUM_THREADS", "1");
    let timeout_out = cmd
        .args(["test", "--symbolic", "--json", "--match-contract", "SymbolicSuiteTimeout"])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    for sig in ["invariant_p1()", "invariant_p2()", "invariant_p3()", "invariant_p4()"] {
        let res = json_test_result(&timeout_out, sig);
        assert_eq!(res["status"], "Success", "{sig}: {res}");
        assert_eq!(res["symbolic"]["status"], "pass", "{sig}: {res}");
    }
    let slow_queries = std::fs::read_to_string(&query_log).unwrap().lines().count();
    assert!(slow_queries >= 4, "expected at least 4 slow predicate queries, got {slow_queries}");
}

// The handler exploration of a suite can use up the solver queries or the time after it reached a
// state that breaks an invariant. The check of that state still has what was left when the
// exploration reached it, as in a run of this invariant alone.
#[cfg(unix)]
#[forgetest_init]
fn symbolic_invariant_suite_checks_states_before_handler_limit(prj: _, cmd: _) {
    let slow_solver = prj.root().join("slow-product.sh");
    std::fs::write(
        &slow_solver,
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then
    exit 0
fi
query=$(cat)
case "$query" in
    *bvmul*) sleep 3 ;;
esac
printf '%s\n' "$query" | z3 -in -smt2
"#,
    )
    .unwrap();
    std::fs::set_permissions(&slow_solver, std::fs::Permissions::from_mode(0o755)).unwrap();

    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 1;
        config.symbolic.max_solver_queries = 20;
    });

    prj.add_test(
        "SymbolicSuiteHandlerLimit.t.sol",
        r#"
import "forge-std/Test.sol";

abstract contract Setter {
    uint256 public value;
    uint256 public steps;

    function set(uint256 value_) external {
        value = value_;
    }
}

contract Walker is Setter {
    // Runs out of solver queries.
    function walk(uint256 path) external {
        for (uint256 i; i < 30; ++i) {
            if (uint8(path >> (8 * i)) == 7) steps++;
        }
    }
}

contract Multiplier is Setter {
    // Runs out of time.
    function walk(uint128 a, uint128 b) external {
        unchecked {
            if (a > 1 && b > 1 && uint256(a) * b == 0xce85fc3d3461961ebf9118abc232750589114169e9c5cb601b0f50a4e601) {
                steps++;
            }
        }
    }
}

abstract contract SymbolicSuiteHandlerLimit is Test {
    Setter handler;

    function target() internal virtual returns (Setter);

    function setUp() public {
        handler = target();
        targetContract(address(handler));
        targetSender(address(this));
    }

    function invariant_fewSteps() public view {
        assertLe(handler.steps(), 30);
    }

    function invariant_notFive() public view {
        assertTrue(handler.value() != 5);
    }
}

contract SymbolicSuiteQueryLimit is SymbolicSuiteHandlerLimit {
    function target() internal override returns (Setter) {
        return new Walker();
    }
}

contract SymbolicSuiteTimeLimit is SymbolicSuiteHandlerLimit {
    function target() internal override returns (Setter) {
        return new Multiplier();
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicSuiteQueryLimit")))
        .failure()
        .stdout_eq(str![[r#"
...
[PASS] invariant_fewSteps() ([METRICS])
[FAIL: assertion failed]
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=set(uint256) args=[5]
 invariant_notFive() ([METRICS])
Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]])
        .stderr_eq(str![[r#"
Warning: invariant_fewSteps() is not proven: symbolic solver query limit exceeded (20)
Warning: Counterexample artifact: [..]
Warning: Counterexample artifact: [..]

"#]]);

    prj.update_config(|config| {
        config.symbolic.timeout = Some(2);
        config.symbolic.solver_command = Some(slow_solver.display().to_string());
    });
    assert_symbolic(cmd.forge_fuse().args(symbolic_contract("SymbolicSuiteTimeLimit")))
        .failure()
        .stdout_eq(str![[r#"
...
[PASS] invariant_fewSteps() ([METRICS])
[FAIL: assertion failed]
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=set(uint256) args=[5]
 invariant_notFive() ([METRICS])
Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]])
        .stderr_eq(str![[r#"
Warning: invariant_fewSteps() is not proven: [..]
Warning: Counterexample artifact: [..]
Warning: Counterexample artifact: [..]

"#]]);
}

// Covers concrete fallback (`runs > 0` with `afterInvariant`), persisted failure replay on rerun,
// and handler assertion replay when predicates share symbolic handler exploration.
#[forgetest_init]
fn symbolic_invariant_suite_concrete_fallback_and_handler_replay(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 4;
        config.invariant.depth = 4;
        config.symbolic.invariant_depth = 1;
    });

    prj.add_test(
        "SymbolicSuiteFallback.t.sol",
        r#"
import "forge-std/Test.sol";

contract SuiteFallbackHandler {
    uint256 public steps;
    uint256 public tripped;

    function bump(uint8 v) external {
        steps += 1;
        if (v == 7) {
            tripped = 1;
        }
    }
}

contract SymbolicSuiteFallback is Test {
    SuiteFallbackHandler handler;

    function setUp() public {
        handler = new SuiteFallbackHandler();
        targetContract(address(handler));
        targetSender(address(0x1234));
    }

    function afterInvariant() public view {
        assertTrue(handler.steps() < 1000);
    }

    function invariant_alwaysSafe() public view {
        assertTrue(handler.steps() < 1000);
    }

    function invariant_symBroken() public view {
        assertEq(handler.tripped(), 0);
    }

    function invariant_concreteBroken() public view {
        assertTrue(handler.steps() <= 1);
    }
}

contract SuiteHandlerAssertTarget {
    uint256 public seen;

    function trip(uint8 v) external {
        seen = v;
        if (v == 9) {
            assert(false);
        }
    }
}

contract SymbolicSuiteHandlerAssert is Test {
    function setUp() public {
        targetContract(address(new SuiteHandlerAssertTarget()));
        targetSender(address(0x1234));
    }

    /// forge-config: default.invariant.runs = 0
    function invariant_p1() public pure {
        assertTrue(true);
    }

    /// forge-config: default.invariant.runs = 0
    function invariant_p2() public pure {
        assertTrue(true);
    }
}
"#,
    );

    let first_out = cmd
        .args(["test", "--symbolic", "--json", "--match-contract", "SymbolicSuiteFallback"])
        .assert_failure()
        .get_output()
        .stdout
        .clone();

    let safe = json_test_result(&first_out, "invariant_alwaysSafe()");
    assert_eq!(safe["status"], "Success", "{safe}");
    assert_eq!(safe["symbolic"]["status"], "pass", "{safe}");

    let sym_broken = json_test_result(&first_out, "invariant_symBroken()");
    assert_eq!(sym_broken["status"], "Failure", "{sym_broken}");
    assert_eq!(sym_broken["symbolic"]["status"], "fail_counterexample", "{sym_broken}");
    assert_eq!(sym_broken["symbolic"]["replay"]["status"], "confirmed", "{sym_broken}");

    let concrete_broken = json_test_result(&first_out, "invariant_concreteBroken()");
    assert_eq!(concrete_broken["status"], "Failure", "{concrete_broken}");
    assert_eq!(concrete_broken["symbolic"]["status"], "pass", "{concrete_broken}");

    // Second run: persisted failures replay cleanly without affecting the passing sibling.
    let replay_out = cmd
        .forge_fuse()
        .args(["test", "--symbolic", "--json", "--match-contract", "SymbolicSuiteFallback"])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    assert_eq!(json_test_result(&replay_out, "invariant_alwaysSafe()")["status"], "Success");
    assert_eq!(json_test_result(&replay_out, "invariant_symBroken()")["status"], "Failure");
    assert_eq!(json_test_result(&replay_out, "invariant_concreteBroken()")["status"], "Failure");

    // Handler assertion counterexample: both predicates confirm and retain execution traces.
    let handler_out = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--json",
            "-vvv",
            "--match-contract",
            "SymbolicSuiteHandlerAssert",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    for sig in ["invariant_p1()", "invariant_p2()"] {
        let res = json_test_result(&handler_out, sig);
        assert_eq!(res["status"], "Failure", "{sig}: {res}");
        assert_eq!(res["symbolic"]["status"], "fail_counterexample", "{sig}: {res}");
        assert_eq!(res["symbolic"]["call_trace"]["available"], true, "{sig}: {res}");
        assert!(
            res["traces"].as_array().is_some_and(|traces| !traces.is_empty()),
            "{sig}: expected non-empty traces on handler counterexample: {res}"
        );
    }
}

// Verifies that predicates mutating check-carried metadata (symbolic address aliasing or arbitrary
// storage reads) at non-terminal depths fall back standalone instead of folding branch-specific
// metadata across paths (no false `Safe`), and that `max_paths` or `width` bounds each predicate.
#[forgetest_init]
fn symbolic_invariant_suite_metadata_fallback_and_path_limit(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.invariant.check_interval = 1;
        config.symbolic.invariant_depth = 2;
    });

    prj.add_test(
        "SymbolicSuiteMetadataFallback.t.sol",
        r#"
import "forge-std/Test.sol";

contract AliasTarget {
    Vm constant VM = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    address public a;
    address public b;
    bool public funded;

    function setPair(address _a, address _b) external {
        if (a == address(0) && _a != address(0) && _b != address(0)) {
            a = _a;
            b = _b;
            // Touch `a` so depth-1 predicate checks touching `b` split on `b == a` vs `b != a`.
            uint256 bal = _a.balance;
            bal;
        }
    }

    function fundB() external {
        if (a != address(0) && b != address(0) && !funded) {
            funded = true;
            VM.deal(b, b.balance + 1);
        }
    }
}

contract SymbolicSuiteAliasFallback is Test {
    AliasTarget target;

    function setUp() public {
        target = new AliasTarget();
        vm.deal(address(target), 10);
        targetContract(address(target));
        targetSender(address(0x1234));
    }

    /// forge-config: default.symbolic.max_solver_queries = 18
    function invariant_aliasBug() public view {
        address a = target.a();
        address b = target.b();
        if (b != address(0)) {
            uint256 bal = b.balance;
            if (a != b) {
                assertEq(bal, 0);
            }
        }
    }

    /// forge-config: default.symbolic.max_solver_queries = 18
    function invariant_aliasSafe() public view {
        address a = target.a();
        address b = target.b();
        if (b != address(0)) {
            uint256 bal = b.balance;
            assertTrue(a != address(0) || bal == 0);
        }
    }

    /// forge-config: default.symbolic.max_solver_queries = 18
    function invariant_siblingSafe() public view {
        assertTrue(address(target) != address(0));
    }
}

contract PathLimitTarget {
    uint256 public step;

    function inc(uint8 x) external {
        if (x == 1) {
            step += 1;
        } else {
            step += 2;
        }
    }
}

contract SymbolicSuitePathLimit is Test {
    PathLimitTarget target;

    function setUp() public {
        target = new PathLimitTarget();
        targetContract(address(target));
        targetSender(address(0x1234));
    }

    /// forge-config: default.symbolic.max_paths = 3
    function invariant_limitA() public view {
        assertTrue(target.step() < 100);
    }

    /// forge-config: default.symbolic.max_paths = 3
    function invariant_limitB() public view {
        assertTrue(target.step() < 200);
    }
}

contract SymbolicSuiteWidth is Test {
    PathLimitTarget target;

    function setUp() public {
        target = new PathLimitTarget();
        targetContract(address(target));
        targetSender(address(0x1234));
    }

    /// forge-config: default.symbolic.max_paths = 3
    /// forge-config: default.symbolic.width = 100
    function invariant_widthA() public view {
        assertTrue(target.step() < 100);
    }

    /// forge-config: default.symbolic.max_paths = 3
    /// forge-config: default.symbolic.width = 100
    function invariant_widthB() public view {
        assertTrue(target.step() < 200);
    }
}
"#,
    );

    let alias_out = cmd
        .forge_fuse()
        .args(["test", "--symbolic", "--json", "--match-contract", "SymbolicSuiteAliasFallback"])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let alias_bug = json_test_result(&alias_out, "invariant_aliasBug()");
    assert_eq!(alias_bug["status"], "Failure", "{alias_bug}");
    assert_eq!(alias_bug["symbolic"]["status"], "fail_counterexample", "{alias_bug}");
    assert_eq!(alias_bug["symbolic"]["replay"]["status"], "confirmed", "{alias_bug}");
    let alias_safe = json_test_result(&alias_out, "invariant_aliasSafe()");
    assert_eq!(alias_safe["status"], "Success", "{alias_safe}");
    assert_eq!(alias_safe["symbolic"]["status"], "pass", "{alias_safe}");
    let sibling = json_test_result(&alias_out, "invariant_siblingSafe()");
    assert_eq!(sibling["status"], "Success", "{sibling}");
    assert_eq!(sibling["symbolic"]["status"], "pass", "{sibling}");

    let limit_out = cmd
        .forge_fuse()
        .args(["test", "--symbolic", "--json", "--match-contract", "SymbolicSuitePathLimit"])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    for sig in ["invariant_limitA()", "invariant_limitB()"] {
        let res = json_test_result(&limit_out, sig);
        assert_eq!(res["status"], "Success", "{sig}: {res}");
        assert_eq!(res["symbolic"]["status"], "incomplete", "{sig}: {res}");
        assert!(
            res["symbolic"]["incomplete"]["reason"]
                .as_str()
                .is_some_and(|r| r.contains("symbolic path limit exceeded (3)")),
            "{sig}: {res}"
        );
        let paths = res["symbolic"]["solver"]["stats"]["paths"].as_u64().unwrap();
        assert!(paths <= 3, "{sig}: expected stats.paths <= 3, got {paths} ({res})");
    }

    // `symbolic.width` replaces `max_paths`, as in a run of one invariant.
    let width_out = cmd
        .forge_fuse()
        .args(["test", "--symbolic", "--json", "--match-contract", "SymbolicSuiteWidth"])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    for sig in ["invariant_widthA()", "invariant_widthB()"] {
        let res = json_test_result(&width_out, sig);
        assert_eq!(res["symbolic"]["status"], "pass", "{sig}: {res}");
    }
}

// Verifies that (1) a predicate that already found a counterexample during the `Skip` pass is not
// re-run or overwritten by `Yield`/`Drain` retries for siblings deferred on hard arithmetic, and
// (2) parallel predicate workers assign deterministic symbol IDs so emitted SMT text (`bvmul`
// operand order) does not vary with thread scheduling.
#[cfg(unix)]
#[forgetest_init]
fn symbolic_invariant_suite_retry_preserves_counterexample_and_smt_order(prj: _, cmd: _) {
    // Part 1: Yield/Drain retry must preserve an already-found counterexample and terminal
    // predicate errors (`vm.assume`) instead of re-running them into a deferred nested
    // hard-arithmetic timeout.
    let slow_unknown = prj.root().join("slow-unknown.sh");
    std::fs::write(
        &slow_unknown,
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then
    exit 0
fi
cat >/dev/null
sleep 1.2
printf 'unknown\n'
"#,
    )
    .unwrap();
    std::fs::set_permissions(&slow_unknown, std::fs::Permissions::from_mode(0o755)).unwrap();

    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 1;
        config.symbolic.timeout = Some(1);
        config.symbolic.solver_command = Some(slow_unknown.display().to_string());
    });
    prj.add_test(
        "SymbolicSuiteRetryKeepCe.t.sol",
        r#"
import "forge-std/Test.sol";

contract RetryKeepCeSubTarget {
    uint256 public hard;

    function checkHard(uint128 a, uint128 b) external {
        unchecked {
            if (
                a > 1 && b > 1
                    && uint256(a) * uint256(b)
                        == 0xce85fc3d3461961ebf9118abc232750589114169e9c5cb601b0f50a4e601
            ) {
                hard = 1;
            }
        }
    }
}

contract RetryKeepCeHandler {
    RetryKeepCeSubTarget public sub;
    uint256 public easy;

    constructor(RetryKeepCeSubTarget sub_) {
        sub = sub_;
    }

    function poke(uint128 a, uint128 b, uint8 mode) external {
        if (mode == 0) {
            sub.checkHard(a, b);
        } else if (mode == 7) {
            easy = 1;
        }
    }
}

contract SymbolicSuiteRetryKeepCe is Test {
    RetryKeepCeSubTarget sub;
    RetryKeepCeHandler handler;

    function setUp() public {
        sub = new RetryKeepCeSubTarget();
        handler = new RetryKeepCeHandler(sub);
        targetContract(address(handler));
        targetSender(address(0x1234));
    }

    function invariant_easyBroken() public view {
        assertEq(handler.easy(), 0);
    }

    function invariant_assumeRejected() public view {
        vm.assume(handler.easy() == 0);
        assertEq(sub.hard(), 0);
    }

    function invariant_hardSafe() public view {
        assertEq(sub.hard(), 0);
    }
}
"#,
    );

    let retry_out = cmd
        .forge_fuse()
        .args(["test", "--symbolic", "--json", "--match-contract", "SymbolicSuiteRetryKeepCe"])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let easy = json_test_result(&retry_out, "invariant_easyBroken()");
    assert_eq!(easy["status"], "Failure", "{easy}");
    assert_eq!(easy["symbolic"]["status"], "fail_counterexample", "{easy}");
    assert_eq!(easy["symbolic"]["replay"]["status"], "confirmed", "{easy}");
    let assumed = json_test_result(&retry_out, "invariant_assumeRejected()");
    assert_eq!(assumed["status"], "Success", "{assumed}");
    assert_eq!(assumed["symbolic"]["status"], "incomplete", "{assumed}");
    assert_eq!(
        assumed["symbolic"]["incomplete"]["reason"],
        "unsupported symbolic execution feature: vm.assume may reject an invariant predicate",
        "{assumed}"
    );
    let hard = json_test_result(&retry_out, "invariant_hardSafe()");
    assert_eq!(hard["status"], "Success", "{hard}");
    assert_eq!(hard["symbolic"]["status"], "incomplete", "{hard}");

    // Part 2: 3-invariant `bvmul` suite must emit identical `(bvmul ...)` SMT text across runs
    // regardless of thread scheduling.
    let smt_log = prj.root().join("smt-bvmul.log");
    let solver = prj.root().join("log-bvmul-unsat.sh");
    std::fs::write(
        &solver,
        format!(
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then
    exit 0
fi
cat | grep -o '(bvmul [^)]*)' >> '{}' || true
printf 'unsat\n'
"#,
            smt_log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&solver, std::fs::Permissions::from_mode(0o755)).unwrap();

    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 1;
        config.symbolic.solver_command = Some(solver.display().to_string());
    });
    prj.add_test(
        "SymbolicSuiteDeterministicSmt.t.sol",
        r#"
import "forge-std/Test.sol";

contract BvMulTarget {
    uint128 public x;
    uint128 public y;

    function set(uint128 _x, uint128 _y) external {
        if (_x > 1 && _y > 1) {
            x = _x;
            y = _y;
        }
    }
}

contract SymbolicSuiteDeterministicSmt is Test {
    BvMulTarget target;

    function setUp() public {
        target = new BvMulTarget();
        targetContract(address(target));
        targetSender(address(0x1234));
    }

    function invariant_mul1() public view {
        unchecked {
            uint256 h1 = uint256(keccak256(abi.encode(target.x(), uint256(1))));
            uint256 h2 = uint256(keccak256(abi.encode(target.y(), uint256(1))));
            assert(h1 * h2 != 0xce85fc3d3461961ebf9118abc232750589114169e9c5cb601b0f50a4e601);
        }
    }

    function invariant_mul2() public view {
        unchecked {
            uint256 h1 = uint256(keccak256(abi.encode(target.x(), uint256(2))));
            uint256 h2 = uint256(keccak256(abi.encode(target.y(), uint256(2))));
            assert(h1 * h2 != 0xce85fc3d3461961ebf9118abc232750589114169e9c5cb601b0f50a4e603);
        }
    }

    function invariant_mul3() public view {
        unchecked {
            uint256 h1 = uint256(keccak256(abi.encode(target.x(), uint256(3))));
            uint256 h2 = uint256(keccak256(abi.encode(target.y(), uint256(3))));
            assert(h1 * h2 != 0xce85fc3d3461961ebf9118abc232750589114169e9c5cb601b0f50a4e607);
        }
    }
}
"#,
    );

    cmd.forge_fuse().arg("build").assert_success();
    let mut baseline: Option<Vec<String>> = None;
    for run in 0..6 {
        let _ = std::fs::remove_file(&smt_log);
        cmd.forge_fuse();
        if run == 0 {
            cmd.env("RAYON_NUM_THREADS", "1");
        } else {
            cmd.env("RAYON_NUM_THREADS", "4");
        }
        cmd.args([
            "test",
            "--symbolic",
            "--json",
            "--match-contract",
            "SymbolicSuiteDeterministicSmt",
        ])
        .assert_success();
        let mut lines = std::fs::read_to_string(&smt_log)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        lines.sort();
        assert!(!lines.is_empty(), "expected bvmul SMT queries to be logged");
        match &baseline {
            None => baseline = Some(lines),
            Some(expected) => assert_eq!(
                &lines, expected,
                "run {run}: bvmul SMT operand order varied across threads"
            ),
        }
    }
}

// The wallet that the handler deploys with a symbolic salt may be at a literal address. The search
// learns this only once an invariant fixes the salt or computes the hash of that address, after the
// handler used it, so it starts again, also where several invariants share it.
#[forgetest_init]
fn symbolic_invariant_deploys_to_literal_address(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 0);

    prj.add_test(
        "SymbolicLiteralWallet.t.sol",
        r#"
import "forge-std/Test.sol";

abstract contract WalletDeployer {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    // The address that the handler of each test gives a wallet with the salt 1.
    address constant WALLET = 0xa1995e8d24A06aCFB255f6de7ab23547831fdbBA;

    address public wallet;
    uint256 public salt;

    function create(uint256 salt_) internal {
        require(wallet == address(0));
        bytes memory code = hex"6001600c60003960016000f300";
        address created;
        assembly {
            created := create2(0, add(code, 0x20), mload(code), salt_)
        }
        wallet = created;
        salt = salt_;
        vm.deal(WALLET, 5);
    }
}

contract WalletHandler is WalletDeployer {
    function deploy(uint256 salt_) external {
        create(salt_);
    }
}

contract FundedWalletHandler is WalletDeployer {
    function deploy(uint256 salt_) external {
        create(salt_);
        require(wallet.balance == 5);
    }
}

abstract contract WalletTest is Test {
    WalletHandler handler;

    function setUp() public {
        handler = new WalletHandler();
        targetContract(address(handler));
    }
}

contract SharedWalletInvariants is WalletTest {
    /// forge-config: default.symbolic.invariant_depth = 1
    function invariant_walletIsEmpty() public view {
        if (handler.salt() == 1) assert(handler.wallet().balance == 0);
    }

    /// forge-config: default.symbolic.invariant_depth = 1
    function invariant_walletIsFunded() public view {
        if (handler.salt() == 1) assert(handler.wallet().balance == 5);
    }
}

// Only the first invariant computes the hash, and the handler completes no call without it.
contract PredictedWalletInvariants is Test {
    FundedWalletHandler handler;

    function setUp() public {
        handler = new FundedWalletHandler();
        targetContract(address(handler));
    }

    /// forge-config: default.symbolic.invariant_depth = 1
    function invariant_noWallet() public view {
        bytes32 codeHash = keccak256(hex"6001600c60003960016000f300");
        vm.computeCreate2Address(bytes32(uint256(1)), codeHash, address(handler));
        assert(handler.wallet() == address(0));
    }

    /// forge-config: default.symbolic.invariant_depth = 1
    function invariant_handlerHasCode() public view {
        assert(address(handler).code.length != 0);
    }
}

contract SingleWalletInvariant is WalletTest {
    /// forge-config: default.symbolic.invariant_depth = 1
    function invariant_walletIsEmpty() public view {
        if (handler.salt() == 1) assert(handler.wallet().balance == 0);
    }
}
"#,
    );

    for (contract, tests) in [
        (
            "SharedWalletInvariants",
            &[
                ("invariant_walletIsEmpty()", "fail_counterexample"),
                ("invariant_walletIsFunded()", "pass"),
            ][..],
        ),
        ("SingleWalletInvariant", &[("invariant_walletIsEmpty()", "fail_counterexample")]),
        (
            "PredictedWalletInvariants",
            &[
                ("invariant_handlerHasCode()", "pass"),
                ("invariant_noWallet()", "fail_counterexample"),
            ],
        ),
    ] {
        cmd.forge_fuse().args(symbolic_contract_json(contract));
        let output = cmd.assert_failure().get_output().stdout.clone();
        for &(signature, status) in tests {
            let result = json_test_result(&output, signature);
            assert_eq!(result["symbolic"]["status"], status, "{result}");
        }
    }
}

/// Runs `args`, asserts whether Forge succeeds, and returns the JSON result of `signature`.
#[track_caller]
fn json_result<I, A>(cmd: &mut TestCommand, args: I, success: bool, signature: &str) -> Value
where
    I: IntoIterator<Item = A>,
    A: AsRef<OsStr>,
{
    cmd.forge_fuse().args(args);
    let assert = if success { cmd.assert_success() } else { cmd.assert_failure() };
    json_test_result(&assert.get_output().stdout, signature)
}

/// Runs the symbolic JSON test `name` and returns its result.
#[track_caller]
fn invariant_result(cmd: &mut TestCommand, name: &str, success: bool) -> Value {
    json_result(cmd, symbolic_test_json(name), success, &format!("{name}()"))
}

// A handler stores the value of an unwritten slot at a symbolic key. Where the path fixes that key,
// a later read at the fixed key returns the same value, whether an invariant, `afterInvariant` or
// another handler call makes it. The calls behind such a check follow the paths that it leaves.
#[forgetest_init]
fn symbolic_invariants_relate_reads_of_one_unwritten_slot(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 2;
    });

    prj.add_test(
        "SymbolicInvariantReads.t.sol",
        r#"
import "forge-std/Test.sol";

contract Registry {
    mapping(uint256 => uint256) public values;
}

contract Reader {
    Registry public registry = new Registry();
    uint256 public key;
    uint256 public value;

    function read(uint256 key_) external {
        key = key_;
        value = registry.values(key_);
    }

    function sameValue() public view returns (bool) {
        return key != 5 || value == registry.values(5);
    }
}

contract CheckingReader is Reader {
    function check() external {
        assert(sameValue());
    }
}

contract ReadInInvariant is Test {
    Reader reader = new Reader();

    function setUp() public {
        targetContract(address(reader));
    }

    function invariant_sameValue() public view {
        assert(reader.sameValue());
    }
}

contract ReadInAfterInvariant is Test {
    Reader reader = new Reader();

    function setUp() public {
        targetContract(address(reader));
    }

    function invariant_hasRegistry() public view {
        assert(address(reader.registry()) != address(0));
    }

    function afterInvariant() public view {
        assert(reader.sameValue());
    }
}

contract ReadInHandler is Test {
    CheckingReader reader = new CheckingReader();

    function setUp() public {
        targetContract(address(reader));
    }

    function invariant_hasRegistry() public view {
        assert(address(reader.registry()) != address(0));
    }
}
"#,
    );

    for (contract, invariant) in [
        ("ReadInInvariant", "invariant_sameValue()"),
        ("ReadInAfterInvariant", "invariant_hasRegistry()"),
        ("ReadInHandler", "invariant_hasRegistry()"),
    ] {
        let result = json_result(&mut cmd, symbolic_contract_json(contract), true, invariant);
        assert_eq!(result["symbolic"]["status"], "pass", "{contract}: {result}");
    }
}

// Forge judges a predicate and `afterInvariant` only by how they end, so an assertion that they
// catch is no failure. With `assertions_revert = false`, it sets the fail slot, which stays set. An
// assertion that a handler catches always fails.
#[forgetest_init]
fn symbolic_invariant_catches_failed_assertion(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 0;
        config.symbolic.invariant_depth = 1;
    });

    prj.add_test(
        "SymbolicCaughtAssertion.t.sol",
        r#"
import "forge-std/Test.sol";

contract CaughtHandler is Test {
    uint256 public calls;

    function requireZero(uint256 value) external pure {
        assertTrue(value == 0);
    }

    function count() external {
        calls++;
    }

    function countAndCatch() external {
        calls++;
        try this.requireZero(calls) {} catch {}
    }
}

abstract contract CaughtAssertion is Test {
    CaughtHandler handler;

    function targetOnly(bytes4 selector) internal {
        handler = new CaughtHandler();
        bytes4[] memory selectors = new bytes4[](1);
        selectors[0] = selector;
        targetSelector(FuzzSelector(address(handler), selectors));
        targetSender(address(this));
    }
}

contract SymbolicCaughtInPredicate is CaughtAssertion {
    function setUp() public {
        targetOnly(CaughtHandler.count.selector);
    }

    function invariant_expected() public {
        uint256 calls = handler.calls();
        if (calls != 0) vm.expectRevert();
        handler.requireZero(calls);
    }

    function invariant_restored() public {
        uint256 id = vm.snapshotState();
        assertEq(handler.calls(), 0);
        vm.revertToState(id);
    }

    function invariant_tried() public view {
        try handler.requireZero(handler.calls()) {} catch {}
    }

    function invariant_uncaught() public view {
        handler.requireZero(handler.calls());
    }
}

contract SymbolicCaughtInAfterInvariant is CaughtAssertion {
    function setUp() public {
        targetOnly(CaughtHandler.count.selector);
    }

    function invariant_true() public pure {}

    function afterInvariant() public view {
        try handler.requireZero(handler.calls()) {} catch {}
    }
}

contract SymbolicCaughtInHandler is CaughtAssertion {
    function setUp() public {
        targetOnly(CaughtHandler.countAndCatch.selector);
    }

    function invariant_true() public pure {}
}
"#,
    );

    // No warning says that one of them is not proven.
    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicCaughtInPredicate")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 4 tests for test/SymbolicCaughtAssertion.t.sol:SymbolicCaughtInPredicate
[PASS] invariant_expected() ([METRICS])
[FAIL: assertion failed: 1 != 0]
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=count() [ARGS]
 invariant_restored() ([METRICS])
[PASS] invariant_tried() ([METRICS])
[FAIL: assertion failed]
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=count() [ARGS]
 invariant_uncaught() ([METRICS])
Suite result: FAILED. 2 passed; 2 failed; 0 skipped; [ELAPSED]
...
"#]])
        .stderr_eq(str![[r#"
Warning: Counterexample artifact: [..]
Warning: Counterexample artifact: [..]
Warning: Counterexample artifact: [..]
Warning: Counterexample artifact: [..]

"#]]);
    assert_symbolic_witness(
        cmd.forge_fuse().args(symbolic_contract("SymbolicCaughtInAfterInvariant")),
    )
    .success()
    .stdout_eq(str![[r#"
...
[PASS] invariant_true() ([METRICS])
...
"#]])
    .stderr_eq(str![[]]);
    assert_symbolic_witness(cmd.forge_fuse().args(symbolic_contract("SymbolicCaughtInHandler")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicCaughtAssertion.t.sol:SymbolicCaughtInHandler
Assertion Tests: 1 assertion bug(s) found
[FAIL: assertion failed] test/SymbolicCaughtAssertion.t.sol:CaughtHandler::countAndCatch
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=countAndCatch() [ARGS]
 invariant_true() ([METRICS])
...
"#]]);

    prj.update_config(|config| config.assertions_revert = false);
    assert_symbolic_witness(cmd.forge_fuse().args(symbolic_contract("SymbolicCaughtInPredicate")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 4 tests for test/SymbolicCaughtAssertion.t.sol:SymbolicCaughtInPredicate
[FAIL: next call did not revert as expected]
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=count() [ARGS]
 invariant_expected() ([METRICS])
[FAIL: assertion failed: 1 != 0]
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=count() [ARGS]
 invariant_restored() ([METRICS])
[FAIL: assertion failed]
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=count() [ARGS]
 invariant_tried() ([METRICS])
[FAIL: assertion failed]
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=count() [ARGS]
 invariant_uncaught() ([METRICS])
Suite result: FAILED. 0 passed; 4 failed; 0 skipped; [ELAPSED]
...
"#]]);
    assert_symbolic_witness(
        cmd.forge_fuse().args(symbolic_contract("SymbolicCaughtInAfterInvariant")),
    )
    .failure()
    .stdout_eq(str![[r#"
...
[FAIL: assertion failed]
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=count() [ARGS]
 invariant_true() ([METRICS])
...
"#]]);
}

// The invariant campaign, which decides the status, runs concretely and has no `svm.*` helpers.
#[forgetest_init]
fn symbolic_invariant_explains_failure_of_svm_helper(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 1;
        config.symbolic.invariant_depth = 1;
        config.symbolic.storage_layout = foundry_config::SymbolicStorageLayout::ZeroInit;
    });

    prj.add_test(
        "SymbolicSvmInvariant.t.sol",
        r#"
import "forge-std/Test.sol";

interface SVM {
    function createAddress(string calldata name) external returns (address);
}

contract HolderToken {
    mapping(address => uint256) public balanceOf;
    uint256 public totalSupply;

    function mint(address to, uint128 amount) external {
        totalSupply += amount;
        balanceOf[to] += amount;
    }
}

contract SymbolicSvmInvariant is Test {
    HolderToken token;

    function setUp() public {
        token = new HolderToken();
        targetContract(address(token));
        targetSender(address(this));
    }

    function invariant_holder() public {
        address holder = SVM(0xF3993A62377BCd56AE39D773740A5390411E8BC9).createAddress("holder");
        assertLe(token.balanceOf(holder), token.totalSupply());
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicSvmInvariant")))
        .failure()
        .stdout_eq(str![[r#"
...
[FAIL: svm.* symbolic helpers do not work in the invariant campaign, which runs concretely; use vm.random* instead] invariant_holder() ([METRICS])
...
"#]]);
}

// A JUnit report has no other place for the warnings that the text output prints on stderr.
#[forgetest_init]
fn symbolic_junit_reports_unproven_tests(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 1;
        config.symbolic.invariant_depth = 1;
    });

    prj.add_test(
        "SymbolicJunit.t.sol",
        r#"
import "forge-std/Test.sol";

contract JunitTarget {
    uint256 public value;

    function set(uint256 newValue) external {
        if (newValue % 2 == 0) value = 1;
    }
}

contract SymbolicJunit is Test {
    JunitTarget target;

    function setUp() public {
        target = new JunitTarget();
        targetContract(address(target));
    }

    function checkDefaultLength(bytes calldata data) public pure {
        assertLe(data.length, 1024);
    }

    /// forge-config: default.symbolic.max_paths = 1
    function invariant_limited() public view {
        assertLe(target.value(), 1);
    }

    function invariant_proven() public view {
        assertLe(target.value(), 1);
    }
}
"#,
    );

    cmd.args(["test", "--symbolic", "--junit", "--match-contract", "^SymbolicJunit$"]);
    assert_symbolic(&mut cmd).success().stdout_eq(str![[r#"
<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="Test run" tests="3" skipped="0" failures="0" errors="0" timestamp="[..]" time="[..]">
    <testsuite name="test/SymbolicJunit.t.sol:SymbolicJunit" tests="3" skipped="0" errors="0" failures="0" time="[..]">
        <testcase name="checkDefaultLength(bytes)" time="[..]">
            <system-out>[PASS] checkDefaultLength(bytes) ([METRICS])</system-out>
        </testcase>
        <testcase name="invariant_limited()" time="[..]">
            <system-out>[PASS] invariant_limited() ([METRICS])
Warning: invariant_limited() is not proven: symbolic path limit exceeded (1)</system-out>
        </testcase>
        <testcase name="invariant_proven()" time="[..]">
            <system-out>[PASS] invariant_proven() ([METRICS])</system-out>
        </testcase>
        <system-out>Suite result: ok. 3 passed; 0 failed; 0 skipped; [ELAPSED]
Warning: symbolic execution covered some `bytes`, `string` or array values only at length 2 in the following test(s); to cover other lengths, set `symbolic.dynamic_lengths` for one input or `symbolic.default_bytes_lengths` and `symbolic.default_array_lengths` for all, and pass a length to `svm.createBytes` and `svm.createString`:
  checkDefaultLength(bytes)</system-out>
    </testsuite>
</testsuites>


"#]]);
}
