use alloy_primitives::{U256, hex, keccak256};
use foundry_config::SymbolicIntegerEncoding;
use foundry_test_utils::{
    TestCommand, TestProject, forgetest, forgetest_init,
    snapbox::IntoData,
    str,
    util::{OutputExt, SOLC_VERSION, read_string},
};
use serde_json::Value;
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};

use super::symbolic_helpers::{
    assert_symbolic, assert_symbolic_witness, json_test_result, read_artifact_ref,
    symbolic_contract, symbolic_contract_json, symbolic_test, symbolic_test_json,
};

/// Runs a fresh `forge` command with `args`, asserts its exit status, and returns its stdout.
#[track_caller]
fn forge_stdout<I, A>(cmd: &mut TestCommand, args: I, success: bool) -> Vec<u8>
where
    I: IntoIterator<Item = A>,
    A: AsRef<OsStr>,
{
    let cmd = cmd.forge_fuse().args(args);
    let assert = if success { cmd.assert_success() } else { cmd.assert_failure() };
    assert.get_output().stdout.clone()
}

#[track_caller]
fn failing_contract_output(
    prj: &TestProject,
    cmd: &mut TestCommand,
    contract: &str,
    optimized: bool,
) -> Vec<u8> {
    prj.update_config(|config| config.optimizer = Some(optimized));
    forge_stdout(cmd, symbolic_contract_json(contract), false)
}

#[track_caller]
fn assert_pass(output: &[u8], signature: &str, optimized: bool) {
    let result = json_test_result(output, signature);
    assert_eq!(result["symbolic"]["status"], "pass", "{signature} optimized={optimized}: {result}");
}

#[track_caller]
fn assert_pass_without_smt(output: &[u8], signature: &str, optimized: bool) {
    let result = json_test_result(output, signature);
    assert_eq!(result["symbolic"]["status"], "pass", "{signature} optimized={optimized}: {result}");
    assert_eq!(
        result["symbolic"]["solver"]["stats"]["smt_queries"], 0,
        "{signature} optimized={optimized}: {result}"
    );
}

#[track_caller]
fn assert_confirmed_counterexample(output: &[u8], signature: &str, optimized: bool) {
    let result = json_test_result(output, signature);
    assert_eq!(
        result["symbolic"]["status"], "fail_counterexample",
        "{signature} optimized={optimized}: {result}"
    );
    assert_eq!(
        result["symbolic"]["replay"]["status"], "confirmed",
        "{signature} optimized={optimized}: {result}"
    );
}

/// Runs the generated regression test `name` and asserts that it fails its assertion.
#[track_caller]
fn assert_regression_fails(cmd: &mut TestCommand, name: &str) {
    let stdout = cmd
        .forge_fuse()
        .args(["test", "--match-test", name])
        .assert_failure()
        .get_output()
        .stdout_lossy();
    assert!(stdout.contains(&format!("{name}()")), "{stdout}");
    assert!(stdout.contains("assertion failed"), "{stdout}");
}

fn read_artifact(symbolic: &Value) -> Value {
    read_artifact_ref(&symbolic["artifact"])
}

fn frontier_artifact_path(root: &Path, contract: &str, test: &str) -> PathBuf {
    root.join("fuzz_frontiers").join(contract).join(test).join("branch-frontiers.json")
}

fn find_stateful_frontier_artifact(root: &Path) -> PathBuf {
    let mut pending = vec![root.to_path_buf()];
    let mut matches = Vec::new();
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", dir.display()))
        {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else if path.file_name().is_some_and(|name| name == "branch-frontiers.json") {
                matches.push(path);
            }
        }
    }
    assert_eq!(
        matches.len(),
        1,
        "expected one stateful frontier artifact under {}",
        root.display()
    );
    matches.pop().unwrap()
}

fn keep_only_matching_frontier(
    frontier_path: &Path,
    missing: &str,
    mut matches: impl FnMut(&Value) -> bool,
) -> Value {
    let mut artifact: Value = serde_json::from_slice(
        &std::fs::read(frontier_path)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", frontier_path.display())),
    )
    .unwrap();
    let target_frontier = artifact["frontiers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|frontier| matches(frontier))
        .cloned()
        .unwrap_or_else(|| panic!("missing {missing} frontier in {artifact}"));
    *artifact["frontiers"].as_array_mut().unwrap() = vec![target_frontier.clone()];
    std::fs::write(frontier_path, serde_json::to_vec_pretty(&artifact).unwrap())
        .unwrap_or_else(|err| panic!("failed to write {}: {err}", frontier_path.display()));
    target_frontier
}

fn matching_frontier(
    root: &Path,
    contract: &str,
    test: &str,
    missing: &str,
    mut matches: impl FnMut(&Value) -> bool,
) -> Value {
    let frontier_path = frontier_artifact_path(root, contract, test);
    let artifact: Value = serde_json::from_slice(
        &std::fs::read(&frontier_path)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", frontier_path.display())),
    )
    .unwrap();
    artifact["frontiers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|frontier| matches(frontier))
        .cloned()
        .unwrap_or_else(|| panic!("missing {missing} frontier in {artifact}"))
}

fn single_uint_corpus_values(
    root: &Path,
    contract: &str,
    test: &str,
    signature: &str,
) -> Vec<U256> {
    let corpus_dir =
        root.join("fuzz_corpus").join(contract).join(test).join("worker0").join("corpus");
    let expected_selector = hex::encode_prefixed(&keccak256(signature.as_bytes())[..4]);
    let mut values = Vec::new();
    for entry in std::fs::read_dir(&corpus_dir)
        .unwrap_or_else(|err| panic!("failed to read corpus dir {}: {err}", corpus_dir.display()))
    {
        let entry = entry.unwrap();
        let corpus: Value = serde_json::from_slice(&std::fs::read(entry.path()).unwrap()).unwrap();
        for tx in corpus.as_array().unwrap() {
            let calldata = tx["calldata"].as_str().expect("seed calldata");
            if calldata.starts_with(&expected_selector) {
                values.push(U256::from_be_slice(&hex::decode(&calldata[10..74]).unwrap()));
            }
        }
    }
    values
}

#[forgetest_init]
fn symbolic_contract_inline_config_enables_check_entrypoints(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicContractInlineConfig.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.13;

/// forge-config: default.symbolic.enabled = true
contract SymbolicContractInlineConfig {
    function checkEnabledByContractConfig(uint256 x) public pure {
        assert(x != 42);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(["test", "--match-test", "checkEnabledByContractConfig"]))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicContractInlineConfig.t.sol:SymbolicContractInlineConfig
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkEnabledByContractConfig(uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_check_entrypoints_only_run_in_test_dir(prj: _, cmd: _) {
    prj.add_source(
        "Vault.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.13;

contract Vault {
    function checkSolvency(uint256 assets) public pure {
        assert(assets != 42);
    }
}

/// forge-config: default.symbolic.enabled = true
contract OptedIn {
    function checkOptedIn(uint256 x) public pure {
        assert(x != 7);
    }
}
"#,
    );
    prj.add_test(
        "utils/Checks.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.13;

contract Checks {
    function checkInTestDir(uint256 x) public pure {
        assert(x != 9);
    }
}
"#,
    );
    prj.add_test(
        "VaultCheck.t.sol",
        r#"
// SPDX-License-Identifier: UNLICENSED
pragma solidity ^0.8.13;

import {Vault} from "../src/Vault.sol";

contract VaultCheck {
    Vault vault = new Vault();

    function checkSolvent(uint256 assets) public view {
        if (assets != 42) vault.checkSolvency(assets);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_test("checkSolv"))).success().stdout_eq(str![[r#"
...
Ran 1 test for test/VaultCheck.t.sol:VaultCheck
[PASS] checkSolvent(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);

    // A source contract that opts in and a non-`.t.sol` file under the test directory run.
    for (path, test) in [
        ("src/Vault.sol:OptedIn", "checkOptedIn"),
        ("test/utils/Checks.sol:Checks", "checkInTestDir"),
    ] {
        assert_symbolic_witness(cmd.forge_fuse().args(["test", "--symbolic", "--match-test", test]))
            .failure()
            .stdout_eq(format!(
                "...\nRan 1 test for {path}\n[FAIL: panic: assertion failed (0x01); counterexample: \t\t[SENDER] [SENDER] [CALLDATA] [ARGS]] {test}(uint256) ([METRICS])\n..."
            ));
    }
}

#[forgetest_init]
fn symbolic_emits_stateless_solidity_regression(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicRegressionSingle.t.sol",
        r#"
contract SymbolicRegressionSingle {
    function checkBoom(uint256 x) public pure {
        assert(x != 42);
    }
}
"#,
    );

    let output = cmd
        .args(["test", "--symbolic", "--emit-regression", "--match-test", "checkBoom"])
        .assert_failure()
        .get_output()
        .clone();
    let stderr = output.stderr_lossy();
    assert!(stderr.contains("Regression test:"), "{stderr}");

    let regression = prj
        .root()
        .join("test/regressions/SymbolicRegressionSingle_checkBoom_SymbolicRegression.t.sol");
    assert!(regression.exists(), "missing regression {}", regression.display());

    assert_regression_fails(&mut cmd, "test_regression_checkBoom_symbolic");
}

#[forgetest_init]
fn symbolic_emits_regression_for_contract_with_receive(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicRegressionReceive.t.sol",
        r#"
contract SymbolicRegressionReceive {
    receive() external payable {}

    function checkReceiveRegression(uint256 x) public pure {
        assert(x != 42);
    }
}
"#,
    );

    cmd.args(["test", "--symbolic", "--emit-regression", "--match-test", "checkReceiveRegression"])
        .assert_failure();

    let regression = prj.root().join(
        "test/regressions/SymbolicRegressionReceive_checkReceiveRegression_SymbolicRegression.t.sol",
    );
    let generated = std::fs::read_to_string(&regression)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", regression.display()));
    assert!(generated.contains("pragma solidity >=0.6.2;"), "{generated}");
    assert!(!generated.contains("receive() external payable"), "{generated}");

    assert_regression_fails(&mut cmd, "test_regression_checkReceiveRegression_symbolic");
}

// A regression test must compile with the test that it imports, or every later command fails.
#[forgetest_init]
fn symbolic_emits_only_regressions_that_compile(prj: _, cmd: _) {
    prj.update_config(|config| config.solc = None);
    prj.add_test(
        "OldPragma.t.sol",
        r#"
pragma solidity ^0.7.0;

contract OldPragma {
    function checkOldPragma(uint256 x) public pure {
        assert(x != 42);
    }
}
"#,
    );
    prj.add_test(
        "Übung/Path.t.sol",
        r#"
contract NonAsciiPath {
    function checkNonAsciiPath(uint256 x) public pure {
        assert(x != 42);
    }
}
"#,
    );

    cmd.args(["test", "--symbolic", "--emit-regression"]).assert_failure().stderr_eq(str![[r#"
...
Warning: Skipping regression test for checkNonAsciiPath(uint256): a Solidity test cannot import its file; use `--replay-symbolic-artifact [..]`
...
Warning: Regression test: [..]OldPragma_checkOldPragma_SymbolicRegression.t.sol (from [..])
...
"#]]);
    // Before Solidity 0.8, a failed `assert` halts without data, so the generated test reverts
    // without data.
    cmd.forge_fuse()
        .args(["test", "--match-test", "test_regression_checkOldPragma_symbolic"])
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: EvmError: Revert] test_regression_checkOldPragma_symbolic() ([GAS])
...
"#]]);
}

#[forgetest_init]
fn symbolic_emit_regression_rerun_reuses_existing_file(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicRegressionRerun.t.sol",
        r#"
contract SymbolicRegressionRerun {
    function checkRerun(uint256 x) public pure {
        assert(x != 42);
    }
}
"#,
    );

    cmd.args(["test", "--symbolic", "--emit-regression", "--match-test", "checkRerun"])
        .assert_failure();

    let regression = prj
        .root()
        .join("test/regressions/SymbolicRegressionRerun_checkRerun_SymbolicRegression.t.sol");
    let generated = std::fs::read_to_string(&regression)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", regression.display()));

    let output = cmd
        .forge_fuse()
        .args(["test", "--symbolic", "--emit-regression", "--match-test", "checkRerun"])
        .assert_failure()
        .get_output()
        .clone();
    let stderr = output.stderr_lossy();
    assert!(!stderr.contains("already exists"), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(&regression)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", regression.display())),
        generated
    );

    let nested = prj.root().join(
        "test/regressions/SymbolicRegressionRerun_checkRerun_SymbolicRegression_checkRerun_SymbolicRegression.t.sol",
    );
    assert!(!nested.exists(), "unexpected nested regression {}", nested.display());
}

#[forgetest_init]
fn symbolic_emits_regression_under_custom_test_dir(prj: _, cmd: _) {
    prj.update_config(|config| config.test = "tests".into());
    let tests_dir = prj.root().join("tests");
    std::fs::create_dir_all(&tests_dir).unwrap();
    std::fs::write(
        tests_dir.join("SymbolicRegressionCustomDir.t.sol"),
        format!(
            r#"// SPDX-License-Identifier: UNLICENSED
pragma solidity ={SOLC_VERSION};

contract SymbolicRegressionCustomDir {{
    function checkCustomDir(uint256 x) public pure {{
        assert(x != 42);
    }}
}}
"#
        ),
    )
    .unwrap();

    cmd.args(["test", "--symbolic", "--emit-regression", "--match-test", "checkCustomDir"])
        .assert_failure();

    let regression = prj.root().join(
        "tests/regressions/SymbolicRegressionCustomDir_checkCustomDir_SymbolicRegression.t.sol",
    );
    assert!(regression.exists(), "missing regression {}", regression.display());

    assert_regression_fails(&mut cmd, "test_regression_checkCustomDir_symbolic");
}

#[forgetest_init]
fn symbolic_json_reports_solidity_regression(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicRegressionJson.t.sol",
        r#"
contract SymbolicRegressionJson {
    function checkJsonRegression(uint256 x) public pure {
        assert(x != 42);
    }
}
"#,
    );

    let output = forge_stdout(
        &mut cmd,
        [
            "test",
            "--symbolic",
            "--emit-regression",
            "--json",
            "--match-test",
            "checkJsonRegression",
        ],
        false,
    );
    let result = json_test_result(&output, "checkJsonRegression(uint256)");
    let regressions = result["symbolic_regressions"].as_array().expect("symbolic regressions");
    assert_eq!(regressions.len(), 1);
    assert!(regressions[0]["artifact"].is_string());
    let path = regressions[0]["path"].as_str().expect("regression path");
    assert!(path.ends_with(
        "test/regressions/SymbolicRegressionJson_checkJsonRegression_SymbolicRegression.t.sol"
    ));
    assert!(std::path::Path::new(path).exists());
}

// Basic path handling: no-op tests pass, plain reverts and `vm.assume` prune paths, and implicit
// STOP succeeds.
#[forgetest_init]
fn symbolic_basic_path_outcomes(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicPass.t.sol",
        r#"
contract SymbolicPass {
    function checkNoop(uint256) public pure {}
}
"#,
    );

    prj.add_test(
        "SymbolicRequire.t.sol",
        r#"
contract SymbolicRequire {
    function checkRequire(uint256 x) public pure {
        require(x != 42, "hit");
    }
}
"#,
    );

    prj.add_test(
        "SymbolicAssume.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicAssume is Test {
    function checkAssume(uint256 x) public {
        vm.assume(x != 42);
        assert(x != 42);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicImplicitStop.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicImplicitStop is Test {
    function setUp() public {
        // A single JUMPDEST falls off the end of the code without an explicit STOP.
        vm.etch(address(this), hex"5b");
    }

    function checkImplicitStop() public {}
}
"#,
    );

    assert_symbolic(
        cmd.args(symbolic_test("^(checkNoop|checkRequire|checkAssume|checkImplicitStop)\\(")),
    )
    .success()
    .stdout_eq(
        str![[r#"
...
Ran 1 test for test/SymbolicRequire.t.sol:SymbolicRequire
[PASS] checkRequire(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicPass.t.sol:SymbolicPass
[PASS] checkNoop(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicAssume.t.sol:SymbolicAssume
[PASS] checkAssume(uint256) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicImplicitStop.t.sol:SymbolicImplicitStop
[PASS] checkImplicitStop() ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]
        .unordered(),
    );
}

#[forgetest_init]
fn symbolic_cli_accepts_zero_init_storage_layout(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicZeroInit.t.sol",
        r#"
contract SetupMapping {
    mapping(uint256 => uint256) public m;

    function set() external {
        m[1] = 5;
    }
}

contract SymbolicZeroInit {
    mapping(uint256 => uint256) own;
    SetupMapping other;

    function setUp() public {
        own[1] = 5;
        other = new SetupMapping();
        other.set();
    }

    function checkNoop(uint256) public pure {}

    // Unwritten symbolic keys read zero.
    function checkUnwrittenIsZero(uint256 k) public view {
        if (k != 1) assert(own[k] == 0 && other.m(k) == 0);
    }

    // Mapping entries written in setUp stay visible to a symbolic key once the run has
    // computed the entry's slot hash, so k = 1 breaks these.
    function checkOwnMapping(uint256 k) public view {
        require(own[1] == 5);
        assert(own[k] != 5);
    }

    function checkOtherContractMapping(uint256 k) public view {
        require(other.m(1) == 5);
        assert(other.m(k) != 5);
    }

    function checkRepeatedRead(uint256 k) public view {
        uint256 before = own[k];
        require(own[1] == 5);
        if (own[k] == before) assert(k != 1);
    }
}
"#,
    );

    let output = forge_stdout(
        &mut cmd,
        [
            "test",
            "--symbolic",
            "--symbolic-storage-layout",
            "zero_init",
            "--json",
            "--match-contract",
            "SymbolicZeroInit",
        ],
        false,
    );

    let result = json_test_result(&output, "checkNoop(uint256)");
    assert_eq!(result["symbolic"]["status"], "pass");
    assert_eq!(result["symbolic"]["bounds"]["storage_layout"], "zero_init");
    assert_pass(&output, "checkUnwrittenIsZero(uint256)", false);
    for test in [
        "checkOwnMapping(uint256)",
        "checkOtherContractMapping(uint256)",
        "checkRepeatedRead(uint256)",
    ] {
        let result = json_test_result(&output, test);
        assert_eq!(result["status"], "Failure", "{test}");
        assert_eq!(result["symbolic"]["status"], "fail_counterexample", "{test}");
        assert_eq!(result["counterexample"]["Single"]["args"], "1", "{test}");
    }
}

#[forgetest_init]
fn symbolic_proves_bounded_carry_after_shift(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicBoundedCarry.t.sol",
        r#"
contract SymbolicBoundedCarry {
    function checkCarryBounds(uint248 limb, uint8 carry) public pure {
        if (carry < 58) {
            uint256 accumulator = uint256(limb) * 58 + uint256(carry);
            assert((accumulator >> 248) < 58);
        }
    }

    function checkCarryBoundary(uint248 limb, uint8 carry) public pure {
        if (limb == type(uint248).max && carry == 58) {
            uint256 accumulator = uint256(limb) * 58 + uint256(carry);
            assert((accumulator >> 248) < 58);
        }
    }

    function checkMulDivBoundary(uint256 value) public pure {
        uint256 factor = 58;
        uint256 boundary = type(uint256).max / factor;
        if (value == boundary) {
            unchecked {
                assert(value * factor / factor == value);
            }
        }
    }

    function checkMulDivPastBoundary(uint256 value) public pure {
        uint256 factor = 58;
        uint256 boundary = type(uint256).max / factor;
        if (value == boundary + 1) {
            unchecked {
                assert(value * factor / factor == value);
            }
        }
    }
}
"#,
    );

    let output = forge_stdout(
        &mut cmd,
        [
            "test",
            "--symbolic",
            "--json",
            "--optimize",
            "--optimizer-runs",
            "1000",
            "--evm-version",
            "paris",
            "--match-test",
            "checkCarryBounds",
        ],
        true,
    );

    let result = json_test_result(&output, "checkCarryBounds(uint248,uint8)");
    assert_eq!(result["symbolic"]["status"], "pass");
    assert_eq!(result["symbolic"]["solver"]["stats"]["heuristic_witnesses"], 0);

    let output = forge_stdout(
        &mut cmd,
        ["test", "--symbolic", "--json", "--optimize", "--match-test", "checkCarryBoundary"],
        false,
    );
    assert_confirmed_counterexample(&output, "checkCarryBoundary(uint248,uint8)", true);

    let output = forge_stdout(
        &mut cmd,
        ["test", "--symbolic", "--json", "--optimize", "--match-test", "checkMulDivBoundary"],
        true,
    );
    assert_pass(&output, "checkMulDivBoundary(uint256)", true);

    let output = forge_stdout(
        &mut cmd,
        ["test", "--symbolic", "--json", "--optimize", "--match-test", "checkMulDivPastBoundary"],
        false,
    );
    assert_confirmed_counterexample(&output, "checkMulDivPastBoundary(uint256)", true);
}

#[forgetest_init]
fn symbolic_proves_fixed_point_fee_bounds(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicFixedPointFee.t.sol",
        r#"
library FixedPointMathLib {
    function mulWad(uint256 x, uint256 y) internal pure returns (uint256 z) {
        assembly {
            if gt(x, div(not(0), y)) {
                if y { revert(0, 0) }
            }
            z := div(mul(x, y), 1000000000000000000)
        }
    }

    // Solmate's guard: `y == 0 || x <= MAX / y`.
    function mulDivDown(uint256 x, uint256 y, uint256 d) internal pure returns (uint256 z) {
        assembly {
            if iszero(mul(d, iszero(mul(y, gt(x, div(not(0), y)))))) { revert(0, 0) }
            z := div(mul(x, y), d)
        }
    }
}

contract SymbolicFixedPointFee {
    uint256 constant WAD = 1e18;
    uint256 constant RATE = 3e15;

    // Each guard keeps `x * y` from wrapping, so a fraction of at most one cannot exceed `x`.
    function checkMulWadBelowAmount(uint256 x, uint64 y) public pure {
        if (y > WAD) return;
        assert(FixedPointMathLib.mulWad(x, y) <= x);
    }

    function checkMulDivDownBelowAmount(uint256 x, uint64 y) public pure {
        if (y > WAD) return;
        assert(FixedPointMathLib.mulDivDown(x, y, WAD) <= x);
    }

    // A guard that another word can skip does not bound `x`.
    function checkUnrelatedGuard(uint256 x, uint256 y, uint256 skip) public pure {
        require(y >= 2);
        assembly {
            if mul(skip, gt(x, div(not(0), y))) { revert(0, 0) }
        }
        assert(x <= type(uint256).max / 2);
    }

    function checkMinimumFee(uint128 amount, uint128 minimum) public pure {
        uint256 fee = FixedPointMathLib.mulWad(amount, RATE);
        if (fee >= minimum) {
            unchecked {
                assert(uint256(amount) * RATE >= uint256(minimum) * WAD);
            }
        }
    }

    function checkMaximumFee(uint128 amount, uint128 maximum) public pure {
        uint256 fee = FixedPointMathLib.mulWad(amount, RATE);
        if (fee <= maximum) {
            unchecked {
                assert(uint256(amount) * RATE < (uint256(maximum) + 1) * WAD);
            }
        }
    }
}
"#,
    );

    let output = forge_stdout(&mut cmd, symbolic_contract_json("SymbolicFixedPointFee"), false);

    for signature in ["checkMinimumFee(uint128,uint128)", "checkMaximumFee(uint128,uint128)"] {
        let result = json_test_result(&output, signature);
        assert_eq!(result["symbolic"]["status"], "pass");
        assert_eq!(result["symbolic"]["solver"]["stats"]["heuristic_witnesses"], 0);
    }

    for signature in
        ["checkMulWadBelowAmount(uint256,uint64)", "checkMulDivDownBelowAmount(uint256,uint64)"]
    {
        assert_pass_without_smt(&output, signature, false);
    }

    assert_confirmed_counterexample(&output, "checkUnrelatedGuard(uint256,uint256,uint256)", false);
}

#[forgetest_init]
fn symbolic_proves_quadratic_quote_domain(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicQuadraticQuote.t.sol",
        r#"
library FixedPointMathLib {
    function mulWad(uint256 x, uint256 y) internal pure returns (uint256 z) {
        assembly {
            if gt(x, div(not(0), y)) {
                if y { revert(0, 0) }
            }
            z := div(mul(x, y), 1000000000000000000)
        }
    }
}

contract SymbolicQuadraticQuote {
    function quote(uint256 value) external pure returns (uint256) {
        return FixedPointMathLib.mulWad(value, value);
    }

    function checkQuoteDomain(uint256 value) external {
        (bool success,) = address(this).staticcall(abi.encodeCall(this.quote, (value)));
        assert(success == (value <= type(uint128).max));
    }
}
"#,
    );

    let output = forge_stdout(&mut cmd, symbolic_contract_json("SymbolicQuadraticQuote"), true);
    let result = json_test_result(&output, "checkQuoteDomain(uint256)");
    assert_eq!(result["symbolic"]["status"], "pass");
    assert_eq!(result["symbolic"]["solver"]["stats"]["heuristic_witnesses"], 0);
}

#[forgetest_init]
fn symbolic_retries_deferred_nested_arithmetic(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicDeferredExternalCall.t.sol",
        r#"
interface Vm {
    function assume(bool condition) external pure;
    function unixTime() external returns (uint256);
    function deployCode(string calldata artifact, bytes calldata args) external returns (address);
    function projectRoot() external view returns (string memory);
}

contract SymbolicConversionTarget {
    function convert(uint256 base, uint256 coefficient) external pure returns (uint256) {
        // A square cannot equal two, but interval bounds alone cannot establish that.
        coefficient;
        require(base * base != 2);
        return base;
    }
}

contract SymbolicCreatedConversion {
    uint256 public value;

    constructor(uint256 base, uint256 coefficient) {
        coefficient;
        require(base * base != 2);
        value = base;
    }
}

contract SymbolicDeferredExternalCall {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    SymbolicConversionTarget target;
    string root;

    function setUp() public {
        target = new SymbolicConversionTarget();
        root = vm.projectRoot();
    }

    /// forge-config: default.symbolic.timeout = 5
    function checkExternalConversion(uint256 base, uint256 coefficient) external view {
        vm.assume(base > 0 && base < 1_000);
        vm.assume(coefficient >= 10 && coefficient <= 100);
        assert(target.convert(base, coefficient) > 0);
    }

    /// forge-config: default.symbolic.timeout = 5
    function checkCreatedConversion(uint256 base, uint256 coefficient) external {
        vm.assume(base > 0 && base < 1_000);
        vm.assume(coefficient >= 10 && coefficient <= 100);
        SymbolicCreatedConversion created = new SymbolicCreatedConversion(base, coefficient);
        assert(created.value() > 0);
    }

    /// forge-config: default.symbolic.timeout = 5
    function checkDeployCodeConversion(uint256 base, uint256 coefficient) external {
        vm.assume(base > 0 && base < 1_000);
        vm.assume(coefficient >= 10 && coefficient <= 100);
        address created = vm.deployCode(
            "SymbolicDeferredExternalCall.t.sol:SymbolicCreatedConversion",
            abi.encode(base, coefficient)
        );
        assert(SymbolicCreatedConversion(created).value() > 0);
    }

    /// forge-config: default.symbolic.timeout = 5
    function checkProjectRootConversion(uint256 base, uint256 coefficient) external view {
        assert(keccak256(bytes(vm.projectRoot())) == keccak256(bytes(root)));
        vm.assume(base > 0 && base < 1_000);
        vm.assume(coefficient >= 10 && coefficient <= 100);
        assert(target.convert(base, coefficient) > 0);
    }

    /// forge-config: default.symbolic.timeout = 5
    function checkNondeterministicExternalConversion(uint256 base, uint256 coefficient) external {
        vm.unixTime();
        vm.assume(base > 0 && base < 1_000);
        vm.assume(coefficient >= 10 && coefficient <= 100);
        assert(target.convert(base, coefficient) > 0);
    }

    /// forge-config: default.symbolic.max_solver_queries = 8
    function checkQueryLimitedExternalConversion(uint256 base, uint256 coefficient) external view {
        vm.assume(base > 0 && base < 1_000);
        vm.assume(coefficient >= 10 && coefficient <= 100);
        assert(target.convert(base, coefficient) > 0);
    }
}
"#,
    );

    for (test, signature) in [
        ("checkExternalConversion", "checkExternalConversion(uint256,uint256)"),
        ("checkCreatedConversion", "checkCreatedConversion(uint256,uint256)"),
        ("checkDeployCodeConversion", "checkDeployCodeConversion(uint256,uint256)"),
    ] {
        let output = forge_stdout(
            &mut cmd,
            ["test", "--symbolic", "--json", "--optimize", "--match-test", test],
            true,
        );
        let result = json_test_result(&output, signature);
        assert_eq!(result["symbolic"]["status"], "pass");
        assert!(result["symbolic"]["solver"]["stats"]["smt_queries"].as_u64().unwrap() > 0);
    }

    // `vm.projectRoot` returns the configured root, not the working directory, so it matches
    // Forge under `--root` and does not block the retry.
    let output = cmd
        .forge_fuse()
        .current_dir(prj.root().parent().unwrap())
        .args(["test", "--symbolic", "--json", "--optimize", "--match-test"])
        .arg("checkProjectRootConversion")
        .root_arg()
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "checkProjectRootConversion(uint256,uint256)");
    assert_eq!(result["symbolic"]["status"], "pass");

    let output = forge_stdout(
        &mut cmd,
        [
            "test",
            "--symbolic",
            "--json",
            "--optimize",
            "--match-test",
            "checkNondeterministicExternalConversion",
        ],
        false,
    );
    let result =
        json_test_result(&output, "checkNondeterministicExternalConversion(uint256,uint256)");
    assert_eq!(result["symbolic"]["status"], "incomplete");
    assert!(
        result["symbolic"]["incomplete"]["reason"]
            .as_str()
            .unwrap()
            .contains("nested hard arithmetic")
    );

    let output = forge_stdout(
        &mut cmd,
        [
            "test",
            "--symbolic",
            "--json",
            "--optimize",
            "--match-test",
            "checkQueryLimitedExternalConversion",
        ],
        false,
    );
    let result = json_test_result(&output, "checkQueryLimitedExternalConversion(uint256,uint256)");
    assert_eq!(result["symbolic"]["status"], "incomplete");
    assert!(
        result["symbolic"]["incomplete"]["reason"]
            .as_str()
            .unwrap()
            .contains("solver query limit exceeded (8)")
    );
    assert_eq!(result["symbolic"]["solver"]["stats"]["solver_queries"], 8);
    // Preserve completed top-level paths from the first pass when the retry hits the query limit.
    assert!(result["symbolic"]["solver"]["stats"]["paths"].as_u64().unwrap() >= 1);
}

#[forgetest_init]
fn symbolic_preserves_completed_external_call_counterexamples(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicDeferredExternalPriority.t.sol",
        r#"
interface SymbolicDeferredPriorityVm {
    function assume(bool condition) external pure;
    function unixTime() external returns (uint256);
}

contract SymbolicDeferredPriorityTarget {
    function evaluate(uint256 x, uint256 y) external pure returns (uint256) {
        unchecked {
            uint256 value = (x * y + 9) / 10;
            if (value == 37) return 1;
            if (value == 38) return 2;
        }
        return 0;
    }
}

contract SymbolicDeferredExternalPriority {
    SymbolicDeferredPriorityVm constant vm = SymbolicDeferredPriorityVm(
        address(uint160(uint256(keccak256("hevm cheat code"))))
    );
    SymbolicDeferredPriorityTarget target;

    function setUp() public {
        target = new SymbolicDeferredPriorityTarget();
    }

    /// forge-config: default.symbolic.max_solver_queries = 16
    function checkCompletedCallBfs(uint256 x, uint256 y) external view {
        vm.assume(x >= 11 && x <= 18);
        vm.assume(y >= 19 && y <= 30);
        assert(target.evaluate(x, y) == 0);
    }

    /// forge-config: default.symbolic.max_solver_queries = 16
    /// forge-config: default.symbolic.exploration_order = "dfs"
    function checkCompletedCallDfs(uint256 x, uint256 y) external view {
        vm.assume(x >= 11 && x <= 18);
        vm.assume(y >= 19 && y <= 30);
        assert(target.evaluate(x, y) == 0);
    }

    function checkDeferredHostRead(uint256 x, uint256 y) external {
        vm.assume(x >= 11 && x <= 18);
        vm.assume(y >= 19 && y <= 30);
        uint256 value = target.evaluate(x, y);
        if (value != 0) vm.unixTime();
        assert(value <= 2);
    }
}
"#,
    );

    let output = forge_stdout(
        &mut cmd,
        [
            "test",
            "--symbolic",
            "--json",
            "--optimize",
            "--match-contract",
            "SymbolicDeferredExternalPriority",
        ],
        false,
    );
    for signature in
        ["checkCompletedCallBfs(uint256,uint256)", "checkCompletedCallDfs(uint256,uint256)"]
    {
        let result = json_test_result(&output, signature);
        assert_eq!(result["symbolic"]["status"], "fail_counterexample");
        assert_eq!(result["symbolic"]["replay"]["status"], "confirmed");
        assert!(result["symbolic"]["solver"]["stats"]["smt_queries"].as_u64().unwrap() > 0);
    }

    let result = json_test_result(&output, "checkDeferredHostRead(uint256,uint256)");
    assert_eq!(result["symbolic"]["status"], "incomplete");
    assert!(
        result["symbolic"]["incomplete"]["reason"]
            .as_str()
            .unwrap()
            .contains("nested hard arithmetic")
    );
}

#[forgetest_init]
fn symbolic_proves_saturating_mul_equivalence(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicSaturatingMul.t.sol",
        r#"
library SaturatingMath {
    function saturatingMul(uint256 x, uint256 y) internal pure returns (uint256 z) {
        assembly {
            z := or(sub(or(iszero(x), eq(div(mul(x, y), x), y)), 1), mul(x, y))
        }
    }
}

contract SymbolicSaturatingMul {
    function mul(uint256 x, uint256 y) external pure returns (uint256) {
        return x * y;
    }

    function checkSaturatingMul(uint256 x, uint256 y) public view {
        (bool success,) = address(this).staticcall(abi.encodeCall(this.mul, (x, y)));
        uint256 expected = success ? x * y : type(uint256).max;
        assert(SaturatingMath.saturatingMul(x, y) == expected);
    }

    function checkWrongOverflowResult(uint256 x, uint256 y) public pure {
        if (x == type(uint256).max && y == 2) {
            assert(SaturatingMath.saturatingMul(x, y) == 0);
        }
    }

    // Division on narrow operands runs at their width in the solver.
    function checkNarrowDivision(uint8 x, uint8 d) public pure {
        require(d != 0);
        uint256 z;
        assembly {
            z := div(x, d)
        }
        assert(z == x / d);
    }
}
"#,
    );

    let output = forge_stdout(
        &mut cmd,
        ["test", "--symbolic", "--json", "--optimize", "--match-test", "checkSaturatingMul"],
        true,
    );

    let result = json_test_result(&output, "checkSaturatingMul(uint256,uint256)");
    assert_eq!(result["symbolic"]["status"], "pass");
    assert_eq!(result["symbolic"]["solver"]["stats"]["smt_queries"], 0);
    assert_eq!(result["symbolic"]["solver"]["stats"]["heuristic_witnesses"], 0);

    let output = forge_stdout(&mut cmd, symbolic_test_json("checkNarrowDivision"), true);
    assert_pass(&output, "checkNarrowDivision(uint8,uint8)", false);

    let output = forge_stdout(
        &mut cmd,
        ["test", "--symbolic", "--json", "--optimize", "--match-test", "checkWrongOverflowResult"],
        false,
    );
    assert_confirmed_counterexample(&output, "checkWrongOverflowResult(uint256,uint256)", true);
}

#[forgetest_init]
fn symbolic_shares_nested_narrow_divisors(prj: _, cmd: _) {
    let steps = "q := add(1, div(x, q))\n".repeat(12);
    let source = format!(
        r#"
contract SymbolicNestedDivisors {{
    function checkNestedDivisors(uint8 x, uint8 d) public pure {{
        uint256 q;
        assembly {{
            q := add(d, 1)
            {steps}
            q := div(x, q)
        }}
        // A divisor of one keeps `x`, and any larger divisor at least halves it. The normalizer
        // does not decide this, so the property reaches the SMT solver.
        assert(q == x || q <= x / 2);
    }}
}}
"#
    );
    prj.add_test("SymbolicNestedDivisors.t.sol", &source);

    let output = forge_stdout(&mut cmd, symbolic_test_json("checkNestedDivisors"), true);
    let result = json_test_result(&output, "checkNestedDivisors(uint8,uint8)");
    assert_eq!(result["symbolic"]["status"], "pass", "{result}");
    let max_query_bytes = result["symbolic"]["solver"]["stats"]["smt_max_query_bytes"]
        .as_u64()
        .expect("SMT query size");
    assert!(max_query_bytes > 0 && max_query_bytes < 100_000, "{result}");
}

// P-256 `s` normalization and a branchless operation state, compiled with the optimizer, prove
// without heuristic witnesses.
#[forgetest_init]
fn symbolic_proves_branchless_normalizations(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicP256.t.sol",
        r#"
contract SymbolicP256 {
    uint256 constant N =
        0xFFFFFFFF00000000FFFFFFFFFFFFFFFFBCE6FAADA7179E84F3B9CAC2FC632551;
    uint256 constant HALF_N =
        0x7fffffff800000007fffffffffffffffde737d56d38bcf4279dce5617e3192a8;

    function checkP256Normalized(uint256 s) public pure {
        uint256 result;
        assembly {
            result := xor(s, mul(xor(sub(N, s), s), gt(s, HALF_N)))
        }
        unchecked {
            uint256 expected = s > N / 2 ? N - s : s;
            assert(result == expected);
        }
    }
}
"#,
    );
    prj.add_test(
        "SymbolicOperationState.t.sol",
        r#"
contract SymbolicOperationState {
    function checkOperationState(uint256 packed, uint256 time) public pure {
        if (!isReadyOriginal(packed ^ 1, time) && isDoneOriginal(packed, time)) {
            packed ^= 1;
            assert(!isReadyOriginal(packed, time));
        }
        uint256 optimized;
        assembly {
            optimized := mul(
                iszero(iszero(packed)),
                add(and(packed, 1), sub(2, lt(time, shr(1, packed))))
            )
        }
        assert(optimized == original(packed, time));
    }

    function isReadyOriginal(uint256 packed, uint256 time) internal pure returns (bool) {
        return original(packed, time) == 2;
    }

    function isDoneOriginal(uint256 packed, uint256 time) internal pure returns (bool) {
        return original(packed, time) == 3;
    }

    function original(uint256 packed, uint256 time) internal pure returns (uint256) {
        if (packed == 0) return 0;
        if (packed & 1 == 1) return 3;
        if (packed >> 1 > time) return 1;
        return 2;
    }
}
"#,
    );

    let output = forge_stdout(
        &mut cmd,
        [
            "test",
            "--symbolic",
            "--json",
            "--optimize",
            "--match-test",
            "checkP256Normalized|checkOperationState",
        ],
        true,
    );
    for signature in ["checkP256Normalized(uint256)", "checkOperationState(uint256,uint256)"] {
        let result = json_test_result(&output, signature);
        assert_eq!(result["symbolic"]["status"], "pass", "{signature}");
        assert_eq!(result["symbolic"]["solver"]["stats"]["heuristic_witnesses"], 0, "{signature}");
    }
}

#[forgetest_init]
fn symbolic_proves_branchless_select_over_scaled_value(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicBranchlessSelect.t.sol",
        r#"
contract SymbolicBranchlessSelect {
    // OpenZeppelin's branchless `Math.ternary`.
    function ternary(bool condition, uint256 a, uint256 b) internal pure returns (uint256) {
        unchecked {
            uint256 c;
            assembly {
                c := iszero(iszero(condition))
            }
            return b ^ ((a ^ b) * c);
        }
    }

    // A symbolic exponent turns the unit into one ITE arm per possible exponent, larger than the
    // budget for rewrites that place an operand in both arms.
    function scaled(uint256 amount, uint256 price, uint8 decimals) internal pure returns (uint256) {
        uint256 unit;
        assembly {
            unit := exp(10, decimals)
        }
        return amount * price / unit;
    }

    function checkMaxCoversValue(uint256 amount, uint256 price, uint8 decimals) public pure {
        uint256 v = scaled(amount, price, decimals);
        assert(ternary(v > 2, v, 2) >= v);
    }

    function checkMinIsBounded(uint256 amount, uint256 price, uint8 decimals) public pure {
        uint256 v = scaled(amount, price, decimals);
        assert(ternary(v < 2, v, 2) <= 2);
    }

    function checkMaxOfScaledPair(uint256 amount, uint256 other, uint256 price, uint8 decimals)
        public
        pure
    {
        uint256 v = scaled(amount, price, decimals);
        uint256 w = scaled(other, price, decimals);
        assert(ternary(v > w, v, w) >= v);
    }

    function checkMaxExceedsValue(uint256 amount, uint256 price, uint8 decimals) public pure {
        uint256 v = scaled(amount, price, decimals);
        assert(ternary(v > 2, v, 2) > v);
    }

    function checkMinCoversValue(uint256 amount, uint256 price, uint8 decimals) public pure {
        uint256 v = scaled(amount, price, decimals);
        assert(ternary(v < 2, v, 2) >= v);
    }

    // A conditional swap applies one mask to both sides, so XOR cancels it.
    function checkSortedPair(uint256 x, uint256 p, uint8 d) public pure {
        uint256 a = scaled(x, p, d);
        uint256 b = 2;
        bool swap = a > b;
        uint256 mask;
        assembly {
            mask := mul(xor(a, b), iszero(iszero(swap)))
        }
        uint256 lo = a ^ mask;
        uint256 hi = b ^ mask;
        assert((lo ^ hi) == (a ^ b));
    }

    function sortPair(uint256 a, uint256 b) internal pure returns (uint256, uint256) {
        bool swap = a > b;
        uint256 mask;
        assembly {
            mask := mul(xor(a, b), iszero(iszero(swap)))
        }
        return (a ^ mask, b ^ mask);
    }

    // A sorting network compares a swapped value again, so its masks have different conditions.
    function checkSortedTriple(uint256 x, uint256 p, uint8 d) public pure {
        uint256 a = scaled(x, p, d);
        (uint256 low, uint256 mid) = sortPair(a, 2);
        (uint256 rest, uint256 high) = sortPair(mid, 5);
        (low, mid) = sortPair(low, rest);
        assert((low ^ mid ^ high) == (a ^ 2 ^ 5));
    }

    // Masks with different conditions do not cancel: `a == 3` sets only the first.
    function checkSwapWithMismatchedMasks(uint256 x, uint256 p, uint8 d) public pure {
        uint256 a = scaled(x, p, d);
        uint256 b = 2;
        bool swap = a > b;
        bool late = a > 3;
        uint256 mask;
        uint256 other;
        assembly {
            mask := mul(xor(a, b), iszero(iszero(swap)))
            other := mul(xor(a, b), iszero(iszero(late)))
        }
        uint256 lo = a ^ mask;
        uint256 hi = b ^ other;
        assert((lo ^ hi) == (a ^ b));
    }
}
"#,
    );

    let output = forge_stdout(
        &mut cmd,
        symbolic_test_json(
            "checkMaxCoversValue|checkMinIsBounded|checkMaxOfScaledPair|checkSorted",
        ),
        true,
    );

    // An order comparison with an arm folds `b ^ ite(c, a ^ b, 0)` to `ite(c, a, b)` whatever the
    // operand size, while XOR keeps the shared masks, so these are decided without an SMT query.
    for signature in [
        "checkMaxCoversValue(uint256,uint256,uint8)",
        "checkMinIsBounded(uint256,uint256,uint8)",
        "checkMaxOfScaledPair(uint256,uint256,uint256,uint8)",
        "checkSortedPair(uint256,uint256,uint8)",
        "checkSortedTriple(uint256,uint256,uint8)",
    ] {
        let result = json_test_result(&output, signature);
        assert_eq!(result["symbolic"]["status"], "pass", "{signature}");
        assert_eq!(result["symbolic"]["solver"]["stats"]["smt_queries"], 0, "{signature}");
        assert_eq!(result["symbolic"]["solver"]["stats"]["heuristic_witnesses"], 0, "{signature}");
    }

    cmd.forge_fuse();
    assert_symbolic_witness(cmd.args(symbolic_test("checkMaxExceedsValue|checkMinCoversValue|checkSwapWithMismatchedMasks")))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 3 tests for test/SymbolicBranchlessSelect.t.sol:SymbolicBranchlessSelect
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMaxExceedsValue(uint256,uint256,uint8) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkMinCoversValue(uint256,uint256,uint8) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSwapWithMismatchedMasks(uint256,uint256,uint8) ([METRICS])
Suite result: FAILED. 0 passed; 3 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_json_schema_reports_pass(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicJsonPass.t.sol",
        r#"
contract SymbolicJsonPass {
    function checkNoop(uint256) public pure {}
}
"#,
    );

    let output = forge_stdout(&mut cmd, symbolic_test_json("checkNoop"), true);

    let result = json_test_result(&output, "checkNoop(uint256)");
    let symbolic = &result["symbolic"];
    assert_eq!(symbolic["schema_version"], 1);
    assert_eq!(symbolic["status"], "pass");
    assert!(symbolic["incomplete"].is_null());
    assert_eq!(symbolic["replay"]["required"], false);
    assert_eq!(symbolic["replay"]["status"], "not_required");
    assert!(symbolic["counterexample"].is_null());
    assert_eq!(symbolic["bounds"]["max_paths"], 1024);
    assert_eq!(symbolic["solver"]["name"], "z3");
    assert!(symbolic["solver"]["stats"]["paths"].as_u64().unwrap() >= 1);
    assert_eq!(symbolic["assumptions"][0]["kind"], "bounded_exploration");
}

// The value nests 200000 operations, more than the stack of the main thread can release.
#[forgetest_init]
fn symbolic_json_and_junit_report_deep_expressions(prj: _, cmd: _) {
    prj.update_config(|config| config.symbolic.max_depth = 10_000_000);
    prj.add_test(
        "SymbolicDeepExpression.t.sol",
        r#"
contract SymbolicDeepExpression {
    function checkNested(uint256 x) public pure {
        assembly {
            for { let i := 100000 } i { i := sub(i, 1) } { x := sub(i, not(x)) }
        }
    }
}
"#,
    );

    let output = forge_stdout(&mut cmd, symbolic_test_json("checkNested"), true);
    let result = json_test_result(&output, "checkNested(uint256)");
    assert_eq!(result["symbolic"]["status"], "pass", "{result}");

    cmd.forge_fuse().args(["test", "--symbolic", "--junit", "--match-test", "checkNested"]);
    assert_symbolic(&mut cmd).success().stdout_eq(str![[r#"
<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="Test run" tests="1" skipped="0" failures="0" errors="0" timestamp="[..]" time="[..]">
    <testsuite name="test/SymbolicDeepExpression.t.sol:SymbolicDeepExpression" tests="1" skipped="0" errors="0" failures="0" time="[..]">
        <testcase name="checkNested(uint256)" time="[..]">
            <system-out>[PASS] checkNested(uint256) ([METRICS])</system-out>
        </testcase>
        <system-out>Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]</system-out>
    </testsuite>
</testsuites>


"#]]);
}

#[forgetest_init]
fn symbolic_loop_bound_limits_symbolic_unrolling(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicLoopBound.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicLoopBound is Test {
    uint256 last;

    /// forge-config: default.symbolic.loop = 2
    function checkLoopBound(uint8 n) public pure {
        uint256 i;
        while (i < n) {
            ++i;
        }
        assert(i <= 2);
    }

    // Internal helper calls are not loop iterations: four checked additions stay in bound.
    /// forge-config: default.symbolic.loop = 2
    function checkLoopBoundIgnoresInternalCalls(uint256 x, bool b) public pure {
        if (b) {
            uint256 y = x + 1;
            y = y + 1;
            y = y + 1;
            y = y + 1;
            assert(y != 9);
        }
    }

    function down(uint256 n) internal pure returns (uint256) {
        if (n == 0) return 0;
        return down(n - 1) + 1;
    }

    // A recursive call pushes the same return address again, so the bound still applies.
    /// forge-config: default.symbolic.loop = 2
    function checkLoopBoundLimitsRecursion(uint256 n) public pure {
        assert(down(n) <= 2);
    }

    // Each condition calls a function for the checked multiplication once more than its loop
    // iterates. For `n = 5` and `m = 3`, the inner loop iterates twice in the first iteration of
    // the outer one and not at all in the second.
    /// forge-config: default.symbolic.loop = 2
    function checkLoopBoundIgnoresCallsInNestedConditions(uint256 n, uint256 m) public pure {
        uint256 i = 1;
        uint256 pairs;
        for (; i * i < n; ++i) {
            for (uint256 j = i; i * j < m; ++j) {
                ++pairs;
            }
        }
        assert(i != 3 || pairs != 2);
    }

    // The loop always runs five times, and no decoded value or checked addition in it can fail. An
    // assumption leaves one path.
    /// forge-config: default.symbolic.loop = 2
    function checkLoopBoundIgnoresConstantLoop(uint8[5] calldata values, uint256 x) public pure {
        if (x == 0) return;
        uint256 sum;
        for (uint256 i; i < values.length; ++i) {
            vm.assume(values[i] != 1);
            sum += values[i];
        }
        assert(x != 5);
    }

    // Each iteration branches, so the bound drops every path that would reach the assertion.
    /// forge-config: default.symbolic.loop = 2
    function checkLoopBoundReportsUnfinishedLoop(uint256 x) public pure {
        if (x == 0) return;
        for (uint256 i = 1; i < 4; ++i) {
            require(x != i);
        }
        assert(x != 5);
    }

    function isBelow(uint256 i, uint256 n) external pure returns (bool) {
        if (i < n) return true;
        return false;
    }

    // The call ends on two paths, each with a constant result.
    /// forge-config: default.symbolic.loop = 2
    function checkLoopBoundCountsCalleeBranches(uint256 n) public view {
        uint256 i;
        while (this.isBelow(i, n)) {
            ++i;
        }
        assert(i <= 2);
    }

    // Once `n <= i`, the loop runs to its end without branching. Neither that nor the completed
    // calls make up for the dropped paths with a larger `n`.
    /// forge-config: default.symbolic.loop = 2
    function checkLoopBoundReportsUnfinishedSearch(uint256 n) public {
        for (uint256 i; i < 4; ++i) {
            if (i < n && this.isBelow(i, n)) last = i;
        }
        assert(n != 5);
    }

    // Paths return from the loop, but none reaches the code behind it.
    /// forge-config: default.symbolic.loop = 2
    function checkLoopBoundReportsCodeBehindSearch(uint256[4] calldata values) public pure {
        for (uint256 i; i < values.length; ++i) {
            if (values[i] == 5) return;
        }
        assert(false);
    }

    // The path did not branch in the first iteration, only before the loop.
    /// forge-config: default.symbolic.loop = 1
    function checkLoopBoundIgnoresEarlierBranch(uint256 x) public pure {
        if (x == 7) return;
        for (uint256 i; i < 3; ++i) {
            if (i >= 1 && x == i + 10) {
                if (i == 1) break;
                assert(i != 2);
            }
        }
    }

    // Only the solver can tell that `n >= 3` does not leave the loop in the fourth iteration, so
    // for such an `n` only three iterations branch.
    /// forge-config: default.symbolic.loop = 3
    function checkLoopBoundIgnoresInfeasibleExit(uint8 n) public pure {
        if (n > 11) return;
        uint256 x = uint256(n) + n / 3;
        uint256 i = 1;
        while (i + i <= 2 * x) ++i;
        assert(i != 5);
    }

    // The second loop always runs five times, which says nothing about the first one.
    /// forge-config: default.symbolic.loop = 2
    function checkLoopBoundIgnoresLaterConstantLoop(uint8 n) public pure {
        uint256 i;
        while (i < n) ++i;
        uint256 sum;
        for (uint256 j; j < 5; ++j) sum += j;
        assert(sum == 10);
    }

    // Asking the solver whether the last iteration of the loop branched starts no timeout for the
    // other paths, which take longer than that.
    /// forge-config: default.symbolic.loop = 3
    /// forge-config: default.symbolic.timeout = 1
    function checkLoopBoundLeavesTimeToOtherPaths(bool loops, uint8 n, uint8 bits) public pure {
        if (loops) {
            if (n > 11) return;
            uint256 x = uint256(n) + n / 3;
            uint256 i = 1;
            while (i + i <= 2 * x) ++i;
            assert(i < 100);
        } else {
            uint256 sum;
            if (bits & 1 != 0) ++sum;
            if (bits & 2 != 0) ++sum;
            if (bits & 4 != 0) ++sum;
            if (bits & 8 != 0) ++sum;
            if (bits & 16 != 0) ++sum;
            if (bits & 32 != 0) ++sum;
            if (bits & 64 != 0) ++sum;
            if (bits & 128 != 0) ++sum;
            for (uint256 i; i < 1000; ++i) sum += i;
            assert(sum >= 499500);
        }
    }

    // Without a symbolic branch, only the depth limit stops a loop that never ends.
    /// forge-config: default.symbolic.loop = 2
    /// forge-config: default.symbolic.max_depth = 500
    function checkLoopBoundLeavesEndlessLoopToDepthLimit(uint256 x) public pure {
        if (x == 0) return;
        while (true) {}
    }

    // The arms of the branch on `x` are merged, and each path that ends the loop can take both.
    /// forge-config: default.symbolic.loop = 2
    function checkLoopBoundCountsMergedArms(uint256 n, uint256 x, uint256 y) public pure {
        uint256 value = y;
        for (uint256 i; i < n; ++i) {
            if (x > y) value = x;
        }
        assert(value >= y);
    }

    // The arms of the branch on `x` are merged, but no path ran the loop with `i == 5`.
    /// forge-config: default.symbolic.loop = 2
    function checkLoopBoundReportsMergedBranch(uint256 n, uint256 x, uint256 y) public pure {
        uint256 value = y;
        for (uint256 i; i < n; ++i) {
            if (x > i) value = i == 5 ? x : y;
        }
        assert(value == y);
    }

    // The arms of the branch on `x` are merged, but only the fifth iteration can assign `value`.
    /// forge-config: default.symbolic.loop = 2
    function checkLoopBoundReportsMergedArm(uint256 n, uint128 x, uint128 y) public pure {
        vm.assume(uint256(x) + y <= 100);
        uint256 value;
        for (uint256 i; i < n; ++i) {
            unchecked {
                if (x > 130 - 10 * i) value = uint256(y) + 1;
            }
        }
        assert(value == 0);
    }

    // The arms of the branch on `n` are merged before the end of the loop decides it.
    /// forge-config: default.symbolic.loop = 2
    function checkLoopBoundReportsArmOfLongerLoop(uint256 n, uint256 x) public pure {
        uint256 value;
        for (uint256 i; i < n; ++i) {
            if (n > 3) value = x;
        }
        assert(value == 0);
    }

    // The arms of the branch on `n` are merged with the one on `i` in the first of them, which only
    // a longer loop takes.
    /// forge-config: default.symbolic.loop = 2
    function checkLoopBoundReportsBranchInMergedArm(uint256 n, uint256 x) public pure {
        uint256 value;
        for (uint256 i; i < n; ++i) {
            if (i == 0 || n > 5) value = i == 0 ? 0 : x;
        }
        assert(value == 0);
    }

    // A path that skips the first arm of the branch on `n` only sees where the one on `i` goes.
    /// forge-config: default.symbolic.loop = 2
    function checkLoopBoundReportsBranchInOtherArm(uint256 n, uint256 x, uint256 y) public pure {
        uint256[2] memory values;
        for (uint256 i; i < n; ++i) {
            if ((y >> i) & 1 != 0) values[1] = i;
            if (i == 0 || n > 5) {
                if (i > 0) values[0] = x;
            }
        }
        assert(values[0] == 0);
    }

    function rate(uint256 period) internal pure returns (uint256) {
        if (period > 5) return 100;
        return 1;
    }

    // Only the call behind the loop returns 100, which says nothing about the one in the loop.
    /// forge-config: default.symbolic.loop = 2
    function checkLoopBoundReportsBranchOfSharedFunction(uint256 n) public pure {
        uint256 sum;
        for (uint256 i; i < n; ++i) sum += rate(i);
        assert(rate(n | 1 << 200) == 100);
        assert(sum <= 50);
    }

    function rateAt(uint256 period, uint256 depth) internal pure returns (uint256) {
        if (depth > 0) return rateAt(period, depth - 1);
        if (period > 5) return 100;
        return 1;
    }

    // The same for a recursion, of which the calls in the loop and behind it have other depths.
    /// forge-config: default.symbolic.loop = 2
    function checkLoopBoundReportsBranchOfSharedRecursion(uint256 n) public pure {
        uint256 sum;
        for (uint256 i; i < n; ++i) sum += rateAt(i, 2);
        assert(rateAt(n | 1 << 200, 1) == 100);
        assert(sum <= 50);
    }

    uint256 fees;

    function charge(uint256 depth, uint256 periods, uint256 period, uint256 grace) internal {
        if (depth == 0) return;
        if (period >= grace) fees |= grace;
        uint256 next = depth - 1;
        uint256 i;
        do {
            charge(next, 1, i, 4);
            charge(next, 1, i, 1);
            ++i;
        } while (i < periods);
    }

    uint256 children;

    function walk(uint256 depth, uint256 width) internal {
        if (depth == 0) return;
        uint256 i;
        for (; i < width; ++i) walk(depth - 1, 1);
        if (depth == 2) children = i;
    }

    // The checked subtraction is a call of its own, which each of the two calls of `walk` makes.
    // The recursive call still counts once in each iteration.
    /// forge-config: default.symbolic.loop = 2
    function checkLoopBoundCountsRecursiveCallOnce(uint256 width) public {
        walk(2, width);
        assert(children != 2);
    }

    // Only the second call in the loop takes the first arm, and the recursion began before the
    // loop, so its calls there are two places.
    /// forge-config: default.symbolic.loop = 2
    function checkLoopBoundReportsBranchOfStartedRecursion(uint256 periods) public {
        charge(2, periods, 0, 1);
        assert(fees < 4);
    }

    // Only the dropped path takes the first arm of the branch on `i`, in its last iteration.
    /// forge-config: default.symbolic.loop = 2
    function checkLoopBoundReportsArmOfDroppedPath(uint256 n) public pure {
        uint256 sum;
        for (uint256 i; i < n; ++i) {
            if (i >= 2) sum += 1;
            else sum += 2;
        }
        assert(n > 10 || sum == 2 * n);
    }

    function pay(uint256 members, bool hasParent) internal pure returns (uint256 sum) {
        for (uint256 i; i < members; ++i) {
            if (i >= 2) sum += 2;
            else sum += 1;
        }
        if (hasParent) sum += pay(5, false);
    }

    // Each path takes both arms in the inner call, which says nothing about the loop of the outer
    // one.
    /// forge-config: default.symbolic.loop = 2
    function checkLoopBoundReportsArmOfInnerCall(uint256 members) public pure {
        assert(members > 10 || pay(members, true) == members + 8);
    }

    function search(uint256 x, uint256 low, uint256 high) internal pure returns (uint256) {
        if (low >= high) return low;
        uint256 middle = (low + high) / 2;
        if (middle < x) return search(x, middle + 1, high);
        return search(x, low, middle);
    }

    // The paths reach the same branches through different ones of the two recursive calls.
    /// forge-config: default.symbolic.loop = 2
    function checkLoopBoundComparesBranchesOfRecursion(uint256 x) public pure {
        assert(search(x, 0, 4) <= 4);
    }

    function leaves(uint256 depth) internal pure returns (uint256 sum) {
        if (depth == 0) return 1;
        if (depth % 2 == 1) sum = leaves(0);
        sum += leaves(depth - 1);
    }

    // The first of the two recursive calls never takes the second arm of the first branch, and
    // returned before the bound drops a path in the other one.
    /// forge-config: default.symbolic.loop = 3
    function checkLoopBoundComparesReturnedCallsOfRecursion(uint256 depth) public pure {
        assert(leaves(depth) != 0);
    }

    function bits(uint256 x, uint256 depth) internal pure returns (uint256 count) {
        if (x == 0) return 0;
        if (depth == 0) return 1;
        uint256 half = 1 << (depth - 1);
        count = bits(x % (1 << half), depth - 1);
        count += bits(x >> half, depth - 1);
    }

    // Some branches of the lower half take one of their arms only in the upper half.
    /// forge-config: default.symbolic.loop = 3
    function checkLoopBoundComparesHalvesOfRecursion(uint8 x) public pure {
        assert(bits(x, 3) <= 8);
    }

    // Only an inner call takes the arm that ends the recursion, which some dropped paths never
    // started.
    /// forge-config: default.symbolic.loop = 2
    function checkLoopBoundComparesRecursionInLoop(uint256 n, uint256 mask) public pure {
        uint256 value;
        for (uint256 i; i < n; ++i) {
            if ((mask >> i) & 1 == 1) value = down(3);
        }
        assert(value == 0 || value == 3);
    }

    function fee(uint256 i) internal pure returns (uint256) {
        if (i == 0) return 3;
        return 1;
    }

    // In some of the iterations, the index is the offset of a jump destination, as a return
    // address is.
    /// forge-config: default.symbolic.loop = 16
    function checkLoopBoundIgnoresOtherStackWords(uint256 n) public pure {
        uint256 sum;
        for (uint256 i; i < n; ++i) sum += fee(i);
        assert(n > 40 || sum == (n == 0 ? 0 : n + 2));
    }

    // Only a path that skips the loop takes the first arm of the branch behind it.
    /// forge-config: default.symbolic.loop = 2
    function checkLoopBoundCountsSkippedLoop(uint256 n, uint8 x) public pure {
        uint256 sum;
        uint256 i;
        for (; i < n; ++i) sum += x;
        uint256 average = i == 0 ? 0 : sum / i;
        assert(average <= 255);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicLoopBound")))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 32 tests for test/SymbolicLoopBound.t.sol:SymbolicLoopBound
[PASS] checkLoopBound(uint8) ([METRICS])
[PASS] checkLoopBoundComparesBranchesOfRecursion(uint256) ([METRICS])
[PASS] checkLoopBoundComparesHalvesOfRecursion(uint8) ([METRICS])
[PASS] checkLoopBoundComparesRecursionInLoop(uint256,uint256) ([METRICS])
[PASS] checkLoopBoundComparesReturnedCallsOfRecursion(uint256) ([METRICS])
[PASS] checkLoopBoundCountsCalleeBranches(uint256) ([METRICS])
[PASS] checkLoopBoundCountsMergedArms(uint256,uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkLoopBoundCountsRecursiveCallOnce(uint256) ([METRICS])
[PASS] checkLoopBoundCountsSkippedLoop(uint256,uint8) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkLoopBoundIgnoresCallsInNestedConditions(uint256,uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkLoopBoundIgnoresConstantLoop(uint8[5],uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkLoopBoundIgnoresEarlierBranch(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkLoopBoundIgnoresInfeasibleExit(uint8) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkLoopBoundIgnoresInternalCalls(uint256,bool) ([METRICS])
[PASS] checkLoopBoundIgnoresLaterConstantLoop(uint8) ([METRICS])
[PASS] checkLoopBoundIgnoresOtherStackWords(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): symbolic depth limit exceeded (500)] checkLoopBoundLeavesEndlessLoopToDepthLimit(uint256) ([METRICS])
[PASS] checkLoopBoundLeavesTimeToOtherPaths(bool,uint8,uint8) ([METRICS])
[PASS] checkLoopBoundLimitsRecursion(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): symbolic loop bound exceeded (2)] checkLoopBoundReportsArmOfDroppedPath(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): symbolic loop bound exceeded (2)] checkLoopBoundReportsArmOfInnerCall(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): symbolic loop bound exceeded (2)] checkLoopBoundReportsArmOfLongerLoop(uint256,uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): symbolic loop bound exceeded (2)] checkLoopBoundReportsBranchInMergedArm(uint256,uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): symbolic loop bound exceeded (2)] checkLoopBoundReportsBranchInOtherArm(uint256,uint256,uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): symbolic loop bound exceeded (2)] checkLoopBoundReportsBranchOfSharedFunction(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): symbolic loop bound exceeded (2)] checkLoopBoundReportsBranchOfSharedRecursion(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): symbolic loop bound exceeded (2)] checkLoopBoundReportsBranchOfStartedRecursion(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): symbolic loop bound exceeded (2)] checkLoopBoundReportsCodeBehindSearch(uint256[4]) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): symbolic loop bound exceeded (2)] checkLoopBoundReportsMergedArm(uint256,uint128,uint128) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): symbolic loop bound exceeded (2)] checkLoopBoundReportsMergedBranch(uint256,uint256,uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): symbolic loop bound exceeded (2)] checkLoopBoundReportsUnfinishedLoop(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): symbolic loop bound exceeded (2)] checkLoopBoundReportsUnfinishedSearch(uint256) ([METRICS])
Suite result: FAILED. 12 passed; 20 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// With via-IR, the return address of the second call is on the stack in the first one too. The two
// are still other code of a loop.
#[forgetest_init]
fn symbolic_loop_bound_compares_consecutive_calls(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicLoopBoundConsecutive.t.sol",
        r#"
contract SymbolicLoopBoundConsecutive {
    uint256 fees;

    function charge(uint256 depth, uint256 periods, uint256 grace) internal {
        if (depth == 0) return;
        for (uint256 i; i < periods; ++i) {
            if (i >= grace) fees |= grace;
        }
        charge(depth - 1, periods, grace);
    }

    // Within the bound, only the second call takes the first arm of the branch on `i`.
    /// forge-config: default.symbolic.loop = 2
    function checkConsecutiveCalls(uint256 periods) public {
        charge(1, periods, 2);
        charge(1, periods, 1);
        assert(fees < 2);
    }
}
"#,
    );

    for via_ir in [false, true] {
        prj.update_config(|config| config.via_ir = via_ir);
        assert_symbolic(
            cmd.forge_fuse().args(symbolic_contract("SymbolicLoopBoundConsecutive")),
        )
        .failure()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicLoopBoundConsecutive.t.sol:SymbolicLoopBoundConsecutive
[FAIL: incomplete symbolic execution (Stuck): symbolic loop bound exceeded (2)] checkConsecutiveCalls(uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
    }
}

// The default `max_depth` leaves room for loops with a few hundred rounds, which cost little when
// their conditions are constant.
#[forgetest]
fn symbolic_default_depth_fits_constant_loops(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicConstantLoop.t.sol",
        r#"
contract SymbolicConstantLoop {
    function checkArray(uint256 x) public pure {
        uint256[] memory values = new uint256[](300);
        for (uint256 i; i < values.length; ++i) values[i] = x ^ i;
        assert(values[299] ^ 299 == x);
    }

    function checkArrayFails(uint256 x) public pure {
        uint256[] memory values = new uint256[](300);
        for (uint256 i; i < values.length; ++i) values[i] = x ^ i;
        assert(values[299] != 7);
    }
}
"#,
    );

    cmd.args(symbolic_contract("SymbolicConstantLoop")).assert_failure().stdout_eq(str![[r#"
...
[PASS] checkArray(uint256) ([..])
[FAIL: panic: assertion failed (0x01); counterexample: [..] args=[300]] checkArrayFails(uint256) ([..])
...
"#]]);
}

#[forgetest_init]
fn symbolic_finds_assert_counterexample(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicAssert.t.sol",
        r#"
contract SymbolicAssert {
    function checkRejectsFortyTwo(uint256 x) public pure {
        assert(x != 42);
    }

    // The revert data stays symbolic, but the path pins it to an assertion failure.
    function checkRejectsSymbolicAssertionMessage(uint256 x) public pure {
        if (x == 42) revert(string(abi.encodePacked("assertion failed: ", bytes32(x))));
    }

    function checkRejectsSymbolicPanicCode(uint256 x) public pure {
        assembly {
            if eq(x, 1) {
                mstore(0, shl(224, 0x4e487b71))
                mstore(4, x)
                revert(0, 0x24)
            }
        }
    }

    // Like the concrete decoder, the message must be valid UTF-8 within its encoded length.
    function checkIgnoresInvalidUtf8AssertionMessage(uint256 x) public pure {
        if (x == 255) revert(string(abi.encodePacked("assertion failed: ", bytes1(uint8(x)))));
    }

    // A symbolic byte can complete the assertion prefix.
    function checkRejectsSymbolicBytePrefix(bytes1 c) public pure {
        if (c == "f") revert(string(abi.encodePacked("assertion ", c, "ailed")));
    }

    // A symbolic message length can include the prefix, but a shorter message cuts it off.
    function checkRejectsSymbolicLengthAssertionMessage(uint8 n) public pure {
        if (n < 16 || n > 26) return;
        bytes memory message = bytes("assertion failed: xxxxxxxx");
        assembly {
            mstore(message, n)
        }
        revert(string(message));
    }

    // Only the bytes within a symbolic message length must be valid UTF-8.
    function checkRejectsSymbolicLengthBeforeInvalidUtf8(uint8 n) public pure {
        if (n < 16 || n > 17) return;
        bytes memory message = bytes("assertion failed\xff");
        assembly {
            mstore(message, n)
        }
        revert(string(message));
    }

    // A symbolic length that always includes an invalid byte is not an assertion message.
    function checkIgnoresSymbolicLengthInvalidUtf8(uint8 n) public pure {
        if (n < 17 || n > 18) return;
        bytes memory message = bytes("assertion failed\xff\xff");
        assembly {
            mstore(message, n)
        }
        revert(string(message));
    }

    // A symbolic message length can cut a multi-byte character in half.
    function checkIgnoresSymbolicLengthTruncatedUtf8(uint8 n) public pure {
        if (n != 17) return;
        bytes memory message = bytes("assertion failed\xc3\xa9");
        assembly {
            mstore(message, n)
        }
        revert(string(message));
    }

    function checkIgnoresShortSymbolicLengthAssertionMessage(uint8 n) public pure {
        if (n >= 16) return;
        bytes memory message = bytes("assertion failed: xxxxxxxx");
        assembly {
            mstore(message, n)
        }
        revert(string(message));
    }

    function checkIgnoresTrailingAssertionMessage(uint256 x) public pure {
        assembly {
            if eq(x, 1) {
                mstore(0, shl(224, 0x08c379a0))
                mstore(4, 0x20)
                mstore(36, sub(x, 1))
                mstore(68, "assertion failed")
                revert(0, 100)
            }
        }
    }
}
"#,
    );

    let stderr =
        assert_symbolic(cmd.args(symbolic_contract("SymbolicAssert")))
            .failure()
            .stdout_eq(str![[r#"
...
Ran 11 tests for test/SymbolicAssert.t.sol:SymbolicAssert
[PASS] checkIgnoresInvalidUtf8AssertionMessage(uint256) ([METRICS])
[PASS] checkIgnoresShortSymbolicLengthAssertionMessage(uint8) ([METRICS])
[PASS] checkIgnoresSymbolicLengthInvalidUtf8(uint8) ([METRICS])
[PASS] checkIgnoresSymbolicLengthTruncatedUtf8(uint8) ([METRICS])
[PASS] checkIgnoresTrailingAssertionMessage(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=0xf24fa427000000000000000000000000000000000000000000000000000000000000002a args=[42]] checkRejectsFortyTwo(uint256) ([METRICS])
[FAIL: assertion failed: [..]; counterexample: 		[SENDER] [SENDER] calldata=[..] args=[42]] checkRejectsSymbolicAssertionMessage(uint256) ([METRICS])
[FAIL: assertion failed; counterexample: 		[SENDER] [SENDER] calldata=[..] args=[0x66]] checkRejectsSymbolicBytePrefix(bytes1) ([METRICS])
[FAIL: assertion failed[..]; counterexample: 		[SENDER] [SENDER] calldata=[..] args=[[..]]] checkRejectsSymbolicLengthAssertionMessage(uint8) ([METRICS])
[FAIL: assertion failed; counterexample: 		[SENDER] [SENDER] calldata=[..] args=[16]] checkRejectsSymbolicLengthBeforeInvalidUtf8(uint8) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[1]] checkRejectsSymbolicPanicCode(uint256) ([METRICS])
Suite result: FAILED. 5 passed; 6 failed; 0 skipped; [ELAPSED]
...
"#]])
            .get_output()
            .stderr_lossy();

    assert!(stderr.contains("Counterexample artifact:"), "{stderr}");
    assert!(stderr.contains("cache/symbolic/"), "{stderr}");
}

#[forgetest_init]
fn symbolic_json_schema_reports_replayed_counterexample(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicJsonCounterexample.t.sol",
        r#"
contract SymbolicJsonCounterexample {
    function checkRejectsFortyTwo(uint256 x) public pure {
        assert(x != 42);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicJsonCounterexampleDuplicate.t.sol",
        r#"
contract SymbolicJsonCounterexample {
    function checkRejectsFortyTwo(uint256) public pure {}
}
"#,
    );

    let output = forge_stdout(
        &mut cmd,
        [
            "test",
            "--symbolic",
            "--json",
            "--match-test",
            "checkRejectsFortyTwo",
            "--match-path",
            "test/SymbolicJsonCounterexample.t.sol",
        ],
        false,
    );

    let result = json_test_result(&output, "checkRejectsFortyTwo(uint256)");
    let symbolic = &result["symbolic"];
    assert_eq!(symbolic["status"], "fail_counterexample");
    assert!(symbolic["incomplete"].is_null());
    assert_eq!(symbolic["replay"]["required"], true);
    assert_eq!(symbolic["replay"]["status"], "confirmed");
    assert!(symbolic["counterexample"]["calldata"].as_str().unwrap().starts_with("0x"));
    assert_eq!(symbolic["counterexample"]["args"], "42");
    assert_eq!(symbolic["counterexample"]["raw_args"], "42");
    assert_eq!(symbolic["artifact"]["schema"], "foundry:symbolic.counterexample@v1");
    assert_eq!(result["counterexample_artifacts"].as_array().unwrap().len(), 2);
    assert_eq!(result["counterexample_artifacts"][0], symbolic["artifact"]);
    assert_eq!(symbolic["minimization"]["minimized"], symbolic["artifact"]);
    assert_eq!(symbolic["minimization"]["accepted"], 0);
    assert_eq!(symbolic["minimization"]["original_calldata_bytes"], 36);
    assert_eq!(symbolic["minimization"]["minimized_calldata_bytes"], 36);
    let original_artifact = read_artifact_ref(&symbolic["minimization"]["original"]);
    assert_eq!(original_artifact["calls"][0]["args"], "42");
    let artifact_path = symbolic["artifact"]["path"].as_str().unwrap().to_string();
    let artifact = read_artifact(symbolic);
    assert_eq!(artifact["schema_version"], 1);
    assert_eq!(artifact["schema"], "foundry:symbolic.counterexample@v1");
    assert_eq!(artifact["kind"], "single_call");
    assert_eq!(artifact["test"]["test"], "checkRejectsFortyTwo(uint256)");
    assert_eq!(artifact["replay"]["status"], "confirmed");
    assert_eq!(artifact["calls"].as_array().unwrap().len(), 1);
    assert_eq!(original_artifact["calls"][0]["sender"], artifact["calls"][0]["sender"]);
    assert!(artifact["calls"][0]["calldata"].as_str().unwrap().starts_with("0x"));
    assert_eq!(artifact["calls"][0]["args"], "42");
    assert_eq!(artifact["calls"][0]["raw_args"], "42");
    assert!(symbolic["solver"]["stats"]["model_queries"].as_u64().unwrap() >= 1);

    let replay_stdout = assert_symbolic(cmd.forge_fuse().args([
        "test",
        "--replay-symbolic-artifact",
        &artifact_path,
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicJsonCounterexample.t.sol:SymbolicJsonCounterexample
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=0xf24fa427000000000000000000000000000000000000000000000000000000000000002a args=[42]] checkRejectsFortyTwo(uint256) ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
Tip: Run `forge test --symbolic --rerun` to retry only the 1 failed test
...
"#]])
    .get_output()
    .stdout_lossy();
    assert!(
        !replay_stdout.contains("SymbolicJsonCounterexampleDuplicate.t.sol"),
        "{replay_stdout}"
    );

    prj.add_test(
        "SymbolicJsonCounterexample.t.sol",
        r#"
contract SymbolicJsonCounterexample {
    function checkRejectsFortyTwo(uint256) public pure {}
}
"#,
    );
    cmd.forge_fuse().args(["test", "--replay-symbolic-artifact", &artifact_path]).assert_success();

    prj.add_test(
        "SymbolicJsonCounterexample.t.sol",
        r#"
contract SymbolicJsonCounterexample {
    function checkRenamed(uint256) public pure {}
}
"#,
    );
    let stale_stderr = cmd
        .forge_fuse()
        .args(["test", "--replay-symbolic-artifact", &artifact_path])
        .assert_failure()
        .get_output()
        .stderr_lossy();
    assert!(stale_stderr.contains("symbolic artifact target"), "{stale_stderr}");
    assert!(
        stale_stderr.contains("checkRejectsFortyTwo(uint256)` was not found"),
        "{stale_stderr}"
    );
}

#[forgetest_init]
fn symbolic_minimizes_replayed_counterexample_artifact(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicMinimizeCounterexample.t.sol",
        r#"
contract SymbolicMinimizeCounterexample {
    /// forge-config: default.symbolic.array_lengths = [33]
    function checkMinimize(uint256 x, bytes memory data) public pure {
        if ((x & 0x2a) == 0x2a && data.length >= 2 && data[1] == 0x42) {
            assert(false);
        }
    }
}
"#,
    );

    let output = forge_stdout(&mut cmd, symbolic_test_json("checkMinimize"), false);

    let result = json_test_result(&output, "checkMinimize(uint256,bytes)");
    let symbolic = &result["symbolic"];
    assert_eq!(symbolic["status"], "fail_counterexample");
    assert_eq!(result["counterexample_artifacts"].as_array().unwrap().len(), 2);
    assert_eq!(symbolic["minimization"]["minimized"], symbolic["artifact"]);
    assert!(
        symbolic["minimization"]["attempts"].as_u64().unwrap()
            > symbolic["minimization"]["accepted"].as_u64().unwrap()
    );
    assert!(symbolic["minimization"]["accepted"].as_u64().unwrap() > 0);
    assert!(
        symbolic["minimization"]["minimized_calldata_bytes"].as_u64().unwrap()
            < symbolic["minimization"]["original_calldata_bytes"].as_u64().unwrap()
    );

    let original = read_artifact_ref(&symbolic["minimization"]["original"]);
    let minimized = read_artifact(symbolic);
    assert_eq!(original["replay"]["status"], "confirmed");
    assert_eq!(minimized["replay"]["status"], "confirmed");
    assert_ne!(original["calls"][0]["calldata"], minimized["calls"][0]["calldata"]);
    assert_eq!(minimized["calls"][0]["args"], "42, 0x0042");

    assert_symbolic(cmd.forge_fuse().args([
        "test",
        "--replay-symbolic-artifact",
        symbolic["artifact"]["path"].as_str().unwrap(),
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicMinimizeCounterexample.t.sol:SymbolicMinimizeCounterexample
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=0x29e50d14000000000000000000000000000000000000000000000000000000000000002a000000000000000000000000000000000000000000000000000000000000004000000000000000000000000000000000000000000000000000000000000000020042000000000000000000000000000000000000000000000000000000000000 args=[42, 0x0042]] checkMinimize(uint256,bytes) ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_minimizer_skips_reasonless_failure_flag(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicMinimizeFailureFlag.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicMinimizeFailureFlag is Test {
    function checkFailureFlag(uint256 x) public {
        if (x == 0) revert("candidate-revert");
        if (x == 42) fail();
    }
}
"#,
    );

    let output = forge_stdout(&mut cmd, symbolic_test_json("checkFailureFlag"), false);

    let result = json_test_result(&output, "checkFailureFlag(uint256)");
    let symbolic = &result["symbolic"];
    assert_eq!(symbolic["status"], "fail_counterexample");
    assert_eq!(symbolic["replay"]["status"], "confirmed");
    assert_eq!(symbolic["counterexample"]["raw_args"], "42");
    assert!(symbolic["minimization"].is_null());
    assert_eq!(result["counterexample_artifacts"].as_array().unwrap().len(), 1);

    let artifact = read_artifact(symbolic);
    assert_eq!(artifact["replay"]["status"], "confirmed");
    assert_eq!(artifact["calls"][0]["raw_args"], "42");

    assert_symbolic(cmd.forge_fuse().args([
        "test",
        "--replay-symbolic-artifact",
        symbolic["artifact"]["path"].as_str().unwrap(),
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicMinimizeFailureFlag.t.sol:SymbolicMinimizeFailureFlag
[FAIL: <empty revert data>; counterexample: 		[SENDER] [SENDER] calldata=0x04f6a46a000000000000000000000000000000000000000000000000000000000000002a args=[42]] checkFailureFlag(uint256) ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_minimizer_keeps_non_reverting_assertion_failure(prj: _, cmd: _) {
    // The failed soft assertion is followed by a revert that `x == 0` also hits, so the zero
    // candidate fails with the same reason without failing the assertion.
    prj.add_test(
        "SymbolicMinimizeSoftAssert.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicMinimizeSoftAssert is Test {
    /// forge-config: default.assertions_revert = false
    function checkSoftAssert(uint256 x) public pure {
        vm.assertTrue(x != 7);
        require(x != 7 && x != 0);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_test("checkSoftAssert")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicMinimizeSoftAssert.t.sol:SymbolicMinimizeSoftAssert
[FAIL: EvmError: Revert; counterexample: 		[SENDER] [SENDER] calldata=0x6bab43b10000000000000000000000000000000000000000000000000000000000000007 args=[7]] checkSoftAssert(uint256) ([METRICS])
...
"#]]);
}

#[forgetest_init]
fn symbolic_minimizes_echidna_address_array_duplicate_fixture(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicMinimizeAddressArrayDuplicate.t.sol",
        r#"
library AddressArrayUtilsBug {
    function hasDuplicate(address[] memory xs) internal pure returns (bool) {
        for (uint256 i = 0; i < xs.length; i++) {
            for (uint256 j = i + 1; j < xs.length; j++) {
                if (xs[i] == xs[j]) return true;
            }
        }
        return false;
    }
}

contract SymbolicMinimizeAddressArrayDuplicate {
    /// forge-config: default.symbolic.array_lengths = [6]
    function checkNoDuplicate(address[] memory xs) public pure {
        assert(!AddressArrayUtilsBug.hasDuplicate(xs));
    }
}
"#,
    );

    let output = forge_stdout(&mut cmd, symbolic_test_json("checkNoDuplicate"), false);

    let result = json_test_result(&output, "checkNoDuplicate(address[])");
    let symbolic = &result["symbolic"];
    assert_eq!(symbolic["status"], "fail_counterexample");
    assert_eq!(result["counterexample_artifacts"].as_array().unwrap().len(), 2);
    assert!(symbolic["minimization"]["accepted"].as_u64().unwrap() > 0);
    assert_eq!(symbolic["minimization"]["original_calldata_bytes"], 260);
    assert_eq!(symbolic["minimization"]["minimized_calldata_bytes"], 132);

    let original = read_artifact_ref(&symbolic["minimization"]["original"]);
    let minimized = read_artifact(symbolic);
    assert_eq!(original["replay"]["status"], "confirmed");
    assert_eq!(minimized["replay"]["status"], "confirmed");
    assert_ne!(original["calls"][0]["calldata"], minimized["calls"][0]["calldata"]);
    assert_eq!(
        minimized["calls"][0]["args"],
        "[0x0000000000000000000000000000000000000000, 0x0000000000000000000000000000000000000000]"
    );

    assert_symbolic(cmd.forge_fuse().args([
        "test",
        "--replay-symbolic-artifact",
        symbolic["artifact"]["path"].as_str().unwrap(),
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicMinimizeAddressArrayDuplicate.t.sol:SymbolicMinimizeAddressArrayDuplicate
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=0x788be8fd0000000000000000000000000000000000000000000000000000000000000020000000000000000000000000000000000000000000000000000000000000000200000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000 args=[[0x0000000000000000000000000000000000000000, 0x0000000000000000000000000000000000000000]]] checkNoDuplicate(address[]) ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_json_schema_reports_replay_skip(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicJsonReplaySkip.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicJsonReplaySkip is Test {
    function checkReplaySkip(uint256 x) public {
        uint256 startedAt = vm.unixTime();
        vm.sleep(500);
        vm.skip(vm.unixTime() >= startedAt + 250, "replay slept");
        assert(x != 42);
    }
}
"#,
    );

    let output = forge_stdout(&mut cmd, symbolic_test_json("checkReplaySkip"), true);

    let result = json_test_result(&output, "checkReplaySkip(uint256)");
    assert_eq!(result["status"], "Skipped");
    assert_eq!(result["reason"], "replay slept");
    assert!(result["counterexample"].is_null());

    let symbolic = &result["symbolic"];
    assert_eq!(symbolic["status"], "incomplete");
    assert_eq!(symbolic["incomplete"]["kind"], "error");
    assert_eq!(symbolic["replay"]["required"], true);
    assert_eq!(symbolic["replay"]["status"], "skipped");
    assert!(
        symbolic["replay"]["reason"].as_str().unwrap().contains("vm.skip during concrete replay")
    );
    assert_eq!(symbolic["counterexample"]["args"], "42");
    assert!(symbolic["artifact"].is_null());
}

#[forgetest_init]
fn symbolic_json_schema_reports_incomplete(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicJsonIncomplete.t.sol",
        r#"
contract SymbolicJsonIncomplete {
    function checkWidth(uint8 x) public pure {
        uint256 acc;
        if ((x & 0x01) != 0) acc += 1; else acc += 2;
        if ((x & 0x02) != 0) acc += 4; else acc += 8;
        assert(acc != 0);
    }
}
"#,
    );

    let output = forge_stdout(
        &mut cmd,
        ["test", "--symbolic", "--json", "--symbolic-width", "1", "--match-test", "checkWidth"],
        false,
    );

    let result = json_test_result(&output, "checkWidth(uint8)");
    let symbolic = &result["symbolic"];
    assert_eq!(symbolic["status"], "incomplete");
    assert_eq!(symbolic["incomplete"]["kind"], "stuck");
    assert!(symbolic["incomplete"]["reason"].as_str().unwrap().contains("path limit"));
    assert_eq!(symbolic["bounds"]["max_paths"], 1);
    assert_eq!(symbolic["replay"]["status"], "not_required");
    assert!(symbolic["counterexample"].is_null());
}

#[forgetest_init]
fn symbolic_finds_wrapping_arithmetic_riddle_counterexample(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicRiddle.t.sol",
        r#"
contract SymbolicRiddle {
    function check_riddle(uint256 x) external pure {
        uint256 msgSender = uint160(0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38);

        unchecked {
            require(x * x < msgSender);
        }

        require(x > msgSender);
        require(x & 0x800 != 0);
        require(x & 0x10000 == 0);

        assert(false);
    }

    // The query shares `add(a, b)` through a solver helper definition, which the model echoes
    // without a literal value; the model parser must not give it the next variable's value.
    function check_shared_subterm_model(uint256 a, uint256 b) external pure {
        uint256 r;
        assembly {
            r := add(mod(0, add(a, b)), sub(iszero(a), b))
        }
        require(a != 0);
        assert(r != type(uint256).max - 244);
    }
}
"#,
    );

    let stdout =
        assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicRiddle")))
            .failure()
            .stdout_eq(str![[r#"
...
Ran 2 tests for test/SymbolicRiddle.t.sol:SymbolicRiddle
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] check_riddle(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] check_shared_subterm_model(uint256,uint256) ([METRICS])
Suite result: FAILED. 0 passed; 2 failed; 0 skipped; [ELAPSED]
...
"#]])
            .get_output()
            .stdout_lossy();

    assert!(!stdout.contains("unsupported symbolic execution feature"), "{stdout}");
}

#[forgetest_init]
fn symbolic_requires_successful_path(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicEmptyDomain.t.sol",
        r#"
import "forge-std/Test.sol";

contract Handler {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function assumeNot5(uint256 x) external pure {
        vm.assume(x != 5);
    }

    function skipBelow5(uint256 x) external {
        vm.skip(x < 5);
    }
}

contract SymbolicEmptyDomain is Test {
    Handler handler = new Handler();

    function checkConstantAssumption() public {
        vm.assume(false);
    }

    function checkContradictoryAssumptions(uint256 x) public {
        vm.assume(x > 10);
        vm.assume(x < 5);
    }

    function checkRejectedAndReverted(bool reject) public {
        if (reject) vm.assume(false);
        revert();
    }

    function checkSomeAccepted(bool accept) public {
        vm.assume(accept);
        assert(accept);
    }

    function checkSkipped() public {
        vm.skip(true);
    }

    function checkSkippedWithReason() public {
        vm.skip(true, "not today");
    }

    // A failing path is reported even when every other path skips.
    function checkSkippedUnlessFails(uint256 x) public {
        if (x == 5) assert(false);
        vm.skip(true);
    }

    // Revert data that only looks like a skip is a revert, as in Forge, even when another path
    // skips.
    function checkFakeSkip(bool b) public {
        vm.skip(b);
        bytes memory data = "FOUNDRY::SKIP";
        assembly {
            revert(add(data, 32), mload(data))
        }
    }

    // A caught skip that the test rethrows skips the test.
    function checkRethrownSkip() public {
        try vm.skip(true) {}
        catch (bytes memory data) {
            assembly {
                revert(add(data, 32), mload(data))
            }
        }
    }

    function checkSkipOrRevert(bool b) public {
        require(b);
        vm.skip(true);
    }

    // A skip checked once no path succeeds skips the test, after an infeasible one.
    function checkSkipAfterInfeasibleSkip(uint256 x) public {
        vm.assume(x < 10);
        vm.skip(x >= 10);
        vm.skip(x < 10);
    }

    // A skip on an infeasible branch does not skip the test.
    function checkInfeasibleSkip(uint256 x) public {
        vm.assume(x < 5);
        vm.skip(x >= 5);
        vm.assume(false);
    }

    // A rejected `vm.assume` reverts only the callee, which the caller catches.
    function checkAssumeCaught(uint256 x) public {
        try handler.assumeNot5(x) {} catch {}
        assert(x != 5);
    }

    // `vm.skip` below the test level is an error.
    function checkSkipNested(uint256 x) public {
        handler.skipBelow5(x);
    }

    // A caught test-level `vm.skip` continues the test.
    function checkSkipCaught(uint256 x) public {
        try vm.skip(x < 5) {} catch {}
        assert(x >= 5);
    }

    // The rejected branch of a repeated assumption is infeasible: it neither fails nor passes.
    function checkCaughtRepeatedAssumption(uint256 x) public {
        vm.assume(x != 5);
        try vm.assume(x != 5) { vm.assume(false); } catch { assert(false); }
    }

    // An infeasible caught rejection never runs, so it cannot make the proof incomplete.
    function checkInfeasibleCaughtRejection(uint256 x) public {
        vm.assume(x != 5);
        try vm.assume(x != 5) {} catch {
            vm.assertEq(uint256(1), uint256(2));
        }
    }

    // The allocation makes the cheatcode input offset symbolic.
    function checkAssumeAfterSymbolicAlloc(uint8 n) public {
        new bytes(n);
        vm.assume(n != 37);
        assert(n != 37);
    }

    function checkSkipAfterSymbolicAlloc(uint8 n) public {
        new bytes(n);
        vm.skip(n == 37);
        assert(n != 37);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicEmptyDomain")))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 19 tests for test/SymbolicEmptyDomain.t.sol:SymbolicEmptyDomain
[PASS] checkAssumeAfterSymbolicAlloc(uint8) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkAssumeCaught(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): no successful symbolic paths] checkCaughtRepeatedAssumption(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): no successful symbolic paths] checkConstantAssumption() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): no successful symbolic paths] checkContradictoryAssumptions(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (RevertAll): all symbolic paths reverted] checkFakeSkip(bool) ([METRICS])
[PASS] checkInfeasibleCaughtRejection(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): no successful symbolic paths] checkInfeasibleSkip(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (RevertAll): all symbolic paths reverted] checkRejectedAndReverted(bool) ([METRICS])
[SKIP] checkRethrownSkip() ([METRICS])
[SKIP] checkSkipAfterInfeasibleSkip(uint256) ([METRICS])
[PASS] checkSkipAfterSymbolicAlloc(uint8) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSkipCaught(uint256) ([METRICS])
[FAIL: vm.skip: `skip` can only be used at test level; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSkipNested(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (RevertAll): all symbolic paths reverted] checkSkipOrRevert(bool) ([METRICS])
[SKIP] checkSkipped() ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSkippedUnlessFails(uint256) ([METRICS])
[SKIP: not today] checkSkippedWithReason() ([METRICS])
[PASS] checkSomeAccepted(bool) ([METRICS])
...
"#]]);
}

// Native inline `array_lengths` config sizes `bytes`, `string`, and array inputs.
#[forgetest_init]
fn symbolic_uses_native_inline_array_lengths(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicBytes.t.sol",
        r#"
contract SymbolicBytes {
    /// forge-config: default.symbolic.array_lengths = [3]
    function checkBytes(bytes memory data) public pure {
        if (data[1] == 0x42) {
            assert(false);
        }
    }
}
"#,
    );
    prj.add_test(
        "SymbolicString.t.sol",
        r#"
contract SymbolicString {
    /// forge-config: default.symbolic.array_lengths = [3]
    function checkString(string memory value) public pure {
        bytes memory data = bytes(value);
        if (data[0] == bytes1(uint8(0x41))) {
            assert(false);
        }
    }
}
"#,
    );
    prj.add_test(
        "SymbolicNativeArrayLengths.t.sol",
        r#"
contract SymbolicNativeArrayLengths {
    /// forge-config: default.symbolic.array_lengths = [3]
    function checkArray(uint256[] memory values) public pure {
        assert(values.length == 3);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_test("^check(Bytes|String|Array)\\(")))
        .failure()
        .stdout_eq(
            str![[r#"
...
Ran 1 test for test/SymbolicBytes.t.sol:SymbolicBytes
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkBytes(bytes) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicString.t.sol:SymbolicString
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkString(string) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicNativeArrayLengths.t.sol:SymbolicNativeArrayLengths
[PASS] checkArray(uint256[]) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]
            .unordered(),
        );
}

#[forgetest_init]
fn symbolic_handles_array_assertions_from_symbolic_memory(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicArrayAssertions.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicArrayAssertions is Test {
    function checkArrayCopy(uint256[] memory values) public pure {
        uint256[] memory copy = new uint256[](values.length);
        for (uint256 i; i < values.length; ++i) copy[i] = values[i];
        assertEq(values, copy);
    }

    function checkCorruptedArrayCopy(uint256[] memory values) public pure {
        uint256[] memory copy = new uint256[](values.length);
        for (uint256 i; i < values.length; ++i) copy[i] = values[i];
        if (copy.length != 0) copy[0] ^= 1;
        assertEq(values, copy);
    }

    function checkBoolAndAddressArrays(bool flag, address account) public pure {
        bool[] memory flags = new bool[](1);
        flags[0] = flag;
        bool[] memory flipped = new bool[](1);
        flipped[0] = !flag;
        assertEq(flags, flags);
        assertEq(flags, flags, "flags");
        assertNotEq(flags, flipped);
        assertNotEq(flags, flipped, "flags");

        address[] memory accounts = new address[](1);
        accounts[0] = account;
        assertEq(accounts, accounts);
        assertEq(accounts, accounts, "accounts");

        uint256[] memory values = new uint256[](1);
        values[0] = uint160(account);
        assertEq(values, values, "values");
    }

    function checkAddressArrayWitness(address account) public pure {
        address[] memory accounts = new address[](1);
        accounts[0] = account;
        address[] memory other = new address[](1);
        other[0] = address(7);
        assertNotEq(accounts, other, "accounts");
    }

    function checkMalformedMessageOffset(uint256 value) public view {
        bytes4 selector = bytes4(keccak256("assertEq(uint256[],uint256[],string)"));
        bool success;
        assembly {
            mstore(0x80, selector)
            mstore(0x84, 0x60)
            mstore(0xa4, 0x60)
            mstore(0xc4, 0xffffffffffffff6c)
            mstore(0xe4, 1)
            mstore(0x104, value)
            success := staticcall(gas(), 0x7109709ECfa91a80626fF3989D68f67F5b1DD12D, 0x80, 0xa4, 0, 0)
        }
        assertTrue(success);
    }

    function checkConcretePointerWithSymbolicSize(bool padded) public view {
        assembly {
            mstore(0x80, shl(224, 0x975d5a12))
            mstore(0x84, 0x40)
            mstore(0xa4, 0x60)
            mstore(0xc4, 0)
            mstore(0xe4, 0)
            let size := add(0x84, shl(5, padded))
            if iszero(staticcall(gas(), 0x7109709ECfa91a80626fF3989D68f67F5b1DD12D, 0x80, size, 0, 0)) {
                revert(0, 0)
            }
        }
    }

    function checkArrayCallResultTracksInputSize(bool complete, uint256 value) public view {
        bool success;
        assembly {
            mstore(0x80, shl(224, 0x975d5a12))
            mstore(0x84, 0x40)
            mstore(0xa4, 0x80)
            mstore(0xc4, 1)
            mstore(0xe4, value)
            mstore(0x104, 1)
            mstore(0x124, value)
            let size := add(4, mul(0xc0, complete))
            success := staticcall(gas(), 0x7109709ECfa91a80626fF3989D68f67F5b1DD12D, 0x80, size, 0, 0)
        }
        assertTrue(success);
    }

    function checkNoncanonicalArrayEncoding(bool shifted) public view {
        bool success;
        assembly {
            let start := add(0x80, shl(5, shifted))
            mstore(start, shl(224, 0x975d5a12))
            mstore(add(start, 4), 0x60)
            mstore(add(start, 0x24), 0x60)
            mstore(add(start, 0x64), 1)
            mstore(add(start, 0x84), 7)
            success := staticcall(gas(), 0x7109709ECfa91a80626fF3989D68f67F5b1DD12D, start, 0xa4, 0, 0)
        }
        assertTrue(success);
    }

    function checkZeroLengthMcopy(uint256 dest, uint256 size) public view {
        vm.assume(size <= 2 && (size == 0 || dest <= 0x100));
        uint256 byteAtZero;
        assembly {
            mstore8(0, 0xaa)
            mstore8(0x20, 0xbb)
            mcopy(dest, 0x1f, size)
            byteAtZero := byte(0, mload(0))
        }
        assert(size != 0 || byteAtZero == 0xaa);
    }
}
"#,
    );

    let args = [
        "test",
        "--symbolic",
        "--symbolic-max-paths",
        "20",
        "--symbolic-max-solver-queries",
        "50",
        "--symbolic-max-depth",
        "5000",
        "--symbolic-timeout",
        "1",
    ];
    assert_symbolic(
        cmd.args(args)
            .args(["--symbolic-array-lengths", "1"])
            .args(["--match-test", "^checkArrayCopy\\("]),
    )
    .success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicArrayAssertions.t.sol:SymbolicArrayAssertions
[PASS] checkArrayCopy(uint256[]) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);

    assert_symbolic(
        cmd.forge_fuse()
            .args(args)
            .args(["--symbolic-array-lengths", "1"])
            .args(["--match-test", "^checkCorruptedArrayCopy\\("]),
    )
    .failure()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicArrayAssertions.t.sol:SymbolicArrayAssertions
[FAIL: assertion failed: [0] != [1]; counterexample: 		[SENDER] [SENDER] calldata=0x0ec64af5000000000000000000000000000000000000000000000000000000000000002000000000000000000000000000000000000000000000000000000000000000010000000000000000000000000000000000000000000000000000000000000000 args=[[0]]] checkCorruptedArrayCopy(uint256[]) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);

    assert_symbolic(
        cmd.forge_fuse().args(args).args(["--match-test", "^check(BoolAndAddressArrays|AddressArrayWitness)\\("]),
    )
    .failure()
    .stdout_eq(str![[r#"
...
Ran 2 tests for test/SymbolicArrayAssertions.t.sol:SymbolicArrayAssertions
[FAIL: accounts: [0x0000000000000000000000000000000000000007] == [0x0000000000000000000000000000000000000007]; counterexample: 		[SENDER] [SENDER] calldata=0x865adbee0000000000000000000000000000000000000000000000000000000000000007 args=[0x0000000000000000000000000000000000000007]] checkAddressArrayWitness(address) ([METRICS])
[PASS] checkBoolAndAddressArrays(bool,address) ([METRICS])
Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);

    assert_symbolic(cmd.forge_fuse().args(args).args(["--match-test", "^checkMalformedMessageOffset\\("]))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicArrayAssertions.t.sol:SymbolicArrayAssertions
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: short symbolic array assertion CALL] checkMalformedMessageOffset(uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);

    assert_symbolic(
        cmd.forge_fuse()
            .args(args)
            .args(["--match-test", "^checkConcretePointerWithSymbolicSize\\("]),
    )
    .success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicArrayAssertions.t.sol:SymbolicArrayAssertions
[PASS] checkConcretePointerWithSymbolicSize(bool) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);

    assert_symbolic(
        cmd.forge_fuse()
            .args(args)
            .args(["--match-test", "^checkArrayCallResultTracksInputSize\\("]),
    )
    .failure()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicArrayAssertions.t.sol:SymbolicArrayAssertions
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic array assertion CALL input size] checkArrayCallResultTracksInputSize(bool,uint256) ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);

    let output = cmd
        .forge_fuse()
        .args(args)
        .args(["--json", "--match-test", "^checkNoncanonicalArrayEncoding\\("])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    assert_pass(&output, "checkNoncanonicalArrayEncoding(bool)", false);

    let output = cmd
        .forge_fuse()
        .args(args)
        .args(["--json", "--match-test", "^checkZeroLengthMcopy\\("])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    assert_pass(&output, "checkZeroLengthMcopy(uint256,uint256)", false);
}

// `vm.assertEq` and `assertNotEq` compare `bytes` with symbolic contents byte by byte, and strings
// for equality only: Forge decodes strings lossily, so different bytes can be equal strings.
#[forgetest_init]
fn symbolic_handles_bytes_assertions_from_symbolic_memory(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicBytesAssertions.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicBytesAssertions is Test {
    function checkBytesMismatch(uint256 x) public pure {
        vm.assertEq(abi.encode(x), abi.encode(uint256(7)));
    }

    function checkBytesSame(uint256 x) public pure {
        vm.assertEq(abi.encode(x), abi.encode(x));
    }

    function checkBytesNotEq(uint256 x) public pure {
        unchecked {
            vm.assertNotEq(abi.encode(x), abi.encode(x + 1));
        }
    }

    function checkPackedNotEq(bytes1 b) public pure {
        vm.assertNotEq(abi.encodePacked(b), hex"07");
    }

    function checkStdBytesEq(uint256 x) public pure {
        assertEq(abi.encode(x), abi.encode(uint256(7)), "words");
    }

    function checkStringEq(bytes1 b) public pure {
        vm.assertEq(string(abi.encodePacked(b)), "a");
    }

    function checkStringNotEq(bytes1 b) public pure {
        vm.assertNotEq(string(abi.encodePacked(b)), "a");
    }

    // A length that is not fixed on the path cannot be compared byte by byte.
    function checkSymbolicLength(uint8 n) public view {
        bytes4 selector = bytes4(keccak256("assertEq(bytes,bytes)"));
        assembly {
            let p := mload(0x40)
            mstore(p, selector)
            mstore(add(p, 0x04), 0x40)
            mstore(add(p, 0x24), 0x60)
            mstore(add(p, 0x44), and(n, 1))
            mstore(add(p, 0x64), 0)
            mstore(add(p, 0x84), 0)
            if iszero(staticcall(gas(), 0x7109709ECfa91a80626fF3989D68f67F5b1DD12D, p, 0xa4, 0, 0)) {
                revert(0, 0)
            }
        }
    }

    // An offset that puts a length word past the end of the address space is rejected before the
    // length is read.
    function checkOverflowingOffset(bytes1 b) public view {
        bytes4 selector = bytes4(keccak256("assertEq(bytes,bytes)"));
        assembly {
            let p := mload(0x40)
            mstore(p, selector)
            mstore(add(p, 0x04), sub(0xffffffffffffffff, add(p, 4)))
            mstore(add(p, 0x24), 0x40)
            mstore(add(p, 0x44), 1)
            mstore(add(p, 0x64), b)
            if iszero(staticcall(gas(), 0x7109709ECfa91a80626fF3989D68f67F5b1DD12D, p, 0x84, 0, 0)) {
                revert(0, 0)
            }
        }
    }

    // Different bytes that decode to the same lossy string are equal to Forge, so the symbolic
    // failure does not replay.
    function checkLossyStringEq(bytes1 b) public pure {
        bytes memory left = hex"ff";
        bytes memory right = hex"fe";
        vm.assertEq(string(left), string(right), string(abi.encodePacked(b)));
    }

    // With soft assertions a symbolic string comparison would set the fail slot where Forge does
    // not, so it stays unsupported.
    /// forge-config: default.assertions_revert = false
    function checkSoftStringEq(bytes1 b) public view {
        bytes memory right = hex"ff";
        vm.assertEq(string(abi.encodePacked(b)), string(right));
        vm.assume(vm.load(address(vm), bytes32("failed")) == 0);
        assert(b == 0xff);
    }

    // An argument that ends past the call input is rejected, as Forge's decoder rejects it.
    function checkTruncatedInput(bytes1 b) public view {
        bytes4 selector = bytes4(keccak256("assertEq(bytes,bytes)"));
        assembly {
            let p := mload(0x40)
            mstore(p, selector)
            mstore(add(p, 0x04), 0x40)
            mstore(add(p, 0x24), 0x80)
            mstore(add(p, 0x44), 1)
            mstore(add(p, 0x64), b)
            mstore(add(p, 0x84), 0x20)
            if iszero(staticcall(gas(), 0x7109709ECfa91a80626fF3989D68f67F5b1DD12D, p, 0xa4, 0, 0)) {
                revert(0, 0)
            }
        }
    }

    function checkInvalidUtf8() public pure {
        bytes memory left = hex"ff";
        bytes memory right = hex"fe";
        vm.assertEq(string(left), string(right));
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicBytesAssertions")))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 13 tests for test/SymbolicBytesAssertions.t.sol:SymbolicBytesAssertions
[FAIL: assertion failed: 0x0000000000000000000000000000000000000000000000000000000000000000 != 0x0000000000000000000000000000000000000000000000000000000000000007; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkBytesMismatch(uint256) ([METRICS])
[PASS] checkBytesNotEq(uint256) ([METRICS])
[PASS] checkBytesSame(uint256) ([METRICS])
[PASS] checkInvalidUtf8() ([METRICS])
[FAIL: incomplete symbolic execution (Error): symbolic counterexample did not replay] checkLossyStringEq(bytes1) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.assertEq/assertNotEq bytes arguments] checkOverflowingOffset(bytes1) ([METRICS])
[FAIL: assertion failed: 0x07 == 0x07; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkPackedNotEq(bytes1) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic memory read] checkSoftStringEq(bytes1) ([METRICS])
[FAIL: words: 0x0000000000000000000000000000000000000000000000000000000000000000 != 0x0000000000000000000000000000000000000000000000000000000000000007; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkStdBytesEq(uint256) ([METRICS])
[FAIL: assertion failed:  != a; counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkStringEq(bytes1) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic memory read] checkStringNotEq(bytes1) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.assertEq/assertNotEq bytes arguments] checkSymbolicLength(uint8) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.assertEq/assertNotEq bytes arguments] checkTruncatedInput(bytes1) ([METRICS])
Suite result: FAILED. 3 passed; 10 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_uses_legacy_halmos_array_lengths(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicHalmosLengths.t.sol",
        r#"
contract SymbolicHalmosLengths {
    struct Order {
        uint256 id;
        bytes data;
        bytes[] parts;
    }

    /// @custom:halmos --array-lengths 3
    function checkArray(uint256[] memory values) public pure {
        assert(values.length == 3);
    }

    /// @custom:halmos --loop 5
    ///                --array-lengths 3
    function checkContinuedLine(uint256[] memory values) public pure {
        assert(values.length == 3);
    }

    /**
     * @custom:halmos --loop 5
     * Fixes the length.
     *     --array-lengths 3
     * @dev Runs do not use
     * --array-lengths 2
     */
    function checkContinuedLineInBlock(uint256[] memory values) public pure {
        assert(values.length == 3);
    }

    /// @custom:halmos --array-lengths items=2,items[1]=3
    function checkNamedElement(bytes[] memory items) public pure {
        assert(items.length == 2 && items[1].length == 3);
    }

    /// @custom:halmos --array-lengths p=1,p[0]=1,p_0=1,p_0[0]=3
    function checkUnderscoreName(bytes[][] memory p, bytes[] memory p_0) public pure {
        assert(p[0][0].length != 3 && p_0[0].length == 3);
    }

    /// @custom:halmos --array-lengths order.data=3,order.parts=2,order.parts[1]=5
    function checkStructMember(Order memory order) public pure {
        assert(order.data.length == 3);
        assert(order.parts.length == 2 && order.parts[1].length == 5);
    }

    /// @custom:halmos --array-lengths [0]=4
    function checkUnnamedElement(bytes[1] memory) public pure {
        bytes[1] memory data = abi.decode(msg.data[4:], (bytes[1]));
        assert(data[0].length == 4);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicHalmosLengths")))
        .success()
        .stdout_eq(str![[r#"
...
Ran 7 tests for test/SymbolicHalmosLengths.t.sol:SymbolicHalmosLengths
[PASS] checkArray(uint256[]) ([METRICS])
[PASS] checkContinuedLine(uint256[]) ([METRICS])
[PASS] checkContinuedLineInBlock(uint256[]) ([METRICS])
[PASS] checkNamedElement(bytes[]) ([METRICS])
[PASS] checkStructMember((uint256,bytes,bytes[])) ([METRICS])
[PASS] checkUnderscoreName(bytes[][],bytes[]) ([METRICS])
[PASS] checkUnnamedElement(bytes[1]) ([METRICS])
Suite result: ok. 7 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// A native limit wins over the Halmos flag for the same limit.
#[forgetest_init]
fn symbolic_native_limits_override_halmos_limits(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicNativeLimits.t.sol",
        r#"
contract SymbolicNativeLimits {
    /// @custom:halmos --width 1
    /// forge-config: default.symbolic.max_paths = 100
    function checkPaths(uint256 x) public pure {
        if (x > 7) assert(x != 7);
    }

    /// @custom:halmos --depth 10
    /// forge-config: default.symbolic.max_depth = 10000
    function checkDepth(uint256 x) public pure {
        assert(x == x);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicNativeLimits"))).success().stdout_eq(str![
        [r#"
...
[PASS] checkDepth(uint256) ([METRICS])
[PASS] checkPaths(uint256) ([METRICS])
...
"#]
    ]);
}

// `forge test` takes these variables as flags. Every command, `forge test` included, also finds
// them in the configuration, where they must not fail.
#[forgetest_init]
fn symbolic_environment_variables(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicEnvironment.t.sol",
        r#"
contract SymbolicEnvironment {
    function checkLengths(uint256[] memory first, uint256[] memory second) public pure {
        assert(first.length == 2 && second.length == 4);
    }
}
"#,
    );

    cmd.env("FOUNDRY_SYMBOLIC", "true");
    cmd.env("FOUNDRY_SYMBOLIC_ARRAY_LENGTHS", "2,4");
    assert_symbolic(cmd.args(["test", "--match-contract", "SymbolicEnvironment"]))
        .success()
        .stdout_eq(str![[r#"
...
[PASS] checkLengths(uint256[],uint256[]) ([METRICS])
...
"#]]);

    cmd.forge_fuse().env("FOUNDRY_SYMBOLIC", "true");
    cmd.env("FOUNDRY_SYMBOLIC_ARRAY_LENGTHS", "3");
    cmd.env("FOUNDRY_SYMBOLIC_DEFAULT_ARRAY_LENGTHS", "0,1");
    cmd.env("FOUNDRY_SYMBOLIC_DEFAULT_BYTES_LENGTHS", "65");
    cmd.env("FOUNDRY_SYMBOLIC_SOLVER_PORTFOLIO", "yices,z3");
    cmd.env("FOUNDRY_SYMBOLIC_FRONTIER_IDS", "1,2");
    cmd.env("FOUNDRY_SYMBOLIC_FRONTIER_PCS", "7");
    cmd.env("FOUNDRY_SYMBOLIC_FRONTIER_SELECTORS", "0x26121ff0");
    let config = cmd.config().symbolic;
    assert!(!config.enabled);
    assert_eq!(config.array_lengths, [3]);
    assert_eq!(config.default_array_lengths, [0, 1]);
    assert_eq!(config.default_bytes_lengths, [65]);
    assert_eq!(config.solver_portfolio, ["yices", "z3"]);
    assert_eq!(config.frontier_ids, [1, 2]);
    assert_eq!(config.frontier_pcs, [7]);
    assert_eq!(config.frontier_selectors, ["0x26121ff0"]);

    cmd.forge_fuse().env("FOUNDRY_SYMBOLIC_ARRAY_LENGTHS", "2,x");
    cmd.arg("build").assert_failure().stderr_eq(str![[r#"
Error: failed to extract foundry config:
foundry config error: invalid digit found in string for setting `symbolic.array_lengths`

"#]]);
}

#[forgetest_init]
fn symbolic_warns_about_unknown_inline_config_keys(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicUnknownKeys.t.sol",
        r#"
/// forge-config: default.symbolic.loops = 5
contract SymbolicUnknownKeys {
    /// Checks one length only.
    /// forge-config: default.symbolic.array-length = [3]
    /// forge-config: default.symbolic.max-paths = 100
    function checkArray(uint256[] memory values) public pure {
        assert(values.length <= 2);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicUnknownKeys")))
        .success()
        .stderr_eq(str![[r#"
Warning: Found unknown `loops` config key in section `symbolic` defined in test/SymbolicUnknownKeys.t.sol:4:1.
Warning: Found unknown `array_length` config key in section `symbolic` defined in test/SymbolicUnknownKeys.t.sol:7:5.
...
"#]]);
}

// A length key that sets no length, such as a misspelled name, leaves a proof about the default
// length.
#[forgetest_init]
fn symbolic_warns_about_unused_length_keys(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.symbolic.dynamic_lengths.insert("shared".to_string(), vec![1]);
    });
    prj.add_test(
        "SymbolicUnusedLengths.t.sol",
        r#"
interface Svm {
    function createCalldata(string calldata name) external returns (bytes memory);
}

contract LengthTarget {
    uint256 length;

    function push(bytes calldata memo) external {
        length = memo.length;
        assert(length == 3);
    }
}

contract SymbolicUnusedLengths {
    LengthTarget target = new LengthTarget();

    /// forge-config: default.symbolic.dynamic_lengths = { dta = [3] }
    function checkMisspelled(bytes memory data) public pure {
        assert(data.length == 2);
    }

    /// @custom:halmos --array-lengths items=1,items[1]=3,amount=4
    function checkOutOfRange(bytes[] memory items, uint256 amount) public pure {
        assert(items.length == 1 && amount == amount);
    }

    /// forge-config: default.symbolic.dynamic_lengths = { memo = [3] }
    function checkCreatedCalldata() public {
        bytes memory data = Svm(0xF3993A62377BCd56AE39D773740A5390411E8BC9).createCalldata("LengthTarget");
        (bool ok,) = address(target).call(data);
        assert(ok || data.length < 4 || bytes4(data) != LengthTarget.push.selector);
    }
}
"#,
    );
    prj.add_test(
        "SymbolicUnusedInvariantLengths.t.sol",
        r#"
import "forge-std/Test.sol";

contract MemoHandler {
    uint256 public length;

    function set(bytes calldata memo) external {
        length = memo.length;
    }
}

contract SymbolicUnusedInvariantLengths is Test {
    MemoHandler handler;

    function setUp() public {
        handler = new MemoHandler();
        targetContract(address(handler));
        targetSender(address(this));
    }

    /// forge-config: default.invariant.runs = 1
    /// forge-config: default.invariant.depth = 1
    /// forge-config: default.symbolic.invariant_depth = 1
    /// forge-config: default.symbolic.dynamic_lengths = { memo = [1], mmo = [3] }
    function invariant_lengthIsBounded() public view {
        assertTrue(handler.length() < 1000);
    }
}
"#,
    );

    cmd.args(symbolic_contract("SymbolicUnused.*Lengths")).assert_success().stderr_eq(
        str![[r#"
Warning: `symbolic.dynamic_lengths` key `amount` of `checkOutOfRange(bytes[],uint256)` matches no dynamic input and has no effect
Warning: `symbolic.dynamic_lengths` key `dta` of `checkMisspelled(bytes)` matches no dynamic input and has no effect
Warning: `symbolic.dynamic_lengths` key `items[1]` of `checkOutOfRange(bytes[],uint256)` matches no dynamic input and has no effect
Warning: `symbolic.dynamic_lengths` key `mmo` of `invariant_lengthIsBounded()` matches no dynamic input and has no effect
Warning: symbolic execution covered some `bytes`, `string` or array values only at length 2 in the following test(s); to cover other lengths, set `symbolic.dynamic_lengths` for one input or `symbolic.default_bytes_lengths` and `symbolic.default_array_lengths` for all, and pass a length to `svm.createBytes` and `svm.createString`:
  checkMisspelled(bytes)
  checkOutOfRange(bytes[],uint256)

"#]]
        .unordered(),
    );
}

// Dynamic calldata shapes: nested structs and shorter variants with positional inner lengths.
#[forgetest_init]
fn symbolic_dynamic_input_shapes(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicNestedStruct.t.sol",
        r#"
contract SymbolicNestedStruct {
    struct Payload {
        uint256[] values;
        bytes note;
    }

    /// forge-config: default.symbolic.array_lengths = [2, 3]
    function checkStruct(Payload memory payload) public pure {
        assert(payload.values.length == 2);
        assert(payload.note.length == 3);
    }
}
"#,
    );

    prj.add_test(
        "SymbolicMixedLengthSets.t.sol",
        r#"
contract SymbolicMixedLengthSets {
    /// forge-config: default.symbolic.default_array_lengths = [1, 2]
    /// forge-config: default.symbolic.array_lengths = [4, 4]
    function checkBatch(bytes[] memory items) public pure {
        assert(items.length == 1 || items.length == 2);
        for (uint256 i; i < items.length; i++) {
            assert(items[i].length == 4);
        }
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_test("^(checkStruct|checkBatch)\\("))).success().stdout_eq(
        str![[r#"
...
Ran 1 test for test/SymbolicMixedLengthSets.t.sol:SymbolicMixedLengthSets
[PASS] checkBatch(bytes[]) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test for test/SymbolicNestedStruct.t.sol:SymbolicNestedStruct
[PASS] checkStruct((uint256[],bytes)) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]
        .unordered(),
    );
}

// A pass that covered a `bytes`, `string` or array value only at the built-in length says so.
#[forgetest_init]
fn symbolic_warns_about_default_lengths(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicDefaultLengths.t.sol",
        r#"
interface Svm {
    function createBytes(string calldata name) external returns (bytes memory);
}

contract SymbolicDefaultLengths {
    Svm constant svm = Svm(0xF3993A62377BCd56AE39D773740A5390411E8BC9);

    function checkArray(uint256[] calldata values) external pure {
        assert(values.length == 2);
    }

    function checkBytes(bytes calldata data) external pure {
        assert(data.length == 2);
    }

    function checkCreatedBytes() external {
        assert(svm.createBytes("data").length == 2);
    }

    /// forge-config: default.symbolic.default_bytes_lengths = [2, 3]
    function checkConfiguredBytes(bytes calldata data) external pure {
        assert(data.length < 4);
    }

    /// forge-config: default.symbolic.default_dynamic_length = 65
    function checkConfiguredDefault(bytes calldata signature) external pure {
        assert(signature.length == 65);
    }

    function checkFailure(bytes calldata data) external pure {
        assert(data.length != 2);
    }

    function checkWord(uint256 value) external pure {
        assert(value == value);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicDefaultLengths")))
        .failure()
        .stderr_eq(str![[r#"
Warning: symbolic execution covered some `bytes`, `string` or array values only at length 2 in the following test(s); to cover other lengths, set `symbolic.dynamic_lengths` for one input or `symbolic.default_bytes_lengths` and `symbolic.default_array_lengths` for all, and pass a length to `svm.createBytes` and `svm.createString`:
  checkArray(uint256[])
  checkBytes(bytes)
  checkCreatedBytes()
Warning: Counterexample artifact: [..]
Warning: Counterexample artifact: [..]

"#]]);

    // An invariant whose campaign passes gets no warning if its symbolic run is incomplete, here
    // for lack of target senders.
    prj.add_test(
        "SymbolicDefaultInvariantLengths.t.sol",
        r#"
import "forge-std/Test.sol";

contract MemoHandler {
    uint256 public length;
    address sender;

    function set(bytes calldata memo) external {
        length = memo.length;
        sender = msg.sender;
    }
}

abstract contract DefaultInvariantLengths is Test {
    MemoHandler handler;

    function setUp() public virtual {
        handler = new MemoHandler();
        targetContract(address(handler));
    }
}

/// forge-config: default.invariant.runs = 1
/// forge-config: default.invariant.depth = 1
/// forge-config: default.symbolic.invariant_depth = 1
contract SymbolicDefaultInvariantLengths is DefaultInvariantLengths {
    function setUp() public override {
        super.setUp();
        targetSender(address(this));
    }

    function invariant_complete() public view {
        assertTrue(handler.length() < 1000);
    }
}

/// forge-config: default.invariant.runs = 1
/// forge-config: default.invariant.depth = 1
/// forge-config: default.symbolic.invariant_depth = 1
contract SymbolicDefaultInvariantLengthsIncomplete is DefaultInvariantLengths {
    function invariant_incomplete() public view {
        assertTrue(handler.length() < 1000);
    }
}
"#,
    );

    cmd.forge_fuse()
        .args(symbolic_contract("SymbolicDefaultInvariantLengths"))
        .assert_success()
        .stderr_eq(str![[r#"
Warning: symbolic execution covered some `bytes`, `string` or array values only at length 2 in the following test(s); to cover other lengths, set `symbolic.dynamic_lengths` for one input or `symbolic.default_bytes_lengths` and `symbolic.default_array_lengths` for all, and pass a length to `svm.createBytes` and `svm.createString`:
  invariant_complete()
Warning: invariant_incomplete() is not proven: symbolic invariant execution requires explicit target senders

"#]].unordered());
}

#[forgetest_init]
fn symbolic_depth_limit_drops_only_the_path(prj: _, cmd: _) {
    prj.update_config(|config| config.symbolic.max_depth = 2_000);
    prj.add_test(
        "SymbolicDepthLimitPaths.t.sol",
        r#"
contract LongLoop {
    uint256 public value;

    function spin() public pure {
        for (uint256 i; i < 1_000; ++i) {}
    }

    function set(uint256 x) external {
        if (x == 1) spin();
        value = x;
    }
}

contract SymbolicDepthLimitPaths {
    LongLoop internal loop;

    function setUp() public {
        loop = new LongLoop();
    }

    function checkLongPath(uint256 x) external pure {
        if (x == 1) {
            for (uint256 i; i < 1_000; ++i) {}
        }
        assert(x != 7);
    }

    function checkLongCall(uint256 x) external {
        loop.set(x);
        assert(loop.value() != 7);
    }

    function checkSafeSiblings(uint256 x) external {
        loop.set(x);
        assert(loop.value() == x);
    }

    function checkOnlyLongPaths(uint256 x) external view {
        loop.spin();
        assert(x != 7);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicDepthLimitPaths")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 4 tests for test/SymbolicDepthLimitPaths.t.sol:SymbolicDepthLimitPaths
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkLongCall(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkLongPath(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): symbolic depth limit exceeded (2000)] checkOnlyLongPaths(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): symbolic depth limit exceeded (2000)] checkSafeSiblings(uint256) ([METRICS])
Suite result: FAILED. 0 passed; 4 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_unsupported_step_drops_only_the_path(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicUnsupportedStep.t.sol",
        r#"
interface Vm {
    function getEvmVersion() external pure returns (string memory);
}

contract Vault {
    Vm internal constant VM = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    uint256 public value;

    function set(uint256 x) external {
        if (x != 1) value = x;
        else VM.getEvmVersion();
    }
}

contract SymbolicUnsupportedStep {
    Vm internal constant VM = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    Vault internal vault;

    function setUp() public {
        vault = new Vault();
    }

    function checkUnsupportedPath(uint256 x) external pure {
        if (x == 1) VM.getEvmVersion();
        assert(x != 7);
    }

    function checkUnsupportedCall(uint256 x) external {
        vault.set(x);
        assert(vault.value() != 7);
    }

    function checkSafeSiblings(uint256 x) external {
        vault.set(x);
        assert(vault.value() == x);
    }

    function checkOnlyUnsupportedPaths(uint256 x) external pure {
        VM.getEvmVersion();
        assert(x != 7);
    }
}

/// forge-config: default.invariant.runs = 1
/// forge-config: default.invariant.depth = 1
/// forge-config: default.symbolic.invariant_depth = 1
contract SymbolicUnsupportedStepInvariant {
    Vault internal vault;

    function setUp() public {
        vault = new Vault();
    }

    function targetSenders() public view returns (address[] memory senders) {
        senders = new address[](1);
        senders[0] = address(this);
    }

    function invariant_first() public view {
        assert(vault.value() ^ 0x5a5a5a5a5a5a5a5a != 0x123456789abcdef0);
    }

    function invariant_second() public view {
        assert(vault.value() ^ 0x5a5a5a5a5a5a5a5a != 0xfedcba9876543210);
    }

    function invariant_true() public view {
        assert(vault.value() < 100 || vault.value() >= 100);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicUnsupportedStep$"))).failure().stdout_eq(
        str![[r#"
...
Ran 4 tests for test/SymbolicUnsupportedStep.t.sol:SymbolicUnsupportedStep
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.getEvmVersion not modeled] checkOnlyUnsupportedPaths(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic vm.getEvmVersion not modeled] checkSafeSiblings(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[7]] checkUnsupportedCall(uint256) ([METRICS])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] calldata=[..] args=[7]] checkUnsupportedPath(uint256) ([METRICS])
Suite result: FAILED. 0 passed; 4 failed; 0 skipped; [ELAPSED]
...
"#]],
    );

    cmd.forge_fuse();
    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicUnsupportedStepInvariant")))
        .failure()
        .stdout_eq(str![[r#"
...
[FAIL: panic: assertion failed (0x01)]
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=set(uint256) [ARGS]
 invariant_first() ([METRICS])
[FAIL: panic: assertion failed (0x01)]
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=set(uint256) [ARGS]
 invariant_second() ([METRICS])
[PASS] invariant_true() ([METRICS])
...
"#]])
        .stderr_eq(str![[r#"
...
Warning: invariant_true() is not proven: unsupported symbolic execution feature: symbolic vm.getEvmVersion not modeled

"#]]);
}

#[forgetest_init]
fn symbolic_reports_calldata_variant_width_exhaustion(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicVariantLimit.t.sol",
        r#"
contract SymbolicVariantLimit {
    /// forge-config: default.symbolic.width = 2
    /// forge-config: default.symbolic.default_array_lengths = [1, 2]
    /// forge-config: default.symbolic.default_bytes_lengths = [1, 2]
    function checkVariants(bytes[] memory items) public pure {
        items;
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_test("checkVariants")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicVariantLimit.t.sol:SymbolicVariantLimit
[FAIL: incomplete symbolic execution (Stuck): symbolic calldata variant limit exceeded (2)] checkVariants(bytes[]) ([METRICS])
...
"#]]);
}

#[forgetest_init]
fn symbolic_selfdestruct_cancun_self_beneficiary_halts(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicSelfdestructCancun.t.sol",
        r#"
import "forge-std/Test.sol";

/// forge-config: default.evm_version = "cancun"

contract SelfdestructTarget {
    function die(address payable beneficiary) external {
        selfdestruct(beneficiary);
    }
}

contract SymbolicSelfdestructCancun is Test {
    function checkSelfdestructCancun(uint256) public {
        selfdestruct(payable(address(this)));

        assert(false);
    }

    // The target is created in this transaction, so SELFDESTRUCT takes the legacy path. The
    // beneficiary may already hold ETH, so its balance is not modeled for a symbolic address.
    function checkSelfdestructSymbolicBeneficiary(address payable beneficiary) public {
        SelfdestructTarget target = new SelfdestructTarget();
        vm.deal(address(target), 7);
        target.die(beneficiary);

        assert(beneficiary.balance == 7);
    }
}
"#,
    );

    let stdout = assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicSelfdestructCancun")))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 2 tests for test/SymbolicSelfdestructCancun.t.sol:SymbolicSelfdestructCancun
[PASS] checkSelfdestructCancun(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic SELFDESTRUCT beneficiary] checkSelfdestructSymbolicBeneficiary(address) ([METRICS])
Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]])
    .get_output()
    .stdout_lossy();

    assert!(!stdout.contains("SELFDESTRUCT/EIP-6780 not modeled"), "{stdout}");
}
#[forgetest_init]
fn symbolic_invariant_finds_single_step_counterexample(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicInvariantSingle.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicCounterTarget {
    uint256 public value;

    function set(uint256 x) external {
        if (x == 7) {
            value = 11;
        }
    }
}

contract SymbolicInvariantSingle is Test {
    SymbolicCounterTarget target;

    function setUp() public {
        target = new SymbolicCounterTarget();
        targetContract(address(target));
    }

    function invariant_counterNeverEleven() public view {
        assert(target.value() != 11);
    }
}
"#,
    );

    let output = assert_symbolic(cmd.args(symbolic_test("invariant_counterNeverEleven")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicInvariantSingle.t.sol:SymbolicInvariantSingle
[FAIL: panic: assertion failed (0x01)]
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=set(uint256) args=[7]
 invariant_counterNeverEleven() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]])
        .get_output()
        .clone();
    let stdout = output.stdout_lossy();
    let stderr = output.stderr_lossy();

    assert!(stderr.contains("Counterexample artifact:"), "{stderr}");
    assert!(stderr.contains("cache/symbolic/"), "{stderr}");
    assert!(!stdout.contains("No contracts to fuzz"), "{stdout}");
}

#[forgetest_init]
fn symbolic_json_reports_sequence_counterexample_artifact(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicInvariantSequenceArtifact.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicArtifactTarget {
    uint256 public value;

    function set(uint256 x) external {
        if (x == 7) {
            value = 11;
        }
    }
}

contract SymbolicInvariantSequenceArtifact is Test {
    SymbolicArtifactTarget target;

    function setUp() public {
        target = new SymbolicArtifactTarget();
        targetContract(address(target));
    }

    function invariant_counterNeverEleven() public view {
        assert(target.value() != 11);
    }
}
"#,
    );

    let output = forge_stdout(&mut cmd, symbolic_test_json("invariant_counterNeverEleven"), false);

    let result = json_test_result(&output, "invariant_counterNeverEleven()");
    let failures = result["invariant_failures"].as_array().expect("invariant failures");
    let failure = failures.first().expect("invariant failure");
    assert_eq!(failure["artifact"]["schema"], "foundry:symbolic.counterexample@v1");
    let minimization = &failure["minimization"];
    assert_eq!(failure["artifact"], minimization["minimized"]);
    assert_eq!(minimization["original_sequence_len"], 1);
    assert_eq!(minimization["minimized_sequence_len"], 1);
    assert_eq!(minimization["accepted"], 0);
    assert_eq!(minimization["original_calldata_bytes"], minimization["minimized_calldata_bytes"]);
    let artifacts = result["counterexample_artifacts"].as_array().unwrap();
    assert_eq!(artifacts.len(), 2);
    assert_eq!(artifacts[0], failure["artifact"]);
    assert_eq!(artifacts[1], minimization["original"]);
    let artifact_path = failure["artifact"]["path"].as_str().unwrap().to_string();

    let original = read_artifact_ref(&minimization["original"]);
    assert_eq!(original["replay"]["status"], "confirmed");
    assert_eq!(original["calls"].as_array().unwrap().len(), 1);
    let artifact = read_artifact_ref(&failure["artifact"]);
    assert_eq!(artifact["schema_version"], 1);
    assert_eq!(artifact["schema"], "foundry:symbolic.counterexample@v1");
    assert_eq!(artifact["kind"], "sequence");
    assert_eq!(artifact["test"]["test"], "invariant_counterNeverEleven()");
    assert_eq!(artifact["replay"]["status"], "confirmed");
    assert_eq!(artifact["calls"].as_array().unwrap().len(), 1);
    assert_eq!(artifact["calls"][0]["function_name"], "set");
    assert_eq!(artifact["calls"][0]["args"], "7");

    assert_symbolic(cmd.forge_fuse().args(["test", "--replay-symbolic-artifact", &artifact_path]))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicInvariantSequenceArtifact.t.sol:SymbolicInvariantSequenceArtifact
[FAIL: panic: assertion failed (0x01)]
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=set(uint256) args=[7]
 invariant_counterNeverEleven() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_emits_stateful_solidity_regression(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicRegressionSequence.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicRegressionSequenceTarget {
    uint256 public value;

    function set(uint256 x) external {
        // The origin of each call is its sender.
        if (x == 7 && tx.origin == msg.sender) {
            value = 11;
        }
    }
}

contract SymbolicRegressionSequence is Test {
    SymbolicRegressionSequenceTarget target;

    function setUp() public {
        target = new SymbolicRegressionSequenceTarget();
        targetContract(address(target));
        targetSender(address(0xBEEF));
    }

    function invariant_counterNeverEleven() public view {
        require(msg.sender == 0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38, "unexpected invariant sender");
        assert(target.value() != 11);
    }
}
"#,
    );

    let output = cmd
        .args([
            "test",
            "--symbolic",
            "--emit-regression",
            "--match-test",
            "invariant_counterNeverEleven",
        ])
        .assert_failure()
        .get_output()
        .clone();
    let stderr = output.stderr_lossy();
    assert!(stderr.contains("Regression test:"), "{stderr}");

    let regression = prj.root().join(
        "test/regressions/SymbolicRegressionSequence_invariant_counterNeverEleven_SymbolicRegression.t.sol",
    );
    assert!(regression.exists(), "missing regression {}", regression.display());

    cmd.forge_fuse()
        .args(["test", "--json", "--match-test", "test_regression_invariant_counterNeverEleven_symbolic"])
        .assert_json_stdout_with_status(
            false,
            str![[r#"
{
  "test/regressions/SymbolicRegressionSequence_invariant_counterNeverEleven_SymbolicRegression.t.sol:SymbolicRegressionSequence_invariant_counterNeverEleven_SymbolicRegression": {
    "test_results": {
      "test_regression_invariant_counterNeverEleven_symbolic()": {
        "status": "Failure",
        "reason": "panic: assertion failed (0x01)",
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
fn symbolic_emits_stateful_regression_with_after_invariant(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicRegressionAfterInvariant.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicRegressionAfterInvariantTarget {
    uint256 public value;

    function set(uint256 x) external {
        if (x == 7) {
            value = 1;
        }
    }
}

contract SymbolicRegressionAfterInvariant is Test {
    SymbolicRegressionAfterInvariantTarget target;

    function setUp() public {
        target = new SymbolicRegressionAfterInvariantTarget();
        targetContract(address(target));
    }

    function invariant_ok() public view {
        require(msg.sender == 0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38, "unexpected invariant sender");
    }

    function afterInvariant() public view {
        require(msg.sender == 0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38, "unexpected afterInvariant sender");
        require(target.value() != 1, "afterInvariant failure");
    }
}
"#,
    );

    let output = cmd
        .args([
            "test",
            "--symbolic",
            "--emit-regression",
            "--match-test",
            "invariant_ok",
            "--symbolic-invariant-depth",
            "1",
        ])
        .assert_failure()
        .get_output()
        .clone();
    let stderr = output.stderr_lossy();
    assert!(stderr.contains("Regression test:"), "{stderr}");

    let regression = prj.root().join(
        "test/regressions/SymbolicRegressionAfterInvariant_invariant_ok_SymbolicRegression.t.sol",
    );
    assert!(regression.exists(), "missing regression {}", regression.display());
    let generated = std::fs::read_to_string(&regression)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", regression.display()));
    assert!(generated.contains(r#"hex"93969ddf""#), "{generated}");

    cmd.forge_fuse()
        .args(["test", "--json", "--match-test", "test_regression_invariant_ok_symbolic"])
        .assert_json_stdout_with_status(
            false,
            str![[r#"
{
  "test/regressions/SymbolicRegressionAfterInvariant_invariant_ok_SymbolicRegression.t.sol:SymbolicRegressionAfterInvariant_invariant_ok_SymbolicRegression": {
    "test_results": {
      "test_regression_invariant_ok_symbolic()": {
        "status": "Failure",
        "reason": "afterInvariant failure",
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
fn symbolic_emits_regression_with_setup_storage(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.runs = 0);

    prj.add_test(
        "StorageRegression.t.sol",
        r#"
import "forge-std/Test.sol";

interface StorageVm {
    function setArbitraryStorage(address target) external;
    function setArbitraryStorage(address target, bool overwrite) external;
    function copyStorage(address from, address to) external;
}

contract RegressionStore {
    uint256 public value;
    uint256 public zero;

    constructor(uint256 initial) {
        value = initial;
        zero = initial;
    }
}

contract StorageRegressionTarget {
    RegressionStore source;
    RegressionStore store;
    bool public hit;

    constructor(RegressionStore source_, RegressionStore store_) {
        source = source_;
        store = store_;
    }

    function useStore() external {
        require(store.value() == 42 && store.zero() == 0);
        require(source.value() == 42 && source.zero() == 0);
        hit = true;
    }
}

abstract contract StorageRegressionBase is Test {
    StorageRegressionTarget target;

    function initTarget(RegressionStore source, RegressionStore store) internal {
        target = new StorageRegressionTarget(source, store);
        targetContract(address(target));
    }

    function invariant_notHit() public view {
        require(!target.hit(), "hit");
    }
}

contract DirectStorageRegression is StorageRegressionBase {
    function setUp() public {
        RegressionStore store = new RegressionStore(0);
        StorageVm(address(vm)).setArbitraryStorage(address(store));
        initTarget(store, store);
    }
}

contract CopiedStorageRegression is StorageRegressionBase {
    function setUp() public {
        RegressionStore source = new RegressionStore(0);
        RegressionStore copy = new RegressionStore(0);
        StorageVm(address(vm)).setArbitraryStorage(address(source));
        StorageVm(address(vm)).copyStorage(address(source), address(copy));
        initTarget(source, copy);
    }
}

contract OverwriteStorageRegression is StorageRegressionBase {
    function setUp() public {
        RegressionStore store = new RegressionStore(1);
        StorageVm(address(vm)).setArbitraryStorage(address(store), true);
        initTarget(store, store);
    }
}
"#,
    );

    cmd.args([
        "test",
        "--symbolic",
        "--emit-regression",
        "--match-test",
        "invariant_notHit",
        "--symbolic-invariant-depth",
        "1",
    ])
    .assert_failure();

    cmd.forge_fuse()
        .args(["test", "--json", "--match-test", "test_regression_invariant_notHit_symbolic"])
        .assert_json_stdout_with_status(
            false,
            str![[r#"
{
  "test/regressions/DirectStorageRegression_invariant_notHit_SymbolicRegression.t.sol:DirectStorageRegression_invariant_notHit_SymbolicRegression": {
    "test_results": {
      "test_regression_invariant_notHit_symbolic()": {
        "status": "Failure",
        "reason": "hit",
        "...": "{...}"
      }
    },
    "...": "{...}"
  },
  "test/regressions/CopiedStorageRegression_invariant_notHit_SymbolicRegression.t.sol:CopiedStorageRegression_invariant_notHit_SymbolicRegression": {
    "test_results": {
      "test_regression_invariant_notHit_symbolic()": {
        "status": "Failure",
        "reason": "hit",
        "...": "{...}"
      }
    },
    "...": "{...}"
  },
  "test/regressions/OverwriteStorageRegression_invariant_notHit_SymbolicRegression.t.sol:OverwriteStorageRegression_invariant_notHit_SymbolicRegression": {
    "test_results": {
      "test_regression_invariant_notHit_symbolic()": {
        "status": "Failure",
        "reason": "hit",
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
fn symbolic_emits_handler_assertion_regression(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.fail_on_revert = false;
        config.invariant.runs = 0;
    });
    prj.add_test(
        "SymbolicRegressionHandler.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicRegressionHandlerTarget {
    uint256 sink;

    function boom(uint256 x) external {
        sink = x;
        if (x == 7) {
            assert(false);
        }
    }
}

contract SymbolicRegressionHandler is Test {
    SymbolicRegressionHandlerTarget target;

    function setUp() public {
        target = new SymbolicRegressionHandlerTarget();
        targetContract(address(target));
    }

    function invariant_ok() public pure {}
}
"#,
    );

    let output = cmd
        .args([
            "test",
            "--symbolic",
            "--emit-regression",
            "--match-test",
            "invariant_ok",
            "--symbolic-invariant-depth",
            "1",
        ])
        .assert_failure()
        .get_output()
        .clone();
    let stdout = output.stdout_lossy();
    let stderr = output.stderr_lossy();
    assert!(stdout.contains("Assertion Tests: 1 assertion bug(s) found"), "{stdout}");
    assert!(stderr.contains("Regression test:"), "{stderr}");

    let regression = prj
        .root()
        .join("test/regressions/SymbolicRegressionHandler_invariant_ok_SymbolicRegression.t.sol");
    assert!(regression.exists(), "missing regression {}", regression.display());
    let generated = std::fs::read_to_string(&regression)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", regression.display()));
    assert!(generated.contains("true);"), "{generated}");

    assert_regression_fails(&mut cmd, "test_regression_invariant_ok_symbolic");
}

#[forgetest_init]
fn symbolic_emits_multiple_handler_assertion_regressions(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.fail_on_revert = false;
        // The symbolic run finds one of the bugs. The fixture leads the campaign to the other.
        config.invariant.runs = 4;
    });
    prj.add_test(
        "SymbolicRegressionMultipleHandlers.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicRegressionMultipleHandlersFirst {
    uint256 sink;

    function boomFirst(uint256 x) external {
        sink = x;
        if (x == 7) {
            assert(false);
        }
    }
}

contract SymbolicRegressionMultipleHandlersSecond {
    uint256 sink;

    function boomSecond(uint256 x) external {
        sink = x;
        if (x == 11) {
            assert(false);
        }
    }
}

contract SymbolicRegressionMultipleHandlers is Test {
    SymbolicRegressionMultipleHandlersFirst first;
    SymbolicRegressionMultipleHandlersSecond second;
    uint256[] public fixture_x = [7, 11];

    function setUp() public {
        first = new SymbolicRegressionMultipleHandlersFirst();
        second = new SymbolicRegressionMultipleHandlersSecond();
        targetContract(address(first));
        targetContract(address(second));
    }

    function invariant_ok() public pure {}
}
"#,
    );

    let output = cmd
        .args([
            "test",
            "--symbolic",
            "--emit-regression",
            "--match-test",
            "invariant_ok",
            "--symbolic-invariant-depth",
            "1",
        ])
        .assert_failure()
        .get_output()
        .clone();
    let stdout = output.stdout_lossy();
    let stderr = output.stderr_lossy();
    assert!(stdout.contains("Assertion Tests: 2 assertion bug(s) found"), "{stdout}");
    assert_eq!(stderr.matches("Regression test:").count(), 2, "{stderr}");

    let regressions_dir = prj.root().join("test/regressions");
    let regressions = std::fs::read_dir(&regressions_dir)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", regressions_dir.display()))
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "sol"))
        .collect::<Vec<_>>();
    assert_eq!(regressions.len(), 2, "{regressions:?}");
    assert!(
        regressions.iter().any(|path| path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .contains("_handler_")),
        "{regressions:?}"
    );
}

#[forgetest_init]
fn symbolic_emit_regression_stale_file_preserves_json_output(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicRegressionStaleJson.t.sol",
        r#"
contract SymbolicRegressionStaleJson {
    function checkStaleJson(uint256 x) public pure {
        assert(x != 42);
    }
}
"#,
    );

    cmd.args(["test", "--symbolic", "--emit-regression", "--match-test", "checkStaleJson"])
        .assert_failure();

    let regression = prj.root().join(
        "test/regressions/SymbolicRegressionStaleJson_checkStaleJson_SymbolicRegression.t.sol",
    );
    let mut generated = std::fs::read_to_string(&regression)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", regression.display()));
    generated = generated.replacen("UNLICENSED", "MIT", 1);
    std::fs::write(&regression, generated)
        .unwrap_or_else(|err| panic!("failed to write {}: {err}", regression.display()));

    let output = cmd
        .forge_fuse()
        .args([
            "test",
            "--symbolic",
            "--emit-regression",
            "--json",
            "--match-test",
            "checkStaleJson",
        ])
        .assert_failure()
        .get_output()
        .clone();
    let stdout = output.stdout.clone();
    let stderr = output.stderr_lossy();
    assert!(stderr.contains("already exists; skipping"), "{stderr}");

    let result = json_test_result(&stdout, "checkStaleJson(uint256)");
    assert!(result.get("symbolic_regressions").is_none(), "{result}");
}

#[forgetest_init]
fn symbolic_regression_contract_runs_only_generated_tests(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicRegressionCollection.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicRegressionCollectionTarget {
    uint256 public value;

    function set(uint256 x) external {
        if (x == 7) {
            value = 11;
        }
    }
}

contract SymbolicRegressionCollection is Test {
    SymbolicRegressionCollectionTarget target;

    function setUp() public {
        target = new SymbolicRegressionCollectionTarget();
        targetContract(address(target));
    }

    function invariant_counterNeverEleven() public view {
        assert(target.value() != 11);
    }
}
"#,
    );

    cmd.args([
        "test",
        "--symbolic",
        "--emit-regression",
        "--match-test",
        "invariant_counterNeverEleven",
        "--symbolic-invariant-depth",
        "1",
    ])
    .assert_failure();

    let stdout = cmd
        .forge_fuse()
        .args([
            "test",
            "--match-contract",
            "SymbolicRegressionCollection_invariant_counterNeverEleven_SymbolicRegression",
        ])
        .assert_failure()
        .get_output()
        .stdout_lossy();
    assert!(stdout.contains("Ran 1 test"), "{stdout}");
    assert!(stdout.contains("test_regression_invariant_counterNeverEleven_symbolic()"), "{stdout}");
    assert!(!stdout.contains(" invariant_counterNeverEleven()"), "{stdout}");
}

#[forgetest_init]
fn symbolic_emit_regression_rejects_explicit_output_collision(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicRegressionCollisionFile.t.sol",
        r#"
contract SymbolicRegressionCollisionFileFirst {
    function checkFirst(uint256 x) public pure {
        assert(x != 42);
    }
}

contract SymbolicRegressionCollisionFileSecond {
    function checkSecond(uint256 x) public pure {
        assert(x != 11);
    }
}
"#,
    );

    let collision_path = prj.root().join("test/onlyone.sol");
    let stderr = cmd
        .args([
            "test",
            "--symbolic",
            "--emit-regression",
            "--regression-out",
            "test/onlyone.sol",
            "--regression-overwrite",
            "--match-test",
            "check(First|Second)",
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();
    assert!(stderr.contains("multiple symbolic regressions resolve to"), "{stderr}");
    assert!(stderr.contains("checkFirst(uint256)"), "{stderr}");
    assert!(stderr.contains("checkSecond(uint256)"), "{stderr}");
    assert!(!collision_path.exists(), "unexpected collision file {}", collision_path.display());
}

#[forgetest_init]
fn symbolic_emit_regression_rejects_default_path_collision(prj: _, cmd: _) {
    let test_dir = prj.root().join("test");
    std::fs::create_dir_all(test_dir.join("a")).unwrap();
    std::fs::create_dir_all(test_dir.join("b")).unwrap();
    std::fs::write(
        test_dir.join("a/SameName.t.sol"),
        r#"
contract SameName {
    function checkSame(uint256 x) public pure {
        assert(x != 42);
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        test_dir.join("b/SameName.t.sol"),
        r#"
contract SameName {
    function checkSame(uint256 x) public pure {
        assert(x != 11);
    }
}
"#,
    )
    .unwrap();

    let collision_path =
        prj.root().join("test/regressions/SameName_checkSame_SymbolicRegression.t.sol");
    let stderr = cmd
        .args(["test", "--symbolic", "--emit-regression", "--match-test", "checkSame"])
        .assert_failure()
        .get_output()
        .stderr_lossy();
    assert!(stderr.contains("multiple symbolic regressions resolve to"), "{stderr}");
    assert!(stderr.contains("test/a/SameName.t.sol:SameName::checkSame(uint256)"), "{stderr}");
    assert!(stderr.contains("test/b/SameName.t.sol:SameName::checkSame(uint256)"), "{stderr}");
    assert!(!collision_path.exists(), "unexpected collision file {}", collision_path.display());
}

#[forgetest_init]
fn symbolic_json_reports_minimized_sequence_counterexample(prj: _, cmd: _) {
    // `check_interval = 0` makes the symbolic engine check the invariant only at the terminal
    // depth, so the symbolic sequence budget is kept at two calls to stay within `max_paths`.
    prj.add_test(
        "SymbolicInvariantSequenceMinimize.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicSequenceMinTarget {
    bool primed;
    bool fired;

    function prime(uint256 x) external {
        if (x > 40) {
            primed = true;
        }
    }

    function fire(uint256 y) external {
        if (y > 100) {
            fired = true;
        }
    }

    function broken() external view returns (bool) {
        return primed && fired;
    }
}

contract SymbolicInvariantSequenceMinimize is Test {
    SymbolicSequenceMinTarget target;
    uint256[] public fixture_x = [1000];
    uint256[] public fixture_y = [5000];

    function setUp() public {
        target = new SymbolicSequenceMinTarget();
        bytes4[] memory selectors = new bytes4[](2);
        selectors[0] = SymbolicSequenceMinTarget.prime.selector;
        selectors[1] = SymbolicSequenceMinTarget.fire.selector;
        targetSelector(FuzzSelector({addr: address(target), selectors: selectors}));
    }

    /// forge-config: default.symbolic.invariant_depth = 2
    /// forge-config: default.invariant.runs = 1
    /// forge-config: default.invariant.depth = 20
    /// forge-config: default.invariant.check_interval = 0
    /// forge-config: default.invariant.shrink_run_limit = 5000
    function invariant_targetNeverBroken() public view {
        assertEq(target.broken(), false);
    }
}
"#,
    );

    let output = forge_stdout(
        &mut cmd,
        [
            "test",
            "--symbolic",
            "--json",
            "--match-test",
            "invariant_targetNeverBroken",
            "--fuzz-seed",
            "1",
        ],
        false,
    );

    let result = json_test_result(&output, "invariant_targetNeverBroken()");
    let failures = result["invariant_failures"].as_array().expect("invariant failures");
    let failure = failures.first().expect("invariant failure");
    let minimization = &failure["minimization"];
    assert_eq!(failure["artifact"], minimization["minimized"]);
    assert_eq!(minimization["original_sequence_len"], 2);
    assert_eq!(minimization["minimized_sequence_len"], 2);
    assert_eq!(minimization["original_calldata_bytes"], minimization["minimized_calldata_bytes"]);
    let artifacts = result["counterexample_artifacts"].as_array().unwrap();
    assert_eq!(artifacts.len(), 2);
    assert!(artifacts.contains(&failure["artifact"]));
    assert!(artifacts.contains(&minimization["original"]));

    let original = read_artifact_ref(&minimization["original"]);
    let minimized = read_artifact_ref(&minimization["minimized"]);
    assert_eq!(original["replay"]["status"], "confirmed");
    assert_eq!(minimized["replay"]["status"], "confirmed");
    assert_eq!(original["calls"].as_array().unwrap().len(), 2);
    assert_eq!(minimized["calls"].as_array().unwrap().len(), 2);
    if minimization["accepted"].as_u64().unwrap() == 0 {
        assert_eq!(original["calls"], minimized["calls"]);
    } else {
        assert_ne!(original["calls"], minimized["calls"]);
    }

    let calls = minimized["calls"].as_array().unwrap();
    let prime = calls.iter().find(|call| call["function_name"] == "prime").unwrap();
    let fire = calls.iter().find(|call| call["function_name"] == "fire").unwrap();
    assert_eq!(prime["args"], "41");
    assert_eq!(fire["args"], "101");

    assert_symbolic_witness(cmd.forge_fuse().args([
        "test",
        "--replay-symbolic-artifact",
        minimization["minimized"]["path"].as_str().unwrap(),
    ]))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicInvariantSequenceMinimize.t.sol:SymbolicInvariantSequenceMinimize
[FAIL: assertion failed: true != false]
	[Sequence] (original: 2, shrunk: 2)
		[SENDER] [SENDER] calldata=prime(uint256) [ARGS]
		[SENDER] [SENDER] calldata=fire(uint256) [ARGS]
 invariant_targetNeverBroken() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_seed_corpus_persists_non_failing_fuzz_input(prj: _, cmd: _) {
    prj.update_config(|config| {
        // Entries mutated more often than this can be evicted, and there are only 256 runs.
        config.fuzz.corpus.corpus_min_mutations = 256;
    });
    prj.add_test(
        "SymbolicFuzzCorpusSeed.t.sol",
        r#"
contract SymbolicFuzzCorpusSeed {
    function testHybridFindsBug(uint256 x, uint256 y) public pure {
        unchecked {
            if (x * 7 != 1) return;
        }
        if (y != 0) return;
        assert(y == 0);
    }
}
"#,
    );

    cmd.forge_fuse()
        .args([
            "test",
            "--match-test",
            "testHybridFindsBug",
            "--symbolic-seed-corpus",
            "--fuzz-corpus-dir",
            "fuzz_corpus",
        ])
        .assert_success();

    let corpus_dir = prj
        .root()
        .join("fuzz_corpus")
        .join("SymbolicFuzzCorpusSeed")
        .join("testHybridFindsBug")
        .join("worker0")
        .join("corpus");
    let mut entries = std::fs::read_dir(&corpus_dir)
        .unwrap_or_else(|err| panic!("failed to read corpus dir {}: {err}", corpus_dir.display()))
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    entries.sort_by_key(|entry| entry.path());
    let expected_selector = &keccak256(b"testHybridFindsBug(uint256,uint256)")[..4];
    let expected_x = "6db6db6db6db6db6db6db6db6db6db6db6db6db6db6db6db6db6db6db6db6db7";
    let expected_y = format!("{:064x}", 0);
    let expected_x_decimal =
        "49625181101706940895816136432294817651401421999560241731196107431962769845687";
    let mut found_symbolic_seed = false;
    for entry in &entries {
        let corpus: Value = serde_json::from_slice(&std::fs::read(entry.path()).unwrap()).unwrap();
        assert_eq!(corpus.as_array().unwrap().len(), 1);
        let calldata = corpus[0]["calldata"].as_str().expect("seed calldata");
        assert_eq!(&hex::decode(&calldata[2..10]).unwrap(), expected_selector);
        if calldata[10..74] == *expected_x && calldata[74..138] == expected_y {
            found_symbolic_seed = true;
        } else {
            std::fs::remove_file(entry.path()).unwrap();
        }
    }
    assert!(found_symbolic_seed);

    prj.add_test(
        "SymbolicFuzzCorpusSeed.t.sol",
        r#"
contract SymbolicFuzzCorpusSeed {
    function testHybridFindsBug(uint256 x, uint256 y) public pure {
        unchecked {
            if (x * 7 != 1) return;
        }
        if (y == 0) return;
        assert(false);
    }

    function checkHybridFindsBug(uint256 x, uint256 y) public pure {
        unchecked {
            if (x * 7 != 1) return;
        }
        if (y != 0) return;
        assert(y == 0);
    }
}
"#,
    );

    cmd.forge_fuse()
        .args(["test", "--match-test", "testHybridFindsBug", "--threads", "1", "--fuzz-runs", "8"])
        .assert_success();

    assert_symbolic(cmd.forge_fuse().args(symbolic_test("checkHybridFindsBug")))
        .success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicFuzzCorpusSeed.t.sol:SymbolicFuzzCorpusSeed
[PASS] checkHybridFindsBug(uint256,uint256) ([METRICS])
...
"#]]);

    let stdout = cmd
        .forge_fuse()
        .args([
            "test",
            "--match-test",
            "testHybridFindsBug",
            "--fuzz-corpus-dir",
            "fuzz_corpus",
            "--threads",
            "1",
            "--fuzz-corpus-random-sequence-weight",
            "0",
            "--fuzz-mutation-weight-splice",
            "0",
            "--fuzz-mutation-weight-repeat",
            "0",
            "--fuzz-mutation-weight-interleave",
            "0",
            "--fuzz-mutation-weight-prefix",
            "0",
            "--fuzz-mutation-weight-suffix",
            "0",
            "--fuzz-mutation-weight-abi",
            "1",
            "--fuzz-mutation-weight-cmp",
            "0",
            "--fuzz-runs",
            "256",
        ])
        .assert_failure()
        .get_output()
        .stdout_lossy();

    assert!(stdout.contains(expected_x_decimal), "{stdout}");
}

#[forgetest_init]
fn symbolic_seed_corpus_reports_failing_fuzz_input(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicFuzzCorpusFailure.t.sol",
        r#"
contract SymbolicFuzzCorpusFailure {
    function testFuzz_rareFailure(uint256 x) public pure {
        unchecked {
            assert(x * 7 != 1);
        }
    }
}
"#,
    );

    cmd.args([
        "test",
        "--match-test",
        "testFuzz_rareFailure",
        "--symbolic-seed-corpus",
        "--fuzz-corpus-dir",
        "fuzz_corpus",
    ])
    .assert_failure()
    .stdout_eq(str![[r#"
...
[FAIL: panic: assertion failed (0x01); counterexample: calldata=0x[..] args=[49625181101706940895816136432294817651401421999560241731196107431962769845687 [4.962e76]]] testFuzz_rareFailure(uint256) (runs: [..], [AVG_GAS])
...
"#]]);

    // The failure is still replayed first, although the symbolic run now finds another one.
    let source = prj.root().join("test/SymbolicFuzzCorpusFailure.t.sol");
    let code = std::fs::read_to_string(&source).unwrap();
    std::fs::write(&source, code.replace("unchecked {", "assert(x != 1000);\n        unchecked {"))
        .unwrap();
    cmd.assert_failure().stdout_eq(str![[r#"
...
[FAIL: panic: assertion failed (0x01); counterexample: calldata=0x[..] args=[49625181101706940895816136432294817651401421999560241731196107431962769845687 [4.962e76]]] testFuzz_rareFailure(uint256) (runs: [..], [AVG_GAS])
...
"#]]);

    // So is an input file.
    let input = prj.root().join("input.json");
    std::fs::rename(
        prj.root().join("cache/fuzz/failures/SymbolicFuzzCorpusFailure/testFuzz_rareFailure"),
        &input,
    )
    .unwrap();
    cmd.arg("--fuzz-input-file").arg(&input).assert_failure().stdout_eq(str![[r#"
...
[FAIL: panic: assertion failed (0x01); counterexample: calldata=0x[..] args=[49625181101706940895816136432294817651401421999560241731196107431962769845687 [4.962e76]]] testFuzz_rareFailure(uint256) (runs: [..], [AVG_GAS])
...
"#]]);
}

// A failure that a frontier search confirms is reported, however few inputs the fuzz run tries.
#[forgetest_init]
fn symbolic_fuzz_frontiers_report_failing_input(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicFuzzFrontierFailure.t.sol",
        r#"
contract SymbolicFuzzFrontierFailure {
    function testFuzz_rareFailure(uint256 x) public pure {
        unchecked {
            assert(x * 7 - 1 >= 1);
        }
    }
}
"#,
    );

    let test =
        ["test", "--match-test", "testFuzz_rareFailure", "--fuzz-frontier-dir", "fuzz_frontiers"];
    cmd.args(test).args(["--fuzz-runs", "8"]).assert_success();
    cmd.forge_fuse()
        .args(test)
        .args(["--fuzz-runs", "1", "--fuzz-corpus-dir", "fuzz_corpus"])
        .arg("--symbolic-use-fuzz-frontiers")
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: panic: assertion failed (0x01); counterexample: calldata=0x[..] args=[49625181101706940895816136432294817651401421999560241731196107431962769845687 [4.962e76]]] testFuzz_rareFailure(uint256) (runs: [..], [AVG_GAS])
...
"#]]);
}

// A fuzz test fails when it reverts, so symbolic seeding also looks for reverting inputs. Without
// `fail_on_revert`, a revert of the test itself still counts, and an input that only makes a called
// contract revert is a seed.
#[forgetest_init]
fn symbolic_seed_corpus_reports_reverting_fuzz_input(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicFuzzCorpusRevert.t.sol",
        r#"
contract Callee {
    function fail() external pure {
        revert();
    }
}

contract SymbolicFuzzCorpusRevert {
    Callee callee = new Callee();
    uint256 public last;

    function testFuzz_rareRevert(uint256 x) public pure {
        unchecked {
            bool rare = x * 7 == 1;
            require(!rare, "rare");
        }
    }

    /// forge-config: default.fuzz.fail_on_revert = false
    function testFuzz_rareRevertOfTest(uint256 x) public pure {
        testFuzz_rareRevert(x);
    }

    /// forge-config: default.fuzz.fail_on_revert = false
    function testFuzz_ignoredRevert(uint256 x) public {
        try callee.fail() {} catch {}
        unchecked {
            bool rare = x * 7 == 1;
            if (rare) last = x;
        }
    }
}
"#,
    );

    let expected = str![[r#"
...
[PASS] testFuzz_ignoredRevert(uint256) (runs: [..], [AVG_GAS])
[FAIL: rare; counterexample: calldata=0x[..] args=[49625181101706940895816136432294817651401421999560241731196107431962769845687 [4.962e76]]] testFuzz_rareRevert(uint256) (runs: [..], [AVG_GAS])
[FAIL: rare; counterexample: calldata=0x[..] args=[49625181101706940895816136432294817651401421999560241731196107431962769845687 [4.962e76]]] testFuzz_rareRevertOfTest(uint256) (runs: [..], [AVG_GAS])
...
"#]];
    let assert_seeded = || {
        let seeds = "corpus/SymbolicFuzzCorpusRevert/testFuzz_ignoredRevert/worker0/corpus";
        assert!(std::fs::read_dir(prj.root().join(seeds)).unwrap().any(|seed| {
            let seed: Value =
                serde_json::from_slice(&std::fs::read(seed.unwrap().path()).unwrap()).unwrap();
            let input = "6db6db6db6db6db6db6db6db6db6db6db6db6db6db6db6db6db6db6db6db6db7";
            seed[0]["calldata"].as_str().unwrap().ends_with(input)
        }));
    };
    let test = ["test", "--fuzz-corpus-dir", "corpus"];
    cmd.args(test).args(["--symbolic-seed-corpus"]).assert_failure().stdout_eq(expected.clone());
    assert_seeded();

    // The same input flips the comparison that a campaign recorded.
    for dir in ["cache", "corpus"] {
        std::fs::remove_dir_all(prj.root().join(dir)).unwrap();
    }
    cmd.forge_fuse()
        .args(["test", "--fuzz-runs", "8"])
        .args(["--fuzz-frontier-dir", "frontiers"])
        .assert_success();
    cmd.forge_fuse()
        .args(test)
        .args(["--fuzz-frontier-dir", "frontiers", "--symbolic-use-fuzz-frontiers"])
        .assert_failure()
        .stdout_eq(expected);
    assert_seeded();
}

#[forgetest_init]
fn symbolic_seed_corpus_is_best_effort_for_symbolic_incomplete(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicFuzzCorpusBestEffort.t.sol",
        r#"
contract SymbolicFuzzCorpusBestEffort {
    function testFuzz_symbolicHostile(uint256) public pure {
        for (uint256 i; i < 10001; ++i) {}
    }
}
"#,
    );

    let stdout = cmd
        .forge_fuse()
        .args([
            "test",
            "--match-test",
            "testFuzz_symbolicHostile",
            "--symbolic-seed-corpus",
            "--fuzz-corpus-dir",
            "fuzz_corpus",
            "--fuzz-runs",
            "1",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();

    assert!(stdout.contains("[PASS] testFuzz_symbolicHostile(uint256)"), "{stdout}");
}

#[forgetest_init]
fn symbolic_fuzz_frontier_seeding_persists_branch_flipping_input(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicFuzzFrontierSeed.t.sol",
        r#"
contract SymbolicFuzzFrontierSeed {
    function testFuzz_frontier(uint64 amount, uint256 feeMultiplier) public pure {
        uint256 credited;
        unchecked {
            credited = uint256(amount) + (feeMultiplier - 100);
        }

        if (feeMultiplier < 100) {
            assert(credited <= amount);
        }
    }
}
"#,
    );

    cmd.forge_fuse()
        .args([
            "test",
            "--match-test",
            "testFuzz_frontier",
            "--fuzz-runs",
            "8",
            "--fuzz-seed",
            "0x1234",
            "--threads",
            "1",
            "--fuzz-frontier-dir",
            "fuzz_frontiers",
        ])
        .assert_success();

    let target_frontier = matching_frontier(
        prj.root(),
        "SymbolicFuzzFrontierSeed",
        "testFuzz_frontier",
        "missed fee multiplier",
        |frontier| {
            frontier["site"]["opcode_name"] == "LT"
                && (frontier["operands"]["lhs"] == "0x64" || frontier["operands"]["rhs"] == "0x64")
        },
    );
    let target_frontier_id = target_frontier["id"].as_u64().unwrap().to_string();
    let target_frontier_pc = target_frontier["site"]["pc"].as_u64().unwrap().to_string();
    let target_frontier_selector =
        target_frontier["sequence"][0]["calldata"].as_str().unwrap()[..10].to_string();

    let output = cmd
        .forge_fuse()
        .args([
            "test",
            "--match-test",
            "testFuzz_frontier",
            "--fuzz-runs",
            "1",
            "--fuzz-seed",
            "0x1234",
            "--threads",
            "1",
            "--fuzz-frontier-dir",
            "fuzz_frontiers",
            "--fuzz-corpus-dir",
            "fuzz_corpus",
            "--symbolic-use-fuzz-frontiers",
            "--symbolic-frontier-limit",
            "1",
            "--symbolic-frontier-ids",
            &target_frontier_id,
            "--symbolic-frontier-pcs",
            &target_frontier_pc,
            "--symbolic-frontier-selectors",
            &target_frontier_selector,
        ])
        .assert_failure()
        .get_output()
        .clone();
    let stdout = output.stdout_lossy();
    let stderr = output.stderr_lossy();
    assert!(stdout.contains("testFuzz_frontier(uint64,uint256)"), "{stdout}");
    assert!(
        stderr.contains("Symbolic frontier selection for testFuzz_frontier(uint64,uint256)"),
        "{stderr}"
    );

    let corpus_dir = prj
        .root()
        .join("fuzz_corpus")
        .join("SymbolicFuzzFrontierSeed")
        .join("testFuzz_frontier")
        .join("worker0")
        .join("corpus");
    let expected_selector = hex::encode(&keccak256(b"testFuzz_frontier(uint64,uint256)")[..4]);
    let mut found_branch_flipping_seed = false;
    for entry in std::fs::read_dir(&corpus_dir)
        .unwrap_or_else(|err| panic!("failed to read corpus dir {}: {err}", corpus_dir.display()))
    {
        let entry = entry.unwrap();
        let corpus: Value = serde_json::from_slice(&std::fs::read(entry.path()).unwrap()).unwrap();
        for tx in corpus.as_array().unwrap() {
            let calldata = tx["calldata"].as_str().expect("seed calldata");
            if !calldata.starts_with(&format!("0x{expected_selector}")) {
                continue;
            }
            let fee_multiplier = U256::from_be_slice(&hex::decode(&calldata[74..138]).unwrap());
            if fee_multiplier < U256::from(100) {
                found_branch_flipping_seed = true;
            }
        }
    }
    assert!(found_branch_flipping_seed);

    let replay_output = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--match-contract",
            "SymbolicFuzzFrontierSeed",
            "--match-test",
            "testFuzz_frontier",
            "--corpus-dir",
            "fuzz_corpus",
        ])
        .assert_failure()
        .get_output()
        .stdout_lossy();
    assert!(replay_output.contains("corpus replay failed"), "{replay_output}");
}

#[forgetest_init]
fn symbolic_fuzz_frontier_seeding_ignores_pre_target_counterexamples(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicFuzzFrontierTargetGate.t.sol",
        r#"
/// forge-config: default.symbolic.exploration_order = "dfs"
/// forge-config: default.fuzz.mutation_weight_cmp = 0
contract SymbolicFuzzFrontierTargetGate {
    event TargetHit();

    function testFuzz_targetGate(uint256 value) public {
        if (value == 13) {
            assert(false);
        }

        if (value < 777) {
            emit TargetHit();
        }
    }
}
"#,
    );

    cmd.forge_fuse()
        .args([
            "test",
            "--match-test",
            "testFuzz_targetGate",
            "--fuzz-runs",
            "1",
            "--fuzz-seed",
            "0x1234",
            "--threads",
            "1",
            "--fuzz-frontier-dir",
            "fuzz_frontiers",
        ])
        .assert_success();

    keep_only_matching_frontier(
        &frontier_artifact_path(
            prj.root(),
            "SymbolicFuzzFrontierTargetGate",
            "testFuzz_targetGate",
        ),
        "value < 777",
        |frontier| {
            frontier["site"]["opcode_name"] == "LT"
                && (frontier["operands"]["lhs"] == "0x309"
                    || frontier["operands"]["rhs"] == "0x309")
        },
    );

    cmd.forge_fuse()
        .args([
            "test",
            "--match-test",
            "testFuzz_targetGate",
            "--fuzz-runs",
            "1",
            "--fuzz-seed",
            "0x1234",
            "--threads",
            "1",
            "--fuzz-frontier-dir",
            "fuzz_frontiers",
            "--fuzz-corpus-dir",
            "fuzz_corpus",
            "--symbolic-use-fuzz-frontiers",
            "--symbolic-frontier-limit",
            "1",
        ])
        .assert_success();

    let values = single_uint_corpus_values(
        prj.root(),
        "SymbolicFuzzFrontierTargetGate",
        "testFuzz_targetGate",
        "testFuzz_targetGate(uint256)",
    );
    assert!(values.iter().any(|value| *value < U256::from(777)));
    assert!(!values.iter().any(|value| *value == U256::from(13)));
}

// The engine prefers the `ecrecover` failure, which does not replay, to the earlier failure that
// reads a slot `setUp` wrote at a raw keccak, so seeding falls back to the earlier one.
#[forgetest_init]
fn symbolic_fuzz_frontier_seeding_falls_back_to_unwritten_storage_failure(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicFuzzFrontierFallback.t.sol",
        r#"
/// forge-config: default.symbolic.exploration_order = "dfs"
contract SymbolicFuzzFrontierFallback {
    function setUp() public {
        bytes32 slot = keccak256(abi.encode(uint256(7), uint256(12345)));
        assembly {
            sstore(slot, 5)
        }
    }

    function testFuzz_fallback(uint256 key, bool flag, bytes32 h, bytes32 r, bytes32 s)
        public
        view
    {
        if (key < 100) {
            if (flag) {
                bytes32 slot = keccak256(abi.encode(key, uint256(12345)));
                uint256 value;
                assembly {
                    value := sload(slot)
                }
                assert(key != 7 || value != 5);
            } else {
                assert(ecrecover(h, 27, r, s) != address(0x1234));
            }
        }
    }
}
"#,
    );

    let args = [
        "test",
        "--match-test",
        "testFuzz_fallback",
        "--fuzz-seed",
        "0x1234",
        "--threads",
        "1",
        "--fuzz-frontier-dir",
        "fuzz_frontiers",
    ];
    cmd.forge_fuse().args(args).args(["--fuzz-runs", "8"]).assert_success();

    keep_only_matching_frontier(
        &frontier_artifact_path(prj.root(), "SymbolicFuzzFrontierFallback", "testFuzz_fallback"),
        "key < 100",
        |frontier| {
            frontier["site"]["opcode_name"] == "LT"
                && frontier["operands"]["result"] == false
                && (frontier["operands"]["lhs"] == "0x64" || frontier["operands"]["rhs"] == "0x64")
        },
    );

    cmd.forge_fuse()
        .args(args)
        .args([
            "--fuzz-runs",
            "1",
            "--fuzz-corpus-dir",
            "fuzz_corpus",
            "--symbolic-use-fuzz-frontiers",
            "--symbolic-frontier-limit",
            "1",
        ])
        .assert_failure();

    let values = single_uint_corpus_values(
        prj.root(),
        "SymbolicFuzzFrontierFallback",
        "testFuzz_fallback",
        "testFuzz_fallback(uint256,bool,bytes32,bytes32,bytes32)",
    );
    assert!(values.contains(&U256::from(7)), "{values:?}");
}

#[forgetest_init]
fn symbolic_fuzz_frontier_seeding_keeps_deploy_code_target_progress(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicFuzzDeployCodeFrontier.t.sol",
        r#"
import "forge-std/Test.sol";

interface SymbolicDeployCodeVm {
    function randomUint(uint256 min, uint256 max) external view returns (uint256);
}

contract DeployCodeFrontierCtor {
    SymbolicDeployCodeVm constant VM =
        SymbolicDeployCodeVm(address(uint160(uint256(keccak256("hevm cheat code")))));

    event TargetHit();

    constructor() {
        uint256 value = VM.randomUint(0, 1000);
        if (value < 777) {
            emit TargetHit();
        }
    }
}

contract SymbolicFuzzDeployCodeFrontier is Test {
    string constant TARGET = "test/SymbolicFuzzDeployCodeFrontier.t.sol";

    function testFuzz_deployCode(uint256 marker) public {
        marker;
        vm.deployCode(string.concat(TARGET, ":DeployCodeFrontierCtor"));
    }
}
"#,
    );

    cmd.forge_fuse()
        .args([
            "test",
            "--match-test",
            "testFuzz_deployCode",
            "--fuzz-runs",
            "1",
            "--fuzz-seed",
            "0x1234",
            "--threads",
            "1",
            "--fuzz-frontier-dir",
            "fuzz_frontiers",
        ])
        .assert_success();

    let target_frontier = keep_only_matching_frontier(
        &frontier_artifact_path(
            prj.root(),
            "SymbolicFuzzDeployCodeFrontier",
            "testFuzz_deployCode",
        ),
        "deployCode constructor value < 777",
        |frontier| {
            frontier["site"]["opcode_name"] == "LT"
                && (frontier["operands"]["lhs"] == "0x309"
                    || frontier["operands"]["rhs"] == "0x309")
        },
    );
    let frontier_calldata = target_frontier["sequence"][0]["calldata"].as_str().unwrap();
    let frontier_marker = U256::from_be_slice(&hex::decode(&frontier_calldata[10..74]).unwrap());
    assert_ne!(frontier_marker, U256::ZERO);

    cmd.forge_fuse()
        .args([
            "test",
            "--match-test",
            "testFuzz_deployCode",
            "--fuzz-runs",
            "1",
            "--fuzz-seed",
            "0x1234",
            "--threads",
            "1",
            "--fuzz-frontier-dir",
            "fuzz_frontiers",
            "--fuzz-corpus-dir",
            "fuzz_corpus",
            "--symbolic-use-fuzz-frontiers",
            "--symbolic-frontier-limit",
            "1",
        ])
        .assert_success();

    let values = single_uint_corpus_values(
        prj.root(),
        "SymbolicFuzzDeployCodeFrontier",
        "testFuzz_deployCode",
        "testFuzz_deployCode(uint256)",
    );
    assert!(values.contains(&U256::ZERO), "target_frontier={target_frontier}, values={values:?}");
}

#[forgetest_init]
fn symbolic_fuzz_frontier_seeding_keeps_callee_target_progress(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicFuzzCalleeFrontierSeed.t.sol",
        r#"
contract SymbolicFuzzCalleeTarget {
    function crossed(uint256 value) external pure returns (bool) {
        return value == 777;
    }
}

contract SymbolicFuzzCalleeFrontierSeed {
    SymbolicFuzzCalleeTarget target = new SymbolicFuzzCalleeTarget();

    function testFuzz_callee(uint256 value) public view {
        target.crossed(value);
    }
}
"#,
    );

    cmd.forge_fuse()
        .args([
            "test",
            "--match-test",
            "testFuzz_callee",
            "--fuzz-runs",
            "8",
            "--fuzz-seed",
            "0x1234",
            "--threads",
            "1",
            "--fuzz-frontier-dir",
            "fuzz_frontiers",
        ])
        .assert_success();

    cmd.forge_fuse()
        .args([
            "test",
            "--match-test",
            "testFuzz_callee",
            "--fuzz-runs",
            "1",
            "--fuzz-seed",
            "0x1234",
            "--threads",
            "1",
            "--fuzz-frontier-dir",
            "fuzz_frontiers",
            "--fuzz-corpus-dir",
            "fuzz_corpus",
            "--symbolic-use-fuzz-frontiers",
            "--symbolic-frontier-limit",
            "32",
        ])
        .assert_success();

    let corpus_dir = prj
        .root()
        .join("fuzz_corpus")
        .join("SymbolicFuzzCalleeFrontierSeed")
        .join("testFuzz_callee")
        .join("worker0")
        .join("corpus");
    let expected_selector = hex::encode(&keccak256(b"testFuzz_callee(uint256)")[..4]);
    let mut found_branch_flipping_seed = false;
    for entry in std::fs::read_dir(&corpus_dir)
        .unwrap_or_else(|err| panic!("failed to read corpus dir {}: {err}", corpus_dir.display()))
    {
        let entry = entry.unwrap();
        let corpus: Value = serde_json::from_slice(&std::fs::read(entry.path()).unwrap()).unwrap();
        for tx in corpus.as_array().unwrap() {
            let calldata = tx["calldata"].as_str().expect("seed calldata");
            if !calldata.starts_with(&format!("0x{expected_selector}")) {
                continue;
            }
            let value = U256::from_be_slice(&hex::decode(&calldata[10..74]).unwrap());
            if value == U256::from(777) {
                found_branch_flipping_seed = true;
            }
        }
    }
    assert!(found_branch_flipping_seed);
}

#[forgetest_init]
fn symbolic_invariant_frontier_seeding_solves_stalled_handler_call(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicInvariantFrontierSeed.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicInvariantFrontierTarget {
    uint256 public phase;
    bool public broken;

    function advance(uint256 value) external {
        if (phase == 0) {
            phase = 1;
        } else if (phase == 1) {
            if (value >= 123456789) {
                broken = true;
            }
            phase = 2;
        }
    }
}

contract SymbolicInvariantFrontierSeed is Test {
    SymbolicInvariantFrontierTarget target;

    function setUp() public {
        target = new SymbolicInvariantFrontierTarget();
        targetContract(address(target));
    }

    function invariant_notBroken() public view {
        assertFalse(target.broken());
    }

    function invariant_alsoNotBroken() public view {
        assertFalse(target.broken());
    }
}
"#,
    );

    cmd.forge_fuse()
        .args([
            "fuzz",
            "run",
            "--match-contract",
            "SymbolicInvariantFrontierSeed",
            "--runs",
            "1",
            "--depth",
            "2",
            "--seed",
            "0x5679",
            "--threads",
            "1",
            "--frontier-dir",
            "invariant_frontiers",
        ])
        .assert_success();

    let frontier_root = prj.root().join("invariant_frontiers");
    let frontier_path = find_stateful_frontier_artifact(&frontier_root);
    let frontier_relative = frontier_path.strip_prefix(&frontier_root).unwrap().to_path_buf();
    let mut artifact: Value = serde_json::from_slice(
        &std::fs::read(&frontier_path)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", frontier_path.display())),
    )
    .unwrap();
    assert_eq!(artifact["test"], "invariant_alsoNotBroken()");
    let target_frontier = artifact["frontiers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|frontier| {
            frontier["call_index"] == 1
                && frontier["site"]["opcode_name"] == "LT"
                && (frontier["operands"]["lhs"] == "0x75bcd15"
                    || frontier["operands"]["rhs"] == "0x75bcd15")
        })
        .cloned()
        .unwrap_or_else(|| panic!("missing value >= 123456789 frontier in {artifact}"));
    let target_frontier_id = target_frontier["id"].as_u64().unwrap().to_string();
    *artifact["frontiers"].as_array_mut().unwrap() = vec![target_frontier.clone()];
    std::fs::write(&frontier_path, serde_json::to_vec_pretty(&artifact).unwrap())
        .unwrap_or_else(|err| panic!("failed to write {}: {err}", frontier_path.display()));

    let covered_frontier_path =
        prj.root().join("covered_invariant_frontiers").join(&frontier_relative);
    std::fs::create_dir_all(covered_frontier_path.parent().unwrap()).unwrap();
    let mut covered_artifact = artifact.clone();
    let mut opposite_frontier = target_frontier.clone();
    let result = opposite_frontier["operands"]["result"].as_bool().unwrap();
    opposite_frontier["id"] = Value::from(target_frontier["id"].as_u64().unwrap() + 1);
    opposite_frontier["operands"]["result"] = Value::Bool(!result);
    covered_artifact["frontiers"].as_array_mut().unwrap().push(opposite_frontier);
    std::fs::write(&covered_frontier_path, serde_json::to_vec_pretty(&covered_artifact).unwrap())
        .unwrap_or_else(|err| panic!("failed to write {}: {err}", covered_frontier_path.display()));

    let payable_frontier_path =
        prj.root().join("payable_invariant_frontiers").join(&frontier_relative);
    std::fs::create_dir_all(payable_frontier_path.parent().unwrap()).unwrap();
    let mut payable_artifact = artifact.clone();
    let sequence_index = target_frontier["sequence_index"].as_u64().unwrap() as usize;
    let call_index = target_frontier["call_index"].as_u64().unwrap() as usize;
    payable_artifact["sequences"][sequence_index][call_index]["value"] =
        Value::String("0x1".to_string());
    std::fs::write(&payable_frontier_path, serde_json::to_vec_pretty(&payable_artifact).unwrap())
        .unwrap_or_else(|err| panic!("failed to write {}: {err}", payable_frontier_path.display()));

    cmd.forge_fuse();
    cmd.env("FOUNDRY_INVARIANT_RUNS", "0");
    cmd.env("FOUNDRY_INVARIANT_FAILURE_PERSIST_DIR", "covered_invariant_failures");
    cmd.args([
        "test",
        "--match-contract",
        "SymbolicInvariantFrontierSeed",
        "--invariant-depth",
        "2",
        "--threads",
        "1",
        "--invariant-frontier-dir",
        "covered_invariant_frontiers",
        "--invariant-corpus-dir",
        "covered_invariant_corpus",
        "--symbolic-use-fuzz-frontiers",
        "--symbolic-frontier-limit",
        "1",
        "--symbolic-frontier-ids",
        &target_frontier_id,
    ])
    .assert_failure();
    cmd.forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--match-contract",
            "SymbolicInvariantFrontierSeed",
            "--match-test",
            "invariant_notBroken",
            "--corpus-dir",
            "covered_invariant_corpus",
        ])
        .assert_failure();

    cmd.forge_fuse();
    cmd.env("FOUNDRY_INVARIANT_RUNS", "0");
    cmd.args([
        "test",
        "--match-contract",
        "SymbolicInvariantFrontierSeed",
        "--invariant-depth",
        "2",
        "--threads",
        "1",
        "--invariant-frontier-dir",
        "payable_invariant_frontiers",
        "--invariant-corpus-dir",
        "payable_invariant_corpus",
        "--symbolic-use-fuzz-frontiers",
        "--symbolic-frontier-limit",
        "1",
        "--symbolic-frontier-ids",
        &target_frontier_id,
    ])
    .assert_success();
    let payable_corpus = prj
        .root()
        .join("payable_invariant_corpus")
        .join("SymbolicInvariantFrontierSeed")
        .join("worker0")
        .join("corpus");
    assert!(
        !payable_corpus.exists() || payable_corpus.read_dir().unwrap().next().is_none(),
        "nonzero-value frontier unexpectedly produced a corpus seed"
    );

    for (frontier_dir, corpus_dir, forbidden_call_index) in [
        ("forbidden_prefix_frontiers", "forbidden_prefix_corpus", 0),
        ("forbidden_suffix_frontiers", "forbidden_suffix_corpus", call_index),
    ] {
        let forbidden_frontier_path = prj.root().join(frontier_dir).join(&frontier_relative);
        std::fs::create_dir_all(forbidden_frontier_path.parent().unwrap()).unwrap();
        let mut forbidden_artifact = artifact.clone();
        forbidden_artifact["sequences"][sequence_index][forbidden_call_index]["sender"] =
            Value::String("0x0000000000000000000000000000000000000000".to_string());
        std::fs::write(
            &forbidden_frontier_path,
            serde_json::to_vec_pretty(&forbidden_artifact).unwrap(),
        )
        .unwrap_or_else(|err| {
            panic!("failed to write {}: {err}", forbidden_frontier_path.display())
        });

        cmd.forge_fuse();
        cmd.env("FOUNDRY_INVARIANT_RUNS", "0");
        cmd.args([
            "test",
            "--match-contract",
            "SymbolicInvariantFrontierSeed",
            "--invariant-depth",
            "2",
            "--threads",
            "1",
            "--invariant-frontier-dir",
            frontier_dir,
            "--invariant-corpus-dir",
            corpus_dir,
            "--symbolic-use-fuzz-frontiers",
            "--symbolic-frontier-limit",
            "1",
        ])
        .assert_success();
        let corpus = prj
            .root()
            .join(corpus_dir)
            .join("SymbolicInvariantFrontierSeed")
            .join("worker0")
            .join("corpus");
        assert!(
            !corpus.exists() || corpus.read_dir().unwrap().next().is_none(),
            "forbidden-sender frontier unexpectedly produced a corpus seed"
        );
    }

    cmd.forge_fuse();
    cmd.env("FOUNDRY_INVARIANT_RUNS", "0");
    cmd.env("FOUNDRY_INVARIANT_FAILURE_PERSIST_DIR", "invariant_failures");
    cmd.args([
        "test",
        "--match-contract",
        "SymbolicInvariantFrontierSeed",
        "--invariant-depth",
        "2",
        "--threads",
        "1",
        "--invariant-frontier-dir",
        "invariant_frontiers",
        "--invariant-corpus-dir",
        "invariant_corpus",
        "--symbolic-use-fuzz-frontiers",
        "--symbolic-frontier-limit",
        "1",
    ])
    .assert_failure();

    let output = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--match-contract",
            "SymbolicInvariantFrontierSeed",
            "--match-test",
            "invariant_notBroken",
            "--corpus-dir",
            "invariant_corpus",
        ])
        .assert_failure()
        .get_output()
        .clone();
    let stdout = output.stdout_lossy();
    let stderr = output.stderr_lossy();
    assert!(
        stdout.contains("[FAIL:") && stdout.contains("invariant_notBroken"),
        "stdout={stdout}\nstderr={stderr}"
    );

    cmd.forge_fuse();
    cmd.env("FOUNDRY_INVARIANT_RUNS", "0");
    cmd.env("FOUNDRY_INVARIANT_FAILURE_PERSIST_DIR", "filtered_invariant_failures");
    cmd.args([
        "test",
        "--match-contract",
        "SymbolicInvariantFrontierSeed",
        "--invariant-depth",
        "2",
        "--threads",
        "1",
        "--invariant-frontier-dir",
        "invariant_frontiers",
        "--invariant-corpus-dir",
        "filtered_invariant_corpus",
        "--symbolic-use-fuzz-frontiers",
        "--symbolic-frontier-limit",
        "1",
        "--symbolic-frontier-ids",
        &target_frontier_id,
    ])
    .assert_failure();
    cmd.forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--match-contract",
            "SymbolicInvariantFrontierSeed",
            "--match-test",
            "invariant_notBroken",
            "--corpus-dir",
            "filtered_invariant_corpus",
        ])
        .assert_failure();

    cmd.forge_fuse();
    cmd.env("FOUNDRY_INVARIANT_RUNS", "0");
    cmd.env("FOUNDRY_INVARIANT_FAILURE_PERSIST_DIR", "alternate_anchor_failures");
    cmd.args([
        "test",
        "--match-contract",
        "SymbolicInvariantFrontierSeed",
        "--match-test",
        "invariant_notBroken",
        "--invariant-depth",
        "2",
        "--threads",
        "1",
        "--invariant-frontier-dir",
        "invariant_frontiers",
        "--invariant-corpus-dir",
        "alternate_anchor_corpus",
        "--symbolic-use-fuzz-frontiers",
        "--symbolic-frontier-limit",
        "1",
        "--symbolic-frontier-ids",
        &target_frontier_id,
    ])
    .assert_failure();
    let alternate_anchor_corpus = prj
        .root()
        .join("alternate_anchor_corpus")
        .join("SymbolicInvariantFrontierSeed")
        .join("worker0")
        .join("corpus");
    assert!(
        alternate_anchor_corpus.is_dir()
            && alternate_anchor_corpus.read_dir().unwrap().next().is_some(),
        "alternate-anchor import did not seed the corpus"
    );
    let output = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--match-contract",
            "SymbolicInvariantFrontierSeed",
            "--match-test",
            "invariant_notBroken",
            "--corpus-dir",
            "alternate_anchor_corpus",
        ])
        .assert_failure()
        .get_output()
        .clone();
    let stdout = output.stdout_lossy();
    let stderr = output.stderr_lossy();
    assert!(
        stdout.contains("[FAIL:") && stdout.contains("invariant_notBroken"),
        "stdout={stdout}\nstderr={stderr}"
    );
}

#[forgetest_init]
fn symbolic_invariant_frontier_seeding_replays_reverted_prefix(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicInvariantRevertedPrefix.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicInvariantRevertedPrefixTarget is Test {
    bool public broken;

    function advance(uint256 value) external {
        if (block.timestamp < 1000) {
            vm.warp(1000);
            revert("advance timestamp");
        }
        if (value >= 123456789) {
            broken = true;
        }
    }
}

contract SymbolicInvariantRevertedPrefixTest is Test {
    SymbolicInvariantRevertedPrefixTarget target;

    function setUp() public {
        vm.warp(1);
        target = new SymbolicInvariantRevertedPrefixTarget();
        targetContract(address(target));
    }

    function invariant_notBroken() public view {
        assertFalse(target.broken());
    }
}
"#,
    );

    cmd.forge_fuse()
        .args([
            "fuzz",
            "run",
            "--match-contract",
            "SymbolicInvariantRevertedPrefixTest",
            "--runs",
            "1",
            "--depth",
            "2",
            "--seed",
            "0x4321",
            "--threads",
            "1",
            "--frontier-dir",
            "reverted_prefix_frontiers",
        ])
        .assert_success();

    let frontier_path =
        find_stateful_frontier_artifact(&prj.root().join("reverted_prefix_frontiers"));
    keep_only_matching_frontier(&frontier_path, "value >= 123456789", |frontier| {
        frontier["call_index"] == 1
            && frontier["site"]["opcode_name"] == "LT"
            && (frontier["operands"]["lhs"] == "0x75bcd15"
                || frontier["operands"]["rhs"] == "0x75bcd15")
    });

    cmd.forge_fuse();
    cmd.env("FOUNDRY_INVARIANT_RUNS", "0");
    cmd.args([
        "test",
        "--match-contract",
        "SymbolicInvariantRevertedPrefixTest",
        "--threads",
        "1",
        "--invariant-frontier-dir",
        "reverted_prefix_frontiers",
        "--invariant-corpus-dir",
        "reverted_prefix_corpus",
        "--symbolic-check-invariant-frontiers",
        "--symbolic-frontier-limit",
        "1",
    ])
    .assert_failure();

    cmd.forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--match-contract",
            "SymbolicInvariantRevertedPrefixTest",
            "--match-test",
            "invariant_notBroken",
            "--corpus-dir",
            "reverted_prefix_corpus",
        ])
        .assert_failure();
}

#[forgetest_init]
fn symbolic_invariant_frontier_seeding_keeps_fail_on_revert_branch(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicInvariantRevertSeed.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicInvariantRevertTarget {
    uint256 sink;

    function act(uint256 value) external {
        if (value > 777) {
            revert("target revert");
        } else {
            sink = value;
        }
    }
}

contract SymbolicInvariantRevertSeed is Test {
    SymbolicInvariantRevertTarget target;

    function setUp() public {
        target = new SymbolicInvariantRevertTarget();
        targetContract(address(target));
    }

    function invariant_ok() public pure {}
}
"#,
    );

    cmd.forge_fuse()
        .args([
            "fuzz",
            "run",
            "--match-contract",
            "SymbolicInvariantRevertSeed",
            "--runs",
            "1",
            "--depth",
            "1",
            "--seed",
            "0x1235",
            "--threads",
            "1",
            "--frontier-dir",
            "revert_frontiers",
        ])
        .assert_success();

    let frontier_path = find_stateful_frontier_artifact(&prj.root().join("revert_frontiers"));
    let target_frontier = keep_only_matching_frontier(&frontier_path, "value > 777", |frontier| {
        frontier["call_index"] == 0
            && frontier["site"]["opcode_name"] == "GT"
            && frontier["operands"]["result"] == false
            && (frontier["operands"]["lhs"] == "0x309" || frontier["operands"]["rhs"] == "0x309")
    });
    let target_frontier_id = target_frontier["id"].as_u64().unwrap().to_string();

    cmd.forge_fuse();
    cmd.env("FOUNDRY_INVARIANT_RUNS", "0");
    cmd.args([
        "test",
        "--match-contract",
        "SymbolicInvariantRevertSeed",
        "--threads",
        "1",
        "--invariant-frontier-dir",
        "revert_frontiers",
        "--invariant-corpus-dir",
        "ignored_revert_corpus",
        "--symbolic-use-fuzz-frontiers",
        "--symbolic-frontier-limit",
        "1",
        "--symbolic-frontier-ids",
        &target_frontier_id,
    ])
    .assert_success();
    let ignored_corpus_dir = prj
        .root()
        .join("ignored_revert_corpus")
        .join("SymbolicInvariantRevertSeed")
        .join("worker0")
        .join("corpus");
    assert!(
        !ignored_corpus_dir.exists() || ignored_corpus_dir.read_dir().unwrap().next().is_none(),
        "ordinary revert seed ignored by policy was persisted"
    );

    cmd.forge_fuse();
    cmd.env("FOUNDRY_INVARIANT_FAIL_ON_REVERT", "true");
    cmd.env("FOUNDRY_INVARIANT_RUNS", "0");
    cmd.env("RUST_LOG", "forge::runner=debug");
    let output = cmd
        .args([
            "test",
            "--match-contract",
            "SymbolicInvariantRevertSeed",
            "--threads",
            "1",
            "--invariant-frontier-dir",
            "revert_frontiers",
            "--invariant-corpus-dir",
            "revert_corpus",
            "--symbolic-use-fuzz-frontiers",
            "--symbolic-frontier-limit",
            "1",
            "--symbolic-frontier-ids",
            &target_frontier_id,
        ])
        .assert_success()
        .get_output()
        .clone();

    let corpus_dir = prj
        .root()
        .join("revert_corpus")
        .join("SymbolicInvariantRevertSeed")
        .join("worker0")
        .join("corpus");
    assert!(
        corpus_dir.exists() && corpus_dir.read_dir().unwrap().next().is_some(),
        "missing replayable fail-on-revert corpus seed for {target_frontier}: stdout={} stderr={}",
        output.stdout_lossy(),
        output.stderr_lossy()
    );

    let seed_path = corpus_dir.read_dir().unwrap().next().unwrap().unwrap().path();
    let seed: Value = serde_json::from_slice(&std::fs::read(&seed_path).unwrap()).unwrap();
    let calldata =
        hex::decode(seed[0]["calldata"].as_str().unwrap().trim_start_matches("0x")).unwrap();
    assert!(U256::from_be_slice(&calldata[4..]) > U256::from(777));
}

#[forgetest_init]
fn symbolic_invariant_frontier_seeding_prefers_assertion_candidate(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicInvariantAssertionSeed.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicInvariantAssertionTarget {
    uint256 sink;

    function act(uint256 value, bool fail) external {
        if (value > 777) {
            if (fail) assert(false);
            sink = value;
        }
    }
}

contract SymbolicInvariantAssertionSeed is Test {
    SymbolicInvariantAssertionTarget target;

    function setUp() public {
        target = new SymbolicInvariantAssertionTarget();
        targetContract(address(target));
    }

    function invariant_ok() public pure {}
}
"#,
    );

    cmd.forge_fuse()
        .args([
            "fuzz",
            "run",
            "--match-contract",
            "SymbolicInvariantAssertionSeed",
            "--runs",
            "1",
            "--depth",
            "1",
            "--seed",
            "0x1235",
            "--threads",
            "1",
            "--frontier-dir",
            "assertion_frontiers",
        ])
        .assert_success();

    let frontier_path = find_stateful_frontier_artifact(&prj.root().join("assertion_frontiers"));
    let target_frontier = keep_only_matching_frontier(&frontier_path, "value > 777", |frontier| {
        frontier["call_index"] == 0
            && frontier["site"]["opcode_name"] == "GT"
            && frontier["operands"]["result"] == false
            && (frontier["operands"]["lhs"] == "0x309" || frontier["operands"]["rhs"] == "0x309")
    });
    let target_frontier_id = target_frontier["id"].as_u64().unwrap().to_string();

    cmd.forge_fuse();
    cmd.env("FOUNDRY_INVARIANT_RUNS", "0");
    cmd.args([
        "test",
        "--match-contract",
        "SymbolicInvariantAssertionSeed",
        "--threads",
        "1",
        "--invariant-frontier-dir",
        "assertion_frontiers",
        "--invariant-corpus-dir",
        "assertion_corpus",
        "--symbolic-use-fuzz-frontiers",
        "--symbolic-frontier-limit",
        "1",
        "--symbolic-frontier-ids",
        &target_frontier_id,
    ])
    .assert_success();

    let corpus_dir = prj
        .root()
        .join("assertion_corpus")
        .join("SymbolicInvariantAssertionSeed")
        .join("worker0")
        .join("corpus");
    let seed_path = corpus_dir.read_dir().unwrap().next().unwrap().unwrap().path();
    let seed: Value = serde_json::from_slice(&std::fs::read(&seed_path).unwrap()).unwrap();
    let calldata =
        hex::decode(seed[0]["calldata"].as_str().unwrap().trim_start_matches("0x")).unwrap();
    assert!(U256::from_be_slice(&calldata[4..36]) > U256::from(777));
    assert_eq!(U256::from_be_slice(&calldata[36..]), U256::ONE);

    cmd.forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--match-contract",
            "SymbolicInvariantAssertionSeed",
            "--match-test",
            "invariant_ok",
            "--corpus-dir",
            "assertion_corpus",
        ])
        .assert_failure();
}

#[forgetest_init]
fn symbolic_invariant_frontier_seeding_retains_property_breaking_candidate(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicInvariantCandidateSeed.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicInvariantCandidateTarget {
    bool public broken;

    function act(uint256 value) external {
        if (value < 10 && value == 7) broken = true;
    }
}

contract SymbolicInvariantCandidateSeed is Test {
    SymbolicInvariantCandidateTarget target;

    function setUp() public {
        target = new SymbolicInvariantCandidateTarget();
        targetContract(address(target));
    }

    function invariant_anchor() public view {
        assertFalse(target.broken());
    }

    function invariant_notBroken() public view {
        assertFalse(target.broken());
    }

    function afterInvariant() public view {
        assertFalse(target.broken());
    }
}
"#,
    );

    cmd.forge_fuse()
        .args([
            "fuzz",
            "run",
            "--match-contract",
            "SymbolicInvariantCandidateSeed",
            "--runs",
            "1",
            "--depth",
            "1",
            "--seed",
            "0x1234",
            "--dictionary-weight",
            "0",
            "--threads",
            "1",
            "--frontier-dir",
            "candidate_frontiers",
        ])
        .assert_success();

    let frontier_path = find_stateful_frontier_artifact(&prj.root().join("candidate_frontiers"));
    let target_frontier = keep_only_matching_frontier(&frontier_path, "value < 10", |frontier| {
        frontier["call_index"] == 0
            && frontier["site"]["opcode_name"] == "LT"
            && frontier["operands"]["result"] == false
            && (frontier["operands"]["lhs"] == "0xa" || frontier["operands"]["rhs"] == "0xa")
    });
    let target_frontier_id = target_frontier["id"].as_u64().unwrap().to_string();
    let artifact: Value = serde_json::from_slice(&std::fs::read(&frontier_path).unwrap()).unwrap();

    let failure_dir = prj.root().join("unwritable_failures");
    std::fs::write(&failure_dir, b"not a directory").unwrap();
    cmd.forge_fuse();
    cmd.env("FOUNDRY_INVARIANT_RUNS", "0");
    cmd.env("FOUNDRY_INVARIANT_FAILURE_PERSIST_DIR", failure_dir);
    cmd.env("FOUNDRY_INVARIANT_DEPTH", "2");
    cmd.env("FOUNDRY_INVARIANT_CHECK_INTERVAL", "0");
    let nonterminal_output = cmd
        .args([
            "test",
            "--match-contract",
            "SymbolicInvariantCandidateSeed",
            "--threads",
            "1",
            "--invariant-frontier-dir",
            "candidate_frontiers",
            "--invariant-corpus-dir",
            "nonterminal_candidate_corpus",
            "--symbolic-use-fuzz-frontiers",
            "--symbolic-check-invariant-frontiers",
            "--symbolic-frontier-limit",
            "1",
            "--symbolic-frontier-ids",
            &target_frontier_id,
        ])
        .assert_success()
        .get_output()
        .clone();
    let nonterminal_corpus = prj
        .root()
        .join("nonterminal_candidate_corpus")
        .join("SymbolicInvariantCandidateSeed")
        .join("worker0")
        .join("corpus");
    assert!(
        std::fs::read_dir(&nonterminal_corpus).is_ok_and(|mut entries| entries.next().is_some()),
        "empty {}\nstdout={}\nstderr={}",
        nonterminal_corpus.display(),
        nonterminal_output.stdout_lossy(),
        nonterminal_output.stderr_lossy()
    );

    cmd.env("FOUNDRY_INVARIANT_DEPTH", "1");
    let output = forge_stdout(
        &mut cmd,
        [
            "test",
            "--match-contract",
            "SymbolicInvariantCandidateSeed",
            "--json",
            "--threads",
            "1",
            "--invariant-frontier-dir",
            "candidate_frontiers",
            "--invariant-corpus-dir",
            "candidate_corpus",
            "--symbolic-use-fuzz-frontiers",
            "--symbolic-frontier-limit",
            "1",
            "--symbolic-frontier-ids",
            &target_frontier_id,
        ],
        false,
    );
    let result = json_test_result(&output, "invariant_anchor()");
    let failures = result["invariant_failures"].as_array().unwrap();
    assert_eq!(failures[0]["name"], "invariant_anchor");
    assert_eq!(failures[1]["name"], "invariant_notBroken");

    let broken_worker = prj
        .root()
        .join("broken_candidate_corpus")
        .join("SymbolicInvariantCandidateSeed")
        .join("worker0");
    std::fs::create_dir_all(broken_worker.parent().unwrap()).unwrap();
    std::fs::write(&broken_worker, b"not a directory").unwrap();
    let output = forge_stdout(
        &mut cmd,
        [
            "test",
            "--match-contract",
            "SymbolicInvariantCandidateSeed",
            "--json",
            "--threads",
            "1",
            "--invariant-frontier-dir",
            "candidate_frontiers",
            "--invariant-corpus-dir",
            "broken_candidate_corpus",
            "--symbolic-use-fuzz-frontiers",
            "--symbolic-frontier-limit",
            "1",
            "--symbolic-frontier-ids",
            &target_frontier_id,
        ],
        false,
    );
    let result = json_test_result(&output, "invariant_anchor()");
    let failures = result["invariant_failures"].as_array().unwrap();
    assert_eq!(failures[0]["name"], "invariant_anchor");
    assert_eq!(failures[1]["name"], "invariant_notBroken");

    let output = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--match-contract",
            "SymbolicInvariantCandidateSeed",
            "--match-test",
            "invariant_notBroken",
            "--corpus-dir",
            "candidate_corpus",
        ])
        .assert_failure()
        .get_output()
        .clone();
    assert!(
        output.stdout_lossy().contains("invariant_notBroken"),
        "stdout={}\nstderr={}",
        output.stdout_lossy(),
        output.stderr_lossy()
    );

    cmd.env("FOUNDRY_INVARIANT_DEPTH", "2");
    cmd.env("FOUNDRY_INVARIANT_DEPTH_MODE", "random");
    cmd.env("FOUNDRY_INVARIANT_MIN_DEPTH", "1");
    let output = forge_stdout(
        &mut cmd,
        [
            "test",
            "--match-contract",
            "SymbolicInvariantCandidateSeed",
            "--json",
            "--threads",
            "1",
            "--invariant-frontier-dir",
            "candidate_frontiers",
            "--invariant-corpus-dir",
            "random_depth_candidate_corpus",
            "--symbolic-use-fuzz-frontiers",
            "--symbolic-check-invariant-frontiers",
            "--symbolic-frontier-limit",
            "1",
            "--symbolic-frontier-ids",
            &target_frontier_id,
        ],
        false,
    );
    let result = json_test_result(&output, "invariant_anchor()");
    assert_eq!(result["invariant_failures"].as_array().unwrap().len(), 2);

    cmd.env("FOUNDRY_INVARIANT_DEPTH", "0");
    cmd.env("FOUNDRY_INVARIANT_MIN_DEPTH", "0");
    cmd.forge_fuse()
        .args([
            "test",
            "--match-contract",
            "SymbolicInvariantCandidateSeed",
            "--threads",
            "1",
            "--invariant-frontier-dir",
            "candidate_frontiers",
            "--invariant-corpus-dir",
            "zero_depth_candidate_corpus",
            "--symbolic-use-fuzz-frontiers",
            "--symbolic-check-invariant-frontiers",
            "--symbolic-frontier-limit",
            "1",
            "--symbolic-frontier-ids",
            &target_frontier_id,
        ])
        .assert_failure();

    cmd.env("FOUNDRY_INVARIANT_DEPTH", "2");
    cmd.env("FOUNDRY_INVARIANT_DEPTH_MODE", "fixed");
    let mut sequenced_artifact = artifact;
    let second_call = sequenced_artifact["sequences"][0][0].clone();
    sequenced_artifact["sequences"][0].as_array_mut().unwrap().push(second_call);
    let mut terminal_frontier = target_frontier.clone();
    terminal_frontier["id"] = Value::from(target_frontier["id"].as_u64().unwrap() + 1);
    terminal_frontier["call_index"] = Value::from(1);
    let terminal_frontier_id = terminal_frontier["id"].as_u64().unwrap().to_string();
    sequenced_artifact["frontiers"].as_array_mut().unwrap().push(terminal_frontier);
    std::fs::write(&frontier_path, serde_json::to_vec_pretty(&sequenced_artifact).unwrap())
        .unwrap();
    let frontier_ids = format!("{target_frontier_id},{terminal_frontier_id}");
    let output = forge_stdout(
        &mut cmd,
        [
            "test",
            "--match-contract",
            "SymbolicInvariantCandidateSeed",
            "--json",
            "--threads",
            "1",
            "--invariant-frontier-dir",
            "candidate_frontiers",
            "--invariant-corpus-dir",
            "sequenced_candidate_corpus",
            "--symbolic-use-fuzz-frontiers",
            "--symbolic-check-invariant-frontiers",
            "--symbolic-frontier-limit",
            "2",
            "--symbolic-frontier-ids",
            &frontier_ids,
        ],
        false,
    );
    let result = json_test_result(&output, "invariant_anchor()");
    let failures = result["invariant_failures"].as_array().unwrap();
    assert_eq!(failures[0]["name"], "invariant_anchor");
    assert_eq!(failures[1]["name"], "invariant_notBroken");
}

#[forgetest_init]
fn symbolic_invariant_frontier_seeding_checks_hook_after_objective_revert(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicInvariantOptimizationSeed.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicInvariantOptimizationTarget {
    uint256 public stored = 100;

    function act(uint256 value) external {
        if (value < 10) stored = value;
    }
}

contract SymbolicInvariantOptimizationSeed is Test {
    SymbolicInvariantOptimizationTarget target;

    function setUp() public {
        target = new SymbolicInvariantOptimizationTarget();
        targetContract(address(target));
    }

    function invariant_objective() public view returns (int256) {
        if (target.stored() < 10) revert("no objective");
        return int256(target.stored());
    }

    function afterInvariant() public view {
        require(target.stored() >= 10, "hook failure");
    }
}
"#,
    );

    cmd.forge_fuse()
        .args([
            "fuzz",
            "run",
            "--match-contract",
            "SymbolicInvariantOptimizationSeed",
            "--runs",
            "1",
            "--depth",
            "1",
            "--seed",
            "0x1234",
            "--dictionary-weight",
            "0",
            "--threads",
            "1",
            "--frontier-dir",
            "optimization_frontiers",
        ])
        .assert_success();

    let frontier_path = find_stateful_frontier_artifact(&prj.root().join("optimization_frontiers"));
    let target_frontier = keep_only_matching_frontier(&frontier_path, "value < 10", |frontier| {
        frontier["call_index"] == 0
            && frontier["site"]["opcode_name"] == "LT"
            && frontier["operands"]["result"] == false
            && (frontier["operands"]["lhs"] == "0xa" || frontier["operands"]["rhs"] == "0xa")
    });
    let target_frontier_id = target_frontier["id"].as_u64().unwrap().to_string();

    cmd.forge_fuse();
    cmd.env("FOUNDRY_INVARIANT_RUNS", "0");
    let output = cmd
        .args([
            "test",
            "--json",
            "--match-contract",
            "SymbolicInvariantOptimizationSeed",
            "--invariant-depth",
            "1",
            "--threads",
            "1",
            "--invariant-frontier-dir",
            "optimization_frontiers",
            "--invariant-corpus-dir",
            "optimization_corpus",
            "--symbolic-use-fuzz-frontiers",
            "--symbolic-check-invariant-frontiers",
            "--symbolic-frontier-limit",
            "1",
            "--symbolic-frontier-ids",
            &target_frontier_id,
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let result = json_test_result(&output, "invariant_objective()");
    assert_eq!(result["invariant_failures"][0]["reason"], "hook failure");

    let corpus_dir = prj
        .root()
        .join("optimization_corpus")
        .join("SymbolicInvariantOptimizationSeed")
        .join("invariant_objective")
        .join("worker0")
        .join("corpus");
    assert!(std::fs::read_dir(corpus_dir).unwrap().next().is_some());
}

#[forgetest_init]
fn symbolic_invariant_frontier_seeding_checks_property_from_prefix(prj: _, cmd: _) {
    prj.update_config(|config| config.assertions_revert = false);
    prj.add_test(
        "SymbolicInvariantPropertySeed.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicInvariantPropertyTarget {
    uint256 public phase;
    uint256 public stored;

    function account(uint256 value) external {
        if (phase == 0) {
            phase = 1;
            return;
        }
        stored = value;
    }
}

contract SymbolicInvariantPropertySeed is Test {
    SymbolicInvariantPropertyTarget target;
    uint256 predicateTouches;

    function setUp() public {
        target = new SymbolicInvariantPropertyTarget();
        targetContract(address(target));
    }

    function invariant_aMutationDoesNotLeak() public {
        predicateTouches++;
        assertEq(predicateTouches, 1);
    }

    function invariant_bFirstStoredValue() public view {
        assertEq(predicateTouches, 0);
        assertNotEq(target.stored(), 123456789);
    }

    function invariant_cPartialOutcomeIsRetained() public view {
        if (target.stored() != 555555555) {
            if (target.stored() == 777777777) vm.lastCallGas();
            return;
        }
        revert("partial candidate");
    }

    function invariant_dSecondStoredValue() public view {
        assertEq(predicateTouches, 0);
        assertNotEq(target.stored(), 987654321);
    }

    function invariant_eBooleanReturnIsIgnored() public pure returns (bool) {
        return false;
    }
}
"#,
    );

    cmd.forge_fuse()
        .args([
            "fuzz",
            "run",
            "--match-contract",
            "SymbolicInvariantPropertySeed",
            "--runs",
            "1",
            "--depth",
            "2",
            "--seed",
            "0x9abc",
            "--threads",
            "1",
            "--frontier-dir",
            "property_frontiers",
        ])
        .assert_success();

    let frontier_path = find_stateful_frontier_artifact(&prj.root().join("property_frontiers"));
    let mut artifact: Value = serde_json::from_slice(
        &std::fs::read(&frontier_path)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", frontier_path.display())),
    )
    .unwrap();
    let second_call = artifact["sequences"][0][0].clone();
    artifact["sequences"][0].as_array_mut().unwrap().push(second_call);
    let mut target_frontier = artifact["frontiers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|frontier| {
            frontier["call_index"] == 0
                && frontier["site"]["opcode_name"] == "ISZERO"
                && frontier["operands"]["lhs"] == "0x0"
                && frontier["operands"]["rhs"] == "0x0"
        })
        .cloned()
        .unwrap_or_else(|| panic!("missing phase frontier in {artifact}"));
    target_frontier["call_index"] = Value::from(1);
    target_frontier["operands"]["lhs"] = Value::from("0x1");
    target_frontier["operands"]["result"] = Value::from(false);
    let target_frontier_id = target_frontier["id"].as_u64().unwrap().to_string();
    *artifact["frontiers"].as_array_mut().unwrap() = vec![target_frontier];
    std::fs::write(&frontier_path, serde_json::to_vec_pretty(&artifact).unwrap())
        .unwrap_or_else(|err| panic!("failed to write {}: {err}", frontier_path.display()));

    cmd.forge_fuse();
    cmd.env("FOUNDRY_INVARIANT_RUNS", "0");
    cmd.args([
        "test",
        "--match-contract",
        "SymbolicInvariantPropertySeed",
        "--invariant-depth",
        "2",
        "--threads",
        "1",
        "--invariant-frontier-dir",
        "property_frontiers",
        "--invariant-corpus-dir",
        "branch_only_corpus",
        "--symbolic-use-fuzz-frontiers",
        "--symbolic-frontier-limit",
        "1",
        "--symbolic-frontier-ids",
        &target_frontier_id,
    ])
    .assert_success();
    cmd.forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--match-contract",
            "SymbolicInvariantPropertySeed",
            "--match-test",
            "invariant_bFirstStoredValue",
            "--corpus-dir",
            "branch_only_corpus",
        ])
        .assert_success();

    cmd.forge_fuse();
    cmd.env("FOUNDRY_INVARIANT_RUNS", "0");
    cmd.env("FOUNDRY_INVARIANT_FAILURE_PERSIST_DIR", "property_failures");
    cmd.env("RUST_LOG", "forge::runner=debug");
    let output = cmd
        .args([
            "test",
            "--match-contract",
            "SymbolicInvariantPropertySeed",
            "--invariant-depth",
            "2",
            "--threads",
            "1",
            "--invariant-frontier-dir",
            "property_frontiers",
            "--invariant-corpus-dir",
            "property_corpus",
            "--symbolic-use-fuzz-frontiers",
            "--symbolic-check-invariant-frontiers",
            "--symbolic-frontier-limit",
            "1",
            "--symbolic-frontier-ids",
            &target_frontier_id,
        ])
        .assert_failure()
        .get_output()
        .clone();
    let stderr = output.stderr_lossy();
    assert!(
        stderr.contains("symbolic invariant frontier candidate search incomplete")
            && stderr.contains("lastCallGas"),
        "stdout={}\nstderr={}",
        output.stdout_lossy(),
        stderr
    );

    for invariant in [
        "invariant_bFirstStoredValue",
        "invariant_cPartialOutcomeIsRetained",
        "invariant_dSecondStoredValue",
    ] {
        let output = cmd
            .forge_fuse()
            .args([
                "fuzz",
                "replay",
                "--match-contract",
                "SymbolicInvariantPropertySeed",
                "--match-test",
                invariant,
                "--corpus-dir",
                "property_corpus",
            ])
            .assert_failure()
            .get_output()
            .clone();
        assert!(
            output.stdout_lossy().contains(invariant),
            "stdout={}\nstderr={}",
            output.stdout_lossy(),
            output.stderr_lossy()
        );
    }

    for invariant in ["invariant_aMutationDoesNotLeak", "invariant_eBooleanReturnIsIgnored"] {
        cmd.forge_fuse()
            .args([
                "fuzz",
                "replay",
                "--match-contract",
                "SymbolicInvariantPropertySeed",
                "--match-test",
                invariant,
                "--corpus-dir",
                "property_corpus",
            ])
            .assert_success();
    }

    let symbolic_cmd = cmd.forge_fuse();
    symbolic_cmd.env("FOUNDRY_INVARIANT_FAILURE_PERSIST_DIR", "symbolic_failures");
    let output = symbolic_cmd
        .args([
            "test",
            "--symbolic",
            "--json",
            "--match-contract",
            "SymbolicInvariantPropertySeed",
            "--match-test",
            "invariant_cPartialOutcomeIsRetained",
            "--symbolic-invariant-depth",
            "2",
        ])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    assert_confirmed_counterexample(&output, "invariant_cPartialOutcomeIsRetained()", false);
}

#[forgetest_init]
fn symbolic_invariant_frontier_seeding_defers_hook(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicInvariantHookSeed.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicInvariantHookTarget {
    uint256 public stored;

    function set(uint256 value) external {
        if (value == 42) return;
        stored = value;
    }
}

contract SymbolicInvariantHookSeed is Test {
    SymbolicInvariantHookTarget target;
    uint256 predicateTouches;

    function setUp() public {
        target = new SymbolicInvariantHookTarget();
        targetContract(address(target));
    }

    function invariant_anchor() public returns (bool) {
        predicateTouches++;
        return false;
    }

    function afterInvariant() public view {
        require(msg.sender == 0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38, "caller");
        if (predicateTouches == 0) assert(target.stored() != 123456789);
    }
}
"#,
    );

    cmd.forge_fuse()
        .args([
            "fuzz",
            "run",
            "--match-contract",
            "SymbolicInvariantHookSeed",
            "--runs",
            "1",
            "--depth",
            "2",
            "--seed",
            "0xdef0",
            "--threads",
            "1",
            "--sender",
            "0x0000000000000000000000000000000000000002",
            "--frontier-dir",
            "hook_frontiers",
        ])
        .assert_success();

    let frontier_path = find_stateful_frontier_artifact(&prj.root().join("hook_frontiers"));
    let mut artifact: Value = serde_json::from_slice(
        &std::fs::read(&frontier_path)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", frontier_path.display())),
    )
    .unwrap();
    let frontier = artifact["frontiers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|frontier| frontier["call_index"] == 0)
        .cloned()
        .unwrap_or_else(|| panic!("missing handler frontier in {artifact}"));
    *artifact["frontiers"].as_array_mut().unwrap() = vec![frontier];
    std::fs::write(&frontier_path, serde_json::to_vec_pretty(&artifact).unwrap())
        .unwrap_or_else(|err| panic!("failed to write {}: {err}", frontier_path.display()));

    cmd.forge_fuse();
    cmd.env("FOUNDRY_INVARIANT_RUNS", "0");
    let seed_output = cmd
        .args([
            "test",
            "--match-contract",
            "SymbolicInvariantHookSeed",
            "--sender",
            "0x0000000000000000000000000000000000000002",
            "--threads",
            "1",
            "--invariant-frontier-dir",
            "hook_frontiers",
            "--invariant-corpus-dir",
            "hook_corpus",
            "--symbolic-use-fuzz-frontiers",
            "--symbolic-check-invariant-frontiers",
            "--symbolic-frontier-limit",
            "1",
        ])
        .assert_success()
        .get_output()
        .clone();
    let corpus_path = prj
        .root()
        .join("hook_corpus")
        .join("SymbolicInvariantHookSeed")
        .join("worker0")
        .join("corpus");
    let corpus_entries = std::fs::read_dir(&corpus_path).map_or(0, |entries| entries.count());
    assert!(
        corpus_entries > 0,
        "empty {}\nstdout={}\nstderr={}",
        corpus_path.display(),
        seed_output.stdout_lossy(),
        seed_output.stderr_lossy()
    );
    cmd.forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--match-contract",
            "SymbolicInvariantHookSeed",
            "--match-test",
            "invariant_anchor",
            "--sender",
            "0x0000000000000000000000000000000000000002",
            "--corpus-dir",
            "hook_corpus",
        ])
        .assert_failure();
}

#[forgetest_init]
fn symbolic_invariant_frontier_seeding_tracks_checkpoint_failures(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicInvariantCheckpointSeed.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicInvariantCheckpointTarget {
    uint256 public stored;
    uint256 public marker;

    function set(uint256 value) external {
        stored = value;
        if (value == 2) marker = 1;
    }
}

contract SymbolicInvariantCheckpointSeed is Test {
    SymbolicInvariantCheckpointTarget target;

    function setUp() public {
        target = new SymbolicInvariantCheckpointTarget();
        targetContract(address(target));
    }

    function invariant_anchor() public view {
        require(target.stored() != 1, "predicate failure");
    }

    function afterInvariant() public view {
        require(target.stored() != 2, "hook failure");
    }
}
"#,
    );

    cmd.forge_fuse()
        .args([
            "fuzz",
            "run",
            "--match-contract",
            "SymbolicInvariantCheckpointSeed",
            "--runs",
            "1",
            "--depth",
            "1",
            "--seed",
            "0x1234",
            "--dictionary-weight",
            "0",
            "--threads",
            "1",
            "--frontier-dir",
            "checkpoint_frontiers",
        ])
        .assert_success();

    let frontier_path = find_stateful_frontier_artifact(&prj.root().join("checkpoint_frontiers"));
    let mut artifact: Value =
        serde_json::from_slice(&std::fs::read(&frontier_path).unwrap()).unwrap();
    let mut frontier = artifact["frontiers"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|frontier| frontier["call_index"] == 0 && frontier["site"]["opcode_name"] == "EQ")
        .max_by_key(|frontier| frontier["site"]["pc"].as_u64())
        .cloned()
        .unwrap_or_else(|| panic!("missing target comparison frontier in {artifact}"));
    frontier["call_index"] = Value::from(1);
    let frontier_id = frontier["id"].as_u64().unwrap().to_string();
    *artifact["frontiers"].as_array_mut().unwrap() = vec![frontier.clone()];

    let mut first_call = artifact["sequences"][0][0].clone();
    let selector = &keccak256(b"set(uint256)")[..4];
    first_call["calldata"] = Value::from(format!("{}{:064x}", hex::encode_prefixed(selector), 1));
    artifact["sequences"][0].as_array_mut().unwrap().insert(0, first_call);
    std::fs::write(&frontier_path, serde_json::to_vec_pretty(&artifact).unwrap()).unwrap();

    cmd.forge_fuse();
    cmd.env("FOUNDRY_INVARIANT_RUNS", "0");
    cmd.env("FOUNDRY_INVARIANT_CHECK_INTERVAL", "1");
    let output = cmd
        .args([
            "test",
            "--json",
            "--match-contract",
            "SymbolicInvariantCheckpointSeed",
            "--invariant-depth",
            "2",
            "--threads",
            "1",
            "--invariant-frontier-dir",
            "checkpoint_frontiers",
            "--invariant-corpus-dir",
            "checkpoint_corpus",
            "--symbolic-use-fuzz-frontiers",
            "--symbolic-check-invariant-frontiers",
            "--symbolic-frontier-limit",
            "1",
            "--symbolic-frontier-ids",
            &frontier_id,
        ])
        .assert_failure()
        .get_output()
        .clone();
    assert!(
        !output.stdout.is_empty(),
        "missing JSON output\nstdout={}\nstderr={}",
        output.stdout_lossy(),
        output.stderr_lossy()
    );
    let result = json_test_result(&output.stdout, "invariant_anchor()");
    assert_eq!(result["invariant_failures"][0]["reason"], "predicate failure");
}

#[forgetest_init]
fn symbolic_import_fuzz_corpus_guides_bounded_symbolic_path(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicImportFuzzCorpus.t.sol",
        r#"
contract SymbolicImportFuzzCorpus {
    function testGuided(uint256 x) public pure {
        if (x != 7) return;
        assert(false);
    }
}
"#,
    );

    let empty_output = forge_stdout(
        &mut cmd,
        [
            "test",
            "--match-test",
            "testGuided",
            "--symbolic-use-fuzz-corpus",
            "--fuzz-corpus-dir",
            "empty_fuzz_corpus",
            "--symbolic-width",
            "1",
            "--json",
        ],
        false,
    );
    let empty_result = json_test_result(&empty_output, "testGuided(uint256)");
    let empty_symbolic = &empty_result["symbolic"];
    assert_eq!(empty_symbolic["status"], "incomplete");
    assert_eq!(empty_symbolic["corpus_seeds"]["used"].as_array().unwrap().len(), 0);

    let selector = &keccak256(b"testGuided(uint256)")[..4];
    let calldata = format!("{}{:064x}", hex::encode_prefixed(selector), 7);
    let corpus_dir = prj
        .root()
        .join("fuzz_corpus")
        .join("SymbolicImportFuzzCorpus")
        .join("testGuided")
        .join("worker0")
        .join("corpus");
    std::fs::create_dir_all(&corpus_dir).unwrap();
    let seed_path = corpus_dir.join("00000000-0000-0000-0000-000000000001-1.json");
    let seed = serde_json::json!([
        {
            "sender": "0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38",
            "target": "0x7FA9385bE102ac3EAc297483Dd6233D62b3e1496",
            "calldata": calldata
        }
    ]);
    std::fs::write(&seed_path, serde_json::to_vec_pretty(&seed).unwrap()).unwrap();

    let output = forge_stdout(
        &mut cmd,
        [
            "test",
            "--match-test",
            "testGuided",
            "--symbolic-use-fuzz-corpus",
            "--fuzz-corpus-dir",
            "fuzz_corpus",
            "--symbolic-width",
            "1",
            "--json",
        ],
        false,
    );
    let result = json_test_result(&output, "testGuided(uint256)");
    let symbolic = &result["symbolic"];
    assert_eq!(symbolic["status"], "fail_counterexample");
    assert_eq!(symbolic["counterexample"]["raw_args"], "7");
    assert_eq!(symbolic["corpus_seeds"]["loaded"], 1);
    assert_eq!(symbolic["corpus_seeds"]["skipped"], 0);
    let used = symbolic["corpus_seeds"]["used"].as_array().unwrap();
    assert_eq!(used.len(), 1);
    assert_eq!(used[0]["calldata"], calldata);
    assert_eq!(std::path::PathBuf::from(used[0]["path"].as_str().unwrap()), seed_path);
}

#[forgetest_init]
fn symbolic_import_fuzz_corpus_prioritizes_seeded_calldata_variant(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicImportFuzzCorpusVariants.t.sol",
        r#"
contract SymbolicImportFuzzCorpusVariants {
    /// forge-config: default.symbolic.default_bytes_lengths = [1, 2]
    function testGuidedBytes(bytes memory data) public pure {
        if (data.length == 1) {
            if (data[0] == 0x11) return;
            return;
        }
        if (data.length != 2) return;
        assert(false);
    }
}
"#,
    );

    let selector = &keccak256(b"testGuidedBytes(bytes)")[..4];
    let calldata = format!(
        "{}{:064x}{:064x}{:0<64}",
        hex::encode_prefixed(selector),
        32,
        2,
        hex::encode([0xaa, 0xbb])
    );
    let unmodeled_calldata = format!(
        "{}{:064x}{:064x}{:0<64}",
        hex::encode_prefixed(selector),
        32,
        3,
        hex::encode([0xcc, 0xdd, 0xee])
    );
    let corpus_dir = prj
        .root()
        .join("fuzz_corpus")
        .join("SymbolicImportFuzzCorpusVariants")
        .join("testGuidedBytes")
        .join("worker0")
        .join("corpus");
    std::fs::create_dir_all(&corpus_dir).unwrap();
    let seed_path = corpus_dir.join("00000000-0000-0000-0000-000000000001-1.json");
    let unmodeled_seed_path = corpus_dir.join("00000000-0000-0000-0000-000000000002-1.json");
    for (path, calldata) in
        [(&seed_path, calldata.as_str()), (&unmodeled_seed_path, unmodeled_calldata.as_str())]
    {
        let seed = serde_json::json!([
            {
                "sender": "0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38",
                "target": "0x7FA9385bE102ac3EAc297483Dd6233D62b3e1496",
                "calldata": calldata
            }
        ]);
        std::fs::write(path, serde_json::to_vec_pretty(&seed).unwrap()).unwrap();
    }

    let output = forge_stdout(
        &mut cmd,
        [
            "test",
            "--match-test",
            "testGuidedBytes",
            "--symbolic-use-fuzz-corpus",
            "--fuzz-corpus-dir",
            "fuzz_corpus",
            "--symbolic-width",
            "2",
            "--json",
        ],
        false,
    );
    let result = json_test_result(&output, "testGuidedBytes(bytes)");
    let symbolic = &result["symbolic"];
    assert_eq!(symbolic["status"], "fail_counterexample");
    assert_eq!(symbolic["corpus_seeds"]["loaded"], 2);
    assert_eq!(symbolic["corpus_seeds"]["skipped"], 0);
    let used = symbolic["corpus_seeds"]["used"].as_array().unwrap();
    assert_eq!(used.len(), 1);
    assert_eq!(used[0]["calldata"], calldata);
    assert_eq!(std::path::PathBuf::from(used[0]["path"].as_str().unwrap()), seed_path);
}

#[forgetest_init]
fn symbolic_import_fuzz_corpus_honors_function_inline_config(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicInlineImportFuzzCorpus.t.sol",
        r#"
contract SymbolicInlineImportFuzzCorpus {
    /// forge-config: default.symbolic.use_fuzz_corpus = true
    function testFuzz_inline(uint256 x) public pure {
        if (x != 7) return;
        assert(false);
    }
}
"#,
    );

    let selector = &keccak256(b"testFuzz_inline(uint256)")[..4];
    let calldata = format!("{}{:064x}", hex::encode_prefixed(selector), 7);
    let corpus_dir = prj
        .root()
        .join("fuzz_corpus")
        .join("SymbolicInlineImportFuzzCorpus")
        .join("testFuzz_inline")
        .join("worker0")
        .join("corpus");
    std::fs::create_dir_all(&corpus_dir).unwrap();
    let seed_path = corpus_dir.join("00000000-0000-0000-0000-000000000001-1.json");
    let seed = serde_json::json!([
        {
            "sender": "0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38",
            "target": "0x7FA9385bE102ac3EAc297483Dd6233D62b3e1496",
            "calldata": calldata
        }
    ]);
    std::fs::write(&seed_path, serde_json::to_vec_pretty(&seed).unwrap()).unwrap();

    let output = forge_stdout(
        &mut cmd,
        [
            "test",
            "--match-test",
            "testFuzz_inline",
            "--fuzz-corpus-dir",
            "fuzz_corpus",
            "--symbolic-width",
            "1",
            "--json",
        ],
        false,
    );
    let result = json_test_result(&output, "testFuzz_inline(uint256)");
    let symbolic = &result["symbolic"];
    assert_eq!(symbolic["status"], "fail_counterexample");
    assert_eq!(symbolic["counterexample"]["raw_args"], "7");
    assert_eq!(symbolic["corpus_seeds"]["loaded"], 1);
    let used = symbolic["corpus_seeds"]["used"].as_array().unwrap();
    assert_eq!(used.len(), 1);
    assert_eq!(used[0]["calldata"], calldata);
}

#[forgetest_init]
fn symbolic_import_fuzz_corpus_fails_on_revert(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicFuzzCorpusReverts.t.sol",
        r#"
import "forge-std/Test.sol";
import {VmSafe} from "forge-std/Vm.sol";

contract Reverter {
    function f(uint256 a) external pure {
        require(a != 9);
    }
}

contract Counter {
    uint256 public number;

    function set(uint256 v) external {
        number = v;
    }
}

contract Deployed {
    uint256 number;

    constructor(Reverter reverter, uint256 a) {
        try reverter.f(a) {
            if (a > 9) number = a;
        } catch {}
    }
}

contract SymbolicFuzzCorpusReverts is Test {
    Reverter reverter;
    Counter counter;
    uint256 number;

    function setUp() public {
        reverter = new Reverter();
        counter = new Counter();
    }

    function onStore(address, bytes32, bytes32, bytes32 newValue) external pure {
        require(uint256(newValue) != 42);
    }

    function onStoreHalt(address, bytes32, bytes32, bytes32 newValue) external pure {
        if (uint256(newValue) == 42) {
            assembly {
                invalid()
            }
        }
    }

    function onStoreCheatcodeError(address, bytes32, bytes32, bytes32 newValue) external {
        if (uint256(newValue) == 9) {
            try reverter.f(9) {} catch {}
            vm.expectRevert("expected");
            reverter.f(9);
        }
    }

    function testFuzz_require(uint256 a) public pure {
        require(a != 42);
    }

    function testFuzz_overflow(uint256 a, uint256 b) public pure {
        uint256 c = a + b;
        c;
    }

    function testFuzz_assume(uint256 a) public pure {
        vm.assume(a != 42);
    }

    function checkRequire(uint256 a) public pure {
        require(a != 42);
    }

    /// forge-config: default.fuzz.fail_on_revert = false
    function testFuzz_externalRevert(uint256 a) public view {
        reverter.f(a);
    }

    /// forge-config: default.fuzz.fail_on_revert = false
    function testFuzz_ownRevert(uint256 a) public pure {
        require(a != 42);
    }

    /// forge-config: default.fuzz.fail_on_revert = false
    function testFuzz_caughtExternalRevert(uint256 a) public view {
        try reverter.f(a) {} catch {}
        assertTrue(a != 9);
    }

    // The wrong revert for 9 is ignored, but not that the call succeeds for other inputs.
    /// forge-config: default.fuzz.fail_on_revert = false
    function testFuzz_expectRevert(uint256 a) public {
        vm.expectRevert("expected");
        reverter.f(a);
    }

    /// forge-config: default.fuzz.fail_on_revert = false
    function testFuzz_expectRevertTransfer(uint256 value) public {
        vm.expectRevert("expected");
        (bool success,) = address(0xBEEF).call{value: value}("");
        assertTrue(success);
    }

    /// forge-config: default.fuzz.fail_on_revert = false
    function testFuzz_expectRevertDeployCode(uint256 a) public {
        vm.expectRevert("expected");
        vm.deployCode("SymbolicFuzzCorpusReverts.t.sol:Deployed", abi.encode(reverter, a));
    }

    /// forge-config: default.fuzz.fail_on_revert = false
    function testFuzz_storageHookRevert(uint256 a) public {
        vm.registerSstoreHook(address(counter), this.onStore.selector);
        counter.set(a);
    }

    /// forge-config: default.fuzz.fail_on_revert = false
    function testFuzz_ownStorageHookRevert(uint256 a) public {
        vm.registerSstoreHook(address(this), this.onStore.selector);
        number = a;
    }

    // Forge names the reverting frame, not a halting callback, so the revert is ignored.
    /// forge-config: default.fuzz.fail_on_revert = false
    function testFuzz_storageHookHalt(uint256 a) public {
        vm.registerSstoreHook(address(counter), this.onStoreHalt.selector);
        counter.set(a);
    }

    /// forge-config: default.fuzz.fail_on_revert = false
    function testFuzz_storageHookCheatcodeError(uint256 a) public {
        vm.registerSstoreHook(address(counter), this.onStoreCheatcodeError.selector);
        counter.set(a);
        assertTrue(a != 42);
    }

    // The hooked contract, not the callback, is the `vm.assumeNoRevert` reverter.
    function testFuzz_storageHookAssumedRevert(uint256 a) public {
        vm.registerSstoreHook(address(counter), this.onStore.selector);
        vm.assumeNoRevert(VmSafe.PotentialRevert({reverter: address(counter), partialMatch: true, revertData: ""}));
        counter.set(a);
    }
}
"#,
    );

    let output = forge_stdout(
        &mut cmd,
        [
            "test",
            "--symbolic",
            "--symbolic-use-fuzz-corpus",
            "--fuzz-corpus-dir",
            "fuzz_corpus",
            "--json",
        ],
        false,
    );
    let status = |test| json_test_result(&output, test)["symbolic"]["status"].clone();
    let raw_args =
        |test| json_test_result(&output, test)["symbolic"]["counterexample"]["raw_args"].clone();
    assert_eq!(status("testFuzz_require(uint256)"), "fail_counterexample");
    assert_eq!(raw_args("testFuzz_require(uint256)"), "42");
    assert_eq!(status("testFuzz_overflow(uint256,uint256)"), "fail_counterexample");
    assert_eq!(status("testFuzz_ownRevert(uint256)"), "fail_counterexample");
    assert_eq!(raw_args("testFuzz_ownRevert(uint256)"), "42");
    assert_eq!(status("testFuzz_assume(uint256)"), "pass");
    assert_eq!(status("checkRequire(uint256)"), "pass");
    assert_eq!(status("testFuzz_externalRevert(uint256)"), "pass");
    assert_eq!(status("testFuzz_caughtExternalRevert(uint256)"), "pass");
    assert_eq!(status("testFuzz_expectRevert(uint256)"), "fail_counterexample");
    assert_eq!(status("testFuzz_expectRevertTransfer(uint256)"), "fail_counterexample");
    assert_eq!(status("testFuzz_expectRevertDeployCode(uint256)"), "fail_counterexample");
    assert_eq!(status("testFuzz_storageHookRevert(uint256)"), "fail_counterexample");
    assert_eq!(raw_args("testFuzz_storageHookRevert(uint256)"), "42");
    assert_eq!(status("testFuzz_ownStorageHookRevert(uint256)"), "fail_counterexample");
    assert_eq!(raw_args("testFuzz_ownStorageHookRevert(uint256)"), "42");
    assert_eq!(status("testFuzz_storageHookHalt(uint256)"), "pass");
    assert_eq!(status("testFuzz_storageHookCheatcodeError(uint256)"), "fail_counterexample");
    assert_eq!(raw_args("testFuzz_storageHookCheatcodeError(uint256)"), "42");
    assert_eq!(status("testFuzz_storageHookAssumedRevert(uint256)"), "pass");
}

#[forgetest_init]
fn symbolic_invariant_respects_sequence_depth(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicInvariantDepth.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicDepthTarget {
    uint256 public value;

    function arm(uint256 x) external {
        if (x == 1) {
            value = 1;
        }
    }

    function trip(uint256 x) external {
        if (value == 1 && x == 2) {
            value = 2;
        }
    }
}

contract SymbolicInvariantDepth is Test {
    SymbolicDepthTarget target;

    function setUp() public {
        target = new SymbolicDepthTarget();
        targetContract(address(target));
    }

    /// forge-config: default.symbolic.invariant_depth = 2
    function invariant_valueBelowTwo() public view {
        assert(target.value() < 2);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_test("invariant_valueBelowTwo"))).failure().stdout_eq(str![
        [r#"
...
Ran 1 test for test/SymbolicInvariantDepth.t.sol:SymbolicInvariantDepth
[FAIL: panic: assertion failed (0x01)]
	[Sequence] (original: 2, shrunk: 2)
		[SENDER] [SENDER] calldata=arm(uint256) args=[1]
		[SENDER] [SENDER] calldata=trip(uint256) args=[2]
 invariant_valueBelowTwo() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]
    ]);
}

#[forgetest_init]
fn symbolic_invariant_uses_target_sender(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicInvariantSender.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicSenderTarget {
    address public lastSender;

    function touch(uint256 x) external {
        if (x == 3) {
            lastSender = msg.sender;
        }
    }
}

contract SymbolicInvariantSender is Test {
    SymbolicSenderTarget target;
    address constant BOB = address(0xB0B);

    function setUp() public {
        target = new SymbolicSenderTarget();
        targetContract(address(target));
        targetSender(BOB);
    }

    function invariant_senderIsNotBob() public view {
        assert(target.lastSender() != BOB);
    }
}
"#,
    );

    let stdout = assert_symbolic_witness(cmd.args(symbolic_test("invariant_senderIsNotBob")))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicInvariantSender.t.sol:SymbolicInvariantSender
[FAIL: panic: assertion failed (0x01)]
	[Sequence] (original: 1, shrunk: 1)
		[SENDER] [SENDER] calldata=touch(uint256) [ARGS]
 invariant_senderIsNotBob() ([METRICS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]])
        .get_output()
        .stdout_lossy();

    assert!(
        stdout.to_lowercase().contains("sender=0x0000000000000000000000000000000000000b0b"),
        "{stdout}"
    );
}
#[forgetest_init]
fn symbolic_soundness_hardening_regressions(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicSoundnessHardening.t.sol",
        r#"
import "forge-std/Test.sol";

interface SvmDynamic {
    function createUint(uint256 bits, string calldata name) external returns (uint256);
    function createInt(uint256 bits, string calldata name) external returns (int256);
}

contract DelegateTarget {
    function noop() external {}
}

contract SymbolicSoundnessHardening is Test {
    address constant SVM_ADDRESS = address(0xF3993A62377BCd56AE39D773740A5390411E8BC9);

    mapping(uint256 => uint256) values;
    DelegateTarget target;

    function setUp() public {
        target = new DelegateTarget();
    }

    function checkConstrainedStorageKeyUsesConcreteSlot(uint256 key) public {
        values[7] = 0xbeef;
        vm.assume(key == 7);
        assertEq(values[key], 0xbeef);
    }

    function checkRandomUintRejectsOversizedBits() public {
        vm.randomUint(257);
    }

    function checkCreateUintRejectsOversizedBits() public {
        SvmDynamic(SVM_ADDRESS).createUint(257, "too-wide");
    }

    function checkCreateIntRejectsOversizedBits() public {
        SvmDynamic(SVM_ADDRESS).createInt(300, "too-wide");
    }

    function checkPrankDelegatecall() public {
        vm.prank(address(0xB0B));
        (bool ok,) = address(target).delegatecall(abi.encodeWithSignature("noop()"));
        assertTrue(ok);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicSoundnessHardening")))
    .failure()
    .stdout_eq(str![[r#"
...
Ran 5 tests for test/SymbolicSoundnessHardening.t.sol:SymbolicSoundnessHardening
[PASS] checkConstrainedStorageKeyUsesConcreteSlot(uint256) ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic svm.create integer bits] checkCreateIntRejectsOversizedBits() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic svm.create integer bits] checkCreateUintRejectsOversizedBits() ([METRICS])
[PASS] checkPrankDelegatecall() ([METRICS])
[FAIL: incomplete symbolic execution (Stuck): unsupported symbolic execution feature: symbolic randomUint bits] checkRandomUintRejectsOversizedBits() ([METRICS])
Suite result: FAILED. 2 passed; 3 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_invalid_jumps_revert_current_frame(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicInvalidJump.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicInvalidJump is Test {
    address constant INVALID_JUMP = address(0x1000);
    address constant INVALID_JUMPI = address(0x2000);
    address constant SYMBOLIC_DESTINATION = address(0x3000);

    function setUp() public {
        vm.etch(INVALID_JUMP, hex"6001600055600856");
        vm.etch(INVALID_JUMPI, hex"60003560085700");
        vm.etch(SYMBOLIC_DESTINATION, hex"6020356000355700");
    }

    function checkInvalidJumpRevertsFrame(uint256) public {
        (bool ok, bytes memory data) = INVALID_JUMP.call("");
        assertFalse(ok);
        assertEq(data.length, 0);
        assertEq(vm.load(INVALID_JUMP, bytes32(0)), bytes32(0));
    }

    function checkUntakenInvalidJumpiFallsThrough(uint256) public {
        (bool ok, bytes memory data) = INVALID_JUMPI.call(abi.encode(uint256(0)));
        assertTrue(ok);
        assertEq(data.length, 0);
    }

    function checkTakenInvalidJumpiRevertsFrame(uint256 condition) public {
        vm.assume(condition != 0);
        (bool ok, bytes memory data) = INVALID_JUMPI.call(abi.encode(condition));
        assertFalse(ok);
        assertEq(data.length, 0);
    }

    function checkSymbolicInvalidJumpiBranches(uint256 condition) public {
        (bool ok, bytes memory data) = INVALID_JUMPI.call(abi.encode(condition));
        assertEq(ok, condition == 0);
        assertEq(data.length, 0);
    }

    function checkUntakenJumpiIgnoresSymbolicDestination(uint256 destination) public {
        (bool ok, bytes memory data) =
            SYMBOLIC_DESTINATION.call(abi.encode(destination, uint256(0)));
        assertTrue(ok);
        assertEq(data.length, 0);
    }
}
"#,
    );

    assert_symbolic_witness(cmd.args(symbolic_contract("SymbolicInvalidJump")))
        .success()
        .stdout_eq(str![[r#"
...
Ran 5 tests for test/SymbolicInvalidJump.t.sol:SymbolicInvalidJump
[PASS] checkInvalidJumpRevertsFrame(uint256) ([METRICS])
[PASS] checkSymbolicInvalidJumpiBranches(uint256) ([METRICS])
[PASS] checkTakenInvalidJumpiRevertsFrame(uint256) ([METRICS])
[PASS] checkUntakenInvalidJumpiFallsThrough(uint256) ([METRICS])
[PASS] checkUntakenJumpiIgnoresSymbolicDestination(uint256) ([METRICS])
Suite result: ok. 5 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn symbolic_bounded_fixed_point_round_trip(prj: _, cmd: _) {
    prj.add_test(
        "FixedPointRoundTrip.t.sol",
        r#"
interface Vm {
    function assume(bool condition) external pure;
    function prank(address sender) external;
    function setArbitraryStorage(address target, bool overwrite) external;
    function store(address target, bytes32 slot, bytes32 value) external;
}

contract OptInTarget {
    uint256 public cpt;
    uint256 public rebasingCredits;
    uint256 public nonRebasingSupply;
    mapping(address => uint256) public credits;
    mapping(address => uint256) public fixedCpt;
    mapping(address => uint8) public state;
    mapping(address => address) public yieldFrom;

    function balanceOf(address account) public view returns (uint256) {
        uint8 accountState = state[account];
        require(accountState <= 4);
        if (accountState == 3) return credits[account];
        uint256 rate = fixedCpt[account];
        uint256 balance = credits[account] * 1e18 / (rate == 0 ? cpt : rate);
        if (accountState == 4) return balance - credits[yieldFrom[account]];
        return balance;
    }

    function toInt(uint256 value) internal pure returns (int256) {
        require(value <= uint256(type(int256).max));
        return int256(value);
    }

    function toUint(int256 value) internal pure returns (uint256) {
        require(value >= 0);
        return uint256(value);
    }

    function optOut() external {
        require(fixedCpt[msg.sender] == 0);
        require(state[msg.sender] == 0 || state[msg.sender] == 2);
        uint256 oldCredits = credits[msg.sender];
        uint256 balance = balanceOf(msg.sender);
        credits[msg.sender] = balance;
        fixedCpt[msg.sender] = 1e18;
        state[msg.sender] = 1;
        int256 creditDiff = -toInt(oldCredits);
        int256 supplyDiff = toInt(balance);
        if (creditDiff != 0) rebasingCredits = toUint(toInt(rebasingCredits) + creditDiff);
        if (supplyDiff != 0) nonRebasingSupply = toUint(toInt(nonRebasingSupply) + supplyDiff);
    }

    function optIn() external {
        uint256 balance = balanceOf(msg.sender);
        require(fixedCpt[msg.sender] > 0 || credits[msg.sender] == 0);
        require(state[msg.sender] == 0 || state[msg.sender] == 1);
        uint256 newCredits = (balance * cpt + 1e18 - 1) / 1e18;
        credits[msg.sender] = newCredits;
        fixedCpt[msg.sender] = 0;
        state[msg.sender] = 2;
        int256 creditDiff = toInt(newCredits);
        int256 supplyDiff = -toInt(balance);
        if (creditDiff != 0) rebasingCredits = toUint(toInt(rebasingCredits) + creditDiff);
        if (supplyDiff != 0) nonRebasingSupply = toUint(toInt(nonRebasingSupply) + supplyDiff);
    }
}

contract FixedPointRoundTripTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    OptInTarget target;

    function setUp() public {
        target = new OptInTarget();
        vm.setArbitraryStorage(address(target), true);
    }

    function checkFullWidthRoundTrip(uint256 balance, uint256 cpt) external pure {
        require(cpt >= 1e18);
        uint256 credits = (balance * cpt + 1e18 - 1) / 1e18;
        assert(credits * 1e18 / cpt == balance);
    }

    function checkFullWidthOptIn(address account) external {
        vm.assume(target.cpt() >= 1e18);
        uint256 fixedCpt = target.fixedCpt(account);
        vm.assume(fixedCpt == 0 || fixedCpt == 1e18);
        uint256 balance = target.balanceOf(account);
        vm.prank(account);
        target.optIn();
        assert(target.balanceOf(account) == balance);
        assert(target.fixedCpt(account) == 0);
        assert(target.state(account) == 2);
    }

    function checkFullWidthOptOut(address account) external {
        vm.assume(target.cpt() >= 1e18);
        uint256 balance = target.balanceOf(account);
        vm.prank(account);
        target.optOut();
        assert(target.balanceOf(account) == balance);
        assert(target.fixedCpt(account) == 1e18);
        assert(target.state(account) == 1);
    }

    function testOptOutConcreteWitnessAtCreditLimit() external {
        address account = address(0xB0B);
        uint256 credits = type(uint256).max / 1e18;
        uint256 rate = 1e18 + 1;
        uint256 balance = credits * 1e18 / rate;
        vm.store(address(target), bytes32(uint256(0)), bytes32(rate));
        vm.store(address(target), bytes32(uint256(1)), bytes32(credits));
        vm.store(address(target), bytes32(uint256(2)), bytes32(uint256(0)));
        vm.store(address(target), keccak256(abi.encode(account, uint256(3))), bytes32(credits));
        vm.store(address(target), keccak256(abi.encode(account, uint256(4))), bytes32(uint256(0)));
        vm.store(address(target), keccak256(abi.encode(account, uint256(5))), bytes32(uint256(2)));
        this.checkFullWidthOptOut(account);
        assert(target.credits(account) == balance);
        assert(target.rebasingCredits() == 0);
        assert(target.nonRebasingSupply() == balance);
    }

    function testOptInConcreteWitnessAboveUint128() external {
        address account = address(0xB0B);
        uint256 balance = uint256(type(uint128).max) + 1;
        vm.store(address(target), bytes32(uint256(0)), bytes32(uint256(1e18)));
        vm.store(address(target), bytes32(uint256(1)), bytes32(uint256(0)));
        vm.store(address(target), bytes32(uint256(2)), bytes32(balance));
        vm.store(address(target), keccak256(abi.encode(account, uint256(3))), bytes32(balance));
        vm.store(address(target), keccak256(abi.encode(account, uint256(4))), bytes32(uint256(1e18)));
        vm.store(address(target), keccak256(abi.encode(account, uint256(5))), bytes32(uint256(1)));
        this.checkFullWidthOptIn(account);
        assert(target.credits(account) == balance);
        assert(target.rebasingCredits() == balance);
        assert(target.nonRebasingSupply() == 0);
    }

    function checkUncheckedRounding(uint256 cpt) external pure {
        require(cpt >= 1e18);
        unchecked {
            uint256 credits = (cpt + 1e18 - 1) / 1e18;
            assert(credits * 1e18 / cpt == 1);
        }
    }

    function testOptInConcreteWitness() external {
        address account = address(0xB0B);
        vm.store(address(target), bytes32(uint256(0)), bytes32(uint256(1e18 + 1)));
        vm.store(address(target), bytes32(uint256(1)), bytes32(uint256(100)));
        vm.store(address(target), bytes32(uint256(2)), bytes32(uint256(1)));
        vm.store(address(target), keccak256(abi.encode(account, uint256(3))), bytes32(uint256(1)));
        vm.store(address(target), keccak256(abi.encode(account, uint256(4))), bytes32(uint256(1e18)));
        vm.store(address(target), keccak256(abi.encode(account, uint256(5))), bytes32(uint256(1)));
        this.checkFullWidthOptIn(account);
        assert(target.credits(account) == 2);
        assert(target.rebasingCredits() == 102);
        assert(target.nonRebasingSupply() == 0);
    }

    function checkLowRate(uint128 balance) external pure {
        require(balance > 0 && balance < 100);
        uint256 credits = (uint256(balance) * 1 + 2 - 1) / 2;
        assert(credits * 2 / 1 == balance);
    }

    function checkUncheckedConstantProduct(uint256 value) external pure {
        unchecked {
            assert(value * 1e18 / 1e18 == value);
        }
    }

    function checkWrapping(uint256 balance) external pure {
        require(balance >= 1 << 255);
        unchecked {
            uint256 credits = (balance * 2 + 2 - 1) / 2;
            assert(credits * 2 / 2 == balance);
        }
    }
}
"#,
    );
    for (test, signature) in [
        ("checkFullWidthRoundTrip", "checkFullWidthRoundTrip(uint256,uint256)"),
        ("checkFullWidthOptIn", "checkFullWidthOptIn(address)"),
        ("checkFullWidthOptOut", "checkFullWidthOptOut(address)"),
    ] {
        // Under isolation the pranked call bumps its sender's nonce, so the prank forks the
        // sender over every known account and the full-width checks take over 1024 paths. A
        // nonce bump deferred until a candidate's nonce is read would drop this budget and the
        // test's timeout override in `.config/nextest.toml`.
        let output = forge_stdout(
            &mut cmd,
            [
                "test",
                "--symbolic",
                "--json",
                "--optimize",
                "--symbolic-timeout",
                "30",
                "--symbolic-max-paths",
                "2048",
                "--match-test",
                test,
            ],
            true,
        );
        assert_pass(&output, signature, true);
    }
    cmd.forge_fuse()
        .args(["test", "--optimize", "--match-test", "testOpt(In|Out)ConcreteWitness"])
        .assert_success();

    for (test, signature) in [
        ("checkLowRate", "checkLowRate(uint128)"),
        ("checkWrapping", "checkWrapping(uint256)"),
        ("checkUncheckedRounding", "checkUncheckedRounding(uint256)"),
        ("checkUncheckedConstantProduct", "checkUncheckedConstantProduct(uint256)"),
    ] {
        let output = forge_stdout(
            &mut cmd,
            [
                "test",
                "--symbolic",
                "--json",
                "--optimize",
                "--symbolic-timeout",
                "30",
                "--match-test",
                test,
            ],
            false,
        );
        let result = json_test_result(&output, signature);
        assert_eq!(result["symbolic"]["status"], "fail_counterexample");
    }
}

#[forgetest_init]
fn symbolic_independently_bounded_fixed_point_round_trip(prj: _, cmd: _) {
    prj.add_test(
        "FixedPointRoundTrip.t.sol",
        r#"
contract FixedPointRoundTripTest {
    function checkRoundTrip(uint128 balance, uint256 rate) external pure {
        require(balance > 0 && balance < type(uint128).max);
        require(rate >= 1e18 && rate <= 1e27);
        unchecked {
            uint256 rounded = (uint256(balance) * rate + 1e18 - 1) / 1e18;
            assert(rounded * 1e18 / rate == balance);
        }
    }

}
"#,
    );

    cmd.args(symbolic_test("checkRoundTrip")).assert_success();
}

#[forgetest_init]
fn symbolic_rounded_product_relations(prj: _, cmd: _) {
    prj.add_test(
        "RoundedProduct.t.sol",
        r#"
contract RoundedProductTest {
    function checkFloorError(uint256 value) external pure {
        uint256 rounded = value / 37 * 37;
        assert(rounded <= value);
        assert(value - rounded < 37);
    }

    function checkDividendRelation(uint256 value) external pure {
        require(value <= type(uint256).max - 36);
        uint256 dividend = value + 36;
        uint256 rounded = dividend / 37 * 37;
        assert(rounded <= dividend);
        assert(dividend - rounded < 37);
    }

    function checkWrappingDividendRelation(uint256 value) external pure {
        unchecked {
            uint256 dividend = value + 36;
            uint256 rounded = dividend / 37 * 37;
            assert(rounded <= dividend);
            assert(dividend - rounded < 37);
        }
    }

    function checkCeilingError(uint256 value) external pure {
        uint256 rounded = (value + 36) / 37 * 37;
        assert(rounded >= value);
        assert(rounded - value < 37);
    }

    function checkCeilingRoundTrip(uint128 value, uint128 rate) external pure {
        require(rate >= 37);
        uint256 rounded = (uint256(value) * rate + 36) / 37 * 37;
        assert(rounded / rate == value);
    }

    function checkCeilingIsNotExact(uint256 value) external pure {
        require(value < 100);
        uint256 rounded = (value + 36) / 37 * 37;
        assert(rounded == value);
    }

    function checkWrappingCeiling(uint256 value) external pure {
        unchecked {
            uint256 rounded = (value + 36) / 37 * 37;
            assert(rounded >= value);
        }
    }

    function checkReversedFloorError(uint256 value) external pure {
        unchecked {
            uint256 rounded = value / 37 * 37;
            assert(rounded - value < 37);
        }
    }

    function checkSymbolicDivisorFacts(uint256 value, uint256 divisor) external pure {
        if (divisor == 0) return;
        uint256 rounded;
        assembly {
            rounded := mul(div(value, divisor), divisor)
        }
        assert(value % divisor < divisor);
        assert(rounded <= value);
    }

    function checkEuclideanIdentities(uint256 value) external pure {
        assert(value / 7 * 7 + value % 7 == value);
        assert(value - value % 1e18 == value / 1e18 * 1e18);
    }

    // The checked addition cannot overflow because the sum is exactly `value`.
    function checkSymbolicEuclideanIdentity(uint256 value, uint256 divisor) external pure {
        if (divisor == 0) return;
        assert(value / divisor * divisor + value % divisor == value);
    }

    function euclideanSum(uint256 value, uint256 divisor, uint256 other)
        external
        pure
        returns (uint256)
    {
        return value / divisor * divisor + value % other;
    }

    // Another divisor's remainder can push the sum past the word, so the guard must not match it.
    function checkMixedEuclideanSum(uint256 value, uint256 divisor, uint256 other) external view {
        if (divisor == 0 || other == 0) return;
        (bool ok,) =
            address(this).staticcall(abi.encodeCall(this.euclideanSum, (value, divisor, other)));
        assert(ok);
    }

    function checkNarrowFloorError(uint128 value) external pure {
        uint128 rounded = value / 1000 * 1000;
        assert(rounded <= value);
    }

    function checkNestedConstantQuotient(uint256 value) external pure {
        assert(value / 1e9 / 1e9 == value / 1e18);
    }

    // Equality orders two quotients by a stable hash, which puts this nested side on the right.
    function checkReversedNestedConstantQuotient(uint256 value) external pure {
        assert(value / 21 == value / 3 / 7);
    }

    function checkThreeLevelNestedQuotient(uint256 value) external pure {
        assert(value / 10 / 10 / 10 == value / 1000);
    }

    function checkXorThreeLevelNestedQuotient(uint256 x, uint256 k) external pure {
        uint256 y = x ^ k;
        assert(y / 1e6 / 1e6 / 1e6 == y / 1e18);
    }

    function checkMixedShiftNestedQuotient(uint256 value) external pure {
        assert((value / 10) >> 1 == value / 20);
        assert((value >> 1) / 10 == value / 20);
    }

    function checkRefactoredNestedQuotient(uint256 value) external pure {
        assert(value / 2 / 15 == value / 3 / 10);
    }

    function checkSymbolicInnerNestedQuotient(uint256 value, uint256 d) external pure {
        require(d > 0);
        assert(((value / d) / 10) / 2 == (value / d) / 20);
    }

    // Keeping nested quotients un-folded in `SymExpr` preserves quotient-level bounds and
    // Euclidean/rounding identities on the intermediate quotient.
    function checkWeekQuotientBounds(uint256 ts, uint256 rate) external pure {
        uint256 day = (ts ^ rate) / 86400;
        assert(day / 7 * 7 <= day && day / 7 <= day);
    }

    function checkXorQuotientEuclidean(uint256 x, uint256 k) external pure {
        unchecked {
            uint256 y = (x ^ k) / 10;
            assert((y / 7) * 7 + y % 7 == y);
        }
    }

    function checkHalfUpRoundedQuotient(uint128 a) external pure {
        uint256 r = (uint256(a) * 1e27 + 5e26) / 1e27;
        assert(r / 1e9 == uint256(a) / 1e9);
    }

    function checkNestedQuotientIsNotFiner(uint256 value) external pure {
        assert(value / 1e9 / 1e9 == value / 1e17);
    }

    function checkNestedQuotientOfOtherValue(uint256 value, uint256 other) external pure {
        assert(value / 1e9 / 1e9 == other / 1e18);
    }

    // The divisors' product wraps to `2**129 + 1`, which must not stand in for it.
    function checkWrappedNestedDivisor(uint256 value) external pure {
        assert(value / (2 ** 128 + 1) / (2 ** 128 + 1) == value / (2 ** 129 + 1));
    }

    // The divisors' product is exactly `2**256 - 1`, so `value == type(uint256).max` yields `1`.
    function checkNearOverflowNestedQuotient(uint256 value) external pure {
        assert(
            value / 3 / 0x5555555555555555555555555555555555555555555555555555555555555555 == 0
        );
    }

    function checkMismatchedMixedShiftQuotient(uint256 value) external pure {
        assert((value / 10) >> 1 == value / 21);
    }

    // A fee that is itself a constant division keeps its Euclidean and ceiling relations.
    function checkNestedFeeEuclideanIdentity(uint128 amount, uint16 bps) external pure {
        require(bps <= 10000);
        uint256 fee = uint256(amount) * bps / 10000;
        assert(fee / 3 * 3 + fee % 3 == fee);
    }

    function checkNestedFeeCeiling(uint128 amount, uint16 bps) external pure {
        require(bps <= 10000);
        uint256 fee = uint256(amount) * bps / 10000;
        assert((fee + 2) / 3 >= fee / 3);
    }

    function checkBasisPointsFee(uint64 amount, uint16 bps) external pure {
        require(bps <= 10000);
        assert(uint256(amount) * bps / 10000 <= amount);
    }

    function checkSlippageMinimum(uint64 amount, uint16 bps) external pure {
        require(bps <= 10000);
        assert(uint256(amount) * (10000 - bps) / 10000 <= amount);
    }

    mapping(address => uint256) balances;

    function checkTransferConservation(address from, address to, uint256 amount) external {
        uint256 fromBefore = balances[from];
        uint256 toBefore = balances[to];
        require(fromBefore >= amount);
        balances[from] = fromBefore - amount;
        balances[to] += amount;
        unchecked {
            assert(balances[from] + balances[to] == fromBefore + toBefore);
        }
    }

    function checkExactTickSpacing(uint24 tick, uint24 spacing) external pure {
        require(spacing > 0);
        require(tick % spacing == 0);
        assert(tick / spacing * spacing == tick);
    }

    // The checked product's overflow guard divides the rounded product by the quotient.
    function checkExactLot(uint256 amount, uint128 lot) external pure {
        require(lot != 0);
        require(amount % lot == 0);
        assert(amount / lot * lot == amount);
    }

    function checkExactConstantLot(uint256 amount) external pure {
        require(amount % 1e6 == 0);
        assert(amount / 1e6 * 1e6 == amount);
    }

    function checkExactGranularity(uint256 amount, uint256 granularity) external pure {
        require(granularity != 0);
        require(amount % granularity == 0);
        assert(amount == (amount / granularity) * granularity);
    }

    function checkExactEarlyReturn(uint256 x, uint256 d) external pure {
        if (d == 0) return;
        if (x % d != 0) return;
        assert(x / d * d == x);
    }

    function checkExactAssembly(uint256 x, uint256 d) external pure {
        bool ok = true;
        assembly {
            if iszero(iszero(d)) {
                if iszero(mod(x, d)) { ok := eq(mul(div(x, d), d), x) }
            }
        }
        assert(ok);
    }

    function checkExactDownstream(uint256 x, uint256 d) external pure {
        require(d != 0);
        require(x % d == 0);
        uint256 q = x / d;
        assert(q * d == x && q <= x);
    }

    // The guard `d == 0 || x % d == 0` and a separate `d != 0` make `x` a multiple of `d`.
    function checkExactGuard(uint256 x, uint256 d) external pure {
        require(d != 0);
        bool ok = true;
        assembly {
            if or(iszero(d), iszero(mod(x, d))) { ok := eq(mul(div(x, d), d), x) }
        }
        assert(ok);
    }

    // Divisibility must not hide the rounded product from the enclosing quotient.
    function checkExactCeilingRoundTrip(uint128 value, uint128 rate) external pure {
        require(rate >= 37);
        require((uint256(value) * rate + 36) % 37 == 0);
        uint256 rounded = (uint256(value) * rate + 36) / 37 * 37;
        assert(rounded / rate == value);
    }

    // Divisibility must not fold the remainder before `x - x % d` becomes `(x / d) * d`.
    function checkExactRemainderSubtractionQuotient(uint256 x, uint8 d) external pure {
        require(d != 0);
        require(x >= 256);
        require(x % d == 0);
        unchecked {
            uint256 rounded = x - x % d;
            assert(rounded / (x / d) == d);
        }
    }

    function checkExactConverse(uint256 x, uint256 d) external pure {
        require(d != 0);
        require(x / d * d == x);
        assert(x % d == 0);
    }

    function checkExactWithoutDivisibility(uint256 x, uint256 d) external pure {
        require(d != 0);
        assert(x / d * d == x);
    }

    function checkExactOtherDivisor(uint256 x, uint256 d, uint256 e) external pure {
        require(d != 0 && e != 0);
        require(x % e == 0);
        assert(x / d * d == x);
    }

    // EVM `mod(x, 0)` is zero, so a zero divisor passes the check but rounds `x` down to zero.
    function checkExactZeroDivisor(uint256 x, uint256 d) external pure {
        bool ok = true;
        assembly {
            if iszero(mod(x, d)) { ok := eq(mul(div(x, d), d), x) }
        }
        assert(ok);
    }

    // `flag || d == 0 || x % d == 0` holds without divisibility.
    function checkExactThreeWayCheck(uint256 x, uint256 d, bool flag) external pure {
        require(d != 0);
        bool ok = true;
        assembly {
            if or(flag, or(iszero(d), iszero(mod(x, d)))) { ok := eq(mul(div(x, d), d), x) }
        }
        assert(ok);
    }

    // `d == 0 || x % 7 == 0` says nothing about multiples of `d`.
    function checkExactMismatchedDivisor(uint256 x, uint256 d) external pure {
        require(d != 0);
        bool ok = true;
        assembly {
            if or(iszero(d), iszero(mod(x, 7))) { ok := eq(mul(div(x, d), d), x) }
        }
        assert(ok);
    }

    // Nor does it make `x` a multiple of 7 when `d` is zero.
    function checkExactMismatchedZeroCheck(uint256 x, uint256 d) external pure {
        bool ok = true;
        assembly {
            if or(iszero(d), iszero(mod(x, 7))) { ok := eq(mul(div(x, 7), 7), x) }
        }
        assert(ok);
    }

    function checkExactBoundedConverse(uint256 x, uint256 d) external pure {
        require(d != 0);
        require(x / d * d <= x);
        assert(x % d == 0);
    }
}
"#,
    );
    for (optimized, via_ir) in [(false, false), (true, false), (true, true)] {
        prj.update_config(|config| {
            config.optimizer = Some(optimized);
            config.via_ir = via_ir;
        });
        let output = forge_stdout(
            &mut cmd,
            [
                "test",
                "--symbolic",
                "--json",
                "--symbolic-timeout",
                "30",
                "--match-test",
                "check(Exact(TickSpacing|Lot|ConstantLot|Granularity|EarlyReturn|Assembly|Downstream|Guard|CeilingRoundTrip|RemainderSubtractionQuotient|Converse)|FloorError|DividendRelation|WrappingDividendRelation|CeilingError|CeilingRoundTrip|SymbolicDivisorFacts|EuclideanIdentities|SymbolicEuclideanIdentity|NarrowFloorError|NestedConstantQuotient|ReversedNestedConstantQuotient|ThreeLevelNestedQuotient|XorThreeLevelNestedQuotient|MixedShiftNestedQuotient|RefactoredNestedQuotient|SymbolicInnerNestedQuotient|WeekQuotientBounds|XorQuotientEuclidean|HalfUpRoundedQuotient|NestedFeeEuclideanIdentity|NestedFeeCeiling|BasisPointsFee|SlippageMinimum|TransferConservation)",
            ],
            true,
        );
        for signature in [
            "checkNestedConstantQuotient(uint256)",
            "checkReversedNestedConstantQuotient(uint256)",
            "checkThreeLevelNestedQuotient(uint256)",
            "checkXorThreeLevelNestedQuotient(uint256,uint256)",
            "checkMixedShiftNestedQuotient(uint256)",
            "checkRefactoredNestedQuotient(uint256)",
            "checkSymbolicInnerNestedQuotient(uint256,uint256)",
            "checkWeekQuotientBounds(uint256,uint256)",
            "checkXorQuotientEuclidean(uint256,uint256)",
            "checkHalfUpRoundedQuotient(uint128)",
            "checkNestedFeeEuclideanIdentity(uint128,uint16)",
            "checkNestedFeeCeiling(uint128,uint16)",
            "checkExactTickSpacing(uint24,uint24)",
            "checkExactLot(uint256,uint128)",
            "checkExactConstantLot(uint256)",
            "checkExactGranularity(uint256,uint256)",
            "checkExactEarlyReturn(uint256,uint256)",
            "checkExactAssembly(uint256,uint256)",
            "checkExactDownstream(uint256,uint256)",
            "checkExactGuard(uint256,uint256)",
            "checkExactCeilingRoundTrip(uint128,uint128)",
            "checkExactRemainderSubtractionQuotient(uint256,uint8)",
            "checkExactConverse(uint256,uint256)",
        ] {
            let result = json_test_result(&output, signature);
            assert_eq!(
                result["symbolic"]["solver"]["stats"]["smt_queries"], 0,
                "{signature}, optimized={optimized}, via_ir={via_ir}: {result}"
            );
        }
        let output = forge_stdout(
            &mut cmd,
            [
                "test",
                "--symbolic",
                "--json",
                "--symbolic-timeout",
                "30",
                "--match-test",
                "check(CeilingIsNotExact|WrappingCeiling|ReversedFloorError|NestedQuotientIsNotFiner|NestedQuotientOfOtherValue|WrappedNestedDivisor|NearOverflowNestedQuotient|MismatchedMixedShiftQuotient|MixedEuclideanSum|Exact(WithoutDivisibility|OtherDivisor|ZeroDivisor|ThreeWayCheck|MismatchedDivisor|MismatchedZeroCheck|BoundedConverse))",
            ],
            false,
        );
        for test in [
            "checkCeilingIsNotExact",
            "checkWrappingCeiling",
            "checkReversedFloorError",
            "checkNestedQuotientIsNotFiner",
            "checkWrappedNestedDivisor",
            "checkNearOverflowNestedQuotient",
            "checkMismatchedMixedShiftQuotient",
        ] {
            let signature = format!("{test}(uint256)");
            let result = json_test_result(&output, &signature);
            assert_eq!(
                result["symbolic"]["status"], "fail_counterexample",
                "{test}, optimized={optimized}"
            );
        }
        for signature in [
            "checkMixedEuclideanSum(uint256,uint256,uint256)",
            "checkNestedQuotientOfOtherValue(uint256,uint256)",
            "checkExactWithoutDivisibility(uint256,uint256)",
            "checkExactOtherDivisor(uint256,uint256,uint256)",
            "checkExactZeroDivisor(uint256,uint256)",
            "checkExactThreeWayCheck(uint256,uint256,bool)",
            "checkExactMismatchedDivisor(uint256,uint256)",
            "checkExactMismatchedZeroCheck(uint256,uint256)",
            "checkExactBoundedConverse(uint256,uint256)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// Each property is falsifiable only on a wrapping, signed, or unbounded path, so a normalizer
// rewrite that silently assumed the missing bound would turn the replay-confirmed counterexample
// into a false PASS.
#[forgetest_init]
fn symbolic_normalizer_keeps_boundary_counterexamples(prj: _, cmd: _) {
    prj.add_test(
        "NormalizerBoundaries.t.sol",
        r#"
contract NormalizerBoundariesTest {
    function checkMaskOutsideBoundedBranch(uint256 value) external pure {
        if (value < 1 << 160) {
            assert(value & type(uint160).max == value);
        }
        assert(value & type(uint160).max == value);
    }

    function checkScaledQuotientOutsideBoundedBranch(uint256 numerator, uint256 threshold)
        external
        pure
    {
        if (threshold <= type(uint128).max) {
            assert(numerator / 1e18 <= threshold || numerator >= (threshold + 1) * 1e18);
        }
        if (numerator / 1e18 <= threshold) {
            unchecked {
                assert(numerator <= threshold * 1e18 + (1e18 - 1));
            }
        }
    }

    function checkSymbolicDivisorCeilingWraps(uint256 value, uint256 divisor) external pure {
        require(divisor == 37);
        unchecked {
            uint256 rounded = (value + 36) / divisor * divisor;
            if (rounded <= 100) {
                assert(value <= rounded);
            }
        }
    }

    function checkSignedCeilingOrder(uint256 value) external pure {
        unchecked {
            uint256 rounded = (value + 31) / 32 * 32;
            assert(int256(rounded) >= int256(value));
        }
    }

    function checkWrappedRoundedConversion(uint256 balance, uint256 rate) external pure {
        require(rate == 2);
        require(balance != 0);
        unchecked {
            require(balance * rate == 0);
            assert((balance * rate + 1) / 2 * 2 / rate == balance);
        }
    }

    function checkWrappedScaledDivision(uint256 value) external pure {
        require(value != 0);
        unchecked {
            require(value * 2 == 0);
            assert(value * 2 / 2 == value);
        }
    }

    function checkWrappedRoundUpDivision(uint256 value) external pure {
        require(value != 0);
        unchecked {
            require(value * 2 + 1 <= 1);
            assert((value * 2 + 1) / 2 == value);
        }
    }

    function checkRoundTripWithoutRateLowerBound(uint128 balance, uint256 rate) external pure {
        require(rate != 0);
        require(rate <= 1e27);
        uint256 rounded = (uint256(balance) * rate + 1e18 - 1) / 1e18;
        assert(rounded * 1e18 / rate == balance);
    }

    function checkNonnegativeSignedAdditionOverflows(int256 x, int256 y) external pure {
        require(x >= 0 && y >= 0);
        unchecked {
            assert(x + y >= x);
        }
    }

    // solc guards checked `x * 2` with `(x * 2) / x == 2`, and `x * 2` is built as `x << 1`.
    function checkCheckedDoublingGuard(uint256 x) external pure {
        assert(x * 2 != 30);
    }
}

"#,
    );
    let signatures = [
        "checkMaskOutsideBoundedBranch(uint256)",
        "checkScaledQuotientOutsideBoundedBranch(uint256,uint256)",
        "checkSymbolicDivisorCeilingWraps(uint256,uint256)",
        "checkSignedCeilingOrder(uint256)",
        "checkWrappedRoundedConversion(uint256,uint256)",
        "checkWrappedScaledDivision(uint256)",
        "checkWrappedRoundUpDivision(uint256)",
        "checkRoundTripWithoutRateLowerBound(uint128,uint256)",
        "checkNonnegativeSignedAdditionOverflows(int256,int256)",
        "checkCheckedDoublingGuard(uint256)",
    ];
    for optimized in [false, true] {
        prj.update_config(|config| config.optimizer = Some(optimized));
        let output = cmd
            .forge_fuse()
            .args(["test", "--symbolic", "--json", "--symbolic-timeout", "30"])
            .args(["--match-contract", "NormalizerBoundariesTest"])
            .assert_failure()
            .get_output()
            .stdout
            .clone();
        let statuses = signatures.map(|signature| {
            (signature, json_test_result(&output, signature)["symbolic"]["status"].clone())
        });
        assert!(
            statuses.iter().all(|(_, status)| status == "fail_counterexample"),
            "optimized={optimized}: {statuses:?}"
        );
    }
}

#[forgetest_init]
fn symbolic_checked_xor_specialist(prj: _, cmd: _) {
    prj.add_test(
        "CheckedXor.t.sol",
        r#"
contract CheckedXorTest {
    uint256 constant A = (1 << 255) | 0x123456789abcdef;
    uint256 constant B = (1 << 128) | 0xfedcba987654321;

    function checkWordCycle(uint256 a, uint256 b, uint256 c) external pure {
        require(a ^ b == A);
        require(b ^ c == B);
        assert(a ^ c == A ^ B);
    }

    function checkComplement(uint256 a, uint256 b, uint256 c) external pure {
        require(~(a ^ b) == A);
        require(b ^ c == B);
        assert(~(a ^ c) == A ^ B);
    }

    function checkInconsistentEqualities(uint256 a, uint256 b, uint256 c) external pure {
        require(a ^ b == A);
        require(b ^ c == B);
        if (a ^ c == A ^ B ^ 1) {
            assert(false);
        }
    }

    function checkOpaqueCycle(uint256 a, uint256 b, uint256 c) external pure {
        unchecked {
            uint256 x = a << 3;
            uint256 y = b & type(uint160).max;
            uint256 z = c + c;
            require(x ^ y == 0x12345678);
            require(y ^ z == 0xfedcba98);
            assert(x ^ z == 0xece8ece0);
        }
    }

    function checkWrongCycle(uint256 a, uint256 b, uint256 c) external pure {
        require(a ^ b == A);
        require(b ^ c == B);
        assert(a ^ c == A ^ B ^ (1 << 255));
    }

    function checkNegatedEqualities(uint256 a, uint256 b, uint256 c) external pure {
        require(a ^ b != A);
        require(b ^ c != A);
        assert(a ^ c != 0);
    }

    function checkRelatedAtoms(uint256 a) external pure {
        require(a ^ (a & 0xff) == 0);
        assert(a == 0);
    }

    function checkNonlinearFallback(uint256 a, uint256 b) external pure {
        require(a ^ b == A);
        require(a > 5 && a < 8);
        assert(a == 0);
    }

    function checkNegatedConjunction(uint256 a, uint256 b, uint256 c) external pure {
        require(!(a ^ b == A && b ^ c == B));
        require(a ^ c == A ^ B ^ 1);
        assert(false);
    }

    function checkWrappedEquality(uint256 a, uint256 b) external pure {
        unchecked {
            require(a + 1 == 0);
            require(a ^ b == B);
            assert(a == type(uint256).max);
        }
    }

    function checkAdditionInsideXor(uint256 a, uint256 b) external pure {
        unchecked {
            require(a ^ b == 0);
            assert((a + 1) ^ b == 1);
        }
    }
}
"#,
    );

    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "CheckedXorTest", optimized);
        for name in ["checkWordCycle", "checkComplement", "checkInconsistentEqualities"] {
            assert_pass_without_smt(
                &output,
                &format!("{name}(uint256,uint256,uint256)"),
                optimized,
            );
        }
        assert_pass(&output, "checkOpaqueCycle(uint256,uint256,uint256)", optimized);
        assert_pass(&output, "checkWrappedEquality(uint256,uint256)", optimized);
        for signature in [
            "checkWrongCycle(uint256,uint256,uint256)",
            "checkNegatedEqualities(uint256,uint256,uint256)",
            "checkRelatedAtoms(uint256)",
            "checkNonlinearFallback(uint256,uint256)",
            "checkNegatedConjunction(uint256,uint256,uint256)",
            "checkAdditionInsideXor(uint256,uint256)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// The expected result comes from exhaustive concrete evaluation, independently of the symbolic
// solver, for systems mixing equalities, disequalities, repeated terms, and two-bit constants.
#[forgetest_init]
fn symbolic_xor_matches_exhaustive_models(prj: _, cmd: _) {
    let mut source = String::from("contract XorOracleTest {\n");
    let mut expected = Vec::new();
    for case in 0..48usize {
        let relations = (0..4)
            .map(|row| {
                let mask = 1 + (case * (row + 1) + row * 3) % 7;
                let constant = (case + row * 5) % 4;
                let negated = (case >> row) & 1 != 0;
                (mask, constant, negated)
            })
            .collect::<Vec<_>>();
        let satisfiable = (0..4usize).any(|a| {
            (0..4usize).any(|b| {
                (0..4usize).any(|c| {
                    relations.iter().all(|(mask, constant, negated)| {
                        let value = [a, b, c].iter().enumerate().fold(0, |value, (bit, word)| {
                            if mask & (1 << bit) != 0 { value ^ word } else { value }
                        });
                        (value == *constant) != *negated
                    })
                })
            })
        });
        expected.push(satisfiable);
        source.push_str(&format!(
            "function checkCase{case}(uint256 a, uint256 b, uint256 c) external pure {{\n\
             if (a < 4 && b < 4 && c < 4"
        ));
        for (mask, constant, negated) in relations {
            let terms = ["a", "b", "c"]
                .into_iter()
                .enumerate()
                .filter(|(bit, _)| mask & (1 << bit) != 0)
                .map(|(_, name)| name)
                .collect::<Vec<_>>()
                .join(" ^ ");
            let op = if negated { "!=" } else { "==" };
            // Repeated terms exercise cancellation across differently associated XOR trees.
            source.push_str(&format!(" && ((({terms}) ^ a) ^ a {op} {constant})"));
        }
        source.push_str(") { assert(false); }\n}\n");
    }
    source.push_str("}\n");
    prj.add_test("XorOracle.t.sol", &source);
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "XorOracleTest", optimized);
        for (case, satisfiable) in expected.iter().enumerate() {
            let result =
                json_test_result(&output, &format!("checkCase{case}(uint256,uint256,uint256)"));
            let status = if *satisfiable { "fail_counterexample" } else { "pass" };
            assert_eq!(result["symbolic"]["status"], status, "case={case}, optimized={optimized}");
            if *satisfiable {
                assert_eq!(result["symbolic"]["replay"]["status"], "confirmed");
            }
        }
    }
}

#[forgetest_init]
fn symbolic_xor_specialist_limits_fall_back(prj: _, cmd: _) {
    let mut source = String::from("contract XorLimitsTest {\n");
    source.push_str("function checkRows(uint256 a, uint256 b) external pure {\n");
    for index in 0..260 {
        source.push_str(&format!("require(a ^ (b << {}) != {});\n", index % 256, index + 1));
    }
    source.push_str("assert(a == 0);\n}\n");
    source.push_str("function checkAtoms(uint256 a, uint256 b) external pure {\n");
    for index in 0..130 {
        source
            .push_str(&format!("require((a << {index}) ^ (b << {index}) != type(uint256).max);\n"));
    }
    source.push_str("assert(a == 0);\n}\n");
    source.push_str(
        "function checkVisits(uint256 a, uint256 b) external pure {\nuint256 x = a ^ b;\n",
    );
    for index in 1..18 {
        source.push_str(&format!("x = (x ^ (a << {index})) ^ (x ^ (b << {index}));\n"));
    }
    source.push_str("assert(x == a);\n}\n}\n");
    prj.add_test("XorLimits.t.sol", &source);
    let output = forge_stdout(&mut cmd, symbolic_contract_json("XorLimitsTest"), false);
    for name in ["checkRows", "checkAtoms", "checkVisits"] {
        assert_confirmed_counterexample(&output, &format!("{name}(uint256,uint256)"), false);
    }
}

// Each Babylonian square-root iteration nests the previous estimate inside a division-by-zero
// `ite` condition. Normalizing those words must stay polynomial in the loop depth.
#[forgetest_init]
fn symbolic_normalizes_nested_division_loop(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicSqrt.t.sol",
        r#"
contract SymbolicSqrt {
    function sqrt(uint256 y) internal pure returns (uint256 z) {
        if (y > 3) {
            z = y;
            uint256 x = y / 2 + 1;
            while (x < z) {
                z = x;
                x = (y / x + x) / 2;
            }
        } else if (y != 0) {
            z = 1;
        }
    }

    /// forge-config: default.symbolic.timeout = 1
    function checkSqrtLower(uint256 x) public pure {
        require(x < (1 << 26));
        uint256 r = sqrt(x);
        assert(r * r <= x);
    }
}
"#,
    );
    let output = forge_stdout(&mut cmd, symbolic_test_json("checkSqrtLower"), false);
    let result = json_test_result(&output, "checkSqrtLower(uint256)");
    assert_eq!(result["symbolic"]["status"], "incomplete", "{result}");
    assert_eq!(
        result["symbolic"]["incomplete"]["reason"], "symbolic execution timeout exceeded (1s)",
        "{result}"
    );
}

// Lending checks cross-multiply `debt * BPS <= collateral * ltv`, and an `ltv` of at most `BPS`
// then bounds the debt by the collateral. A rate limit `x <= m * d` bounds the quotient `x / d` by
// `m` for a nonzero `d`, even when the product wraps, and also `x` rounded up: OpenZeppelin's
// `ceilDiv` in v4 and v5, Solmate's and Solady's `x / d + (x % d != 0)`, `(x + d - 1) / d`, and
// `(x + (d - 1)) / d`, which the optimizer folds for a constant `d`. With guards in both
// directions, a ceiling and a floor bound each other either way. So an Aave-style vault that burns
// `ceilDiv(assets * RAY, index)` scaled tokens lets an owner withdraw what the balance is worth. A
// revert only prunes the path, so the vault checks call it at a low level and assert
// success. Conversely, Synthetix's `notifyRewardAmount` checks `rewardRate <= balance / duration`,
// which bounds `rewardRate * duration` by the balance, but not with a larger numerator, a smaller
// divisor, or another rate in the guard.
#[forgetest_init]
fn symbolic_proves_scaled_order(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicScaledOrder.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicScaledOrder {
    uint256 internal constant BPS = 10_000;

    function checkBorrowWithinCollateral(uint128 collateral, uint16 ltvBps, uint128 debt)
        public
        pure
    {
        require(ltvBps <= BPS);
        require(uint256(debt) * BPS <= uint256(collateral) * ltvBps);
        assert(debt <= collateral);
    }

    function checkBorrowAboveFullLtv(uint128 collateral, uint16 ltvBps, uint128 debt)
        public
        pure
    {
        require(ltvBps <= BPS + 1);
        require(uint256(debt) * BPS <= uint256(collateral) * ltvBps);
        assert(debt <= collateral);
    }

    function checkBorrowWithWrappingDebt(uint128 collateral, uint16 ltvBps, uint256 debt)
        public
        pure
    {
        require(ltvBps <= BPS);
        unchecked {
            require(debt * BPS <= uint256(collateral) * ltvBps);
        }
        assert(debt <= collateral);
    }

    function checkQuotientWithinScaledBound(uint256 x, uint128 m, uint128 d) public pure {
        require(d != 0);
        require(x <= uint256(m) * d);
        assert(x / d <= m);
    }

    function checkQuotientWithinWrappingBound(uint256 x, uint256 m, uint256 d) public pure {
        require(d != 0);
        unchecked {
            require(x <= m * d);
        }
        assert(x / d <= m);
    }

    // The guard also matches `x * y <= x * (y + z)`, which must not hide the strict share bound.
    function checkShareStrictlyBelowWithCrossBound(uint256 x, uint112 y, uint112 z) public pure {
        require(x > 0 && z > 0);
        unchecked {
            require(x * y <= x * (uint256(y) + z));
            assert(x * y / (uint256(y) + z) < x);
        }
    }

    // `p <= m` from the guard must not stop the factor search before the strict `s < m`.
    function checkProductStrictlyBelowWithCrossBound(
        uint256 m,
        uint256 a,
        uint256 n,
        uint128 h,
        uint256 k
    ) public pure {
        require(m > 0 && h > 0 && k > 0);
        unchecked {
            uint256 numerator = n + 1;
            require(numerator <= m * h);
            uint256 p = numerator / h;
            uint256 s = a % m;
            require(p <= k);
            require(s <= k);
            assert(p * s / k < m);
        }
    }

    function checkQuotientWithoutBound(uint256 x, uint128 m, uint128 d) public pure {
        require(d != 0);
        assert(x / d <= m);
    }

    function checkQuotientBoundByOtherDivisor(uint256 x, uint128 m, uint128 d, uint128 e)
        public
        pure
    {
        require(d != 0);
        require(x <= uint256(m) * e);
        assert(x / d <= m);
    }

    function checkQuotientStrictlyBelowScaledBound(uint256 x, uint128 m, uint128 d)
        public
        pure
    {
        require(d != 0);
        require(x <= uint256(m) * d);
        assert(x / d < m);
    }

    function checkRewardRateWithinBalance(uint256 reward, uint256 balance, uint256 duration)
        public
        pure
    {
        require(duration > 0);
        uint256 rewardRate = reward / duration;
        require(rewardRate <= balance / duration);
        assert(rewardRate * duration <= balance);
    }

    function checkRewardRateWithLeftover(
        uint256 reward,
        uint256 balance,
        uint64 remaining,
        uint256 oldRate,
        uint64 duration
    ) public pure {
        require(duration > 0 && remaining <= duration);
        uint256 rewardRate = (reward + remaining * oldRate) / duration;
        require(rewardRate <= balance / duration);
        assert(rewardRate * duration <= balance);
    }

    function checkRewardRateWithLargerNumerator(uint256 reward, uint256 balance, uint256 duration)
        public
        pure
    {
        require(duration > 0);
        uint256 rewardRate = reward / duration;
        require(rewardRate <= (balance + duration) / duration);
        assert(rewardRate * duration <= balance);
    }

    function checkOtherRateWithinBalance(
        uint256 reward,
        uint256 other,
        uint256 balance,
        uint256 duration
    ) public pure {
        require(duration > 0);
        uint256 rewardRate = reward / duration;
        require(other <= balance / duration);
        assert(rewardRate * duration <= balance);
    }

    function checkRewardRateWithSmallerDivisor(uint256 reward, uint256 balance, uint256 duration)
        public
        pure
    {
        require(duration > 1);
        uint256 rewardRate = reward / duration;
        require(rewardRate <= balance / (duration - 1));
        assert(rewardRate * duration <= balance);
    }

    function checkCeilWithinWrappingBound(uint256 x, uint256 m, uint256 d) public pure {
        require(d != 0);
        unchecked {
            require(x <= m * d);
        }
        assert(CeilMath.ceilDiv(x, d) <= m);
    }

    function checkCeilV5WithinWrappingBound(uint256 x, uint256 m, uint256 d) public pure {
        unchecked {
            require(x <= m * d);
        }
        assert(CeilMath.ceilDivV5(x, d) <= m);
    }

    function checkModCeilWithinWrappingBound(uint256 x, uint256 m, uint256 d) public pure {
        unchecked {
            require(x <= m * d);
        }
        assert(CeilMath.divUp(x, d) <= m);
    }

    function checkCeilSumWithinWrappingBound(uint256 x, uint256 m, uint256 d) public pure {
        require(d != 0);
        unchecked {
            require(x <= m * d);
            assert((x + d - 1) / d <= m);
        }
    }

    function checkBiasedCeilWithinWrappingBound(uint256 x, uint256 m, uint256 d) public pure {
        require(d != 0);
        unchecked {
            require(x <= m * d);
            assert((x + (d - 1)) / d <= m);
        }
    }

    function checkCeilSumWithinWadBound(uint256 x, uint256 m) public pure {
        unchecked {
            require(x <= m * 1e18);
            assert((x + 1e18 - 1) / 1e18 <= m);
        }
    }

    function checkQuoteOrder(uint256 x, uint256 y, uint256 d, uint256 e) public pure {
        require(e != 0 && d != 0 && x != 0);
        unchecked {
            uint256 up = (x - 1) / d + 1;
            uint256 down = y / e;
            require(x <= down * d);
            require(y <= up * e);
            assert(down <= up);
        }
    }

    function checkQuoteOrderReversed(uint256 x, uint256 y, uint256 d, uint256 e) public pure {
        require(e != 0 && d != 0 && x != 0);
        unchecked {
            uint256 up = (x - 1) / d + 1;
            uint256 down = y / e;
            require(x <= down * d);
            require(y <= up * e);
            assert(up <= down);
        }
    }

    function checkCeilStrictlyBelowScaledBound(uint256 x, uint256 m, uint256 d) public pure {
        unchecked {
            require(x <= m * d);
        }
        assert(CeilMath.ceilDivV5(x, d) < m);
    }

    // The ceiling guard alone bounds `up` by `down`, not `down` by `up`.
    function checkQuoteOrderWithoutFloorBound(uint256 x, uint256 y, uint256 d, uint256 e)
        public
        pure
    {
        require(e != 0 && d != 0 && x != 0);
        unchecked {
            uint256 up = (x - 1) / d + 1;
            uint256 down = y / e;
            require(x <= down * d);
            assert(down <= up);
        }
    }

    // The remainder of another value does not round `x` up.
    function checkModCeilOfOtherRemainder(uint256 x, uint256 y, uint256 m, uint256 d)
        public
        pure
    {
        require(d != 0);
        uint256 up;
        unchecked {
            require(x <= m * d);
            up = x / d + CeilSafeCast.toUint(y % d != 0);
        }
        assert(up <= m);
    }

    function checkCeilBoundByOtherDivisor(uint256 x, uint128 m, uint128 d, uint128 e)
        public
        pure
    {
        require(d != 0);
        require(x <= uint256(m) * e);
        assert(CeilMath.ceilDiv(x, d) <= m);
    }

    function checkCeilWithinLargerMultiple(uint256 x, uint128 m, uint128 d) public pure {
        require(d != 0);
        require(x <= (uint256(m) + 1) * d);
        assert(CeilMath.ceilDiv(x, d) <= m);
    }

    // Without the zero selector, `(0 - 1) / d + 1` is large.
    function checkUnselectedCeilOfZero(uint256 x, uint256 m, uint256 d) public pure {
        require(d != 0);
        unchecked {
            require(x <= m * d);
            assert((x - 1) / d + 1 <= m);
        }
    }

    function checkCeilSelectedByOtherValue(uint256 x, uint256 c, uint256 m, uint256 d)
        public
        pure
    {
        require(d != 0);
        uint256 up;
        unchecked {
            require(x <= m * d);
            up = CeilSafeCast.toUint(c > 0) * ((x - 1) / d + 1);
        }
        assert(up <= m);
    }

    function checkNextQuotientWithinWadBound(uint256 x, uint256 m) public pure {
        unchecked {
            require(x <= m * 1e18);
            assert((x + 1e18) / 1e18 <= m);
        }
    }

    function checkBiasOfOtherDivisor(uint256 x, uint256 m, uint128 d, uint128 e) public pure {
        require(d != 0 && e != 0);
        unchecked {
            require(x <= m * d);
            assert((x + (uint256(e) - 1)) / d <= m);
        }
    }

    // A zero `k` makes the bias a whole divisor.
    function checkBiasOfDivisorMinusOther(uint256 x, uint256 k, uint256 m, uint256 d) public pure {
        require(d != 0);
        unchecked {
            require(x <= m * d);
            assert((x + (d - k)) / d <= m);
        }
    }
}

library CeilSafeCast {
    function toUint(bool b) internal pure returns (uint256 u) {
        assembly ("memory-safe") {
            u := iszero(iszero(b))
        }
    }
}

library CeilMath {
    function ceilDiv(uint256 a, uint256 b) internal pure returns (uint256) {
        return a == 0 ? 0 : (a - 1) / b + 1;
    }

    function ceilDivV5(uint256 a, uint256 b) internal pure returns (uint256) {
        if (b == 0) revert();
        unchecked {
            return CeilSafeCast.toUint(a > 0) * ((a - 1) / b + 1);
        }
    }

    function divUp(uint256 a, uint256 b) internal pure returns (uint256 c) {
        assembly ("memory-safe") {
            if iszero(b) { revert(0, 0) }
            c := add(gt(mod(a, b), 0), div(a, b))
        }
    }
}

contract ScaledVault {
    error InsufficientBalance(uint256 balance, uint256 needed);

    uint256 public liquidityIndex;
    mapping(address => uint256) public scaledBalanceOf;

    function withdraw(uint256 assets) external returns (uint256 scaled) {
        scaled = CeilMath.ceilDiv(assets * 1e27, liquidityIndex);
        uint256 balance = scaledBalanceOf[msg.sender];
        if (scaled > balance) revert InsufficientBalance(balance, scaled);
        scaledBalanceOf[msg.sender] = balance - scaled;
    }
}

contract SymbolicScaledOrderVault is Test {
    ScaledVault vault;

    function setUp() public {
        vault = new ScaledVault();
        vm.setArbitraryStorage(address(vault));
    }

    function tryMul(uint256 a, uint256 b) internal pure returns (bool, uint256) {
        unchecked {
            if (a == 0) return (true, 0);
            uint256 c = a * b;
            if (c / a != b) return (false, 0);
            return (true, c);
        }
    }

    function affordable(address owner, uint256 assets) internal view {
        uint256 index = vault.liquidityIndex();
        vm.assume(index != 0);
        vm.assume(assets <= type(uint256).max / 1e27);
        (bool fits, uint256 worth) = tryMul(vault.scaledBalanceOf(owner), index);
        vm.assume(fits && worth >= assets * 1e27);
    }

    function checkWithdrawAffordable(address owner, uint256 assets) external {
        affordable(owner, assets);
        vm.prank(owner);
        (bool ok,) = address(vault).call(abi.encodeCall(vault.withdraw, (assets)));
        assert(ok);
    }

    function checkWithdrawByOtherAccount(address owner, address other, uint256 assets) external {
        affordable(owner, assets);
        vm.prank(other);
        (bool ok,) = address(vault).call(abi.encodeCall(vault.withdraw, (assets)));
        assert(ok);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicScaledOrder", optimized);

        assert_pass(&output, "checkBorrowWithinCollateral(uint128,uint16,uint128)", optimized);

        for signature in [
            "checkQuotientWithinScaledBound(uint256,uint128,uint128)",
            "checkQuotientWithinWrappingBound(uint256,uint256,uint256)",
            "checkShareStrictlyBelowWithCrossBound(uint256,uint112,uint112)",
            "checkProductStrictlyBelowWithCrossBound(uint256,uint256,uint256,uint128,uint256)",
            "checkRewardRateWithinBalance(uint256,uint256,uint256)",
            "checkRewardRateWithLeftover(uint256,uint256,uint64,uint256,uint64)",
            "checkCeilWithinWrappingBound(uint256,uint256,uint256)",
            "checkCeilV5WithinWrappingBound(uint256,uint256,uint256)",
            "checkModCeilWithinWrappingBound(uint256,uint256,uint256)",
            "checkCeilSumWithinWrappingBound(uint256,uint256,uint256)",
            "checkBiasedCeilWithinWrappingBound(uint256,uint256,uint256)",
            "checkCeilSumWithinWadBound(uint256,uint256)",
            "checkQuoteOrder(uint256,uint256,uint256,uint256)",
            "checkQuoteOrderReversed(uint256,uint256,uint256,uint256)",
            "checkWithdrawAffordable(address,uint256)",
        ] {
            assert_pass_without_smt(&output, signature, optimized);
        }

        for signature in [
            "checkBorrowAboveFullLtv(uint128,uint16,uint128)",
            "checkBorrowWithWrappingDebt(uint128,uint16,uint256)",
            "checkQuotientWithoutBound(uint256,uint128,uint128)",
            "checkQuotientBoundByOtherDivisor(uint256,uint128,uint128,uint128)",
            "checkQuotientStrictlyBelowScaledBound(uint256,uint128,uint128)",
            "checkRewardRateWithLargerNumerator(uint256,uint256,uint256)",
            "checkRewardRateWithSmallerDivisor(uint256,uint256,uint256)",
            "checkOtherRateWithinBalance(uint256,uint256,uint256,uint256)",
            "checkCeilStrictlyBelowScaledBound(uint256,uint256,uint256)",
            "checkQuoteOrderWithoutFloorBound(uint256,uint256,uint256,uint256)",
            "checkModCeilOfOtherRemainder(uint256,uint256,uint256,uint256)",
            "checkCeilBoundByOtherDivisor(uint256,uint128,uint128,uint128)",
            "checkCeilWithinLargerMultiple(uint256,uint128,uint128)",
            "checkUnselectedCeilOfZero(uint256,uint256,uint256)",
            "checkCeilSelectedByOtherValue(uint256,uint256,uint256,uint256)",
            "checkNextQuotientWithinWadBound(uint256,uint256)",
            "checkBiasOfOtherDivisor(uint256,uint256,uint128,uint128)",
            "checkBiasOfDivisorMinusOther(uint256,uint256,uint256,uint256)",
            "checkWithdrawByOtherAccount(address,address,uint256)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// OpenZeppelin's `Math.ceilDiv` rounds up as `(a - 1) / b + 1` for a nonzero `a`, with a ternary
// in v4 and a selector multiply in v5.
#[forgetest_init]
fn symbolic_proves_ceil_div_bounds(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCeilDiv.t.sol",
        r#"
library SafeCast {
    function toUint(bool b) internal pure returns (uint256 u) {
        assembly ("memory-safe") {
            u := iszero(iszero(b))
        }
    }
}

library Math {
    function ceilDiv(uint256 a, uint256 b) internal pure returns (uint256) {
        return a == 0 ? 0 : (a - 1) / b + 1;
    }

    function ceilDivV5(uint256 a, uint256 b) internal pure returns (uint256) {
        if (b == 0) revert();
        unchecked {
            return SafeCast.toUint(a > 0) * ((a - 1) / b + 1);
        }
    }
}

contract SymbolicCeilDivTest {
    function checkCeilDivAboveFloor(uint256 a, uint256 b) public pure {
        if (b == 0) return;
        assert(Math.ceilDiv(a, b) >= a / b);
        assert(Math.ceilDivV5(a, b) >= a / b);
    }

    // Selecting on another value can zero a positive quotient.
    function checkCeilDivSelectedByOtherValue(uint256 a, uint256 c, uint256 b) public pure {
        if (b == 0) return;
        uint256 up;
        unchecked {
            up = SafeCast.toUint(c > 0) * ((a - 1) / b + 1);
        }
        assert(up >= a / b);
    }

    // An exact quotient rounds to itself.
    function checkCeilDivAlwaysAboveFloor(uint256 a, uint256 b) public pure {
        if (a == 0 || b == 0) return;
        assert(Math.ceilDiv(a, b) > a / b);
    }

    function checkCeilDivOfOtherValue(uint256 a, uint256 c, uint256 b) public pure {
        if (c == 0 || b == 0) return;
        assert(Math.ceilDiv(c, b) >= a / b);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicCeilDiv", optimized);

        assert_pass_without_smt(&output, "checkCeilDivAboveFloor(uint256,uint256)", optimized);

        for signature in [
            "checkCeilDivAlwaysAboveFloor(uint256,uint256)",
            "checkCeilDivOfOtherValue(uint256,uint256,uint256)",
            "checkCeilDivSelectedByOtherValue(uint256,uint256,uint256)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// Rounding a quotient up covers its dividend: `ceil(n / d) * d >= n`, so shares previewed with
// rounding up always pay for the requested assets. OpenZeppelin's `Math.ceilDiv` (MIT) rounds up as
// `(a - 1) / b + 1` for a nonzero `a`; v4 branches on `a == 0` and v5 multiplies by `a > 0`.
// Solmate's and Solady's mod-based `divUp`, `n / d + (n % d != 0)`, covers it too. The next
// multiple `(a / b + 1) * b` is strictly above `a`, and at most `b` above it: Liquity's
// `StabilityPool._computeRewardsPerUnitStaked` rounds the loss per unit staked up as
// `numerator / totalDeposits + 1` and carries `perUnit * totalDeposits - numerator` as the error,
// which holds without the solver. The error against a different divisor can wrap, and its checked
// multiple can overflow.
#[forgetest_init]
fn symbolic_proves_ceil_multiple_covers_dividend(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCeilMultiple.t.sol",
        r#"
library SafeCast {
    function toUint(bool b) internal pure returns (uint256 u) {
        assembly ("memory-safe") {
            u := iszero(iszero(b))
        }
    }
}

library Math {
    function ceilDiv(uint256 a, uint256 b) internal pure returns (uint256) {
        return a == 0 ? 0 : (a - 1) / b + 1;
    }

    function ceilDivV5(uint256 a, uint256 b) internal pure returns (uint256) {
        if (b == 0) revert();
        unchecked {
            return SafeCast.toUint(a > 0) * ((a - 1) / b + 1);
        }
    }
}

contract SymbolicCeilMultipleTest {
    function checkCeilMultipleCoversDividend(uint256 a, uint256 b) public pure {
        if (b == 0) return;
        assert(((a + b - 1) / b) * b >= a);
    }

    function checkCeilDivMultipleCoversDividend(uint256 a, uint256 b) public pure {
        if (b == 0) return;
        assert(Math.ceilDiv(a, b) * b >= a);
    }

    function checkCeilDivV5MultipleCoversDividend(uint128 a, uint128 b) public pure {
        if (b == 0) return;
        unchecked {
            assert(Math.ceilDivV5(a, b) * b >= a);
        }
    }

    function checkModCeilMultipleCoversDividend(uint128 n, uint128 d) public pure {
        if (d == 0) return;
        uint256 ceiling;
        assembly {
            ceiling := add(gt(mod(n, d), 0), div(n, d))
        }
        assert(ceiling * d >= n);
    }

    function checkSharesCoverAssets(uint128 assets, uint128 supply, uint128 total) public pure {
        if (total == 0) return;
        uint256 scaled = uint256(assets) * supply;
        uint256 shares = (scaled + total - 1) / total;
        assert(shares * total >= scaled);
    }

    function checkCeilTimesOtherValue(uint128 a, uint128 b, uint128 c) public pure {
        if (b == 0 || c == 0) return;
        assert(Math.ceilDiv(a, b) * c >= a);
    }

    // A wrapped `a + b - 1` rounds to a small multiple.
    function checkWrappedCeil(uint256 a, uint256 b) public pure {
        if (b == 0) return;
        unchecked {
            assert(((a + b - 1) / b) * b >= a);
        }
    }

    // A wrapped multiple of `(a - 1) / b + 1` can fall to zero.
    function checkWrappedCeilMultiple(uint256 a, uint256 b) public pure {
        if (a == 0 || b == 0) return;
        unchecked {
            assert(((a - 1) / b + 1) * b >= a);
        }
    }

    // Each rounding error feeds the next `ceilDiv`, so bounding it nests the proof.
    function checkNestedCeilRoundingErrors(uint256 a, uint256 b) public pure {
        if (b == 0) return;
        uint256 x = a;
        unchecked {
            for (uint256 i; i < 24; ++i) {
                x = ((x - 1) / b + 1) * b - x;
            }
        }
        assert(x < 2 ** 255);
    }

    // The next epoch boundary, as in ve tokens, gauges, and staking periods, is after `t`.
    function checkNextEpochAfter(uint64 t) public pure {
        assert((uint256(t) / 1 weeks + 1) * 1 weeks > t);
        assert(uint256(t) - uint256(t) % 1 weeks + 1 weeks > t);
        assert(uint256(t) / 1 weeks * 1 weeks + 1 weeks > t);
        assert((uint256(t) + 1 weeks) / 1 weeks * 1 weeks > t);
    }

    function checkNextMultipleAfter(uint64 t, uint32 period) public pure {
        if (period == 0) return;
        assert((uint256(t) / period + 1) * period > t);
        assert(uint256(t) / period * period + period > t);
        assert((uint256(t) + period) / period * period > t);
    }

    // A multiple `t` is a whole period below the next boundary.
    function checkNextEpochWithinPeriod(uint64 t) public pure {
        assert((uint256(t) / 1 weeks + 1) * 1 weeks - t < 1 weeks);
    }

    function checkNextEpochAbovePeriod(uint64 t) public pure {
        assert((uint256(t) / 1 weeks + 1) * 1 weeks > t + 1 weeks);
    }

    // The next multiple after a `t` near the word's end wraps around.
    function checkWrappedNextEpoch(uint256 t) public pure {
        unchecked {
            assert((t / 1 weeks + 1) * 1 weeks > t);
        }
    }

    function checkNextEpochOfOtherPeriod(uint64 t) public pure {
        assert((uint256(t) / 1 weeks + 1) * 1 days > t);
    }

    function checkNextEpochPlusOtherPeriod(uint64 t) public pure {
        assert(uint256(t) / 1 weeks * 1 weeks + 1 days > t);
    }

    function checkNextEpochOfOtherOffset(uint64 t) public pure {
        assert((uint256(t) + 1 days) / 1 weeks * 1 weeks > t);
    }

    function checkNextEpochOverOtherPeriod(uint64 t) public pure {
        assert((uint256(t) + 1 weeks) / 2 weeks * 1 weeks > t);
    }

    function checkNextEpochInOtherUnits(uint64 t) public pure {
        assert(uint256(t) / 1 weeks * 1 days + 1 weeks > t);
    }

    function checkDebtError(uint128 debt, uint128 lastErr, uint128 totalDeposits) public pure {
        require(totalDeposits != 0 && lastErr < totalDeposits && uint256(debt) * 1e18 > lastErr);
        uint256 numerator = uint256(debt) * 1e18 - lastErr;
        uint256 perUnit = numerator / totalDeposits + 1;
        assert(perUnit * totalDeposits - numerator <= totalDeposits);
    }

    function checkOtherDivisor(uint128 numerator, uint128 totalDeposits, uint128 other)
        public
        pure
    {
        require(totalDeposits != 0 && other != 0);
        uint256 error;
        unchecked {
            error = (uint256(numerator) / other + 1) * totalDeposits - numerator;
        }
        assert(error <= totalDeposits);
    }

    function nextMultiple(uint128 numerator, uint256 totalDeposits, uint256 other)
        external
        pure
        returns (uint256)
    {
        return (uint256(numerator) / other + 1) * totalDeposits;
    }

    function checkOtherDivisorOverflow(uint128 numerator, uint256 totalDeposits, uint256 other)
        public
        view
    {
        require(totalDeposits <= 2**200 && other != 0);
        try this.nextMultiple(numerator, totalDeposits, other) returns (uint256) {}
        catch {
            assert(false);
        }
    }

    // A zero period makes the next multiple zero.
    function checkNextMultipleOfZeroPeriod(uint64 t, uint32 period) public pure {
        uint256 next;
        assembly {
            next := mul(add(div(t, period), 1), period)
        }
        assert(next > t);
    }

    // The error is at most `totalDeposits`, not at most any nonzero bound.
    function checkDebtErrorWithinOtherBound(
        uint128 debt,
        uint128 lastErr,
        uint128 totalDeposits,
        uint128 other
    ) public pure {
        require(totalDeposits != 0 && lastErr < totalDeposits && uint256(debt) * 1e18 > lastErr);
        require(other != 0);
        uint256 numerator = uint256(debt) * 1e18 - lastErr;
        uint256 perUnit = numerator / totalDeposits + 1;
        assert(perUnit * totalDeposits - numerator <= other);
    }

    // A wrapped next multiple need not be a multiple: `n = MAX` and `d = 3` wrap it to 2.
    function checkWrappedNextMultipleRemainder(uint256 n, uint8 d) public pure {
        require(d != 0);
        unchecked {
            assert(((n / d + 1) * d) % d == 0);
        }
    }
}
"#,
    );
    for optimized in [false, true] {
        prj.update_config(|config| config.optimizer = Some(optimized));
        // The optimizer folds the multiply guard's zero check of `ceilDiv(a, b)`, so the guard is
        // not yet recognized and the checked product's overflow branch stays undecided.
        cmd.forge_fuse().args(symbolic_contract_json("SymbolicCeilMultiple"));
        if optimized {
            cmd.args(["--no-match-test", "checkCeilDivMultipleCoversDividend"]);
        }
        let output = cmd.assert_failure().get_output().stdout.clone();

        // Checked `a + b - 1` leaves an unrelated underflow query.
        assert_pass(&output, "checkCeilMultipleCoversDividend(uint256,uint256)", optimized);

        if !optimized {
            assert_pass_without_smt(
                &output,
                "checkCeilDivMultipleCoversDividend(uint256,uint256)",
                optimized,
            );
        }

        for signature in [
            "checkCeilDivV5MultipleCoversDividend(uint128,uint128)",
            "checkModCeilMultipleCoversDividend(uint128,uint128)",
            "checkSharesCoverAssets(uint128,uint128,uint128)",
            "checkNextEpochAfter(uint64)",
            "checkNextMultipleAfter(uint64,uint32)",
            "checkDebtError(uint128,uint128,uint128)",
        ] {
            assert_pass_without_smt(&output, signature, optimized);
        }

        for signature in [
            "checkCeilTimesOtherValue(uint128,uint128,uint128)",
            "checkWrappedCeil(uint256,uint256)",
            "checkWrappedCeilMultiple(uint256,uint256)",
            "checkNestedCeilRoundingErrors(uint256,uint256)",
            "checkNextEpochWithinPeriod(uint64)",
            "checkNextEpochAbovePeriod(uint64)",
            "checkWrappedNextEpoch(uint256)",
            "checkNextEpochOfOtherPeriod(uint64)",
            "checkNextEpochPlusOtherPeriod(uint64)",
            "checkNextEpochOfOtherOffset(uint64)",
            "checkNextEpochOverOtherPeriod(uint64)",
            "checkNextEpochInOtherUnits(uint64)",
            "checkNextMultipleOfZeroPeriod(uint64,uint32)",
            "checkOtherDivisor(uint128,uint128,uint128)",
            "checkOtherDivisorOverflow(uint128,uint256,uint256)",
            "checkDebtErrorWithinOtherBound(uint128,uint128,uint128,uint128)",
            "checkWrappedNextMultipleRemainder(uint256,uint8)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// Uniswap V2's `getAmountOut` (GPL-3.0) divides `x * y` by `y + z`, which stays below `x` when
// `x` and `z` are nonzero and the sum does not wrap, so a swap never drains the output reserve.
// The checked sum's guard rules out the wrap even for a full-width input amount, but the output
// is not bounded by half the reserve, and an unchecked sum may still wrap below its summands.
#[forgetest_init]
fn symbolic_proves_uniswap_v2_amount_out_below_reserve(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicUniswapV2.t.sol",
        r#"
library UniswapV2Library {
    function getAmountOut(uint256 amountIn, uint256 reserveIn, uint256 reserveOut)
        internal
        pure
        returns (uint256 amountOut)
    {
        require(amountIn > 0, "INSUFFICIENT_INPUT_AMOUNT");
        require(reserveIn > 0 && reserveOut > 0, "INSUFFICIENT_LIQUIDITY");
        uint256 amountInWithFee = amountIn * 997;
        uint256 numerator = amountInWithFee * reserveOut;
        uint256 denominator = reserveIn * 1000 + amountInWithFee;
        amountOut = numerator / denominator;
    }
}

contract SymbolicUniswapV2 {
    function checkOutBelowReserve(uint112 amountIn, uint112 rIn, uint112 rOut) public pure {
        assert(UniswapV2Library.getAmountOut(amountIn, rIn, rOut) < rOut);
    }

    function checkFullInputOutBelowReserve(uint256 amountIn, uint112 rIn, uint112 rOut)
        public
        pure
    {
        assert(UniswapV2Library.getAmountOut(amountIn, rIn, rOut) < rOut);
    }

    function checkFullInputOutBelowHalfReserve(uint256 amountIn, uint112 rIn, uint112 rOut)
        public
        pure
    {
        assert(UniswapV2Library.getAmountOut(amountIn, rIn, rOut) < rOut / 2);
    }

    function checkUncheckedSumAboveMinimums(uint256 a, uint112 b) public pure {
        require(a > 0 && b > 0);
        unchecked {
            assert(a + b > 1);
        }
    }

    function checkWrappedProductBelowX(uint256 x, uint112 y, uint112 z) public pure {
        require(x > 0 && z > 0);
        unchecked {
            assert(x * y / (uint256(y) + z) < x);
        }
    }

    function checkOutWithEmptyReserveIn(uint112 amountIn, uint112 rIn, uint112 rOut) public pure {
        require(amountIn > 0 && rOut > 0);
        uint256 inFee = uint256(amountIn) * 997;
        assert(inFee * rOut / (uint256(rIn) * 1000 + inFee) < rOut);
    }

    function checkOutWithEmptyReserveOut(uint112 amountIn, uint112 rIn, uint112 rOut) public pure {
        require(amountIn > 0 && rIn > 0);
        uint256 inFee = uint256(amountIn) * 997;
        assert(inFee * rOut / (uint256(rIn) * 1000 + inFee) < rOut);
    }

    function checkOutWithOtherFee(uint112 amountIn, uint112 rIn, uint112 rOut) public pure {
        require(amountIn > 0 && rIn > 0 && rOut > 0);
        uint256 inFee = uint256(amountIn) * 997;
        assert(inFee * rOut / (uint256(rIn) * 1000 + uint256(amountIn) * 996) < rOut);
    }

    function checkOutWithWrappingSum(uint112 amountIn, uint256 rIn, uint112 rOut) public pure {
        require(amountIn > 0 && rIn > 0 && rOut > 0);
        unchecked {
            uint256 inFee = uint256(amountIn) * 997;
            assert(inFee * rOut / (rIn + inFee) < rOut);
        }
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicUniswapV2", optimized);

        for signature in [
            "checkOutBelowReserve(uint112,uint112,uint112)",
            "checkFullInputOutBelowReserve(uint256,uint112,uint112)",
            "checkWrappedProductBelowX(uint256,uint112,uint112)",
        ] {
            assert_pass(&output, signature, optimized);
        }

        for signature in [
            "checkOutWithEmptyReserveIn(uint112,uint112,uint112)",
            "checkOutWithEmptyReserveOut(uint112,uint112,uint112)",
            "checkOutWithOtherFee(uint112,uint112,uint112)",
            "checkOutWithWrappingSum(uint112,uint256,uint112)",
            "checkFullInputOutBelowHalfReserve(uint256,uint112,uint112)",
            "checkUncheckedSumAboveMinimums(uint256,uint112)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// Each checked `x -= x * y / (y + z)` or rounded-up `x -= (x * bps + 9_999) / 10_000` asks
// whether the quotient stays below the previous `x`, whose interval nests every earlier update.
// That analysis must share one node budget; with a fresh budget per level, its work doubles per
// update and outlives the symbolic timeout.
#[forgetest_init]
fn symbolic_bounds_chained_sum_divisor_updates(prj: _, cmd: _) {
    let updates = "        x -= x * y / (uint256(y) + z);\n".repeat(24);
    let rounded_up_updates = "        x -= (x * bps + 9_999) / 10_000;\n".repeat(24);
    prj.add_test(
        "SymbolicChainedUpdates.t.sol",
        &r#"
contract SymbolicChainedUpdates {
    function checkChainedUpdates(uint128 x0, uint112 y, uint112 z) public pure {
        uint256 x = x0;
UPDATES        assert(x < 2 ** 128);
    }

    function checkChainedRoundedUpUpdates(uint128 x0, uint16 bps) public pure {
        uint256 x = x0;
ROUNDED_UP_UPDATES        assert(x < 2 ** 128);
    }
}
"#
        .replace("ROUNDED_UP_UPDATES", &rounded_up_updates)
        .replace("UPDATES", &updates),
    );
    let output = cmd
        .args(["test", "--symbolic", "--json", "--symbolic-timeout", "2"])
        .assert()
        .get_output()
        .stdout
        .clone();
    // The property holds, so a stronger engine may prove it; a regression hangs instead.
    for signature in [
        "checkChainedUpdates(uint128,uint112,uint112)",
        "checkChainedRoundedUpUpdates(uint128,uint16)",
    ] {
        let result = json_test_result(&output, signature);
        assert!(
            result["symbolic"]["status"] == "pass"
                || result["symbolic"]["incomplete"]["kind"] == "timeout",
            "{result}"
        );
    }
}

// Balancer's `divUp(b, b + a)` stays at most ONE while the sum cannot wrap, but not over a wrapping
// sum or with a larger dividend.
//
// A fee rounded up adds less than one divisor, so it stays at most the amount once the rate is at
// most the divisor: `(x * y + d - 1) / d <= x`. Balancer's `mulUp` rounds up as
// `(x * y - 1) / d + 1` for a nonzero product, branching on zero or selecting it away, and stays at
// most the amount for a fee of at most 100%; a larger fee, another bound, and a zero product
// without the branch fail. Solmate's `mulDivUp` and Solady's `mulWadUp` round up as
// `x * y / d + (x * y % d != 0)`, which is also at most `x` for `y <= d`; a `y` above `d` fails,
// as do a remainder of another dividend or by another divisor, which are not ceilings.
#[forgetest_init]
fn symbolic_proves_rounded_up_fee_bound(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicRoundedUpFee.t.sol",
        r#"
library FixedPoint {
    uint256 internal constant ONE = 1e18;

    function mulUp(uint256 a, uint256 b) internal pure returns (uint256) {
        uint256 product = a * b;
        if (product == 0) return 0;
        return ((product - 1) / ONE) + 1;
    }

    function mulUpBranchless(uint256 a, uint256 b) internal pure returns (uint256 result) {
        uint256 product;
        unchecked {
            product = a * b;
        }
        require(a == 0 || product / a == b);
        assembly {
            result := mul(iszero(iszero(product)), add(div(sub(product, 1), ONE), 1))
        }
    }

    function divUp(uint256 a, uint256 b) internal pure returns (uint256) {
        require(b != 0);
        if (a == 0) return 0;
        uint256 aInflated = a * ONE;
        require(aInflated / a == ONE);
        return ((aInflated - 1) / b) + 1;
    }
}

contract SymbolicRoundedUpFee {
    function mulDivUp(uint256 x, uint256 y, uint256 d) internal pure returns (uint256 z) {
        assembly {
            if iszero(mul(d, iszero(mul(y, gt(x, div(not(0), y)))))) { revert(0, 0) }
            z := add(gt(mod(mul(x, y), d), 0), div(mul(x, y), d))
        }
    }

    function mulWadUp(uint256 x, uint256 y) internal pure returns (uint256 z) {
        assembly {
            z := mul(x, y)
            if iszero(eq(div(z, y), x)) {
                if y { revert(0, 0) }
            }
            z := add(iszero(iszero(mod(z, 1000000000000000000))), div(z, 1000000000000000000))
        }
    }

    function checkMulDivUp(uint256 x, uint256 y, uint256 d) public pure {
        require(y <= d);
        assert(mulDivUp(x, y, d) <= x);
    }

    function checkMulWadUp(uint256 x, uint256 y) public pure {
        require(y <= 1e18);
        assert(mulWadUp(x, y) <= x);
    }

    function checkAboveDivisor(uint256 x, uint256 y, uint256 d) public pure {
        require(y <= d + 1);
        assert(mulDivUp(x, y, d) <= x);
    }

    function checkOtherRemainder(uint128 x, uint128 y, uint128 d) public pure {
        require(d != 0 && y <= d);
        uint256 z;
        assembly {
            z := add(gt(mod(x, d), 0), div(mul(x, y), d))
        }
        assert(z <= x);
    }

    function checkOtherDivisor(uint128 x, uint128 y, uint128 d) public pure {
        require(d != 0 && y <= d);
        uint256 z;
        assembly {
            z := add(gt(mod(mul(x, y), 7), 0), div(mul(x, y), d))
        }
        assert(z <= x);
    }

    function checkMulUpBelowAmount(uint256 amount, uint256 fee) public pure {
        require(fee <= 1e18);
        assert(FixedPoint.mulUp(amount, fee) <= amount);
    }

    function checkBranchlessMulUpBelowAmount(uint256 amount, uint256 fee) public pure {
        require(fee <= 1e18);
        assert(FixedPoint.mulUpBranchless(amount, fee) <= amount);
    }

    function checkDivUpBaseBelowOne(uint256 balanceIn, uint256 amountIn) public pure {
        assert(FixedPoint.divUp(balanceIn, balanceIn + amountIn) <= 1e18);
    }

    function checkNarrowDivUpBaseBelowOne(uint128 balanceIn, uint128 amountIn) public pure {
        assert(FixedPoint.divUp(balanceIn, uint256(amountIn) + balanceIn) <= 1e18);
    }

    function checkDivUpWrappingSum(uint256 balanceIn, uint256 amountIn) public pure {
        uint256 total;
        unchecked {
            total = balanceIn + amountIn;
        }
        assert(FixedPoint.divUp(balanceIn, total) <= 1e18);
    }

    function checkDivUpOtherDividend(uint256 balanceIn, uint256 amountIn) public pure {
        assert(FixedPoint.divUp(balanceIn + 1, balanceIn + amountIn) <= 1e18);
    }

    function checkMulUpFeeTooLarge(uint256 amount, uint256 fee) public pure {
        require(fee <= 1e18 + 1);
        assert(FixedPoint.mulUpBranchless(amount, fee) <= amount);
    }

    function checkMulUpOtherBound(uint256 amount, uint256 fee, uint256 other) public pure {
        require(fee <= 1e18);
        assert(FixedPoint.mulUp(amount, fee) <= other);
    }

    function checkMulUpZeroProduct(uint128 amount, uint256 fee) public pure {
        require(fee <= 1e18);
        unchecked {
            assert((uint256(amount) * fee - 1) / 1e18 + 1 <= amount);
        }
    }

    function checkFeeBelowAmount(uint128 amount, uint16 bps) public pure {
        require(bps <= 10_000);
        assert((uint256(amount) * bps + 9_999) / 10_000 <= amount);
    }

    function checkMulDivUpBelowAmount(uint128 x, uint128 y, uint128 d) public pure {
        require(d != 0 && y <= d);
        assert((uint256(x) * y + d - 1) / d <= x);
    }

    function checkParenthesizedAddend(uint128 x, uint128 y, uint128 d) public pure {
        require(d != 0 && y <= d);
        assert((uint256(x) * y + (uint256(d) - 1)) / d <= x);
    }

    function checkAddendTooLarge(uint128 amount, uint16 bps) public pure {
        require(bps <= 10_000);
        assert((uint256(amount) * bps + 10_000) / 10_000 <= amount);
    }

    function checkRateTooLarge(uint128 amount, uint16 bps) public pure {
        require(bps <= 10_001);
        assert((uint256(amount) * bps + 9_999) / 10_000 <= amount);
    }

    function checkOtherAddend(uint128 x, uint128 y, uint128 d, uint128 e) public pure {
        require(d != 0 && y <= d && e != 0);
        assert((uint256(x) * y + e - 1) / d <= x);
    }

    function checkUnderflowingSubtrahend(uint128 x, uint128 y, uint128 d, uint256 c)
        public
        pure
    {
        require(d != 0 && y <= d);
        uint256 rounded;
        unchecked {
            rounded = (uint256(x) * y + d - c) / d;
        }
        assert(rounded <= x);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicRoundedUpFee", optimized);

        for signature in [
            "checkDivUpBaseBelowOne(uint256,uint256)",
            "checkNarrowDivUpBaseBelowOne(uint128,uint128)",
            "checkFeeBelowAmount(uint128,uint16)",
            "checkMulDivUpBelowAmount(uint128,uint128,uint128)",
            "checkParenthesizedAddend(uint128,uint128,uint128)",
            "checkMulUpBelowAmount(uint256,uint256)",
            "checkBranchlessMulUpBelowAmount(uint256,uint256)",
            "checkMulDivUp(uint256,uint256,uint256)",
            "checkMulWadUp(uint256,uint256)",
        ] {
            assert_pass_without_smt(&output, signature, optimized);
        }

        for signature in [
            "checkDivUpWrappingSum(uint256,uint256)",
            "checkDivUpOtherDividend(uint256,uint256)",
            "checkAddendTooLarge(uint128,uint16)",
            "checkRateTooLarge(uint128,uint16)",
            "checkOtherAddend(uint128,uint128,uint128,uint128)",
            "checkUnderflowingSubtrahend(uint128,uint128,uint128,uint256)",
            "checkMulUpFeeTooLarge(uint256,uint256)",
            "checkMulUpOtherBound(uint256,uint256,uint256)",
            "checkMulUpZeroProduct(uint128,uint256)",
            "checkAboveDivisor(uint256,uint256,uint256)",
            "checkOtherRemainder(uint128,uint128,uint128)",
            "checkOtherDivisor(uint128,uint128,uint128)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// Choosing the smaller of two pool ratios, as in a constant-product mint, branches on a comparison
// of two quotients over five inputs. The local witness search must cover five variables so both
// branches are found reachable instead of falling to the solver, which returns unknown. A
// five-variable branch without a witness must still reach the solver: a nested call cannot defer it
// once `vm.unixTime` rules out the stateless retry. Five-input queries whose hard arithmetic
// fits in four search slots keep the narrower search, which completes a bound-defined fifth input
// and defers a miss behind paths that already have witnesses.
#[forgetest_init]
fn symbolic_finds_both_branches_of_min_ratio(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicMinRatio.t.sol",
        r#"
contract SymbolicMinRatio {
    function liquidity(uint112 a0, uint112 a1, uint112 r0, uint112 r1, uint128 supply)
        internal
        pure
        returns (uint256 l0, uint256 l)
    {
        l0 = uint256(a0) * supply / r0;
        uint256 l1 = uint256(a1) * supply / r1;
        l = l0 < l1 ? l0 : l1;
    }

    function checkMinBelowFirstRatio(uint112 a0, uint112 a1, uint112 r0, uint112 r1, uint128 supply)
        public
        pure
    {
        require(r0 != 0 && r1 != 0);
        (uint256 l0, uint256 l) = liquidity(a0, a1, r0, r1, supply);
        assert(l <= l0);
    }

    function checkMinIsFirstRatio(uint112 a0, uint112 a1, uint112 r0, uint112 r1, uint128 supply)
        public
        pure
    {
        require(r0 != 0 && r1 != 0);
        (uint256 l0, uint256 l) = liquidity(a0, a1, r0, r1, supply);
        assert(l == l0);
    }

    function checkQuoteCompletedFromAssertion(
        uint112 amount,
        uint112 supply,
        uint112 r0,
        uint112 r1,
        uint256 quote
    ) public pure {
        require(amount != 0 && r0 != 0 && r1 != 0);
        require(uint256(amount) * supply / r0 < uint256(10) * supply / r1);
        assert(quote != (uint256(amount) << 128) + 12345);
    }
}

interface Vm {
    function assume(bool condition) external pure;
    function unixTime() external view returns (uint256);
}

contract Rounded {
    function value(uint256 x, uint256 y) external pure returns (uint256) {
        unchecked {
            uint256 v = (x * y + 9) / 10;
            if (v == 37) return 1;
            if (v == 38) return 2;
        }
        return 0;
    }
}

contract PathBudget {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    Rounded rounded = new Rounded();

    function checkDeferredProductBranches(uint256 x, uint256 y, uint256 a, uint256 b, uint256 c)
        public
        view
    {
        vm.assume(a > 2);
        vm.assume(b > 4);
        vm.assume(c > 6);
        vm.assume(x >= 11 && x <= 18);
        vm.assume(y >= 19 && y <= 30);
        assert(rounded.value(x, y) != 0);
    }
}

contract Parity {
    function check(uint8 a, uint8 b, uint8 c, uint8 d, uint8 e) external pure {
        uint256 p = uint256(a) * b * c;
        uint256 q = uint256(d) * e;
        if (a % 2 == 0 && (p + 2 * q) % 2 == 1) revert();
    }
}

contract SymbolicMinRatioNested {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    Parity parity = new Parity();

    function checkNestedBranchWithoutRetry(uint8 a, uint8 b, uint8 c, uint8 d, uint8 e) public view {
        vm.unixTime();
        parity.check(a, b, c, d, e);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicMinRatio", optimized);

        assert_pass(
            &output,
            "checkMinBelowFirstRatio(uint112,uint112,uint112,uint112,uint128)",
            optimized,
        );

        assert_confirmed_counterexample(
            &output,
            "checkMinIsFirstRatio(uint112,uint112,uint112,uint112,uint128)",
            optimized,
        );

        assert_pass(
            &output,
            "checkNestedBranchWithoutRetry(uint8,uint8,uint8,uint8,uint8)",
            optimized,
        );

        assert_confirmed_counterexample(
            &output,
            "checkQuoteCompletedFromAssertion(uint112,uint112,uint112,uint112,uint256)",
            optimized,
        );

        let output = forge_stdout(
            &mut cmd,
            [
                "test",
                "--symbolic",
                "--json",
                "--symbolic-width",
                "4",
                "--match-contract",
                "PathBudget",
            ],
            false,
        );
        assert_confirmed_counterexample(
            &output,
            "checkDeferredProductBranches(uint256,uint256,uint256,uint256,uint256)",
            optimized,
        );
    }
}

// A TWAP over a Uniswap V2 cumulative-price window stays at most a ceiling `m` once
// `m * (t2 - t1) >= c2 - c1`. The guard's revert branch has the small witness `m = 0`, `t2 = 1`,
// `c2 = 1`, but its preferred search over `m`, `t1` and `t2` completes `c1 == c2`, so the local
// search retries all five inputs instead of handing the branch to the solver, which is slow on it.
// Without the guard the average exceeds `m`.
#[forgetest_init]
fn symbolic_finds_twap_ceiling_guard_witness(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicTwapCeiling.t.sol",
        r#"
contract SymbolicTwapCeiling {
    function checkTwapBelowCeiling(uint32 t1, uint32 t2, uint224 c1, uint224 c2, uint256 m)
        public
        pure
    {
        require(t2 > t1 && c2 >= c1);
        require(m * (t2 - t1) >= c2 - c1);
        assert((c2 - c1) / (t2 - t1) <= m);
    }

    function checkTwapWithoutCeiling(uint32 t1, uint32 t2, uint224 c1, uint224 c2, uint256 m)
        public
        pure
    {
        require(t2 > t1 && c2 >= c1);
        assert((c2 - c1) / (t2 - t1) <= m);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicTwapCeiling", optimized);
        assert_pass_without_smt(
            &output,
            "checkTwapBelowCeiling(uint32,uint32,uint224,uint224,uint256)",
            optimized,
        );
        assert_confirmed_counterexample(
            &output,
            "checkTwapWithoutCeiling(uint32,uint32,uint224,uint224,uint256)",
            optimized,
        );
    }
}

// The local witness search finds no factor pair for the nested product branch, which repeats on
// every caller path. Remembering that miss only skips the search: the branch still reaches the
// solver, which finds the pair, so the remembered miss never turns into a pass.
#[forgetest_init]
fn symbolic_repeated_hard_arith_miss_reaches_solver(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicRepeatedMiss.t.sol",
        r#"
contract FactorOracle {
    function isFactorPair(uint256 x, uint256 y) external pure returns (bool) {
        if (x <= 1000 || y <= 1000 || x >= 65536 || y >= 65536) {
            return false;
        }
        return x * y == 1009 * 1013;
    }
}

contract SymbolicRepeatedMiss {
    FactorOracle oracle;

    function setUp() public {
        oracle = new FactorOracle();
    }

    function checkNoFactorPair(uint256 x, uint256 y, bool f0, bool f1) public view {
        uint256 fee = 1;
        if (f0) fee += 1;
        if (f1) fee += 2;
        assert(!oracle.isFactorPair(x, y) && fee != 0);
    }
}
"#,
    );
    let output = forge_stdout(&mut cmd, symbolic_contract_json("SymbolicRepeatedMiss"), false);
    assert_confirmed_counterexample(&output, "checkNoFactorPair(uint256,uint256,bool,bool)", false);
}

// A weighted sum with complementary weights `u` and `k - u` divided by `k` stays at least a lower
// bound on both values, as Seaport's `AmountDeriver` rounds an offer amount down between its start
// and end amounts, but not strictly, not below one endpoint only, not with a complement of another
// total or part or one short, and not once a product or the sum wraps. A guard comparing the two
// must not prove itself.
//
// An EMA or weighted average `(p * u + q * v) / k` with `u + v <= k` stays at most a bound on
// `p` and `q`. A lerp or a two-step fee written as `a + (b - a) * t / k` stays at most `b` once
// `a <= b` and `t <= k`, but not strictly, not at most `a`, not without either guard, and not
// with another start or the reversed difference `a - b`. Likewise a Dutch auction price
// `s - (s - e) * t / d` stays at least `e` once `e <= s` and `t <= d`, but not strictly, not at
// least another floor, not without either guard, and not with a span from another start. A time
// ramp `a + (b - a) * (t - t0) / (t1 - t0)` stays at most `b` once `t0 <= t <= t1`, as a falling
// one stays at least its end, but not strictly, not past `t1` or another deadline, not before `t0`,
// and not over a span from another start. A remainder `x % (s + 1)` stays at most `s`, but not
// strictly, so a value folded into a range, `a + x % (b - a + 1)`, stays at most `b` once `a <= b`,
// but not strictly, not without the guard, and not modulo a wider span. Seaport 1.0's reference
// `AmountDeriver` rounds an ascending consideration amount up as
// `(s * remaining + e * elapsed + (duration - 1)) / duration`, which stays at most the end amount,
// written with checked arithmetic throughout, and also when a rounding term `x` with
// `duration = x + 1` sorts to the left operand. An unchecked `duration - 1` is `sub` without the
// optimizer and `add(duration, not(0))` with it, and the final addition is then unchecked because
// intervals do not yet bound the optimized overflow guard on `duration + MAX`. A descending range
// fails, and so do rounding with the whole duration added, which reaches `e + 1` once both amounts
// are equal, adding one less than another value, and subtracting two from a duration of one, which
// wraps. An unrounded weighted sum whose first product is one less than the whole still stays at
// most the bound.
#[forgetest_init]
fn symbolic_proves_weighted_average_bound(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicWeightedAverage.t.sol",
        r#"
contract SymbolicWeightedAverage {
    uint256 internal constant WAD = 1e18;

    function checkEmaBelowCap(uint128 price, uint128 ema, uint64 alpha, uint128 cap)
        public
        pure
    {
        require(alpha <= WAD && price <= cap && ema <= cap);
        uint256 next = (uint256(price) * alpha + uint256(ema) * (WAD - alpha)) / WAD;
        assert(next <= cap);
    }

    function checkWeightedAverageBelowMax(uint128 a, uint128 b, uint64 w) public pure {
        require(w <= WAD && a <= b);
        assert((uint256(a) * w + uint256(b) * (WAD - w)) / WAD <= b);
    }

    // Parameter order changes symbol ids and so which summand the canonical sum puts first.
    function checkEmaBelowCapReordered(uint128 cap, uint64 alpha, uint128 price, uint128 ema)
        public
        pure
    {
        require(alpha <= WAD && price <= cap && ema <= cap);
        uint256 next = (uint256(price) * alpha + uint256(ema) * (WAD - alpha)) / WAD;
        assert(next <= cap);
    }

    function checkWeightedAverageBelowMaxReordered(uint64 w, uint128 b, uint128 a) public pure {
        require(w <= WAD && a <= b);
        assert((uint256(a) * w + uint256(b) * (WAD - w)) / WAD <= b);
    }

    function checkEmaAboveFloor(uint128 price, uint128 ema, uint64 alpha, uint128 floor)
        public
        pure
    {
        require(alpha <= WAD && floor <= price && floor <= ema);
        assert((uint256(price) * alpha + uint256(ema) * (WAD - alpha)) / WAD >= floor);
    }

    function offerAmount(uint128 s, uint128 e, uint64 start, uint64 end, uint64 nowTs)
        internal
        pure
        returns (uint256)
    {
        uint256 duration = uint256(end) - start;
        uint256 elapsed = uint256(nowTs) - start;
        uint256 remaining = duration - elapsed;
        return (uint256(s) * remaining + uint256(e) * elapsed) / duration;
    }

    function checkOfferAboveStart(uint128 s, uint128 e, uint64 start, uint64 end, uint64 nowTs)
        public
        pure
    {
        require(start <= nowTs && nowTs < end && s <= e);
        assert(offerAmount(s, e, start, end, nowTs) >= s);
    }

    function checkOfferStrictlyAboveStart(
        uint128 s,
        uint128 e,
        uint64 start,
        uint64 end,
        uint64 nowTs
    ) public pure {
        require(start <= nowTs && nowTs < end && s <= e);
        assert(offerAmount(s, e, start, end, nowTs) > s);
    }

    function checkOfferDescending(uint128 s, uint128 e, uint64 start, uint64 end, uint64 nowTs)
        public
        pure
    {
        require(start <= nowTs && nowTs < end);
        assert(offerAmount(s, e, start, end, nowTs) >= s);
    }

    function checkFloorOtherTotal(uint8 p, uint8 q, uint8 u, uint8 k, uint8 other) public pure {
        require(u <= k && u <= other && q <= p);
        assert((uint256(p) * u + uint256(q) * (other - u)) / k >= q);
    }

    function checkFloorShortComplement(uint8 p, uint8 q, uint8 u, uint8 k, uint8 b) public pure {
        require(u < k && b <= p && b <= q);
        assert((uint256(p) * u + uint256(q) * (k - u - 1)) / k >= b);
    }

    function checkFloorOtherPart(uint8 p, uint8 q, uint8 u, uint8 k, uint8 w) public pure {
        require(u <= k && w <= k && q <= p);
        assert((uint256(p) * u + uint256(q) * (k - w)) / k >= q);
    }

    // Values above `2**254` wrap with small factors, so the witness search finds the wrap. The
    // sum is checked, so only the products may wrap.
    function checkFloorWrappingProduct(uint8 x, uint8 y, uint8 u, uint8 k, uint8 b) public pure {
        uint256 p = uint256(x) * (2 ** 254 + 1);
        uint256 q = uint256(y) * (2 ** 254 + 1);
        require(k != 0 && u <= k && b <= p && b <= q);
        uint256 first;
        uint256 second;
        unchecked {
            first = p * u;
            second = q * (k - u);
        }
        assert((first + second) / k >= b);
    }

    // The products are checked, so only the sum may wrap.
    function checkFloorWrappingSum(uint8 x, uint8 y, uint8 u, uint8 k, uint8 b) public pure {
        uint256 p = uint256(x) * (2 ** 254 + 1);
        uint256 q = uint256(y) * (2 ** 254 + 1);
        require(k != 0 && u <= k && b <= p && b <= q);
        uint256 first = p * u;
        uint256 second = q * (k - u);
        uint256 total;
        unchecked {
            total = first + second;
        }
        assert(total / k >= b);
    }

    function checkFloorBelowOneEndpoint(uint128 p, uint128 q, uint8 u, uint8 k, uint128 b)
        public
        pure
    {
        require(k != 0 && u <= k && b <= p && q < b);
        assert((uint256(p) * u + uint256(q) * (k - u)) / k >= b);
    }

    // Only the guard bounds `p` and `q`, so it must not supply the ranges that decide it.
    function checkFloorGuard(uint256 p, uint256 q, uint8 u, uint256 b) public pure {
        unchecked {
            uint256 floor = b * 3;
            uint256 sum = p * u + q * (3 - u);
            require(u <= 3 && b <= p && b <= q && p <= floor && q <= floor && sum <= 1000);
            require(floor <= sum);
            assert(p <= 1000);
        }
    }

    function checkEmaAssertedWeights(uint128 price, uint128 ema, uint64 u, uint64 v, uint128 cap)
        public
        pure
    {
        require(uint256(u) + v <= WAD && price <= cap && ema <= cap);
        assert((uint256(price) * u + uint256(ema) * v) / WAD <= cap);
    }

    function checkWeightedMean(uint128 a, uint128 b, uint64 u, uint64 v, uint128 cap) public pure {
        require(a <= cap && b <= cap && uint256(u) + v != 0);
        assert((uint256(a) * u + uint256(b) * v) / (uint256(u) + v) <= cap);
    }

    // Cross-multiplied by hand; unchecked, so only the bound reaches the solver.
    function checkWeightedScaled(uint128 p, uint128 q, uint64 u, uint128 cap) public pure {
        require(u <= WAD && p <= cap && q <= cap);
        unchecked {
            assert(uint256(p) * u + uint256(q) * (WAD - u) < (uint256(cap) + 1) * WAD);
        }
    }

    // A narrowing cast masks the complement, which only lowers it.
    function checkMaskedComplement(uint128 p, uint128 q, uint256 u, uint256 k, uint128 cap)
        public
        pure
    {
        require(u <= k && k != 0 && p <= cap && q <= cap);
        unchecked {
            assert((uint256(p) * u + uint256(q) * uint128(k - u)) / k <= cap);
        }
    }

    // `cap + 1` may wrap, so the quotient comparison is not cross-multiplied, and `cap * WAD` may
    // wrap too. Unchecked, so only the bound reaches the solver.
    function checkEmaWideCap(uint256 price, uint256 ema, uint64 alpha, uint256 cap) public pure {
        require(alpha <= WAD && price <= cap && ema <= cap);
        uint256 next;
        unchecked {
            next = (price * alpha + ema * (WAD - alpha)) / WAD;
        }
        assert(next <= cap);
    }

    function checkEmaWeightsOverBudget(
        uint128 price,
        uint128 ema,
        uint64 u,
        uint64 v,
        uint128 cap
    ) public pure {
        require(uint256(u) + v <= WAD + 1 && price <= cap && ema <= cap);
        uint256 next = (uint256(price) * u + uint256(ema) * v) / WAD;
        assert(next <= cap);
    }

    function checkEmaPriceAboveCap(uint128 price, uint128 ema, uint64 alpha, uint128 cap)
        public
        pure
    {
        require(alpha <= WAD && price <= uint256(cap) + 1 && ema <= cap);
        uint256 next = (uint256(price) * alpha + uint256(ema) * (WAD - alpha)) / WAD;
        assert(next <= cap);
    }

    function checkEmaAverageAboveCap(uint128 price, uint128 ema, uint64 alpha, uint128 cap)
        public
        pure
    {
        require(alpha <= WAD && price <= cap && ema <= uint256(cap) + 1);
        uint256 next = (uint256(price) * alpha + uint256(ema) * (WAD - alpha)) / WAD;
        assert(next <= cap);
    }

    // `cap + 1` or `(cap + 1) * WAD` may wrap below the sum.
    function checkWeightedScaledWraps(uint128 p, uint128 q, uint64 u, uint256 cap) public pure {
        require(u <= WAD && p <= cap && q <= cap);
        unchecked {
            assert(uint256(p) * u + uint256(q) * (WAD - u) < (cap + 1) * WAD);
        }
    }

    // With `k == 0` both sides are zero.
    function checkWeightedZeroWhole(uint128 p, uint128 q, uint64 u, uint64 k, uint128 cap)
        public
        pure
    {
        require(u <= k && p <= cap && q <= cap);
        assert(uint256(p) * u + uint256(q) * (k - u) < (uint256(cap) + 1) * k);
    }

    function checkEmaOtherComplement(
        uint128 price,
        uint128 ema,
        uint64 alpha,
        uint64 beta,
        uint128 cap
    ) public pure {
        require(alpha <= WAD && beta <= WAD && price <= cap && ema <= cap);
        uint256 next = (uint256(price) * alpha + uint256(ema) * (WAD - beta)) / WAD;
        assert(next <= cap);
    }

    function checkEmaWrappingComplement(uint128 price, uint128 ema, uint64 alpha, uint128 cap)
        public
        pure
    {
        require(price <= cap && ema <= cap);
        uint256 next;
        unchecked {
            next = (uint256(price) * alpha + uint256(ema) * (WAD - alpha)) / WAD;
        }
        assert(next <= cap);
    }

    function checkLerpBelowEnd(uint128 a, uint128 b, uint64 t) public pure {
        require(a <= b && t <= WAD);
        assert(a + (uint256(b) - a) * t / WAD <= b);
    }

    // A fee taken on the amount's distance to a cap keeps the total within the cap.
    function checkStepFeeBelowCap(uint128 amount, uint128 cap, uint16 bps) public pure {
        require(amount <= cap && bps <= 10000);
        uint256 total = amount + (uint256(cap) - amount) * bps / 10000;
        assert(total <= cap);
    }

    // Unchecked, `b - a` wraps once `a > b`.
    function checkLerpUnorderedEnds(uint128 a, uint128 b, uint64 t) public pure {
        require(t <= WAD);
        uint256 span;
        unchecked {
            span = uint256(b) - a;
        }
        assert(a + span * t / WAD <= b);
    }

    function checkLerpWeightAboveWad(uint128 a, uint128 b, uint64 t) public pure {
        require(a <= b);
        assert(a + (uint256(b) - a) * t / WAD <= b);
    }

    function checkLerpStrictlyBelowEnd(uint128 a, uint128 b, uint64 t) public pure {
        require(a <= b && t <= WAD);
        assert(a + (uint256(b) - a) * t / WAD < b);
    }

    function checkLerpBelowStart(uint128 a, uint128 b, uint64 t) public pure {
        require(a <= b && t <= WAD);
        assert(a + (uint256(b) - a) * t / WAD <= a);
    }

    function checkLerpOtherStart(uint128 a, uint128 b, uint128 e, uint64 t) public pure {
        require(a <= b && e <= b && t <= WAD);
        assert(a + (uint256(b) - e) * t / WAD <= b);
    }

    // Unchecked, `a - b` wraps once `a < b`.
    function checkLerpSwappedSpan(uint128 a, uint128 b, uint64 t) public pure {
        require(a <= b && t <= WAD);
        uint256 span;
        unchecked {
            span = uint256(a) - b;
        }
        assert(a + span * t / WAD <= b);
    }

    function checkDutchPriceAboveEnd(uint128 start, uint128 end, uint64 elapsed, uint64 duration)
        public
        pure
    {
        require(end <= start && elapsed <= duration);
        uint256 price = start - (uint256(start) - end) * elapsed / duration;
        assert(price >= end);
    }

    function checkDutchPriceAfterDuration(
        uint128 start,
        uint128 end,
        uint64 elapsed,
        uint64 duration
    ) public pure {
        require(end <= start);
        uint256 price = start - (uint256(start) - end) * elapsed / duration;
        assert(price >= end);
    }

    // Unchecked, `start - end` wraps once `end > start`.
    function checkDutchPriceUnorderedEnds(
        uint128 start,
        uint128 end,
        uint64 elapsed,
        uint64 duration
    ) public pure {
        require(elapsed <= duration);
        uint256 span;
        unchecked {
            span = uint256(start) - end;
        }
        uint256 price = start - span * elapsed / duration;
        assert(price >= end);
    }

    function checkDutchPriceStrictlyAboveEnd(
        uint128 start,
        uint128 end,
        uint64 elapsed,
        uint64 duration
    ) public pure {
        require(end <= start && elapsed <= duration);
        uint256 price = start - (uint256(start) - end) * elapsed / duration;
        assert(price > end);
    }

    function checkDutchPriceOtherFloor(
        uint128 start,
        uint128 end,
        uint128 floor,
        uint64 elapsed,
        uint64 duration
    ) public pure {
        require(end <= start && floor <= start && elapsed <= duration);
        uint256 price = start - (uint256(start) - end) * elapsed / duration;
        assert(price >= floor);
    }

    function checkDutchPriceOtherStart(
        uint128 start,
        uint128 top,
        uint128 end,
        uint64 elapsed,
        uint64 duration
    ) public pure {
        require(end <= start && end <= top && elapsed <= duration);
        uint256 price = start - (uint256(top) - end) * elapsed / duration;
        assert(price >= end);
    }

    function checkRampBelowEnd(uint128 a, uint128 b, uint64 t0, uint64 t1, uint64 t) public pure {
        require(a <= b && t0 < t1 && t0 <= t && t <= t1);
        uint256 v = a + (uint256(b) - a) * (uint256(t) - t0) / (uint256(t1) - t0);
        assert(v <= b);
    }

    // Curve's `_A()` ramps either way, with checked `uint64` times.
    function checkCurveRampWithinEnds(uint128 a0, uint128 a1, uint64 t0, uint64 t1, uint64 t)
        public
        pure
    {
        require(t0 < t1 && t0 <= t && t <= t1);
        if (a1 > a0) {
            assert(a0 + (uint256(a1) - a0) * (t - t0) / (t1 - t0) <= a1);
        } else {
            assert(a0 - (uint256(a0) - a1) * (t - t0) / (t1 - t0) >= a1);
        }
    }

    function checkRampDownAboveEnd(uint128 a, uint128 b, uint64 t0, uint64 t1, uint64 t)
        public
        pure
    {
        require(b <= a && t0 < t1 && t0 <= t && t <= t1);
        uint256 v = a - (uint256(a) - b) * (uint256(t) - t0) / (uint256(t1) - t0);
        assert(v >= b);
    }

    function checkRampStrictlyBelowEnd(uint128 a, uint128 b, uint64 t0, uint64 t1, uint64 t)
        public
        pure
    {
        require(a <= b && t0 < t1 && t0 <= t && t <= t1);
        uint256 v = a + (uint256(b) - a) * (uint256(t) - t0) / (uint256(t1) - t0);
        assert(v < b);
    }

    function checkRampAfterEnd(uint128 a, uint128 b, uint64 t0, uint64 t1, uint64 t) public pure {
        require(a <= b && t0 < t1 && t0 <= t);
        uint256 v = a + (uint256(b) - a) * (uint256(t) - t0) / (uint256(t1) - t0);
        assert(v <= b);
    }

    // Ramps to `WAD`, so that the counterexample has few enough inputs for the local search.
    function checkRampOtherSpanStart(uint128 a, uint64 t0, uint64 t1, uint64 t2, uint64 t)
        public
        pure
    {
        require(a <= WAD && t2 < t1 && t0 <= t && t <= t1);
        uint256 v = a + (WAD - a) * (uint256(t) - t0) / (uint256(t1) - t2);
        assert(v <= WAD);
    }

    // Unchecked, `t - t0` wraps once `t < t0`.
    function checkRampBeforeStart(uint128 a, uint64 t0, uint64 t1, uint64 t) public pure {
        require(a <= WAD && t0 < t1 && t <= t1);
        uint256 v;
        unchecked {
            v = a + (WAD - a) * (uint256(t) - t0) / (uint256(t1) - t0);
        }
        assert(v <= WAD);
    }

    function checkRampOtherDeadline(
        uint128 a,
        uint128 b,
        uint64 t0,
        uint64 t1,
        uint64 t3,
        uint64 t
    ) public pure {
        require(a <= b && t0 < t1 && t0 <= t && t <= t3);
        uint256 v = a + (uint256(b) - a) * (uint256(t) - t0) / (uint256(t1) - t0);
        assert(v <= b);
    }

    function checkBoundIntoRange(uint256 x, uint128 lo, uint128 hi) public pure {
        require(lo <= hi);
        assert(uint256(lo) + x % (uint256(hi) - lo + 1) <= hi);
    }

    function checkRemainderWithinSpan(uint256 x, uint128 s) public pure {
        assert(x % (uint256(s) + 1) <= s);
    }

    function checkRemainderBelowSpan(uint256 x, uint128 s) public pure {
        assert(x % (uint256(s) + 1) < s);
    }

    function checkBoundStrictlyBelowEnd(uint256 x, uint128 lo, uint128 hi) public pure {
        require(lo <= hi);
        assert(uint256(lo) + x % (uint256(hi) - lo + 1) < hi);
    }

    // Unchecked, `hi - lo + 1` wraps once `lo > hi`: a zero modulus at `lo == hi + 1` reverts, but
    // at `lo == hi + 2` it is `MAX`, and `x == 0` leaves `lo`.
    function checkBoundIntoUnorderedRange(uint256 x, uint128 lo, uint128 hi) public pure {
        uint256 r;
        unchecked {
            r = uint256(lo) + x % (uint256(hi) - lo + 1);
        }
        assert(r <= hi);
    }

    function checkBoundIntoWiderRange(uint256 x, uint128 lo, uint128 hi) public pure {
        require(lo <= hi);
        assert(uint256(lo) + x % (uint256(hi) - lo + 2) <= hi);
    }

    function locate(uint128 s, uint128 e, uint64 start, uint64 end, uint64 nowTs, uint256 extra)
        internal
        pure
        returns (uint256)
    {
        uint256 duration = uint256(end) - start;
        uint256 elapsed = uint256(nowTs) - start;
        uint256 remaining = duration - elapsed;
        uint256 totalBeforeDivision = uint256(s) * remaining + uint256(e) * elapsed;
        unchecked {
            return (totalBeforeDivision + extra) / duration;
        }
    }

    function checkRoundUp(uint128 s, uint128 e, uint64 start, uint64 end, uint64 nowTs) public pure {
        require(start <= nowTs && nowTs < end && s <= e);
        uint256 extra;
        unchecked {
            extra = uint256(end) - start - 1;
        }
        assert(locate(s, e, start, end, nowTs, extra) <= e);
    }

    function checkRoundUpChecked(uint128 s, uint128 e, uint64 start, uint64 end, uint64 nowTs)
        public
        pure
    {
        require(start <= nowTs && nowTs < end && s <= e);
        uint256 duration = uint256(end) - start;
        uint256 elapsed = uint256(nowTs) - start;
        uint256 remaining = duration - elapsed;
        uint256 total = uint256(s) * remaining + uint256(e) * elapsed + (duration - 1);
        assert(total / duration <= e);
    }

    function checkRoundUpLeft(uint128 s, uint128 e, uint64 remaining, uint64 elapsed, uint64 extra)
        public
        pure
    {
        uint256 duration = uint256(extra) + 1;
        require(uint256(remaining) + elapsed <= duration && s <= e);
        unchecked {
            assert((uint256(s) * remaining + uint256(e) * elapsed + extra) / duration <= e);
        }
    }

    function checkDescending(uint128 s, uint128 e, uint64 start, uint64 end, uint64 nowTs)
        public
        pure
    {
        require(start <= nowTs && nowTs < end);
        assert(locate(s, e, start, end, nowTs, uint256(end) - start - 1) <= e);
    }

    function checkOtherDecrement(uint128 s, uint128 e, uint64 start, uint64 end, uint64 nowTs)
        public
        pure
    {
        require(start <= nowTs && nowTs < end && s <= e);
        assert(locate(s, e, start, end, nowTs, uint256(end) - 1) <= e);
    }

    function checkLargerDecrement(uint128 s, uint128 e, uint64 start, uint64 end, uint64 nowTs)
        public
        pure
    {
        require(start <= nowTs && nowTs < end && s <= e);
        uint256 extra;
        unchecked {
            extra = uint256(end) - start - 2;
        }
        assert(locate(s, e, start, end, nowTs, extra) <= e);
    }

    function checkWholeDuration(uint128 s, uint128 e, uint64 start, uint64 end, uint64 nowTs)
        public
        pure
    {
        require(start <= nowTs && nowTs < end && s <= e);
        assert(locate(s, e, start, end, nowTs, uint256(end) - start) <= e);
    }

    function checkWeightedProductBelowWhole(uint64 p, uint64 u, uint64 v, uint256 q, uint256 cap)
        public
        pure
    {
        uint256 product = uint256(p) * u;
        uint256 k = product + 1;
        require(uint256(u) + v <= k && p <= cap && q <= cap);
        unchecked {
            assert((product + q * v) / k <= cap);
        }
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicWeightedAverage", optimized);

        for signature in [
            "checkEmaBelowCap(uint128,uint128,uint64,uint128)",
            "checkWeightedAverageBelowMax(uint128,uint128,uint64)",
            "checkEmaBelowCapReordered(uint128,uint64,uint128,uint128)",
            "checkWeightedAverageBelowMaxReordered(uint64,uint128,uint128)",
            "checkEmaAssertedWeights(uint128,uint128,uint64,uint64,uint128)",
            "checkWeightedMean(uint128,uint128,uint64,uint64,uint128)",
            "checkEmaAboveFloor(uint128,uint128,uint64,uint128)",
            "checkOfferAboveStart(uint128,uint128,uint64,uint64,uint64)",
            "checkEmaWideCap(uint256,uint256,uint64,uint256)",
            "checkWeightedScaled(uint128,uint128,uint64,uint128)",
            "checkMaskedComplement(uint128,uint128,uint256,uint256,uint128)",
            "checkLerpBelowEnd(uint128,uint128,uint64)",
            "checkStepFeeBelowCap(uint128,uint128,uint16)",
            "checkDutchPriceAboveEnd(uint128,uint128,uint64,uint64)",
            "checkRampBelowEnd(uint128,uint128,uint64,uint64,uint64)",
            "checkCurveRampWithinEnds(uint128,uint128,uint64,uint64,uint64)",
            "checkRampDownAboveEnd(uint128,uint128,uint64,uint64,uint64)",
            "checkBoundIntoRange(uint256,uint128,uint128)",
            "checkRemainderWithinSpan(uint256,uint128)",
            "checkRoundUp(uint128,uint128,uint64,uint64,uint64)",
            "checkRoundUpChecked(uint128,uint128,uint64,uint64,uint64)",
            "checkRoundUpLeft(uint128,uint128,uint64,uint64,uint64)",
            "checkWeightedProductBelowWhole(uint64,uint64,uint64,uint256,uint256)",
        ] {
            assert_pass_without_smt(&output, signature, optimized);
        }

        assert_pass(&output, "checkFloorGuard(uint256,uint256,uint8,uint256)", optimized);

        for signature in [
            "checkEmaWeightsOverBudget(uint128,uint128,uint64,uint64,uint128)",
            "checkEmaPriceAboveCap(uint128,uint128,uint64,uint128)",
            "checkEmaAverageAboveCap(uint128,uint128,uint64,uint128)",
            "checkOfferStrictlyAboveStart(uint128,uint128,uint64,uint64,uint64)",
            "checkOfferDescending(uint128,uint128,uint64,uint64,uint64)",
            "checkFloorOtherTotal(uint8,uint8,uint8,uint8,uint8)",
            "checkFloorShortComplement(uint8,uint8,uint8,uint8,uint8)",
            "checkFloorOtherPart(uint8,uint8,uint8,uint8,uint8)",
            "checkFloorWrappingProduct(uint8,uint8,uint8,uint8,uint8)",
            "checkFloorWrappingSum(uint8,uint8,uint8,uint8,uint8)",
            "checkFloorBelowOneEndpoint(uint128,uint128,uint8,uint8,uint128)",
            "checkWeightedScaledWraps(uint128,uint128,uint64,uint256)",
            "checkWeightedZeroWhole(uint128,uint128,uint64,uint64,uint128)",
            "checkEmaOtherComplement(uint128,uint128,uint64,uint64,uint128)",
            "checkEmaWrappingComplement(uint128,uint128,uint64,uint128)",
            "checkLerpUnorderedEnds(uint128,uint128,uint64)",
            "checkLerpWeightAboveWad(uint128,uint128,uint64)",
            "checkLerpStrictlyBelowEnd(uint128,uint128,uint64)",
            "checkLerpBelowStart(uint128,uint128,uint64)",
            "checkLerpOtherStart(uint128,uint128,uint128,uint64)",
            "checkLerpSwappedSpan(uint128,uint128,uint64)",
            "checkDutchPriceAfterDuration(uint128,uint128,uint64,uint64)",
            "checkDutchPriceUnorderedEnds(uint128,uint128,uint64,uint64)",
            "checkDutchPriceStrictlyAboveEnd(uint128,uint128,uint64,uint64)",
            "checkDutchPriceOtherFloor(uint128,uint128,uint128,uint64,uint64)",
            "checkDutchPriceOtherStart(uint128,uint128,uint128,uint64,uint64)",
            "checkRampStrictlyBelowEnd(uint128,uint128,uint64,uint64,uint64)",
            "checkRampAfterEnd(uint128,uint128,uint64,uint64,uint64)",
            "checkRampOtherSpanStart(uint128,uint64,uint64,uint64,uint64)",
            "checkRampBeforeStart(uint128,uint64,uint64,uint64)",
            "checkRampOtherDeadline(uint128,uint128,uint64,uint64,uint64,uint64)",
            "checkRemainderBelowSpan(uint256,uint128)",
            "checkBoundStrictlyBelowEnd(uint256,uint128,uint128)",
            "checkBoundIntoUnorderedRange(uint256,uint128,uint128)",
            "checkBoundIntoWiderRange(uint256,uint128,uint128)",
            "checkDescending(uint128,uint128,uint64,uint64,uint64)",
            "checkOtherDecrement(uint128,uint128,uint64,uint64,uint64)",
            "checkLargerDecrement(uint128,uint128,uint64,uint64,uint64)",
            "checkWholeDuration(uint128,uint128,uint64,uint64,uint64)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// Aave's WadRayMath and PercentageMath round half up, as `(a * b + half) / unit`, so multiplying
// or dividing by the unit returns the input, and multiplying by two units doubles it: the offset
// stays below one unit and the guards rule out wrapping. A multiplier one below the unit, an
// offset of a whole unit, and an unchecked product or offset that wraps all fail.
#[forgetest_init]
fn symbolic_proves_half_up_unit_identity(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicHalfUpIdentity.t.sol",
        r#"
library WadRayMath {
    uint256 internal constant WAD = 1e18;
    uint256 internal constant HALF_WAD = 0.5e18;
    uint256 internal constant RAY = 1e27;
    uint256 internal constant HALF_RAY = 0.5e27;

    function wadMul(uint256 a, uint256 b) internal pure returns (uint256 c) {
        assembly {
            if iszero(or(iszero(b), iszero(gt(a, div(sub(not(0), HALF_WAD), b))))) {
                revert(0, 0)
            }
            c := div(add(mul(a, b), HALF_WAD), WAD)
        }
    }

    function rayMul(uint256 a, uint256 b) internal pure returns (uint256 c) {
        assembly {
            if iszero(or(iszero(b), iszero(gt(a, div(sub(not(0), HALF_RAY), b))))) {
                revert(0, 0)
            }
            c := div(add(mul(a, b), HALF_RAY), RAY)
        }
    }

    function rayDiv(uint256 a, uint256 b) internal pure returns (uint256 c) {
        assembly {
            if or(iszero(b), iszero(iszero(gt(a, div(sub(not(0), div(b, 2)), RAY))))) {
                revert(0, 0)
            }
            c := div(add(mul(a, RAY), div(b, 2)), b)
        }
    }
}

library PercentageMath {
    uint256 internal constant PERCENTAGE_FACTOR = 1e4;
    uint256 internal constant HALF_PERCENTAGE_FACTOR = 0.5e4;

    function percentMul(uint256 value, uint256 percentage) internal pure returns (uint256 result) {
        assembly {
            if iszero(
                or(
                    iszero(percentage),
                    iszero(gt(value, div(sub(not(0), HALF_PERCENTAGE_FACTOR), percentage)))
                )
            ) {
                revert(0, 0)
            }
            result := div(add(mul(value, percentage), HALF_PERCENTAGE_FACTOR), PERCENTAGE_FACTOR)
        }
    }
}

contract SymbolicHalfUpIdentity {
    function checkRayMulOne(uint256 a) public pure {
        assert(WadRayMath.rayMul(a, WadRayMath.RAY) == a);
    }

    function checkWadMulOne(uint256 a) public pure {
        assert(WadRayMath.wadMul(a, WadRayMath.WAD) == a);
    }

    function checkRayDivOne(uint256 a) public pure {
        assert(WadRayMath.rayDiv(a, WadRayMath.RAY) == a);
    }

    function checkPercentMulFull(uint256 value) public pure {
        assert(PercentageMath.percentMul(value, PercentageMath.PERCENTAGE_FACTOR) == value);
    }

    function checkRayMulTwo(uint256 a) public pure {
        assert(WadRayMath.rayMul(a, 2 * WadRayMath.RAY) == 2 * a);
    }

    function checkRayMulBelowOne(uint256 a) public pure {
        assert(WadRayMath.rayMul(a, WadRayMath.RAY - 1) == a);
    }

    function checkWholeUnitOffset(uint128 x) public pure {
        assert((uint256(x) * 1e4 + 1e4) / 1e4 == x);
    }

    function checkWrappingProduct(uint256 x) public pure {
        unchecked {
            assert((x * 1e4 + 5000) / 1e4 == x);
        }
    }

    function checkWrappingOffset(uint256 x) public pure {
        require(x <= type(uint256).max / 1e4);
        unchecked {
            assert((x * 1e4 + 9999) / 1e4 == x);
        }
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicHalfUpIdentity", optimized);
        for signature in [
            "checkRayMulOne(uint256)",
            "checkWadMulOne(uint256)",
            "checkRayDivOne(uint256)",
            "checkPercentMulFull(uint256)",
            "checkRayMulTwo(uint256)",
        ] {
            assert_pass_without_smt(&output, signature, optimized);
        }
        for signature in [
            "checkRayMulBelowOne(uint256)",
            "checkWholeUnitOffset(uint128)",
            "checkWrappingProduct(uint256)",
            "checkWrappingOffset(uint256)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// OpenZeppelin's `VestingWallet` (MIT) vests `total * (t - start) / duration` once
// `start <= t < start + duration`, so the elapsed time stays at most the duration. A stream with an
// end time bounds `t - start` by `end - start` the same way. Order guards chain, so
// `start <= t1 <= t2` also orders `start` before `t2`.
#[forgetest_init]
fn symbolic_proves_vesting_schedule_bounded(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicVestingSchedule.t.sol",
        r#"
import {Vm} from "forge-std/Vm.sol";

contract SymbolicVestingSchedule {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    uint64 private _start;
    uint64 private _duration;

    function start() public view returns (uint256) {
        return _start;
    }

    function duration() public view returns (uint256) {
        return _duration;
    }

    function end() public view returns (uint256) {
        return start() + duration();
    }

    function _vestingSchedule(uint256 totalAllocation, uint64 timestamp)
        internal
        view
        returns (uint256)
    {
        if (timestamp < start()) {
            return 0;
        } else if (timestamp >= end()) {
            return totalAllocation;
        } else {
            return (totalAllocation * (timestamp - start())) / duration();
        }
    }

    function checkVestedBelowAllocation(uint64 s, uint64 d, uint128 total, uint64 t) public {
        _start = s;
        _duration = d;
        assert(_vestingSchedule(total, t) <= total);
    }

    function checkVestedBelowWideAllocation(uint64 s, uint64 d, uint256 total, uint64 t) public {
        _start = s;
        _duration = d;
        assert(_vestingSchedule(total, t) <= total);
    }

    function checkVestedPastLongerEnd(uint64 s, uint32 d, uint128 total, uint64 t) public pure {
        require(total > 1 << 100 && d > 1 << 20);
        require(t >= s && t < uint256(s) + (uint256(d) + 2));
        assert(uint256(total) * (t - s) / d <= total);
    }

    function checkElapsedBeforeStart(uint256 s, uint256 d, uint64 t, uint256 total) public pure {
        unchecked {
            require(total <= 1 && t < 10 && s >= 10 && d > 0 && t < s + d);
            assert(total * (t - s) / d <= total);
        }
    }

    function checkElapsedAgainstOrder(uint64 s, uint64 t) public pure {
        require(t <= s);
        unchecked {
            assert(uint256(t) - s <= type(uint64).max);
        }
    }

    // A Sablier- or LlamaPay-style stream unlocks `deposit * (t - start) / (end - start)` by `end`.
    function checkStreamedBelowDeposit(uint128 deposit, uint40 start, uint40 end, uint40 t)
        public
        pure
    {
        if (end <= start || t < start || t > end) return;
        assert(uint256(deposit) * (t - start) / (end - start) <= deposit);
    }

    function checkStreamedPastEnd(uint128 deposit, uint40 start, uint40 end, uint40 t)
        public
        pure
    {
        if (end <= start || t < start) return;
        assert(uint256(deposit) * (t - start) / (end - start) <= deposit);
    }

    function checkStreamedBeforeStart(uint128 deposit, uint40 start, uint40 end, uint40 t)
        public
        pure
    {
        if (end <= start || t > end) return;
        unchecked {
            assert(uint256(deposit) * (uint256(t) - start) / (end - start) <= deposit);
        }
    }

    function checkStreamedOtherStart(
        uint128 deposit,
        uint40 start,
        uint40 other,
        uint40 end,
        uint40 t
    ) public pure {
        if (end <= other || t < start || t > end) return;
        assert(uint256(deposit) * (t - start) / (end - other) <= deposit);
    }

    // An empty stream, `start == end`, releases nothing, as EVM `div` by zero is zero. Solidity
    // comparisons reach the solver as `<` or its negation; `vm.assertLe` adds a plain `<=`, which
    // must not count as strict.
    function checkEmptyStreamReleased(uint128 deposit, uint40 start, uint40 end) public pure {
        if (end < start) return;
        vm.assertLe(start, end);
        uint256 duration = end - start;
        uint256 streamed;
        assembly {
            streamed := div(mul(deposit, duration), duration)
        }
        assert(streamed == deposit);
    }

    // Only `start <= t1 <= t2` orders `start` before `t2`, which both `t2 - start` and the cap
    // need.
    function checkVestedAtTwoTimes(
        uint128 total,
        uint64 start,
        uint64 duration,
        uint64 t1,
        uint64 t2
    ) public pure {
        if (duration == 0 || t1 > t2 || t1 < start || uint256(t2) > uint256(start) + duration) {
            return;
        }
        uint256 v1 = uint256(total) * (t1 - start) / duration;
        uint256 v2 = uint256(total) * (t2 - start) / duration;
        assert(v1 <= v2 && v2 <= total);
    }

    function checkVestedAtTwoTimesBeforeStart(
        uint128 total,
        uint64 start,
        uint64 duration,
        uint64 t1,
        uint64 t2
    ) public pure {
        if (duration == 0 || t1 > t2 || uint256(t2) > uint256(start) + duration) return;
        unchecked {
            uint256 v1 = uint256(total) * (uint256(t1) - start) / duration;
            uint256 v2 = uint256(total) * (uint256(t2) - start) / duration;
            assert(v1 <= v2 && v2 <= total);
        }
    }

    // `start <= t1` and `t2 <= t1` do not order `start` before `t2`.
    function checkVestedAtReversedTimes(
        uint128 total,
        uint64 start,
        uint64 duration,
        uint64 t1,
        uint64 t2
    ) public pure {
        if (duration == 0 || t2 > t1 || t1 < start || uint256(t1) > uint256(start) + duration) {
            return;
        }
        unchecked {
            uint256 v2 = uint256(total) * (uint256(t2) - start) / duration;
            assert(v2 <= total);
        }
    }

    // One strict link makes a whole order chain strict, so the duration below is nonzero. A chain
    // of only weak links allows an empty stream.
    function checkStreamThroughStrictChain(
        uint128 deposit,
        uint40 start,
        uint40 cliff,
        uint40 t,
        uint40 end
    ) public pure {
        if (cliff <= start || t < cliff || end < t) return;
        uint256 duration = end - start;
        uint256 streamed;
        assembly {
            streamed := div(mul(deposit, duration), duration)
        }
        assert(streamed == deposit);
    }

    function checkStreamThroughWeakChain(uint128 deposit, uint40 start, uint40 cliff, uint40 end)
        public
        pure
    {
        if (cliff < start || end < cliff) return;
        uint256 duration = end - start;
        uint256 streamed;
        assembly {
            streamed := div(mul(deposit, duration), duration)
        }
        assert(streamed == deposit);
    }

    // A derived `b <= a` must not let the subtraction rewrite drop the `d <= a` it came from.
    function checkNestedElapsedGuards(uint256 a, uint256 b, uint256 c) public pure {
        unchecked {
            uint256 t = a - b;
            uint256 d = t - c;
            if (c > t || b > d || d > a) return;
            assert(b <= a);
        }
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicVestingSchedule", optimized);

        for signature in [
            "checkVestedBelowAllocation(uint64,uint64,uint128,uint64)",
            "checkVestedBelowWideAllocation(uint64,uint64,uint256,uint64)",
            "checkStreamedBelowDeposit(uint128,uint40,uint40,uint40)",
            "checkVestedAtTwoTimes(uint128,uint64,uint64,uint64,uint64)",
            "checkStreamThroughStrictChain(uint128,uint40,uint40,uint40,uint40)",
            "checkNestedElapsedGuards(uint256,uint256,uint256)",
        ] {
            assert_pass(&output, signature, optimized);
        }
        for signature in [
            "checkStreamedBelowDeposit(uint128,uint40,uint40,uint40)",
            "checkVestedAtTwoTimes(uint128,uint64,uint64,uint64,uint64)",
        ] {
            let result = json_test_result(&output, signature);
            assert_eq!(
                result["symbolic"]["solver"]["stats"]["smt_queries"], 0,
                "optimized={optimized}: {result}"
            );
        }

        for signature in [
            "checkVestedPastLongerEnd(uint64,uint32,uint128,uint64)",
            "checkElapsedBeforeStart(uint256,uint256,uint64,uint256)",
            "checkElapsedAgainstOrder(uint64,uint64)",
            "checkStreamedPastEnd(uint128,uint40,uint40,uint40)",
            "checkStreamedBeforeStart(uint128,uint40,uint40,uint40)",
            "checkStreamedOtherStart(uint128,uint40,uint40,uint40,uint40)",
            "checkEmptyStreamReleased(uint128,uint40,uint40)",
            "checkVestedAtTwoTimesBeforeStart(uint128,uint64,uint64,uint64,uint64)",
            "checkVestedAtReversedTimes(uint128,uint64,uint64,uint64,uint64)",
            "checkStreamThroughWeakChain(uint128,uint40,uint40,uint40)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// A repayment below the close-factor cap `debt * closeFactor / 1e4` is below the debt once the
// close factor is at most 100%. With a bounded repayment the strict comparison normalizes to
// `(repay + 1) * 1e4 <= debt * closeFactor`, refuted by `debt * closeFactor <= repay * 1e4`. An
// unbounded repayment keeps the quotient, which is still at most the debt when rounded down or
// half up as in Aave's `percentMul`, for a constant or symbolic maximum factor, and when an
// unchecked product wraps. A larger factor or a rounding addend of a whole unit can exceed it.
#[forgetest_init]
fn symbolic_proves_repayment_below_strict_cap(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicStrictCap.t.sol",
        r#"
contract SymbolicStrictCap {
    uint256 internal constant PERCENTAGE_FACTOR = 1e4;
    uint256 internal constant HALF_PERCENTAGE_FACTOR = 0.5e4;

    // Half-up `percentMul` as in Aave v3's `PercentageMath`.
    function percentMul(uint256 value, uint256 percentage) internal pure returns (uint256 result) {
        assembly {
            if iszero(
                or(
                    iszero(percentage),
                    iszero(gt(value, div(sub(not(0), HALF_PERCENTAGE_FACTOR), percentage)))
                )
            ) { revert(0, 0) }
            result := div(add(mul(value, percentage), HALF_PERCENTAGE_FACTOR), PERCENTAGE_FACTOR)
        }
    }

    function cap(uint256 repay, uint256 maxRepay) internal pure returns (uint256) {
        return repay > maxRepay ? maxRepay : repay;
    }

    function capped(uint128 debt, uint128 repay, uint16 closeFactor) internal pure returns (uint256) {
        uint256 maxRepay = uint256(debt) * closeFactor / 10_000;
        return repay < maxRepay ? repay : maxRepay;
    }

    function checkRepaymentBelowDebt(uint128 debt, uint128 repay, uint16 closeFactor) public pure {
        require(closeFactor <= 10_000);
        assert(capped(debt, repay, closeFactor) <= debt);
    }

    function checkLargeCloseFactor(uint128 debt, uint128 repay, uint16 closeFactor) public pure {
        require(closeFactor <= 10_001);
        assert(capped(debt, repay, closeFactor) <= debt);
    }

    function checkOtherDebt(uint128 debt, uint128 other, uint128 repay, uint16 closeFactor)
        public
        pure
    {
        require(closeFactor <= 10_000);
        assert(capped(debt, repay, closeFactor) <= other);
    }

    function checkHalfUpCap(uint128 debt, uint256 repay, uint16 closeFactor) public pure {
        require(closeFactor <= PERCENTAGE_FACTOR);
        assert(cap(repay, percentMul(debt, closeFactor)) <= debt);
    }

    function checkTruncatedCap(uint128 debt, uint256 repay, uint16 closeFactor) public pure {
        require(closeFactor <= PERCENTAGE_FACTOR);
        assert(cap(repay, uint256(debt) * closeFactor / PERCENTAGE_FACTOR) <= debt);
    }

    function checkSymbolicMaxFactor(
        uint128 debt,
        uint256 repay,
        uint16 closeFactor,
        uint16 maxFactor
    ) public pure {
        require(closeFactor <= maxFactor);
        assert(cap(repay, uint256(debt) * closeFactor / maxFactor) <= debt);
    }

    function checkWrappedCap(uint256 debt, uint256 repay, uint16 closeFactor) public pure {
        require(closeFactor <= PERCENTAGE_FACTOR);
        uint256 maxRepay;
        unchecked {
            maxRepay = debt * closeFactor / PERCENTAGE_FACTOR;
        }
        assert(cap(repay, maxRepay) <= debt);
    }

    function checkWholeUnitAddend(uint128 debt, uint256 repay, uint16 closeFactor) public pure {
        require(closeFactor <= PERCENTAGE_FACTOR);
        uint256 rounded = (uint256(debt) * closeFactor + PERCENTAGE_FACTOR) / PERCENTAGE_FACTOR;
        assert(cap(repay, rounded) <= debt);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicStrictCap", optimized);
        for signature in [
            "checkRepaymentBelowDebt(uint128,uint128,uint16)",
            "checkHalfUpCap(uint128,uint256,uint16)",
            "checkTruncatedCap(uint128,uint256,uint16)",
            "checkSymbolicMaxFactor(uint128,uint256,uint16,uint16)",
            "checkWrappedCap(uint256,uint256,uint16)",
        ] {
            assert_pass(&output, signature, optimized);
        }
        for signature in [
            "checkLargeCloseFactor(uint128,uint128,uint16)",
            "checkOtherDebt(uint128,uint128,uint128,uint16)",
            "checkWholeUnitAddend(uint128,uint256,uint16)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// A SafeCast downcast of `amount * weight / type(uint16).max`, a share by a uint16 weight,
// succeeds and keeps the share, since it fits the amount's type. A sum one bit wider than the
// mask keeps it.
#[forgetest_init]
fn symbolic_proves_downcast_share_fits(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicDowncastShare.t.sol",
        r#"
contract SymbolicDowncastShare {
    error Overflow();

    function toUint96(uint256 value) internal pure returns (uint96) {
        if (value > type(uint96).max) revert Overflow();
        return uint96(value);
    }

    function checkDowncastShare(uint96 amount, uint16 weight) public pure {
        assert(toUint96(uint256(amount) * weight / type(uint16).max) <= amount);
    }

    function checkWideSumKeepsMask(uint96 a, uint96 b) public pure {
        uint256 s = uint256(a) + b;
        if (s >= 2 ** 96) assert(uint96(s) < s);
    }
}
"#,
    );
    for optimized in [false, true] {
        prj.update_config(|config| config.optimizer = Some(optimized));
        let output = forge_stdout(&mut cmd, symbolic_contract_json("SymbolicDowncastShare"), true);
        for signature in
            ["checkDowncastShare(uint96,uint16)", "checkWideSumKeepsMask(uint96,uint96)"]
        {
            assert_pass(&output, signature, optimized);
        }
    }
}

// A protocol takes a share of a fee, `(amount * a / k) * b / k`, which stays at most the amount
// once `a <= k` and `b <= k`, also when the share rounds up. A share factor above `k`, or a fee
// above the amount, proves nothing. Chained products share their factors, so the search must not
// walk them as a tree.
#[forgetest_init]
fn symbolic_proves_chained_share_bounded(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicChainedShare.t.sol",
        r#"
contract SymbolicChainedShare {
    function checkProtocolCut(uint128 amount, uint16 feeBps, uint16 shareBps) public pure {
        require(feeBps <= 10000 && shareBps <= 10000);
        uint256 fee = uint256(amount) * feeBps / 10000;
        assert(fee * shareBps / 10000 <= amount);
    }

    function checkProtocolCutRoundedUp(uint128 amount, uint16 feeBps, uint16 shareBps)
        public
        pure
    {
        require(feeBps <= 10000 && shareBps <= 10000);
        uint256 fee = uint256(amount) * feeBps / 10000;
        assert((fee * shareBps + 9999) / 10000 <= amount);
    }

    function checkProtocolCutRoundedPastWhole(uint128 amount, uint16 feeBps, uint16 shareBps)
        public
        pure
    {
        require(feeBps <= 10000 && shareBps <= 10000);
        uint256 fee = uint256(amount) * feeBps / 10000;
        assert((fee * shareBps + 10000) / 10000 <= amount);
    }

    function checkShareAboveWhole(uint128 amount, uint16 feeBps, uint16 shareBps) public pure {
        require(feeBps <= 10000 && shareBps <= 10001);
        uint256 fee = uint256(amount) * feeBps / 10000;
        assert(fee * shareBps / 10000 <= amount);
    }

    function checkFeeAboveAmount(uint128 amount, uint16 feeBps, uint16 shareBps) public pure {
        require(feeBps <= 10001 && shareBps <= 10000);
        uint256 fee = uint256(amount) * feeBps / 10000;
        assert(fee * shareBps / 10000 <= amount);
    }

    function checkSymbolicDenominator(uint64 amount, uint64 feeBps, uint64 shareBps, uint64 denom)
        public
        pure
    {
        require(denom > 0 && feeBps <= denom && shareBps <= denom);
        uint256 fee = uint256(amount) * feeBps / denom;
        assert(fee * shareBps / denom <= amount);
    }

    // Guards the search budget rather than the proof: every level shares both factors, so 30
    // levels would take about 2^30 recursions if each one were not charged.
    function checkSharedProducts(uint256 x, uint256 y) public pure {
        require(x < 1e17 && y < 1e17);
        (x, y) = (x * y / 1e18, x * y / 1e17);
        (x, y) = (x * y / 1e18, x * y / 1e17);
        (x, y) = (x * y / 1e18, x * y / 1e17);
        (x, y) = (x * y / 1e18, x * y / 1e17);
        (x, y) = (x * y / 1e18, x * y / 1e17);
        (x, y) = (x * y / 1e18, x * y / 1e17);
        (x, y) = (x * y / 1e18, x * y / 1e17);
        (x, y) = (x * y / 1e18, x * y / 1e17);
        (x, y) = (x * y / 1e18, x * y / 1e17);
        (x, y) = (x * y / 1e18, x * y / 1e17);
        (x, y) = (x * y / 1e18, x * y / 1e17);
        (x, y) = (x * y / 1e18, x * y / 1e17);
        (x, y) = (x * y / 1e18, x * y / 1e17);
        (x, y) = (x * y / 1e18, x * y / 1e17);
        (x, y) = (x * y / 1e18, x * y / 1e17);
        (x, y) = (x * y / 1e18, x * y / 1e17);
        (x, y) = (x * y / 1e18, x * y / 1e17);
        (x, y) = (x * y / 1e18, x * y / 1e17);
        (x, y) = (x * y / 1e18, x * y / 1e17);
        (x, y) = (x * y / 1e18, x * y / 1e17);
        (x, y) = (x * y / 1e18, x * y / 1e17);
        (x, y) = (x * y / 1e18, x * y / 1e17);
        (x, y) = (x * y / 1e18, x * y / 1e17);
        (x, y) = (x * y / 1e18, x * y / 1e17);
        (x, y) = (x * y / 1e18, x * y / 1e17);
        (x, y) = (x * y / 1e18, x * y / 1e17);
        (x, y) = (x * y / 1e18, x * y / 1e17);
        (x, y) = (x * y / 1e18, x * y / 1e17);
        (x, y) = (x * y / 1e18, x * y / 1e17);
        (x, y) = (x * y / 1e18, x * y / 1e17);
        assert(x <= 1e18);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicChainedShare", optimized);
        for signature in [
            "checkProtocolCut(uint128,uint16,uint16)",
            "checkProtocolCutRoundedUp(uint128,uint16,uint16)",
            "checkSymbolicDenominator(uint64,uint64,uint64,uint64)",
            "checkSharedProducts(uint256,uint256)",
        ] {
            assert_pass(&output, signature, optimized);
        }

        for signature in [
            "checkShareAboveWhole(uint128,uint16,uint16)",
            "checkFeeAboveAmount(uint128,uint16,uint16)",
            "checkProtocolCutRoundedPastWhole(uint128,uint16,uint16)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// Q96 and Q128 fixed-point math scales an amount with `(x * y) >> k`, which is at most `x` once
// `y <= 2**k`, even when the product wraps. Dividing by `2**k` normalizes to the same shift. A
// factor one above `2**k`, a strict comparison, or a bound on the other factor proves nothing.
#[forgetest_init]
fn symbolic_proves_shifted_product_bounded(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicShiftedProduct.t.sol",
        r#"
contract SymbolicShiftedProduct {
    function checkQ96Scale(uint128 amount, uint160 price) public pure {
        require(price <= 2 ** 96);
        assert((uint256(amount) * price) >> 96 <= amount);
    }

    function checkQ128Fees(uint128 liquidity, uint256 growth) public pure {
        require(growth <= 2 ** 128);
        assert((uint256(liquidity) * growth) >> 128 <= liquidity);
    }

    function checkQ96ScaleWrapping(uint256 amount, uint256 price) public pure {
        require(price <= 2 ** 96);
        unchecked {
            assert((amount * price) >> 96 <= amount);
        }
    }

    function checkQ96ScaleDivided(uint128 amount, uint160 price) public pure {
        require(price <= 2 ** 96);
        assert(uint256(amount) * price / 2 ** 96 <= amount);
    }

    function checkQ96ScaleAboveOne(uint128 amount, uint160 price) public pure {
        require(price <= 2 ** 96 + 1);
        assert((uint256(amount) * price) >> 96 <= amount);
    }

    function checkQ96ScaleStrict(uint128 amount, uint160 price) public pure {
        require(price <= 2 ** 96);
        assert((uint256(amount) * price) >> 96 < amount);
    }

    function checkQ96ScaleAgainstPrice(uint128 amount, uint160 price) public pure {
        require(price <= 2 ** 96);
        assert((uint256(amount) * price) >> 96 <= price);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicShiftedProduct", optimized);

        for signature in [
            "checkQ96Scale(uint128,uint160)",
            "checkQ128Fees(uint128,uint256)",
            "checkQ96ScaleWrapping(uint256,uint256)",
            "checkQ96ScaleDivided(uint128,uint160)",
        ] {
            assert_pass(&output, signature, optimized);
        }

        for signature in [
            "checkQ96ScaleAboveOne(uint128,uint160)",
            "checkQ96ScaleStrict(uint128,uint160)",
            "checkQ96ScaleAgainstPrice(uint128,uint160)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// Reward accrual scales the delta `rewardPerToken - paid`, at most the full index once
// `paid <= rewardPerToken`, so the accrued amount is at most `balance * rewardPerToken / WAD`, as
// is a delta of an earlier index. A delta of an unrelated index, or one that wraps, is not.
#[forgetest_init]
fn symbolic_proves_accrued_delta_bounded(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicAccruedDelta.t.sol",
        r#"
contract SymbolicAccruedDelta {
    uint256 internal constant WAD = 1e18;

    function checkEarnedBelowAccrual(uint128 balance, uint128 rewardPerToken, uint128 paid)
        public
        pure
    {
        require(paid <= rewardPerToken);
        uint256 earned = uint256(balance) * (uint256(rewardPerToken) - paid) / WAD;
        assert(earned <= uint256(balance) * rewardPerToken / WAD);
    }

    function checkEarnedBelowLaterIndex(
        uint128 balance,
        uint128 rewardPerToken,
        uint128 last,
        uint128 paid
    ) public pure {
        require(paid <= last && last <= rewardPerToken);
        uint256 earned = uint256(balance) * (uint256(last) - paid) / WAD;
        assert(earned <= uint256(balance) * rewardPerToken / WAD);
    }

    function checkOtherIndex(uint128 balance, uint128 rewardPerToken, uint128 other, uint128 paid)
        public
        pure
    {
        require(paid <= other);
        uint256 earned = uint256(balance) * (uint256(other) - paid) / WAD;
        assert(earned <= uint256(balance) * rewardPerToken / WAD);
    }

    function checkWrappedDelta(uint128 x, uint128 e) public pure {
        unchecked {
            assert((uint256(x) - e) / 7 <= uint256(x) / 7);
        }
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicAccruedDelta", optimized);
        for signature in [
            "checkEarnedBelowAccrual(uint128,uint128,uint128)",
            "checkEarnedBelowLaterIndex(uint128,uint128,uint128,uint128)",
        ] {
            assert_pass_without_smt(&output, signature, optimized);
        }
        for signature in [
            "checkOtherIndex(uint128,uint128,uint128,uint128)",
            "checkWrappedDelta(uint128,uint128)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// A vault converts a share balance to `balance * totalAssets / totalSupply`, at most the total
// assets once `balance <= totalSupply`, and may also check the result against its idle liquidity.
// That check implies the total's type bound, which is then dropped, so the bound must not rely on
// it, nor on the product fitting: a wrapped product only shrinks the quotient. A balance above
// the supply can exceed the total, and so can rounding up by a full divisor. A virtual-share
// conversion `balance * (totalAssets + 1) / (totalSupply + virtualShares)`, as in Morpho Blue's
// `toAssetsDown`, is also at most the total, even unchecked, but not strictly below it. A balance
// above the supply, a wrapped offset divisor, a larger virtual asset count, a zero symbolic
// virtual share count, and an unrelated bound all exceed it. The zero virtual share control lists
// that count first, which orders it as the divisor's addend opposite the supply.
#[forgetest_init]
fn symbolic_proves_converted_shares_below_total(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicConvertedShares.t.sol",
        r#"
contract SymbolicConvertedShares {
    function checkWithinIdle(uint128 balance, uint128 totalAssets, uint128 totalSupply, uint128 idle)
        public
        pure
    {
        require(totalSupply != 0 && balance <= totalSupply);
        uint256 assets = uint256(balance) * totalAssets / totalSupply;
        require(assets < idle);
        assert(assets <= totalAssets);
    }

    function checkBalanceAboveSupply(
        uint128 balance,
        uint128 totalAssets,
        uint128 totalSupply,
        uint128 idle
    ) public pure {
        require(totalSupply != 0 && balance <= uint256(totalSupply) + 1);
        uint256 assets = uint256(balance) * totalAssets / totalSupply;
        require(assets < idle);
        assert(assets <= totalAssets);
    }

    function checkWrappingRoundUp(uint256 x, uint256 y, uint256 d) public pure {
        require(d != 0 && y <= d);
        unchecked {
            assert((x * y + d - 1) / d <= x);
        }
    }

    function checkRoundUpPastDivisor(uint256 x, uint256 y, uint256 d) public pure {
        require(d != 0 && y <= d);
        unchecked {
            assert((x * y + d) / d <= x);
        }
    }

    function checkVirtualShares(uint128 balance, uint128 totalAssets, uint128 totalSupply)
        public
        pure
    {
        require(balance <= totalSupply);
        assert(
            uint256(balance) * (uint256(totalAssets) + 1) / (uint256(totalSupply) + 1)
                <= totalAssets
        );
    }

    function checkVirtualSharesOffset(uint128 balance, uint128 totalAssets, uint128 totalSupply)
        public
        pure
    {
        require(balance <= totalSupply);
        assert(
            uint256(balance) * (uint256(totalAssets) + 1) / (uint256(totalSupply) + 1e6)
                <= totalAssets
        );
    }

    function checkWrappingVirtualShares(uint256 x, uint256 a, uint256 b) public pure {
        require(x <= b && b < type(uint256).max);
        unchecked {
            assert(x * (a + 1) / (b + 1) <= a);
        }
    }

    function checkWrappingVirtualOffset(uint256 x, uint256 a, uint256 b) public pure {
        require(x <= b);
        unchecked {
            assert(x * (a + 1) / (b + 3) <= a);
        }
    }

    function checkVirtualSharesStrict(uint128 balance, uint128 totalAssets, uint128 totalSupply)
        public
        pure
    {
        require(balance <= totalSupply);
        assert(
            uint256(balance) * (uint256(totalAssets) + 1) / (uint256(totalSupply) + 1)
                < totalAssets
        );
    }

    function checkTwoVirtualAssets(uint128 balance, uint128 totalAssets, uint128 totalSupply)
        public
        pure
    {
        require(balance <= totalSupply);
        assert(
            uint256(balance) * (uint256(totalAssets) + 2) / (uint256(totalSupply) + 1)
                <= totalAssets
        );
    }

    function checkVirtualSharesAboveSupply(uint128 balance, uint128 totalAssets, uint128 totalSupply)
        public
        pure
    {
        require(balance <= uint256(totalSupply) + 1);
        assert(
            uint256(balance) * (uint256(totalAssets) + 1) / (uint256(totalSupply) + 1)
                <= totalAssets
        );
    }

    function checkZeroVirtualShares(
        uint128 virtualShares,
        uint128 balance,
        uint128 totalAssets,
        uint128 totalSupply
    ) public pure {
        require(totalSupply != 0 && balance <= totalSupply);
        assert(
            uint256(balance) * (uint256(totalAssets) + 1)
                / (uint256(totalSupply) + virtualShares) <= totalAssets
        );
    }

    function checkVirtualSharesOtherBound(
        uint128 balance,
        uint128 totalAssets,
        uint128 totalSupply,
        uint128 bound
    ) public pure {
        require(balance <= totalSupply);
        assert(
            uint256(balance) * (uint256(totalAssets) + 1) / (uint256(totalSupply) + 1) <= bound
        );
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicConvertedShares", optimized);
        for signature in [
            "checkWithinIdle(uint128,uint128,uint128,uint128)",
            "checkWrappingRoundUp(uint256,uint256,uint256)",
            "checkVirtualShares(uint128,uint128,uint128)",
            "checkVirtualSharesOffset(uint128,uint128,uint128)",
            "checkWrappingVirtualShares(uint256,uint256,uint256)",
        ] {
            assert_pass(&output, signature, optimized);
        }
        for signature in [
            "checkBalanceAboveSupply(uint128,uint128,uint128,uint128)",
            "checkRoundUpPastDivisor(uint256,uint256,uint256)",
            "checkVirtualSharesAboveSupply(uint128,uint128,uint128)",
            "checkWrappingVirtualOffset(uint256,uint256,uint256)",
            "checkVirtualSharesStrict(uint128,uint128,uint128)",
            "checkTwoVirtualAssets(uint128,uint128,uint128)",
            "checkZeroVirtualShares(uint128,uint128,uint128,uint128)",
            "checkVirtualSharesOtherBound(uint128,uint128,uint128,uint128)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// Unoptimized checked multiplication by a constant normalizes to `x != 0 && x <= MAX / c`. With
// nonzero factors that fit, intervals decide both conjuncts, so a scaled product such as Uniswap
// V2's `reserveIn * amountOut * 1000` is proved without the solver. A nonzero factor that may not
// fit leaves one conjunct undecided, and one that never fits decides it false; both still reach
// the overflow. The guard word `bool(x != 0 && x <= MAX / c) | bool(x == 0)` absorbs the zero
// check, so a factor that may be zero, as in Synthetix's `elapsed * rewardRate * 1e18`, is proved
// too.
#[forgetest_init]
fn symbolic_decides_unoptimized_constant_multiply_guard(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicConstantMultiplyGuard.t.sol",
        r#"
contract SymbolicConstantMultiplyGuard {
    function scale(uint256 value) external pure returns (uint256) {
        return value * 1000;
    }

    function checkScaledQuotient(uint112 reserveIn, uint112 amountOut, uint112 denominator)
        public
        pure
    {
        require(reserveIn != 0 && amountOut != 0 && denominator != 0);
        uint256 numerator = uint256(reserveIn) * amountOut * 1000;
        assert(numerator / denominator <= numerator);
    }

    function checkPossiblyZeroFactors(uint32 elapsed, uint160 rewardRate) public pure {
        uint256 scaled = uint256(elapsed) * rewardRate * 1e18;
        assert(scaled / 1e18 == uint256(elapsed) * rewardRate);
    }

    function checkLargeFactor(uint256 value) public view {
        require(value != 0);
        try this.scale(value) returns (uint256) {}
        catch {
            assert(false);
        }
    }

    function checkOverflowingFactor(uint256 value) public view {
        require(value > type(uint256).max / 1000);
        try this.scale(value) returns (uint256) {}
        catch {
            assert(false);
        }
    }
}
"#,
    );
    for optimized in [false, true] {
        let output =
            failing_contract_output(&prj, &mut cmd, "SymbolicConstantMultiplyGuard", optimized);
        for signature in [
            "checkScaledQuotient(uint112,uint112,uint112)",
            "checkPossiblyZeroFactors(uint32,uint160)",
        ] {
            assert_pass_without_smt(&output, signature, optimized);
        }
        for signature in ["checkLargeFactor(uint256)", "checkOverflowingFactor(uint256)"] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// A product that cannot wrap leaves no remainder modulo either factor, also a zero one, so Aave's
// `wadToRay` then `rayToWad` round trip returns its input, and checked `x * 1e9 % 1e9` is zero
// without the solver. In unoptimized builds the checked multiply guard `x == 0 || x <= MAX / c`
// reduces to its bound. A wrapping product, a modulus that does not divide the factor, and a
// shifted round trip all fail.
#[forgetest_init]
fn symbolic_proves_scaled_remainder_zero(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicScaledRemainder.t.sol",
        r#"
library WadRayMath {
    uint256 internal constant WAD_RAY_RATIO = 1e9;

    function rayToWad(uint256 a) internal pure returns (uint256 b) {
        assembly {
            b := div(a, WAD_RAY_RATIO)
            let remainder := mod(a, WAD_RAY_RATIO)
            if iszero(lt(remainder, div(WAD_RAY_RATIO, 2))) { b := add(b, 1) }
        }
    }

    function wadToRay(uint256 a) internal pure returns (uint256 b) {
        assembly {
            b := mul(a, WAD_RAY_RATIO)
            if iszero(eq(div(b, WAD_RAY_RATIO), a)) { revert(0, 0) }
        }
    }
}

contract SymbolicScaledRemainder {
    function checkWadRayRoundTrip(uint256 a) public pure {
        assert(WadRayMath.rayToWad(WadRayMath.wadToRay(a)) == a);
    }

    function checkCheckedRemainder(uint256 x) public pure {
        assert((x * 1e9) % 1e9 == 0);
    }

    function checkSymbolicFactor(uint128 a, uint128 b) public pure {
        assert((uint256(a) * b) % b == 0);
    }

    function checkPossiblyZeroModulus(uint128 a, uint128 b) public pure {
        uint256 remainder;
        assembly {
            remainder := mod(mul(a, b), b)
        }
        assert(remainder == 0);
    }

    function checkShiftedRoundTrip(uint256 a) public pure {
        assert(WadRayMath.rayToWad(WadRayMath.wadToRay(a) + 6e8) == a);
    }

    function checkWrappingRemainder(uint256 x) public pure {
        unchecked {
            assert((x * 1e9) % 1e9 == 0);
        }
    }

    function checkOtherModulus(uint128 x) public pure {
        assert((uint256(x) * 1e9) % 7 == 0);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicScaledRemainder", optimized);
        for signature in [
            "checkWadRayRoundTrip(uint256)",
            "checkCheckedRemainder(uint256)",
            "checkSymbolicFactor(uint128,uint128)",
            "checkPossiblyZeroModulus(uint128,uint128)",
        ] {
            assert_pass_without_smt(&output, signature, optimized);
        }
        for signature in [
            "checkShiftedRoundTrip(uint256)",
            "checkWrappingRemainder(uint256)",
            "checkOtherModulus(uint128)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// An ERC4626 vault rounds `previewMint` up, so converting those assets back to shares never
// returns fewer shares than were minted. A quotient bounded by a threshold still orders against
// other bounds and quotients by the same divisor. Rounding down instead, demanding strictly more
// shares, a quotient equal to its lower bound, or a threshold whose product with the divisor
// wraps all fail.
#[forgetest_init]
fn symbolic_proves_preview_mint_round_trip(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicPreviewMint.t.sol",
        r#"
contract SymbolicPreviewMint {
    function previewMint(uint256 shares, uint256 totalAssets, uint256 totalSupply)
        internal
        pure
        returns (uint256)
    {
        return (shares * totalAssets + totalSupply - 1) / totalSupply;
    }

    function convertToShares(uint256 assets, uint256 totalAssets, uint256 totalSupply)
        internal
        pure
        returns (uint256)
    {
        return assets * totalSupply / totalAssets;
    }

    function checkPreviewMintRoundTrip(uint128 shares, uint128 totalAssets, uint128 totalSupply)
        public
        pure
    {
        if (totalSupply == 0 || totalAssets == 0) return;
        uint256 assets = previewMint(shares, totalAssets, totalSupply);
        assert(convertToShares(assets, totalAssets, totalSupply) >= shares);
    }

    function checkPreviewMintGainsShares(uint128 shares, uint128 totalAssets, uint128 totalSupply)
        public
        pure
    {
        if (totalSupply == 0 || totalAssets == 0) return;
        uint256 assets = previewMint(shares, totalAssets, totalSupply);
        assert(convertToShares(assets, totalAssets, totalSupply) > shares);
    }

    function checkFlooredMintRoundTrip(uint128 shares, uint128 totalAssets, uint128 totalSupply)
        public
        pure
    {
        if (totalSupply == 0 || totalAssets == 0) return;
        uint256 assets = uint256(shares) * totalAssets / totalSupply;
        assert(convertToShares(assets, totalAssets, totalSupply) >= shares);
    }

    function checkQuotientOrder(uint256 n, uint128 d, uint128 k, uint256 z) public pure {
        if (d == 0) return;
        uint256 q = n / d;
        if (q >= k || k > z) return;
        assert(q <= z);
    }

    function checkSharedDivisor(uint256 m, uint256 n, uint128 d, uint128 k) public pure {
        if (d == 0 || m > n) return;
        if (n / d >= k) return;
        assert(m / d <= k);
    }

    function checkQuotientFloor(uint256 n, uint128 d, uint128 k) public pure {
        if (d == 0 || n / d < k) return;
        assert(n / d > k);
    }

    function checkWrappedThreshold(uint256 n, uint256 d, uint256 k) public pure {
        require(d != 0 && k != 0 && d % 2 ** 128 == 0 && k % 2 ** 128 == 0);
        assert(n / d >= k);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicPreviewMint", optimized);
        for signature in [
            "checkPreviewMintRoundTrip(uint128,uint128,uint128)",
            "checkQuotientOrder(uint256,uint128,uint128,uint256)",
            "checkSharedDivisor(uint256,uint256,uint128,uint128)",
        ] {
            assert_pass(&output, signature, optimized);
        }
        for signature in [
            "checkPreviewMintGainsShares(uint128,uint128,uint128)",
            "checkFlooredMintRoundTrip(uint128,uint128,uint128)",
            "checkQuotientFloor(uint256,uint128,uint128)",
            "checkWrappedThreshold(uint256,uint256,uint256)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// Utilization and remaining-share ratios scale `(total - used) * WAD / total`, which stays at
// most `WAD` once `used <= total`. A remainder of an unrelated amount, or one that wraps, is not
// bounded by the total. Compound's utilization `borrows * WAD / (cash + borrows - reserves)` is at
// most `WAD` once `reserves <= cash`, since the divisor is `borrows + (cash - reserves)`. Reserves
// above the cash, or only below the borrows, shrink the divisor below the borrows, and the rate
// reaches `WAD` exactly when the reserves equal the cash. Reserves below both amounts, or a borrow
// floor equal to the reserve cap, still bound it. A wrapped `cash + borrows` is not bounded either.
// An ERC4626 round trip through Solmate's `mulDivDown` passes its overflow guard on a quotient
// whose product cannot overflow without querying SMT. A quotient by another divisor, a smaller
// guard numerator, or a factor that may be zero can still fail the guard, and a non-strict
// `MAX / y <= x` still holds at `x == MAX / y`.
#[forgetest_init]
fn symbolic_proves_remaining_ratio_bounded(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicRemainingRatio.t.sol",
        r#"
interface Vm {
    function assertLe(uint256 left, uint256 right) external pure;
}

contract SymbolicRemainingRatio {
    Vm internal constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    uint256 internal constant WAD = 1e18;

    // Solmate's `FixedPointMathLib.mulDivDown` (MIT).
    function mulDivDown(uint256 x, uint256 y, uint256 denominator) internal pure returns (uint256 z) {
        assembly {
            if iszero(mul(denominator, iszero(mul(y, gt(x, div(not(0), y)))))) { revert(0, 0) }
            z := div(mul(x, y), denominator)
        }
    }

    function checkRemainingRatio(uint256 total, uint256 used) public pure {
        require(used <= total);
        assert(mulDivDown(total - used, WAD, total) <= WAD);
    }

    function checkUnrelatedRemainder(uint256 total, uint256 cap, uint256 used) public pure {
        require(used <= cap);
        assert(mulDivDown(cap - used, WAD, total) <= WAD);
    }

    function checkWrappedRemainder(uint256 total, uint256 used) public pure {
        uint256 remaining;
        unchecked {
            remaining = total - used;
        }
        assert(mulDivDown(remaining, WAD, total) <= WAD);
    }

    function checkUtilizationRate(uint256 cash, uint256 borrows, uint256 reserves) public pure {
        require(borrows != 0 && reserves <= cash);
        assert(borrows * WAD / (cash + borrows - reserves) <= WAD);
    }

    function checkNarrowUtilizationRate(uint128 cash, uint128 borrows, uint128 reserves)
        public
        pure
    {
        require(borrows != 0 && reserves <= cash);
        assert(uint256(borrows) * WAD / (uint256(cash) + borrows - reserves) <= WAD);
    }

    function checkUtilizationReservesBelowBoth(uint256 borrows, uint256 cash, uint256 reserves)
        public
        pure
    {
        require(borrows != 0 && reserves <= cash && reserves <= borrows);
        assert(borrows * WAD / (cash + borrows - reserves) <= WAD);
    }

    function checkNarrowUtilizationReservesAtBorrowFloor(
        uint128 cash,
        uint128 borrows,
        uint128 reserves
    ) public pure {
        require(borrows >= 100 && reserves <= 100 && reserves <= cash);
        assert(uint256(borrows) * WAD / (uint256(cash) + borrows - reserves) <= WAD);
    }

    function checkUtilizationReservesAboveCash(uint256 cash, uint256 borrows, uint256 reserves)
        public
        pure
    {
        require(borrows != 0);
        assert(borrows * WAD / (cash + borrows - reserves) <= WAD);
    }

    function checkUtilizationReservesBelowBorrows(
        uint256 cash,
        uint256 borrows,
        uint256 reserves
    ) public pure {
        require(borrows != 0 && reserves <= borrows);
        assert(borrows * WAD / (cash + borrows - reserves) <= WAD);
    }

    function checkUtilizationStrictlyBelowWad(uint256 cash, uint256 borrows, uint256 reserves)
        public
        pure
    {
        require(borrows != 0 && reserves <= cash);
        assert(borrows * WAD / (cash + borrows - reserves) < WAD);
    }

    function checkUtilizationWrappedSum(uint256 cash, uint256 borrows, uint256 reserves)
        public
        pure
    {
        require(borrows != 0 && reserves <= cash);
        uint256 total;
        unchecked {
            total = cash + borrows - reserves;
        }
        assert(borrows * WAD / total <= WAD);
    }

    function checkSharesRoundTrip(uint128 assets, uint128 supply, uint128 total) public pure {
        if (supply == 0 || total == 0) return;
        assert(mulDivDown(mulDivDown(assets, supply, total), total, supply) <= assets);
    }

    function checkOtherDivisorGuard(uint128 assets, uint128 supply, uint128 other, uint128 total)
        public
        pure
    {
        if (supply == 0 || other == 0 || total == 0) return;
        uint256 shares = mulDivDown(assets, supply, other);
        assert(!(shares > type(uint256).max / total));
    }

    function checkSmallNumeratorGuard(uint128 assets, uint128 supply, uint128 total) public pure {
        if (supply == 0 || total == 0) return;
        uint256 shares = mulDivDown(assets, supply, total);
        assert(!(shares > 1000 / total));
    }

    function checkZeroFactorGuard(uint128 assets, uint128 supply, uint128 total, uint256 y)
        public
        pure
    {
        if (supply == 0 || total == 0) return;
        uint256 shares = mulDivDown(assets, supply, total);
        uint256 overflows;
        assembly {
            overflows := gt(shares, div(not(0), y))
        }
        assert(overflows == 0);
    }

    function checkQuotientAtGuardLimit(uint256 n, uint256 y) public pure {
        if (y == 0) return;
        uint256 x = n / y;
        if (x < type(uint256).max / y) return;
        vm.assertLe(type(uint256).max / y, x);
        assert(x != type(uint256).max / y);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicRemainingRatio", optimized);
        assert_pass(&output, "checkRemainingRatio(uint256,uint256)", optimized);
        assert_pass_without_smt(
            &output,
            "checkSharesRoundTrip(uint128,uint128,uint128)",
            optimized,
        );
        for signature in [
            "checkUtilizationRate(uint256,uint256,uint256)",
            "checkNarrowUtilizationRate(uint128,uint128,uint128)",
            "checkUtilizationReservesBelowBoth(uint256,uint256,uint256)",
            "checkNarrowUtilizationReservesAtBorrowFloor(uint128,uint128,uint128)",
        ] {
            assert_pass(&output, signature, optimized);
        }
        for signature in [
            "checkUnrelatedRemainder(uint256,uint256,uint256)",
            "checkWrappedRemainder(uint256,uint256)",
            "checkOtherDivisorGuard(uint128,uint128,uint128,uint128)",
            "checkSmallNumeratorGuard(uint128,uint128,uint128)",
            "checkZeroFactorGuard(uint128,uint128,uint128,uint256)",
            "checkQuotientAtGuardLimit(uint256,uint256)",
            "checkUtilizationReservesAboveCash(uint256,uint256,uint256)",
            "checkUtilizationReservesBelowBorrows(uint256,uint256,uint256)",
            "checkUtilizationStrictlyBelowWad(uint256,uint256,uint256)",
            "checkUtilizationWrappedSum(uint256,uint256,uint256)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// A withdrawal pays out `balance * shares / supply`, at most the balance once `shares <= supply`,
// so the payout fits the balance's type and a checked fee multiply on it cannot overflow. A wrapped
// product only shrinks the payout, and an elapsed `t - s` with `t <= s + d` is at most `d`. Shares
// above the supply can pay out more than the balance, and without that order neither factor
// bounds the payout.
#[forgetest_init]
fn symbolic_proves_payout_share_bounded(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicPayoutShare.t.sol",
        r#"
contract SymbolicPayoutShare {
    function checkFeeOnPayout(uint128 balance, uint256 shares, uint256 supply, uint16 bps)
        public
        pure
    {
        require(supply != 0 && shares <= supply && bps <= 10000);
        uint256 payout = uint256(balance) * shares / supply;
        assert(payout * bps / 10000 <= payout);
    }

    function checkPayoutFits(uint128 balance, uint128 shares, uint128 supply) public pure {
        require(supply != 0 && shares <= supply);
        assert(uint256(balance) * shares / supply <= type(uint128).max);
    }

    function checkWrappedPayoutFits(uint128 balance, uint256 shares, uint256 supply)
        public
        pure
    {
        require(supply != 0 && shares <= supply);
        unchecked {
            assert(balance * shares / supply <= type(uint128).max);
        }
    }

    function checkVestedFits(uint128 total, uint256 start, uint256 time, uint256 duration)
        public
        pure
    {
        require(duration != 0 && start <= time && time <= start + duration);
        assert(uint256(total) * (time - start) / duration <= type(uint128).max);
    }

    function checkVestedBeforeStart(uint128 total, uint256 start, uint256 time, uint256 duration)
        public
        pure
    {
        require(duration != 0 && time <= start + duration);
        unchecked {
            assert(uint256(total) * (time - start) / duration <= type(uint128).max);
        }
    }

    function checkSharesAboveSupply(uint128 balance, uint128 shares, uint128 supply) public pure {
        require(supply != 0 && shares <= uint256(supply) + 1);
        assert(uint256(balance) * shares / supply <= type(uint128).max);
    }

    function checkUnorderedNarrowShares(uint256 balance, uint128 shares, uint128 supply)
        public
        pure
    {
        require(supply != 0);
        assert(balance * shares / supply <= type(uint128).max);
    }

    function checkUnorderedNarrowBalance(uint128 balance, uint256 shares, uint128 supply)
        public
        pure
    {
        require(supply != 0);
        assert(balance * shares / supply <= type(uint128).max);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicPayoutShare", optimized);

        for signature in [
            "checkFeeOnPayout(uint128,uint256,uint256,uint16)",
            "checkPayoutFits(uint128,uint128,uint128)",
            "checkWrappedPayoutFits(uint128,uint256,uint256)",
            "checkVestedFits(uint128,uint256,uint256,uint256)",
        ] {
            assert_pass(&output, signature, optimized);
        }

        for signature in [
            "checkVestedBeforeStart(uint128,uint256,uint256,uint256)",
            "checkSharesAboveSupply(uint128,uint128,uint128)",
            "checkUnorderedNarrowShares(uint256,uint128,uint128)",
            "checkUnorderedNarrowBalance(uint128,uint256,uint128)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// A perpetuals position's profit and loss, `size * (price - lastPrice) / UNIT` in checked `int256`
// as in Synthetix v3's `Position.getPnl`, stays non-negative for a long when the price rises and
// non-positive when it falls, and the reverse for a short: signed ranges show the checked
// multiplication cannot overflow and fix the sign of the price move from the asserted order. Adding
// it to the margin, `margin + pnl` compares with `margin` as `pnl` compares with zero once the
// signed sum cannot overflow. A long's funding `size * fundingDelta / UNIT` at a non-positive rate
// is non-positive, but not a short's. A gain or a loss may round to zero, a long loses on a fall
// and a short on a rise, a non-negative margin plus a non-negative gain can overflow unchecked, and
// a wider size can overflow, checked or not. Unsigned order fixes the sign of a difference only
// between non-negative words, not mixed-sign ones. A size at most zero, or below one, may still be
// zero. A checked difference compares with its minuend as its decrement compares with zero once it
// cannot overflow, so MasterChefV2's pending reward is non-negative after the accumulator grows,
// but not after it drops, not for a wide base or one near `int256.min` or `int256.max`, and not for
// an operand past `int256.max`.
#[forgetest_init]
fn symbolic_proves_signed_position_pnl(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicSignedPnl.t.sol",
        r#"
contract SymbolicSignedPnl {
    int256 internal constant UNIT = 1e18;

    function pnl(int128 size, uint128 lastPrice, uint128 price) internal pure returns (int256) {
        int256 priceShift = int256(uint256(price)) - int256(uint256(lastPrice));
        return int256(size) * priceShift / UNIT;
    }

    function checkLongGainsOnRise(int128 size, uint128 lastPrice, uint128 price) public pure {
        require(size > 0 && price >= lastPrice);
        assert(pnl(size, lastPrice, price) >= 0);
    }

    function checkLongLosesOnFall(int128 size, uint128 lastPrice, uint128 price) public pure {
        require(size > 0 && price < lastPrice);
        assert(pnl(size, lastPrice, price) <= 0);
    }

    function checkLongStrictlyLosesOnFall(int128 size, uint128 lastPrice, uint128 price)
        public
        pure
    {
        require(size > 0 && price < lastPrice);
        assert(pnl(size, lastPrice, price) < 0);
    }

    function checkLongStrictlyGainsOnRise(int128 size, uint128 lastPrice, uint128 price)
        public
        pure
    {
        require(size > 0 && price >= lastPrice);
        assert(pnl(size, lastPrice, price) > 0);
    }

    function checkMarginGrowsOnRise(uint128 margin, int128 size, uint128 lastPrice, uint128 price)
        public
        pure
    {
        require(size > 0 && price >= lastPrice);
        int256 remaining = int256(uint256(margin)) + pnl(size, lastPrice, price);
        assert(remaining >= int256(uint256(margin)));
    }

    function checkMarginShrinksOnFall(uint128 margin, uint64 size, uint128 lastPrice, uint128 price)
        public
        pure
    {
        require(price < lastPrice);
        int256 remaining = int256(uint256(margin)) + pnl(int128(uint128(size)), lastPrice, price);
        assert(remaining <= int256(uint256(margin)));
    }

    function checkMarginStrictlyGrowsOnRise(
        uint128 margin,
        int128 size,
        uint128 lastPrice,
        uint128 price
    ) public pure {
        require(size > 0 && price >= lastPrice);
        int256 remaining = int256(uint256(margin)) + pnl(size, lastPrice, price);
        assert(remaining > int256(uint256(margin)));
    }

    function checkMarginGrowsOnFall(uint128 margin, int128 size, uint128 lastPrice, uint128 price)
        public
        pure
    {
        require(size > 0 && price < lastPrice);
        int256 remaining = int256(uint256(margin)) + pnl(size, lastPrice, price);
        assert(remaining >= int256(uint256(margin)));
    }

    function checkUncheckedMarginOverflows(int256 margin, int256 gain) public pure {
        require(margin >= 0 && gain >= 0);
        int256 remaining;
        unchecked {
            remaining = margin + gain;
        }
        assert(remaining >= margin);
    }

    function checkLongGainsOnFall(int128 size, uint128 lastPrice, uint128 price) public pure {
        require(size > 0 && price < lastPrice);
        assert(pnl(size, lastPrice, price) >= 0);
    }

    function checkShortGainsOnRise(int128 size, uint128 lastPrice, uint128 price) public pure {
        require(size < 0 && price > lastPrice);
        assert(pnl(size, lastPrice, price) >= 0);
    }

    function checkShortGainsOnFall(int128 size, uint128 lastPrice, uint128 price) public pure {
        require(size < 0 && price <= lastPrice);
        assert(pnl(size, lastPrice, price) >= 0);
    }

    function checkShortLosesOnRise(int128 size, uint128 lastPrice, uint128 price) public pure {
        require(size < 0 && price >= lastPrice);
        assert(pnl(size, lastPrice, price) <= 0);
    }

    function pending(uint128 amount, uint128 accOld, uint128 accNew) internal pure returns (int256) {
        int256 rewardDebt = int256(uint256(amount) * accOld / 1e12);
        int256 accumulated = int256(uint256(amount) * accNew / 1e12);
        return accumulated - rewardDebt;
    }

    function checkPendingReward(uint128 amount, uint128 accOld, uint128 accNew) public pure {
        require(accNew >= accOld);
        assert(pending(amount, accOld, accNew) >= 0);
    }

    function checkPendingRewardAfterDrop(uint128 amount, uint128 accOld, uint128 accNew)
        public
        pure
    {
        require(uint256(accNew) + 1 >= accOld);
        assert(pending(amount, accOld, accNew) >= 0);
    }

    function checkDecayAtMostBase(int128 bias, int128 slope) public pure {
        require(slope >= 0);
        assert(int256(bias) - slope < bias);
    }

    function checkWideDecayBelowBase(int256 bias, int256 slope) public pure {
        require(slope > 0);
        unchecked {
            assert(bias - slope < bias);
        }
    }

    function checkWideDecayAtMostBase(int128 bias, int128 slope) public pure {
        require(slope >= 0);
        unchecked {
            int256 base = int256(bias) * 2 ** 128;
            assert(base - slope <= base);
        }
    }

    function checkHighGrowthAtLeastBase(uint128 offset, int128 slope) public pure {
        require(slope <= 0);
        unchecked {
            int256 base = type(int256).max - int256(uint256(offset));
            assert(base - slope >= base);
        }
    }

    function checkLowDecayAtMostBase(uint128 offset, int128 slope) public pure {
        require(slope >= 0);
        unchecked {
            int256 base = type(int256).min + int256(uint256(offset));
            assert(base - slope <= base);
        }
    }

    function checkWideDifferenceSign(uint256 a, uint128 b) public pure {
        require(a >= b);
        unchecked {
            assert(int256(a - b) >= 0);
        }
    }

    function checkWideSubtrahendSign(uint128 a, uint256 b) public pure {
        require(a < b);
        unchecked {
            assert(int256(uint256(a) - b) < 0);
        }
    }

    function checkFundingNonPositive(int128 size, int128 fundingDelta) public pure {
        require(size > 0 && fundingDelta <= 0);
        assert(int256(size) * fundingDelta / UNIT <= 0);
    }

    function checkShortFundingNonPositive(int128 size, int128 fundingDelta) public pure {
        require(size < 0 && fundingDelta <= 0);
        assert(int256(size) * fundingDelta / UNIT <= 0);
    }

    function checkAtMostZeroIsNegative(int128 size) public pure {
        require(size <= 0);
        assert(size < 0);
    }

    function checkBelowOneIsNegative(int128 size) public pure {
        require(size < 1);
        assert(size < 0);
    }

    function scale(int136 size, int128 priceShift) external pure returns (int256) {
        return int256(size) * priceShift;
    }

    function checkCheckedWideSizeOverflows(int136 size, int128 priceShift) public view {
        try this.scale(size, priceShift) returns (int256) {}
        catch {
            assert(false);
        }
    }

    function checkUncheckedFullSize(int256 size, uint128 lastPrice, uint128 price) public pure {
        require(size > 0 && price >= lastPrice);
        unchecked {
            assert(size * (int256(uint256(price)) - int256(uint256(lastPrice))) >= 0);
        }
    }

    function checkMixedSignShiftAtMostZero(uint128 a, int128 b) public pure {
        require(uint256(a) <= uint256(int256(b)));
        unchecked {
            assert(int256(uint256(a)) - int256(b) <= 0);
        }
    }

    function checkMixedSignShiftAtLeastZero(int128 a, uint128 b) public pure {
        require(uint256(b) <= uint256(int256(a)));
        unchecked {
            assert(int256(a) - int256(uint256(b)) >= 0);
        }
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicSignedPnl", optimized);
        for signature in [
            "checkLongGainsOnRise(int128,uint128,uint128)",
            "checkLongLosesOnFall(int128,uint128,uint128)",
            "checkMarginGrowsOnRise(uint128,int128,uint128,uint128)",
            "checkMarginShrinksOnFall(uint128,uint64,uint128,uint128)",
            "checkShortGainsOnFall(int128,uint128,uint128)",
            "checkShortLosesOnRise(int128,uint128,uint128)",
            "checkPendingReward(uint128,uint128,uint128)",
            "checkFundingNonPositive(int128,int128)",
        ] {
            assert_pass(&output, signature, optimized);
        }
        for signature in [
            "checkLongStrictlyGainsOnRise(int128,uint128,uint128)",
            "checkLongStrictlyLosesOnFall(int128,uint128,uint128)",
            "checkLongGainsOnFall(int128,uint128,uint128)",
            "checkMarginStrictlyGrowsOnRise(uint128,int128,uint128,uint128)",
            "checkMarginGrowsOnFall(uint128,int128,uint128,uint128)",
            "checkUncheckedMarginOverflows(int256,int256)",
            "checkShortGainsOnRise(int128,uint128,uint128)",
            "checkPendingRewardAfterDrop(uint128,uint128,uint128)",
            "checkDecayAtMostBase(int128,int128)",
            "checkWideDecayBelowBase(int256,int256)",
            "checkWideDecayAtMostBase(int128,int128)",
            "checkLowDecayAtMostBase(uint128,int128)",
            "checkHighGrowthAtLeastBase(uint128,int128)",
            "checkWideDifferenceSign(uint256,uint128)",
            "checkWideSubtrahendSign(uint128,uint256)",
            "checkShortFundingNonPositive(int128,int128)",
            "checkAtMostZeroIsNegative(int128)",
            "checkBelowOneIsNegative(int128)",
            "checkUncheckedFullSize(int256,uint128,uint128)",
            "checkCheckedWideSizeOverflows(int136,int128)",
            "checkMixedSignShiftAtMostZero(uint128,int128)",
            "checkMixedSignShiftAtLeastZero(int128,uint128)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// Curve's VotingEscrow takes a lock's bias as the checked `int128` product `slope * (end - now)`.
// A sign extension of a value that already fits `int128` is that value, so the bias of a positive
// lock is non-negative, but not for any amount. Narrowing a value above `int128.max`, at
// `2**127`, one below `int128.min`, or far below it still changes it.
#[forgetest_init]
fn symbolic_proves_sign_extension_of_fitting_value(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicSignExtension.t.sol",
        r#"
contract SymbolicSignExtension {
    int128 constant MAXTIME = 4 * 365 * 86400;

    function bias(int128 amount, uint64 end, uint64 nowTs) internal pure returns (int128) {
        int128 slope = amount / MAXTIME;
        return slope * int128(int256(uint256(end - nowTs)));
    }

    function checkLockBiasNonNegative(int128 amount, uint64 end, uint64 nowTs) public pure {
        require(amount > 0 && end > nowTs && end - nowTs <= uint128(MAXTIME));
        assert(bias(amount, end, nowTs) >= 0);
    }

    function checkLockBiasOfAnyAmount(int128 amount, uint64 end, uint64 nowTs) public pure {
        require(end > nowTs && end - nowTs <= uint128(MAXTIME));
        assert(bias(amount, end, nowTs) >= 0);
    }

    function checkNarrowedAboveInt128(uint256 value) public pure {
        require(value > 2 ** 127 && value < 2 ** 128);
        assert(int128(int256(value)) > 0);
    }

    function checkNarrowedAtBoundary(uint256 value) public pure {
        require(value != 0 && value <= 2 ** 127);
        assert(int128(int256(value)) > 0);
    }

    function checkNarrowedBelowMin(uint8 offset) public pure {
        int256 value;
        unchecked {
            value = int256(uint256(offset)) - 2 ** 127 - 1;
        }
        assert(int128(value) < 0);
    }

    function checkNarrowedFarNegative(uint8 offset) public pure {
        int256 value;
        unchecked {
            value = int256(uint256(offset)) - 2 ** 200;
        }
        assert(int128(value) < 0);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicSignExtension", optimized);
        assert_pass_without_smt(
            &output,
            "checkLockBiasNonNegative(int128,uint64,uint64)",
            optimized,
        );
        for signature in [
            "checkLockBiasOfAnyAmount(int128,uint64,uint64)",
            "checkNarrowedAboveInt128(uint256)",
            "checkNarrowedAtBoundary(uint256)",
            "checkNarrowedBelowMin(uint8)",
            "checkNarrowedFarNegative(uint8)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// A Chainlink `int256 answer` checked positive and at most the feed scale, or a rate cast by
// SafeCast's `toUint256`, is a non-negative word equal to its unsigned value, so scaling an amount
// by it cannot overflow and stays below the amount. A signed cap alone, or a negative floor,
// admits negative answers, which are huge unsigned values.
#[forgetest_init]
fn symbolic_proves_signed_price_scales(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicSignedPrice.t.sol",
        r#"
contract SymbolicSignedPrice {
    error SafeCastOverflowedIntToUint(int256 value);

    function toUint256(int256 value) internal pure returns (uint256) {
        if (value < 0) revert SafeCastOverflowedIntToUint(value);
        return uint256(value);
    }

    function checkChainlinkQuote(uint128 amount, int256 answer) public pure {
        require(answer > 0 && answer <= 1e8);
        assert(amount * uint256(answer) / 1e8 <= amount);
    }

    function checkSafeCastScale(uint128 amount, int256 rate) public pure {
        require(rate <= 1e18);
        assert(amount * toUint256(rate) / 1e18 <= amount);
    }

    function checkSafeCastStrictCap(uint128 amount, int256 rate) public pure {
        require(rate < 1e18 + 1);
        assert(amount * toUint256(rate) / 1e18 <= amount);
    }

    function checkQuoteAboveMinAnswer(uint128 amount, int256 answer) public pure {
        require(amount > 0 && answer > 1e6 && answer <= 1e8);
        assert(amount * uint256(answer) > 1e6);
    }

    function checkMissingPositivity(uint128 amount, int256 answer) public pure {
        require(answer <= 1e8);
        assert(amount * uint256(answer) / 1e8 <= amount);
    }

    function checkNegativeFloor(uint128 amount, int256 answer) public pure {
        require(answer >= -1 && answer <= 1e8);
        assert(amount * uint256(answer) / 1e8 <= amount);
    }

    function checkCapAboveScale(uint128 amount, int256 answer) public pure {
        require(answer > 0 && answer <= 1e8 + 1);
        assert(amount * uint256(answer) / 1e8 <= amount);
    }

    function checkSmallestAnswer(int256 answer) public pure {
        require(answer > 0 && answer <= 1e8);
        assert(uint256(answer) >= 2);
    }

    function checkNegativeFloorCap(int256 answer, uint256 cap) public pure {
        require(answer >= -1e8 && uint256(answer) <= cap);
        assert(cap > type(uint128).max);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicSignedPrice", optimized);
        for signature in [
            "checkChainlinkQuote(uint128,int256)",
            "checkSafeCastScale(uint128,int256)",
            "checkSafeCastStrictCap(uint128,int256)",
            "checkQuoteAboveMinAnswer(uint128,int256)",
        ] {
            assert_pass(&output, signature, optimized);
        }
        for signature in [
            "checkMissingPositivity(uint128,int256)",
            "checkNegativeFloor(uint128,int256)",
            "checkCapAboveScale(uint128,int256)",
            "checkSmallestAnswer(int256)",
            "checkNegativeFloorCap(int256,uint256)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// solc guards the checked negation `-1 * x` with `x == sdiv(x * -1, -1)`, which holds for every
// word, also for the minimum. Another factor or divisor gives another word.
#[forgetest_init]
fn symbolic_folds_guard_of_checked_negation(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicNegationGuard.t.sol",
        r#"
contract SymbolicNegationGuard {
    function divided(int256 x, int256 factor, int256 divisor) internal pure returns (int256 y) {
        assembly {
            y := sdiv(mul(x, factor), divisor)
        }
    }

    function checkGuard(int256 x) public pure {
        assert(divided(x, -1, -1) == x);
    }

    function checkOtherFactor(int256 x) public pure {
        assert(divided(x, -2, -1) == x);
    }

    function checkOtherDivisor(int256 x) public pure {
        assert(divided(x, -1, -2) == x);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicNegationGuard", optimized);
        assert_pass_without_smt(&output, "checkGuard(int256)", optimized);
        for signature in ["checkOtherFactor(int256)", "checkOtherDivisor(int256)"] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// solc guards a checked signed product with a constant by dividing it again, which holds exactly in
// the range of the variable where the product does not overflow. The functions compare each bound
// of that range with whether the call reverts.
#[forgetest_init]
fn symbolic_bounds_checked_signed_products(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicSignedProducts.t.sol",
        r#"
contract SymbolicSignedProducts {
    int256 constant MIN = type(int256).min;
    int256 constant MAX = type(int256).max;

    function timesMinusOne(int256 x) external pure returns (int256) { return x * -1; }
    function timesMinusThree(int256 x) external pure returns (int256) { return x * -3; }
    function minusThreeTimes(int256 x) external pure returns (int256) { return -3 * x; }
    function timesFour(int256 x) external pure returns (int256) { return x * 4; }
    function sevenTimes(int256 x) external pure returns (int256) { return 7 * x; }

    function checkTimesMinusOne(int256 x) public view {
        try this.timesMinusOne(x) { assert(x != MIN); } catch { assert(x == MIN); }
    }

    function checkTimesMinusThree(int256 x) public view {
        bool fits = x >= MAX / -3 && x <= MIN / -3;
        try this.timesMinusThree(x) { assert(fits); } catch { assert(!fits); }
    }

    function checkMinusThreeTimes(int256 x) public view {
        bool fits = x >= MAX / -3 && x <= MIN / -3;
        try this.minusThreeTimes(x) { assert(fits); } catch { assert(!fits); }
    }

    function checkTimesFour(int256 x) public view {
        bool fits = x >= MIN / 4 && x <= MAX / 4;
        try this.timesFour(x) { assert(fits); } catch { assert(!fits); }
    }

    function checkSevenTimes(int256 x) public view {
        bool fits = x >= MIN / 7 && x <= MAX / 7;
        try this.sevenTimes(x) { assert(fits); } catch { assert(!fits); }
    }

    // `x == MIN / 7 - 1`.
    function checkSevenTimesFitsBelow(int256 x) public view {
        require(x < 0 && x >= MIN / 7 - 1);
        try this.sevenTimes(x) {} catch { assert(false); }
    }

    // `x == MIN / -3 + 1`.
    function checkTimesMinusThreeFitsAbove(int256 x) public view {
        require(x > 0 && x <= MIN / -3 + 1);
        try this.timesMinusThree(x) {} catch { assert(false); }
    }
}
"#,
    );
    // Without the optimizer, some guards still name the zero factor, which takes a short query.
    for (optimized, queries) in [(false, 1), (true, 0)] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicSignedProducts", optimized);
        for signature in [
            "checkTimesMinusOne(int256)",
            "checkTimesMinusThree(int256)",
            "checkMinusThreeTimes(int256)",
            "checkTimesFour(int256)",
            "checkSevenTimes(int256)",
        ] {
            assert_pass(&output, signature, optimized);
            let result = json_test_result(&output, signature);
            assert!(
                result["symbolic"]["solver"]["stats"]["smt_queries"].as_u64() <= Some(queries),
                "{signature} optimized={optimized}: {result}"
            );
        }
        for signature in
            ["checkSevenTimesFitsBelow(int256)", "checkTimesMinusThreeFitsAbove(int256)"]
        {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// Morpho's AdaptiveCurveIrm scales its utilization error by a constant, `ADJUSTMENT_SPEED *
// err`, so solc's checked signed product guard `sdiv(c * err, c) == err` has no `c == 0` case.
// The error's signed range keeps the product from overflowing, so the speed stays within the
// constant. Utilization above full breaks the bound, and a factor past `int256.max / c`
// overflows. The quotient equals that factor, not another value, and not for a zero factor.
#[forgetest_init]
fn symbolic_proves_signed_constant_product(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicSignedConstantProduct.t.sol",
        r#"
contract SymbolicSignedConstantProduct {
    int256 constant WAD = 1e18;
    int256 constant ADJUSTMENT_SPEED = 50 ether / int256(365 days);

    function wMulToZero(int256 x, int256 y) internal pure returns (int256) {
        return (x * y) / WAD;
    }

    function wDivToZero(int256 x, int256 y) internal pure returns (int256) {
        return (x * WAD) / y;
    }

    function err(uint256 utilization) internal pure returns (int256) {
        int256 target = 0.9 ether;
        int256 errNormFactor = int256(utilization) > target ? WAD - target : target;
        return wDivToZero(int256(utilization) - target, errNormFactor);
    }

    function checkSpeedWithinAdjustment(uint64 utilization) public pure {
        require(utilization <= uint256(WAD));
        int256 speed = wMulToZero(ADJUSTMENT_SPEED, err(utilization));
        assert(speed >= -ADJUSTMENT_SPEED && speed <= ADJUSTMENT_SPEED);
    }

    function checkSpeedAboveFullUtilization(uint64 utilization) public pure {
        require(utilization <= 2 * uint256(WAD));
        int256 speed = wMulToZero(ADJUSTMENT_SPEED, err(utilization));
        assert(speed >= -ADJUSTMENT_SPEED && speed <= ADJUSTMENT_SPEED);
    }

    function scaleDown(int256 y) external pure returns (int256) {
        return -3e18 * y;
    }

    function checkNegativeScaleFits(int128 y) public view {
        try this.scaleDown(y) {} catch { assert(false); }
    }

    function checkNegativeScaleOverflows(int256 y) public view {
        require(y >= type(int256).max / 3e18);
        try this.scaleDown(y) {} catch { assert(false); }
    }

    function checkScaledValueKeepsIdentity(int128 y) public pure {
        assert((3 * int256(y)) / 3 != int256(y) + 1);
    }

    function checkZeroFactorBreaksIdentity(int8 x, int8 y) public pure {
        bool exact;
        assembly {
            exact := eq(sdiv(mul(x, y), x), y)
        }
        assert(exact);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output =
            failing_contract_output(&prj, &mut cmd, "SymbolicSignedConstantProduct", optimized);
        for signature in [
            "checkSpeedWithinAdjustment(uint64)",
            "checkNegativeScaleFits(int128)",
            "checkScaledValueKeepsIdentity(int128)",
        ] {
            assert_pass(&output, signature, optimized);
        }
        let result = json_test_result(&output, "checkSpeedWithinAdjustment(uint64)");
        assert_eq!(result["symbolic"]["solver"]["stats"]["smt_queries"], 0, "{result}");
        for signature in [
            "checkSpeedAboveFullUtilization(uint64)",
            "checkNegativeScaleOverflows(int256)",
            "checkZeroFactorBreaksIdentity(int8,int8)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// Synthetix and MasterChef reward accrual scale a staked balance by a per-token rate
// `reward * 1e18 / supply`. With the balance at most the supply, `balance * rate` cannot overflow
// and stays within `reward * 1e18`, so the earned amount `balance * rate / 1e18` stays within
// `reward`. A balance one above the supply, or a rate over another supply, breaks the bound, and
// the latter product can overflow. The earned amount reaches `reward` at a balance equal to the
// supply when the division is exact, and a rate over another reward is not bounded by `reward`. A
// scale that can be zero breaks the strict bound.
#[forgetest_init]
fn symbolic_proves_balance_times_per_token_rate(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicRewardAccrual.t.sol",
        r#"
contract SymbolicRewardAccrual {
    function rewardPerToken(uint256 reward, uint256 supply) internal pure returns (uint256) {
        return reward * 1e18 / supply;
    }

    function checkAccruedWithinReward(uint128 balance, uint128 supply, uint128 reward) public pure {
        if (supply == 0 || balance > supply) return;
        assert(uint256(balance) * rewardPerToken(reward, supply) <= uint256(reward) * 1e18);
    }

    function checkBalanceAboveSupply(uint128 balance, uint128 supply, uint128 reward) public pure {
        if (supply == 0 || balance > uint256(supply) + 1) return;
        assert(uint256(balance) * rewardPerToken(reward, supply) <= uint256(reward) * 1e18);
    }

    function checkOtherSupply(uint128 balance, uint128 supply, uint128 other, uint128 reward)
        public
        pure
    {
        if (other == 0 || balance > supply) return;
        assert(uint256(balance) * rewardPerToken(reward, other) <= uint256(reward) * 1e18);
    }

    function earned(uint128 balance, uint128 supply, uint128 reward)
        external
        pure
        returns (uint256)
    {
        return uint256(balance) * rewardPerToken(reward, supply);
    }

    function checkEarnedOverflowsOverOtherSupply(
        uint128 balance,
        uint128 supply,
        uint128 other,
        uint128 reward
    ) public view {
        if (other == 0 || balance > supply) return;
        try this.earned(balance, other, reward) {} catch { assert(false); }
    }

    function checkEarnedWithinReward(uint128 balance, uint128 supply, uint128 reward) public pure {
        if (supply == 0 || balance > supply) return;
        assert(uint256(balance) * rewardPerToken(reward, supply) / 1e18 <= reward);
    }

    function checkPendingWithinReward(uint128 amount, uint128 supply, uint128 reward) public pure {
        if (supply == 0 || amount > supply) return;
        uint256 accPerShare = uint256(reward) * 1e12 / supply;
        assert(uint256(amount) * accPerShare / 1e12 <= reward);
    }

    function checkEarnedAboveSupply(uint128 balance, uint128 supply, uint128 reward) public pure {
        if (supply == 0 || balance > uint256(supply) + 1) return;
        assert(uint256(balance) * rewardPerToken(reward, supply) / 1e18 <= reward);
    }

    function checkEarnedBelowReward(uint128 balance, uint128 supply, uint128 reward) public pure {
        if (supply == 0 || balance > supply || reward == 0) return;
        assert(uint256(balance) * rewardPerToken(reward, supply) / 1e18 < reward);
    }

    function checkEarnedOtherReward(uint128 balance, uint128 supply, uint128 other, uint128 reward)
        public
        pure
    {
        if (supply == 0 || balance > supply) return;
        assert(uint256(balance) * rewardPerToken(other, supply) / 1e18 <= reward);
    }

    function checkEarnedZeroScale(uint128 balance, uint128 supply, uint128 x, uint128 k)
        public
        pure
    {
        if (supply == 0 || balance > supply) return;
        assert(uint256(balance) * (uint256(x) * k / supply) < (uint256(x) + 1) * k);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicRewardAccrual", optimized);
        assert_pass(&output, "checkAccruedWithinReward(uint128,uint128,uint128)", optimized);
        for signature in [
            "checkEarnedWithinReward(uint128,uint128,uint128)",
            "checkPendingWithinReward(uint128,uint128,uint128)",
        ] {
            let result = json_test_result(&output, signature);
            assert_eq!(
                result["symbolic"]["status"], "pass",
                "{signature}, optimized={optimized}: {result}"
            );
            // Without the optimizer, solc's `reward * 1e18` overflow guard, an OR of
            // complementary bool words, still reaches the solver.
            if optimized {
                assert_eq!(
                    result["symbolic"]["solver"]["stats"]["smt_queries"], 0,
                    "{signature}: {result}"
                );
            }
        }
        for signature in [
            "checkBalanceAboveSupply(uint128,uint128,uint128)",
            "checkOtherSupply(uint128,uint128,uint128,uint128)",
            "checkEarnedOverflowsOverOtherSupply(uint128,uint128,uint128,uint128)",
            "checkEarnedAboveSupply(uint128,uint128,uint128)",
            "checkEarnedBelowReward(uint128,uint128,uint128)",
            "checkEarnedOtherReward(uint128,uint128,uint128,uint128)",
            "checkEarnedZeroScale(uint128,uint128,uint128,uint128)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// A collateral ratio `collateral * WAD / debt` of at least a minimum of 100% or more implies the
// collateral covers the debt, since `collateral < debt` makes the ratio below `WAD`, even when a
// nonzero scale wraps the product. A zero scale or a minimum below the scale does not, and
// collateral equal to the debt reaches a ratio of exactly `WAD`.
#[forgetest_init]
fn symbolic_proves_collateral_ratio_covers_debt(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCollateralRatio.t.sol",
        r#"
contract SymbolicCollateralRatio {
    uint256 internal constant WAD = 1e18;

    function checkRatioCoversDebt(uint128 collateral, uint128 debt, uint128 minRatio) public pure {
        require(debt != 0 && minRatio >= WAD);
        require(uint256(collateral) * WAD / debt >= minRatio);
        assert(collateral >= debt);
    }

    function checkRatioAboveOneCoversDebt(uint128 collateral, uint128 debt, uint128 minRatio)
        public
        pure
    {
        require(debt != 0 && minRatio >= 15e17);
        require(uint256(collateral) * WAD / debt >= minRatio);
        assert(collateral >= debt);
    }

    function checkWrappingRatioCoversDebt(uint256 collateral, uint256 debt, uint256 scale)
        public
        pure
    {
        require(debt != 0 && scale != 0);
        unchecked {
            require(collateral * scale / debt >= scale);
        }
        assert(collateral >= debt);
    }

    function checkZeroScale(uint256 collateral, uint256 debt, uint256 scale) public pure {
        require(debt != 0);
        unchecked {
            require(collateral * scale / debt >= scale);
        }
        assert(collateral >= debt);
    }

    function checkMinimumBelowScale(
        uint256 collateral,
        uint256 debt,
        uint256 scale,
        uint256 minRatio
    ) public pure {
        require(debt != 0 && scale != 0 && minRatio <= scale);
        unchecked {
            require(collateral * scale / debt >= minRatio);
        }
        assert(collateral >= debt);
    }

    function checkSmallMinimum(uint128 collateral, uint128 debt, uint8 minRatio) public pure {
        require(debt != 0);
        require(uint256(collateral) * WAD / debt >= minRatio);
        assert(collateral >= debt);
    }

    function checkMinimumBelowOne(uint128 collateral, uint128 debt, uint128 minRatio) public pure {
        require(debt != 0 && minRatio >= WAD - 1);
        require(uint256(collateral) * WAD / debt >= minRatio);
        assert(collateral >= debt);
    }

    function checkCollateralEqualsDebt(uint128 collateral, uint128 debt) public pure {
        require(debt != 0 && collateral <= debt);
        require(uint256(collateral) * WAD / debt >= WAD);
        assert(collateral < debt);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicCollateralRatio", optimized);
        for signature in [
            "checkRatioCoversDebt(uint128,uint128,uint128)",
            "checkRatioAboveOneCoversDebt(uint128,uint128,uint128)",
            "checkWrappingRatioCoversDebt(uint256,uint256,uint256)",
        ] {
            assert_pass(&output, signature, optimized);
        }
        for signature in [
            "checkZeroScale(uint256,uint256,uint256)",
            "checkMinimumBelowScale(uint256,uint256,uint256,uint256)",
            "checkSmallMinimum(uint128,uint128,uint8)",
            "checkMinimumBelowOne(uint128,uint128,uint128)",
            "checkCollateralEqualsDebt(uint128,uint128)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// Vaults round shares up as `(assets * supply + total - 1) / total` and down as
// `assets * supply / total`. The ceiling is at least the floor and at most one above it once
// the sum cannot wrap, from value ranges or a checked addition. Aave's WadRayMath rounds half up
// as `(a * b + WAD / 2) / WAD` and `(a * RAY + b / 2) / b`, which is also at most one above the
// floor, as is any addend up to the divisor once `n / d + 1` cannot wrap.
#[forgetest_init]
fn symbolic_proves_additive_ceiling_bounds(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCeilingBounds.t.sol",
        r#"
contract SymbolicCeilingBounds {
    function sharesDown(uint128 assets, uint128 supply, uint128 total) internal pure returns (uint256) {
        return uint256(assets) * supply / total;
    }

    function sharesUp(uint128 assets, uint128 supply, uint128 total) internal pure returns (uint256) {
        return (uint256(assets) * supply + total - 1) / total;
    }

    function checkCeilingAboveFloor(uint128 assets, uint128 supply, uint128 total) public pure {
        require(total != 0);
        assert(sharesUp(assets, supply, total) >= sharesDown(assets, supply, total));
    }

    function checkCeilingAtMostFloorPlusOne(uint128 assets, uint128 supply, uint128 total)
        public
        pure
    {
        require(total != 0);
        assert(sharesUp(assets, supply, total) <= sharesDown(assets, supply, total) + 1);
    }

    function checkCheckedCeilingAboveFloor(uint256 n, uint256 d) public pure {
        require(d != 0);
        assert((n + d - 1) / d >= n / d);
    }

    function checkWrappedCeilingAboveFloor(uint256 n, uint256 d) public pure {
        require(d != 0);
        unchecked {
            assert((n + d - 1) / d >= n / d);
        }
    }

    function checkWrappedCeilingAtMostFloorPlusOne(uint256 n, uint256 d) public pure {
        require(d != 0);
        unchecked {
            assert((n + d - 1) / d <= n / d + 1);
        }
    }

    function checkSmallerOffset(uint128 n, uint128 d) public pure {
        require(d != 0);
        assert((uint256(n) + d - 2) / d >= uint256(n) / d);
    }

    function checkCeilingAtMostFloor(uint128 n, uint128 d) public pure {
        require(d != 0);
        assert((uint256(n) + d - 1) / d <= uint256(n) / d);
    }

    function checkOtherDivisor(uint128 n, uint128 d, uint128 e) public pure {
        require(d != 0 && e != 0);
        assert((uint256(n) + d - 1) / d >= uint256(n) / e);
    }

    function checkOtherDivisorPlusOne(uint128 n, uint128 d, uint128 e) public pure {
        require(d != 0 && e != 0);
        assert((uint256(n) + d - 1) / d <= uint256(n) / e + 1);
    }

    function checkWadMulHalfUp(uint128 a, uint128 b) public pure {
        assert((uint256(a) * b + 5e17) / 1e18 <= uint256(a) * b / 1e18 + 1);
    }

    function checkRayDivHalfUp(uint128 a, uint128 b) public pure {
        require(b != 0);
        assert((uint256(a) * 1e27 + b / 2) / b <= uint256(a) * 1e27 / b + 1);
    }

    // A zero `b` reverts in the checked division before the assertion.
    function checkRayDivHalfUpUnguarded(uint128 a, uint128 b) public pure {
        assert((uint256(a) * 1e27 + b / 2) / b <= uint256(a) * 1e27 / b + 1);
    }

    // A wrapped sum only shrinks the dividend, and `n / d + 1` cannot wrap once `d >= 2`.
    function checkWrappedHalfUpWideDivisor(uint256 n, uint256 d) public pure {
        require(d >= 2);
        unchecked {
            assert((n + d / 2) / d <= n / d + 1);
        }
    }

    // A guarded offset up to the divisor, including the divisor itself, is decided from the guard.
    function checkGuardedHalfUpOffset(uint256 n, uint256 e, uint256 d) public pure {
        require(d >= 2 && e <= d);
        unchecked {
            assert((n + e) / d <= n / d + 1);
        }
    }

    function checkDivisorOffset(uint256 n, uint256 d) public pure {
        require(d >= 2);
        unchecked {
            assert((n + d) / d <= n / d + 1);
        }
    }

    function checkWrappedHalfUpFloorPlusOne(uint256 n, uint256 d) public pure {
        require(d != 0);
        unchecked {
            assert((n + d / 2) / d <= n / d + 1);
        }
    }

    function checkCheckedHalfUpWrappedFloorPlusOne(uint256 n, uint256 d) public pure {
        require(d != 0);
        uint256 up = (n + d / 2) / d;
        unchecked {
            assert(up <= n / d + 1);
        }
    }

    function checkAddendAboveDivisor(uint128 n, uint128 d) public pure {
        require(d != 0);
        uint256 e = uint256(d) + 1;
        assert((uint256(n) + e) / d <= uint256(n) / d + 1);
    }

    function checkHalfUpOtherDivisor(uint128 a, uint128 b, uint128 c) public pure {
        require(b != 0 && c != 0);
        assert((uint256(a) * 1e27 + b / 2) / b <= uint256(a) * 1e27 / c + 1);
    }

    function checkHalfUpOtherNumerator(uint128 a, uint128 b, uint128 c) public pure {
        require(b != 0);
        assert((uint256(a) + b / 2) / b <= uint256(c) / b + 1);
    }

    function checkHalfOfOtherValue(uint128 n, uint128 c, uint128 d) public pure {
        require(d != 0);
        assert((uint256(n) + c / 2) / d <= uint256(n) / d + 1);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicCeilingBounds", optimized);
        // Unoptimized, `rayDiv` still queries the solver for its overflow-checked product.
        let ray_div =
            ["checkRayDivHalfUp(uint128,uint128)", "checkRayDivHalfUpUnguarded(uint128,uint128)"];
        let (without_queries, with_queries) =
            if optimized { (&ray_div[..], &[][..]) } else { (&[][..], &ray_div[..]) };
        for signature in [
            "checkCeilingAboveFloor(uint128,uint128,uint128)",
            "checkCeilingAtMostFloorPlusOne(uint128,uint128,uint128)",
            "checkWadMulHalfUp(uint128,uint128)",
            "checkWrappedHalfUpWideDivisor(uint256,uint256)",
            "checkGuardedHalfUpOffset(uint256,uint256,uint256)",
            "checkDivisorOffset(uint256,uint256)",
        ]
        .into_iter()
        .chain(without_queries.iter().copied())
        {
            assert_pass_without_smt(&output, signature, optimized);
        }
        // A checked `n + d` leaves its `d <= ~n` guard instead of a bounded range.
        for signature in ["checkCheckedCeilingAboveFloor(uint256,uint256)"]
            .into_iter()
            .chain(with_queries.iter().copied())
        {
            assert_pass(&output, signature, optimized);
        }
        for signature in [
            "checkWrappedCeilingAboveFloor(uint256,uint256)",
            "checkWrappedCeilingAtMostFloorPlusOne(uint256,uint256)",
            "checkSmallerOffset(uint128,uint128)",
            "checkCeilingAtMostFloor(uint128,uint128)",
            "checkOtherDivisor(uint128,uint128,uint128)",
            "checkOtherDivisorPlusOne(uint128,uint128,uint128)",
            "checkWrappedHalfUpFloorPlusOne(uint256,uint256)",
            "checkCheckedHalfUpWrappedFloorPlusOne(uint256,uint256)",
            "checkAddendAboveDivisor(uint128,uint128)",
            "checkHalfUpOtherDivisor(uint128,uint128,uint128)",
            "checkHalfUpOtherNumerator(uint128,uint128,uint128)",
            "checkHalfOfOtherValue(uint128,uint128,uint128)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// A vault withdrawal pays out `balance * shares / supply` and keeps a fee of `payout * bps /
// 10000`, so the net payout stays within the balance once `shares <= supply` and `bps <= 10000`.
// Fees taken again from each net stay within the balance too. The net can equal the balance, and
// shares above the supply pay out more than it. Unchecked, a fee above the payout or an unrelated
// deduction wraps past the balance.
#[forgetest_init]
fn symbolic_proves_payout_minus_fee_bounded(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicPayoutMinusFee.t.sol",
        r#"
contract SymbolicPayoutMinusFee {
    function checkPayoutAfterFee(uint128 balance, uint128 shares, uint128 supply, uint16 bps)
        public
        pure
    {
        if (supply == 0 || shares > supply || bps > 10000) return;
        uint256 payout = uint256(balance) * shares / supply;
        uint256 fee = payout * bps / 10000;
        assert(payout - fee <= balance);
    }

    function checkNetBelowBalance(uint128 balance, uint128 shares, uint128 supply, uint16 bps)
        public
        pure
    {
        if (supply == 0 || shares > supply || bps > 10000) return;
        uint256 payout = uint256(balance) * shares / supply;
        uint256 fee = payout * bps / 10000;
        assert(payout - fee < balance);
    }

    function checkSharesAboveSupply(uint128 balance, uint128 shares, uint128 supply, uint16 bps)
        public
        pure
    {
        if (supply == 0 || bps > 10000) return;
        uint256 payout = uint256(balance) * shares / supply;
        uint256 fee = payout * bps / 10000;
        assert(payout - fee <= balance);
    }

    function checkFeeAboveWhole(uint128 balance, uint128 shares, uint128 supply, uint16 bps)
        public
        pure
    {
        if (supply == 0 || shares > supply || bps > 10001) return;
        uint256 payout = uint256(balance) * shares / supply;
        uint256 fee = payout * bps / 10000;
        unchecked {
            assert(payout - fee <= balance);
        }
    }

    function checkUnrelatedDeduction(
        uint128 balance,
        uint128 shares,
        uint128 supply,
        uint256 deduction
    ) public pure {
        if (supply == 0 || shares > supply) return;
        uint256 payout = uint256(balance) * shares / supply;
        unchecked {
            assert(payout - deduction <= balance);
        }
    }

    // Each fee is taken from the previous net, so every level shares its minuend with its fee and
    // the bound recurses through the whole chain.
    function checkRepeatedFees(uint128 balance, uint128 shares, uint128 supply, uint16 bps)
        public
        pure
    {
        if (supply == 0 || shares > supply || bps > 10000) return;
        uint256 net = uint256(balance) * shares / supply;
        net -= net * bps / 10000;
        net -= net * bps / 10000;
        net -= net * bps / 10000;
        net -= net * bps / 10000;
        assert(net <= balance);
        uint256 kept = balance;
        kept -= kept * bps / 10000;
        kept -= kept * bps / 10000;
        kept -= kept * bps / 10000;
        kept -= kept * bps / 10000;
        assert(kept <= balance);
    }

    // A rebated fee `fee - fee / 3` is at most `fee`, but the deduction must keep the operand
    // ranges, so the floor survives.
    function checkRebatedFeesKeepFloor(uint56 balance, uint8 bps) public pure {
        unchecked {
            uint256 x = 1 ether + uint256(balance);
            for (uint256 i; i < 4; ++i) {
                uint256 fee = x * bps / 10000;
                x -= fee - fee / 3;
            }
            assert(x > 0);
        }
    }

    // Each step rechecks the fee multiply on the previous result, so that check must share the
    // caller's interval cache instead of walking the chain again.
    function checkRebatedFeesStayBounded(uint56 balance, uint8 bps) public pure {
        unchecked {
            uint256 x = 1 ether + uint256(balance);
            for (uint256 i; i < 30; ++i) {
                uint256 fee = x * bps / 10000;
                x -= fee - fee / 3;
            }
            assert(x <= 1 ether + type(uint56).max);
        }
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicPayoutMinusFee", optimized);
        for signature in [
            "checkPayoutAfterFee(uint128,uint128,uint128,uint16)",
            "checkRepeatedFees(uint128,uint128,uint128,uint16)",
            "checkRebatedFeesKeepFloor(uint56,uint8)",
            "checkRebatedFeesStayBounded(uint56,uint8)",
        ] {
            assert_pass(&output, signature, optimized);
        }

        for signature in [
            "checkNetBelowBalance(uint128,uint128,uint128,uint16)",
            "checkSharesAboveSupply(uint128,uint128,uint128,uint16)",
            "checkFeeAboveWhole(uint128,uint128,uint128,uint16)",
            "checkUnrelatedDeduction(uint128,uint128,uint128,uint256)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// Fee splits and payment splitters floor each share `w * a / k`, and two shares with
// `a + b <= k`, or `b = k - a`, sum to at most `w`, so their checked sum cannot overflow either.
// A wrapped `a + b <= k` does not bound the shares, unless a `b <= MAX - a` guard rules out the
// wrap.
#[forgetest_init]
fn symbolic_proves_shares_within_whole(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicShares.t.sol",
        r#"
contract SymbolicShares {
    function checkFeeSplitWithinAmount(uint128 amount, uint16 protocolBps, uint16 lpBps)
        public
        pure
    {
        require(uint256(protocolBps) + lpBps <= 10_000);
        uint256 protocolFee = uint256(amount) * protocolBps / 10_000;
        uint256 lpFee = uint256(amount) * lpBps / 10_000;
        assert(protocolFee + lpFee <= amount);
    }

    function checkPayeesWithinReceived(uint128 received, uint128 sharesA, uint128 sharesB)
        public
        pure
    {
        uint256 totalShares = uint256(sharesA) + sharesB;
        require(totalShares != 0);
        uint256 paidA = uint256(received) * sharesA / totalShares;
        uint256 paidB = uint256(received) * sharesB / totalShares;
        assert(paidA + paidB <= received);
    }

    function checkUint256FeeSplitWithinAmount(uint256 amount, uint256 protocolBps, uint256 lpBps)
        public
        pure
    {
        require(protocolBps + lpBps <= 10_000);
        uint256 protocolFee = amount * protocolBps / 10_000;
        uint256 lpFee = amount * lpBps / 10_000;
        assert(protocolFee + lpFee <= amount);
    }

    function checkMaskedComplementShares(uint128 w, uint256 a, uint256 k) public pure {
        require(a <= k && k != 0);
        unchecked {
            assert(uint256(w) * a / k + uint256(w) * uint128(k - a) / k <= w);
        }
    }

    function checkFeeAndRestWithinAmount(uint128 amount, uint16 feeBps) public pure {
        require(feeBps <= 10_000);
        uint256 fee = uint256(amount) * feeBps / 10_000;
        uint256 rest = uint256(amount) * (10_000 - feeBps) / 10_000;
        assert(fee + rest <= amount);
    }

    function checkFeeSplitOverBudget(uint128 amount, uint16 protocolBps, uint16 lpBps)
        public
        pure
    {
        require(uint256(protocolBps) + lpBps <= 10_001);
        uint256 protocolFee = uint256(amount) * protocolBps / 10_000;
        uint256 lpFee = uint256(amount) * lpBps / 10_000;
        assert(protocolFee + lpFee <= amount);
    }

    function checkFeeSplitOtherDivisor(uint128 amount, uint16 protocolBps, uint16 lpBps)
        public
        pure
    {
        require(uint256(protocolBps) + lpBps <= 10_000);
        uint256 protocolFee = uint256(amount) * protocolBps / 10_000;
        uint256 lpFee = uint256(amount) * lpBps / 9_999;
        assert(protocolFee + lpFee <= amount);
    }

    function checkFeeSplitWrappedBudget(uint128 amount, uint256 protocolBps, uint256 lpBps)
        public
        pure
    {
        require(protocolBps <= 1 << 255 && lpBps <= 1 << 255);
        uint256 protocolFee;
        uint256 lpFee;
        unchecked {
            require(protocolBps + lpBps <= 10_000);
            protocolFee = uint256(amount) * protocolBps / 10_000;
            lpFee = uint256(amount) * lpBps / 10_000;
        }
        assert(protocolFee + lpFee <= amount);
    }

    function checkMaxGuardedFeeSplit(uint256 amount, uint256 protocolBps, uint256 lpBps)
        public
        pure
    {
        require(lpBps <= type(uint256).max - protocolBps);
        uint256 protocolFee;
        uint256 lpFee;
        unchecked {
            require(protocolBps + lpBps <= 10_000);
            protocolFee = amount * protocolBps / 10_000;
            lpFee = amount * lpBps / 10_000;
        }
        assert(protocolFee + lpFee <= amount);
    }

    function checkMaxGuardOnOtherOperand(uint256 amount, uint256 protocolBps, uint256 lpBps)
        public
        pure
    {
        require(lpBps <= type(uint256).max - amount);
        uint256 protocolFee;
        uint256 lpFee;
        unchecked {
            require(protocolBps + lpBps <= 10_000);
            protocolFee = amount * protocolBps / 10_000;
            lpFee = amount * lpBps / 10_000;
        }
        assert(protocolFee + lpFee <= amount);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicShares", optimized);

        for signature in [
            "checkFeeSplitWithinAmount(uint128,uint16,uint16)",
            "checkPayeesWithinReceived(uint128,uint128,uint128)",
            "checkUint256FeeSplitWithinAmount(uint256,uint256,uint256)",
            "checkMaxGuardedFeeSplit(uint256,uint256,uint256)",
            "checkFeeAndRestWithinAmount(uint128,uint16)",
            "checkMaskedComplementShares(uint128,uint256,uint256)",
        ] {
            assert_pass_without_smt(&output, signature, optimized);
        }

        for signature in [
            "checkFeeSplitOverBudget(uint128,uint16,uint16)",
            "checkFeeSplitOtherDivisor(uint128,uint16,uint16)",
            "checkFeeSplitWrappedBudget(uint128,uint256,uint256)",
            "checkMaxGuardOnOtherOperand(uint256,uint256,uint256)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// A quotient shrinks as its divisor grows, so a constant-product output stays below the spot
// quote: `x * y / (r + x) <= x * y / r`.
#[forgetest_init]
fn symbolic_orders_quotients_by_divisor(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicDivisorOrder.t.sol",
        r#"
contract SymbolicDivisorOrder {
    function checkOutBelowQuote(uint112 amountIn, uint112 rIn, uint112 rOut) public pure {
        require(amountIn != 0 && rIn != 0);
        uint256 out = uint256(amountIn) * rOut / (uint256(rIn) + amountIn);
        assert(out <= uint256(amountIn) * rOut / rIn);
    }

    function checkOrderedDivisors(uint128 n, uint128 d1, uint128 d2) public pure {
        require(d1 != 0 && d1 <= d2);
        assert(uint256(n) / d2 <= uint256(n) / d1);
    }

    function checkReversedDivisors(uint128 n, uint128 d1, uint128 d2) public pure {
        require(d1 != 0 && d2 <= d1);
        assert(uint256(n) / d2 <= uint256(n) / d1);
    }

    function checkZeroDivisor(uint128 n, uint128 d1, uint128 d2) public pure {
        require(d1 <= d2);
        uint256 small;
        uint256 large;
        assembly {
            small := div(n, d2)
            large := div(n, d1)
        }
        assert(small <= large);
    }

    function checkWrappingDivisor(uint256 n, uint256 d, uint256 e) public pure {
        require(d != 0);
        uint256 sum;
        unchecked {
            sum = d + e;
        }
        assert(n / sum <= n / d);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicDivisorOrder", optimized);

        for signature in [
            "checkOutBelowQuote(uint112,uint112,uint112)",
            "checkOrderedDivisors(uint128,uint128,uint128)",
        ] {
            assert_pass_without_smt(&output, signature, optimized);
        }

        for signature in [
            "checkReversedDivisors(uint128,uint128,uint128)",
            "checkZeroDivisor(uint128,uint128,uint128)",
            "checkWrappingDivisor(uint256,uint256,uint256)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// Rewards earned as `balance * (rewardPerToken - paid) / 1e18 + rewards` only grow with the index,
// which takes ordering differences with a common subtrahend and sums with a common addend. A
// checked sum does not wrap even for unbounded `rewards`, and an unchecked one does not when its
// operands' ranges fit. Voting power `slope * (end - t)` decays the same way with a common minuend,
// but not for swapped or unordered times, not strictly at equal times, and a difference past `end`
// wraps.
#[forgetest_init]
fn symbolic_orders_earned_rewards_by_index(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicEarnedOrder.t.sol",
        r#"
contract SymbolicEarnedOrder {
    function earned(uint128 balance, uint128 index, uint128 paid, uint256 rewards)
        internal
        pure
        returns (uint256)
    {
        return uint256(balance) * (uint256(index) - paid) / 1e18 + rewards;
    }

    function checkEarnedGrowsWithIndex(
        uint128 balance,
        uint128 index,
        uint128 later,
        uint128 paid,
        uint256 rewards
    ) public pure {
        require(paid <= index && index <= later);
        assert(earned(balance, index, paid, rewards) <= earned(balance, later, paid, rewards));
    }

    function checkBoundedSum(uint128 b, uint128 x, uint128 y, uint128 c) public pure {
        require(x <= y);
        unchecked {
            assert(c + uint256(b) * x / 1e18 <= c + uint256(b) * y / 1e18);
        }
    }

    function checkWrappedDifference(uint128 x, uint128 y, uint128 p) public pure {
        require(x <= y);
        unchecked {
            assert(uint256(x) - p <= uint256(y) - p);
        }
    }

    function checkUnorderedDifference(uint128 x, uint128 y, uint128 p) public pure {
        require(p <= x && p <= y);
        assert(uint256(x) - p <= uint256(y) - p);
    }

    function checkOtherSubtrahend(uint128 b, uint128 x, uint128 y, uint128 p, uint128 q)
        public
        pure
    {
        require(p <= x && q <= y && x <= y);
        assert(uint256(b) * (uint256(x) - p) <= uint256(b) * (uint256(y) - q));
    }

    function checkWrappedSum(uint128 b, uint128 x, uint128 y, uint256 c) public pure {
        require(x <= y);
        unchecked {
            assert(c + uint256(b) * x / 1e18 <= c + uint256(b) * y / 1e18);
        }
    }

    function checkGuardedSmallerSum(uint128 b, uint128 x, uint128 y, uint256 c) public pure {
        require(x <= y);
        uint256 s = c + uint256(b) * x / 1e18;
        unchecked {
            assert(s <= c + uint256(b) * y / 1e18);
        }
    }

    function checkOtherAddend(uint128 b, uint128 x, uint128 c, uint128 d) public pure {
        assert(uint256(c) + uint256(b) * x / 1e18 <= uint256(d) + uint256(b) * x / 1e18);
    }

    function checkVotingPowerDecays(uint128 slope, uint64 t1, uint64 t2, uint64 end) public pure {
        require(t1 <= t2 && t2 <= end);
        assert(uint256(slope) * (end - t2) <= uint256(slope) * (end - t1));
    }

    function checkVotingPowerSwappedTimes(uint128 slope, uint64 t1, uint64 t2, uint64 end)
        public
        pure
    {
        require(t1 <= t2 && t2 <= end);
        assert(uint256(slope) * (end - t1) <= uint256(slope) * (end - t2));
    }

    function checkVotingPowerUnorderedTimes(uint128 slope, uint64 t1, uint64 t2, uint64 end)
        public
        pure
    {
        require(t1 <= end && t2 <= end);
        assert(uint256(slope) * (end - t2) <= uint256(slope) * (end - t1));
    }

    function checkDifferencePastEnd(uint64 t1, uint64 t2, uint64 end) public pure {
        require(t1 <= t2);
        unchecked {
            assert(uint256(end) - t2 <= uint256(end) - t1);
        }
    }

    function checkVotingPowerStrictlyDecays(uint128 slope, uint64 t1, uint64 t2, uint64 end)
        public
        pure
    {
        require(t1 <= t2 && t2 <= end);
        assert(uint256(slope) * (end - t2) < uint256(slope) * (end - t1));
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicEarnedOrder", optimized);

        for signature in [
            "checkEarnedGrowsWithIndex(uint128,uint128,uint128,uint128,uint256)",
            "checkBoundedSum(uint128,uint128,uint128,uint128)",
            "checkVotingPowerDecays(uint128,uint64,uint64,uint64)",
        ] {
            assert_pass_without_smt(&output, signature, optimized);
        }

        for signature in [
            "checkWrappedDifference(uint128,uint128,uint128)",
            "checkUnorderedDifference(uint128,uint128,uint128)",
            "checkOtherSubtrahend(uint128,uint128,uint128,uint128,uint128)",
            "checkWrappedSum(uint128,uint128,uint128,uint256)",
            "checkGuardedSmallerSum(uint128,uint128,uint128,uint256)",
            "checkOtherAddend(uint128,uint128,uint128,uint128)",
            "checkVotingPowerSwappedTimes(uint128,uint64,uint64,uint64)",
            "checkVotingPowerUnorderedTimes(uint128,uint64,uint64,uint64)",
            "checkDifferencePastEnd(uint64,uint64,uint64)",
            "checkVotingPowerStrictlyDecays(uint128,uint64,uint64,uint64)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// A balance scaled by an index that only grows stays at least the balance:
// `principal * newIndex / oldIndex >= principal`. Aave rounds `rayMul` half up, and
// `scaled * index + HALF_RAY >= scaled * RAY` once `index >= RAY`, also with more addends that
// cannot wrap the sum.
#[forgetest_init]
fn symbolic_proves_indexed_balance_growth(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicIndexedBalance.t.sol",
        r#"
contract SymbolicIndexedBalance {
    uint256 internal constant RAY = 1e27;
    uint256 internal constant HALF_RAY = 0.5e27;

    uint128 internal scaledBalance;
    uint128 internal liquidityIndex;

    // Half-up `rayMul` as in Aave v3's `WadRayMath`.
    function rayMul(uint256 a, uint256 b) internal pure returns (uint256 c) {
        assembly {
            if iszero(or(iszero(b), iszero(gt(a, div(sub(not(0), HALF_RAY), b))))) { revert(0, 0) }
            c := div(add(mul(a, b), HALF_RAY), RAY)
        }
    }

    function checkRayBalanceGrows(uint128 scaled, uint128 index) public {
        require(index >= RAY);
        scaledBalance = scaled;
        liquidityIndex = index;
        assert(rayMul(scaledBalance, liquidityIndex) >= scaledBalance);
    }

    function checkRayIndexBelowOne(uint128 scaled, uint128 index) public {
        require(index >= RAY - 1);
        scaledBalance = scaled;
        liquidityIndex = index;
        assert(rayMul(scaledBalance, liquidityIndex) >= scaledBalance);
    }

    function checkRayBalanceWithFee(uint128 scaled, uint128 index, uint64 fee) public pure {
        require(index >= RAY);
        unchecked {
            assert(uint256(scaled) * index + fee + HALF_RAY >= uint256(scaled) * RAY);
        }
    }

    function checkWrappingAddend(uint128 scaled, uint128 index, uint256 addend) public pure {
        require(index >= RAY && addend != 0);
        unchecked {
            assert(uint256(scaled) * index + addend >= uint256(scaled) * RAY);
        }
    }

    // Each sum reuses the previous two, so walking the sums as trees takes exponential time.
    function checkSharedSums(uint8 a, uint8 b, uint256 low, uint256 high) public pure {
        unchecked {
            uint256 p = a;
            uint256 q = b;
            for (uint256 i = 0; i < 40; i++) {
                (p, q) = (q, p + q);
            }
            require(low <= q && q <= high);
            assert(low <= high);
        }
    }

    // Each side reuses the previous one twice, once through a sum.
    function checkSharedProducts(uint256 x, uint256 y, uint256 u, uint256 v, uint256 z)
        public
        pure
    {
        require(x <= 1 && y <= 1 && u <= 1 && v <= 1 && z <= 1 && u <= v);
        unchecked {
            uint256 l = x;
            uint256 r = y;
            for (uint256 i = 0; i < 40; i++) {
                l = l * u;
                r = (r + z) * v;
            }
            assert(l <= r);
        }
    }

    function checkBalanceGrows(uint128 principal, uint128 oldIndex, uint128 newIndex) public pure {
        require(oldIndex != 0 && oldIndex <= newIndex);
        assert(uint256(principal) * newIndex / oldIndex >= principal);
    }

    function checkIndexShrank(uint128 principal, uint128 oldIndex, uint128 newIndex) public pure {
        require(newIndex != 0 && newIndex < oldIndex);
        assert(uint256(principal) * newIndex / oldIndex >= principal);
    }

    function checkWrappingProduct(uint256 principal, uint256 oldIndex, uint256 newIndex)
        public
        pure
    {
        require(oldIndex != 0 && oldIndex <= newIndex);
        uint256 product;
        unchecked {
            product = principal * newIndex;
        }
        assert(product / oldIndex >= principal);
    }

    function checkOtherPrincipal(
        uint128 principal,
        uint128 other,
        uint128 oldIndex,
        uint128 newIndex
    ) public pure {
        require(oldIndex != 0 && oldIndex <= newIndex);
        assert(uint256(other) * newIndex / oldIndex >= principal);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicIndexedBalance", optimized);

        for signature in [
            "checkBalanceGrows(uint128,uint128,uint128)",
            "checkRayBalanceGrows(uint128,uint128)",
            "checkRayBalanceWithFee(uint128,uint128,uint64)",
            "checkSharedSums(uint8,uint8,uint256,uint256)",
        ] {
            assert_pass_without_smt(&output, signature, optimized);
        }

        for signature in [
            "checkRayIndexBelowOne(uint128,uint128)",
            "checkWrappingAddend(uint128,uint128,uint256)",
            "checkSharedProducts(uint256,uint256,uint256,uint256,uint256)",
            "checkIndexShrank(uint128,uint128,uint128)",
            "checkWrappingProduct(uint256,uint256,uint256)",
            "checkOtherPrincipal(uint128,uint128,uint128,uint128)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// Converting through a price and back never gains: `x * 1e18 / p * p / 1e18 <= x`. The rounded
// product keeps the EVM `DIV` zero-divisor guard until the path facts resolve it.
#[forgetest_init]
fn symbolic_proves_price_round_trip(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicPriceRoundTrip.t.sol",
        r#"
contract SymbolicPriceRoundTrip {
    function checkRoundTrip(uint128 x, uint128 price) public pure {
        require(price != 0);
        uint256 units = uint256(x) * 1e18 / price;
        assert(units * price / 1e18 <= x);
    }

    function checkOtherPrice(uint128 x, uint128 price, uint128 other) public pure {
        require(price != 0 && other != 0);
        uint256 units = uint256(x) * 1e18 / price;
        assert(units * other / 1e18 <= x);
    }

    function checkScaleMismatch(uint128 x, uint128 price) public pure {
        require(price != 0);
        uint256 units = uint256(x) * 1e18 / price;
        assert(units * price / 1e17 <= x);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicPriceRoundTrip", optimized);

        assert_pass(&output, "checkRoundTrip(uint128,uint128)", optimized);

        for signature in
            ["checkOtherPrice(uint128,uint128,uint128)", "checkScaleMismatch(uint128,uint128)"]
        {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// Solidity guards a checked `(a - b) * c` with the zero check `a - b == 0`, which normalizes to
// `a == b`, with a constant operand on the right. Recognizing that form in either order keeps a fee
// on a difference bounded, such as a fee on the amount left after an earlier fee, on a profit, or
// on the complement of a rate.
#[forgetest_init]
fn symbolic_bounds_fee_on_remainder(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicFeeOnRemainder.t.sol",
        r#"
contract SymbolicFeeOnRemainder {
    function feeOnRemainder(uint256 amount, uint256 f1, uint256 f2)
        external
        pure
        returns (uint256)
    {
        uint256 remainder = amount - amount * f1 / 10_000;
        return remainder * f2 / 10_000;
    }

    function checkSecondFee(uint128 amount, uint16 f1, uint16 f2) public pure {
        require(f1 <= 10_000 && f2 <= 10_000);
        uint256 remainder = uint256(amount) - uint256(amount) * f1 / 10_000;
        assert(remainder * f2 / 10_000 <= remainder);
    }

    function checkProfitFee(uint128 price, uint128 cost, uint16 bps) public pure {
        require(cost <= price && bps <= 10_000);
        uint256 profit = uint256(price) - cost;
        assert(profit * bps / 10_000 <= profit);
    }

    function checkFeeOnComplement(uint16 bps, uint16 f) public pure {
        require(bps <= 10_000 && f <= 10_000);
        uint256 keep = 10_000 - uint256(bps);
        assert(keep * f / 10_000 <= keep);
    }

    function checkFeeOnChangedBits(uint128 left, uint128 right, uint16 bps) public pure {
        require(bps <= 10_000);
        uint256 changed = left ^ right;
        assert(changed * bps / 10_000 <= changed);
    }

    function checkMultipleOfChangedBits(uint256 amount, uint256 left, uint256 right) public pure {
        uint256 changed = left ^ right;
        assert(amount / changed * changed <= amount);
    }

    function checkRateTooLarge(uint128 amount, uint16 f1, uint16 f2) public pure {
        require(f1 <= 10_000 && f2 <= 10_001);
        uint256 remainder = uint256(amount) - uint256(amount) * f1 / 10_000;
        assert(remainder * f2 / 10_000 <= remainder);
    }

    function checkOverflowStillReverts(uint128 amount, uint16 f1, uint256 f2) public view {
        require(f1 <= 10_000);
        try this.feeOnRemainder(amount, f1, f2) returns (uint256) {}
        catch {
            assert(false);
        }
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicFeeOnRemainder", optimized);

        for signature in [
            "checkSecondFee(uint128,uint16,uint16)",
            "checkProfitFee(uint128,uint128,uint16)",
            "checkFeeOnComplement(uint16,uint16)",
            "checkFeeOnChangedBits(uint128,uint128,uint16)",
            "checkMultipleOfChangedBits(uint256,uint256,uint256)",
        ] {
            assert_pass_without_smt(&output, signature, optimized);
        }

        for signature in [
            "checkRateTooLarge(uint128,uint16,uint16)",
            "checkOverflowStillReverts(uint128,uint16,uint256)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

/// Adds Uniswap v4 `FullMath` with its five-step and unguarded variants, OpenZeppelin `Math` and
/// solady `FixedPointMathLib` (MIT), which compute the 512-bit `mulDiv` with a Newton inverse.
fn add_full_precision_mul_div_sources(prj: &TestProject) {
    let full_math = r#"
library FullMath {
    function mulDiv(uint256 a, uint256 b, uint256 denominator) internal pure returns (uint256 result) {
        unchecked {
            uint256 prod0 = a * b;
            uint256 prod1;
            assembly ("memory-safe") {
                let mm := mulmod(a, b, not(0))
                prod1 := sub(sub(mm, prod0), lt(mm, prod0))
            }
            require(denominator > prod1);
            if (prod1 == 0) {
                assembly ("memory-safe") {
                    result := div(prod0, denominator)
                }
                return result;
            }
            uint256 remainder;
            assembly ("memory-safe") {
                remainder := mulmod(a, b, denominator)
            }
            assembly ("memory-safe") {
                prod1 := sub(prod1, gt(remainder, prod0))
                prod0 := sub(prod0, remainder)
            }
            uint256 twos = (0 - denominator) & denominator;
            assembly ("memory-safe") {
                denominator := div(denominator, twos)
            }
            assembly ("memory-safe") {
                prod0 := div(prod0, twos)
            }
            assembly ("memory-safe") {
                twos := add(div(sub(0, twos), twos), 1)
            }
            prod0 |= prod1 * twos;
            uint256 inv = (3 * denominator) ^ 2;
            inv *= 2 - denominator * inv;
            inv *= 2 - denominator * inv;
            inv *= 2 - denominator * inv;
            inv *= 2 - denominator * inv;
            inv *= 2 - denominator * inv;
            inv *= 2 - denominator * inv;
            result = prod0 * inv;
            return result;
        }
    }

    function mulDivRoundingUp(uint256 a, uint256 b, uint256 denominator) internal pure returns (uint256 result) {
        unchecked {
            result = mulDiv(a, b, denominator);
            if (mulmod(a, b, denominator) != 0) {
                require(++result > 0);
            }
        }
    }
}
"#;
    let five_step = full_math.replacen("library FullMath", "library FiveStepMath", 1).replacen(
        "            inv *= 2 - denominator * inv;\n",
        "",
        1,
    );
    let unguarded = full_math.replacen("library FullMath", "library UnguardedMath", 1).replacen(
        "require(denominator > prod1);",
        "require(denominator > 0);",
        1,
    );
    prj.add_source("FullMath.sol", &format!("{full_math}{five_step}{unguarded}"));
    prj.add_source(
        "Math.sol",
        r#"
library Math {
    function mul512(uint256 a, uint256 b) internal pure returns (uint256 high, uint256 low) {
        assembly ("memory-safe") {
            let mm := mulmod(a, b, not(0))
            low := mul(a, b)
            high := sub(sub(mm, low), lt(mm, low))
        }
    }

    function ternary(bool condition, uint256 a, uint256 b) internal pure returns (uint256) {
        unchecked {
            return b ^ ((a ^ b) * toUint(condition));
        }
    }

    function toUint(bool b) internal pure returns (uint256 u) {
        assembly ("memory-safe") {
            u := iszero(iszero(b))
        }
    }

    function panic(uint256 code) internal pure {
        assembly ("memory-safe") {
            mstore(0x00, 0x4e487b71)
            mstore(0x20, code)
            revert(0x1c, 0x24)
        }
    }

    function mulDiv(uint256 x, uint256 y, uint256 denominator) internal pure returns (uint256 result) {
        unchecked {
            (uint256 high, uint256 low) = mul512(x, y);
            if (high == 0) {
                return low / denominator;
            }
            if (denominator <= high) {
                panic(ternary(denominator == 0, 0x12, 0x11));
            }
            uint256 remainder;
            assembly ("memory-safe") {
                remainder := mulmod(x, y, denominator)
                high := sub(high, gt(remainder, low))
                low := sub(low, remainder)
            }
            uint256 twos = denominator & (0 - denominator);
            assembly ("memory-safe") {
                denominator := div(denominator, twos)
                low := div(low, twos)
                twos := add(div(sub(0, twos), twos), 1)
            }
            low |= high * twos;
            uint256 inverse = (3 * denominator) ^ 2;
            inverse *= 2 - denominator * inverse;
            inverse *= 2 - denominator * inverse;
            inverse *= 2 - denominator * inverse;
            inverse *= 2 - denominator * inverse;
            inverse *= 2 - denominator * inverse;
            inverse *= 2 - denominator * inverse;
            result = low * inverse;
            return result;
        }
    }
}
"#,
    );
    prj.add_source(
        "FixedPointMathLib.sol",
        r#"
library FixedPointMathLib {
    function fullMulDiv(uint256 x, uint256 y, uint256 d) internal pure returns (uint256 z) {
        assembly {
            z := mul(x, y)
            for {} 1 {} {
                if iszero(mul(or(iszero(x), eq(div(z, x), y)), d)) {
                    let mm := mulmod(x, y, not(0))
                    let p1 := sub(mm, add(z, lt(mm, z)))
                    let r := mulmod(x, y, d)
                    let t := and(d, sub(0, d))
                    if iszero(gt(d, p1)) {
                        mstore(0x00, 0xae47f702)
                        revert(0x1c, 0x04)
                    }
                    d := div(d, t)
                    let inv := xor(2, mul(3, d))
                    inv := mul(inv, sub(2, mul(d, inv)))
                    inv := mul(inv, sub(2, mul(d, inv)))
                    inv := mul(inv, sub(2, mul(d, inv)))
                    inv := mul(inv, sub(2, mul(d, inv)))
                    inv := mul(inv, sub(2, mul(d, inv)))
                    z := mul(
                        or(mul(sub(p1, gt(r, z)), add(div(sub(0, t), t), 1)), div(sub(z, r), t)),
                        mul(sub(2, mul(d, inv)), inv)
                    )
                    break
                }
                z := div(z, d)
                break
            }
        }
    }

    function fullMulDivUp(uint256 x, uint256 y, uint256 d) internal pure returns (uint256 z) {
        z = fullMulDiv(x, y, d);
        assembly {
            if mulmod(x, y, d) {
                z := add(z, 1)
                if iszero(z) {
                    mstore(0x00, 0xae47f702)
                    revert(0x1c, 0x04)
                }
            }
        }
    }

    function mulDiv(uint256 x, uint256 y, uint256 d) internal pure returns (uint256 z) {
        assembly {
            z := mul(x, y)
            if iszero(mul(or(iszero(x), eq(div(z, x), y)), d)) {
                mstore(0x00, 0xad251c27)
                revert(0x1c, 0x04)
            }
            z := div(z, d)
        }
    }

    function fullMulDivUnchecked(uint256 x, uint256 y, uint256 d) internal pure returns (uint256 z) {
        assembly {
            z := mul(x, y)
            let mm := mulmod(x, y, not(0))
            let p1 := sub(mm, add(z, lt(mm, z)))
            let t := and(d, sub(0, d))
            let r := mulmod(x, y, d)
            d := div(d, t)
            let inv := xor(2, mul(3, d))
            inv := mul(inv, sub(2, mul(d, inv)))
            inv := mul(inv, sub(2, mul(d, inv)))
            inv := mul(inv, sub(2, mul(d, inv)))
            inv := mul(inv, sub(2, mul(d, inv)))
            inv := mul(inv, sub(2, mul(d, inv)))
            z := mul(
                or(mul(sub(p1, gt(r, z)), add(div(sub(0, t), t), 1)), div(sub(z, r), t)),
                mul(sub(2, mul(d, inv)), inv)
            )
        }
    }
}
"#,
    );
}

// Uniswap v4 `FullMath`, OpenZeppelin `Math` and solady `FixedPointMathLib` (MIT) compute the
// 512-bit `mulDiv` with a Newton inverse that SMT cannot decide. The normalizer replaces it with
// its exact quotient, and a false rounding claim must still reach a replayed counterexample. A
// five-step inverse is wrong for large odd denominators, and without the high-word guard the
// quotient wraps; neither may be rewritten into a false proof. Rounding up is monotone, bounds the
// product from above, and exceeds the floor by at most one. Claims that it is at most the floor
// of a larger product, at least the floor plus one, strictly above the product, or above it in
// low words alone must still reach counterexamples. An optimizer may lower `iszero(sub(x, y))` to
// `eq(x, y)`, so the high word's zero check can reach the solver as `mm - lo == lt(mm, lo)` or
// `mm == lo + lt(mm, lo)`; both must prove like the high word compared with zero. An operand
// written `(x << 128) >> 128`, `x & (2**128 - 1)` or, below `2**128`, `x` names one value, the
// reversed pair `(x >> 128) << 128` does not, and `x << 8` still rebuilds from its bytes.
// The guard of solady's `mulDiv` on a power-of-two denominator, and Solmate's, state that the
// product fits; Solmate's says nothing of another product sharing one factor.
// Products by a power of two, built as shifts, order as products, and so do guarded quotients by a
// power of two, built as right shifts, but not right shifts of a product that wraps or by
// different amounts.
// Constant denominators, odd, even, a power of two or a factor, prove too, and without the guard
// their quotient still wraps.
// A quotient of a product that does not wrap, by its factors' ranges, solc's checked
// multiplication or `x <= MAX / y`, is its floor and orders as a quotient; a guard on another
// product sharing one factor says nothing.
#[forgetest_init]
fn symbolic_proves_full_precision_mul_div(prj: _, cmd: _) {
    add_full_precision_mul_div_sources(&prj);
    prj.add_test(
        "FullPrecisionMulDiv.t.sol",
        r#"
import {FiveStepMath, FullMath, UnguardedMath} from "../src/FullMath.sol";
import {Math} from "../src/Math.sol";
import {FixedPointMathLib} from "../src/FixedPointMathLib.sol";

contract FullPrecisionMulDivTest {
    function proveV4Identity(uint256 x, uint256 d) external pure {
        if (d == 0) return;
        assert(FullMath.mulDiv(x, d, d) == x);
    }

    function proveV4Monotone(uint256 x1, uint256 x2, uint256 y, uint256 d) external pure {
        if (x1 > x2 || d == 0 || high(x2, y) >= d) return;
        assert(FullMath.mulDiv(x1, y, d) <= FullMath.mulDiv(x2, y, d));
    }

    function proveV4Floor(uint256 x, uint256 y, uint256 d) external pure {
        if (d == 0 || high(x, y) >= d) return;
        assertFloor(FullMath.mulDiv(x, y, d), x, y, d);
    }

    function proveV4RoundsUpRemainder(uint256 x, uint256 y, uint256 d) external pure {
        uint256 up = FullMath.mulDivRoundingUp(x, y, d);
        assert(up == FullMath.mulDiv(x, y, d) + (mulmod(x, y, d) == 0 ? 0 : 1));
    }

    function proveV4RoundingUpIdentity(uint256 x, uint256 d) external pure {
        if (d == 0) return;
        assert(FullMath.mulDivRoundingUp(x, d, d) == x);
    }

    function proveFiveStepIdentity(uint256 x, uint256 d) external pure {
        if (d == 0) return;
        assert(FiveStepMath.mulDiv(x, d, d) == x);
    }

    function proveUnguardedMonotone(uint256 x1, uint256 x2, uint256 y, uint256 d) external pure {
        if (x1 > x2 || d == 0) return;
        assert(UnguardedMath.mulDiv(x1, y, d) <= UnguardedMath.mulDiv(x2, y, d));
    }

    function proveV4RoundingUpIsFloor(uint256 x, uint256 y, uint256 d) external pure {
        assert(FullMath.mulDivRoundingUp(x, y, d) == FullMath.mulDiv(x, y, d));
    }

    function proveOzIdentity(uint256 x, uint256 d) external pure {
        if (d == 0) return;
        assert(Math.mulDiv(x, d, d) == x);
    }

    function proveOzMonotone(uint256 x1, uint256 x2, uint256 y, uint256 d) external pure {
        if (x1 > x2 || d == 0 || high(x2, y) >= d) return;
        assert(Math.mulDiv(x1, y, d) <= Math.mulDiv(x2, y, d));
    }

    function proveOzFloor(uint256 x, uint256 y, uint256 d) external pure {
        if (d == 0 || high(x, y) >= d) return;
        assertFloor(Math.mulDiv(x, y, d), x, y, d);
    }

    function proveSoladyIdentity(uint256 x, uint256 d) external pure {
        if (d == 0) return;
        assert(FixedPointMathLib.fullMulDiv(x, d, d) == x);
    }

    function proveSoladyMonotone(uint256 x1, uint256 x2, uint256 y, uint256 d) external pure {
        if (x1 > x2 || d == 0 || high(x2, y) >= d) return;
        assert(FixedPointMathLib.fullMulDiv(x1, y, d) <= FixedPointMathLib.fullMulDiv(x2, y, d));
    }

    function proveSoladyFloor(uint256 x, uint256 y, uint256 d) external pure {
        if (d == 0 || high(x, y) >= d) return;
        assertFloor(FixedPointMathLib.fullMulDiv(x, y, d), x, y, d);
    }

    function proveSoladyRoundsUpRemainder(uint256 x, uint256 y, uint256 d) external pure {
        uint256 up = FixedPointMathLib.fullMulDivUp(x, y, d);
        assert(up == FixedPointMathLib.fullMulDiv(x, y, d) + (mulmod(x, y, d) == 0 ? 0 : 1));
    }

    function proveSoladyRoundingUpIdentity(uint256 x, uint256 d) external pure {
        if (d == 0) return;
        assert(FixedPointMathLib.fullMulDivUp(x, d, d) == x);
    }

    function proveSoladyRoundingUpIsFloor(uint256 x, uint256 y, uint256 d) external pure {
        assert(FixedPointMathLib.fullMulDivUp(x, y, d) == FixedPointMathLib.fullMulDiv(x, y, d));
    }

    function proveV4RoundingUpMonotone(uint256 x1, uint256 x2, uint256 y, uint256 d) external pure {
        if (x1 > x2 || d == 0 || high(x2, y) >= d) return;
        assert(FullMath.mulDivRoundingUp(x1, y, d) <= FullMath.mulDivRoundingUp(x2, y, d));
    }

    function proveV4RoundingUpCeiling(uint256 x, uint256 y, uint256 d) external pure {
        if (d == 0 || high(x, y) >= d) return;
        assertCeiling(FullMath.mulDivRoundingUp(x, y, d), x, y, d);
    }

    function proveV4RoundingUpWithinOne(uint256 x, uint256 y, uint256 d) external pure {
        uint256 up = FullMath.mulDivRoundingUp(x, y, d);
        uint256 down = FullMath.mulDiv(x, y, d);
        unchecked {
            assert(up - down <= 1);
        }
    }

    function proveV4RoundingUpBelowFloor(uint256 x1, uint256 x2, uint256 y, uint256 d) external pure {
        if (x1 > x2 || d == 0 || high(x2, y) >= d) return;
        assert(FullMath.mulDivRoundingUp(x1, y, d) <= FullMath.mulDiv(x2, y, d));
    }

    function proveSoladyRoundingUpMonotone(uint256 x1, uint256 x2, uint256 y, uint256 d) external pure {
        if (x1 > x2 || d == 0 || high(x2, y) >= d) return;
        assert(FixedPointMathLib.fullMulDivUp(x1, y, d) <= FixedPointMathLib.fullMulDivUp(x2, y, d));
    }

    function proveSoladyRoundingUpCeiling(uint256 x, uint256 y, uint256 d) external pure {
        if (d == 0 || high(x, y) >= d) return;
        assertCeiling(FixedPointMathLib.fullMulDivUp(x, y, d), x, y, d);
    }

    function proveSoladyRoundingUpWithinOne(uint256 x, uint256 y, uint256 d) external pure {
        uint256 up = FixedPointMathLib.fullMulDivUp(x, y, d);
        uint256 down = FixedPointMathLib.fullMulDiv(x, y, d);
        unchecked {
            assert(up - down <= 1);
        }
    }

    function proveV4FloorSuccessorBelowRoundingUp(uint256 x1, uint256 x2, uint256 y, uint256 d)
        external
        pure
    {
        if (x1 > x2 || d == 0 || high(x2, y) >= d) return;
        assert(FullMath.mulDiv(x1, y, d) + 1 <= FullMath.mulDivRoundingUp(x2, y, d));
    }

    function proveV4RoundingUpLowWordCeiling(uint256 x, uint256 y, uint256 d) external pure {
        if (d == 0 || high(x, y) >= d) return;
        uint256 up = FullMath.mulDivRoundingUp(x, y, d);
        unchecked {
            assert(up * d >= x * y);
        }
    }

    function proveSoladyRoundingUpStrictCeiling(uint256 x, uint256 y, uint256 d) external pure {
        if (d == 0 || high(x, y) >= d) return;
        (uint256 zdHi, uint256 zdLo) = mul512(FixedPointMathLib.fullMulDivUp(x, y, d), d);
        (uint256 xyHi, uint256 xyLo) = mul512(x, y);
        assert(zdHi > xyHi || (zdHi == xyHi && zdLo > xyLo));
    }

    function proveLoweredSubZeroCheck(uint256 a, uint256 b) external pure {
        assert(zeroSub(a, b) == (high(a, b) == 0));
    }

    function proveLoweredAddZeroCheck(uint256 a, uint256 b) external pure {
        assert(zeroAdd(a, b) == (high(a, b) == 0));
    }

    function proveV4FloorUnderLoweredZeroCheck(uint256 x, uint256 y, uint256 d) external pure {
        if (d == 0 || !zeroSub(x, y)) return;
        assertFloor(FullMath.mulDiv(x, y, d), x, y, d);
    }

    function proveLoweredZeroCheckAlwaysHolds(uint256 a, uint256 b) external pure {
        assert(zeroSub(a, b));
    }

    function proveLoweredZeroCheckWithWrongOperand(uint256 a, uint256 b) external pure {
        bool zero;
        assembly ("memory-safe") {
            let mm := mulmod(a, b, not(0))
            let lo := mul(a, a)
            zero := eq(sub(mm, lo), lt(mm, lo))
        }
        assert(zero == (high(a, b) == 0));
    }

    function proveLoweredZeroCheckWithWrongModulus(uint256 a, uint256 b) external pure {
        bool zero;
        assembly ("memory-safe") {
            let mm := mulmod(a, b, sub(not(0), 1))
            let lo := mul(a, b)
            zero := eq(sub(mm, lo), lt(mm, lo))
        }
        assert(zero == (high(a, b) == 0));
    }

    function proveLoweredZeroCheckWithSwappedBorrow(uint256 a, uint256 b) external pure {
        bool zero;
        assembly ("memory-safe") {
            let mm := mulmod(a, b, not(0))
            let lo := mul(a, b)
            zero := eq(sub(mm, lo), lt(lo, mm))
        }
        assert(zero == (high(a, b) == 0));
    }

    function proveNarrowedOperandSpellings(uint256 g, uint256 x, uint256 d) external pure {
        unchecked {
            assert(low128(x) * g / d == (x & type(uint128).max) * g / d);
        }
    }

    function proveBoundedNarrowedOperand(uint256 g, uint256 x, uint256 d) external pure {
        if (x > type(uint128).max) return;
        unchecked {
            assert(low128(x) * g / d == x * g / d);
        }
    }

    function proveNarrowedOperandIsTheOperand(uint256 x) external pure {
        assert(low128(x) == x);
    }

    function proveReversedShiftPairIsTheLowMask(uint256 x) external pure {
        uint256 cleared;
        assembly ("memory-safe") {
            cleared := shl(128, shr(128, x))
        }
        assert(cleared == x & type(uint128).max);
    }

    function proveShiftedWordRebuildsFromItsBytes(uint256 x) external pure {
        uint256 w;
        uint256 y;
        assembly ("memory-safe") {
            w := shl(8, x)
            for { let i := 0 } lt(i, 32) { i := add(i, 1) } { y := or(y, shl(mul(8, sub(31, i)), byte(i, w))) }
        }
        assert(y == w);

        uint256 r;
        uint256 ry;
        assembly ("memory-safe") {
            r := shr(3, x)
            for { let i := 0 } lt(i, 32) { i := add(i, 1) } { ry := or(ry, shl(mul(8, sub(31, i)), byte(i, r))) }
        }
        assert(ry == r);

        uint256 m;
        uint256 my;
        assembly ("memory-safe") {
            m := and(shr(64, x), 0xffffffff)
            for { let i := 0 } lt(i, 32) { i := add(i, 1) } { my := or(my, shl(mul(8, sub(31, i)), byte(i, m))) }
        }
        assert(my == m);

        uint256 sw = uint160(x >> 64);
        uint256 sr;
        for (uint256 k; k < 256; k += 8) {
            sr |= uint256(uint8(sw >> k)) << k;
        }
        assert(sr == sw);
    }

    function proveLeftShiftedWordRebuildsFromBytes(uint256 x) external pure {
        uint256 ls = x << 4;
        uint256 lr;
        for (uint256 k; k < 256; k += 8) {
            lr |= uint256(uint8(ls >> k)) << k;
        }
        assert(lr == ls);

        uint256 ls8 = x << 8;
        uint256 lr8;
        for (uint256 k; k < 256; k += 8) {
            lr8 |= uint256(uint8(ls8 >> k)) << k;
        }
        assert(lr8 == ls8);

        uint256 memRebuilt;
        assembly ("memory-safe") {
            for { let i := 0 } lt(i, 32) { i := add(i, 1) } {
                mstore8(i, and(shr(mul(8, sub(31, i)), ls), 0xff))
            }
            memRebuilt := mload(0)
        }
        assert(memRebuilt == ls);

        uint256 splitWord = x << 32;
        uint256 splitRebuilt;
        assembly ("memory-safe") {
            mstore(0x80, splitWord)
            mcopy(0xa0, 0x80, 12)
            mcopy(0xac, 0x8c, 20)
            splitRebuilt := mload(0xa0)
        }
        assert(splitRebuilt == splitWord);
    }

    function proveShiftedWordRebuildMulMod(uint256 x, uint256 z, uint256 d) external pure {
        uint256 w = x << 4;
        uint256 y;
        for (uint256 k; k < 256; k += 8) {
            y |= uint256(uint8(w >> k)) << k;
        }
        assert(y == w);
        assert(mulmod(y, z, d) == mulmod(w, z, d));
    }

    function proveNestedShiftRebuildMulMod(uint256 x, uint256 z, uint256 d) external pure {
        uint256 w;
        uint256 y;
        assembly ("memory-safe") {
            w := shl(8, shl(4, x))
            for { let k := 0 } lt(k, 256) { k := add(k, 8) } { y := or(y, shl(k, and(shr(k, w), 0xff))) }
        }
        assert(mulmod(y, z, d) == mulmod(w, z, d));
    }

    function proveThreePieceCopyMulMod(uint256 x, uint256 z, uint256 d) external pure {
        uint256 w = x << 4;
        uint256 y;
        assembly ("memory-safe") {
            mstore(0x80, w)
            mcopy(0xa0, 0x80, 3)
            mcopy(0xa3, 0x83, 10)
            mcopy(0xad, 0x8d, 19)
            y := mload(0xa0)
        }
        assert(mulmod(y, z, d) == mulmod(w, z, d));
    }

    function proveRebuildWithByteOfOtherShift(uint256 x) external pure {
        uint256 w = x << 4;
        uint256 y;
        for (uint256 k; k < 256; k += 8) {
            y |= uint256(uint8((k == 64 ? x << 5 : w) >> k)) << k;
        }
        assert(y == w);
    }

    function proveRebuildWithoutOneByte(uint256 x) external pure {
        uint256 w = x << 4;
        uint256 y;
        for (uint256 k; k < 256; k += 8) {
            if (k != 64) y |= uint256(uint8(w >> k)) << k;
        }
        assert(y == w);
    }

    function low128(uint256 x) internal pure returns (uint256 y) {
        assembly ("memory-safe") {
            y := shr(128, shl(128, x))
        }
    }

    function proveSoladyMulDivPow2DenominatorFits(uint256 x, uint256 y) external pure {
        FixedPointMathLib.mulDiv(x, y, 2 ** 96);
        assert(high(x, y) < 2 ** 96);
    }

    function proveSoladyMulDivPow2DenominatorFitsAsZero(uint256 x, uint256 y) external pure {
        uint256 q = FixedPointMathLib.mulDiv(x, y, 2 ** 96);
        assert(high(x, y) < 2 ** 96 && q == 0);
    }

    function proveSolmateGuardedHighWordIsZero(uint256 x, uint256 y) external pure {
        if (y != 0 && x > type(uint256).max / y) return;
        assert(high(x, y) == 0);
    }

    function proveSolmateGuardedHighWordIsZeroOnlyAtZero(uint256 x, uint256 y) external pure {
        if (y != 0 && x > type(uint256).max / y) return;
        assert(high(x, y) == 0 && x == 0);
    }

    function proveSolmateGuardKeepsOtherHighWord(uint256 x, uint256 y, uint256 z) external pure {
        if (y == 0 || x > type(uint256).max / y) return;
        assert(high(x, z) == 0);
    }

    function proveShiftedFactorQuotientMonotone(uint256 x1, uint256 x2, uint256 d) external pure {
        if (x1 > x2 || x2 > type(uint160).max || d == 0) return;
        assert((x1 << 96) / d <= (x2 << 96) / d);
    }

    function proveShiftedFactorQuotientAntitone(uint256 x1, uint256 x2, uint256 d) external pure {
        if (x1 > x2 || x2 > type(uint160).max || d == 0) return;
        assert((x1 << 96) / d >= (x2 << 96) / d);
    }

    function proveOzConstantIdentityFloor(uint256 x) external pure {
        assertFloor(Math.mulDiv(x, 1e18, 1e18), x, 1e18, 1e18);
    }

    function proveSoladyUncheckedBpsFloor(uint256 x, uint256 y) external pure {
        assertFloor(FixedPointMathLib.fullMulDivUnchecked(x, y, 10_000), x, y, 10_000);
    }

    function proveSoladyUncheckedOddFloor(uint256 x, uint256 y) external pure {
        assertFloor(FixedPointMathLib.fullMulDivUnchecked(x, y, 3), x, y, 3);
    }

    function proveSoladyUncheckedOddMonotone(uint256 x1, uint256 x2, uint256 y) external pure {
        if (x1 > x2) return;
        assert(
            FixedPointMathLib.fullMulDivUnchecked(x1, y, 3) <= FixedPointMathLib.fullMulDivUnchecked(x2, y, 3)
        );
    }

    function proveSoladyUncheckedNarrowProductQuotient(uint128 x, uint128 y, uint256 d) external pure {
        if (d == 0) return;
        assert(FixedPointMathLib.fullMulDivUnchecked(x, y, d) == uint256(x) * y / d);
    }

    function proveSoladyUncheckedNarrowProductAntitone(uint128 x1, uint128 x2, uint128 y, uint256 d)
        external
        pure
    {
        if (x1 > x2 || d == 0) return;
        assert(FixedPointMathLib.fullMulDivUnchecked(x1, y, d) >= FixedPointMathLib.fullMulDivUnchecked(x2, y, d));
    }

    function proveSoladyUncheckedCheckedProductQuotient(uint256 x, uint256 y, uint256 d) external pure {
        if (d == 0) return;
        uint256 p = x * y;
        assert(FixedPointMathLib.fullMulDivUnchecked(x, y, d) == p / d);
    }

    function proveSoladyUncheckedDivisionGuardedProductQuotient(uint256 x, uint256 y, uint256 d) external pure {
        if (d == 0 || y == 0) return;
        if (x > type(uint256).max / y) return;
        uint256 p;
        unchecked {
            p = x * y;
        }
        assert(FixedPointMathLib.fullMulDivUnchecked(x, y, d) == p / d);
    }

    function proveOtherGuardedProductMonotone(
        uint256 x1,
        uint256 x2,
        uint256 y,
        uint256 z,
        uint256 d
    ) external pure {
        if (x1 > x2 || d == 0) return;
        if (y != 0 && x2 > type(uint256).max / y) return;
        assert(FixedPointMathLib.fullMulDivUnchecked(x1, z, d) <= FixedPointMathLib.fullMulDivUnchecked(x2, z, d));
    }

    function proveSoladyUncheckedPow2Floor(uint256 x, uint256 y) external pure {
        if (high(x, y) >= 2 ** 96) return;
        assertFloor(FixedPointMathLib.fullMulDivUnchecked(x, y, 2 ** 96), x, y, 2 ** 96);
    }

    function proveSoladyUncheckedPow2Monotone(uint256 x1, uint256 x2, uint256 y) external pure {
        if (x1 > x2 || high(x2, y) >= 2 ** 96) return;
        assert(
            FixedPointMathLib.fullMulDivUnchecked(x1, y, 2 ** 96)
                <= FixedPointMathLib.fullMulDivUnchecked(x2, y, 2 ** 96)
        );
    }

    function proveSoladyUncheckedPow2UnguardedMonotone(uint256 x1, uint256 x2, uint256 y) external pure {
        if (x1 > x2) return;
        assert(
            FixedPointMathLib.fullMulDivUnchecked(x1, y, 2 ** 96)
                <= FixedPointMathLib.fullMulDivUnchecked(x2, y, 2 ** 96)
        );
    }

    function proveOtherShiftedFactorHighWord(uint256 x, uint256 y) external pure {
        uint256 hi;
        assembly ("memory-safe") {
            let mm := mulmod(x, shl(96, 1), not(0))
            let lo := shl(96, y)
            hi := sub(sub(mm, lo), lt(mm, lo))
        }
        assert(hi == high(x, 2 ** 96));
    }

    function proveOtherShiftedPowerHighWord(uint256 x) external pure {
        uint256 hi;
        assembly ("memory-safe") {
            let mm := mulmod(x, shl(96, 1), not(0))
            let lo := shl(95, x)
            hi := sub(sub(mm, lo), lt(mm, lo))
        }
        assert(hi == high(x, 2 ** 96));
    }

    function proveUnevenWideShiftIsTheQuotient(uint256 x, uint256 y) external pure {
        (uint256 hi, uint256 lo) = mul512(x, y);
        uint256 uneven;
        uint256 quotient;
        assembly ("memory-safe") {
            uneven := or(shl(161, hi), shr(96, lo))
            quotient := or(shl(160, hi), shr(96, lo))
        }
        assert(uneven == quotient);
    }

    function proveOtherProductWideShiftIsTheQuotient(uint256 x, uint256 y, uint256 z) external pure {
        (uint256 hi, uint256 lo) = mul512(x, y);
        uint256 other;
        uint256 quotient;
        assembly ("memory-safe") {
            other := or(shl(160, hi), shr(96, mul(x, z)))
            quotient := or(shl(160, hi), shr(96, lo))
        }
        assert(other == quotient);
    }

    function proveFactorWideShiftByOtherInverseIsTheFactor(uint256 x) external pure {
        (uint256 hi, uint256 lo) = mul512(x, 1e18);
        uint256 z;
        assembly ("memory-safe") {
            z := mul(or(shr(18, lo), shl(238, hi)), 3)
        }
        assert(z == x);
    }

    function proveFactorWideShiftByOtherTrailingZerosIsTheFactor(uint256 x) external pure {
        (uint256 hi, uint256 lo) = mul512(x, 28);
        uint256 z;
        assembly ("memory-safe") {
            z := mul(
                or(shr(3, lo), shl(253, hi)),
                0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaab
            )
        }
        assert(z == x);
    }

    function proveSoladyUncheckedPow2Ceiling(uint256 x, uint256 y) external pure {
        if (high(x, y) >= 2 ** 96) return;
        assertCeiling(FixedPointMathLib.fullMulDivUnchecked(x, y, 2 ** 96), x, y, 2 ** 96);
    }

    function proveOzConstantIdentityAntitone(uint256 x1, uint256 x2) external pure {
        if (x1 > x2) return;
        assert(Math.mulDiv(x1, 1e18, 1e18) >= Math.mulDiv(x2, 1e18, 1e18));
    }

    function proveSoladyMulDivPow2DenominatorMonotone(uint256 x1, uint256 x2, uint256 y) external pure {
        if (x1 > x2) return;
        assert(FixedPointMathLib.mulDiv(x1, y, 2 ** 96) <= FixedPointMathLib.mulDiv(x2, y, 2 ** 96));
    }

    function proveSoladyMulDivPow2DenominatorAntitone(uint256 x1, uint256 x2, uint256 y) external pure {
        if (x1 > x2) return;
        assert(FixedPointMathLib.mulDiv(x1, y, 2 ** 96) >= FixedPointMathLib.mulDiv(x2, y, 2 ** 96));
    }

    function proveWrappingProductShiftMonotone(uint256 x1, uint256 x2, uint256 y) external pure {
        if (x1 > x2) return;
        unchecked {
            assert((x1 * y) >> 96 <= (x2 * y) >> 96);
        }
    }

    function proveSoladyMulDivUnevenPow2DenominatorMonotone(uint256 x1, uint256 x2, uint256 y) external pure {
        if (x1 > x2) return;
        assert(FixedPointMathLib.mulDiv(x1, y, 2 ** 95) <= FixedPointMathLib.mulDiv(x2, y, 2 ** 96));
    }

    function assertFloor(uint256 z, uint256 x, uint256 y, uint256 d) internal pure {
        (uint256 zdHi, uint256 zdLo) = mul512(z, d);
        (uint256 xyHi, uint256 xyLo) = mul512(x, y);
        assert(zdHi < xyHi || (zdHi == xyHi && zdLo <= xyLo));
    }

    function assertCeiling(uint256 z, uint256 x, uint256 y, uint256 d) internal pure {
        (uint256 zdHi, uint256 zdLo) = mul512(z, d);
        (uint256 xyHi, uint256 xyLo) = mul512(x, y);
        assert(zdHi > xyHi || (zdHi == xyHi && zdLo >= xyLo));
    }

    function high(uint256 a, uint256 b) internal pure returns (uint256 hi) {
        (hi,) = mul512(a, b);
    }

    function mul512(uint256 a, uint256 b) internal pure returns (uint256 hi, uint256 lo) {
        assembly ("memory-safe") {
            let mm := mulmod(a, b, not(0))
            lo := mul(a, b)
            hi := sub(sub(mm, lo), lt(mm, lo))
        }
    }

    function zeroSub(uint256 a, uint256 b) internal pure returns (bool zero) {
        assembly ("memory-safe") {
            let mm := mulmod(a, b, not(0))
            let lo := mul(a, b)
            zero := eq(sub(mm, lo), lt(mm, lo))
        }
    }

    function zeroAdd(uint256 a, uint256 b) internal pure returns (bool zero) {
        assembly ("memory-safe") {
            let mm := mulmod(a, b, not(0))
            let lo := mul(a, b)
            zero := eq(mm, add(lo, lt(mm, lo)))
        }
    }
}
"#,
    );
    for optimized in [false, true] {
        prj.update_config(|config| config.optimizer = Some(optimized));
        let output = cmd
            .forge_fuse()
            .args(["test", "--symbolic", "--json", "--symbolic-timeout", "60"])
            .args(["--match-contract", "FullPrecisionMulDivTest"])
            .assert_failure()
            .get_output()
            .stdout
            .clone();
        for (name, args) in [
            ("proveV4Identity", "uint256,uint256"),
            ("proveV4Monotone", "uint256,uint256,uint256,uint256"),
            ("proveV4Floor", "uint256,uint256,uint256"),
            ("proveV4RoundsUpRemainder", "uint256,uint256,uint256"),
            ("proveV4RoundingUpIdentity", "uint256,uint256"),
            ("proveOzIdentity", "uint256,uint256"),
            ("proveOzMonotone", "uint256,uint256,uint256,uint256"),
            ("proveOzFloor", "uint256,uint256,uint256"),
            ("proveSoladyIdentity", "uint256,uint256"),
            ("proveSoladyMonotone", "uint256,uint256,uint256,uint256"),
            ("proveSoladyFloor", "uint256,uint256,uint256"),
            ("proveSoladyRoundsUpRemainder", "uint256,uint256,uint256"),
            ("proveSoladyRoundingUpIdentity", "uint256,uint256"),
            ("proveV4RoundingUpMonotone", "uint256,uint256,uint256,uint256"),
            ("proveV4RoundingUpCeiling", "uint256,uint256,uint256"),
            ("proveV4RoundingUpWithinOne", "uint256,uint256,uint256"),
            ("proveSoladyRoundingUpMonotone", "uint256,uint256,uint256,uint256"),
            ("proveSoladyRoundingUpCeiling", "uint256,uint256,uint256"),
            ("proveSoladyRoundingUpWithinOne", "uint256,uint256,uint256"),
            ("proveLoweredSubZeroCheck", "uint256,uint256"),
            ("proveLoweredAddZeroCheck", "uint256,uint256"),
            ("proveV4FloorUnderLoweredZeroCheck", "uint256,uint256,uint256"),
            ("proveSoladyMulDivPow2DenominatorFits", "uint256,uint256"),
            ("proveSolmateGuardedHighWordIsZero", "uint256,uint256"),
            ("proveShiftedFactorQuotientMonotone", "uint256,uint256,uint256"),
            ("proveOzConstantIdentityFloor", "uint256"),
            ("proveSoladyUncheckedBpsFloor", "uint256,uint256"),
            ("proveSoladyUncheckedOddFloor", "uint256,uint256"),
            ("proveSoladyUncheckedNarrowProductQuotient", "uint128,uint128,uint256"),
            ("proveSoladyUncheckedCheckedProductQuotient", "uint256,uint256,uint256"),
            ("proveSoladyUncheckedDivisionGuardedProductQuotient", "uint256,uint256,uint256"),
            ("proveSoladyUncheckedPow2Floor", "uint256,uint256"),
            ("proveSoladyUncheckedPow2Monotone", "uint256,uint256,uint256"),
            ("proveSoladyMulDivPow2DenominatorMonotone", "uint256,uint256,uint256"),
        ] {
            assert_pass(&output, &format!("{name}({args})"), optimized);
        }
        for (name, args) in [
            ("proveNarrowedOperandSpellings", "uint256,uint256,uint256"),
            ("proveBoundedNarrowedOperand", "uint256,uint256,uint256"),
            ("proveShiftedWordRebuildsFromItsBytes", "uint256"),
            ("proveLeftShiftedWordRebuildsFromBytes", "uint256"),
            ("proveShiftedWordRebuildMulMod", "uint256,uint256,uint256"),
            ("proveNestedShiftRebuildMulMod", "uint256,uint256,uint256"),
            ("proveThreePieceCopyMulMod", "uint256,uint256,uint256"),
        ] {
            assert_pass_without_smt(&output, &format!("{name}({args})"), optimized);
        }
        for (name, args) in [
            ("proveV4RoundingUpIsFloor", "uint256,uint256,uint256"),
            ("proveSoladyRoundingUpIsFloor", "uint256,uint256,uint256"),
            ("proveFiveStepIdentity", "uint256,uint256"),
            ("proveUnguardedMonotone", "uint256,uint256,uint256,uint256"),
            ("proveV4RoundingUpBelowFloor", "uint256,uint256,uint256,uint256"),
            ("proveSoladyRoundingUpStrictCeiling", "uint256,uint256,uint256"),
            ("proveV4FloorSuccessorBelowRoundingUp", "uint256,uint256,uint256,uint256"),
            ("proveV4RoundingUpLowWordCeiling", "uint256,uint256,uint256"),
            ("proveLoweredZeroCheckAlwaysHolds", "uint256,uint256"),
            ("proveLoweredZeroCheckWithWrongOperand", "uint256,uint256"),
            ("proveLoweredZeroCheckWithWrongModulus", "uint256,uint256"),
            ("proveLoweredZeroCheckWithSwappedBorrow", "uint256,uint256"),
            ("proveNarrowedOperandIsTheOperand", "uint256"),
            ("proveReversedShiftPairIsTheLowMask", "uint256"),
            ("proveRebuildWithByteOfOtherShift", "uint256"),
            ("proveRebuildWithoutOneByte", "uint256"),
            ("proveSoladyMulDivPow2DenominatorFitsAsZero", "uint256,uint256"),
            ("proveSolmateGuardedHighWordIsZeroOnlyAtZero", "uint256,uint256"),
            ("proveSolmateGuardKeepsOtherHighWord", "uint256,uint256,uint256"),
            ("proveShiftedFactorQuotientAntitone", "uint256,uint256,uint256"),
            ("proveSoladyUncheckedOddMonotone", "uint256,uint256,uint256"),
            ("proveSoladyUncheckedNarrowProductAntitone", "uint128,uint128,uint128,uint256"),
            ("proveOtherGuardedProductMonotone", "uint256,uint256,uint256,uint256,uint256"),
            ("proveSoladyUncheckedPow2UnguardedMonotone", "uint256,uint256,uint256"),
            ("proveOtherShiftedFactorHighWord", "uint256,uint256"),
            ("proveOtherShiftedPowerHighWord", "uint256"),
            ("proveUnevenWideShiftIsTheQuotient", "uint256,uint256"),
            ("proveOtherProductWideShiftIsTheQuotient", "uint256,uint256,uint256"),
            ("proveFactorWideShiftByOtherInverseIsTheFactor", "uint256"),
            ("proveFactorWideShiftByOtherTrailingZerosIsTheFactor", "uint256"),
            ("proveSoladyUncheckedPow2Ceiling", "uint256,uint256"),
            ("proveOzConstantIdentityAntitone", "uint256,uint256"),
            ("proveSoladyMulDivPow2DenominatorAntitone", "uint256,uint256,uint256"),
            ("proveWrappingProductShiftMonotone", "uint256,uint256,uint256"),
            ("proveSoladyMulDivUnevenPow2DenominatorMonotone", "uint256,uint256,uint256"),
        ] {
            assert_confirmed_counterexample(&output, &format!("{name}({args})"), optimized);
        }
    }
}

// A full-precision `mulDiv` whose high-word guard `mul_high(x, y) < d` holds does not wrap, so it
// is zero exactly when the 512-bit product is below `d`. A share conversion that branches on a zero
// quotient proves, as do a collateral release that values the shares and the claims that a wide
// product has a nonzero quotient and that a zero quotient needs a small product. False zero claims,
// and claims on a quotient that wraps without the guard, must still reach replayed
// counterexamples.
#[forgetest_init]
fn symbolic_decides_full_precision_mul_div_zero_checks(prj: _, cmd: _) {
    add_full_precision_mul_div_sources(&prj);
    prj.add_test(
        "FullPrecisionMulDivZeroCheck.t.sol",
        r#"
import {FullMath, UnguardedMath} from "../src/FullMath.sol";
import {Math} from "../src/Math.sol";
import {FixedPointMathLib} from "../src/FixedPointMathLib.sol";

interface Vm {
    function assume(bool condition) external pure;
    function prank(address sender) external;
    function setArbitraryStorage(address target) external;
}

contract Vault {
    uint256 public totalAssets;
    uint256 public totalSupply;

    function convertToAssets(uint256 shares) public view returns (uint256) {
        return Math.mulDiv(shares, totalAssets + 1, totalSupply + 1);
    }
}

contract PriceOracle {
    uint256 public price;
}

contract CollateralPool {
    error BelowMinimum(uint256 minimum, uint256 value);

    Vault public immutable vault;
    PriceOracle public immutable oracle;
    uint256 public minValue;
    mapping(address => uint256) public locked;

    constructor(Vault vault_, PriceOracle oracle_) {
        vault = vault_;
        oracle = oracle_;
    }

    function valueOf(uint256 shares) public view returns (uint256) {
        return vault.convertToAssets(shares) * oracle.price() / 1e18;
    }

    function release(uint256 shares) external {
        uint256 remaining = locked[msg.sender] - shares;
        uint256 value = valueOf(remaining);
        if (remaining != 0 && value < minValue) revert BelowMinimum(minValue, value);
        locked[msg.sender] = remaining;
    }
}

contract CollateralPoolTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    Vault vault;
    PriceOracle oracle;
    CollateralPool pool;

    function setUp() public {
        vault = new Vault();
        oracle = new PriceOracle();
        pool = new CollateralPool(vault, oracle);
        vm.setArbitraryStorage(address(vault));
        vm.setArbitraryStorage(address(oracle));
        vm.setArbitraryStorage(address(pool));
    }

    function proveReleaseAboveMinimum(address owner, uint256 shares) external {
        uint256 lockedShares = pool.locked(owner);
        vm.assume(shares < lockedShares);
        uint256 assets = vault.convertToAssets(lockedShares - shares);
        uint256 price = oracle.price();
        vm.assume(price != 0);
        (bool fits, uint256 product) = tryMul(assets, price);
        vm.assume(fits && product / 1e18 >= pool.minValue());

        vm.prank(owner);
        pool.release(shares);
        assert(pool.locked(owner) == lockedShares - shares);
    }

    function tryMul(uint256 a, uint256 b) internal pure returns (bool, uint256) {
        unchecked {
            if (a == 0) return (true, 0);
            uint256 c = a * b;
            if (c / a != b) return (false, 0);
            return (true, c);
        }
    }
}

contract FullPrecisionMulDivZeroCheckTest {
    function proveV4ZeroBranch(uint256 shares, uint256 assets, uint256 supply) external pure {
        uint256 quotient = FullMath.mulDiv(shares, assets + 1, supply + 1);
        uint256 marker;
        if (quotient == 0) marker = 1;
        assert(marker <= 1);
    }

    function proveOzZeroBranch(uint256 shares, uint256 assets, uint256 supply) external pure {
        uint256 quotient = Math.mulDiv(shares, assets + 1, supply + 1);
        uint256 marker;
        if (quotient == 0) marker = 1;
        assert(marker <= 1);
    }

    function proveConstantDenominatorZeroBranch(uint256 x, uint256 y) external pure {
        uint256 quotient = FullMath.mulDiv(x, y, 1e18);
        uint256 marker;
        if (quotient == 0) marker = 1;
        assert(marker <= 1);
    }

    function proveV4WideProductIsNonzero(uint256 x, uint256 y, uint256 d) external pure {
        if (high(x, y) != 0) assert(FullMath.mulDiv(x, y, d) != 0);
    }

    function proveOzWideProductIsNonzero(uint256 x, uint256 y, uint256 d) external pure {
        if (high(x, y) != 0) assert(Math.mulDiv(x, y, d) != 0);
    }

    function proveSoladyWideProductIsNonzero(uint256 x, uint256 y, uint256 d) external pure {
        if (high(x, y) != 0) assert(FixedPointMathLib.fullMulDiv(x, y, d) != 0);
    }

    function proveZeroQuotientMeansSmallProduct(uint256 x, uint256 y, uint256 d) external pure {
        if (FullMath.mulDiv(x, y, d) == 0) {
            (uint256 hi, uint256 lo) = mul512(x, y);
            assert(hi == 0 && lo < d);
        }
    }

    function proveQuotientNeverZero(uint256 x, uint256 y, uint256 d) external pure {
        assert(FullMath.mulDiv(x, y, d) != 0);
    }

    function proveZeroQuotientMeansZeroFactor(uint256 x, uint256 y, uint256 d) external pure {
        if (FullMath.mulDiv(x, y, d) == 0) assert(x == 0 || y == 0);
    }

    function proveWideProductIsAtLeastTwo(uint256 x, uint256 y, uint256 d) external pure {
        if (high(x, y) != 0) assert(FullMath.mulDiv(x, y, d) >= 2);
    }

    function proveSmallProductIsNonzero(uint256 x, uint256 y, uint256 d) external pure {
        (uint256 hi, uint256 lo) = mul512(x, y);
        if (hi == 0 && lo < d) assert(FullMath.mulDiv(x, y, d) != 0);
    }

    function proveUnguardedWideProductIsNonzero(uint256 x, uint256 y, uint256 d) external pure {
        if (high(x, y) != 0) assert(UnguardedMath.mulDiv(x, y, d) != 0);
    }

    function proveUnguardedZeroQuotientMeansSmallProduct(uint256 x, uint256 y, uint256 d)
        external
        pure
    {
        if (UnguardedMath.mulDiv(x, y, d) == 0) {
            (uint256 hi, uint256 lo) = mul512(x, y);
            assert(hi == 0 && lo < d);
        }
    }

    function high(uint256 a, uint256 b) internal pure returns (uint256 hi) {
        (hi,) = mul512(a, b);
    }

    function mul512(uint256 a, uint256 b) internal pure returns (uint256 hi, uint256 lo) {
        assembly ("memory-safe") {
            let mm := mulmod(a, b, not(0))
            lo := mul(a, b)
            hi := sub(sub(mm, lo), lt(mm, lo))
        }
    }
}
"#,
    );
    for optimized in [false, true] {
        prj.update_config(|config| config.optimizer = Some(optimized));
        let output = cmd
            .forge_fuse()
            .args(["test", "--symbolic", "--json", "--symbolic-timeout", "20"])
            .args(["--match-path", "test/FullPrecisionMulDivZeroCheck.t.sol"])
            .assert_failure()
            .get_output()
            .stdout
            .clone();
        for (name, args) in [
            ("proveReleaseAboveMinimum", "address,uint256"),
            ("proveV4WideProductIsNonzero", "uint256,uint256,uint256"),
            ("proveOzWideProductIsNonzero", "uint256,uint256,uint256"),
            ("proveSoladyWideProductIsNonzero", "uint256,uint256,uint256"),
            ("proveZeroQuotientMeansSmallProduct", "uint256,uint256,uint256"),
        ] {
            assert_pass(&output, &format!("{name}({args})"), optimized);
        }
        for (name, args) in [
            ("proveV4ZeroBranch", "uint256,uint256,uint256"),
            ("proveOzZeroBranch", "uint256,uint256,uint256"),
            ("proveConstantDenominatorZeroBranch", "uint256,uint256"),
        ] {
            assert_pass_without_smt(&output, &format!("{name}({args})"), optimized);
        }
        for (name, args) in [
            ("proveQuotientNeverZero", "uint256,uint256,uint256"),
            ("proveZeroQuotientMeansZeroFactor", "uint256,uint256,uint256"),
            ("proveWideProductIsAtLeastTwo", "uint256,uint256,uint256"),
            ("proveSmallProductIsNonzero", "uint256,uint256,uint256"),
            ("proveUnguardedWideProductIsNonzero", "uint256,uint256,uint256"),
            ("proveUnguardedZeroQuotientMeansSmallProduct", "uint256,uint256,uint256"),
        ] {
            assert_confirmed_counterexample(&output, &format!("{name}({args})"), optimized);
        }
    }
}

// Solmate's `mulDivUp` adds `r != 0` to the floor quotient, so the engine compares
// `ite(r != 0, q + 1, q)` against `q`. Solady's `divWadUp(x, y)` rounds `x * WAD / y` up the same
// way, so it is at least `x` for `y <= WAD`, as for shares rounded up from assets, once `x` is at
// most both selected values, without the solver. A `y` above `WAD` fails, and so do a selection
// whose lower branch is below `x` and one whose upper branch wraps to zero.
#[forgetest_init]
fn symbolic_proves_rounded_up_quotient_bounds(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicRoundedUp.t.sol",
        r#"
contract SymbolicRoundedUpTest {
    function mulDivDown(uint256 x, uint256 y, uint256 d) internal pure returns (uint256 z) {
        assembly {
            if iszero(mul(d, iszero(mul(y, gt(x, div(not(0), y)))))) { revert(0, 0) }
            z := div(mul(x, y), d)
        }
    }

    function mulDivUp(uint256 x, uint256 y, uint256 d) internal pure returns (uint256 z) {
        assembly {
            if iszero(mul(d, iszero(mul(y, gt(x, div(not(0), y)))))) { revert(0, 0) }
            z := add(gt(mod(mul(x, y), d), 0), div(mul(x, y), d))
        }
    }

    function checkRoundsUp(uint128 x, uint128 y, uint128 d) public pure {
        if (d == 0) return;
        assert(mulDivUp(x, y, d) >= mulDivDown(x, y, d));
    }

    // An exact quotient rounds to itself.
    function checkAlwaysRoundsUp(uint128 x, uint128 y, uint128 d) public pure {
        if (d == 0) return;
        assert(mulDivUp(x, y, d) > mulDivDown(x, y, d));
    }

    function divWadUp(uint256 x, uint256 y) internal pure returns (uint256 z) {
        assembly {
            if iszero(mul(y, lt(x, add(1, div(not(0), 1000000000000000000))))) { revert(0, 0) }
            z := add(
                iszero(iszero(mod(mul(x, 1000000000000000000), y))),
                div(mul(x, 1000000000000000000), y)
            )
        }
    }

    function checkDivWadUp(uint256 x, uint256 y) public pure {
        require(y <= 1e18);
        assert(divWadUp(x, y) >= x);
    }

    function checkAboveWad(uint256 x, uint256 y) public pure {
        require(y <= 1e18 + 1);
        assert(divWadUp(x, y) >= x);
    }

    function checkLowerBranchBelow(uint128 x, uint128 y, bool flag) public pure {
        require(x != 0 && y != 0 && y <= 1e18);
        uint256 z;
        assembly {
            z := add(iszero(iszero(flag)), sub(div(mul(x, 1000000000000000000), y), 1))
        }
        assert(z >= x);
    }

    function checkUpperBranchWraps(uint256 x, uint256 y, bool flag) public pure {
        require(y != 0 && y < type(uint256).max);
        uint256 q = x / y;
        uint256 z;
        assembly {
            z := add(iszero(iszero(flag)), q)
        }
        assert(z >= x / (y + 1));
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicRoundedUp", optimized);

        assert_pass(&output, "checkRoundsUp(uint128,uint128,uint128)", optimized);

        assert_pass_without_smt(&output, "checkDivWadUp(uint256,uint256)", optimized);

        for signature in [
            "checkAlwaysRoundsUp(uint128,uint128,uint128)",
            "checkAboveWad(uint256,uint256)",
            "checkLowerBranchBelow(uint128,uint128,bool)",
            "checkUpperBranchWraps(uint256,uint256,bool)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// A positive multiplier does not shrink an amount: `x <= x * y` for `y >= 1` once the factor
// ranges rule out wrapping, as for Ampleforth's gons, Uniswap V2's `kLast` over `uint112` reserves,
// and Compound III's principal times its index. A Q96 shift is the product with `2**96`. A
// possibly zero multiplier and a full-width product or shift that wraps all fail.
#[forgetest_init]
fn symbolic_proves_product_at_least_factor(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicProductLowerBound.t.sol",
        r#"
contract SymbolicProductLowerBound {
    function checkGons(uint128 value, uint128 gonsPerFragment) public pure {
        require(gonsPerFragment > 0);
        uint256 gonValue = uint256(value) * gonsPerFragment;
        assert(gonValue >= value);
    }

    function checkKAboveReserve(uint112 reserve0, uint112 reserve1) public pure {
        require(reserve1 > 0);
        uint256 k = uint256(reserve0) * reserve1;
        assert(k >= reserve0);
    }

    function checkPrincipalTimesIndex(uint104 principal, uint64 index) public pure {
        require(index >= 1);
        assert(uint256(principal) * index >= principal);
    }

    function checkQ96Shift(uint160 value) public pure {
        assert(uint256(value) << 96 >= value);
    }

    function checkWrappingShift(uint256 value) public pure {
        assert(value << 96 >= value);
    }

    function checkZeroMultiplier(uint112 reserve0, uint112 reserve1) public pure {
        uint256 k = uint256(reserve0) * reserve1;
        assert(k >= reserve0);
    }

    function checkWrappingProduct(uint256 value, uint256 multiplier) public pure {
        require(multiplier > 0);
        unchecked {
            assert(value * multiplier >= value);
        }
    }
}
"#,
    );
    for optimized in [false, true] {
        let output =
            failing_contract_output(&prj, &mut cmd, "SymbolicProductLowerBound", optimized);
        for signature in [
            "checkGons(uint128,uint128)",
            "checkKAboveReserve(uint112,uint112)",
            "checkPrincipalTimesIndex(uint104,uint64)",
            "checkQ96Shift(uint160)",
        ] {
            assert_pass_without_smt(&output, signature, optimized);
        }
        for signature in [
            "checkZeroMultiplier(uint112,uint112)",
            "checkWrappingProduct(uint256,uint256)",
            "checkWrappingShift(uint256)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

#[forgetest_init]
fn symbolic_proves_checked_mul_of_symbolic_quotient(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicQuotientMul.t.sol",
        r#"
contract SymbolicQuotientMulTest {
    function quotientMul(uint256 a, uint256 d, uint256 k) external pure returns (uint256) {
        return a / d * k;
    }

    // `a / d * k` fits in 192 bits, so its checked multiply cannot overflow.
    function checkBoundedQuotientMul(uint128 a, uint128 d, uint64 k) public view {
        if (d == 0) return;
        (bool ok,) = address(this).staticcall(abi.encodeCall(this.quotientMul, (a, d, k)));
        assert(ok);
    }

    function checkWideQuotientMul(uint256 a, uint256 d, uint256 k) public view {
        if (d == 0) return;
        (bool ok,) = address(this).staticcall(abi.encodeCall(this.quotientMul, (a, d, k)));
        assert(ok);
    }

    // `x / d * d <= x`, so its checked multiply cannot overflow in either order.
    function checkRoundDownMultiple(uint256 x, uint256 d) public pure {
        if (d == 0) return;
        assert(x / d * d <= x);
        assert(d * (x / d) <= x);
    }

    // Dividing first rounds down, so a fee of at most 100% cannot exceed the amount.
    function checkDivideFirstFee(uint256 amount, uint16 bps) public pure {
        if (bps > 10000) return;
        assert(amount / 10000 * bps <= amount);
    }

    function checkDivideFirstFeeAboveFull(uint256 amount, uint16 bps) public pure {
        if (bps > 10001) return;
        assert(amount / 10000 * bps <= amount);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicQuotientMul", optimized);

        assert_pass_without_smt(
            &output,
            "checkBoundedQuotientMul(uint128,uint128,uint64)",
            optimized,
        );

        assert_confirmed_counterexample(
            &output,
            "checkWideQuotientMul(uint256,uint256,uint256)",
            optimized,
        );

        assert_pass_without_smt(&output, "checkRoundDownMultiple(uint256,uint256)", optimized);

        assert_pass_without_smt(&output, "checkDivideFirstFee(uint256,uint16)", optimized);

        assert_confirmed_counterexample(
            &output,
            "checkDivideFirstFeeAboveFull(uint256,uint16)",
            optimized,
        );
    }
}

#[forgetest_init]
fn symbolic_proves_checked_mul_monotone(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCheckedMulMonotone.t.sol",
        r#"
import "forge-std/Test.sol";

contract SymbolicCheckedMulMonotoneTest is Test {
    function mul(uint256 a, uint256 b) external pure returns (uint256) {
        return a * b;
    }

    function fits(uint256 a, uint256 b) internal view returns (bool ok) {
        (ok,) = address(this).staticcall(abi.encodeCall(this.mul, (a, b)));
    }

    // Both checked products succeeded, so they are the integer products.
    function checkCheckedProducts(uint256 x, uint256 y, uint256 p) public pure {
        vm.assume(x <= y);
        uint256 a = x * p;
        uint256 b = y * p;
        assert(a <= b);
    }

    // `x * p <= y * p` over the integers, and the larger product fits.
    function checkLargerChecked(uint256 x, uint256 y, uint256 p) public pure {
        vm.assume(x <= y);
        uint256 b = y * p;
        uint256 a;
        unchecked {
            a = x * p;
        }
        assert(a <= b);
    }

    // Solmate's guard on the larger product.
    function checkLargerGuarded(uint256 x, uint256 y, uint256 p) public pure {
        vm.assume(x <= y);
        require(p == 0 || y <= type(uint256).max / p);
        uint256 a;
        uint256 b;
        unchecked {
            a = x * p;
            b = y * p;
        }
        assert(a <= b);
    }

    function checkCheckedFactors(uint256 x, uint256 y, uint256 p, uint256 q) public pure {
        vm.assume(x <= y && p <= q);
        uint256 a = x * p;
        uint256 b = y * q;
        assert(a <= b);
    }

    function checkScaledValue(uint256 x, uint256 y, uint256 p) public pure {
        vm.assume(x <= y);
        assert(x * p / 1e18 <= y * p / 1e18);
    }

    // The smaller product cannot overflow once the larger one fits.
    function checkSmallerFits(uint256 x, uint256 y, uint256 p, uint256 q) public view {
        vm.assume(x <= y && p <= q);
        vm.assume(fits(q, y));
        assert(fits(x, p));
    }

    // With a positive `p` the overflow check drops its zero test.
    function checkSmallerFitsPositive(uint256 x, uint256 y, uint256 p) public view {
        vm.assume(x <= y && p > 0);
        vm.assume(fits(y, p));
        assert(fits(x, p));
    }

    function checkSmallerChecked(uint256 x, uint256 y, uint256 p) public pure {
        vm.assume(x <= y);
        uint256 a = x * p;
        uint256 b;
        unchecked {
            b = y * p;
        }
        assert(a <= b);
    }

    // The third alternative lets the guard hold while `y * p` wraps.
    function checkGuardWithThirdAlternative(uint256 x, uint256 y, uint256 p, uint256 z)
        public
        pure
    {
        vm.assume(x <= y);
        require(p == 0 || y <= type(uint256).max / p || z == 1);
        uint256 a;
        uint256 b;
        unchecked {
            a = x * p;
            b = y * p;
        }
        assert(a <= b);
    }

    function checkLargerFits(uint256 x, uint256 y, uint256 p) public view {
        vm.assume(x <= y);
        vm.assume(fits(x, p));
        assert(fits(y, p));
    }

    // Only one factor of the fitting product is the larger one.
    function checkCrossedFactorFits(uint256 x, uint256 y, uint256 p, uint256 q) public view {
        vm.assume(x <= y && q <= p);
        vm.assume(fits(y, q));
        assert(fits(x, p));
    }

    // EVM division by zero yields zero, so the quotient differs from a nonzero `x`.
    function checkUncheckedQuotient(uint256 x, uint256 y, uint256 p) public pure {
        vm.assume(x <= y);
        uint256 b = y * p;
        b;
        uint256 q;
        assembly {
            q := div(mul(x, p), p)
        }
        assert(q == x);
    }

    // The zero check tests `x`, but the quotient divides by `p`.
    function checkMismatchedZeroCheck(uint256 x, uint256 y, uint256 p) public pure {
        vm.assume(x <= y);
        uint256 b = y * p;
        b;
        bool ok;
        assembly {
            ok := or(iszero(x), eq(div(mul(x, p), p), x))
        }
        assert(ok);
    }

    // Only the exact quotient check forces a wrap when denied; `y * p` may still fit here.
    function checkDeniedDivisionGuard(uint256 y, uint256 p, uint256 n) public pure {
        vm.assume(p != 0);
        vm.assume(!(y <= n / p));
        uint256 c = y * p;
        c;
        assert(false);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output =
            failing_contract_output(&prj, &mut cmd, "SymbolicCheckedMulMonotone", optimized);

        for test in [
            "checkCheckedProducts(uint256,uint256,uint256)",
            "checkLargerChecked(uint256,uint256,uint256)",
            "checkLargerGuarded(uint256,uint256,uint256)",
            "checkCheckedFactors(uint256,uint256,uint256,uint256)",
            "checkScaledValue(uint256,uint256,uint256)",
            "checkSmallerFits(uint256,uint256,uint256,uint256)",
            "checkSmallerFitsPositive(uint256,uint256,uint256)",
        ] {
            assert_pass_without_smt(&output, test, optimized);
        }

        for test in [
            "checkSmallerChecked(uint256,uint256,uint256)",
            "checkGuardWithThirdAlternative(uint256,uint256,uint256,uint256)",
            "checkLargerFits(uint256,uint256,uint256)",
            "checkCrossedFactorFits(uint256,uint256,uint256,uint256)",
            "checkUncheckedQuotient(uint256,uint256,uint256)",
            "checkMismatchedZeroCheck(uint256,uint256,uint256)",
            "checkDeniedDivisionGuard(uint256,uint256,uint256)",
        ] {
            assert_confirmed_counterexample(&output, test, optimized);
        }
    }
}

#[forgetest_init]
fn symbolic_proves_bounded_complement_comparisons(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicBoundedComplement.t.sol",
        r#"
contract SymbolicBoundedComplementTest {
    // The checked add guards `q > ~b`, which bounded operands decide without the solver.
    function checkBoundedQuotientAdd(uint128 a, uint128 b, uint128 d) public pure {
        if (d == 0) return;
        uint256 q = uint256(a) * b / d;
        assert(q + b >= q);
    }

    // `~e >= 2**256 - 2**136`, which `a * b` can still exceed.
    function checkBoundedComplement(uint128 a, uint128 b, uint136 e) public pure {
        assert(uint256(a) * b <= ~uint256(e));
    }

    // `x % d < 2**128`, so the checked add cannot overflow.
    function checkBoundedRemainderAdd(uint256 x, uint128 d, uint128 b) public pure {
        if (d == 0) return;
        assert(x % d + b >= b);
    }

    // `x % d <= x` is reached at `x = 2**128 - 1`, `d = 2**128`.
    function checkRemainderBelowDividendMax(uint128 x, uint256 d) public pure {
        uint256 r;
        assembly {
            r := mod(x, d)
        }
        assert(r < type(uint128).max);
    }

    // `d - x % d <= d`, so rounding `x` up to a multiple of `d` cannot overflow.
    function checkRoundUp(uint128 x, uint128 d) public pure {
        if (d == 0) return;
        uint256 r = x % d;
        uint256 y = r == 0 ? x : uint256(x) + (d - r);
        assert(y >= x);
    }

    // `x % e` can exceed `d`, so the unchecked subtraction can wrap.
    function checkOtherDivisorSub(uint256 x, uint128 d, uint128 e) public pure {
        uint256 s;
        unchecked {
            s = d - x % e;
        }
        assert(s <= type(uint128).max);
    }

    function remainderMul(uint256 x, uint256 d, uint256 k) external pure returns (uint256) {
        return x % d * k;
    }

    // `x % d * k` fits in 192 bits, so its checked multiply cannot overflow.
    function checkBoundedRemainderMul(uint256 x, uint64 d, uint128 k) public view {
        if (d == 0) return;
        (bool ok,) = address(this).staticcall(abi.encodeCall(this.remainderMul, (x, d, k)));
        assert(ok);
    }

    function checkWideRemainderMul(uint256 x, uint256 d, uint256 k) public view {
        if (d == 0) return;
        (bool ok,) = address(this).staticcall(abi.encodeCall(this.remainderMul, (x, d, k)));
        assert(ok);
    }

    // `shares <= total`, so a pro-rata share of `reward` is at most `reward`.
    function checkProRataShare(uint256 reward, uint256 shares, uint256 total) public pure {
        if (total == 0 || shares > total) return;
        assert(reward * shares / total <= reward);
    }

    // `reward < total` bounds the other factor, so the share is at most `shares`.
    function checkProRataStrictShare(uint256 reward, uint256 shares, uint256 total) public pure {
        if (reward >= total) return;
        assert(reward * shares / total <= shares);
    }

    // `shares >= total` does not bound the share.
    function checkProRataAboveTotal(uint256 reward, uint256 shares, uint256 total) public pure {
        if (total == 0 || shares < total) return;
        assert(reward * shares / total <= reward);
    }

    // Converting assets to shares and back rounds down twice, so it cannot create assets.
    function checkVaultRoundTrip(uint256 assets, uint256 supply, uint256 total) public pure {
        if (supply == 0 || total == 0) return;
        uint256 shares = assets * supply / total;
        assert(shares * total / supply <= assets);
    }

    // Dividing the rounded product by another divisor can create assets.
    function checkVaultOtherDivisor(uint256 assets, uint256 supply, uint256 total, uint256 other)
        public
        pure
    {
        if (supply == 0 || total == 0 || other == 0) return;
        uint256 shares = assets * supply / total;
        assert(shares * total / other <= assets);
    }

    // Converting back rounding up, as with Morpho Blue's `mulDivUp` (GPL-2.0-or-later), still
    // cannot create assets: the rounded product is at most `assets * supply`, so the checked
    // `shares * total + (supply - 1)` cannot overflow.
    function checkVaultRoundTripUp(uint128 assets, uint128 supply, uint128 total) public pure {
        if (supply == 0 || total == 0) return;
        uint256 shares = uint256(assets) * supply / total;
        assert((shares * total + (supply - 1)) / supply <= assets);
    }

    function checkVaultRoundTripUpLeftAssociated(uint128 assets, uint128 supply, uint128 total)
        public
        pure
    {
        if (supply == 0 || total == 0) return;
        uint256 shares = uint256(assets) * supply / total;
        assert((shares * total + supply - 1) / supply <= assets);
    }

    // Rounding up by another divisor can create assets.
    function checkVaultOtherDivisorUp(uint128 assets, uint128 supply, uint128 total, uint128 other)
        public
        pure
    {
        if (total == 0 || other == 0) return;
        uint256 shares = uint256(assets) * supply / total;
        assert((shares * total + (other - 1)) / other <= assets);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output =
            failing_contract_output(&prj, &mut cmd, "SymbolicBoundedComplement", optimized);

        let result = json_test_result(&output, "checkBoundedQuotientAdd(uint128,uint128,uint128)");
        assert_eq!(result["symbolic"]["status"], "pass", "optimized={optimized}");
        assert_eq!(
            result["symbolic"]["solver"]["stats"]["smt_queries"], 0,
            "optimized={optimized}"
        );
        assert_eq!(
            result["symbolic"]["solver"]["stats"]["heuristic_witnesses"], 0,
            "optimized={optimized}"
        );

        assert_confirmed_counterexample(
            &output,
            "checkBoundedComplement(uint128,uint128,uint136)",
            optimized,
        );

        assert_pass_without_smt(
            &output,
            "checkBoundedRemainderAdd(uint256,uint128,uint128)",
            optimized,
        );

        assert_confirmed_counterexample(
            &output,
            "checkRemainderBelowDividendMax(uint128,uint256)",
            optimized,
        );

        assert_pass_without_smt(&output, "checkRoundUp(uint128,uint128)", optimized);

        assert_pass_without_smt(
            &output,
            "checkBoundedRemainderMul(uint256,uint64,uint128)",
            optimized,
        );

        assert_confirmed_counterexample(
            &output,
            "checkOtherDivisorSub(uint256,uint128,uint128)",
            optimized,
        );

        assert_confirmed_counterexample(
            &output,
            "checkWideRemainderMul(uint256,uint256,uint256)",
            optimized,
        );

        assert_pass_without_smt(&output, "checkProRataShare(uint256,uint256,uint256)", optimized);

        assert_pass_without_smt(
            &output,
            "checkProRataStrictShare(uint256,uint256,uint256)",
            optimized,
        );

        assert_confirmed_counterexample(
            &output,
            "checkProRataAboveTotal(uint256,uint256,uint256)",
            optimized,
        );

        assert_pass_without_smt(&output, "checkVaultRoundTrip(uint256,uint256,uint256)", optimized);

        assert_confirmed_counterexample(
            &output,
            "checkVaultOtherDivisor(uint256,uint256,uint256,uint256)",
            optimized,
        );

        for test in [
            "checkVaultRoundTripUp(uint128,uint128,uint128)",
            "checkVaultRoundTripUpLeftAssociated(uint128,uint128,uint128)",
        ] {
            assert_pass_without_smt(&output, test, optimized);
        }

        assert_confirmed_counterexample(
            &output,
            "checkVaultOtherDivisorUp(uint128,uint128,uint128,uint128)",
            optimized,
        );
    }
}

#[forgetest_init]
fn symbolic_shares_negated_complement_comparisons(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicNegatedComplement.t.sol",
        r#"
interface Vm {
    function assertGe(uint256 left, uint256 right) external pure;
    function assertTrue(bool condition) external pure;
}

contract SymbolicNegatedComplementTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    // forge-std's `assertGe` calls the cheatcode under its own `left < right` branch, and the
    // cheatcode's failing side is the negation of `left >= right`.
    function checkAssertGe(uint256 a, uint256 b) public pure {
        uint256 sum;
        unchecked {
            sum = a + b;
        }
        if (sum < a) vm.assertGe(sum, a);
    }

    // The same property, with the comparison done by the EVM.
    function checkAssertTrue(uint256 a, uint256 b) public pure {
        uint256 sum;
        unchecked {
            sum = a + b;
        }
        if (sum < a) vm.assertTrue(sum >= a);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output =
            failing_contract_output(&prj, &mut cmd, "SymbolicNegatedComplement", optimized);

        let assert_ge = json_test_result(&output, "checkAssertGe(uint256,uint256)");
        let assert_true = json_test_result(&output, "checkAssertTrue(uint256,uint256)");
        for result in [&assert_ge, &assert_true] {
            assert_eq!(
                result["symbolic"]["status"], "fail_counterexample",
                "optimized={optimized}"
            );
            assert_eq!(
                result["symbolic"]["replay"]["status"], "confirmed",
                "optimized={optimized}"
            );
        }

        // `!(a <= ~b)` and `~b < a` are one constraint, so the cheatcode's failing side reuses the
        // answer cached for the branch.
        let stats = &assert_ge["symbolic"]["solver"]["stats"];
        let expected = &assert_true["symbolic"]["solver"]["stats"];
        assert!(stats["sat_cache_hits"].as_u64().unwrap() > 0, "optimized={optimized}: {stats}");
        assert_eq!(stats["sat_cache_hits"], expected["sat_cache_hits"], "optimized={optimized}");
        assert_eq!(stats["solver_queries"], expected["solver_queries"], "optimized={optimized}");
    }
}

// The fallback search must not spend its budget below an early value that a later constraint
// rules out for every candidate.
#[forgetest_init]
fn symbolic_fallback_backjumps_past_unrelated_vars(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicFallbackBackjump.t.sol",
        r#"
contract SymbolicFallbackBackjump {
    function checkComplementBound(uint256 amount, uint256 supply, uint256 balance) public pure {
        require(amount <= ~supply);
        assert(amount <= ~balance);
    }
}
"#,
    );

    let output = forge_stdout(&mut cmd, symbolic_test_json("checkComplementBound"), false);
    let result = json_test_result(&output, "checkComplementBound(uint256,uint256,uint256)");
    assert_eq!(result["symbolic"]["status"], "fail_counterexample");
    assert_eq!(result["symbolic"]["replay"]["status"], "confirmed");
    assert_eq!(result["symbolic"]["solver"]["stats"]["smt_queries"], 0);
}

// Once both subtrahends are at most the minuend, `a - b >= c` and `a - c < b` contradict each
// other, so the proof needs no solver, while the strict mirror still fails at `a - b == c`. The
// mirror must keep the difference on the side it was on, and needs both subtrahends bounded.
#[forgetest_init]
fn symbolic_orders_guarded_difference_comparisons(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicGuardedDifference.t.sol",
        r#"
contract SymbolicGuardedDifference {
    function checkMirroredDifference(uint256 a, uint256 b, uint256 c) public pure {
        uint256 left = a - b;
        uint256 right = a - c;
        if (left >= c) assert(right >= b);
    }

    function checkStrictMirroredDifference(uint256 a, uint256 b, uint256 c) public pure {
        uint256 left = a - b;
        uint256 right = a - c;
        if (left >= c) assert(right > b);
    }

    // Only `b <= a` holds, so `a - c` may wrap and `a - b < c` does not give `a - c < b`.
    function checkUnguardedOtherDifference(uint256 a, uint256 b, uint256 c) public pure {
        require(b <= a);
        unchecked {
            if (a - b < c) assert(a - c < b);
        }
    }

    // The same with `b` and `c` swapped, so the case does not depend on their operand order.
    function checkUnguardedOtherDifferenceSwapped(uint256 a, uint256 b, uint256 c) public pure {
        require(c <= a);
        unchecked {
            if (a - c < b) assert(a - b < c);
        }
    }

    // `c < a - b` states `b + c < a`, which is `b < a - c`, not `a - c < b`.
    function checkDifferenceOnRight(uint256 a, uint256 b, uint256 c) public pure {
        if (a - b > c) assert(a - c < b);
    }

    // The same with `b` and `c` swapped.
    function checkDifferenceOnRightSwapped(uint256 a, uint256 b, uint256 c) public pure {
        if (a - c > b) assert(a - b < c);
    }

    // `c < a - b` mirrors to `b < a - c`.
    function checkMirroredDifferenceOnRight(uint256 a, uint256 b, uint256 c) public pure {
        if (a - b > c) assert(a - c > b);
    }
}
"#,
    );

    for optimized in [false, true] {
        let output =
            failing_contract_output(&prj, &mut cmd, "SymbolicGuardedDifference", optimized);

        for signature in [
            "checkMirroredDifference(uint256,uint256,uint256)",
            "checkMirroredDifferenceOnRight(uint256,uint256,uint256)",
        ] {
            assert_pass_without_smt(&output, signature, optimized);
        }

        for signature in [
            "checkStrictMirroredDifference(uint256,uint256,uint256)",
            "checkUnguardedOtherDifference(uint256,uint256,uint256)",
            "checkUnguardedOtherDifferenceSwapped(uint256,uint256,uint256)",
            "checkDifferenceOnRight(uint256,uint256,uint256)",
            "checkDifferenceOnRightSwapped(uint256,uint256,uint256)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// Wrapping addition and subtraction cancel, so these identities need no solver.
#[forgetest_init]
fn symbolic_cancels_wrapping_add_and_sub(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicAddSubCancel.t.sol",
        r#"
contract SymbolicAddSubCancel {
    function checkAddThenSub(uint256 x, uint256 a) public pure {
        unchecked {
            assert((x + a) - x == a);
            assert((x + a) - a == x);
        }
    }

    function checkSubThenAdd(uint256 x, uint256 a) public pure {
        unchecked {
            assert((x - a) + a == x);
            assert(a + (x - a) == x);
        }
    }

    function checkSubOfSub(uint256 x, uint256 a) public pure {
        unchecked {
            assert(x - (x - a) == a);
        }
    }
}
"#,
    );

    for optimized in [false, true] {
        prj.update_config(|config| config.optimizer = Some(optimized));
        let output = forge_stdout(&mut cmd, symbolic_contract_json("SymbolicAddSubCancel"), true);

        for test in ["checkAddThenSub", "checkSubThenAdd", "checkSubOfSub"] {
            assert_pass_without_smt(&output, &format!("{test}(uint256,uint256)"), optimized);
        }
    }
}

// The overflow branch of a checked product only constrains its factors, but the path also pins a
// packed word that no local witness completes. Deciding the groups of conjuncts over disjoint
// words separately finds the overflow without the solver.
#[forgetest_init]
fn symbolic_decides_independent_constraint_groups_separately(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicIndependentGroups.t.sol",
        r#"
import "forge-std/Test.sol";

contract PackedConfigProduct {
    uint256 public factor;
    uint256 public amount;
    // Low 160 bits: an owner, top byte: a nonzero mode.
    uint256 public config;

    function product(address owner) external view returns (uint256) {
        require(address(uint160(config)) == owner && uint8(config >> 240) != 0, "disabled");
        if (factor == 0) return 0;
        return factor * amount;
    }
}

contract SymbolicIndependentGroups is Test {
    PackedConfigProduct internal stored;

    function setUp() public {
        stored = new PackedConfigProduct();
        vm.setArbitraryStorage(address(stored));
    }

    function checkEnabledProductCanOverflow() public view {
        address owner = address(0xBEEF);
        uint256 config = stored.config();
        if (address(uint160(config)) != owner || uint8(config >> 240) == 0) return;
        (bool ok,) = address(stored).staticcall(abi.encodeCall(stored.product, (owner)));
        assert(ok);
    }
}
"#,
    );

    let output = forge_stdout(&mut cmd, symbolic_contract_json("SymbolicIndependentGroups"), false);
    let result = json_test_result(&output, "checkEnabledProductCanOverflow()");
    assert_eq!(result["symbolic"]["status"], "fail_counterexample");
    assert_eq!(result["symbolic"]["replay"]["status"], "confirmed");
    assert_eq!(result["symbolic"]["solver"]["stats"]["smt_queries"], 0);
}

// Reads of one array couple the constraints of independent picks. The solver still decides each
// pick once, instead of every combination of the branches of the others.
#[forgetest_init]
fn symbolic_decides_storage_coupled_groups_once(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCoupledGroups.t.sol",
        r#"
contract SymbolicCoupledGroups {
    address[] actors;

    function setUp() public {
        actors.push(address(0x1001));
        actors.push(address(0x1002));
        actors.push(address(0x1003));
    }

    function pick(uint256 i) internal view returns (uint256) {
        address actor = actors[i % 3];
        if (actor == address(0x1001)) return 1;
        assert(actor != address(0));
        return 0;
    }

    function checkFivePicks(uint256 a, uint256 b, uint256 c, uint256 d, uint256 e) public view {
        assert(pick(a) + pick(b) + pick(c) + pick(d) + pick(e) <= 5);
    }

    // Every index is a multiple of three.
    function checkOnePickDiffers(uint256 a, uint256 b, uint256 c, uint256 d, uint256 e)
        public
        view
    {
        assert(pick(a) + pick(b) + pick(c) + pick(d) + pick(e) < 5);
    }
}
"#,
    );

    let output = forge_stdout(&mut cmd, symbolic_contract_json("SymbolicCoupledGroups"), false);
    let result =
        json_test_result(&output, "checkFivePicks(uint256,uint256,uint256,uint256,uint256)");
    assert_eq!(result["symbolic"]["status"], "pass", "{result}");
    let smt_queries = result["symbolic"]["solver"]["stats"]["smt_queries"].as_u64().unwrap();
    assert!(smt_queries <= 10, "expected at most 10 SMT queries, got {smt_queries}");
    let result =
        json_test_result(&output, "checkOnePickDiffers(uint256,uint256,uint256,uint256,uint256)");
    assert_eq!(result["symbolic"]["status"], "fail_counterexample", "{result}");
    assert_eq!(result["symbolic"]["replay"]["status"], "confirmed", "{result}");
}

// A path that requires the larger of two prices to be nonzero decides the checks of a division by
// it or of a product with it. The solver did not decide these checks in time.
#[forgetest_init]
fn symbolic_divides_by_larger_price_without_smt(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicLargerPrice.t.sol",
        r#"
contract SymbolicLargerPrice {
    function larger(uint256 a, uint256 b) internal pure returns (uint256) {
        return a > b ? a : b;
    }

    function largerUint128(uint128 a, uint128 b) internal pure returns (uint128) {
        return a > b ? a : b;
    }

    function pick(bool first, uint256 a, uint256 b) internal pure returns (uint256) {
        return first ? a : b;
    }

    function checkValue(uint128 a, uint128 b, uint96 size, uint256 flags) public pure {
        if (flags & size == 0) return;
        uint256 price = larger(a, b);
        require(price != 0);
        assert(size / price * price <= size);
    }

    function checkValueFails(uint128 a, uint128 b, uint96 size, uint256 flags) public pure {
        if (flags & size == 0) return;
        uint256 price = larger(a, b);
        require(price != 0);
        assert(size / price * price == size);
    }

    function checkShares(uint128 a, uint128 b, uint96 size, uint256 flags) public pure {
        if (flags & size == 0) return;
        uint256 price = larger(a, b);
        require(price != 0);
        assert(uint256(size) * price / price == size);
    }

    function checkCappedPrice(uint128 a, uint128 b, uint96 size, uint256 flags) public pure {
        if (flags & size == 0) return;
        uint256 price = larger(a < 1e20 ? a : 1e20, b);
        require(price != 0);
        assert(size / price <= size);
    }

    // The overflow check repeats the zero check of the price, next to a bound on the price.
    function checkCappedValue(uint128 a, uint128 b, uint96 size, uint256 flags) public pure {
        if (flags & size == 0) return;
        uint256 price = larger(a < 1e20 ? a : 1e20, b);
        require(price != 0);
        assert(size / price * price <= size);
    }

    // `price > 0` is the same check as `price != 0`.
    function checkPositiveCappedValue(uint128 a, uint128 b, uint96 size, uint256 flags) public pure {
        if (flags & size == 0) return;
        uint256 price = larger(a < 1e20 ? a : 1e20, b);
        require(price > 0);
        assert(size / price * price <= size);
    }

    function checkPricesInUpperHalves(uint256 a, uint256 b, uint96 size, uint256 flags) public pure {
        if (flags & size == 0) return;
        uint256 price = larger(uint128(a >> 128), uint128(b >> 128));
        require(price != 0);
        assert(size / price <= size);
    }

    function checkCappedValueFails(uint128 a, uint128 b, uint96 size, uint256 flags) public pure {
        if (flags & size == 0) return;
        uint256 price = larger(a < 1e20 ? a : 1e20, b);
        require(price != 0);
        assert(size / price * price == size);
    }

    function checkUint128Value(uint128 a, uint128 b, uint96 size, uint256 flags) public pure {
        if (flags & size == 0) return;
        uint256 price = largerUint128(a, b);
        require(price != 0);
        assert(size / price * price <= size);
    }

    // The order of two products or quotients requires a nonzero price as well.
    function checkValueAtLeastSize(uint128 a, uint128 b, uint96 size, uint256 flags) public pure {
        if (flags & size == 0) return;
        uint256 price = larger(a, b);
        require(price != 0);
        assert(size <= size * price);
    }

    function checkValueAtLeastSizeFails(uint128 a, uint128 b, uint96 size, uint256 flags) public pure {
        if (flags & size == 0) return;
        uint256 price = larger(a, b);
        assert(size <= size * price);
    }

    function checkSharesAtCap(uint128 a, uint128 b, uint128 cap, uint96 size, uint256 flags) public pure {
        if (flags & size == 0) return;
        uint256 price = larger(a, b);
        require(price != 0 && price <= cap);
        assert(size / cap <= size / price);
    }

    function checkRoundedUp(uint128 a, uint128 b, uint96 size, uint96 lot, uint256 flags) public pure {
        if (flags & size == 0) return;
        uint256 price = larger(a, b);
        require(price != 0);
        uint256 value = uint256(size) * lot;
        assert(value / price <= (value + price - 1) / price);
    }

    function checkNonzeroValue(uint96 a, uint96 b, uint96 c, uint96 d, uint256 flags) public pure {
        if (flags & a == 0) return;
        uint256 price = larger(a, b);
        uint256 size = larger(c, d);
        require(price != 0 && size != 0);
        assert(size * price != 0);
    }

    // The path requires a nonzero price only after it compares the value.
    function checkEarlierValue(uint128 a, uint128 b, uint96 size, uint256 flags) public pure {
        if (flags & size == 0) return;
        uint256 price = larger(a, b);
        bool atLeastSize = size * price >= size;
        require(price != 0);
        assert(atLeastSize);
    }

    // The path requires a nonzero price before it decides which price that is.
    function checkKnownChoice(uint96 a, uint96 b, uint256 kind, uint96 size, uint256 flags) public pure {
        if (flags & size == 0) return;
        uint256 price = b;
        if (kind != 0) price = a;
        require(price != 0);
        require(kind != 0);
        assert(size <= size * price);
    }

    // Only the third price can be zero, which decides the fee as well.
    function checkFeeOfZeroPrice(uint96 a, uint96 b, uint96 c, bool first, bool second, uint96 fee, uint96 size, uint256 flags) public pure {
        if (flags & size == 0) return;
        uint256 price = pick(first, a, pick(second, b, c));
        require(a != 0 && b != 0 && price == 0);
        assert(size * pick(first, 0, pick(second, 0, fee)) == uint256(size) * fee);
    }

    // The second price can be zero as well.
    function checkFeeOfZeroPriceFails(uint96 a, uint96 b, uint96 c, bool first, bool second, uint96 fee, uint96 size, uint256 flags) public pure {
        if (flags & size == 0) return;
        uint256 price = pick(first, a, pick(second, b, c));
        require(a != 0 && price == 0);
        assert(size * pick(first, 0, pick(second, 0, fee)) == uint256(size) * fee);
    }

    // Only the third flag can be set, which decides the fee as well.
    function checkFeeOfSetFlag(uint256 a, uint256 b, uint256 c, uint256 mask, bool first, bool second, uint96 fee, uint96 size) public pure {
        uint256 flag = pick(first, a & mask, pick(second, b & mask, c & mask));
        require(a & mask == 0 && b & mask == 0 && flag != 0);
        assert(size * pick(first, 0, pick(second, 0, fee)) == uint256(size) * fee);
    }

    // Both factors are larger, so the product is too, also for a price of zero.
    function checkLargerValue(uint128 a, uint128 b, uint128 c, uint96 size, uint96 more, uint256 flags) public pure {
        if (flags & size == 0) return;
        uint256 price = larger(a, b);
        require(c > price && more > size);
        assert(size * price < uint256(more) * c);
    }

    // Both prices can be zero, and then both products are.
    function checkLargerValueFails(uint128 a, uint128 b, uint128 c, uint96 size, uint96 more) public pure {
        uint256 price = larger(a, b);
        require(c >= price && more > size);
        assert(size * price < uint256(more) * c);
    }

    function checkLargerValueWraps(uint256 a, uint256 b, uint256 c, uint256 size, uint256 more) public pure {
        uint256 price = larger(a, b);
        require(c > price && more > size);
        unchecked {
            assert(size * price < more * c);
        }
    }

    // The path decides the first part of the condition, which leaves a negated comparison.
    function checkUnchangedPrice(uint96 a, uint96 b, uint96 size, uint128 balance, uint64 fee, uint256 flags) public pure {
        if (flags & size == 0) return;
        int256 total = int256(uint256(balance));
        int256 part = int256(uint256(fee));
        uint256 price = a;
        unchecked {
            if (part >= 0 && total - part > total) price = b;
        }
        assert(size * price <= uint256(size) * a);
    }

    // The difference can wrap.
    function checkUnchangedPriceWraps(uint96 a, uint96 b, uint96 size, int256 total, uint64 fee) public pure {
        int256 part = int256(uint256(fee));
        uint256 price = a;
        unchecked {
            if (part >= 0 && total - part > total) price = b;
        }
        assert(size * price <= uint256(size) * a);
    }

    // Only the two cases of a zero divisor decide this, not those of the larger price.
    function checkRawQuotient(uint8 a, uint8 b, uint8 size) public pure {
        if (larger(a, b) == 0) return;
        uint256 lot = uint256(size) * a;
        uint256 quotient;
        assembly {
            quotient := div(size, lot)
        }
        assert(quotient * lot <= size);
    }
}
"#,
    );

    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicLargerPrice", optimized);
        for signature in [
            "checkValue(uint128,uint128,uint96,uint256)",
            "checkShares(uint128,uint128,uint96,uint256)",
            "checkCappedPrice(uint128,uint128,uint96,uint256)",
            "checkCappedValue(uint128,uint128,uint96,uint256)",
            "checkPositiveCappedValue(uint128,uint128,uint96,uint256)",
            "checkUint128Value(uint128,uint128,uint96,uint256)",
            "checkValueAtLeastSize(uint128,uint128,uint96,uint256)",
            "checkSharesAtCap(uint128,uint128,uint128,uint96,uint256)",
            "checkRoundedUp(uint128,uint128,uint96,uint96,uint256)",
            "checkNonzeroValue(uint96,uint96,uint96,uint96,uint256)",
            "checkEarlierValue(uint128,uint128,uint96,uint256)",
            "checkKnownChoice(uint96,uint96,uint256,uint96,uint256)",
            "checkFeeOfZeroPrice(uint96,uint96,uint96,bool,bool,uint96,uint96,uint256)",
            "checkFeeOfSetFlag(uint256,uint256,uint256,uint256,bool,bool,uint96,uint96)",
            "checkLargerValue(uint128,uint128,uint128,uint96,uint96,uint256)",
            "checkUnchangedPrice(uint96,uint96,uint96,uint128,uint64,uint256)",
            "checkPricesInUpperHalves(uint256,uint256,uint96,uint256)",
            "checkRawQuotient(uint8,uint8,uint8)",
        ] {
            assert_pass_without_smt(&output, signature, optimized);
        }
        for signature in [
            "checkValueFails(uint128,uint128,uint96,uint256)",
            "checkCappedValueFails(uint128,uint128,uint96,uint256)",
            "checkValueAtLeastSizeFails(uint128,uint128,uint96,uint256)",
            "checkFeeOfZeroPriceFails(uint96,uint96,uint96,bool,bool,uint96,uint96,uint256)",
            "checkLargerValueFails(uint128,uint128,uint128,uint96,uint96)",
            "checkLargerValueWraps(uint256,uint256,uint256,uint256,uint256)",
            "checkUnchangedPriceWraps(uint96,uint96,uint96,int256,uint64)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// The bits of a word bound its value after a shift to the right, also without a mask or after one
// that changes nothing, so a product of such values does not overflow. The solver did not decide
// these divisions in time.
#[forgetest_init]
fn symbolic_shifted_words_are_bounded_without_smt(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicShiftedProducts.t.sol",
        r#"
contract SymbolicShiftedProducts {
    function checkUpperHalf(uint256 word, uint128 factor, uint256 flags) public pure {
        if (word & flags == 0) return;
        uint256 product = (word >> 128) * factor;
        assert(factor == 0 || product / factor == word >> 128);
    }

    // The factor has 129 bits.
    function checkUpperHalfFails(uint256 word, uint128 factor, uint256 flags) public pure {
        if (word & flags == 0) return;
        unchecked {
            uint256 product = (word >> 127) * factor;
            assert(factor == 0 || product / factor == word >> 127);
        }
    }

    function checkCommonBits(uint256 word, uint256 other, uint128 factor, uint256 flags)
        public
        pure
    {
        if (word & flags == 0) return;
        uint256 common = uint128(word >> 128) & uint128(other >> 128);
        uint256 product = common * factor;
        assert(factor == 0 || product / factor == common);
    }

    function checkSibling(uint256 word, uint128 factor, uint256 flags) public pure {
        if (word & flags == 0) return;
        uint256 sibling = uint128(word >> 128) ^ 1;
        uint256 product = sibling * factor;
        assert(factor == 0 || product / factor == sibling);
    }
}
"#,
    );

    let output = forge_stdout(&mut cmd, symbolic_contract_json("SymbolicShiftedProducts"), false);
    assert_pass_without_smt(&output, "checkUpperHalf(uint256,uint128,uint256)", false);
    assert_pass_without_smt(&output, "checkCommonBits(uint256,uint256,uint128,uint256)", false);
    assert_pass_without_smt(&output, "checkSibling(uint256,uint128,uint256)", false);
    assert_confirmed_counterexample(&output, "checkUpperHalfFails(uint256,uint128,uint256)", false);
}

// The solver declares an argument of 32 bits with 32 bits. As a word of 256 bits whose upper bits
// a separate assertion clears, bitwise operators on its product did not finish.
#[forgetest_init]
fn symbolic_products_of_narrow_arguments_finish(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicNarrowProducts.t.sol",
        r#"
contract SymbolicNarrowProducts {
    function checkBits(uint256 word, uint32 factor) public pure {
        uint256 product = uint256(uint32(word)) * factor;
        uint256 other = uint32(word);
        assert((product | other) >= product && (product & other) <= product);
        assert((product ^ other) <= (product | other));
    }

    function checkBitsOfSelector(uint256 word, bytes4 factor) public pure {
        checkBits(word, uint32(factor));
    }

    function checkBitsFails(uint256 word, uint32 factor) public pure {
        uint256 product = uint256(uint32(word)) * factor;
        assert(product & 0xffff != 0xbeef || product >> 32 != 0x1234567);
    }
}
"#,
    );
    prj.update_config(|config| config.symbolic.timeout = Some(10));

    let output = forge_stdout(&mut cmd, symbolic_contract_json("SymbolicNarrowProducts"), false);
    assert_pass(&output, "checkBits(uint256,uint32)", false);
    assert_pass(&output, "checkBitsOfSelector(uint256,bytes4)", false);
    assert_confirmed_counterexample(&output, "checkBitsFails(uint256,uint32)", false);
}

// A `bytes32` argument is one word for the solver, like a `uint256`, so both versions of a role
// registry need the same queries. A counterexample shows the bytes left-aligned.
#[forgetest_init]
fn symbolic_fixed_bytes_arguments_are_words(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicFixedBytesArguments.t.sol",
        r#"
contract SymbolicFixedBytesArguments {
    mapping(bytes32 => mapping(address => bool)) hasRole;
    mapping(uint256 => mapping(address => bool)) hasRoleId;

    function checkRoles(bytes32 a, bytes32 b, address user) public {
        require(a != b);
        hasRole[a][user] = true;
        hasRole[b][user] = false;
        assert(hasRole[a][user] && !hasRole[b][user]);
    }

    function checkRoleIds(uint256 a, uint256 b, address user) public {
        require(a != b);
        hasRoleId[a][user] = true;
        hasRoleId[b][user] = false;
        assert(hasRoleId[a][user] && !hasRoleId[b][user]);
    }

    function checkSelector(bytes4 selector, bytes32 word) public pure {
        assert(selector != 0x12345678 || word[31] != 0x07 || bytes31(word) != bytes31(uint248(9)));
    }

    function checkProduct(bytes32 word) public pure {
        unchecked {
            assert((uint256(word) >> 128) * uint128(uint256(word)) != 0x1fffffffffffffffb);
        }
    }

    function checkPackedFee(bytes32 fees, uint128 amount, uint256 flags) public pure {
        if (uint256(fees) & flags == 0) return;
        uint256 total = (uint256(fees) >> 128) * amount;
        assert(amount == 0 || total / amount == uint256(fees) >> 128);
    }
}
"#,
    );

    let output =
        forge_stdout(&mut cmd, symbolic_contract_json("SymbolicFixedBytesArguments"), false);
    assert_pass_without_smt(&output, "checkPackedFee(bytes32,uint128,uint256)", false);
    let roles = json_test_result(&output, "checkRoles(bytes32,bytes32,address)");
    let role_ids = json_test_result(&output, "checkRoleIds(uint256,uint256,address)");
    for result in [&roles, &role_ids] {
        assert_eq!(result["symbolic"]["status"], "pass", "{result}");
    }
    for key in ["solver_queries", "smt_queries", "sat_queries"] {
        assert_eq!(
            roles["symbolic"]["solver"]["stats"][key], role_ids["symbolic"]["solver"]["stats"][key],
            "{key}: {roles} {role_ids}"
        );
    }
    let result = json_test_result(&output, "checkSelector(bytes4,bytes32)");
    assert_eq!(result["symbolic"]["status"], "fail_counterexample", "{result}");
    assert_eq!(result["symbolic"]["replay"]["status"], "confirmed", "{result}");
    assert_eq!(
        read_artifact(&result["symbolic"])["calls"][0]["args"],
        "0x12345678, 0x0000000000000000000000000000000000000000000000000000000000000907"
    );
    let result = json_test_result(&output, "checkProduct(bytes32)");
    assert_eq!(result["symbolic"]["replay"]["status"], "confirmed", "{result}");
}

// A left-aligned value compares with a constant like the value itself, without a query.
#[forgetest_init]
fn symbolic_shifted_words_compare_without_smt(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicShiftedWords.t.sol",
        r#"
contract SymbolicShiftedWords {
    function checkSelector(bytes4 id) public pure {
        if (id == 0x01ffc9a7 || id == 0x80ac58cd) {
            assert(id != 0xffffffff);
        } else {
            assert(id != 0x01ffc9a7);
        }
    }

    function checkSelectorFails(bytes4 id) public pure {
        assert(id != 0x01ffc9a7);
    }

    // The low bits of a shifted word are zero.
    function checkLowBit(uint256 x) public pure {
        assert(x << 224 != (0x01ffc9a7 << 224) + 1);
    }

    // The shift drops the high bits.
    function checkHighBits(uint256 x) public pure {
        if (x << 224 == 0x01ffc9a7 << 224) {
            assert(uint32(x) == 0x01ffc9a7);
        }
    }

    function checkHighBitsFails(uint256 x) public pure {
        if (x << 224 == 0x01ffc9a7 << 224) {
            assert(x == 0x01ffc9a7);
        }
    }
}
"#,
    );

    cmd.args(symbolic_contract("SymbolicShiftedWords"))
        .assert_with(&[
            ("[SENDER]", r"(?:sender=|addr=(?:\[[^\]]+\])?)0x[0-9a-fA-F]{40}"),
            ("[CALLDATA]", r"calldata=0x[0-9a-fA-F]+"),
            ("[ARGS]", r"args=\[(?:[^\[\]]|\[[^\]]*\])*\]"),
        ])
        .failure()
        .stdout_eq(str![[r#"
...
Ran 5 tests for test/SymbolicShiftedWords.t.sol:SymbolicShiftedWords
[PASS] checkHighBits(uint256) ([..] smt: 0, [..])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkHighBitsFails(uint256) ([..] smt: 0, [..])
[PASS] checkLowBit(uint256) ([..] smt: 0, [..])
[PASS] checkSelector(bytes4) ([..] smt: 0, [..])
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkSelectorFails(bytes4) ([..] smt: 0, [..])
Suite result: FAILED. 3 passed; 2 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Each config word packs a pinned address beside a field the quote reads. A local witness for a
// checked product's branch must keep the pinned address while it varies the rest of the word, or
// the branch goes to a solver that times out on 256-bit products. A zero
// amount quotes `0 / 10 ** decimals * factorBps / 10_000`, which must fold to zero without a
// query: the power of ten is never zero and `0 / x` is zero.
#[forgetest_init]
fn symbolic_finds_witnesses_beside_pinned_packed_fields(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicPinnedPackedFields.t.sol",
        r#"
import "forge-std/Test.sol";

contract PackedQuoter {
    struct Asset {
        address token;
        uint8 decimals;
    }

    struct Terms {
        address feed;
        bool active;
    }

    Asset public asset;
    Terms public terms;
    uint256 public price;
    uint256 public factorBps;
    bool public stale;

    function quote(uint256 amount) external view returns (uint256 value, bool isStale) {
        require(terms.active, "inactive");
        uint256 decimals = asset.decimals;
        require(decimals <= 77, "decimals");
        uint256 unit;
        unchecked {
            unit = 10 ** decimals;
        }
        value = amount * price / unit;
        value = value * factorBps / 10_000;
        isStale = stale;
    }
}

contract SymbolicPinnedPackedFields is Test {
    PackedQuoter internal quoter;

    function setUp() public {
        quoter = new PackedQuoter();
        vm.setArbitraryStorage(address(quoter));
    }

    function _quote(uint256 amount) internal view returns (uint256 value, bool isStale) {
        (address token,) = quoter.asset();
        (address feed,) = quoter.terms();
        vm.assume(token == address(0x1111) && feed == address(0x2222));
        (bool ok, bytes memory data) =
            address(quoter).staticcall(abi.encodeCall(quoter.quote, (amount)));
        vm.assume(ok);
        (value, isStale) = abi.decode(data, (uint256, bool));
    }

    function checkReportsStaleness(uint256 amount) external view {
        (, bool isStale) = _quote(amount);
        assert(isStale == quoter.stale());
    }

    function checkNeverStale(uint256 amount) external view {
        (, bool isStale) = _quote(amount);
        assert(!isStale);
    }

    function checkZeroAmountQuotesZero() external view {
        (uint256 value,) = _quote(0);
        assert(value == 0);
    }
}
"#,
    );

    let output =
        forge_stdout(&mut cmd, symbolic_contract_json("SymbolicPinnedPackedFields"), false);
    let staleness = json_test_result(&output, "checkReportsStaleness(uint256)");
    assert_eq!(staleness["symbolic"]["status"], "pass");

    let never_stale = json_test_result(&output, "checkNeverStale(uint256)");
    assert_eq!(never_stale["symbolic"]["status"], "fail_counterexample");
    assert_eq!(never_stale["symbolic"]["replay"]["status"], "confirmed");

    let zero = json_test_result(&output, "checkZeroAmountQuotesZero()");
    assert_eq!(zero["symbolic"]["status"], "pass");
    assert_eq!(zero["symbolic"]["solver"]["stats"]["smt_queries"], 0);
}

#[forgetest_init]
fn symbolic_preserves_whole_query_witnesses(prj: _, cmd: _) {
    prj.add_test(
        "WholeQueryWitnesses.t.sol",
        r#"
contract WholeQueryWitnesses {
    /// forge-config: default.symbolic.max_solver_queries = 8
    function checkArrayBounds(uint8[32] calldata values) external pure {
        assert(uint256(values[0]) < 256);
    }

    function checkHash(uint256 x, uint256 y) external pure {
        // The literal is keccak256(abi.encode(uint256(1))). Its preimage is unknown to the solver.
        bytes32 digest = 0xb10e2d527612073b26eecdfd717e6a320cf44b4afac2b0732d9fcbe2b7fa0cf6;
        if (y != 0 && keccak256(abi.encode(x)) == digest) assert(false);
    }
}
"#,
    );

    let output = forge_stdout(&mut cmd, symbolic_contract_json("WholeQueryWitnesses"), false);
    let bounds = json_test_result(&output, "checkArrayBounds(uint8[32])");
    assert_eq!(bounds["symbolic"]["status"], "pass");
    assert_eq!(bounds["symbolic"]["solver"]["stats"]["smt_queries"], 0);

    let hash = json_test_result(&output, "checkHash(uint256,uint256)");
    assert_eq!(hash["symbolic"]["status"], "fail_counterexample");
    assert_eq!(hash["symbolic"]["replay"]["status"], "confirmed");
}

// An asserted `start < end` bounds the span `end - start` of two full-width words to at least one,
// so dividing by it neither reverts nor rounds the wrong way. Uniswap's TreasuryVester first claim
// stays within the vesting amount, a cumulative-price TWAP stays above its floor, and a per-second
// rate stays under its cap. A non-strict order, an order on another minuend or subtrahend, and one
// span of slack in the floor all fail.
#[forgetest_init]
fn symbolic_proves_ordered_word_span(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicOrderedSpan.t.sol",
        r#"
contract SymbolicOrderedSpan {
    function checkVestedBelowTotal(uint256 total, uint256 start, uint256 end, uint256 t)
        public
        pure
    {
        require(start < end && start <= t && t < end);
        uint256 vested = total * (t - start) / (end - start);
        assert(vested <= total);
    }

    function checkTwapFloor(uint256 t1, uint256 t2, uint256 c1, uint256 c2, uint256 m)
        public
        pure
    {
        require(t2 > t1 && c2 >= c1);
        require(m * (t2 - t1) <= c2 - c1);
        assert((c2 - c1) / (t2 - t1) >= m);
    }

    function checkRateCap(uint256 amount, uint256 cap, uint256 start, uint256 end) public pure {
        require(start < end);
        require(amount <= cap * (end - start));
        assert(amount / (end - start) <= cap);
    }

    function checkNonStrictSpan(uint256 start, uint256 end) public pure {
        require(start <= end);
        assert(end - start >= 1);
    }

    function checkOtherMinuend(uint256 start, uint256 end, uint256 other) public pure {
        require(start < end);
        assert(other - start >= 1);
    }

    function checkOtherSubtrahend(uint256 start, uint256 end, uint256 other) public pure {
        require(start < end);
        assert(end - other >= 1);
    }

    function checkTwapFloorSlack(uint256 t1, uint256 t2, uint256 c1, uint256 c2, uint256 m)
        public
        pure
    {
        require(t2 > t1 && c2 >= c1);
        require(m * (t2 - t1) <= c2 - c1 + (t2 - t1));
        assert((c2 - c1) / (t2 - t1) >= m);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicOrderedSpan", optimized);
        for signature in [
            "checkVestedBelowTotal(uint256,uint256,uint256,uint256)",
            "checkTwapFloor(uint256,uint256,uint256,uint256,uint256)",
            "checkRateCap(uint256,uint256,uint256,uint256)",
        ] {
            assert_pass_without_smt(&output, signature, optimized);
        }
        for signature in [
            "checkNonStrictSpan(uint256,uint256)",
            "checkOtherMinuend(uint256,uint256,uint256)",
            "checkOtherSubtrahend(uint256,uint256,uint256)",
            "checkTwapFloorSlack(uint256,uint256,uint256,uint256,uint256)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// Uniswap's `TreasuryVester` pays later claims as `amount * (t - last) / (end - begin)` with
// `begin <= last <= t < end`. The elapsed time since the last claim fits in the vesting span, so
// the claim is at most `amount` without the solver. Dropping `begin <= last` or `t < end` yields a
// counterexample.
#[forgetest_init]
fn symbolic_proves_later_vesting_claim(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicLaterVestingClaim.t.sol",
        r#"
contract SymbolicLaterVestingClaim {
    function checkLaterClaim(uint128 amount, uint64 begin, uint64 end, uint64 last, uint64 t)
        public
        pure
    {
        require(begin < end && begin <= last && last <= t && t < end);
        assert(uint256(amount) * (t - last) / (end - begin) <= amount);
    }

    function checkClaimBeforeBegin(uint128 amount, uint64 begin, uint64 end, uint64 last, uint64 t)
        public
        pure
    {
        require(begin < end && last <= t && t < end);
        assert(uint256(amount) * (t - last) / (end - begin) <= amount);
    }

    function checkClaimAfterEnd(uint128 amount, uint64 begin, uint64 end, uint64 last, uint64 t)
        public
        pure
    {
        require(begin < end && begin <= last && last <= t);
        assert(uint256(amount) * (t - last) / (end - begin) <= amount);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output =
            failing_contract_output(&prj, &mut cmd, "SymbolicLaterVestingClaim", optimized);
        assert_pass_without_smt(
            &output,
            "checkLaterClaim(uint128,uint64,uint64,uint64,uint64)",
            optimized,
        );
        for signature in [
            "checkClaimBeforeBegin(uint128,uint64,uint64,uint64,uint64)",
            "checkClaimAfterEnd(uint128,uint64,uint64,uint64,uint64)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// Synthetix's `StakingRewards.notifyRewardAmount` carries `(periodFinish - now) * rewardRate` into
// the next period. A period that ends at most `duration` after now leaves at most
// `duration * rewardRate`, without timing out. A period one second longer, a period measured from
// another start, a bound on another finish, and a wrapped remaining time all fail, with or without
// the rate. An EIP-1559 base fee with elasticity 2 grows by
// `baseFee * (gasUsed - target) / target / 8` before the 1 wei minimum `max(delta, 1)` applies, and
// that raw delta is at most `baseFee / 8` once `gasUsed <= 2 * target`: the excess is at most the
// target, and shifting both sides right by three keeps their order, also without the solver. Gas
// above twice the target fails, and so do an excess over another floor, a doubled other value, a
// quadrupled target, and quotients shifted by different amounts.
#[forgetest_init]
fn symbolic_proves_reward_period_leftover(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicRewardPeriodLeftover.t.sol",
        r#"
contract SymbolicRewardPeriodLeftover {
    function checkLeftover(uint64 periodFinish, uint64 time, uint128 rate, uint64 duration)
        public
        pure
    {
        require(time < periodFinish && uint256(periodFinish) <= uint256(time) + duration);
        assert((uint256(periodFinish) - time) * rate <= uint256(duration) * rate);
    }

    function checkLongerPeriod(uint64 periodFinish, uint64 time, uint128 rate, uint64 duration)
        public
        pure
    {
        require(
            time < periodFinish
                && uint256(periodFinish) <= uint256(time) + (uint256(duration) + 1)
        );
        assert((uint256(periodFinish) - time) * rate <= uint256(duration) * rate);
    }

    function checkOtherStart(
        uint64 periodFinish,
        uint64 time,
        uint64 start,
        uint128 rate,
        uint64 duration
    ) public pure {
        require(time < periodFinish && uint256(periodFinish) <= uint256(start) + duration);
        assert((uint256(periodFinish) - time) * rate <= uint256(duration) * rate);
    }

    function checkOtherFinish(
        uint64 periodFinish,
        uint64 time,
        uint64 other,
        uint128 rate,
        uint64 duration
    ) public pure {
        require(time < periodFinish && uint256(other) <= uint256(time) + duration);
        assert((uint256(periodFinish) - time) * rate <= uint256(duration) * rate);
    }

    function checkWrappedTime(uint64 periodFinish, uint64 time, uint64 duration) public pure {
        require(uint256(periodFinish) <= uint256(time) + duration);
        uint256 remaining;
        unchecked {
            remaining = uint256(periodFinish) - time;
        }
        assert(remaining <= duration);
    }

    function checkWrappedRemaining(uint64 periodFinish, uint64 time, uint128 rate, uint64 duration)
        public
        pure
    {
        require(uint256(periodFinish) <= uint256(time) + duration);
        uint256 remaining;
        unchecked {
            remaining = uint256(periodFinish) - time;
        }
        assert(remaining * rate <= uint256(duration) * rate);
    }

    function checkBaseFeeStep(uint128 baseFee, uint64 gasUsed, uint64 target) public pure {
        require(target != 0 && gasUsed > target && gasUsed <= 2 * uint256(target));
        uint256 delta = uint256(baseFee) * (gasUsed - target) / target / 8;
        assert(baseFee + delta <= uint256(baseFee) + baseFee / 8);
    }

    function checkAboveElasticity(uint128 baseFee, uint64 gasUsed, uint64 target) public pure {
        require(target != 0 && gasUsed > target && gasUsed <= 2 * uint256(target) + 1);
        uint256 delta = uint256(baseFee) * (gasUsed - target) / target / 8;
        assert(baseFee + delta <= uint256(baseFee) + baseFee / 8);
    }

    function checkOtherFloor(uint64 gasUsed, uint64 target, uint64 floor) public pure {
        require(gasUsed <= 2 * uint256(target) && floor <= gasUsed);
        assert(gasUsed - floor <= target);
    }

    function checkOtherDoubled(uint64 gasUsed, uint64 target, uint64 other) public pure {
        require(gasUsed <= 2 * uint256(other) && target <= gasUsed);
        assert(gasUsed - target <= target);
    }

    function checkQuadrupledTarget(uint64 gasUsed, uint64 target) public pure {
        require(gasUsed <= 4 * uint256(target) && target <= gasUsed);
        assert(gasUsed - target <= target);
    }

    function checkMixedShifts(uint64 x, uint64 y) public pure {
        require(x <= y);
        assert(x / 2 <= y / 8);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output =
            failing_contract_output(&prj, &mut cmd, "SymbolicRewardPeriodLeftover", optimized);
        assert_pass(&output, "checkLeftover(uint64,uint64,uint128,uint64)", optimized);
        assert_pass_without_smt(&output, "checkBaseFeeStep(uint128,uint64,uint64)", optimized);
        for signature in [
            "checkLongerPeriod(uint64,uint64,uint128,uint64)",
            "checkOtherStart(uint64,uint64,uint64,uint128,uint64)",
            "checkOtherFinish(uint64,uint64,uint64,uint128,uint64)",
            "checkWrappedRemaining(uint64,uint64,uint128,uint64)",
            "checkWrappedTime(uint64,uint64,uint64)",
            "checkAboveElasticity(uint128,uint64,uint64)",
            "checkOtherFloor(uint64,uint64,uint64)",
            "checkOtherDoubled(uint64,uint64,uint64)",
            "checkQuadrupledTarget(uint64,uint64)",
            "checkMixedShifts(uint64,uint64)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// Uniswap V2's `UniswapV2Router02._addLiquidity` quotes `amountBOptimal = a * rB / rA` and, when
// that exceeds the desired B, quotes `amountAOptimal = b * rA / rB` and asserts it fits the desired
// A. The two strict quotient facts contradict for nonzero reserves, even if the products wrap, so
// the router's assert holds without the solver. Asserting the second quote without the first fails,
// and so do quoting with a mismatched reserve and bounding the quote by an unrelated value.
#[forgetest_init]
fn symbolic_proves_crossed_liquidity_quotes(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCrossedLiquidityQuotes.t.sol",
        r#"
contract SymbolicCrossedLiquidityQuotes {
    function checkAddLiquidity(uint112 aDesired, uint112 bDesired, uint112 rA, uint112 rB)
        public
        pure
    {
        require(rA != 0 && rB != 0);
        uint256 bOptimal = uint256(aDesired) * rB / rA;
        if (bOptimal > bDesired) {
            uint256 aOptimal = uint256(bDesired) * rA / rB;
            assert(aOptimal <= aDesired);
        }
    }

    function checkWrappingQuotes(uint256 aDesired, uint256 bDesired, uint256 rA, uint256 rB)
        public
        pure
    {
        require(rA != 0 && rB != 0);
        unchecked {
            if (aDesired * rB / rA > bDesired) {
                assert(bDesired * rA / rB <= aDesired);
            }
        }
    }

    function checkWithoutFirstQuote(uint112 aDesired, uint112 bDesired, uint112 rA, uint112 rB)
        public
        pure
    {
        require(rA != 0 && rB != 0);
        assert(uint256(bDesired) * rA / rB <= aDesired);
    }

    function checkMismatchedReserve(
        uint112 aDesired,
        uint112 bDesired,
        uint112 rA,
        uint112 rB,
        uint112 rC
    ) public pure {
        require(rA != 0 && rB != 0 && rC != 0);
        uint256 bOptimal = uint256(aDesired) * rB / rA;
        if (bOptimal > bDesired) {
            uint256 aOptimal = uint256(bDesired) * rC / rB;
            assert(aOptimal <= aDesired);
        }
    }

    function checkUnrelatedBound(
        uint112 aDesired,
        uint112 bDesired,
        uint112 rA,
        uint112 rB,
        uint112 limit
    ) public pure {
        require(rA != 0 && rB != 0);
        uint256 bOptimal = uint256(aDesired) * rB / rA;
        if (bOptimal > bDesired) {
            uint256 aOptimal = uint256(bDesired) * rA / rB;
            assert(aOptimal <= limit);
        }
    }
}
"#,
    );
    for optimized in [false, true] {
        let output =
            failing_contract_output(&prj, &mut cmd, "SymbolicCrossedLiquidityQuotes", optimized);
        for signature in [
            "checkAddLiquidity(uint112,uint112,uint112,uint112)",
            "checkWrappingQuotes(uint256,uint256,uint256,uint256)",
        ] {
            assert_pass_without_smt(&output, signature, optimized);
        }
        for signature in [
            "checkWithoutFirstQuote(uint112,uint112,uint112,uint112)",
            "checkMismatchedReserve(uint112,uint112,uint112,uint112,uint112)",
            "checkUnrelatedBound(uint112,uint112,uint112,uint112,uint112)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// Morpho Blue's `_accrueInterest` adds the interest to the total supply and then converts the fee
// `interest * fee / WAD` against `totalSupplyAssets - feeAmount`. With `fee <= MAX_FEE` the fee is
// at most the interest, so that base is at least the old total without the solver. A fee above
// `WAD` fails, and so do a fee taken from other interest than was added, a wrapped total, a strict
// bound that zero interest breaks, and the same bound against the interest instead of the old
// total. A comparison of an addend with such a difference must not supply the bound that decides
// it. Morpho also packs `totalSupplyAssets` with `totalSupplyShares` in one slot, so reading the
// accrued total back masks a word that already holds masked halves. Nested disjoint constant masks
// fold to zero and a mask that keeps every bit of an inner one drops away, so the packed bound is
// decided without the solver too, while partially overlapping masks, which neither fold to zero nor
// drop the outer mask, and a wrapping increase of the packed field fail.
#[forgetest_init]
fn symbolic_proves_fee_from_accrued_interest(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicFeeFromAccruedInterest.t.sol",
        r#"
contract SymbolicFeeFromAccruedInterest {
    struct Market {
        uint128 totalSupplyAssets;
        uint128 totalSupplyShares;
    }

    Market internal market;

    function checkPackedFeeBase(uint128 assets, uint128 shares, uint128 interest, uint64 fee) public {
        require(fee <= 0.25e18);
        market.totalSupplyAssets = assets;
        market.totalSupplyShares = shares;
        market.totalSupplyAssets += interest;
        uint256 feeAmount = uint256(interest) * fee / 1e18;
        assert(market.totalSupplyAssets - feeAmount >= assets);
    }

    function checkNestedMasks(uint256 value) public pure {
        uint256 disjoint;
        uint256 wider;
        uint256 inner;
        assembly {
            disjoint := and(and(value, 0xff00), 0x00ff)
            wider := and(and(value, 0x0f00), 0xff00)
            inner := and(value, 0x0f00)
        }
        assert(disjoint == 0 && wider == inner);
    }

    function checkOverlappingMasks(uint256 value) public pure {
        uint256 overlap;
        assembly {
            overlap := and(and(value, 0xff00), 0x0ff0)
        }
        assert(overlap == 0 || overlap == value & 0xff00);
    }

    function checkWrappingPackedAccrue(uint128 assets, uint128 shares, uint128 interest) public {
        market.totalSupplyAssets = assets;
        market.totalSupplyShares = shares;
        unchecked {
            market.totalSupplyAssets += interest;
        }
        assert(market.totalSupplyAssets >= assets);
    }

    function checkFeeBase(uint128 totalSupplyAssets, uint128 interest, uint64 fee) public pure {
        require(fee <= 0.25e18);
        uint256 total = uint256(totalSupplyAssets) + interest;
        uint256 feeAmount = uint256(interest) * fee / 1e18;
        assert(total - feeAmount >= totalSupplyAssets);
    }

    function checkFeeAboveWad(uint128 totalSupplyAssets, uint128 interest, uint64 fee) public pure {
        require(fee <= 1e18 + 1);
        uint256 total = uint256(totalSupplyAssets) + interest;
        uint256 feeAmount = uint256(interest) * fee / 1e18;
        assert(total - feeAmount >= totalSupplyAssets);
    }

    function checkSelfBoundedAddend(uint256 c, uint256 y, uint256 p) public pure {
        require(c <= 100 && p <= c);
        uint256 d;
        unchecked {
            d = (c + y) - p;
        }
        require(d <= 100);
        require(y <= d);
        assert(y <= 100);
    }

    function checkWrappedTotal(uint256 totalSupplyAssets, uint128 interest, uint64 fee) public pure {
        require(fee <= 0.25e18);
        uint256 total;
        unchecked {
            total = totalSupplyAssets + interest;
        }
        uint256 feeAmount = uint256(interest) * fee / 1e18;
        require(feeAmount <= total);
        assert(total - feeAmount >= totalSupplyAssets);
    }

    function checkFeeFromOtherInterest(
        uint128 totalSupplyAssets,
        uint128 interest,
        uint128 other,
        uint64 fee
    ) public pure {
        require(fee <= 0.25e18);
        uint256 total = uint256(totalSupplyAssets) + interest;
        uint256 feeAmount = uint256(other) * fee / 1e18;
        require(feeAmount <= total);
        assert(total - feeAmount >= totalSupplyAssets);
    }

    function checkFeeBaseStrict(uint128 totalSupplyAssets, uint128 interest, uint64 fee) public pure {
        require(fee <= 0.25e18);
        uint256 total = uint256(totalSupplyAssets) + interest;
        uint256 feeAmount = uint256(interest) * fee / 1e18;
        assert(total - feeAmount > totalSupplyAssets);
    }

    function checkFeeBaseAgainstInterest(uint128 totalSupplyAssets, uint128 interest, uint64 fee)
        public
        pure
    {
        require(fee <= 0.25e18);
        uint256 total = uint256(totalSupplyAssets) + interest;
        uint256 feeAmount = uint256(interest) * fee / 1e18;
        assert(total - feeAmount >= interest);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output =
            failing_contract_output(&prj, &mut cmd, "SymbolicFeeFromAccruedInterest", optimized);
        for signature in [
            "checkFeeBase(uint128,uint128,uint64)",
            "checkNestedMasks(uint256)",
            "checkPackedFeeBase(uint128,uint128,uint128,uint64)",
        ] {
            assert_pass_without_smt(&output, signature, optimized);
        }
        assert_pass(&output, "checkSelfBoundedAddend(uint256,uint256,uint256)", optimized);
        for signature in [
            "checkFeeAboveWad(uint128,uint128,uint64)",
            "checkFeeBaseAgainstInterest(uint128,uint128,uint64)",
            "checkFeeBaseStrict(uint128,uint128,uint64)",
            "checkFeeFromOtherInterest(uint128,uint128,uint128,uint64)",
            "checkOverlappingMasks(uint256)",
            "checkWrappedTotal(uint256,uint128,uint64)",
            "checkWrappingPackedAccrue(uint128,uint128,uint128)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// A loop that strips trailing decimal zeros branches on `x / 10^k`, and the witnesses of a later
// iteration are multiples of `10^k` next to the bound scaled by `10^k`. The single-variable
// fallback finds them without SMT queries. Both loop forms prove that the exponent stays bounded,
// and a bound that is one too tight fails at the deepest iteration, also when the bound scaled by
// `10^k` overflows, and so does an exponent in the middle.
#[forgetest_init]
fn symbolic_solves_trailing_zeros_loop(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicTrailingZeros.t.sol",
        r#"
contract SymbolicTrailingZeros {
    function stripZeros(uint256 value, uint256 bits) internal pure returns (uint256 significand, uint256 exponent) {
        significand = value;
        while (significand > (1 << bits) - 1) {
            require(significand % 10 == 0, "inexact");
            significand /= 10;
            exponent++;
        }
    }

    function stripZerosShift(uint256 value) internal pure returns (uint256 significand, uint256 exponent) {
        significand = value;
        while (significand >> 16 != 0) {
            require(significand % 10 == 0, "inexact");
            significand /= 10;
            exponent++;
        }
    }

    // 2**128 < 65536 * 10**34, so at most 34 iterations run.
    function checkExponentBound(uint128 value) public pure {
        (, uint256 exponent) = stripZeros(value, 16);
        assert(exponent <= 34);
    }

    function checkExponentBoundShift(uint128 value) public pure {
        (, uint256 exponent) = stripZerosShift(value);
        assert(exponent <= 34);
    }

    // 2**256 < 2**128 * 10**39, so at most 39 iterations run.
    function checkWideExponentBound(uint256 value) public pure {
        (, uint256 exponent) = stripZeros(value, 128);
        assert(exponent <= 39);
    }

    // 6554 * 10**34 < 2**128 takes 34 iterations.
    function checkExponentTooTight(uint128 value) public pure {
        (, uint256 exponent) = stripZeros(value, 16);
        assert(exponent < 34);
    }

    function checkExponentSkipsMiddle(uint128 value) public pure {
        (, uint256 exponent) = stripZerosShift(value);
        assert(exponent != 20);
    }

    // (2**128 / 10 + 1) * 10**39 < 2**256 takes 39 iterations.
    function checkWideExponentTooTight(uint256 value) public pure {
        (, uint256 exponent) = stripZeros(value, 128);
        assert(exponent < 39);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicTrailingZeros", optimized);
        for signature in [
            "checkExponentBound(uint128)",
            "checkExponentBoundShift(uint128)",
            "checkWideExponentBound(uint256)",
        ] {
            assert_pass_without_smt(&output, signature, optimized);
        }
        for signature in [
            "checkExponentSkipsMiddle(uint128)",
            "checkExponentTooTight(uint128)",
            "checkWideExponentTooTight(uint256)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// Liquity's `StabilityPool._computeRewardsPerUnitStaked` carries the rounding error
// `numerator - perUnit * totalDeposits` with `perUnit = numerator / totalDeposits`. That error is
// the remainder `numerator % totalDeposits`, so it stays below the deposits without the solver. A
// bound one lower fails, and so does the error against a different divisor or dividend.
#[forgetest_init]
fn symbolic_proves_division_remainder_error(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicDivisionRemainderError.t.sol",
        r#"
contract SymbolicDivisionRemainderError {
    function checkCollError(uint128 coll, uint128 lastErr, uint128 totalDeposits) public pure {
        require(totalDeposits != 0 && lastErr < totalDeposits);
        uint256 numerator = uint256(coll) * 1e18 + lastErr;
        uint256 perUnit = numerator / totalDeposits;
        assert(numerator - perUnit * totalDeposits < totalDeposits);
    }

    function checkCollErrorStrict(uint128 coll, uint128 lastErr, uint128 totalDeposits)
        public
        pure
    {
        require(totalDeposits != 0 && lastErr < totalDeposits);
        uint256 numerator = uint256(coll) * 1e18 + lastErr;
        uint256 perUnit = numerator / totalDeposits;
        assert(numerator - perUnit * totalDeposits + 1 < totalDeposits);
    }

    function checkOtherDivisor(uint128 coll, uint128 totalDeposits, uint128 other) public pure {
        require(totalDeposits != 0 && other != 0);
        uint256 numerator = uint256(coll) * 1e18;
        uint256 perUnit = numerator / other;
        assert(numerator - perUnit * totalDeposits < totalDeposits);
    }

    function checkOtherDividend(uint128 x, uint128 y, uint128 totalDeposits) public pure {
        require(totalDeposits != 0);
        uint256 error;
        unchecked {
            error = uint256(x) - uint256(y) / totalDeposits * totalDeposits;
        }
        assert(error < totalDeposits);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output =
            failing_contract_output(&prj, &mut cmd, "SymbolicDivisionRemainderError", optimized);
        assert_pass_without_smt(&output, "checkCollError(uint128,uint128,uint128)", optimized);
        for signature in [
            "checkCollErrorStrict(uint128,uint128,uint128)",
            "checkOtherDividend(uint128,uint128,uint128)",
            "checkOtherDivisor(uint128,uint128,uint128)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// SushiSwap's `MasterChef.getMultiplier`, forked by PancakeSwap and others, pays `bonus` units per
// block before `bonusEndBlock` and one after, so with a constant bonus such as 10 it never pays
// less than one unit per block, without the solver: a span split at the bonus end is the whole
// span, also without a bonus. A bonus below one fails, and so do parts that start, meet, or end
// elsewhere and a split sum that wraps.
#[forgetest_init]
fn symbolic_proves_split_span(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicSplitSpan.t.sol",
        r#"
contract SymbolicSplitSpan {
    function getMultiplier(uint64 from, uint64 to, uint64 bonusEnd, uint256 bonus)
        internal
        pure
        returns (uint256)
    {
        if (to <= bonusEnd) return (uint256(to) - from) * bonus;
        else if (from >= bonusEnd) return uint256(to) - from;
        else return (uint256(bonusEnd) - from) * bonus + (uint256(to) - bonusEnd);
    }

    function checkMultiplier(uint64 from, uint64 to, uint64 bonusEnd) public pure {
        require(from <= to);
        assert(getMultiplier(from, to, bonusEnd, 10) >= uint256(to) - from);
    }

    function checkCheckedSplit(uint64 from, uint256 to, uint64 bonusEnd) public pure {
        require(from < bonusEnd && bonusEnd < to);
        assert((uint256(bonusEnd) - from) * 10 + (to - bonusEnd) >= to - from);
    }

    function checkWholeSpan(uint64 from, uint64 to, uint64 bonusEnd) public pure {
        require(from < bonusEnd && bonusEnd < to);
        assert((uint256(bonusEnd) - from) + (uint256(to) - bonusEnd) >= uint256(to) - from);
    }

    function checkSymbolicBonus(uint64 from, uint64 to, uint64 bonusEnd, uint8 bonus) public pure {
        require(from <= to);
        assert(getMultiplier(from, to, bonusEnd, bonus) >= uint256(to) - from);
    }

    function checkSplitBonus(uint64 from, uint64 to, uint64 bonusEnd, uint8 bonus) public pure {
        require(from < bonusEnd && bonusEnd < to);
        assert((uint256(bonusEnd) - from) * bonus + (uint256(to) - bonusEnd) >= uint256(to) - from);
    }

    function checkOtherStart(uint64 from, uint64 to, uint64 bonusEnd, uint64 start) public pure {
        require(from <= start && start < bonusEnd && bonusEnd < to);
        assert((uint256(bonusEnd) - start) * 10 + (uint256(to) - bonusEnd) >= uint256(to) - from);
    }

    function checkOtherMiddle(uint64 from, uint64 to, uint64 bonusEnd, uint64 mid) public pure {
        require(from < mid && mid < bonusEnd && bonusEnd < to);
        assert((uint256(mid) - from) * 10 + (uint256(to) - bonusEnd) >= uint256(to) - from);
    }

    function checkOtherEnd(uint64 from, uint64 to, uint64 bonusEnd, uint64 end) public pure {
        require(from < bonusEnd && bonusEnd < end && end < to);
        assert((uint256(bonusEnd) - from) * 10 + (uint256(end) - bonusEnd) >= uint256(to) - from);
    }

    function checkWrappedSplit(uint64 from, uint256 to, uint64 bonusEnd) public pure {
        require(from < bonusEnd && to > type(uint256).max - type(uint64).max);
        uint256 total;
        unchecked {
            total = (uint256(bonusEnd) - from) * 3 + (to - bonusEnd);
        }
        assert(total >= to - from);
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicSplitSpan", optimized);
        for signature in [
            "checkMultiplier(uint64,uint64,uint64)",
            "checkCheckedSplit(uint64,uint256,uint64)",
            "checkWholeSpan(uint64,uint64,uint64)",
        ] {
            assert_pass_without_smt(&output, signature, optimized);
        }
        for signature in [
            "checkSymbolicBonus(uint64,uint64,uint64,uint8)",
            "checkSplitBonus(uint64,uint64,uint64,uint8)",
            "checkOtherStart(uint64,uint64,uint64,uint64)",
            "checkOtherMiddle(uint64,uint64,uint64,uint64)",
            "checkOtherEnd(uint64,uint64,uint64,uint64)",
            "checkWrappedSplit(uint64,uint256,uint64)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// Frax's `FraxUnifiedFarm` weighs locked liquidity as `liquidity * lockMultiplier / 1e18` with the
// multiplier capped at `lock_max_multiplier`, so the weight is at most `liquidity * 3`, also with
// the multiplier from its linear lock-time formula and with the default cap of `2e18`, whose
// `liquidity * 2` is a shift, without the solver. A multiplier above the cap fails, and so do a
// strict bound, which zero liquidity breaks, a weight of other liquidity, and a cap `x * c` that
// wraps, also for an `x` whose range lets it wrap. A shift that drops set bits does not keep the
// range of its operand. The guard comparing the two must not prove itself, also with a shifted cap.
#[forgetest_init]
fn symbolic_proves_capped_multiple(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicCappedMultiple.t.sol",
        r#"
contract SymbolicCappedMultiple {
    uint256 internal constant MAX_LOCK_TIME = 3 * 365 days;

    function checkLockWeight(uint128 liquidity, uint64 lockMultiplier) public pure {
        require(lockMultiplier <= 3e18);
        assert(uint256(liquidity) * lockMultiplier / 1e18 <= uint256(liquidity) * 3);
    }

    function checkLockFormula(uint128 liquidity, uint32 secs) public pure {
        require(secs <= MAX_LOCK_TIME);
        uint256 lockMultiplier = 1e18 + uint256(secs) * (3e18 - 1e18) / MAX_LOCK_TIME;
        assert(uint256(liquidity) * lockMultiplier / 1e18 <= uint256(liquidity) * 3);
    }

    function checkDefaultCap(uint128 liquidity, uint64 lockMultiplier) public pure {
        require(lockMultiplier <= 2e18);
        assert(uint256(liquidity) * lockMultiplier / 1e18 <= uint256(liquidity) * 2);
    }

    function checkAboveCap(uint128 liquidity, uint64 lockMultiplier) public pure {
        require(lockMultiplier <= 3e18 + 1);
        assert(uint256(liquidity) * lockMultiplier / 1e18 <= uint256(liquidity) * 3);
    }

    function checkLockWeightStrict(uint128 liquidity, uint64 lockMultiplier) public pure {
        require(lockMultiplier <= 3e18);
        assert(uint256(liquidity) * lockMultiplier / 1e18 < uint256(liquidity) * 3);
    }

    function checkOtherLiquidity(uint128 liquidity, uint128 other, uint64 lockMultiplier)
        public
        pure
    {
        require(lockMultiplier <= 3e18);
        assert(uint256(other) * lockMultiplier / 1e18 <= uint256(liquidity) * 3);
    }

    function checkWrappedCap(uint256 x, uint64 lockMultiplier) public pure {
        require(lockMultiplier <= 3e18);
        uint256 cap;
        uint256 weight;
        unchecked {
            cap = x * (2**195 + 1);
            weight = x * lockMultiplier;
        }
        require(cap <= 2**62);
        assert(weight / 1e18 <= cap);
    }

    function checkWrappedShiftCap(uint256 x, uint64 lockMultiplier) public pure {
        require(lockMultiplier <= 3e18);
        uint256 cap;
        uint256 weight;
        unchecked {
            cap = x * 2**195;
            weight = x * lockMultiplier;
        }
        require(cap <= 2**62);
        assert(weight / 1e18 <= cap);
    }

    function checkWrappedBoundedCap(uint200 x, uint64 lockMultiplier) public pure {
        require(lockMultiplier <= 3e18);
        uint256 cap;
        uint256 weight;
        unchecked {
            cap = uint256(x) * (2**195 + 1);
            weight = uint256(x) * lockMultiplier;
        }
        require(cap <= 2**62);
        assert(weight / 1e18 <= cap);
    }

    function checkShiftedOutBits(uint256 x) public pure {
        require(x <= 2**255 + 2**10);
        unchecked {
            assert(x * 2 <= 2**11);
        }
    }

    function checkGuard(uint256 x, uint8 w) public pure {
        unchecked {
            uint256 a = x * w;
            uint256 b = (x * 3 + 1) * 3;
            require(w <= 9);
            require(x <= a);
            require(b <= 10);
            require(a < b);
            assert(x != type(uint256).max / 3);
        }
    }

    function checkShiftGuard(uint256 x, uint8 w) public pure {
        unchecked {
            uint256 a = x * w;
            uint256 b = (x * 2 + 1) * 3;
            require(w <= 6);
            require(x <= a);
            require(b <= 10);
            require(a < b);
            assert(x != type(uint256).max / 3);
        }
    }

    function checkInclusiveGuard(uint256 x, uint8 w) public pure {
        unchecked {
            uint256 a = x * w;
            uint256 b = (x * 3 + 1) * 3;
            require(w <= 9);
            require(x <= a);
            require(b <= 10);
            require(a <= b);
            assert(x != type(uint256).max / 3);
        }
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicCappedMultiple", optimized);
        for signature in [
            "checkLockWeight(uint128,uint64)",
            "checkLockFormula(uint128,uint32)",
            "checkDefaultCap(uint128,uint64)",
        ] {
            assert_pass_without_smt(&output, signature, optimized);
        }
        for signature in [
            "checkGuard(uint256,uint8)",
            "checkShiftGuard(uint256,uint8)",
            "checkInclusiveGuard(uint256,uint8)",
        ] {
            assert_pass(&output, signature, optimized);
        }
        for signature in [
            "checkAboveCap(uint128,uint64)",
            "checkLockWeightStrict(uint128,uint64)",
            "checkOtherLiquidity(uint128,uint128,uint64)",
            "checkWrappedCap(uint256,uint64)",
            "checkWrappedShiftCap(uint256,uint64)",
            "checkWrappedBoundedCap(uint200,uint64)",
            "checkShiftedOutBits(uint256)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// Products and quotients of symbolic words, including signed division of `int24` ticks, time out as
// bit-vector queries, which bit-blast them. By default the integer encoding races them: the proofs
// pass, and the false properties fail with counterexamples confirmed by replay.
#[forgetest_init]
fn symbolic_integer_encoding_decides_products_and_quotients(prj: _, cmd: _) {
    // Plain z3 times out on these products, so a race that never starts fails fast.
    prj.update_config(|config| config.symbolic.timeout = Some(10));
    prj.add_test(
        "SymbolicIntegerEncoding.t.sol",
        r#"
contract SymbolicIntegerEncoding {
    // Solmate's assembly `mulDivUp` rounds up by at most one.
    function checkMulDivUp(uint128 x, uint128 y, uint128 d) public pure {
        if (d == 0) return;
        uint256 r;
        uint256 q;
        assembly {
            r := add(div(mul(x, y), d), gt(mod(mul(x, y), d), 0))
            q := div(mul(x, y), d)
        }
        unchecked {
            assert(r >= q && r - q <= 1);
        }
    }

    // A Uniswap V2 swap with its fee never decreases the product of the reserves.
    function checkConstantProduct(uint112 r0, uint112 r1, uint112 amountIn) public pure {
        require(r0 != 0 && r1 != 0 && amountIn != 0);
        uint256 inFee = uint256(amountIn) * 997;
        uint256 out = inFee * r1 / (uint256(r0) * 1000 + inFee);
        assert((uint256(r0) + amountIn) * (uint256(r1) - out) >= uint256(r0) * r1);
    }

    // Written as the remainder: z3 5.3.2 on aarch64 Linux returns unknown for the integer query of
    // the equivalent `p / d * d + 12345 != p`, while it finds this model at once.
    function checkRoundedDownProduct(uint128 a, uint128 b, uint128 d) public pure {
        require(d > 1e6 && a > 1e9 && b > 1e9);
        uint256 p = uint256(a) * b;
        assert(p - p / d * d != 12345);
    }

    // Uniswap V3 tick spacing: an `int24` multiple of the spacing survives division.
    function checkTickMultiple(int24 tick, int24 spacing) public pure {
        require(spacing > 0);
        require(tick % spacing == 0);
        assert(tick / spacing * spacing == tick);
    }

    // Uniswap V3 `compress` rounds toward negative infinity.
    function checkTickCompress(int24 tick, int24 tickSpacing) public pure {
        require(tickSpacing > 0);
        int24 compressed = tick / tickSpacing;
        if (tick < 0 && tick % tickSpacing != 0) compressed--;
        assert(int256(compressed) * tickSpacing <= tick);
    }

    function checkTickNotMultiple(int24 tick, int24 spacing) public pure {
        require(spacing > 0);
        assert(tick / spacing * spacing == tick);
    }

    // Linear, but plain z3 takes seconds to refute `c < a - b` with `a - c < b` over 256 bits.
    function checkGuardedDifferences(uint256 a, uint256 b, uint256 c) public pure {
        require(a >= b && a >= c);
        unchecked {
            require(c < a - b);
            assert(a - c >= b);
        }
    }

    // Two consecutive ERC-4626-style deposits with virtual offset never decrease the exchange rate.
    function checkTwoStepExchangeRate(uint120 a0, uint120 s0, uint120 d1, uint120 d2) public pure {
        uint256 a = uint256(a0) + 1;
        uint256 s = uint256(s0) + 1;
        uint256 sh1 = (uint256(d1) * s) / a;
        uint256 a1 = a + d1;
        uint256 s1 = s + sh1;
        uint256 sh2 = (uint256(d2) * s1) / a1;
        assert((a1 + d2) * s >= a * (s1 + sh2));
    }

    // Negative control: rounding shares up on deposit can decrease the exchange rate.
    function checkTwoStepExchangeRateCeilFails(
        uint120 a0,
        uint120 s0,
        uint120 d1,
        uint120 d2
    ) public pure {
        uint256 a = uint256(a0) + 1;
        uint256 s = uint256(s0) + 1;
        uint256 sh1 = (uint256(d1) * s + a - 1) / a;
        uint256 a1 = a + d1;
        uint256 s1 = s + sh1;
        uint256 sh2 = (uint256(d2) * s1) / a1;
        assert((a1 + d2) * s >= a * (s1 + sh2));
    }
}
"#,
    );
    for optimized in [false, true] {
        let output = failing_contract_output(&prj, &mut cmd, "SymbolicIntegerEncoding", optimized);
        assert_pass_without_smt(&output, "checkMulDivUp(uint128,uint128,uint128)", optimized);
        for signature in [
            "checkConstantProduct(uint112,uint112,uint112)",
            "checkTickMultiple(int24,int24)",
            "checkTickCompress(int24,int24)",
            "checkGuardedDifferences(uint256,uint256,uint256)",
            "checkTwoStepExchangeRate(uint120,uint120,uint120,uint120)",
        ] {
            let result = json_test_result(&output, signature);
            let stats = &result["symbolic"]["solver"]["stats"];
            assert!(
                result["symbolic"]["status"] == "pass"
                    && stats["int_encoding_races"].as_u64() > Some(0)
                    && stats["int_encoding_unsat"].as_u64() > Some(0),
                "{signature} optimized={optimized}: {result}"
            );
        }
        for signature in [
            "checkRoundedDownProduct(uint128,uint128,uint128)",
            "checkTickNotMultiple(int24,int24)",
            "checkTwoStepExchangeRateCeilFails(uint120,uint120,uint120,uint120)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// Shifted halves that `|` puts together share no bit, so the integer encoding adds them and proves
// a property of products that bit-vectors time out on.
#[forgetest_init]
fn symbolic_integer_encoding_adds_disjoint_parts(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicSplitReserves.t.sol",
        r#"
contract SymbolicSplitReserves {
    function checkSwap(uint56 xHigh, uint56 xLow, uint56 yHigh, uint56 yLow, uint112 dx)
        public
        pure
    {
        uint256 x = (uint256(xHigh) << 56) | xLow;
        uint256 y = (uint256(yHigh) << 56) | yLow;
        require(x != 0 && y != 0 && dx != 0);
        uint256 dy = (y * dx) / (x + dx);
        assert((x + dx) * (y - dy) >= x * y);
    }
}
"#,
    );

    assert_symbolic(cmd.args(symbolic_contract("SymbolicSplitReserves"))).success().stdout_eq(
        str![[r#"
...
Ran 1 test for test/SymbolicSplitReserves.t.sol:SymbolicSplitReserves
[PASS] checkSwap(uint56,uint56,uint56,uint56,uint112) ([METRICS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]],
    );
}

// The race skips queries the integer encoding cannot express, such as a product masked by a
// symbolic word, a linear query z3 decides quickly on bit-vectors, a configured portfolio, which
// explicitly chooses the solvers to run, and `integer_encoding = "off"`.
#[forgetest_init]
fn symbolic_integer_encoding_skips_unencodable_queries_and_portfolios(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicIntegerSkips.t.sol",
        r#"
contract SymbolicIntegerSkips {
    function checkMaskedProduct(uint64 x, uint64 y, uint256 m) public pure {
        uint256 p = uint256(x) * y;
        assert((p & m) <= p);
    }

    function checkScaledResidue(uint64 x, uint64 y) public pure {
        require(x > 1e6 && y > 1e6);
        assert(uint256(x) * y % 1000003 != 999999);
    }

    function checkCheapLinear(uint256 x, uint256 y, uint256 z) public pure {
        unchecked {
            if (x + y == z + 7) assert(z + 7 - y == x);
        }
    }

    // Both encodings are quick here. The race starts at once, since a quotient by a constant can
    // also be one that z3 does not decide on bit-vectors.
    function checkDigits(uint8 x, uint8 y) public pure {
        if (x / 10 == y / 10 && x % 10 == y % 10) assert(x == y);
    }
}
"#,
    );
    for (encoding, portfolio) in [
        (SymbolicIntegerEncoding::Auto, vec![]),
        (SymbolicIntegerEncoding::Auto, vec!["z3".to_string()]),
        (SymbolicIntegerEncoding::Off, vec![]),
    ] {
        let raced = portfolio.is_empty() && encoding == SymbolicIntegerEncoding::Auto;
        prj.update_config(|config| {
            config.symbolic.integer_encoding = encoding;
            config.symbolic.solver_portfolio = portfolio.clone();
            // Plain z3 times out on the residue, so runs without the race end quickly.
            config.symbolic.timeout = Some(5);
        });
        let output = forge_stdout(&mut cmd, symbolic_contract_json("SymbolicIntegerSkips"), false);
        let masked = json_test_result(&output, "checkMaskedProduct(uint64,uint64,uint256)");
        let stats = &masked["symbolic"]["solver"]["stats"];
        assert_eq!(masked["symbolic"]["status"], "pass", "{encoding:?} {portfolio:?}: {masked}");
        assert!(stats["smt_queries"].as_u64() > Some(0), "{encoding:?} {portfolio:?}: {masked}");
        assert_eq!(stats["int_encoding_races"], Value::Null, "{encoding:?} {portfolio:?}");
        let linear = json_test_result(&output, "checkCheapLinear(uint256,uint256,uint256)");
        let stats = &linear["symbolic"]["solver"]["stats"];
        assert_eq!(linear["symbolic"]["status"], "pass", "{encoding:?} {portfolio:?}: {linear}");
        assert!(stats["smt_queries"].as_u64() > Some(0), "{encoding:?} {portfolio:?}: {linear}");
        assert_eq!(stats["int_encoding_races"], Value::Null, "{encoding:?} {portfolio:?}");
        let digits = json_test_result(&output, "checkDigits(uint8,uint8)");
        let stats = &digits["symbolic"]["solver"]["stats"];
        assert_eq!(digits["symbolic"]["status"], "pass", "{encoding:?} {portfolio:?}: {digits}");
        assert_eq!(
            stats["int_encoding_races"].as_u64() > Some(0),
            raced,
            "{encoding:?} {portfolio:?}: {digits}"
        );
        let residue = json_test_result(&output, "checkScaledResidue(uint64,uint64)");
        let stats = &residue["symbolic"]["solver"]["stats"];
        assert_eq!(
            stats["int_encoding_races"].as_u64() > Some(0),
            raced,
            "{encoding:?} {portfolio:?}: {residue}"
        );
        if raced {
            assert_eq!(residue["symbolic"]["status"], "fail_counterexample", "{residue}");
            assert_eq!(residue["symbolic"]["replay"]["status"], "confirmed", "{residue}");
        }
    }
}

// The solver's model of a satisfiable branch serves the counterexample on that branch, so the
// path is not solved a second time.
#[forgetest_init]
fn symbolic_reuses_branch_model_for_counterexample(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicBranchModel.t.sol",
        r#"
contract SymbolicBranchModel {
    function checkFactor(uint256 x, uint256 y) public pure {
        unchecked {
            if (x > 1 && y > 1 && x * y == 62615533) assert(false);
        }
    }
}
"#,
    );

    let output = forge_stdout(&mut cmd, symbolic_test_json("checkFactor"), false);
    let result = json_test_result(&output, "checkFactor(uint256,uint256)");
    let stats = &result["symbolic"]["solver"]["stats"];
    assert_eq!(result["symbolic"]["status"], "fail_counterexample", "{result}");
    assert_eq!(result["symbolic"]["replay"]["status"], "confirmed", "{result}");
    assert_eq!(stats["smt_queries"], 1, "{result}");
    assert_eq!(stats["model_cache_hits"], 1, "{result}");
}

// A model of the path already satisfies one side of the next branch, so only the other side is
// solved.
#[forgetest_init]
fn symbolic_reuses_path_model_for_branches(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicPathModel.t.sol",
        r#"
contract SymbolicPathModel {
    function checkBits(uint16 x) public pure {
        uint256 sum;
        for (uint256 i; i < 4; ++i) {
            if ((x >> i) & 1 == 1) sum += 1 << i;
        }
        assert(sum == x & 0xf);
    }

    function checkSigner(bytes32 a, bytes32 b, uint8 v, bytes32 r, bytes32 s) public pure {
        address signer = ecrecover(a, v, r, s);
        if (signer == address(0xBEEF) && a == b) assert(ecrecover(b, v, r, s) == signer);
    }
}
"#,
    );

    let output = forge_stdout(&mut cmd, symbolic_contract_json("SymbolicPathModel"), true);
    // The model leaves the second signer free, but equal inputs recover the same one.
    let result = json_test_result(&output, "checkSigner(bytes32,bytes32,uint8,bytes32,bytes32)");
    assert_eq!(result["symbolic"]["status"], "pass", "{result}");
    let result = json_test_result(&output, "checkBits(uint16)");
    let stats = &result["symbolic"]["solver"]["stats"];
    assert_eq!(result["symbolic"]["status"], "pass", "{result}");
    assert_eq!(stats["paths"], 16, "{result}");
    // Only the first branch solves both sides, the other 14 branches and 16 assertions solve one.
    assert!(
        stats["solver_queries"].as_u64().is_some_and(|queries| queries <= 2 + 14 + 16),
        "{result}"
    );
}

#[forgetest_init]
fn symbolic_rerun_runs_failed_checks(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicRerun.t.sol",
        r#"
contract SymbolicRerun {
    function checkFails(uint256 x) public pure {
        assert(x != 42);
    }

    function checkFails(uint8) public pure {}

    function checkPasses(uint256 x) public pure {
        assert(x + 0 == x);
    }
}
"#,
    );

    cmd.args(["test", "--symbolic"]).assert_failure().stdout_eq(str![[r#"
...
Encountered a total of 1 failing tests, 2 tests succeeded

Tip: Run `forge test --symbolic --rerun` to retry only the 1 failed test

"#]]);
    // A filter without a match keeps the failure.
    cmd.forge_fuse().args(["test", "--symbolic", "--match-test", "checkMissing"]).assert_success();
    assert_symbolic_witness(cmd.forge_fuse().args(["test", "--symbolic", "--rerun"]))
        .failure()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/SymbolicRerun.t.sol:SymbolicRerun
[FAIL: panic: assertion failed (0x01); counterexample: 		[SENDER] [SENDER] [CALLDATA] [ARGS]] checkFails(uint256) ([METRICS])
...
"#]]);
}

// A value transfer saturates the recipient's balance on `~held < value`, or `~value < held`, which
// state the same overflow. An assumption that rules the overflow out, however it is written,
// decides that guard without a solver query, which plain z3 times out on. Without one, the balance
// saturates at the maximum and the accounting fails, and moving the bound by one gives another
// comparison.
#[forgetest_init]
fn symbolic_canonicalizes_add_overflow_checks(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicAddOverflow.t.sol",
        r#"
import "forge-std/Test.sol";

contract Recipient {
    receive() external payable {}
}

abstract contract ForwardAccounting is Test {
    uint256 constant MAX = type(uint256).max;
    Recipient recipient;

    function setUp() public {
        recipient = new Recipient();
    }

    function forward(uint256 held, uint256 value) internal {
        vm.deal(address(this), value);
        vm.deal(address(recipient), held);
        uint256 balBefore = address(recipient).balance;
        (bool ok,) = address(recipient).call{value: value}("");
        uint256 balAfter = address(recipient).balance;
        assert(ok);
        assert(balAfter >= balBefore);
        assert(balAfter - balBefore == value);
    }
}

contract SymbolicAddOverflow is ForwardAccounting {
    function checkHeldFits(uint256 held, uint256 budget, uint256 spent) public {
        vm.assume(spent < budget);
        vm.assume(held <= MAX - (budget - spent));
        forward(held, budget - spent);
    }

    function checkValueFits(uint256 held, uint256 budget, uint256 spent) public {
        vm.assume(spent < budget);
        vm.assume(budget - spent <= MAX - held);
        forward(held, budget - spent);
    }

    function checkRoomFits(uint256 held, uint256 budget, uint256 spent) public {
        vm.assume(spent < budget);
        vm.assume(MAX - held >= budget - spent);
        forward(held, budget - spent);
    }

    function checkSumAboveValue(uint256 held, uint256 budget, uint256 spent) public {
        vm.assume(spent < budget);
        unchecked {
            vm.assume(budget - spent + held >= budget - spent);
        }
        forward(held, budget - spent);
    }

    function checkSumAboveHeld(uint256 held, uint256 budget, uint256 spent) public {
        vm.assume(spent < budget);
        unchecked {
            vm.assume(budget - spent + held >= held);
        }
        forward(held, budget - spent);
    }

    function checkSymmetry(uint256 a, uint256 b) public pure {
        assert((~a < b) == (~b < a));
        assert((b <= ~a) == (a <= ~b));
        assert((b <= MAX - a) == !(~b < a));
        unchecked {
            assert((a + b < a) == (a + b < b));
            assert((a + b >= a) == (b <= ~a));
            assert((a + b < b) == (MAX - a < b));
        }
    }

    function checkConstantOperand(uint256 a) public pure {
        assert((7 <= ~a) == (a <= MAX - 7));
        assert((MAX - a < 7) == (a > MAX - 7));
        unchecked {
            assert((a + 7 < 7) == (a > MAX - 7));
        }
    }

    function checkComplementOperand(uint256 a, uint256 b) public pure {
        uint256 c = ~a;
        assert((~c < b) == (a < b));
        assert((b <= ~c) == (b <= a));
        unchecked {
            assert((c + b < b) == (a < b));
            assert((c + b < c) == (a < b));
        }
    }
}

contract SymbolicAddOverflowControls is ForwardAccounting {
    function checkUnguarded(uint256 held, uint256 budget, uint256 spent) public {
        vm.assume(spent < budget);
        forward(held, budget - spent);
    }

    function checkWrapsInclusive(uint256 a, uint256 b) public pure {
        assert((~a < b) == (~b <= a));
    }

    function checkFitsStrict(uint256 a, uint256 b) public pure {
        assert((b <= ~a) == (a < ~b));
    }
}
"#,
    );
    for (optimized, via_ir) in [(false, false), (true, false), (false, true), (true, true)] {
        prj.update_config(|config| {
            config.optimizer = Some(optimized);
            config.via_ir = via_ir;
            config.symbolic.solver_portfolio = vec!["z3".to_string()];
            // Plain z3 times out on a guard that stays undecided, so a regression fails fast.
            config.symbolic.timeout = Some(5);
        });
        let output = forge_stdout(&mut cmd, symbolic_contract_json("SymbolicAddOverflow$"), true);
        for signature in [
            "checkHeldFits(uint256,uint256,uint256)",
            "checkValueFits(uint256,uint256,uint256)",
            "checkRoomFits(uint256,uint256,uint256)",
            "checkSumAboveValue(uint256,uint256,uint256)",
            "checkSumAboveHeld(uint256,uint256,uint256)",
            "checkSymmetry(uint256,uint256)",
            "checkConstantOperand(uint256)",
            "checkComplementOperand(uint256,uint256)",
        ] {
            assert_pass_without_smt(&output, signature, optimized);
        }

        prj.update_config(|config| config.symbolic.solver_portfolio.clear());
        let output =
            failing_contract_output(&prj, &mut cmd, "SymbolicAddOverflowControls", optimized);
        for signature in [
            "checkUnguarded(uint256,uint256,uint256)",
            "checkWrapsInclusive(uint256,uint256)",
            "checkFitsStrict(uint256,uint256)",
        ] {
            assert_confirmed_counterexample(&output, signature, optimized);
        }
    }
}

// Symbolic tests report no gas, so a snapshot leaves them out.
#[forgetest]
fn snapshot_skips_symbolic_tests(prj: _, cmd: _) {
    prj.add_test(
        "SymbolicSnapshot.t.sol",
        r#"
/// forge-config: default.symbolic.enabled = true
contract SymbolicSnapshot {
    function checkValue(uint256 value) public pure {
        assert(value == value);
    }

    function testValue() public pure {}
}
"#,
    );

    cmd.arg("snapshot").assert_success();
    assert_data_eq!(
        read_string(prj.root().join(".gas-snapshot")),
        str!["SymbolicSnapshot:testValue() (gas: [..])"]
    );
    cmd.forge_fuse().args(["snapshot", "--check"]).assert_success();
    cmd.forge_fuse().args(["snapshot", "--diff"]).assert_success();
}
