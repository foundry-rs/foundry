use alloy_dyn_abi::{DynSolValue, JsonAbiExt};
use alloy_json_abi::JsonAbi;
use alloy_primitives::{Address, B256, U256, bytes, hex, keccak256};
use anvil::{NodeConfig, spawn};
use axum::{Json, routing::post};
use foundry_config::fs_permissions::PathPermission;
use foundry_evm::fuzz::BaseCounterExample;
use foundry_test_utils::{TestCommand, forgetest_init, str};
use parking_lot::Mutex;
use regex::Regex;
use serde_json::{Value, json};
use std::{collections::BTreeSet, path::Path, sync::Arc};

const DEFAULT_SENDER: &str = "0x0000000000000000000000000000000000000001";
const DEFAULT_TEST_TARGET: &str = "0x7FA9385bE102ac3EAc297483Dd6233D62b3e1496";

fn find_first_json(root: &std::path::Path) -> std::path::PathBuf {
    find_json_files(root)
        .into_iter()
        .next()
        .unwrap_or_else(|| panic!("no json corpus entry under {}", root.display()))
}

fn find_json_files(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut dirs = vec![root.to_path_buf()];
    let mut files = Vec::new();
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|extension| extension == "json") {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

fn artifact_abi(root: &Path, artifact: &str) -> JsonAbi {
    let artifact = std::fs::read_to_string(root.join(artifact)).unwrap();
    let artifact: Value = serde_json::from_str(&artifact).unwrap();
    serde_json::from_value(artifact["abi"].clone()).unwrap()
}

fn calldata_for(abi: &JsonAbi, function_name: &str, arg: u64) -> String {
    let function = abi.functions().find(|function| function.name == function_name).unwrap();
    format!("{:#x}{:064x}", function.selector(), arg)
}

fn calldata_for_args(abi: &JsonAbi, function_name: &str, args: &[DynSolValue]) -> String {
    let function = abi.functions().find(|function| function.name == function_name).unwrap();
    hex::encode_prefixed(function.abi_encode_input(args).unwrap())
}

fn output_calldata_args(
    root: &Path,
    output: &str,
    abi: &JsonAbi,
    function_name: &str,
) -> Vec<DynSolValue> {
    let output: Value =
        serde_json::from_str(&std::fs::read_to_string(root.join(output)).unwrap()).unwrap();
    let calldata = output[0]["calldata"].as_str().unwrap().trim_start_matches("0x");
    let calldata = hex::decode(calldata).unwrap();
    let function = abi.functions().find(|function| function.name == function_name).unwrap();
    function.abi_decode_input(&calldata[4..]).unwrap()
}

fn corpus_entry(calldata: &str) -> String {
    corpus_sequence_entry(&[calldata])
}

fn corpus_sequence_entry(calldatas: &[&str]) -> String {
    let entries = calldatas
        .iter()
        .map(|calldata| {
            format!(
                r#"{{
  "sender":"{DEFAULT_SENDER}",
  "target":"{DEFAULT_TEST_TARGET}",
  "calldata":"{calldata}",
  "value":"0x0"
}}"#
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    format!(
        r#"[
{entries}
]"#
    )
}

fn write_corpus_entry(corpus: &Path, name: &str, calldata: &str) {
    std::fs::write(corpus.join(name), corpus_entry(calldata)).unwrap();
}

fn write_corpus_sequence_entry(corpus: &Path, name: &str, calldatas: &[&str]) {
    std::fs::write(corpus.join(name), corpus_sequence_entry(calldatas)).unwrap();
}

fn has_regular_file(root: &Path) -> bool {
    root.exists()
        && std::fs::read_dir(root).unwrap().any(|entry| {
            let path = entry.unwrap().path();
            path.is_file() || (path.is_dir() && has_regular_file(&path))
        })
}

fn regular_file_count(root: &Path) -> usize {
    if !root.exists() {
        return 0;
    }
    std::fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .map(|path| if path.is_dir() { regular_file_count(&path) } else { 1 })
        .sum()
}

fn showmap_edge_ids(root: &Path) -> BTreeSet<String> {
    fn visit(path: &Path, out: &mut BTreeSet<String>) {
        if path.is_dir() {
            for entry in std::fs::read_dir(path).unwrap() {
                visit(&entry.unwrap().path(), out);
            }
            return;
        }
        if path.extension().is_none_or(|extension| extension != "txt") {
            return;
        }
        let body = std::fs::read_to_string(path).unwrap();
        for line in body.lines() {
            let (id, _) = line.split_once(':').unwrap_or_else(|| panic!("malformed {line}"));
            out.insert(id.to_string());
        }
    }

    let mut edges = BTreeSet::new();
    visit(root, &mut edges);
    edges
}

#[forgetest_init]
fn test_can_scrape_bytecode(prj: _, cmd: _) {
    prj.update_config(|config| config.optimizer = Some(true));
    prj.add_source(
        "FuzzerDict.sol",
        r#"
// https://github.com/foundry-rs/foundry/issues/1168
contract FuzzerDict {
    // Immutables should get added to the dictionary.
    address public immutable immutableOwner;
    // Regular storage variables should also get added to the dictionary.
    address public storageOwner;
    bool public broken;

    constructor(address _immutableOwner, address _storageOwner) {
        immutableOwner = _immutableOwner;
        storageOwner = _storageOwner;
    }

    function slot() public view returns (uint256) {
        return uint256(keccak256(abi.encode(address(this), uint256(0x123456))));
    }

    function probe() external view {
        uint256 key = slot();
        uint256 value;
        assembly { value := sload(key) }
        require(value == 0);
    }

    function step(uint256 value) external {
        if (value == slot()) broken = true;
    }
}
   "#,
    );

    prj.add_test(
        "FuzzerDictTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";
import "src/FuzzerDict.sol";

contract FuzzerDictTest is Test {
    FuzzerDict fuzzerDict;

    function setUp() public {
        fuzzerDict = new FuzzerDict(address(100), address(200));
        fuzzerDict.probe();
        targetContract(address(fuzzerDict));
    }

    /// forge-config: default.fuzz.runs = 2000
    function testImmutableOwner(address who) public {
        assertTrue(who != fuzzerDict.immutableOwner());
    }

    /// forge-config: default.fuzz.runs = 2000
    function testStorageOwner(address who) public {
        assertTrue(who != fuzzerDict.storageOwner());
    }

    function testZeroSlotKey(uint256 value) public view {
        require(value != fuzzerDict.slot(), "SLOT_FOUND");
    }

    function invariant_seed() public view {
        require(!fuzzerDict.broken(), "SLOT_FOUND");
    }
}
   "#,
    );

    // Test that immutable address is used as fuzzed input, causing test to fail.
    cmd.args(["test", "--fuzz-seed", "119", "--mt", "testImmutableOwner"]).assert_failure();
    // Test that storage address is used as fuzzed input, causing test to fail.
    cmd.forge_fuse()
        .args(["test", "--fuzz-seed", "119", "--mt", "testStorageOwner"])
        .assert_failure().stdout_eq(str![[r#"
...
Ran 1 test for test/FuzzerDictTest.t.sol:FuzzerDictTest
[FAIL: assertion failed; counterexample: calldata=0x5f9789a200000000000000000000000000000000000000000000000000000000000000c8 args=[0x00000000000000000000000000000000000000C8]] testStorageOwner(address) (runs: [..], [AVG_GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);

    // The runtime-derived zero-slot key must come from setup storage, not PUSH literals.
    prj.update_config(|config| {
        config.fuzz.seed = Some(U256::from(1));
        config.fuzz.runs = 512;
        config.fuzz.dictionary.dictionary_weight = 100;
        config.fuzz.dictionary.include_push_bytes = false;
        config.invariant.runs = 512;
        config.invariant.depth = 1;
        config.invariant.shrink_run_limit = 0;
        config.invariant.dictionary = config.fuzz.dictionary;
    });
    cmd.forge_fuse().args(["test", "--mt", "testZeroSlotKey"]).assert_failure().stdout_eq(str![[
        r#"
...
[FAIL: SLOT_FOUND; counterexample: [..]] testZeroSlotKey(uint256) (runs: [..], [AVG_GAS])
...
"#
    ]]);
    cmd.forge_fuse().args(["test", "--mt", "invariant_seed"]).assert_failure().stdout_eq(str![[
        r#"
...
[FAIL: SLOT_FOUND]
...
 invariant_seed() (runs: [..], calls: [..], reverts: 0)
...
"#
    ]]);
    prj.clear_cache_dir();
    cmd.forge_fuse().env("FOUNDRY_FUZZ_INCLUDE_STORAGE", "false");
    cmd.env("FOUNDRY_INVARIANT_INCLUDE_STORAGE", "false");
    cmd.args(["test", "--mt", "testZeroSlotKey|invariant_seed"]).assert_success();
}

#[forgetest_init]
fn forge_fuzz_run_skips_unit_tests(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzRun.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ForgeFuzzRunTest is Test {
    function test_unit() public pure {}

    /// forge-config: default.fuzz.runs = 2
    function testFuzz_value(uint256 value) public pure {
        value;
    }
}
   "#,
    );

    cmd.args(["fuzz", "run", "--mc", "ForgeFuzzRunTest"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 2 tests for test/ForgeFuzzRun.t.sol:ForgeFuzzRunTest
[PASS] testFuzz_value(uint256) (runs: 2, [AVG_GAS])
[SKIP: not runnable in fuzz mode] test_unit() ([GAS])
Suite result: ok. 1 passed; 0 failed; 1 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 1 skipped (2 total tests)

"#]]);
}

#[forgetest_init]
fn does_not_evaluate_unused_fuzz_fixtures_for_unit_test_filter(prj: _, cmd: _) {
    let marker = prj.root().join("fixture-called.txt");
    prj.update_config(|config| config.fs_permissions.add(PathPermission::write(prj.root())));
    prj.add_test(
        "UnusedFuzzFixtures.t.sol",
        r#"
interface Vm {
    function projectRoot() external view returns (string memory path);
    function writeFile(string calldata path, string calldata data) external;
}

contract UnusedFuzzFixturesTest {
    Vm internal constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function fixtureAmount() public returns (uint256[] memory values) {
        vm.writeFile(string.concat(vm.projectRoot(), "/fixture-called.txt"), "called");
        values = new uint256[](1);
        values[0] = 1;
    }

    function testUnit() public pure {}

    /// forge-config: default.fuzz.runs = 1
    function testFuzzUsesFixture(uint256 amount) public pure {
        amount;
    }
}
    "#,
    );

    cmd.args(["test", "--match-test", "testUnit", "-q"]).assert_success();
    assert!(!marker.exists(), "unit-only run evaluated fuzz fixture");

    cmd.forge_fuse();
    cmd.args(["test", "--match-test", "testFuzzUsesFixture", "-q"]).assert_success();
    assert!(marker.exists(), "fuzz run did not evaluate fuzz fixture");
}

#[forgetest_init]
fn forge_fuzz_skips_unit_only_failing_setup(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzUnitOnly.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ForgeFuzzUnitOnlyTest is Test {
    function setUp() public pure {
        revert("setUp should not run");
    }

    function test_unit() public pure {}
}
   "#,
    );

    let run =
        cmd.forge_fuse().args(["fuzz", "run", "--mc", "ForgeFuzzUnitOnlyTest"]).assert_success();
    let stdout = String::from_utf8(run.get_output().stdout.clone()).unwrap();
    assert!(!stdout.contains("setUp should not run"), "{stdout}");

    let replay =
        cmd.forge_fuse().args(["fuzz", "replay", "--mc", "ForgeFuzzUnitOnlyTest"]).assert_success();
    let stdout = String::from_utf8(replay.get_output().stdout.clone()).unwrap();
    assert!(!stdout.contains("setUp should not run"), "{stdout}");
}

#[forgetest_init]
fn forge_fuzz_replay_reports_missing_corpus(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzReplay.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ForgeFuzzReplayTest is Test {
    function test_unit() public pure {}

    function testFuzz_value(uint256 value) public pure {
        value;
    }
}
   "#,
    );

    cmd.args(["fuzz", "replay", "--mc", "ForgeFuzzReplayTest"]).assert_success().stdout_eq(str![[
        r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 2 tests for test/ForgeFuzzReplay.t.sol:ForgeFuzzReplayTest
[SKIP: no persisted fuzz failure found at cache/fuzz/failures/ForgeFuzzReplayTest/testFuzz_value] testFuzz_value(uint256) (runs: 0, [AVG_GAS])
[SKIP: not runnable in replay mode] test_unit() ([GAS])
Suite result: ok. 0 passed; 0 failed; 2 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 0 failed, 2 skipped (2 total tests)

"#
    ]]);
}

#[forgetest_init]
fn overloaded_fuzz_tests_use_distinct_paths(prj: _, cmd: _) {
    let corpus_root = prj.root().join("overloaded-corpus");
    prj.update_config(|config| {
        config.fuzz.runs = 1;
        config.fuzz.seed = Some(U256::ONE);
        config.fuzz.corpus.corpus_dir = Some(corpus_root.clone());
    });
    prj.add_test(
        "OverloadedFuzz.t.sol",
        r#"
contract OverloadedFuzzTest {
    function testFuzz_collision(address) external pure {
        revert("ADDRESS_BUG");
    }

    function testFuzz_collision(uint256) external pure {
        revert("UINT_BUG");
    }
}
   "#,
    );

    cmd.args(["test", "--mc", "OverloadedFuzzTest", "-j1"]).assert_failure();

    let failure_root = prj.root().join("cache/fuzz/failures/OverloadedFuzzTest");
    let address_name = format!(
        "testFuzz_collision-{}",
        hex::encode(&keccak256("testFuzz_collision(address)")[..4])
    );
    let uint_name = format!(
        "testFuzz_collision-{}",
        hex::encode(&keccak256("testFuzz_collision(uint256)")[..4])
    );
    let address_failure = failure_root.join(&address_name);
    let uint_failure = failure_root.join(&uint_name);
    assert!(address_failure.exists());
    assert!(uint_failure.exists());
    assert!(!failure_root.join("testFuzz_collision").exists());
    assert!(corpus_root.join("OverloadedFuzzTest").join(&address_name).exists());
    assert!(corpus_root.join("OverloadedFuzzTest").join(&uint_name).exists());

    let address_corpus = corpus_root.join("OverloadedFuzzTest").join(&address_name);
    let legacy_corpus = corpus_root.join("OverloadedFuzzTest/testFuzz_collision");
    std::fs::rename(&address_corpus, &legacy_corpus).unwrap();

    let legacy_showmap_root = prj.root().join("legacy-showmap");
    cmd.forge_fuse()
        .args([
            "test",
            "--mc",
            "OverloadedFuzzTest",
            "--mt",
            r"^testFuzz_collision\(address\)$",
            "--showmap-out",
            "legacy-showmap",
            "--showmap-trial",
            "legacy",
            "-j1",
        ])
        .assert_success();
    let showmap_prefix = "replay__test_OverloadedFuzz.t.sol_OverloadedFuzzTest__";
    assert!(
        legacy_showmap_root.join(format!("{showmap_prefix}{address_name}/legacy.txt")).exists()
    );

    let override_corpus = prj.root().join("override-corpus/OverloadedFuzzTest/testFuzz_collision");
    std::fs::create_dir_all(override_corpus.parent().unwrap()).unwrap();
    std::fs::rename(&legacy_corpus, &override_corpus).unwrap();
    cmd.forge_fuse()
        .args([
            "test",
            "--mc",
            "OverloadedFuzzTest",
            "--mt",
            r"^testFuzz_collision\(address\)$",
            "--showmap-out",
            "override-showmap",
            "--showmap-corpus-dir",
            "override-corpus",
            "--showmap-trial",
            "override",
            "-j1",
        ])
        .assert_success();
    assert!(
        prj.root()
            .join("override-showmap")
            .join(format!("{showmap_prefix}{address_name}/override.txt"))
            .exists()
    );
    std::fs::rename(&override_corpus, &legacy_corpus).unwrap();

    cmd.forge_fuse()
        .args([
            "test",
            "--mc",
            "OverloadedFuzzTest",
            "--mt",
            r"^testFuzz_collision\(address\)$",
            "-j1",
        ])
        .assert_failure();
    assert!(address_corpus.exists());
    assert!(legacy_corpus.exists());

    let showmap_root = prj.root().join("overloaded-showmap");
    cmd.forge_fuse()
        .args([
            "test",
            "--mc",
            "OverloadedFuzzTest",
            "--mt",
            "testFuzz_collision",
            "--showmap-out",
            "overloaded-showmap",
            "--showmap-trial",
            "overloaded",
            "-j1",
        ])
        .assert_success();
    assert!(showmap_root.join(format!("{showmap_prefix}{address_name}/overloaded.txt")).exists());
    assert!(showmap_root.join(format!("{showmap_prefix}{uint_name}/overloaded.txt")).exists());
    std::fs::remove_dir_all(&legacy_corpus).unwrap();

    let address_replay = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--mc",
            "OverloadedFuzzTest",
            "--mt",
            r"^testFuzz_collision\(address\)$",
        ])
        .assert_failure();
    let stdout = String::from_utf8_lossy(&address_replay.get_output().stdout);
    assert!(stdout.contains("[FAIL: ADDRESS_BUG; counterexample:"), "{stdout}");

    let uint_replay = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--mc",
            "OverloadedFuzzTest",
            "--mt",
            r"^testFuzz_collision\(uint256\)$",
        ])
        .assert_failure();
    let stdout = String::from_utf8_lossy(&uint_replay.get_output().stdout);
    assert!(stdout.contains("[FAIL: UINT_BUG; counterexample:"), "{stdout}");

    prj.add_test(
        "OverloadedFuzz.t.sol",
        r#"
contract OverloadedFuzzTest {
    function testFuzz_collision(address) external pure {
        revert("ADDRESS_BUG");
    }
}
   "#,
    );
    let address_replay = cmd
        .forge_fuse()
        .args(["fuzz", "replay", "--mc", "OverloadedFuzzTest", "--mt", "testFuzz_collision"])
        .assert_failure();
    let stdout = String::from_utf8_lossy(&address_replay.get_output().stdout);
    assert!(stdout.contains("[FAIL: ADDRESS_BUG; counterexample:"), "{stdout}");
    assert!(address_failure.exists());
    assert!(!failure_root.join("testFuzz_collision").exists());
    assert!(corpus_root.join("OverloadedFuzzTest").join(&address_name).exists());
    assert!(!corpus_root.join("OverloadedFuzzTest/testFuzz_collision").exists());

    prj.add_test(
        "OverloadedFuzz.t.sol",
        r#"
contract OverloadedFuzzTest {
    function testFuzz_collision(address) external pure {
        revert("ADDRESS_BUG");
    }

    function testFuzz_collision(uint256) external pure {
        revert("UINT_BUG");
    }
}
   "#,
    );
    std::fs::rename(&address_failure, failure_root.join("testFuzz_collision")).unwrap();
    std::fs::remove_file(&uint_failure).unwrap();

    let mismatched_legacy_replay = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--mc",
            "OverloadedFuzzTest",
            "--mt",
            r"^testFuzz_collision\(uint256\)$",
        ])
        .assert_success();
    let stdout = String::from_utf8_lossy(&mismatched_legacy_replay.get_output().stdout);
    assert!(stdout.contains("no persisted fuzz failure found"), "{stdout}");

    let legacy_replay = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--mc",
            "OverloadedFuzzTest",
            "--mt",
            r"^testFuzz_collision\(address\)$",
        ])
        .assert_failure();
    let stdout = String::from_utf8_lossy(&legacy_replay.get_output().stdout);
    assert!(stdout.contains("[FAIL: ADDRESS_BUG; counterexample:"), "{stdout}");
}

#[forgetest_init]
fn forge_fuzz_replays_explicit_failure_file(prj: _, cmd: _) {
    prj.add_test(
        "ForgeExplicitFuzzReplay.t.sol",
        r#"
library ForgeExplicitFuzzReplayLibrary {
    function fail() external pure {
        revert("boom");
    }
}

contract ForgeExplicitFuzzReplayTest {
    function testFuzz_failure(uint256) public pure {
        ForgeExplicitFuzzReplayLibrary.fail();
    }

    function testFuzz_other(uint256) public pure {
        revert("other boom");
    }
}
   "#,
    );

    cmd.args([
        "test",
        "--match-contract",
        "ForgeExplicitFuzzReplayTest",
        "--match-test",
        "testFuzz_failure",
        "--fuzz-runs",
        "1",
        "--fuzz-seed",
        "1",
    ])
    .assert_failure();

    let canonical =
        prj.root().join("cache/fuzz/failures/ForgeExplicitFuzzReplayTest/testFuzz_failure");
    let explicit = prj.root().join("explicit-fuzz-failure.json");
    std::fs::rename(&canonical, &explicit).unwrap();
    let original = std::fs::read(&explicit).unwrap();
    let persisted: BaseCounterExample = serde_json::from_slice(&original).unwrap();
    let failing_value = U256::from_be_slice(&persisted.calldata[4..36]);
    let mut other_failure = persisted.clone();
    let mut other_calldata = other_failure.calldata.to_vec();
    other_calldata[..4].copy_from_slice(&keccak256("testFuzz_other(uint256)").as_slice()[..4]);
    other_failure.calldata = other_calldata.into();
    std::fs::write(
        prj.root().join("cache/fuzz/failures/ForgeExplicitFuzzReplayTest/testFuzz_other"),
        serde_json::to_vec(&other_failure).unwrap(),
    )
    .unwrap();

    let missing = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--match-contract",
            "ForgeExplicitFuzzReplayTest",
            "--match-test",
            "testFuzz_failure",
        ])
        .assert_success();
    let stdout = String::from_utf8_lossy(&missing.get_output().stdout);
    assert!(stdout.contains("no persisted fuzz failure found"), "{stdout}");

    let replay = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--match-contract",
            "ForgeExplicitFuzzReplayTest",
            "--match-test",
            "testFuzz_failure",
            "--fuzz-input-file",
            "explicit-fuzz-failure.json",
        ])
        .assert_failure();
    let stdout = String::from_utf8_lossy(&replay.get_output().stdout);
    assert!(stdout.contains("[FAIL: boom; counterexample:"), "{stdout}");

    let mismatch = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--match-contract",
            "ForgeExplicitFuzzReplayTest",
            "--match-test",
            "testFuzz_other",
            "--fuzz-input-file",
        ])
        .arg(&explicit)
        .assert_failure();
    let stderr = String::from_utf8_lossy(&mismatch.get_output().stderr);
    assert!(stderr.contains("does not match any selected stateless fuzz test"), "{stderr}");

    let short = prj.root().join("short-fuzz-failure.json");
    let mut short_failure = persisted;
    short_failure.calldata = bytes!("12");
    std::fs::write(&short, serde_json::to_vec(&short_failure).unwrap()).unwrap();
    let output = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--match-contract",
            "ForgeExplicitFuzzReplayTest",
            "--match-test",
            "testFuzz_failure",
            "--fuzz-input-file",
        ])
        .arg(&short)
        .assert_failure();
    let stderr = String::from_utf8_lossy(&output.get_output().stderr);
    assert!(stderr.contains("calldata shorter than a 4-byte selector"), "{stderr}");

    for args in [
        &["test", "--list", "--fuzz-input-file"][..],
        &["fuzz", "replay", "--list", "--fuzz-input-file"][..],
    ] {
        let output = cmd.forge_fuse().args(args).arg(&explicit).assert_failure();
        let stderr = String::from_utf8_lossy(&output.get_output().stderr);
        assert!(
            stderr.contains("cannot be used with")
                && stderr.contains("--list")
                && stderr.contains("--fuzz-input-file"),
            "{stderr}"
        );
    }

    prj.add_test(
        "ForgeExplicitFuzzReplayDuplicate.t.sol",
        r#"
contract ForgeExplicitFuzzReplayDuplicateTest {
    function testFuzz_failure(uint256 value) public pure {
        value;
    }
}
   "#,
    );
    let output = cmd
        .forge_fuse()
        .args(["fuzz", "replay", "--match-test", "testFuzz_failure", "--fuzz-input-file"])
        .arg(&explicit)
        .assert_failure();
    let stderr = String::from_utf8_lossy(&output.get_output().stderr);
    assert!(
        stderr.contains("matches 2 selected stateless fuzz tests; replay requires exactly one"),
        "{stderr}"
    );

    let broad = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--match-contract",
            "ForgeExplicitFuzzReplayTest",
            "--fuzz-input-file",
        ])
        .arg(&explicit)
        .assert_failure();
    let stdout = String::from_utf8_lossy(&broad.get_output().stdout);
    assert!(stdout.contains("[FAIL: boom; counterexample:"), "{stdout}");
    assert!(stdout.contains("[FAIL: other boom; counterexample:"), "{stdout}");

    prj.add_test(
        "ForgeExplicitFuzzReplay.t.sol",
        &format!(
            r#"
contract ForgeExplicitFuzzReplayTest {{
    function testFuzz_failure(uint256 value) public pure {{
        require(value != {failing_value}, "boom");
    }}

    function testFuzz_other(uint256 value) public pure {{
        value;
    }}
}}
   "#
        ),
    );

    cmd.forge_fuse()
        .args([
            "test",
            "--match-contract",
            "ForgeExplicitFuzzReplayTest",
            "--match-test",
            "testFuzz_failure",
            "--fuzz-runs",
            "1",
            "--fuzz-seed",
            "2",
            "--fuzz-input-file",
        ])
        .arg(&explicit)
        .assert_failure();
    assert_eq!(std::fs::read(&explicit).unwrap(), original);
    assert!(canonical.is_file());

    let missing_explicit = prj.root().join("missing-fuzz-failure.json");
    let output = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--match-contract",
            "ForgeExplicitFuzzReplayTest",
            "--match-test",
            "testFuzz_failure",
            "--fuzz-input-file",
        ])
        .arg(&missing_explicit)
        .assert_failure();
    let stderr = String::from_utf8_lossy(&output.get_output().stderr);
    let stderr = stderr.replace('\\', "/").replace("//", "/");
    assert!(
        stderr.contains(&missing_explicit.display().to_string().replace('\\', "/")),
        "{stderr}"
    );

    let malformed = prj.root().join("malformed-fuzz-failure.json");
    std::fs::write(&malformed, "not json").unwrap();
    let output = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--match-contract",
            "ForgeExplicitFuzzReplayTest",
            "--match-test",
            "testFuzz_failure",
            "--fuzz-input-file",
        ])
        .arg(&malformed)
        .assert_failure();
    let stderr = String::from_utf8_lossy(&output.get_output().stderr);
    let stderr = stderr.replace('\\', "/").replace("//", "/");
    assert!(stderr.contains(&malformed.display().to_string().replace('\\', "/")), "{stderr}");

    let output = cmd
        .forge_fuse()
        .args(["test", "--fuzz-run", "1", "--fuzz-input-file"])
        .arg(&explicit)
        .assert_failure();
    let stderr = String::from_utf8_lossy(&output.get_output().stderr);
    assert!(stderr.contains("cannot be used with '--fuzz-input-file"), "{stderr}");

    prj.update_config(|config| config.fuzz.run = Some(1));
    let output = cmd
        .forge_fuse()
        .args([
            "test",
            "--match-contract",
            "ForgeExplicitFuzzReplayTest",
            "--match-test",
            "testFuzz_failure",
            "--fuzz-input-file",
        ])
        .arg(&explicit)
        .assert_failure();
    let stdout = String::from_utf8_lossy(&output.get_output().stdout);
    assert!(stdout.contains("cannot be combined with `fuzz.run`"), "{stdout}");

    prj.update_config(|config| config.fuzz.run = None);
    std::fs::write(
        prj.root().join("cache/test-failures"),
        r#"{"version":1,"failures":[{"contract":"test/ForgeExplicitFuzzReplay.t.sol:ForgeExplicitFuzzReplayTest","test":"testFuzz_other(uint256)"}]}"#,
    )
    .unwrap();
    let output = cmd
        .forge_fuse()
        .args(["test", "--rerun", "--fuzz-input-file"])
        .arg(&explicit)
        .assert_failure();
    let stderr = String::from_utf8_lossy(&output.get_output().stderr);
    assert!(stderr.contains("does not match any selected stateless fuzz test"), "{stderr}");
}

#[forgetest_init]
fn forge_fuzz_replay_rejects_multiple_input_sources(cmd: _) {
    let output = cmd
        .args(["fuzz", "replay", "--corpus-dir", "corpus", "--fuzz-input-file", "failure.json"])
        .assert_failure();
    let stderr = String::from_utf8_lossy(&output.get_output().stderr);
    assert!(stderr.contains("cannot be combined with `--corpus-dir`"), "{stderr}");
}

#[forgetest_init]
fn forge_fuzz_replay_rejects_watch(cmd: _) {
    let output = cmd.args(["fuzz", "replay", "--watch"]).assert_failure();
    let stderr = String::from_utf8(output.get_output().stderr.clone()).unwrap();
    assert!(stderr.contains("unexpected argument '--watch'"), "{stderr}");
}

#[forgetest_init]
fn forge_fuzz_run_honors_configured_invariant_workers(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 4;
        config.invariant.depth = 1;
        config.invariant.workers =
            foundry_config::InvariantWorkers::Fixed(std::num::NonZeroUsize::new(4).unwrap());
        config.fuzz.seed = Some(U256::ZERO);
    });
    prj.add_test(
        "ForgeFuzzRunInvariantWorkers.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ForgeFuzzRunInvariantWorkersTarget {
    uint256 public counter;

    function bump() public {
        counter++;
    }
}

contract ForgeFuzzRunInvariantWorkersTest is Test {
    ForgeFuzzRunInvariantWorkersTarget target;

    function setUp() public {
        target = new ForgeFuzzRunInvariantWorkersTarget();
        targetContract(address(target));
    }

    function invariant_break() public view {
        require(target.counter() == 0, "broken");
    }
}
   "#,
    );

    let output = cmd.args(["fuzz", "run", "--json", "--mt", "invariant_break"]).assert_failure();
    let json: serde_json::Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
    let suite = json.as_object().unwrap().values().next().unwrap();
    let tests = suite["test_results"].as_object().unwrap();
    let result = tests.values().next().unwrap();
    let kind = &result["kind"]["Invariant"];
    assert_eq!(kind["workers"], 4, "{json}");
}

// `forge fuzz replay` (without `--corpus-dir`) must not start a fresh invariant
// campaign when there is no persisted failure to replay; it should skip instead.
#[forgetest_init]
fn forge_fuzz_replay_invariant_skips_without_persisted_failure(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzReplayInvariant.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ForgeFuzzReplayInvariantTest is Test {
    uint256 total;

    function setUp() public {
        targetContract(address(this));
    }

    function doThing(uint256 x) public {
        total += x;
    }

    function invariant_holds() public view {
        assertGe(total, 0);
    }
}
   "#,
    );

    cmd.args(["fuzz", "replay", "--mc", "ForgeFuzzReplayInvariantTest"])
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/ForgeFuzzReplayInvariant.t.sol:ForgeFuzzReplayInvariantTest
[SKIP: no persisted invariant failure reproduced for invariant_holds] invariant_holds() ([GAS])
Suite result: ok. 0 passed; 0 failed; 1 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 0 failed, 1 skipped (1 total tests)

"#]]);
}

#[forgetest_init]
fn forge_fuzz_replay_replays_persisted_fuzz_failure(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.runs = 32;
        config.fuzz.seed = Some(U256::from(100u32));
    });
    prj.add_test(
        "ForgeFuzzReplayFailure.t.sol",
        r#"
contract ForgeFuzzReplayFailureTest {
    function test_unit() public pure {}

    function testFuzz_reverts(uint256 value) public pure {
        require(value > 200);
    }
}
   "#,
    );

    cmd.args(["fuzz", "run", "--mc", "ForgeFuzzReplayFailureTest", "-q"]).assert_failure();

    // Legacy stateless failure artifacts only stored calldata and decoded arguments.
    let failure_path =
        prj.root().join("cache/fuzz/failures/ForgeFuzzReplayFailureTest/testFuzz_reverts");
    let mut failure: Value =
        serde_json::from_str(&std::fs::read_to_string(&failure_path).unwrap()).unwrap();
    let persisted = serde_json::from_value::<BaseCounterExample>(failure.clone()).unwrap();
    let persisted_value = U256::from_be_slice(&persisted.calldata[4..]);
    let failure = failure.as_object_mut().unwrap();
    failure.remove("sender");
    failure.remove("addr");
    failure.remove("value");
    std::fs::write(&failure_path, serde_json::to_vec_pretty(failure).unwrap()).unwrap();

    cmd.forge_fuse()
        .args(["fuzz", "replay", "--mc", "ForgeFuzzReplayFailureTest", "-vvv"])
        .assert_failure()
        .stdout_eq(format!(
            r#"...
[FAIL: EvmError: Revert; counterexample: calldata={calldata} args=[{persisted_value}]] testFuzz_reverts(uint256) (runs: 0, [AVG_GAS])
Traces:
  [[..]] ForgeFuzzReplayFailureTest::testFuzz_reverts({persisted_value})
...
[SKIP: not runnable in replay mode] test_unit() ([GAS])
...
"#,
            calldata = persisted.calldata,
        ));
}

#[forgetest_init]
fn stateless_fuzz_does_not_persist_skips(prj: _, cmd: _) {
    let corpus_root = prj.root().join("fuzz_corpus");
    prj.update_config(|config| {
        config.fuzz.runs = 1;
        config.fuzz.seed = Some(U256::ONE);
        config.fuzz.corpus.corpus_dir = Some(corpus_root.clone());
    });
    prj.add_test(
        "StatelessSkip.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract StatelessSkipTest is Test {
    function testFuzz_skip(uint256) public {
        vm.skip(true);
    }
}
   "#,
    );

    cmd.args(["test", "--mt", "testFuzz_skip", "-q"]).assert_success();

    assert!(!has_regular_file(&corpus_root));
}

#[forgetest_init]
fn stateless_fuzz_does_not_persist_assume_rejects(prj: _, cmd: _) {
    let corpus_root = prj.root().join("fuzz_corpus");
    prj.update_config(|config| {
        config.fuzz.runs = 1;
        config.fuzz.max_test_rejects = 1;
        config.fuzz.seed = Some(U256::ONE);
        config.fuzz.corpus.corpus_dir = Some(corpus_root.clone());
    });
    prj.add_test(
        "StatelessAssumeReject.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract StatelessAssumeRejectTest is Test {
    function testFuzz_assume(uint256) public view {
        vm.assume(false);
    }
}
   "#,
    );

    cmd.args(["test", "--mt", "testFuzz_assume", "-q"]).assert_failure();

    assert!(!has_regular_file(&corpus_root));
}

#[forgetest_init]
fn stateless_fuzz_preserves_payable_value(prj: _, cmd: _) {
    let corpus_root = prj.root().join("fuzz_corpus");
    let frontier_root = prj.root().join("fuzz_frontiers");
    prj.update_config(|config| {
        config.initial_balance = U256::from(7);
        config.fuzz.runs = 1;
        config.fuzz.seed = Some(U256::from(42));
        config.fuzz.corpus.payable_value_weight = 100;
        config.fuzz.corpus.corpus_dir = Some(corpus_root.clone());
        config.fuzz.corpus.frontier_dir = Some(frontier_root.clone());
    });
    prj.add_test(
        "StatelessPayableValue.t.sol",
        r#"
contract StatelessPayableValueTest {
    function testFuzz_payable(uint256 value) public payable {
        value;
        require(msg.value == 0, "received value");
    }
}
   "#,
    );

    cmd.args(["test", "--mt", "testFuzz_payable", "-q"]).assert_failure();

    let failure_path =
        prj.root().join("cache/fuzz/failures/StatelessPayableValueTest/testFuzz_payable");
    let failure: BaseCounterExample =
        serde_json::from_str(&std::fs::read_to_string(failure_path).unwrap()).unwrap();
    assert_eq!(failure.value, Some(U256::from(7)));
    let sender = failure.sender.unwrap();
    let target = failure.addr.unwrap();

    let corpus_path = find_first_json(
        &corpus_root.join("StatelessPayableValueTest/testFuzz_payable/worker0/corpus"),
    );
    let corpus: Value =
        serde_json::from_str(&std::fs::read_to_string(corpus_path).unwrap()).unwrap();
    let corpus_tx = &corpus[0];
    assert_eq!(corpus_tx["value"], "0x7");
    assert_eq!(corpus_tx["sender"].as_str().unwrap().parse(), Ok(sender));
    assert_eq!(corpus_tx["target"].as_str().unwrap().parse(), Ok(target));

    let frontier_path =
        frontier_root.join("StatelessPayableValueTest/testFuzz_payable/branch-frontiers.json");
    let frontier: Value =
        serde_json::from_str(&std::fs::read_to_string(frontier_path).unwrap()).unwrap();
    let frontier_tx = &frontier["frontiers"][0]["sequence"][0];
    assert_eq!(frontier_tx["value"], "0x7");
    assert_eq!(frontier_tx["sender"].as_str().unwrap().parse(), Ok(sender));
    assert_eq!(frontier_tx["target"].as_str().unwrap().parse(), Ok(target));
    assert_eq!(frontier_tx["calldata"], corpus_tx["calldata"]);
    // The failure keeps the value while its argument is minimized.
    assert_eq!(failure.calldata[4..], [0; 32]);

    let replay = cmd
        .forge_fuse()
        .args(["fuzz", "replay", "--mt", "testFuzz_payable", "-vvv"])
        .assert_failure();
    let stdout = String::from_utf8(replay.get_output().stdout.clone()).unwrap();
    assert!(stdout.contains("received value"), "{stdout}");
}

#[forgetest_init]
fn forge_fuzz_show_marks_selector_ambiguous_contracts(prj: _, cmd: _) {
    prj.add_source(
        "SelectorTwins.sol",
        r#"
contract Alpha {
    function collide(uint256 value) external pure returns (uint256) {
        return value;
    }
}

contract Beta {
    uint256 public stored;

    function collide(uint256 value) external view {
        require(stored != value);
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let alpha_abi = artifact_abi(prj.root(), "out/SelectorTwins.sol/Alpha.json");
    let calldata = calldata_for(&alpha_abi, "collide", 42);
    let corpus = prj.root().join("corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-00000000be7a-1.json", &calldata);

    let show = cmd.forge_fuse().args(["fuzz", "show", "corpus"]).assert_success();
    let stdout = String::from_utf8(show.get_output().stdout.clone()).unwrap();
    assert!(stdout.contains("  0: collide(42) "), "{stdout}");
    assert!(stdout.contains(" ambiguous=[Alpha,Beta]"), "{stdout}");
    assert!(!stdout.contains("Alpha.collide(42)"), "{stdout}");
    assert!(!stdout.contains("Beta.collide(42)"), "{stdout}");

    let json =
        cmd.forge_fuse().args(["fuzz", "show", "corpus", "--format", "json"]).assert_success();
    let stdout = String::from_utf8(json.get_output().stdout.clone()).unwrap();
    let entries: Value = serde_json::from_str(&stdout).unwrap();
    let decoded = &entries[0]["sequence"][0]["decoded"];
    assert!(decoded.get("contract").is_none(), "{decoded}");
    assert_eq!(decoded["signature"], "collide(uint256)");
    assert_eq!(decoded["call"], "collide(42)");
    assert_eq!(decoded["ambiguous_contracts"], serde_json::json!(["Alpha", "Beta"]));
}

#[forgetest_init]
fn forge_fuzz_replay_does_not_fuzz_after_assume_reject(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.runs = 32;
        config.fuzz.seed = Some(U256::from(100u32));
    });
    prj.add_test(
        "ForgeFuzzReplayAssumeReject.t.sol",
        r#"
contract ForgeFuzzReplayAssumeRejectTest {
    function testFuzz_reverts(uint256 value) public pure {
        require(value > 200);
    }
}
   "#,
    );

    cmd.args(["fuzz", "run", "--mc", "ForgeFuzzReplayAssumeRejectTest", "-q"]).assert_failure();

    let failure_path =
        prj.root().join("cache/fuzz/failures/ForgeFuzzReplayAssumeRejectTest/testFuzz_reverts");
    let failure =
        serde_json::from_slice::<BaseCounterExample>(&std::fs::read(failure_path).unwrap())
            .unwrap();
    let persisted_value = U256::from_be_slice(&failure.calldata[4..]);

    prj.add_test(
        "ForgeFuzzReplayAssumeReject.t.sol",
        &format!(
            r#"
interface Vm {{
    function assume(bool) external;
}}

contract ForgeFuzzReplayAssumeRejectTest {{
    Vm internal constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function testFuzz_reverts(uint256 value) public {{
        vm.assume(value != {persisted_value});
        require(false, "fresh unrelated failure");
    }}
}}
   "#
        ),
    );

    cmd.forge_fuse()
        .args(["fuzz", "replay", "--mc", "ForgeFuzzReplayAssumeRejectTest"])
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/ForgeFuzzReplayAssumeReject.t.sol:ForgeFuzzReplayAssumeRejectTest
[SKIP: persisted fuzz failure rejected by `vm.assume`] testFuzz_reverts(uint256) (runs: 0, [AVG_GAS])
Suite result: ok. 0 passed; 0 failed; 1 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 0 failed, 1 skipped (1 total tests)

"#]]);
}

// Tests that a persisted failure rejected by `vm.assume` does not count against
// `max_test_rejects`.
#[forgetest]
fn fuzz_persisted_failure_reject_not_counted(prj: _, cmd: _) {
    // 64 runs keep the campaign on a single worker, so the reject count does not depend on the CPU.
    prj.update_config(|config| {
        config.fuzz.runs = 64;
        config.fuzz.seed = Some(U256::from(7u32));
    });
    let test = |body: &str| {
        format!(
            r#"
interface Vm {{
    function assume(bool) external;
}}

contract PersistedRejectTest {{
    Vm internal constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function testFuzz_reject(uint256 value) public {{
        {body}
    }}
}}
"#
        )
    };
    let failure_path = prj.root().join("cache/fuzz/failures/PersistedRejectTest/testFuzz_reject");

    // Persist a failing value, then reject it.
    prj.add_test("PersistedReject.t.sol", &test("require(value % 4 != 0);"));
    cmd.args(["test"]).assert_failure();
    prj.add_test("PersistedReject.t.sol", &test("vm.assume(value % 4 != 0);"));

    // The campaign rejects exactly 20 fresh inputs with this seed.
    prj.update_config(|config| config.fuzz.max_test_rejects = 20);
    cmd.forge_fuse().args(["test"]).assert_success().stdout_eq(str![[r#"
...
[PASS] testFuzz_reject(uint256) (runs: 64, [AVG_GAS])
...
"#]]);

    // Without the persisted failure, one reject fewer is not enough, so the boundary is exact.
    std::fs::remove_file(&failure_path).unwrap();
    prj.update_config(|config| config.fuzz.max_test_rejects = 19);
    cmd.forge_fuse().args(["test"]).assert_failure().stdout_eq(str![[r#"
...
[FAIL: `vm.assume` rejected too many inputs (19 allowed)] testFuzz_reject(uint256) [..]
...
"#]]);
}

#[forgetest_init]
fn forge_fuzz_replay_treats_persisted_skip_as_skip(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.runs = 32;
        config.fuzz.seed = Some(U256::from(100u32));
    });
    prj.add_test(
        "ForgeFuzzReplaySkip.t.sol",
        r#"
contract ForgeFuzzReplaySkipTest {
    function testFuzz_reverts(uint256 value) public pure {
        require(value > 200);
    }
}
   "#,
    );

    cmd.args(["fuzz", "run", "--mc", "ForgeFuzzReplaySkipTest", "-q"]).assert_failure();

    prj.add_test(
        "ForgeFuzzReplaySkip.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ForgeFuzzReplaySkipTest is Test {
    function testFuzz_reverts(uint256 value) public {
        value;
        vm.skip(true, "disabled");
    }
}
   "#,
    );

    let replay = cmd
        .forge_fuse()
        .args(["fuzz", "replay", "--mc", "ForgeFuzzReplaySkipTest"])
        .assert_success();
    let stdout = String::from_utf8(replay.get_output().stdout.clone()).unwrap();
    assert!(stdout.contains("[SKIP: disabled] testFuzz_reverts(uint256)"), "{stdout}");
    assert!(!stdout.contains("[FAIL"), "{stdout}");
}

#[forgetest_init]
fn forge_fuzz_replay_does_not_treat_user_skip_payload_as_skip(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.runs = 32;
        config.fuzz.seed = Some(U256::from(100u32));
    });
    prj.add_test(
        "ForgeFuzzReplayUserSkipPayload.t.sol",
        r#"
contract ForgeFuzzReplayUserSkipPayloadTest {
    function testFuzz_reverts(uint256 value) public pure {
        require(value > 200);
    }
}
   "#,
    );

    cmd.args(["fuzz", "run", "--mc", "ForgeFuzzReplayUserSkipPayloadTest", "-q"]).assert_failure();

    prj.add_test(
        "ForgeFuzzReplayUserSkipPayload.t.sol",
        r#"
contract ForgeFuzzReplayUserSkipPayloadTest {
    function testFuzz_reverts(uint256 value) public pure {
        value;
        bytes memory reason = bytes("FOUNDRY::SKIPnot cheatcode");
        assembly {
            revert(add(reason, 32), mload(reason))
        }
    }
}
   "#,
    );

    let replay = cmd
        .forge_fuse()
        .args(["fuzz", "replay", "--mc", "ForgeFuzzReplayUserSkipPayloadTest"])
        .assert_failure();
    let stdout = String::from_utf8(replay.get_output().stdout.clone()).unwrap();
    assert!(stdout.contains("[FAIL:"), "{stdout}");
    assert!(!stdout.contains("[SKIP: not cheatcode]"), "{stdout}");
}

#[forgetest_init]
fn forge_fuzz_junit_output_stays_xml_only_on_failure(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.runs = 1;
        config.fuzz.seed = Some(U256::from(100u32));
    });
    prj.add_test(
        "ForgeFuzzJunitFailure.t.sol",
        r#"
contract ForgeFuzzJunitFailureTest {
    function testFuzz_reverts(uint256 value) public pure {
        value;
        require(false);
    }
}
   "#,
    );

    let run = cmd
        .forge_fuse()
        .args(["fuzz", "run", "--junit", "--mc", "ForgeFuzzJunitFailureTest"])
        .assert_failure();
    let stdout = String::from_utf8(run.get_output().stdout.clone()).unwrap();
    assert!(stdout.contains("<testsuites"), "{stdout}");
    assert!(!stdout.contains("Failing tests:"), "{stdout}");

    let replay = cmd
        .forge_fuse()
        .args(["fuzz", "replay", "--junit", "--mc", "ForgeFuzzJunitFailureTest"])
        .assert_failure();
    let stdout = String::from_utf8(replay.get_output().stdout.clone()).unwrap();
    assert!(stdout.contains("<testsuites"), "{stdout}");
    assert!(!stdout.contains("Failing tests:"), "{stdout}");
}

#[forgetest_init]
fn forge_fuzz_list_only_shows_runnable_tests(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzList.t.sol",
        r#"
contract ForgeFuzzListTest {
    function test_unit() public {}
    function testFuzz_value(uint256 value) public pure {
        value;
    }
    function invariant_ok() public pure {}
    function table_row() public pure {}
}
   "#,
    );

    cmd.args(["fuzz", "run", "--list", "--mc", "ForgeFuzzListTest"]).assert_success().stdout_eq(
        str![[r#"[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
test/ForgeFuzzList.t.sol
  ForgeFuzzListTest
    invariant_ok
    testFuzz_value


"#]],
    );
}

#[forgetest_init]
fn forge_fuzz_run_warns_for_invariant_only_flag_on_fuzz_only_match(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzRunWarnings.t.sol",
        r#"
contract ForgeFuzzRunWarningsTest {
    function testFuzz_value(uint256 value) public pure {
        value;
    }
}
   "#,
    );

    let output = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "run",
            "--match-contract",
            "ForgeFuzzRunWarningsTest",
            "--match-test",
            "testFuzz",
            "--runs",
            "1",
            "--depth",
            "5",
        ])
        .assert_success();
    let stderr = String::from_utf8(output.get_output().stderr.clone()).unwrap();
    assert!(
        stderr.contains(
            "`--depth` only applies to invariant tests; no matched invariant tests were found."
        ),
        "{stderr}"
    );
}

#[forgetest_init]
fn forge_fuzz_run_captures_stateful_branch_frontiers(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzRunStatefulFrontiers.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract StatefulFrontierTarget {
    uint256 public phase;
    uint256 public marker;

    function advance(uint256 value) external {
        if (phase == 0) {
            marker = value < 100 ? 1 : 2;
            phase = 1;
        } else if (phase == 1) {
            marker = value == 123456789 ? 3 : 4;
            phase = 2;
        }
    }
}

contract ForgeFuzzRunStatefulFrontiersTest is Test {
    function setUp() public {
        targetContract(address(new StatefulFrontierTarget()));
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
            "ForgeFuzzRunStatefulFrontiersTest",
            "--match-test",
            "invariant",
            "--runs",
            "1",
            "--depth",
            "3",
            "--seed",
            "0x1234",
            "--threads",
            "1",
            "--frontier-dir",
            "stateful_frontiers",
        ])
        .assert_success();

    let frontier_path = find_first_json(&prj.root().join("stateful_frontiers"));
    let artifact: Value = serde_json::from_slice(
        &std::fs::read(&frontier_path)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", frontier_path.display())),
    )
    .unwrap();
    assert_eq!(artifact["schema"], "foundry:fuzz.branch-frontiers@v2");
    assert_eq!(artifact["version"], 2);
    assert_eq!(artifact["test"], "invariant_ok()");

    let sequences = artifact["sequences"].as_array().unwrap();
    assert!(!sequences.is_empty(), "{artifact:#}");
    let frontiers = artifact["frontiers"].as_array().unwrap();
    assert!(!frontiers.is_empty(), "{artifact:#}");
    assert!(frontiers.iter().any(|frontier| frontier["call_index"] == 1), "{artifact:#}");
    for frontier in frontiers {
        let call_index = frontier["call_index"].as_u64().unwrap() as usize;
        let sequence_index = frontier["sequence_index"].as_u64().unwrap() as usize;
        let sequence = sequences[sequence_index].as_array().unwrap();
        assert!(sequence.len() > call_index, "{frontier:#}");
    }

    prj.update_config(|config| config.invariant.call_override = true);
    let output = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "run",
            "--match-contract",
            "ForgeFuzzRunStatefulFrontiersTest",
            "--match-test",
            "invariant",
            "--runs",
            "1",
            "--depth",
            "1",
            "--threads",
            "1",
            "--frontier-dir",
            "override_frontiers",
        ])
        .assert_success()
        .get_output()
        .clone();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(
            "Invariant frontier capture does not support `invariant.call_override`; running the \
             campaign without writing frontier artifacts."
        ),
        "stdout={stdout}\nstderr={stderr}"
    );
    assert!(!prj.root().join("override_frontiers").exists());
}

#[forgetest_init]
fn forge_fuzz_run_isolates_unmerged_invariant_frontiers(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzRunIsolatedFrontiers.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract IsolatedFrontierTarget {
    uint256 public marker;

    function step(uint256 value) external {
        marker = value < 100 ? 1 : 2;
    }
}

contract ForgeFuzzRunIsolatedFrontiersTest is Test {
    function setUp() public {
        targetContract(address(new IsolatedFrontierTarget()));
    }

    function invariant_one() public pure {}

    /// forge-config: default.invariant.depth = 1
    function invariant_two() public pure {}
}
"#,
    );

    cmd.forge_fuse()
        .args([
            "fuzz",
            "run",
            "--match-contract",
            "ForgeFuzzRunIsolatedFrontiersTest",
            "--runs",
            "1",
            "--depth",
            "2",
            "--seed",
            "0x1234",
            "--threads",
            "2",
            "--frontier-dir",
            "isolated_frontiers",
        ])
        .assert_success();

    let frontier_paths = find_json_files(&prj.root().join("isolated_frontiers"));
    assert_eq!(frontier_paths.len(), 2);
    let mut captured = BTreeSet::new();
    for frontier_path in frontier_paths {
        let artifact: Value = serde_json::from_slice(
            &std::fs::read(&frontier_path)
                .unwrap_or_else(|err| panic!("failed to read {}: {err}", frontier_path.display())),
        )
        .unwrap();
        captured.insert(artifact["test"].as_str().unwrap().to_string());
    }
    assert_eq!(
        captured,
        BTreeSet::from(["invariant_one()".to_string(), "invariant_two()".to_string()])
    );

    cmd.forge_fuse()
        .args([
            "fuzz",
            "run",
            "--match-contract",
            "ForgeFuzzRunIsolatedFrontiersTest",
            "--match-test",
            "invariant_two",
            "--runs",
            "1",
            "--depth",
            "2",
            "--seed",
            "0x1234",
            "--threads",
            "1",
            "--frontier-dir",
            "filtered_isolated_frontiers",
        ])
        .assert_success();
    let filtered_paths = find_json_files(&prj.root().join("filtered_isolated_frontiers"));
    assert_eq!(filtered_paths.len(), 1);
    let artifact: Value =
        serde_json::from_slice(&std::fs::read(&filtered_paths[0]).unwrap()).unwrap();
    assert_eq!(artifact["test"], "invariant_two()");
}

#[forgetest_init]
fn forge_fuzz_run_frontiers_keep_reverted_environment_prefix(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzRunRevertedFrontier.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ForgeFuzzRunRevertedFrontierTest is Test {
    uint256 public marker;

    function setUp() public {
        vm.warp(1);
        targetContract(address(this));
        targetSender(address(this));
    }

    function advance(uint256 value) external {
        if (block.timestamp < 1000) {
            vm.warp(1000);
            revert("advance timestamp");
        }
        marker = value < 100 ? 1 : 2;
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
            "ForgeFuzzRunRevertedFrontierTest",
            "--match-test",
            "invariant",
            "--runs",
            "1",
            "--depth",
            "2",
            "--seed",
            "0x4321",
            "--threads",
            "1",
            "--frontier-dir",
            "reverted_frontiers",
            "--corpus-dir",
            "reverted_corpus",
        ])
        .assert_success();

    let frontier_path = find_first_json(&prj.root().join("reverted_frontiers"));
    let artifact: Value = serde_json::from_slice(
        &std::fs::read(&frontier_path)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", frontier_path.display())),
    )
    .unwrap();
    let frontier = artifact["frontiers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|frontier| frontier["call_index"] == 1)
        .unwrap_or_else(|| panic!("missing post-revert frontier in {artifact:#}"));
    let sequence_index = frontier["sequence_index"].as_u64().unwrap() as usize;
    assert_eq!(artifact["sequences"][sequence_index].as_array().unwrap().len(), 2);

    cmd.forge_fuse()
        .args([
            "fuzz",
            "run",
            "--match-contract",
            "ForgeFuzzRunRevertedFrontierTest",
            "--match-test",
            "invariant",
            "--runs",
            "1",
            "--depth",
            "2",
            "--seed",
            "0x4321",
            "--threads",
            "1",
            "--corpus-dir",
            "baseline_corpus",
        ])
        .assert_success();

    let read_corpus = |name: &str| {
        let dir = prj.root().join(name).join("ForgeFuzzRunRevertedFrontierTest/worker0/corpus");
        let mut entries = find_json_files(&dir)
            .into_iter()
            .map(|entry| std::fs::read_to_string(entry).unwrap())
            .collect::<Vec<_>>();
        entries.sort();
        entries
    };
    let captured = read_corpus("reverted_corpus");
    assert!(!captured.is_empty());
    assert_eq!(captured, read_corpus("baseline_corpus"));
}

#[forgetest_init]
fn forge_fuzz_run_runs_sets_invariant_runs(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzRunInvariantRuns.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ForgeFuzzRunInvariantRunsTest is Test {
    function setUp() public {
        targetContract(address(this));
    }

    function invariant_ok() public pure {}

    function targetTouch(uint256 value) external pure {
        value;
    }
}
   "#,
    );

    let output = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "run",
            "--match-contract",
            "ForgeFuzzRunInvariantRunsTest",
            "--match-test",
            "invariant",
            "--runs",
            "2",
            "--depth",
            "1",
        ])
        .assert_success();
    let stdout = String::from_utf8(output.get_output().stdout.clone()).unwrap();
    assert!(stdout.contains("[PASS] invariant_ok() (runs: 2"), "{stdout}");
}

#[forgetest_init]
fn forge_fuzz_run_does_not_warn_when_both_engines_match(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzRunBothEngines.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ForgeFuzzRunBothEnginesTest is Test {
    function setUp() public {
        targetContract(address(this));
    }

    function testFuzz_value(uint256 value) public pure {
        value;
    }

    function invariant_ok() public pure {}

    function targetTouch(uint256 value) external pure {
        value;
    }
}
   "#,
    );

    let output = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "run",
            "--match-contract",
            "ForgeFuzzRunBothEnginesTest",
            "--runs",
            "1",
            "--depth",
            "1",
            "--seed",
            "1",
        ])
        .assert_success();
    let stderr = String::from_utf8(output.get_output().stderr.clone()).unwrap();
    assert!(!stderr.contains("only applies"), "{stderr}");
}

#[forgetest_init]
fn forge_fuzz_run_positional_path_still_filters(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzRunPath.t.sol",
        r#"
contract ForgeFuzzRunPathTest {
    function testFuzz_value(uint256 value) public pure {
        value;
    }
}
   "#,
    );
    prj.add_test(
        "ForgeFuzzRunOtherPath.t.sol",
        r#"
contract ForgeFuzzRunOtherPathTest {
    function testFuzz_other(uint256 value) public pure {
        value;
    }
}
   "#,
    );

    let output = cmd
        .forge_fuse()
        .args(["fuzz", "run", "test/ForgeFuzzRunPath.t.sol", "--list"])
        .assert_success();
    let stdout = String::from_utf8(output.get_output().stdout.clone()).unwrap();
    assert!(stdout.contains("test/ForgeFuzzRunPath.t.sol"), "{stdout}");
    assert!(stdout.contains("testFuzz_value"), "{stdout}");
    assert!(!stdout.contains("ForgeFuzzRunOtherPath"), "{stdout}");
}

#[forgetest_init]
fn forge_showmap_skips_symbolic_tests(prj: _, cmd: _) {
    prj.add_test(
        "ForgeShowmapSymbolic.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ForgeShowmapSymbolicTest is Test {
    function check_symbolic(uint256 value) public pure {
        value;
    }
}
   "#,
    );

    let assert = cmd
        .args([
            "test",
            "--symbolic",
            "--showmap-out",
            "showmap",
            "--mc",
            "ForgeShowmapSymbolicTest",
        ])
        .assert_success();
    let stdout = String::from_utf8(assert.get_output().stdout.clone()).unwrap();
    assert!(
        stdout.contains("[SKIP: not runnable in showmap mode] check_symbolic(uint256)"),
        "{stdout}"
    );
}

#[forgetest_init]
fn forge_fuzz_show_corpus_files(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzShowTarget.t.sol",
        r#"
contract ForgeFuzzShowTargetTest {
    function testFuzz_setNumber(uint256 value) public pure {
        value;
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let corpus = prj.root().join("corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    let calldata = "0x938872f7000000000000000000000000000000000000000000000000000000000000002a";
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-000000000001-1.json", calldata);
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-000000000002-2.json", calldata);

    cmd.forge_fuse()
        .args(["fuzz", "show", "corpus"])
        .assert_success()
        .stdout_eq(str![[r#"
corpus/00000000-0000-0000-0000-000000000001-1.json (1 txs)
  0: ForgeFuzzShowTargetTest.testFuzz_setNumber(42) sender=0x0000000000000000000000000000000000000001 target=0x7FA9385bE102ac3EAc297483Dd6233D62b3e1496 value=0
corpus/00000000-0000-0000-0000-000000000002-2.json (1 txs)
  0: ForgeFuzzShowTargetTest.testFuzz_setNumber(42) sender=0x0000000000000000000000000000000000000001 target=0x7FA9385bE102ac3EAc297483Dd6233D62b3e1496 value=0

"#]]);

    let replay = cmd
        .forge_fuse()
        .args(["fuzz", "replay", "--mc", "ForgeFuzzShowTargetTest", "--corpus-dir", "corpus"])
        .assert_success();
    let stdout = String::from_utf8(replay.get_output().stdout.clone()).unwrap();
    assert!(stdout.contains("[PASS] testFuzz_setNumber(uint256) (replay: 2 entries"), "{stdout}");
}

#[forgetest_init]
fn forge_fuzz_cmin_keeps_coverage_adding_entries(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzCminTarget.t.sol",
        r#"
contract ForgeFuzzCminTargetTest {
    uint256 value;

    function testFuzz_branch(uint256 input) public {
        if (input == 1) {
            value = 1;
        }
        if (input == 2) {
            value = 2;
        }
        if (input == 3) {
            revert("boom");
        }
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi =
        artifact_abi(prj.root(), "out/ForgeFuzzCminTarget.t.sol/ForgeFuzzCminTargetTest.json");
    let one = calldata_for(&abi, "testFuzz_branch", 1);
    let two = calldata_for(&abi, "testFuzz_branch", 2);
    let three = calldata_for(&abi, "testFuzz_branch", 3);
    let corpus = prj.root().join("corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-000000000001-1.json", &one);
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-000000000002-2.json", &one);
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-000000000003-3.json", &two);
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-000000000004-4.json", &three);
    std::fs::write(corpus.join("00000000-0000-0000-0000-000000000005-5.json"), "[]").unwrap();

    let assert = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "cmin",
            "--mc",
            "ForgeFuzzCminTargetTest",
            "--mt",
            "testFuzz_branch",
            "corpus",
            "--corpus-out",
            "min-corpus",
        ])
        .assert_success();
    let stdout = String::from_utf8(assert.get_output().stdout.clone()).unwrap();
    let stderr = String::from_utf8(assert.get_output().stderr.clone()).unwrap();
    assert!(stdout.contains("minimized corpus: kept 2/5 entries in min-corpus"), "{stdout}");
    assert!(stderr.contains("skipped 2 entries or txs"), "{stderr}");
    assert_eq!(regular_file_count(&prj.root().join("min-corpus")), 2);

    cmd.forge_fuse()
        .args([
            "fuzz",
            "cmin",
            "--mc",
            "ForgeFuzzCminTargetTest",
            "--mt",
            "testFuzz_branch",
            "corpus",
            "--corpus-out",
            "min-corpus",
        ])
        .assert_failure();

    let preserve_corpus = prj.root().join("preserve-corpus");
    std::fs::create_dir_all(&preserve_corpus).unwrap();
    write_corpus_entry(&preserve_corpus, "00000000-0000-0000-0000-000000000001-1.json", &one);
    write_corpus_entry(&preserve_corpus, "00000000-0000-0000-0000-000000000002-2.json", &one);
    write_corpus_entry(&preserve_corpus, "00000000-0000-0000-0000-000000000003-3.json", &two);
    cmd.forge_fuse()
        .args([
            "test",
            "--mc",
            "ForgeFuzzCminTargetTest",
            "--mt",
            "testFuzz_branch",
            "--showmap-out",
            "showmap-before-cmin",
            "--showmap-corpus-dir",
            "preserve-corpus",
            "--showmap-trial",
            "t",
        ])
        .assert_success();
    cmd.forge_fuse()
        .args([
            "fuzz",
            "cmin",
            "--mc",
            "ForgeFuzzCminTargetTest",
            "--mt",
            "testFuzz_branch",
            "preserve-corpus",
            "--corpus-out",
            "min-preserve-corpus",
        ])
        .assert_success();
    cmd.forge_fuse()
        .args([
            "test",
            "--mc",
            "ForgeFuzzCminTargetTest",
            "--mt",
            "testFuzz_branch",
            "--showmap-out",
            "showmap-after-cmin",
            "--showmap-corpus-dir",
            "min-preserve-corpus",
            "--showmap-trial",
            "t",
        ])
        .assert_success();
    assert_eq!(
        showmap_edge_ids(&prj.root().join("showmap-before-cmin")),
        showmap_edge_ids(&prj.root().join("showmap-after-cmin"))
    );
}

#[forgetest_init]
fn forge_fuzz_cmin_keeps_hit_count_bucket_increases(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzCminBucketTarget.t.sol",
        r#"
contract ForgeFuzzCminBucketTargetTest {
    uint256 value;

    function testFuzz_reps(uint256 input) public {
        uint256 n = input % 5;
        for (uint256 i = 0; i < n; i++) {
            value = value + i + 1;
        }
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzCminBucketTarget.t.sol/ForgeFuzzCminBucketTargetTest.json",
    );
    let one = calldata_for(&abi, "testFuzz_reps", 1);
    let four = calldata_for(&abi, "testFuzz_reps", 4);
    let corpus = prj.root().join("corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-000000000001-1.json", &one);
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-000000000002-2.json", &four);

    let assert = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "cmin",
            "--mc",
            "ForgeFuzzCminBucketTargetTest",
            "--mt",
            "testFuzz_reps",
            "corpus",
            "--corpus-out",
            "min-corpus",
        ])
        .assert_success();
    let stdout = String::from_utf8(assert.get_output().stdout.clone()).unwrap();
    assert!(stdout.contains("minimized corpus: kept 2/2 entries in min-corpus"), "{stdout}");
    assert_eq!(regular_file_count(&prj.root().join("min-corpus")), 2);
}

#[forgetest_init]
fn forge_fuzz_cmin_handles_multiple_matched_targets(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzCminMultiTarget.t.sol",
        r#"
contract ForgeFuzzCminMultiTargetTest {
    uint256 left;
    uint256 right;

    function testFuzz_left(uint256 input) public {
        if (input == 1) {
            left = 1;
        }
    }

    function testFuzz_right(uint256 input) public {
        if (input == 2) {
            right = 2;
        }
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzCminMultiTarget.t.sol/ForgeFuzzCminMultiTargetTest.json",
    );
    let left = calldata_for(&abi, "testFuzz_left", 1);
    let right = calldata_for(&abi, "testFuzz_right", 2);
    let corpus = prj.root().join("multi-target-corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-000000000001-1.json", &left);
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-000000000002-2.json", &right);

    let assert = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "cmin",
            "--mc",
            "ForgeFuzzCminMultiTargetTest",
            "multi-target-corpus",
            "--corpus-out",
            "min-multi-target-corpus",
        ])
        .assert_success();
    let stdout = String::from_utf8(assert.get_output().stdout.clone()).unwrap();
    assert!(
        stdout.contains("minimized corpus: kept 2/2 entries in min-multi-target-corpus"),
        "{stdout}"
    );
    assert_eq!(regular_file_count(&prj.root().join("min-multi-target-corpus")), 2);
}

#[forgetest_init]
fn forge_fuzz_cmin_namespaces_coverage_by_matched_target(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzCminNamespacedTargets.t.sol",
        r#"
contract ForgeFuzzCminNamespacedAlphaTest {
    uint256 value;

    function testFuzz_shared(uint256 input) public {
        if (input == 1) {
            value = 1;
        }
    }
}

contract ForgeFuzzCminNamespacedBetaTest {
    uint256 value;

    function testFuzz_shared(uint256 input) public {
        if (input == 2) {
            value = 2;
        }
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzCminNamespacedTargets.t.sol/ForgeFuzzCminNamespacedAlphaTest.json",
    );
    let one = calldata_for(&abi, "testFuzz_shared", 1);
    let two = calldata_for(&abi, "testFuzz_shared", 2);
    let corpus = prj.root().join("namespaced-target-corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-000000000001-1.json", &one);
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-000000000002-2.json", &two);

    let assert = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "cmin",
            "--mc",
            "ForgeFuzzCminNamespaced(Alpha|Beta)Test",
            "--mt",
            "testFuzz_shared",
            "namespaced-target-corpus",
            "--corpus-out",
            "min-namespaced-target-corpus",
        ])
        .assert_success();
    let stdout = String::from_utf8(assert.get_output().stdout.clone()).unwrap();
    assert!(
        stdout.contains("minimized corpus: kept 2/2 entries in min-namespaced-target-corpus"),
        "{stdout}"
    );
    assert_eq!(regular_file_count(&prj.root().join("min-namespaced-target-corpus")), 2);
}

#[forgetest_init]
fn forge_fuzz_cmin_keeps_entry_when_one_target_fails(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzCminTargetFailure.t.sol",
        r#"
contract ForgeFuzzCminTargetFailureAlphaTest {
    uint256 value;

    function testFuzz_shared(uint256 input) public {
        if (input == 1) {
            value = 1;
        }
    }
}

contract ForgeFuzzCminTargetFailureBetaTest {
    function testFuzz_shared(uint256 input) public pure {
        if (input == 1) {
            revert("beta rejects");
        }
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzCminTargetFailure.t.sol/ForgeFuzzCminTargetFailureAlphaTest.json",
    );
    let one = calldata_for(&abi, "testFuzz_shared", 1);
    let corpus = prj.root().join("target-failure-corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-000000000001-1.json", &one);

    let assert = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "cmin",
            "--mc",
            "ForgeFuzzCminTargetFailure(Alpha|Beta)Test",
            "--mt",
            "testFuzz_shared",
            "target-failure-corpus",
            "--corpus-out",
            "min-target-failure-corpus",
        ])
        .assert_success();
    let stdout = String::from_utf8(assert.get_output().stdout.clone()).unwrap();
    assert!(
        stdout.contains("minimized corpus: kept 1/1 entries in min-target-failure-corpus"),
        "{stdout}"
    );
    assert_eq!(regular_file_count(&prj.root().join("min-target-failure-corpus")), 1);
}

#[forgetest_init]
fn forge_fuzz_cmin_counts_zero_replay_entries_once_per_corpus_entry(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzCminZeroReplayMultiTarget.t.sol",
        r#"
contract ForgeFuzzCminZeroReplayAlphaTest {
    function testFuzz_shared(uint256 input) public pure {
        if (input == 1) {
            revert("alpha rejects");
        }
    }
}

contract ForgeFuzzCminZeroReplayBetaTest {
    function testFuzz_shared(uint256 input) public pure {
        if (input == 1) {
            revert("beta rejects");
        }
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzCminZeroReplayMultiTarget.t.sol/ForgeFuzzCminZeroReplayAlphaTest.json",
    );
    let one = calldata_for(&abi, "testFuzz_shared", 1);
    let corpus = prj.root().join("zero-replay-multi-target-corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-000000000001-1.json", &one);

    let assert = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "cmin",
            "--mc",
            "ForgeFuzzCminZeroReplay(Alpha|Beta)Test",
            "--mt",
            "testFuzz_shared",
            "zero-replay-multi-target-corpus",
            "--corpus-out",
            "min-zero-replay-multi-target-corpus",
        ])
        .assert_failure();
    let stderr = String::from_utf8(assert.get_output().stderr.clone()).unwrap();
    assert!(stderr.contains("1 corpus entries failed during replay"), "{stderr}");
    assert!(!stderr.contains("2 corpus entries failed during replay"), "{stderr}");

    let assert = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "cmin",
            "--mc",
            "ForgeFuzzCminZeroReplay(Alpha|Beta)Test",
            "--mt",
            "testFuzz_shared",
            "--sender",
            "0x000000000000000000000000000000000000dEaD",
            "zero-replay-multi-target-corpus",
            "--corpus-out",
            "min-zero-replay-stale-multi-target-corpus",
        ])
        .assert_failure();
    let stderr = String::from_utf8(assert.get_output().stderr.clone()).unwrap();
    assert!(stderr.contains("1 transactions did not match the test"), "{stderr}");
    assert!(!stderr.contains("2 transactions did not match the test"), "{stderr}");
}

#[forgetest_init]
fn forge_fuzz_cmin_rejects_stale_stateless_target(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzCminStaleTarget.t.sol",
        r#"
contract ForgeFuzzCminStaleTargetTest {
    uint256 value;

    function testFuzz_branch(uint256 input) public {
        if (input == 1) {
            value = 1;
        }
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzCminStaleTarget.t.sol/ForgeFuzzCminStaleTargetTest.json",
    );
    let one = calldata_for(&abi, "testFuzz_branch", 1);
    let corpus = prj.root().join("stale-target-corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-000000000001-1.json", &one);

    cmd.forge_fuse()
        .args([
            "fuzz",
            "cmin",
            "--mc",
            "ForgeFuzzCminStaleTargetTest",
            "--mt",
            "testFuzz_branch",
            "stale-target-corpus",
            "--corpus-out",
            "min-stale-target-corpus",
        ])
        .assert_success();

    let assert = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "cmin",
            "--mc",
            "ForgeFuzzCminStaleTargetTest",
            "--mt",
            "testFuzz_branch",
            "--sender",
            "0x000000000000000000000000000000000000dEaD",
            "stale-target-corpus",
            "--corpus-out",
            "min-wrong-sender-corpus",
        ])
        .assert_failure();
    let stderr = String::from_utf8(assert.get_output().stderr.clone()).unwrap();
    assert!(stderr.contains("replayed 0 transactions from stale-target-corpus"), "{stderr}");
    assert!(stderr.contains("replay-critical options"), "{stderr}");
    assert!(!prj.root().join("min-wrong-sender-corpus").exists());
}

#[forgetest_init]
fn forge_fuzz_cmin_reports_zero_replay_reasons(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzCminZeroReplay.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ForgeFuzzCminZeroReplayTest is Test {
    function testFuzz_assumeAlways(uint256 input) public {
        input;
        vm.assume(false);
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzCminZeroReplay.t.sol/ForgeFuzzCminZeroReplayTest.json",
    );
    let assume = calldata_for(&abi, "testFuzz_assumeAlways", 1);
    let assume_corpus = prj.root().join("assume-corpus");
    std::fs::create_dir_all(&assume_corpus).unwrap();
    write_corpus_entry(&assume_corpus, "00000000-0000-0000-0000-000000000001-1.json", &assume);

    let assert = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "cmin",
            "--mc",
            "ForgeFuzzCminZeroReplayTest",
            "--mt",
            "testFuzz_assumeAlways",
            "assume-corpus",
            "--corpus-out",
            "min-assume-corpus",
        ])
        .assert_failure();
    let stderr = String::from_utf8(assert.get_output().stderr.clone()).unwrap();
    assert!(stderr.contains("1 transactions were rejected by vm.assume or vm.skip"), "{stderr}");
    assert!(!stderr.contains("replay-critical options"), "{stderr}");
    assert!(!prj.root().join("min-assume-corpus").exists());

    let empty_corpus = prj.root().join("empty-corpus");
    std::fs::create_dir_all(&empty_corpus).unwrap();
    std::fs::write(empty_corpus.join("00000000-0000-0000-0000-000000000002-2.json"), "[]").unwrap();

    let assert = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "cmin",
            "--mc",
            "ForgeFuzzCminZeroReplayTest",
            "--mt",
            "testFuzz_assumeAlways",
            "empty-corpus",
            "--corpus-out",
            "min-empty-corpus",
        ])
        .assert_failure();
    let stderr = String::from_utf8(assert.get_output().stderr.clone()).unwrap();
    assert!(stderr.contains("corpus entries were empty"), "{stderr}");
    assert!(!stderr.contains("replay-critical options"), "{stderr}");
    assert!(!prj.root().join("min-empty-corpus").exists());
}

#[forgetest_init]
fn forge_fuzz_cmin_minimizes_invariant_corpus(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzCminInvariantTarget.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ForgeFuzzCminInvariantTargetTest is Test {
    uint256 value;

    function setUp() public {
        targetContract(address(this));
        bytes4[] memory selectors = new bytes4[](1);
        selectors[0] = this.touch.selector;
        targetSelector(FuzzSelector({addr: address(this), selectors: selectors}));
    }

    function touch(uint256 input) external {
        if (input == 1) {
            value = 1;
        }
        if (input == 2) {
            value = 2;
        }
    }

    function invariant_ok() public view {
        assertTrue(value <= 2);
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzCminInvariantTarget.t.sol/ForgeFuzzCminInvariantTargetTest.json",
    );
    let one = calldata_for(&abi, "touch", 1);
    let two = calldata_for(&abi, "touch", 2);
    let corpus = prj.root().join("invariant-corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-000000000001-1.json", &one);
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-000000000002-2.json", &one);
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-000000000003-3.json", &two);

    let assert = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "cmin",
            "--mc",
            "ForgeFuzzCminInvariantTargetTest",
            "--mt",
            "invariant_ok",
            "invariant-corpus",
            "--corpus-out",
            "min-invariant-corpus",
        ])
        .assert_success();
    let stdout = String::from_utf8(assert.get_output().stdout.clone()).unwrap();
    assert!(
        stdout.contains("minimized corpus: kept 2/3 entries in min-invariant-corpus"),
        "{stdout}"
    );
    assert_eq!(regular_file_count(&prj.root().join("min-invariant-corpus")), 2);
}

#[forgetest_init]
fn forge_fuzz_cmin_minimizes_broken_invariant_corpus(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzCminBrokenInvariant.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ForgeFuzzCminBrokenInvariantTest is Test {
    bool broken;
    uint256 left;
    uint256 right;

    function setUp() public {
        targetContract(address(this));
        bytes4[] memory selectors = new bytes4[](2);
        selectors[0] = this.breakInvariant.selector;
        selectors[1] = this.laterBranch.selector;
        targetSelector(FuzzSelector({addr: address(this), selectors: selectors}));
    }

    function breakInvariant(uint256) external {
        broken = true;
    }

    function laterBranch(uint256 input) external {
        if (input == 1) {
            left = 1;
        } else {
            right = 1;
        }
    }

    function invariant_canary() public view {
        assertFalse(broken);
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzCminBrokenInvariant.t.sol/ForgeFuzzCminBrokenInvariantTest.json",
    );
    let break_invariant = calldata_for(&abi, "breakInvariant", 0);
    let one = calldata_for(&abi, "laterBranch", 1);
    let two = calldata_for(&abi, "laterBranch", 2);
    let corpus = prj.root().join("broken-invariant-corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_sequence_entry(
        &corpus,
        "00000000-0000-0000-0000-000000000001-1.json",
        &[&break_invariant, &one],
    );
    write_corpus_sequence_entry(
        &corpus,
        "00000000-0000-0000-0000-000000000002-2.json",
        &[&break_invariant, &one],
    );
    write_corpus_sequence_entry(
        &corpus,
        "00000000-0000-0000-0000-000000000003-3.json",
        &[&break_invariant, &two],
    );

    cmd.forge_fuse()
        .args([
            "test",
            "--mc",
            "ForgeFuzzCminBrokenInvariantTest",
            "--mt",
            "invariant_canary",
            "--showmap-out",
            "showmap-before-broken-invariant-cmin",
            "--showmap-corpus-dir",
            "broken-invariant-corpus",
            "--showmap-trial",
            "t",
        ])
        .assert_success();

    let assert = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "cmin",
            "--mc",
            "ForgeFuzzCminBrokenInvariantTest",
            "--mt",
            "invariant_canary",
            "broken-invariant-corpus",
            "--corpus-out",
            "min-broken-invariant-corpus",
        ])
        .assert_success();
    let stdout = String::from_utf8(assert.get_output().stdout.clone()).unwrap();
    assert!(
        stdout.contains("minimized corpus: kept 2/3 entries in min-broken-invariant-corpus"),
        "{stdout}"
    );
    assert_eq!(regular_file_count(&prj.root().join("min-broken-invariant-corpus")), 2);

    cmd.forge_fuse()
        .args([
            "test",
            "--mc",
            "ForgeFuzzCminBrokenInvariantTest",
            "--mt",
            "invariant_canary",
            "--showmap-out",
            "showmap-after-broken-invariant-cmin",
            "--showmap-corpus-dir",
            "min-broken-invariant-corpus",
            "--showmap-trial",
            "t",
        ])
        .assert_success();
    assert_eq!(
        showmap_edge_ids(&prj.root().join("showmap-before-broken-invariant-cmin")),
        showmap_edge_ids(&prj.root().join("showmap-after-broken-invariant-cmin"))
    );
}

#[forgetest_init]
fn forge_fuzz_cmin_rejects_masked_handler_failure(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.check_interval = 0);
    prj.add_test(
        "ForgeFuzzCminMaskedHandler.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ForgeFuzzCminMaskedHandlerTest is Test {
    bool broken;

    function setUp() public {
        targetContract(address(this));
        bytes4[] memory selectors = new bytes4[](2);
        selectors[0] = this.breakInvariant.selector;
        selectors[1] = this.assertHandler.selector;
        targetSelector(FuzzSelector({addr: address(this), selectors: selectors}));
    }

    function breakInvariant(uint256) external {
        broken = true;
    }

    function assertHandler(uint256) external {
        assertTrue(false);
    }

    function invariant_canary() public view {
        assertFalse(broken);
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzCminMaskedHandler.t.sol/ForgeFuzzCminMaskedHandlerTest.json",
    );
    let break_invariant = calldata_for(&abi, "breakInvariant", 0);
    let assert_handler = calldata_for(&abi, "assertHandler", 0);
    let corpus = prj.root().join("masked-handler-corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_sequence_entry(
        &corpus,
        "00000000-0000-0000-0000-000000000001-1.json",
        &[&break_invariant, &assert_handler],
    );

    let assert = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "cmin",
            "--mc",
            "ForgeFuzzCminMaskedHandlerTest",
            "--mt",
            "invariant_canary",
            "masked-handler-corpus",
            "--corpus-out",
            "min-masked-handler-corpus",
        ])
        .assert_failure();
    let stderr = String::from_utf8(assert.get_output().stderr.clone()).unwrap();
    assert!(stderr.contains("1 corpus entries failed during replay"), "{stderr}");
}

#[forgetest_init]
fn forge_fuzz_tmin_removes_redundant_transactions(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzTminRemoveTarget.t.sol",
        r#"
contract ForgeFuzzTminRemoveTargetTest {
    uint256 value;

    function testFuzz_samePath(uint256 input) public {
        if (input < 100) {
            value = 1;
        }
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzTminRemoveTarget.t.sol/ForgeFuzzTminRemoveTargetTest.json",
    );
    let calldata = calldata_for(&abi, "testFuzz_samePath", 42);
    let corpus = prj.root().join("tmin-remove-corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_sequence_entry(
        &corpus,
        "00000000-0000-0000-0000-000000000001-1.json",
        &[&calldata, &calldata],
    );

    let assert = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "tmin",
            "--mc",
            "ForgeFuzzTminRemoveTargetTest",
            "--mt",
            "testFuzz_samePath",
            "tmin-remove-corpus/00000000-0000-0000-0000-000000000001-1.json",
            "--corpus-out",
            "tmin-remove-output.json",
        ])
        .assert_success();
    let stdout = String::from_utf8(assert.get_output().stdout.clone()).unwrap();
    let stderr = String::from_utf8(assert.get_output().stderr.clone()).unwrap();
    assert!(
        stdout.contains("minimized entry: 2 txs -> 1 txs in tmin-remove-output.json"),
        "{stdout}"
    );
    assert!(!stdout.contains("attempted"), "{stdout}");
    assert!(stderr.contains("attempted"), "{stderr}");

    let output: Value = serde_json::from_str(
        &std::fs::read_to_string(prj.root().join("tmin-remove-output.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(output.as_array().unwrap().len(), 1);
}

#[forgetest_init]
fn forge_fuzz_tmin_gates_predicate_after_handler_failure(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.assertions_revert = false;
        config.invariant.check_interval = 0;
    });
    prj.add_test(
        "ForgeFuzzTminHandlerGate.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ForgeFuzzTminHandlerGateTest is Test {
    bool broken;

    function setUp() public {
        targetContract(address(this));
        bytes4[] memory selectors = new bytes4[](2);
        selectors[0] = this.breakInvariant.selector;
        selectors[1] = this.assertHandler.selector;
        targetSelector(FuzzSelector({addr: address(this), selectors: selectors}));
    }

    function breakInvariant(uint256) external {
        broken = true;
    }

    function assertHandler(uint256) external {
        assertTrue(false);
    }

    function invariant_ok() public view {
        assertFalse(broken);
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzTminHandlerGate.t.sol/ForgeFuzzTminHandlerGateTest.json",
    );
    let break_invariant = calldata_for(&abi, "breakInvariant", 0);
    let assert_handler = calldata_for(&abi, "assertHandler", 0);
    let corpus = prj.root().join("tmin-handler-gate-corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_sequence_entry(
        &corpus,
        "00000000-0000-0000-0000-000000000001-1.json",
        &[&break_invariant, &assert_handler],
    );

    cmd.forge_fuse()
        .args([
            "fuzz",
            "tmin",
            "--mc",
            "ForgeFuzzTminHandlerGateTest",
            "--mt",
            "invariant_ok",
            "tmin-handler-gate-corpus/00000000-0000-0000-0000-000000000001-1.json",
            "--corpus-out",
            "tmin-handler-gate-output.json",
        ])
        .assert_success();

    let output: Value = serde_json::from_str(
        &std::fs::read_to_string(prj.root().join("tmin-handler-gate-output.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(output.as_array().unwrap().len(), 1);
    assert_eq!(output[0]["calldata"].as_str().unwrap(), assert_handler);
}

#[forgetest_init]
fn forge_fuzz_tmin_preserves_after_invariant_and_handler_failure(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.assertions_revert = false;
        config.invariant.check_interval = 0;
    });
    prj.add_test(
        "ForgeFuzzTminAfterInvariant.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ForgeFuzzTminAfterInvariantTest is Test {
    bool afterFails;

    function setUp() public {
        targetContract(address(this));
        bytes4[] memory selectors = new bytes4[](2);
        selectors[0] = this.armAfterInvariant.selector;
        selectors[1] = this.assertHandler.selector;
        targetSelector(FuzzSelector({addr: address(this), selectors: selectors}));
    }

    function armAfterInvariant(uint256) external {
        afterFails = true;
    }

    function assertHandler(uint256) external {
        assertTrue(false);
    }

    function invariant_ok() public pure {}

    function afterInvariant() external view {
        if (afterFails) {
            revert("after");
        }
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzTminAfterInvariant.t.sol/ForgeFuzzTminAfterInvariantTest.json",
    );
    let arm_after_invariant = calldata_for(&abi, "armAfterInvariant", 0);
    let assert_handler = calldata_for(&abi, "assertHandler", 0);
    let corpus = prj.root().join("tmin-after-invariant-corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_sequence_entry(
        &corpus,
        "00000000-0000-0000-0000-000000000001-1.json",
        &[&arm_after_invariant, &assert_handler],
    );

    cmd.forge_fuse()
        .args([
            "fuzz",
            "tmin",
            "--mc",
            "ForgeFuzzTminAfterInvariantTest",
            "--mt",
            "invariant_ok",
            "tmin-after-invariant-corpus/00000000-0000-0000-0000-000000000001-1.json",
            "--corpus-out",
            "tmin-after-invariant-output.json",
        ])
        .assert_success();

    let output: Value = serde_json::from_str(
        &std::fs::read_to_string(prj.root().join("tmin-after-invariant-output.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(output.as_array().unwrap().len(), 2);
    assert_eq!(output[0]["calldata"].as_str().unwrap(), arm_after_invariant);
    assert_eq!(output[1]["calldata"].as_str().unwrap(), assert_handler);
}

#[forgetest_init]
fn forge_fuzz_tmin_simplifies_abi_calldata(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzTminAbiTarget.t.sol",
        r#"
contract ForgeFuzzTminAbiTargetTest {
    uint256 value;

    function testFuzz_small(uint256 input) public {
        if (input < 100) {
            value = 1;
        }
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzTminAbiTarget.t.sol/ForgeFuzzTminAbiTargetTest.json",
    );
    let calldata = calldata_for(&abi, "testFuzz_small", 42);
    let corpus = prj.root().join("tmin-abi-corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-000000000001-1.json", &calldata);

    cmd.forge_fuse()
        .args([
            "fuzz",
            "tmin",
            "--mc",
            "ForgeFuzzTminAbiTargetTest",
            "--mt",
            "testFuzz_small",
            "tmin-abi-corpus/00000000-0000-0000-0000-000000000001-1.json",
            "--corpus-out",
            "tmin-abi-output.json",
        ])
        .assert_success();

    let output: Value = serde_json::from_str(
        &std::fs::read_to_string(prj.root().join("tmin-abi-output.json")).unwrap(),
    )
    .unwrap();
    let minimized = output[0]["calldata"].as_str().unwrap();
    assert!(
        minimized.ends_with("0000000000000000000000000000000000000000000000000000000000000000")
            || minimized
                .ends_with("0000000000000000000000000000000000000000000000000000000000000001"),
        "{minimized}"
    );
    assert!(
        !minimized.ends_with("000000000000000000000000000000000000000000000000000000000000002a")
    );
}

#[forgetest_init]
fn forge_fuzz_tmin_rejects_extra_coverage_edges(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzTminExactEdgesTarget.t.sol",
        r#"
contract ForgeFuzzTminExactEdgesTargetTest {
    uint256 value;

    function testFuzz_exactEdges(uint256 input) public {
        if (input < 100) {
            value = 1;
        }
        if (input == 0) {
            value = 2;
        }
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzTminExactEdgesTarget.t.sol/ForgeFuzzTminExactEdgesTargetTest.json",
    );
    let calldata = calldata_for(&abi, "testFuzz_exactEdges", 42);
    let corpus = prj.root().join("tmin-exact-edges-corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-000000000001-1.json", &calldata);

    cmd.forge_fuse()
        .args([
            "fuzz",
            "tmin",
            "--mc",
            "ForgeFuzzTminExactEdgesTargetTest",
            "--mt",
            "testFuzz_exactEdges",
            "tmin-exact-edges-corpus/00000000-0000-0000-0000-000000000001-1.json",
            "--corpus-out",
            "tmin-exact-edges-output.json",
        ])
        .assert_success();

    let args = output_calldata_args(
        prj.root(),
        "tmin-exact-edges-output.json",
        &abi,
        "testFuzz_exactEdges",
    );
    assert_eq!(args, vec![DynSolValue::Uint(U256::ONE, 256)]);
}

#[forgetest_init]
fn forge_fuzz_tmin_keeps_multiple_args_simplified(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzTminMultiArgTarget.t.sol",
        r#"
contract ForgeFuzzTminMultiArgTargetTest {
    uint256 value;

    function testFuzz_multi(uint256 left, uint256 right) public {
        if (left < 100) {
            value = 1;
        }
        if (right < 100) {
            value = 2;
        }
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzTminMultiArgTarget.t.sol/ForgeFuzzTminMultiArgTargetTest.json",
    );
    let calldata = calldata_for_args(
        &abi,
        "testFuzz_multi",
        &[DynSolValue::Uint(U256::from(42), 256), DynSolValue::Uint(U256::from(43), 256)],
    );
    let corpus = prj.root().join("tmin-multi-arg-corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-000000000001-1.json", &calldata);

    cmd.forge_fuse()
        .args([
            "fuzz",
            "tmin",
            "--mc",
            "ForgeFuzzTminMultiArgTargetTest",
            "--mt",
            "testFuzz_multi",
            "tmin-multi-arg-corpus/00000000-0000-0000-0000-000000000001-1.json",
            "--corpus-out",
            "tmin-multi-arg-output.json",
        ])
        .assert_success();

    let args =
        output_calldata_args(prj.root(), "tmin-multi-arg-output.json", &abi, "testFuzz_multi");
    assert_eq!(args, vec![DynSolValue::Uint(U256::ZERO, 256), DynSolValue::Uint(U256::ZERO, 256)]);
}

#[forgetest_init]
fn forge_fuzz_tmin_keeps_array_length_reduction(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzTminArrayTarget.t.sol",
        r#"
contract ForgeFuzzTminArrayTargetTest {
    uint256 value;

    function testFuzz_array(uint256[] memory inputs) public {
        if (inputs.length <= 4) {
            value = 1;
        }
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzTminArrayTarget.t.sol/ForgeFuzzTminArrayTargetTest.json",
    );
    let calldata = calldata_for_args(
        &abi,
        "testFuzz_array",
        &[DynSolValue::Array(vec![
            DynSolValue::Uint(U256::from(10), 256),
            DynSolValue::Uint(U256::from(11), 256),
            DynSolValue::Uint(U256::from(12), 256),
            DynSolValue::Uint(U256::from(13), 256),
        ])],
    );
    let corpus = prj.root().join("tmin-array-corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-000000000001-1.json", &calldata);

    cmd.forge_fuse()
        .args([
            "fuzz",
            "tmin",
            "--mc",
            "ForgeFuzzTminArrayTargetTest",
            "--mt",
            "testFuzz_array",
            "tmin-array-corpus/00000000-0000-0000-0000-000000000001-1.json",
            "--corpus-out",
            "tmin-array-output.json",
        ])
        .assert_success();

    let args = output_calldata_args(prj.root(), "tmin-array-output.json", &abi, "testFuzz_array");
    let [DynSolValue::Array(values)] = args.as_slice() else {
        panic!("expected one array argument, got {args:?}");
    };
    assert!(values.len() < 4, "{values:?}");
}

#[forgetest_init]
fn forge_fuzz_tmin_preserves_fuzz_failure_identity(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzTminFailureTarget.t.sol",
        r#"
contract ForgeFuzzTminFailureTargetTest {
    function testFuzz_failure(uint256 input) public pure {
        if (input == 0) {
            revert("zero");
        }
        if (input == 1) {
            revert("one");
        }
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzTminFailureTarget.t.sol/ForgeFuzzTminFailureTargetTest.json",
    );
    let calldata = calldata_for(&abi, "testFuzz_failure", 1);
    let corpus = prj.root().join("tmin-failure-corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-000000000001-1.json", &calldata);

    cmd.forge_fuse()
        .args([
            "fuzz",
            "tmin",
            "--mc",
            "ForgeFuzzTminFailureTargetTest",
            "--mt",
            "testFuzz_failure",
            "tmin-failure-corpus/00000000-0000-0000-0000-000000000001-1.json",
            "--corpus-out",
            "tmin-failure-output.json",
        ])
        .assert_success();

    let output: Value = serde_json::from_str(
        &std::fs::read_to_string(prj.root().join("tmin-failure-output.json")).unwrap(),
    )
    .unwrap();
    let minimized = output[0]["calldata"].as_str().unwrap();
    assert!(
        minimized.ends_with("0000000000000000000000000000000000000000000000000000000000000001"),
        "{minimized}"
    );
}

#[forgetest_init]
fn forge_fuzz_tmin_preserves_handler_and_predicate_failures(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.check_interval = 1);
    prj.add_test(
        "ForgeFuzzTminHandlerAndPredicate.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ForgeFuzzTminHandlerAndPredicateTest is Test {
    bool broken;

    function setUp() public {
        targetContract(address(this));
        bytes4[] memory selectors = new bytes4[](2);
        selectors[0] = this.assertHandler.selector;
        selectors[1] = this.breakInvariant.selector;
        targetSelector(FuzzSelector({addr: address(this), selectors: selectors}));
    }

    function assertHandler() external {
        assertTrue(false);
    }

    function breakInvariant() external {
        broken = true;
    }

    function invariant_canary() public view {
        assertFalse(broken);
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzTminHandlerAndPredicate.t.sol/ForgeFuzzTminHandlerAndPredicateTest.json",
    );
    let assert_handler = calldata_for_args(&abi, "assertHandler", &[]);
    let break_invariant = calldata_for_args(&abi, "breakInvariant", &[]);
    let corpus = prj.root().join("tmin-handler-predicate-corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_sequence_entry(
        &corpus,
        "00000000-0000-0000-0000-000000000001-1.json",
        &[&assert_handler, &break_invariant],
    );

    cmd.forge_fuse()
        .args([
            "fuzz",
            "tmin",
            "--mc",
            "ForgeFuzzTminHandlerAndPredicateTest",
            "--mt",
            "invariant_canary",
            "tmin-handler-predicate-corpus/00000000-0000-0000-0000-000000000001-1.json",
            "--corpus-out",
            "tmin-handler-predicate-output.json",
        ])
        .assert_success();

    let output: Value = serde_json::from_str(
        &std::fs::read_to_string(prj.root().join("tmin-handler-predicate-output.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(output.as_array().unwrap().len(), 2, "{output}");
}

#[forgetest_init]
fn forge_fuzz_tmin_deduplicates_handler_failure_paths(prj: _, cmd: _) {
    prj.update_config(|config| config.assertions_revert = false);
    prj.add_test(
        "ForgeFuzzTminHandlerPaths.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ForgeFuzzTminHandlerPathsTest is Test {
    bool alternatePath;

    function setUp() public {
        targetContract(address(this));
        bytes4[] memory selectors = new bytes4[](2);
        selectors[0] = this.enableAlternatePath.selector;
        selectors[1] = this.assertHandler.selector;
        targetSelector(FuzzSelector({addr: address(this), selectors: selectors}));
    }

    function enableAlternatePath() external {
        alternatePath = true;
    }

    function assertHandler() external view {
        if (alternatePath) {
            assertTrue(false);
        } else {
            assertTrue(false);
        }
    }

    function invariant_ok() public pure {}
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzTminHandlerPaths.t.sol/ForgeFuzzTminHandlerPathsTest.json",
    );
    let enable_alternate_path = calldata_for_args(&abi, "enableAlternatePath", &[]);
    let assert_handler = calldata_for_args(&abi, "assertHandler", &[]);
    let corpus = prj.root().join("tmin-handler-paths-corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_sequence_entry(
        &corpus,
        "00000000-0000-0000-0000-000000000001-1.json",
        &[&enable_alternate_path, &assert_handler],
    );

    cmd.forge_fuse()
        .args([
            "fuzz",
            "tmin",
            "--mc",
            "ForgeFuzzTminHandlerPathsTest",
            "--mt",
            "invariant_ok",
            "tmin-handler-paths-corpus/00000000-0000-0000-0000-000000000001-1.json",
            "--corpus-out",
            "tmin-handler-paths-output.json",
        ])
        .assert_success();

    let output: Value = serde_json::from_str(
        &std::fs::read_to_string(prj.root().join("tmin-handler-paths-output.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(output.as_array().unwrap().len(), 1, "{output}");
    assert_eq!(output[0]["calldata"].as_str().unwrap(), assert_handler);
}

#[forgetest_init]
fn forge_fuzz_tmin_stops_after_all_predicates_fail(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.assertions_revert = false;
        config.invariant.check_interval = 1;
    });
    prj.add_test(
        "ForgeFuzzTminAllPredicates.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ForgeFuzzTminAllPredicatesTest is Test {
    bool broken;

    function setUp() public {
        targetContract(address(this));
        bytes4[] memory selectors = new bytes4[](2);
        selectors[0] = this.breakBothPredicates.selector;
        selectors[1] = this.assertHandler.selector;
        targetSelector(FuzzSelector({addr: address(this), selectors: selectors}));
    }

    function breakBothPredicates() external {
        broken = true;
    }

    function assertHandler() external {
        assertTrue(false);
    }

    function invariant_first() public view {
        assertFalse(broken);
    }

    function invariant_second() public view {
        assertFalse(broken);
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzTminAllPredicates.t.sol/ForgeFuzzTminAllPredicatesTest.json",
    );
    let break_both_predicates = calldata_for_args(&abi, "breakBothPredicates", &[]);
    let assert_handler = calldata_for_args(&abi, "assertHandler", &[]);
    let corpus = prj.root().join("tmin-all-predicates-corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_sequence_entry(
        &corpus,
        "00000000-0000-0000-0000-000000000001-1.json",
        &[&break_both_predicates, &assert_handler],
    );

    cmd.forge_fuse()
        .args([
            "fuzz",
            "tmin",
            "--mc",
            "ForgeFuzzTminAllPredicatesTest",
            "--mt",
            "invariant_",
            "tmin-all-predicates-corpus/00000000-0000-0000-0000-000000000001-1.json",
            "--corpus-out",
            "tmin-all-predicates-output.json",
        ])
        .assert_success();

    let output: Value = serde_json::from_str(
        &std::fs::read_to_string(prj.root().join("tmin-all-predicates-output.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(output.as_array().unwrap().len(), 1, "{output}");
    assert_eq!(output[0]["calldata"].as_str().unwrap(), break_both_predicates);
}

#[forgetest_init]
fn forge_fuzz_tmin_preserves_mixed_fail_on_revert_suffix(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.check_interval = 1;
        config.invariant.fail_on_revert = false;
    });
    prj.add_test(
        "ForgeFuzzTminMixedFailOnRevert.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ForgeFuzzTminMixedFailOnRevertTest is Test {
    bool thirdBroken;

    function setUp() public {
        targetContract(address(this));
        bytes4[] memory selectors = new bytes4[](2);
        selectors[0] = this.revertHandler.selector;
        selectors[1] = this.breakThird.selector;
        targetSelector(FuzzSelector({addr: address(this), selectors: selectors}));
    }

    function revertHandler() external pure {
        revert("handler");
    }

    function breakThird() external {
        thirdBroken = true;
    }

    /// forge-config: default.invariant.fail-on-revert = true
    function invariant_first() public pure {}

    /// forge-config: default.invariant.fail-on-revert = true
    function invariant_second() public pure {}

    function invariant_third() public view {
        assertFalse(thirdBroken);
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzTminMixedFailOnRevert.t.sol/ForgeFuzzTminMixedFailOnRevertTest.json",
    );
    let revert_handler = calldata_for_args(&abi, "revertHandler", &[]);
    let break_third = calldata_for_args(&abi, "breakThird", &[]);
    let corpus = prj.root().join("tmin-mixed-fail-on-revert-corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_sequence_entry(
        &corpus,
        "00000000-0000-0000-0000-000000000001-1.json",
        &[&revert_handler, &break_third],
    );

    cmd.forge_fuse()
        .args([
            "fuzz",
            "tmin",
            "--mc",
            "ForgeFuzzTminMixedFailOnRevertTest",
            "--mt",
            "invariant_",
            "tmin-mixed-fail-on-revert-corpus/00000000-0000-0000-0000-000000000001-1.json",
            "--corpus-out",
            "tmin-mixed-fail-on-revert-output.json",
        ])
        .assert_success();

    let output: Value = serde_json::from_str(
        &std::fs::read_to_string(prj.root().join("tmin-mixed-fail-on-revert-output.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(output.as_array().unwrap().len(), 2, "{output}");
    assert_eq!(output[0]["calldata"].as_str().unwrap(), revert_handler);
    assert_eq!(output[1]["calldata"].as_str().unwrap(), break_third);
}

#[forgetest_init]
fn forge_fuzz_tmin_preserves_multiple_predicate_failures(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.check_interval = 1);
    prj.add_test(
        "ForgeFuzzTminMultiplePredicates.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ForgeFuzzTminMultiplePredicatesTest is Test {
    bool firstBroken;
    bool secondBroken;

    function setUp() public {
        targetContract(address(this));
        bytes4[] memory selectors = new bytes4[](2);
        selectors[0] = this.breakFirst.selector;
        selectors[1] = this.breakSecond.selector;
        targetSelector(FuzzSelector({addr: address(this), selectors: selectors}));
    }

    function breakFirst() external {
        firstBroken = true;
    }

    function breakSecond() external {
        secondBroken = true;
    }

    function invariant_first() public view {
        assertFalse(firstBroken);
    }

    function invariant_second() public view {
        assertFalse(secondBroken);
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzTminMultiplePredicates.t.sol/ForgeFuzzTminMultiplePredicatesTest.json",
    );
    let break_first = calldata_for_args(&abi, "breakFirst", &[]);
    let break_second = calldata_for_args(&abi, "breakSecond", &[]);
    let corpus = prj.root().join("tmin-multiple-predicates-corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_sequence_entry(
        &corpus,
        "00000000-0000-0000-0000-000000000001-1.json",
        &[&break_first, &break_second],
    );

    cmd.forge_fuse()
        .args([
            "fuzz",
            "tmin",
            "--mc",
            "ForgeFuzzTminMultiplePredicatesTest",
            "--mt",
            "invariant_",
            "tmin-multiple-predicates-corpus/00000000-0000-0000-0000-000000000001-1.json",
            "--corpus-out",
            "tmin-multiple-predicates-output.json",
        ])
        .assert_success();

    let output: Value = serde_json::from_str(
        &std::fs::read_to_string(prj.root().join("tmin-multiple-predicates-output.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(output.as_array().unwrap().len(), 2, "{output}");
}

#[forgetest_init]
fn forge_fuzz_tmin_preserves_after_invariant_after_final_predicate_check(prj: _, cmd: _) {
    prj.update_config(|config| config.invariant.check_interval = 0);
    prj.add_test(
        "ForgeFuzzTminAfterFinalPredicates.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ForgeFuzzTminAfterFinalPredicatesTest is Test {
    bool afterFails;

    function setUp() public {
        targetContract(address(this));
        bytes4[] memory selectors = new bytes4[](1);
        selectors[0] = this.setAfterInvariantFailure.selector;
        targetSelector(FuzzSelector({addr: address(this), selectors: selectors}));
    }

    function setAfterInvariantFailure(bool value) external {
        afterFails = value;
    }

    function invariant_ok() public pure {}

    function afterInvariant() external view {
        if (afterFails) {
            revert("after");
        }
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzTminAfterFinalPredicates.t.sol/ForgeFuzzTminAfterFinalPredicatesTest.json",
    );
    let arm_after_invariant = calldata_for(&abi, "setAfterInvariantFailure", 1);
    let corpus = prj.root().join("tmin-after-final-predicates-corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_sequence_entry(
        &corpus,
        "00000000-0000-0000-0000-000000000001-1.json",
        &[&arm_after_invariant],
    );

    cmd.forge_fuse()
        .args([
            "fuzz",
            "tmin",
            "--mc",
            "ForgeFuzzTminAfterFinalPredicatesTest",
            "--mt",
            "invariant_ok",
            "tmin-after-final-predicates-corpus/00000000-0000-0000-0000-000000000001-1.json",
            "--corpus-out",
            "tmin-after-final-predicates-output.json",
        ])
        .assert_success();

    let output: Value = serde_json::from_str(
        &std::fs::read_to_string(prj.root().join("tmin-after-final-predicates-output.json"))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(output.as_array().unwrap().len(), 1, "{output}");
    assert_eq!(output[0]["calldata"].as_str().unwrap(), arm_after_invariant);
}

#[forgetest_init]
fn forge_fuzz_tmin_rejects_assume_and_skip_candidates(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzTminRejectedCandidateTarget.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ForgeFuzzTminRejectedCandidateTargetTest is Test {
    uint256 value;

    function testFuzz_rejectedCandidates(uint256 input) public {
        if (input == 0) {
            vm.assume(false);
        }
        if (input == 1) {
            vm.skip(true, "skip one");
        }
        if (input == 2) {
            value = 1;
        }
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzTminRejectedCandidateTarget.t.sol/ForgeFuzzTminRejectedCandidateTargetTest.json",
    );
    let calldata = calldata_for(&abi, "testFuzz_rejectedCandidates", 2);
    let corpus = prj.root().join("tmin-rejected-candidates-corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-000000000001-1.json", &calldata);

    cmd.forge_fuse()
        .args([
            "fuzz",
            "tmin",
            "--mc",
            "ForgeFuzzTminRejectedCandidateTargetTest",
            "--mt",
            "testFuzz_rejectedCandidates",
            "tmin-rejected-candidates-corpus/00000000-0000-0000-0000-000000000001-1.json",
            "--corpus-out",
            "tmin-rejected-candidates-output.json",
        ])
        .assert_success();

    let args = output_calldata_args(
        prj.root(),
        "tmin-rejected-candidates-output.json",
        &abi,
        "testFuzz_rejectedCandidates",
    );
    assert_eq!(args, vec![DynSolValue::Uint(U256::from(2), 256)]);
}

#[forgetest_init]
fn forge_fuzz_tmin_rejects_existing_output(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzTminExistingOutput.t.sol",
        r#"
contract ForgeFuzzTminExistingOutputTest {
    function testFuzz_value(uint256 input) public pure {
        input;
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzTminExistingOutput.t.sol/ForgeFuzzTminExistingOutputTest.json",
    );
    let calldata = calldata_for(&abi, "testFuzz_value", 1);
    let corpus = prj.root().join("tmin-existing-corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-000000000001-1.json", &calldata);
    std::fs::write(prj.root().join("tmin-existing-output.json"), "keep").unwrap();

    let assert = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "tmin",
            "--mc",
            "ForgeFuzzTminExistingOutputTest",
            "--mt",
            "testFuzz_value",
            "tmin-existing-corpus/00000000-0000-0000-0000-000000000001-1.json",
            "--corpus-out",
            "tmin-existing-output.json",
        ])
        .assert_failure();
    let stderr = String::from_utf8(assert.get_output().stderr.clone()).unwrap();
    assert!(stderr.contains("output corpus file already exists"), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(prj.root().join("tmin-existing-output.json")).unwrap(),
        "keep"
    );
}

#[forgetest_init]
fn forge_fuzz_tmin_minimizes_corpus_directory(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzTminDirectoryTarget.t.sol",
        r#"
contract ForgeFuzzTminDirectoryTargetTest {
    uint256 value;

    function testFuzz_directory(uint256 input) public {
        if (input < 100) {
            value = 1;
        } else {
            value = 2;
        }
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzTminDirectoryTarget.t.sol/ForgeFuzzTminDirectoryTargetTest.json",
    );
    let small = calldata_for(&abi, "testFuzz_directory", 42);
    let large = calldata_for(&abi, "testFuzz_directory", 142);
    let corpus = prj.root().join("tmin-dir-corpus/Target/testFuzz_directory/worker0/corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-000000000001-1.json", &small);
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-000000000002-2.json", &large);
    std::fs::write(corpus.join("00000000-0000-0000-0000-000000000003-3.json"), "[]").unwrap();
    std::fs::write(corpus.join("00000000-0000-0000-0000-000000000004-4.json"), "not json").unwrap();

    let assert = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "tmin",
            "--mc",
            "ForgeFuzzTminDirectoryTargetTest",
            "--mt",
            "testFuzz_directory",
            "tmin-dir-corpus",
            "--corpus-out",
            "tmin-dir-output",
        ])
        .assert_success();
    let stdout = String::from_utf8(assert.get_output().stdout.clone()).unwrap();
    let stderr = String::from_utf8(assert.get_output().stderr.clone()).unwrap();
    assert!(stdout.contains("minimized corpus: 2 entries"), "{stdout}");
    assert!(!stdout.contains("attempted"), "{stdout}");
    assert!(stderr.contains("attempted"), "{stderr}");
    assert!(stderr.contains("skipped 2 entries"), "{stderr}");
    assert_eq!(regular_file_count(&prj.root().join("tmin-dir-output")), 2);

    let show = cmd.forge_fuse().args(["fuzz", "show", "tmin-dir-output"]).assert_success();
    let stdout = String::from_utf8(show.get_output().stdout.clone()).unwrap();
    assert!(stdout.contains("ForgeFuzzTminDirectoryTargetTest.testFuzz_directory"), "{stdout}");
}

#[forgetest_init]
fn forge_fuzz_tmin_writes_gzip_output(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzTminGzipTarget.t.sol",
        r#"
contract ForgeFuzzTminGzipTargetTest {
    uint256 value;

    function testFuzz_gzip(uint256 input) public {
        if (input < 100) {
            value = 1;
        }
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzTminGzipTarget.t.sol/ForgeFuzzTminGzipTargetTest.json",
    );
    let calldata = calldata_for(&abi, "testFuzz_gzip", 42);
    let corpus = prj.root().join("tmin-gzip-corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-000000000001-1.json", &calldata);

    cmd.forge_fuse()
        .args([
            "fuzz",
            "tmin",
            "--mc",
            "ForgeFuzzTminGzipTargetTest",
            "--mt",
            "testFuzz_gzip",
            "tmin-gzip-corpus/00000000-0000-0000-0000-000000000001-1.json",
            "--corpus-out",
            "tmin-gzip-output.json.gz",
        ])
        .assert_success();

    let show = cmd.forge_fuse().args(["fuzz", "show", "tmin-gzip-output.json.gz"]).assert_success();
    let stdout = String::from_utf8(show.get_output().stdout.clone()).unwrap();
    assert!(stdout.contains("ForgeFuzzTminGzipTargetTest.testFuzz_gzip"), "{stdout}");
}

#[forgetest_init]
fn forge_fuzz_tmin_rejects_zero_attempt_budget(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzTminBudgetTarget.t.sol",
        r#"
contract ForgeFuzzTminBudgetTargetTest {
    function testFuzz_budget(uint256 input) public pure {
        input;
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzTminBudgetTarget.t.sol/ForgeFuzzTminBudgetTargetTest.json",
    );
    let calldata = calldata_for(&abi, "testFuzz_budget", 42);
    let corpus = prj.root().join("tmin-budget-corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-000000000001-1.json", &calldata);

    let assert = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "tmin",
            "--mc",
            "ForgeFuzzTminBudgetTargetTest",
            "--mt",
            "testFuzz_budget",
            "tmin-budget-corpus/00000000-0000-0000-0000-000000000001-1.json",
            "--corpus-out",
            "tmin-budget-output.json",
            "--max-attempts",
            "0",
        ])
        .assert_failure();
    let stderr = String::from_utf8(assert.get_output().stderr.clone()).unwrap();
    assert!(stderr.contains("--max-attempts must be greater than 0"), "{stderr}");
    assert!(!prj.root().join("tmin-budget-output.json").exists());
}

#[forgetest_init]
fn forge_fuzz_tmin_rejects_unreplayable_entry(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzTminUnreplayableTarget.t.sol",
        r#"
contract ForgeFuzzTminUnreplayableTargetTest {
    function testFuzz_value(uint256 input) public pure {
        input;
    }

    function testFuzz_other(uint256 input) public pure {
        input;
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzTminUnreplayableTarget.t.sol/ForgeFuzzTminUnreplayableTargetTest.json",
    );
    let calldata = calldata_for(&abi, "testFuzz_other", 1);
    let corpus = prj.root().join("tmin-unreplayable-corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-000000000001-1.json", &calldata);

    let assert = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "tmin",
            "--mc",
            "ForgeFuzzTminUnreplayableTargetTest",
            "--mt",
            "testFuzz_value",
            "tmin-unreplayable-corpus/00000000-0000-0000-0000-000000000001-1.json",
            "--corpus-out",
            "tmin-unreplayable-output.json",
        ])
        .assert_failure();
    let stderr = String::from_utf8(assert.get_output().stderr.clone()).unwrap();
    assert!(stderr.contains("replayed 0 transactions"), "{stderr}");
    assert!(!prj.root().join("tmin-unreplayable-output.json").exists());
}

#[forgetest_init]
fn forge_fuzz_replay_invariant_fail_on_revert(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.fail_on_revert = true;
    });
    prj.add_test(
        "ForgeFuzzInvariantFailOnRevertReplay.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ForgeFuzzInvariantFailOnRevertReplayTest is Test {
    bool ok = true;

    function setUp() public {
        targetContract(address(this));
        bytes4[] memory selectors = new bytes4[](2);
        selectors[0] = this.revertHandler.selector;
        selectors[1] = this.breakInvariant.selector;
        targetSelector(FuzzSelector({addr: address(this), selectors: selectors}));
    }

    function revertHandler(uint256 value) external pure {
        value;
        revert("boom");
    }

    function breakInvariant() external {
        ok = false;
    }

    function invariant_ok() public view {
        assertTrue(ok);
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzInvariantFailOnRevertReplay.t.sol/ForgeFuzzInvariantFailOnRevertReplayTest.json",
    );
    let revert_handler = calldata_for(&abi, "revertHandler", 1);
    let break_invariant = hex::encode_prefixed(
        abi.functions().find(|function| function.name == "breakInvariant").unwrap().selector(),
    );
    let corpus = prj.root().join("invariant_corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    std::fs::write(
        corpus.join("00000000-0000-0000-0000-000000000001-1.json"),
        format!(
            r#"[{{
  "sender":"{DEFAULT_SENDER}",
  "target":"{DEFAULT_TEST_TARGET}",
  "calldata":"{revert_handler}",
  "value":"0x0"
}},{{
  "sender":"{DEFAULT_SENDER}",
  "target":"{DEFAULT_TEST_TARGET}",
  "calldata":"{break_invariant}",
  "value":"0x0"
}}]"#
        ),
    )
    .unwrap();

    let replay = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--mc",
            "ForgeFuzzInvariantFailOnRevertReplayTest",
            "--mt",
            "invariant_ok",
            "--corpus-dir",
            "invariant_corpus",
        ])
        .assert_failure();
    let stdout = String::from_utf8(replay.get_output().stdout.clone()).unwrap();
    assert!(
        stdout.contains("failed during replay: invariant `invariant_ok` failed on handler "),
        "{stdout}"
    );

    let showmap = cmd
        .forge_fuse()
        .args([
            "test",
            "--mc",
            "ForgeFuzzInvariantFailOnRevertReplayTest",
            "--mt",
            "invariant_ok",
            "--showmap-out",
            "showmap",
            "--showmap-corpus-dir",
            "invariant_corpus",
        ])
        .assert_success();
    let stdout = String::from_utf8(showmap.get_output().stdout.clone()).unwrap();
    assert!(stdout.contains("[PASS] invariant_ok() (replay: 1 entries"), "{stdout}");

    let cmin = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "cmin",
            "--mc",
            "ForgeFuzzInvariantFailOnRevertReplayTest",
            "--mt",
            "invariant_ok",
            "invariant_corpus",
            "--corpus-out",
            "min-invariant-fail-on-revert-corpus",
        ])
        .assert_failure();
    let stderr = String::from_utf8(cmin.get_output().stderr.clone()).unwrap();
    assert!(stderr.contains("1 corpus entries failed during replay"), "{stderr}");
}

#[forgetest_init]
fn forge_fuzz_replay_invariant_sequence_checks(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.seed = Some(U256::ONE);
        config.invariant.runs = 1;
        config.invariant.depth = 1;
        config.invariant.check_interval = 0;
        config.invariant.corpus.corpus_dir = Some("seed_corpus".into());
        config.invariant.corpus.corpus_gzip = false;
    });
    prj.add_test(
        "ForgeFuzzInvariantReplaySequence.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ForgeFuzzInvariantReplaySequenceTest is Test {
    bool checksEnabled;
    bool ok = true;
    bool afterFails;

    function setUp() public {
        targetContract(address(this));
        bytes4[] memory selectors = new bytes4[](3);
        selectors[0] = this.enableChecks.selector;
        selectors[1] = this.setOk.selector;
        selectors[2] = this.armAfterInvariant.selector;
        targetSelector(FuzzSelector({addr: address(this), selectors: selectors}));
    }

    function enableChecks() external {
        checksEnabled = true;
    }

    function setOk(bool value) external {
        ok = value;
    }

    function armAfterInvariant(uint256 value) external {
        if (value == 0xdeadbeef) {
            afterFails = true;
        }
    }

    function invariant_ok() public view {
        if (checksEnabled) {
            assertTrue(ok);
        }
    }

    function afterInvariant() external view {
        if (checksEnabled && !ok) {
            revert("after");
        }
        if (afterFails) {
            revert("after");
        }
    }
}
   "#,
    );
    cmd.args([
        "test",
        "--mc",
        "ForgeFuzzInvariantReplaySequenceTest",
        "--mt",
        "invariant_ok",
        "-q",
    ])
    .assert_success();

    let seed_entry =
        std::fs::read_to_string(find_first_json(&prj.root().join("seed_corpus"))).unwrap();
    let seed_entry: Value = serde_json::from_str(&seed_entry).unwrap();
    let tx = &seed_entry.as_array().unwrap()[0];
    let sender = tx["sender"].as_str().unwrap();
    let target = tx["target"].as_str().unwrap();
    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzInvariantReplaySequence.t.sol/ForgeFuzzInvariantReplaySequenceTest.json",
    );
    let selector = |name: &str| {
        let function = abi.functions().find(|function| function.name == name).unwrap();
        hex::encode(function.selector())
    };
    let enable_checks = format!("0x{}", selector("enableChecks"));
    let set_ok_false = format!("0x{}{:064x}", selector("setOk"), 0);
    let set_ok_true = format!("0x{}{:064x}", selector("setOk"), 1);
    let arm_after_invariant = format!("0x{}{:064x}", selector("armAfterInvariant"), 0xdeadbeefu64);
    let corpus = prj.root().join("corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    let entry = format!(
        r#"[{{
  "sender":"{sender}",
  "target":"{target}",
  "calldata":"{enable_checks}",
  "value":"0x0"
}},{{
  "sender":"{sender}",
  "target":"{target}",
  "calldata":"{set_ok_false}",
  "value":"0x0"
}},{{
  "sender":"{sender}",
  "target":"{target}",
  "calldata":"{set_ok_true}",
  "value":"0x0"
}}]"#
    );
    std::fs::write(corpus.join("check-interval.json"), entry).unwrap();
    let entry = format!(
        r#"[{{
  "sender":"{sender}",
  "target":"{target}",
  "calldata":"{arm_after_invariant}",
  "value":"0x0"
}}]"#
    );
    std::fs::write(corpus.join("after-invariant.json"), entry).unwrap();

    let replay = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--mc",
            "ForgeFuzzInvariantReplaySequenceTest",
            "--mt",
            "invariant_ok",
            "--corpus-dir",
            "corpus/check-interval.json",
        ])
        .assert_success();
    let stdout = String::from_utf8(replay.get_output().stdout.clone()).unwrap();
    assert!(stdout.contains("[PASS] invariant_ok() (replay: 1 entries"), "{stdout}");

    let replay = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--mc",
            "ForgeFuzzInvariantReplaySequenceTest",
            "--mt",
            "invariant_ok",
            "--corpus-dir",
            "corpus/after-invariant.json",
        ])
        .assert_failure();
    let stdout = String::from_utf8(replay.get_output().stdout.clone()).unwrap();
    assert!(stdout.contains("failed during replay: afterInvariant broken"), "{stdout}");
}

#[forgetest_init]
fn forge_fuzz_corpus_subcommands_dedup_worker_entries(prj: _, cmd: _) {
    let worker0 = prj.root().join("corpus/worker0/corpus");
    let worker1 = prj.root().join("corpus/worker1/corpus");
    std::fs::create_dir_all(&worker0).unwrap();
    std::fs::create_dir_all(&worker1).unwrap();
    let entry = r#"[{
  "sender":"0x0000000000000000000000000000000000000001",
  "target":"0x0000000000000000000000000000000000000002",
  "calldata":"0x12345678"
}]"#;
    let name = "00000000-0000-0000-0000-000000000001-1.json";
    std::fs::write(worker0.join(name), entry).unwrap();
    std::fs::write(worker1.join(name), entry).unwrap();

    let show = cmd.args(["fuzz", "show", "corpus"]).assert_success();
    let stdout = String::from_utf8(show.get_output().stdout.clone()).unwrap();
    assert_eq!(
        stdout.matches(&format!("corpus{}worker", std::path::MAIN_SEPARATOR)).count(),
        1,
        "{stdout}"
    );
}

#[forgetest_init]
fn forge_fuzz_replay_error_on_zero_replay(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzZeroReplay.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ForgeFuzzZeroReplayTest is Test {
    function testFuzz_branch(uint256 value) public pure {
        value;
    }

    function testFuzz_assumeAlways(uint256 value) public {
        value;
        vm.assume(false);
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let corpus = prj.root().join("corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_entry(
        &corpus,
        "00000000-0000-0000-0000-000000000001-1.json",
        "0x003919a00000000000000000000000000000000000000000000000000000000000000001",
    );

    let wrong_corpus = prj.root().join("wrong-corpus");
    std::fs::create_dir_all(&wrong_corpus).unwrap();
    write_corpus_entry(
        &wrong_corpus,
        "00000000-0000-0000-0000-000000000002-2.json",
        "0xdeadbeef0000000000000000000000000000000000000000000000000000000000000001",
    );

    let zero_replay = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--mc",
            "ForgeFuzzZeroReplayTest",
            "--mt",
            "testFuzz_branch",
            "--corpus-dir",
            "wrong-corpus",
        ])
        .assert_success();
    let stdout = String::from_utf8(zero_replay.get_output().stdout.clone()).unwrap();
    assert!(stdout.contains("[SKIP: replayed 0 corpus entries from wrong-corpus]"), "{stdout}");
    assert!(!stdout.contains("[PASS] testFuzz_branch(uint256) (replay: 0 entries"), "{stdout}");

    let abi =
        artifact_abi(prj.root(), "out/ForgeFuzzZeroReplay.t.sol/ForgeFuzzZeroReplayTest.json");
    let assume_corpus = prj.root().join("assume-corpus");
    std::fs::create_dir_all(&assume_corpus).unwrap();
    write_corpus_entry(
        &assume_corpus,
        "00000000-0000-0000-0000-000000000003-3.json",
        &calldata_for(&abi, "testFuzz_assumeAlways", 1),
    );
    let all_assume_replay = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--mc",
            "ForgeFuzzZeroReplayTest",
            "--mt",
            "testFuzz_assumeAlways",
            "--corpus-dir",
            "assume-corpus",
        ])
        .assert_success();
    let stdout = String::from_utf8(all_assume_replay.get_output().stdout.clone()).unwrap();
    assert!(stdout.contains("[SKIP: replayed 0 corpus entries from assume-corpus]"), "{stdout}");
    assert!(
        !stdout.contains("[PASS] testFuzz_assumeAlways(uint256) (replay: 1 entries"),
        "{stdout}"
    );
    let all_assume_showmap = cmd
        .forge_fuse()
        .args([
            "test",
            "--mc",
            "ForgeFuzzZeroReplayTest",
            "--mt",
            "testFuzz_assumeAlways",
            "--showmap-out",
            "assume-showmap",
            "--showmap-corpus-dir",
            "assume-corpus",
            "--showmap-per-input",
        ])
        .assert_success();
    let stdout = String::from_utf8(all_assume_showmap.get_output().stdout.clone()).unwrap();
    assert!(stdout.contains("(replay: 0 entries, 0 files, 1 skipped)"), "{stdout}");
    assert!(!has_regular_file(&prj.root().join("assume-showmap")));

    prj.add_test(
        "ForgeFuzzSkipReplay.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ForgeFuzzSkipReplayTest is Test {
    function testFuzz_skipEven(uint256 value) public {
        if (value % 2 == 0) {
            vm.skip(true, "even");
        }
    }
}
   "#,
    );
    cmd.forge_fuse().args(["build", "-q"]).assert_success();

    let abi =
        artifact_abi(prj.root(), "out/ForgeFuzzSkipReplay.t.sol/ForgeFuzzSkipReplayTest.json");
    let skip_corpus = prj.root().join("skip-corpus");
    std::fs::create_dir_all(&skip_corpus).unwrap();
    write_corpus_entry(
        &skip_corpus,
        "00000000-0000-0000-0000-000000000004-4.json",
        &calldata_for(&abi, "testFuzz_skipEven", 8),
    );
    let all_skip_replay = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--mc",
            "ForgeFuzzSkipReplayTest",
            "--mt",
            "testFuzz_skipEven",
            "--corpus-dir",
            "skip-corpus",
        ])
        .assert_success();
    let stdout = String::from_utf8(all_skip_replay.get_output().stdout.clone()).unwrap();
    assert!(stdout.contains("[SKIP: replayed 0 corpus entries from skip-corpus]"), "{stdout}");
    assert!(!stdout.contains("corpus replay failed"), "{stdout}");

    let malformed_corpus = prj.root().join("malformed-corpus");
    std::fs::create_dir_all(&malformed_corpus).unwrap();
    std::fs::write(malformed_corpus.join("00000000-0000-0000-0000-000000000004-4.json"), "{")
        .unwrap();
    write_corpus_entry(
        &malformed_corpus,
        "00000000-0000-0000-0000-000000000005-5.json",
        "0xdeadbeef0000000000000000000000000000000000000000000000000000000000000001",
    );
    let malformed_replay = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--mc",
            "ForgeFuzzZeroReplayTest",
            "--mt",
            "testFuzz_branch",
            "--corpus-dir",
            "malformed-corpus",
        ])
        .assert_failure();
    let stdout = String::from_utf8(malformed_replay.get_output().stdout.clone()).unwrap();
    assert!(stdout.contains("failed to read 1 corpus entries from malformed-corpus"), "{stdout}");
}

#[forgetest_init]
fn forge_fuzz_commands_read_generated_corpus_roots(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    prj.update_config(|config| {
        config.fuzz.runs = 8;
        config.fuzz.corpus.corpus_dir = Some("fuzz_corpus".into());
        config.fuzz.corpus.corpus_gzip = false;
        config.invariant.runs = 4;
        config.invariant.depth = 4;
        config.invariant.corpus.corpus_dir = Some("invariant_corpus".into());
        config.invariant.corpus.corpus_gzip = false;
    });
    prj.add_test(
        "ForgeFuzzGeneratedCorpus.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";
import {Counter} from "../src/Counter.sol";

contract ForgeFuzzGeneratedCorpusTest is Test {
    Counter public counter;

    function setUp() public {
        counter = new Counter();
    }

    function test_unit() public pure {}

    function testFuzz_SetNumber(uint256 value) public {
        counter.setNumber(value);
        assertEq(counter.number(), value);
    }

    function invariant_counter_is_reachable() public view {}
}
   "#,
    );

    cmd.args(["fuzz", "run", "--mc", "ForgeFuzzGeneratedCorpusTest"]).assert_success();

    let show = cmd.forge_fuse().args(["fuzz", "show", "fuzz_corpus"]).assert_success();
    let show_stdout = String::from_utf8(show.get_output().stdout.clone()).unwrap();
    let fuzz_corpus_path = ["fuzz_corpus", "ForgeFuzzGeneratedCorpusTest", "testFuzz_SetNumber"]
        .join(std::path::MAIN_SEPARATOR_STR);
    assert!(show_stdout.contains(&fuzz_corpus_path), "{show_stdout}");

    let replay = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--mc",
            "ForgeFuzzGeneratedCorpusTest",
            "--corpus-dir",
            "fuzz_corpus",
        ])
        .assert_success();
    let replay_stdout = String::from_utf8(replay.get_output().stdout.clone()).unwrap();
    assert!(
        replay_stdout.contains("[PASS] testFuzz_SetNumber(uint256) (replay:"),
        "{replay_stdout}"
    );
    assert!(
        !replay_stdout.contains("[PASS] testFuzz_SetNumber(uint256) (replay: 0 entries"),
        "{replay_stdout}"
    );

    let invariant_show =
        cmd.forge_fuse().args(["fuzz", "show", "invariant_corpus"]).assert_success();
    let invariant_stdout = String::from_utf8(invariant_show.get_output().stdout.clone()).unwrap();
    let invariant_corpus_path =
        ["invariant_corpus", "ForgeFuzzGeneratedCorpusTest", "worker0", "corpus"]
            .join(std::path::MAIN_SEPARATOR_STR);
    assert!(invariant_stdout.contains(&invariant_corpus_path), "{invariant_stdout}");
}

#[forgetest_init]
fn forge_fuzz_run_keeps_invariant_trace_seeding_opt_in(prj: _, cmd: _) {
    let marker = prj.root().join("unit-trace-seed-ran.txt");
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 1;
        config.invariant.corpus.corpus_gzip = false;
        config.fs_permissions.add(PathPermission::write(prj.root()));
    });
    prj.add_test(
        "ForgeFuzzAutoCorpusSeed.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ForgeFuzzAutoCorpusHandler {
    uint256 public touched;

    function touch(uint256 value) external {
        touched = value;
    }
}

contract ForgeFuzzAutoCorpusSeedTest is Test {
    ForgeFuzzAutoCorpusHandler handler;

    function setUp() public {
        handler = new ForgeFuzzAutoCorpusHandler();
        targetContract(address(handler));
    }

    function test_seedCorpusFromUnitTestTrace() public {
        vm.writeFile(string.concat(vm.projectRoot(), "/unit-trace-seed-ran.txt"), "ran");
        handler.touch(0x1234);
    }

    function invariant_ok() public view {}
}
   "#,
    );

    cmd.args(["fuzz", "run", "--mc", "ForgeFuzzAutoCorpusSeedTest", "-q"]).assert_success();

    let corpus_root = prj
        .root()
        .join("cache")
        .join("invariant")
        .join("corpus")
        .join("ForgeFuzzAutoCorpusSeedTest")
        .join("worker0")
        .join("corpus");
    assert!(!has_regular_file(&corpus_root));
    assert!(!marker.exists());
}

#[forgetest_init]
fn fuzz_branch_frontiers_capture_comparison_for_symbolic_followup(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzFrontier.t.sol",
        r#"
contract ForgeFuzzFrontierTest {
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
            "0x1237",
            "--threads",
            "1",
            "--fuzz-frontier-dir",
            "fuzz_frontiers",
        ])
        .assert_success();

    let assert_frontier_artifact = |frontier_dir: &str, expect_new_coverage: bool| {
        let frontier_path = prj
            .root()
            .join(frontier_dir)
            .join("ForgeFuzzFrontierTest")
            .join("testFuzz_frontier")
            .join("branch-frontiers.json");
        let artifact: Value = serde_json::from_slice(
            &std::fs::read(&frontier_path)
                .unwrap_or_else(|err| panic!("failed to read {}: {err}", frontier_path.display())),
        )
        .unwrap();
        assert_eq!(artifact["schema"], "foundry:fuzz.branch-frontiers@v1");
        assert_eq!(artifact["version"], 1);
        assert_eq!(artifact["test"], "testFuzz_frontier(uint64,uint256)");
        assert_eq!(artifact["limit"], 256);

        let frontiers = artifact["frontiers"].as_array().unwrap();
        let frontier = frontiers
            .iter()
            .find(|frontier| {
                frontier["site"]["opcode_name"] == "LT"
                    && frontier["operands"]["lhs"] == "0x64"
                    && frontier["operands"]["rhs"] == "0x64"
                    && frontier["operands"]["result"] == false
            })
            .unwrap_or_else(|| panic!("missing missed fee multiplier frontier in {artifact:#}"));
        assert!(frontier["id"].as_u64().is_some(), "{frontier:#}");
        assert_eq!(frontier["call_index"], 0);
        assert_eq!(frontier["site"]["opcode_name"], "LT");
        assert!(frontier["site"]["pc"].as_u64().is_some(), "{frontier:#}");
        assert_eq!(frontier["operands"]["operand_delta"], "0x0");
        assert_eq!(frontier["operands"]["result"], false);

        // `new_coverage` is only recorded when edge coverage is collected; frontier-only capture
        // omits it rather than reporting an always-false value.
        if expect_new_coverage {
            assert!(frontier["new_coverage"].is_boolean(), "{frontier:#}");
        } else {
            assert!(frontier.get("new_coverage").is_none(), "{frontier:#}");
        }

        let sequence = frontier["sequence"].as_array().unwrap();
        assert_eq!(sequence.len(), 1);
        assert!(
            sequence[0]["target"].as_str().unwrap().eq_ignore_ascii_case(DEFAULT_TEST_TARGET),
            "{frontier:#}"
        );
        let calldata = sequence[0]["calldata"].as_str().unwrap();
        let expected_selector =
            hex::encode(&alloy_primitives::keccak256(b"testFuzz_frontier(uint64,uint256)")[..4]);
        assert!(calldata.starts_with(&format!("0x{expected_selector}")), "{calldata}");
        assert!(calldata.ends_with(&format!("{:064x}{:064x}", 100u64, 100u64)), "{calldata}");
    };
    assert_frontier_artifact("fuzz_frontiers", false);

    prj.update_config(|config| {
        config.fuzz.corpus.sancov_edges = true;
    });
    cmd.forge_fuse()
        .args([
            "test",
            "--match-test",
            "testFuzz_frontier",
            "--fuzz-runs",
            "8",
            "--fuzz-seed",
            "0x1237",
            "--threads",
            "1",
            "--fuzz-frontier-dir",
            "sancov_fuzz_frontiers",
        ])
        .assert_success();
    assert_frontier_artifact("sancov_fuzz_frontiers", true);
}

#[forgetest_init]
fn forge_fuzz_replay_scopes_generated_corpus_root_to_target(prj: _, cmd: _) {
    prj.add_test(
        "ForgeFuzzGeneratedRootScope.t.sol",
        r#"
contract GeneratedCorpusATest {
    function testFuzz_same(uint256 value) public pure {
        require(value == 1);
    }
}

contract GeneratedCorpusBTest {
    function testFuzz_same(uint256 value) public pure {
        require(value == 2);
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi =
        artifact_abi(prj.root(), "out/ForgeFuzzGeneratedRootScope.t.sol/GeneratedCorpusBTest.json");
    let selector = calldata_for(&abi, "testFuzz_same", 0);
    let selector = &selector[..10];

    let corpus_root = prj.root().join("fuzz_corpus");
    let a_corpus = corpus_root.join("GeneratedCorpusATest/testFuzz_same/worker0/corpus");
    let b_corpus = corpus_root.join("GeneratedCorpusBTest/testFuzz_same/worker0/corpus");
    std::fs::create_dir_all(&a_corpus).unwrap();
    std::fs::create_dir_all(&b_corpus).unwrap();
    write_corpus_entry(
        &a_corpus,
        "00000000-0000-0000-0000-000000000001-1.json",
        &format!("{selector}{:064x}", 1),
    );
    write_corpus_entry(
        &b_corpus,
        "00000000-0000-0000-0000-000000000002-2.json",
        &format!("{selector}{:064x}", 2),
    );

    let replay = cmd
        .forge_fuse()
        .args(["fuzz", "replay", "--mc", "GeneratedCorpusBTest", "--corpus-dir", "fuzz_corpus"])
        .assert_success();
    let stdout = String::from_utf8(replay.get_output().stdout.clone()).unwrap();
    assert!(stdout.contains("[PASS] testFuzz_same(uint256) (replay: 1 entries"), "{stdout}");
    assert!(!stdout.contains("corpus replay failed"), "{stdout}");
}

#[forgetest_init]
fn forge_fuzz_replay_scopes_generated_invariant_root_to_target(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.fail_on_revert = true;
    });
    prj.add_test(
        "ForgeFuzzGeneratedInvariantRootScope.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract GeneratedInvariantCorpusATest is Test {
    function setUp() public {
        targetContract(address(this));
    }

    function setValue(uint256 value) external {
        require(value == 1);
    }

    function invariant_ok() public pure {}
}

contract GeneratedInvariantCorpusBTest is Test {
    function setUp() public {
        targetContract(address(this));
    }

    function setValue(uint256 value) external {
        require(value == 2);
    }

    function invariant_ok() public pure {}
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzGeneratedInvariantRootScope.t.sol/GeneratedInvariantCorpusBTest.json",
    );
    let corpus_root = prj.root().join("invariant_corpus");
    let a_corpus = corpus_root.join("GeneratedInvariantCorpusATest/worker0/corpus");
    let b_corpus = corpus_root.join("GeneratedInvariantCorpusBTest/worker0/corpus");
    std::fs::create_dir_all(&a_corpus).unwrap();
    std::fs::create_dir_all(&b_corpus).unwrap();
    write_corpus_entry(
        &a_corpus,
        "00000000-0000-0000-0000-000000000001-1.json",
        &calldata_for(&abi, "setValue", 1),
    );
    write_corpus_entry(
        &b_corpus,
        "00000000-0000-0000-0000-000000000002-2.json",
        &calldata_for(&abi, "setValue", 2),
    );

    let replay = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--mc",
            "GeneratedInvariantCorpusBTest",
            "--mt",
            "invariant_ok",
            "--corpus-dir",
            "invariant_corpus",
        ])
        .assert_success();
    let stdout = String::from_utf8(replay.get_output().stdout.clone()).unwrap();
    assert!(stdout.contains("[PASS] invariant_ok() (replay: 1 entries"), "{stdout}");
    assert!(!stdout.contains("corpus replay failed"), "{stdout}");
}

// tests that inline max-test-rejects config is properly applied
#[forgetest_init]
fn test_inline_max_test_rejects(prj: _, cmd: _) {
    prj.add_test(
        "Contract.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract InlineMaxRejectsTest is Test {
    /// forge-config: default.fuzz.max-test-rejects = 1
    function test_fuzz_bound(uint256 a) public {
        vm.assume(false);
    }
}
   "#,
    );

    cmd.args(["test"]).assert_failure().stdout_eq(str![[r#"
...
[FAIL: `vm.assume` rejected too many inputs (1 allowed)] test_fuzz_bound(uint256) (runs: 0, [AVG_GAS])
...
"#]]);
}

// Tests that test timeout config is properly applied.
// If test doesn't timeout after one second, then test will fail with `rejected too many inputs`.
#[forgetest_init]
fn test_fuzz_timeout(prj: _, cmd: _) {
    prj.add_test(
        "Contract.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract FuzzTimeoutTest is Test {
    /// forge-config: default.fuzz.max-test-rejects = 0
    /// forge-config: default.fuzz.timeout = 1
    function test_fuzz_bound(uint256 a) public pure {
        vm.assume(a == 0);
    }
}
   "#,
    );

    cmd.args(["test", "-j2"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/Contract.t.sol:FuzzTimeoutTest
[PASS] test_fuzz_bound(uint256) (runs: [..], [AVG_GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

#[forgetest_init]
fn test_fuzz_fail_on_revert(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.fail_on_revert = false;
        config.fuzz.seed = Some(U256::from(100u32));
    });
    prj.add_source(
        "Counter.sol",
        r#"
contract Counter {
    uint256 public number;

    function setNumber(uint256 newNumber) public {
        require(number > 10000000000, "low number");
        number = newNumber;
    }
}
   "#,
    );

    prj.add_test(
        "CounterTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";
import "src/Counter.sol";

contract CounterTest is Test {
    Counter public counter;

    function setUp() public {
        counter = new Counter();
    }

    function testFuzz_SetNumberRequire(uint256 x) public {
        counter.setNumber(x);
        require(counter.number() == 1);
    }

    function testFuzz_SetNumberAssert(uint256 x) public {
        counter.setNumber(x);
        assertEq(counter.number(), 1);
    }
}
   "#,
    );

    // Tests should not fail as revert happens in Counter contract.
    cmd.args(["test", "--mc", "CounterTest"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 2 tests for test/CounterTest.t.sol:CounterTest
[PASS] testFuzz_SetNumberAssert(uint256) (runs: 256, [AVG_GAS])
[PASS] testFuzz_SetNumberRequire(uint256) (runs: 256, [AVG_GAS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 2 tests passed, 0 failed, 0 skipped (2 total tests)

"#]]);

    // Tested contract does not revert.
    prj.add_source(
        "Counter.sol",
        r#"
contract Counter {
    uint256 public number;

    function setNumber(uint256 newNumber) public {
        number = newNumber;
    }
}
   "#,
    );

    // Tests should fail as revert happens in cheatcode (assert) and test (require) contract.
    cmd.args(["-j1"]).assert_failure().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 2 tests for test/CounterTest.t.sol:CounterTest
[FAIL: assertion failed: [..]] testFuzz_SetNumberAssert(uint256) (runs: 0, [AVG_GAS])
[FAIL: EvmError: Revert; [..]] testFuzz_SetNumberRequire(uint256) (runs: 0, [AVG_GAS])
Suite result: FAILED. 0 passed; 2 failed; 0 skipped; [ELAPSED]
...

Ran 1 test suite [ELAPSED]: 0 tests passed, 2 failed, 0 skipped (2 total tests)

Failing tests:
Encountered 2 failing tests in test/CounterTest.t.sol:CounterTest
[FAIL: assertion failed: [..]; counterexample: calldata=[..] args=[..]] testFuzz_SetNumberAssert(uint256) (runs: 0, [AVG_GAS])
[FAIL: EvmError: Revert; counterexample: calldata=[..] args=[..]] testFuzz_SetNumberRequire(uint256) (runs: 0, [AVG_GAS])

Encountered a total of 2 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 2 failed tests
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);
}

#[cfg(feature = "monad")]
#[forgetest_init]
fn test_fuzz_monad_cheatcode_revert_is_failure(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.fail_on_revert = false;
        config.fuzz.runs = 1;
    });
    prj.add_test(
        "MonadCheatcodeRevert.t.sol",
        r#"
pragma solidity ^0.8.0;

interface StaleMonadVm {
    function removedCheatcode(uint256 value) external;
}

contract MonadCheatcodeRevertTest {
    StaleMonadVm constant MONAD_VM =
        StaleMonadVm(0xc0FFeeCD43A10e1C2b0De63c6CDCFe5B7d0e0CEA);

    function testFuzz_monadVmRevertMustFail(uint256 value) public {
        MONAD_VM.removedCheatcode(value);
    }
}
   "#,
    );

    cmd.args(["test", "--network", "monad", "--mc", "MonadCheatcodeRevertTest"])
        .assert_failure()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/MonadCheatcodeRevert.t.sol:MonadCheatcodeRevertTest
[FAIL: unknown monad cheatcode with selector 0x1c0b1af1; check that your MonadVm interface matches this forge version; counterexample: calldata=[..] args=[..]] testFuzz_monadVmRevertMustFail(uint256) (runs: 0, [AVG_GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/MonadCheatcodeRevert.t.sol:MonadCheatcodeRevertTest
[FAIL: unknown monad cheatcode with selector 0x1c0b1af1; check that your MonadVm interface matches this forge version; counterexample: calldata=[..] args=[..]] testFuzz_monadVmRevertMustFail(uint256) (runs: 0, [AVG_GAS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);
}

#[forgetest_init]
fn forge_fuzz_replay_respects_fuzz_fail_on_revert(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.fail_on_revert = true;
    });
    prj.add_source(
        "Reverter.sol",
        r#"
contract Reverter {
    function boom(uint256 value) public pure {
        value;
        revert("boom");
    }
}
   "#,
    );
    prj.add_test(
        "ForgeFuzzReplayFailOnRevert.t.sol",
        r#"
import {Reverter} from "../src/Reverter.sol";

contract ForgeFuzzReplayFailOnRevertTest {
    Reverter reverter;

    function setUp() public {
        reverter = new Reverter();
    }

    function testFuzz_callsReverter(uint256 value) public view {
        reverter.boom(value);
    }
}
   "#,
    );
    cmd.args(["build", "-q"]).assert_success();

    let abi = artifact_abi(
        prj.root(),
        "out/ForgeFuzzReplayFailOnRevert.t.sol/ForgeFuzzReplayFailOnRevertTest.json",
    );
    let calldata = calldata_for(&abi, "testFuzz_callsReverter", 1);
    let corpus = prj.root().join("corpus");
    std::fs::create_dir_all(&corpus).unwrap();
    write_corpus_entry(&corpus, "00000000-0000-0000-0000-000000000001-1.json", &calldata);

    let replay = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--mc",
            "ForgeFuzzReplayFailOnRevertTest",
            "--corpus-dir",
            "corpus",
        ])
        .assert_failure();
    let stdout = String::from_utf8(replay.get_output().stdout.clone()).unwrap();
    assert!(stdout.contains("failed during replay: fuzz call"), "{stdout}");
}

#[forgetest_init]
fn forge_fuzz_replay_replays_persisted_handler_failures(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 10;
        config.invariant.fail_on_revert = false;
    });
    prj.add_source(
        "AlwaysAssert.sol",
        r#"
contract AlwaysAssert {
    function boom() external { assert(false); }
}
   "#,
    );
    prj.add_test(
        "ForgeFuzzReplayHandlerFailure.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";
import {AlwaysAssert} from "../src/AlwaysAssert.sol";

contract ForgeFuzzReplayHandlerFailureTest is Test {
    AlwaysAssert h;

    function setUp() public {
        h = new AlwaysAssert();
        targetContract(address(h));
    }

    function invariant_ok() public view {}
}
   "#,
    );

    cmd.args(["test", "--mc", "ForgeFuzzReplayHandlerFailureTest", "--mt", "invariant_ok"])
        .assert_failure();

    let replay = cmd
        .forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--mc",
            "ForgeFuzzReplayHandlerFailureTest",
            "--mt",
            "invariant_ok",
        ])
        .assert_failure();
    let stdout = String::from_utf8(replay.get_output().stdout.clone()).unwrap();
    assert!(stdout.contains("Assertion Tests: 1 assertion bug(s) found"), "{stdout}");
    assert!(!stdout.contains("[SKIP: no persisted invariant failure reproduced"), "{stdout}");
}

#[forgetest_init]
fn forge_fuzz_replay_replays_non_anchor_invariant_failure(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 1;
    });
    prj.add_test(
        "ForgeFuzzReplayNonAnchorInvariant.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ForgeFuzzReplayNonAnchorInvariantTest is Test {
    uint256 count;

    function setUp() public {
        bytes4[] memory selectors = new bytes4[](1);
        selectors[0] = this.tick.selector;
        targetSelector(FuzzSelector({addr: address(this), selectors: selectors}));
    }

    function tick() external {
        count++;
    }

    function invariant_a_first() public view {
        require(count >= 0, "a");
    }

    function invariant_b_middle() public view {
        require(count < 1, "middle broken");
    }

    function invariant_c_last() public view {
        require(count >= 0, "c");
    }
}
   "#,
    );

    cmd.args(["test", "--mc", "ForgeFuzzReplayNonAnchorInvariantTest", "-q"]).assert_failure();
    let replay = cmd
        .forge_fuse()
        .args(["fuzz", "replay", "--mc", "ForgeFuzzReplayNonAnchorInvariantTest"])
        .assert_failure();
    let stdout = String::from_utf8(replay.get_output().stdout.clone()).unwrap();
    assert!(stdout.contains("[FAIL: middle broken]"), "{stdout}");
    assert!(!stdout.contains("[SKIP: no persisted invariant failure reproduced"), "{stdout}");
}

// Test 256 runs regardless number of test rejects.
// <https://github.com/foundry-rs/foundry/issues/9054>
#[forgetest_init]
fn test_fuzz_runs_with_rejects(prj: _, cmd: _) {
    prj.add_test(
        "FuzzWithRejectsTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract FuzzWithRejectsTest is Test {
    function testFuzzWithRejects(uint256 x) public pure {
        vm.assume(x < 1_000_000);
    }
}
   "#,
    );

    // Tests should not fail as revert happens in Counter contract.
    cmd.args(["test", "--mc", "FuzzWithRejectsTest"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/FuzzWithRejectsTest.t.sol:FuzzWithRejectsTest
[PASS] testFuzzWithRejects(uint256) (runs: 256, [AVG_GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

// Test that counterexample is not replayed if test changes.
// <https://github.com/foundry-rs/foundry/issues/11927>
#[forgetest_init]
fn test_fuzz_replay_with_changed_test(prj: _, cmd: _) {
    prj.update_config(|config| config.fuzz.seed = Some(U256::from(100u32)));
    prj.add_test(
        "Counter.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract CounterTest is Test {
    function testFuzz_SetNumber(uint256 x) public pure {
        require(x > 200);
    }
}
   "#,
    );
    // Tests should fail and record the minimized counterexample with value 0.
    cmd.args(["test", "-j1"]).assert_failure().stdout_eq(str![[r#"
...
Failing tests:
Encountered 1 failing test in test/Counter.t.sol:CounterTest
[FAIL: EvmError: Revert; counterexample: calldata=0x5c7f60d70000000000000000000000000000000000000000000000000000000000000000 args=[0]] testFuzz_SetNumber(uint256) (runs: 6, [AVG_GAS])
...

"#]]);

    // Change test to assume counterexample 0 is discarded.
    prj.add_test(
        "Counter.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract CounterTest is Test {
    function testFuzz_SetNumber(uint256 x) public pure {
        vm.assume(x != 0);
    }
}
   "#,
    );
    // Test should pass when replay failure with changed assume logic.
    cmd.forge_fuse().args(["test"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/Counter.t.sol:CounterTest
[PASS] testFuzz_SetNumber(uint256) (runs: 256, [AVG_GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);

    // Change test signature.
    prj.add_test(
        "Counter.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract CounterTest is Test {
    function testFuzz_SetNumber(uint8 x) public pure {
    }
}
   "#,
    );
    // Test should pass when replay failure with changed function signature.
    cmd.forge_fuse().args(["test"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/Counter.t.sol:CounterTest
[PASS] testFuzz_SetNumber(uint8) (runs: 256, [AVG_GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);

    // Change test back to the original one that produced the counterexample.
    prj.add_test(
        "Counter.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract CounterTest is Test {
    function testFuzz_SetNumber(uint256 x) public pure {
        require(x > 200);
    }
}
   "#,
    );
    // Test should fail with replayed counterexample 0 (0 runs).
    cmd.forge_fuse().args(["test", "-j1"]).assert_failure().stdout_eq(str![[r#"
...
Failing tests:
Encountered 1 failing test in test/Counter.t.sol:CounterTest
[FAIL: EvmError: Revert; counterexample: calldata=0x5c7f60d70000000000000000000000000000000000000000000000000000000000000000 args=[0]] testFuzz_SetNumber(uint256) (runs: 0, [AVG_GAS])
...

"#]]);
}

#[forgetest_init]
fn test_fuzz_stale_success_does_not_consume_run(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.runs = 1;
        config.fuzz.seed = Some(U256::ONE);
        config.fuzz.dictionary.dictionary_weight = 0;
    });
    prj.add_test(
        "StaleFailure.t.sol",
        r#"
contract StaleFailureTest {
    error Nonzero(uint256 value);

    function testFuzz_slot(uint256 value) public pure {
        if (value != 0) revert Nonzero(value);
    }
}
   "#,
    );

    cmd.args(["test", "--mc", "StaleFailureTest", "-j1"]).assert_failure();

    let failure_file = prj.root().join("cache/fuzz/failures/StaleFailureTest/testFuzz_slot");
    let mut failure: BaseCounterExample =
        serde_json::from_slice(&std::fs::read(&failure_file).unwrap()).unwrap();
    let generated_calldata = failure.calldata.clone();
    assert_ne!(U256::from_be_slice(&generated_calldata[4..]), U256::ZERO);

    let selector = generated_calldata[..4].to_vec();
    failure.calldata = [selector.as_slice(), &[0; 32]].concat().into();
    failure.args = Some("0".to_string());
    failure.raw_args = Some("0".to_string());
    std::fs::write(&failure_file, serde_json::to_vec(&failure).unwrap()).unwrap();

    cmd.forge_fuse().args(["test", "--mc", "StaleFailureTest", "-j1"]).assert_failure();

    let failure: BaseCounterExample =
        serde_json::from_slice(&std::fs::read(&failure_file).unwrap()).unwrap();
    assert_eq!(failure.calldata, generated_calldata);
    assert_eq!(failure.fuzz.seed, Some(U256::ONE));
    assert_eq!(failure.fuzz.run, Some(1));
    assert_eq!(failure.fuzz.worker, Some(0));

    cmd.forge_fuse()
        .args([
            "test",
            "--mc",
            "StaleFailureTest",
            "--fuzz-seed",
            "1",
            "--fuzz-run",
            "1",
            "--fuzz-worker",
            "0",
            "-j1",
        ])
        .assert_failure();

    let failure: BaseCounterExample =
        serde_json::from_slice(&std::fs::read(&failure_file).unwrap()).unwrap();
    assert_eq!(failure.calldata, generated_calldata);
}

#[forgetest_init]
fn gas_report_counts_each_fuzz_sample_once(prj: _, cmd: _) {
    prj.initialize_default_contracts();

    // Each run reads and writes once. setUp also writes once.
    let report = |runs: u32| {
        serde_json::json!([{
            "contract": "src/Counter.sol:Counter",
            "functions": {
                "number()": { "calls": runs, "...": "{...}" },
                "setNumber(uint256)": { "calls": runs + 1, "...": "{...}" }
            },
            "...": "{...}"
        }])
        .to_string()
    };
    cmd.args(["test", "--mt", "testFuzz_SetNumber", "--fuzz-runs", "2", "--gas-report", "--json"])
        .assert_json_stdout(report(2));

    let abi = artifact_abi(prj.root(), "out/Counter.t.sol/CounterTest.json");
    let calldata = calldata_for(&abi, "testFuzz_SetNumber", 1);
    prj.create_file("failure.json", &serde_json::json!({ "calldata": calldata }).to_string());
    cmd.forge_fuse()
        .args(["fuzz", "replay", "--mt", "testFuzz_SetNumber"])
        .args(["--fuzz-input-file", "failure.json", "--gas-report", "--json"])
        .assert_json_stdout(report(1));
}

#[forgetest_init]
fn fuzz_basic(prj: _, cmd: _) {
    prj.add_test(
        "Fuzz.t.sol",
        r#"
import "forge-std/Test.sol";

contract FuzzTest is Test {
    constructor() {
        emit log("constructor");
    }

    function setUp() public {
        emit log("setUp");
    }

    function testShouldFailFuzz(uint8 x) public {
        emit log("testFailFuzz");
        require(x > 128, "should revert");
    }

    function testSuccessfulFuzz(uint128 a, uint128 b) public {
        emit log("testSuccessfulFuzz");
        assertEq(uint256(a) + uint256(b), uint256(a) + uint256(b));
    }

    function testToStringFuzz(bytes32 data) public {
        vm.toString(data);
    }
}
   "#,
    );

    cmd.args(["test"]).assert_failure().stdout_eq(str![[r#"
...
Ran 3 tests for test/Fuzz.t.sol:FuzzTest
[FAIL: should revert; counterexample: calldata=[..] args=[..]] testShouldFailFuzz(uint8) (runs: [..], [AVG_GAS])
[PASS] testSuccessfulFuzz(uint128,uint128) (runs: 256, [AVG_GAS])
[PASS] testToStringFuzz(bytes32) (runs: 256, [AVG_GAS])
Suite result: FAILED. 2 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 2 tests passed, 1 failed, 0 skipped (3 total tests)

Failing tests:
Encountered 1 failing test in test/Fuzz.t.sol:FuzzTest
[FAIL: should revert; counterexample: calldata=[..] args=[..]] testShouldFailFuzz(uint8) (runs: [..], [AVG_GAS])

Encountered a total of 1 failing tests, 2 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);
}

#[forgetest_init]
fn fuzz_failure_persist(prj: _, cmd: _) {
    let persist_dir = prj.cache().parent().unwrap().join("persist");
    assert!(!persist_dir.exists());
    prj.update_config(|config| {
        config.fuzz.failure_persist_dir = Some(persist_dir.clone());
        // Minimized counterexamples of fresh campaigns are equal, so keep the raw ones.
        config.invariant.shrink_run_limit = 0;
    });

    prj.add_test(
        "FuzzFailurePersist.t.sol",
        r#"
import "forge-std/Test.sol";

struct TestTuple {
    address user;
    uint256 amount;
}

contract FuzzFailurePersistTest is Test {
    function test_persist_fuzzed_failure(
        uint256 x,
        int256 y,
        address addr,
        bool cond,
        string calldata test,
        TestTuple calldata tuple,
        address[] calldata addresses
    ) public {
        // dummy assume to trigger runs
        vm.assume(x > 1 && x < 1111111111111111111111111111);
        vm.assume(y > 1 && y < 1111111111111111111111111111);
        require(false);
    }
}
   "#,
    );

    let mut calldata = None;
    let expected = str![[r#"
...
Ran 1 test for test/FuzzFailurePersist.t.sol:FuzzFailurePersistTest
[FAIL: EvmError: Revert; counterexample: calldata=[..] args=[..]] test_persist_fuzzed_failure(uint256,int256,address,bool,string,(address,uint256),address[]) (runs: 0, [AVG_GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]];
    let mut check = |cmd: &mut TestCommand, same: bool| {
        let assert = cmd.assert_failure();
        let output = assert.get_output();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let calldata = calldata.get_or_insert_with(|| {
            let re = Regex::new(r"calldata=(0x[0-9a-fA-F]+)").unwrap();
            re.captures(&stdout).unwrap().get(1).unwrap().as_str().to_string()
        });
        assert_eq!(stdout.contains(calldata.as_str()), same, "\n{stdout}");
        assert.stdout_eq(expected.clone());
    };

    cmd.args(["test", "-j1"]);

    // Run several times, asserting that the failure persists and is the same.
    for _ in 0..3 {
        check(&mut cmd, true);
        assert!(persist_dir.exists());
    }

    // Change dir and run again, asserting that the failure persists. It should be a new failure.
    let new_persist_dir = prj.cache().parent().unwrap().join("persist2");
    assert!(!new_persist_dir.exists());
    prj.update_config(|config| {
        config.fuzz.failure_persist_dir = Some(new_persist_dir.clone());
    });
    check(&mut cmd, false);
    assert!(new_persist_dir.exists());
}

#[forgetest_init]
fn zero_fuzz_runs_rejected(prj: _, cmd: _) {
    prj.update_config(|config| config.fuzz.runs = 0);
    prj.add_test(
        "ZeroFuzzRuns.t.sol",
        r#"
contract ZeroFuzzRunsTest {
    function testFuzz_value(uint256) external pure {}
}
   "#,
    );

    let output = cmd.arg("test").assert_failure();
    let stderr = String::from_utf8_lossy(&output.get_output().stderr);
    assert!(stderr.contains("`fuzz.runs` must be greater than 0"), "{stderr}");

    prj.update_config(|config| config.fuzz.runs = 1);
    prj.add_test(
        "ZeroFuzzRuns.t.sol",
        r#"
contract ZeroFuzzRunsTest {
    /// forge-config: default.fuzz.runs = 0
    function testFuzz_value(uint256) external pure {}
}
   "#,
    );
    let output = cmd.forge_fuse().arg("test").assert_failure();
    let stdout = String::from_utf8_lossy(&output.get_output().stdout);
    assert!(stdout.contains("`fuzz.runs` must be greater than 0"), "{stdout}");
}

// https://github.com/foundry-rs/foundry/pull/735 behavior changed with https://github.com/foundry-rs/foundry/issues/3521
// random values (instead edge cases) are generated if no fixtures defined
#[forgetest_init]
fn fuzz_int(prj: _, cmd: _) {
    prj.add_test(
        "FuzzInt.t.sol",
        r#"
import "forge-std/Test.sol";

contract FuzzNumbersTest is Test {
    function testPositive(int256) public {
        assertTrue(true);
    }

    function testNegativeHalf(int256 val) public {
        assertTrue(val < 2 ** 128 - 1);
    }

    function testNegative0(int256 val) public {
        assertTrue(val == 0);
    }

    function testNegative1(int256 val) public {
        assertTrue(val == -1);
    }

    function testNegative2(int128 val) public {
        assertTrue(val == 1);
    }

    function testNegativeMax0(int256 val) public {
        assertTrue(val == type(int256).max);
    }

    function testNegativeMax1(int256 val) public {
        assertTrue(val == type(int256).max - 2);
    }

    function testNegativeMin0(int256 val) public {
        assertTrue(val == type(int256).min);
    }

    function testNegativeMin1(int256 val) public {
        assertTrue(val == type(int256).min + 2);
    }

    function testEquality(int256 x, int256 y) public {
        int256 xy;

        unchecked {
            xy = x * y;
        }

        // Skip overflowing products without panicking on `type(int256).min / -1`.
        if (x != 0 && (x == -1 ? y == type(int256).min : xy / x != y)) {
            return;
        }

        int256 lhs;
        int256 rhs;
        unchecked {
            lhs = ((xy - 1) / 1e18) + 1;
            rhs = (xy - 1) / (1e18 + 1);
        }
        assertEq(lhs, rhs);
    }
}
   "#,
    );

    cmd.args(["test"]).assert_failure().stdout_eq(str![[r#"
...
Ran 10 tests for test/FuzzInt.t.sol:FuzzNumbersTest
[FAIL: assertion failed[..]] testEquality(int256,int256) (runs: [..], [AVG_GAS])
[FAIL: assertion failed[..]] testNegative0(int256) (runs: [..], [AVG_GAS])
[FAIL: assertion failed[..]] testNegative1(int256) (runs: [..], [AVG_GAS])
[FAIL: assertion failed[..]] testNegative2(int128) (runs: [..], [AVG_GAS])
[FAIL: assertion failed[..]] testNegativeHalf(int256) (runs: [..], [AVG_GAS])
[FAIL: assertion failed[..]] testNegativeMax0(int256) (runs: [..], [AVG_GAS])
[FAIL: assertion failed[..]] testNegativeMax1(int256) (runs: [..], [AVG_GAS])
[FAIL: assertion failed[..]] testNegativeMin0(int256) (runs: [..], [AVG_GAS])
[FAIL: assertion failed[..]] testNegativeMin1(int256) (runs: [..], [AVG_GAS])
[PASS] testPositive(int256) (runs: 256, [AVG_GAS])
Suite result: FAILED. 1 passed; 9 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 9 failed, 0 skipped (10 total tests)
...
"#]]);
}

#[forgetest_init]
fn fuzz_positive(prj: _, cmd: _) {
    prj.add_test(
        "FuzzPositive.t.sol",
        r#"
import "forge-std/Test.sol";

contract FuzzPositive is Test {
    function testSuccessChecker(uint256 val) public {
        assertTrue(true);
    }

    function testSuccessChecker2(int256 val) public {
        assert(val == val);
    }

    function testSuccessChecker3(uint32 val) public {
        assert(val + 0 == val);
    }
}
   "#,
    );

    cmd.args(["test"]).assert_success().stdout_eq(str![[r#"
...
Ran 3 tests for test/FuzzPositive.t.sol:FuzzPositive
[PASS] testSuccessChecker(uint256) (runs: 256, [AVG_GAS])
[PASS] testSuccessChecker2(int256) (runs: 256, [AVG_GAS])
[PASS] testSuccessChecker3(uint32) (runs: 256, [AVG_GAS])
Suite result: ok. 3 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 3 tests passed, 0 failed, 0 skipped (3 total tests)

"#]]);
}

// https://github.com/foundry-rs/foundry/pull/735 behavior changed with https://github.com/foundry-rs/foundry/issues/3521
// random values (instead edge cases) are generated if no fixtures defined
#[forgetest_init]
fn fuzz_uint(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.seed = Some(U256::from(100u32));
    });
    prj.add_test(
        "FuzzUint.t.sol",
        r#"
import "forge-std/Test.sol";

contract FuzzNumbersTest is Test {
    function testPositive(uint256) public {
        assertTrue(true);
    }

    function testNegativeHalf(uint256 val) public {
        assertTrue(val < 2 ** 128 - 1);
    }

    function testNegative0(uint256 val) public {
        assertTrue(val == 0);
    }

    function testNegative2(uint256 val) public {
        assertTrue(val == 2);
    }

    function testNegative2Max(uint256 val) public {
        assertTrue(val == type(uint256).max - 2);
    }

    function testNegativeMax(uint256 val) public {
        assertTrue(val == type(uint256).max);
    }

    function testEquality(uint256 x, uint256 y) public {
        uint256 xy;

        unchecked {
            xy = x * y;
        }

        if ((x != 0 && xy / x != y)) {
            return;
        }

        assertEq(((xy - 1) / 1e18) + 1, (xy - 1) / (1e18 + 1));
    }
}
   "#,
    );

    cmd.args(["test"]).assert_failure().stdout_eq(str![[r#"
...
Ran 7 tests for test/FuzzUint.t.sol:FuzzNumbersTest
[FAIL: assertion failed[..]] testEquality(uint256,uint256) (runs: [..], [AVG_GAS])
[FAIL: assertion failed[..]] testNegative0(uint256) (runs: [..], [AVG_GAS])
[FAIL: assertion failed[..]] testNegative2(uint256) (runs: [..], [AVG_GAS])
[FAIL: assertion failed[..]] testNegative2Max(uint256) (runs: [..], [AVG_GAS])
[FAIL: assertion failed[..]] testNegativeHalf(uint256) (runs: [..], [AVG_GAS])
[FAIL: assertion failed[..]] testNegativeMax(uint256) (runs: [..], [AVG_GAS])
[PASS] testPositive(uint256) (runs: 256, [AVG_GAS])
Suite result: FAILED. 1 passed; 6 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn should_fuzz_literals(prj: _, cmd: _) {
    // Add a source with magic (literal) values
    prj.add_source(
        "Magic.sol",
        r#"
        contract Magic {
            // plain literals
            address constant DAI = 0x6B175474E89094C44Da98b954EedeAC495271d0F;
            uint64 constant MAGIC_NUMBER = 1122334455;
            int32 constant MAGIC_INT = -777;
            bytes32 constant MAGIC_WORD = "abcd1234";
            bytes constant MAGIC_BYTES = hex"deadbeef";
            string constant MAGIC_STRING = "xyzzy";

            function checkAddr(address v) external pure { assert(v != DAI); }
            function checkWord(bytes32 v) external pure { assert(v != MAGIC_WORD); }
            function checkNumber(uint64 v) external pure { assert(v != MAGIC_NUMBER); }
            function checkInteger(int32 v) external pure { assert(v != MAGIC_INT); }
            function checkString(string memory v) external pure { assert(keccak256(abi.encodePacked(v)) != keccak256(abi.encodePacked(MAGIC_STRING))); }
            function checkBytesFromHex(bytes memory v) external pure { assert(keccak256(v) != keccak256(MAGIC_BYTES)); }
            function checkBytesFromString(bytes memory v) external pure { assert(keccak256(v) != keccak256(abi.encodePacked(MAGIC_STRING))); }
        }
        "#,
    );

    prj.add_test(
        "MagicFuzz.t.sol",
        r#"
            import {Test} from "forge-std/Test.sol";
            import {Magic} from "src/Magic.sol";

            contract MagicTest is Test {
                Magic public magic;
                function setUp() public { magic = new Magic(); }

                function testFuzz_Addr(address v) public view { magic.checkAddr(v); }
                function testFuzz_Number(uint64 v) public view { magic.checkNumber(v); }
                function testFuzz_Integer(int32 v) public view { magic.checkInteger(v); }
                function testFuzz_Word(bytes32 v) public view { magic.checkWord(v); }
                function testFuzz_String(string memory v) public view { magic.checkString(v); }
                function testFuzz_BytesFromHex(bytes memory v) public view { magic.checkBytesFromHex(v); }
                function testFuzz_BytesFromString(bytes memory v) public view { magic.checkBytesFromString(v); }
            }
        "#,
    );

    // Helper to create expected output for a test failure
    let expected_fail = |test_name: &str, type_sig: &str, value: &str| -> String {
        format!(
            r#"No files changed, compilation skipped

Ran 1 test for test/MagicFuzz.t.sol:MagicTest
[FAIL: panic: assertion failed (0x01); counterexample: calldata=[..] args=[{value}]] {test_name}({type_sig}) (runs: [..], [AVG_GAS])
[..]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
...
Encountered a total of 1 failing tests, 0 tests succeeded
...
"#
        )
    };

    // Test address literal fuzzing
    let mut test_literal = |seed: u32,
                            test_name: &'static str,
                            type_sig: &'static str,
                            expected_value: &'static str| {
        // the fuzzer is UNABLE to find a breaking input (fast) when NOT seeding from the AST
        prj.update_config(|config| {
            config.fuzz.runs = 100;
            config.fuzz.dictionary.max_fuzz_dictionary_literals = 0;
            config.fuzz.seed = Some(U256::from(seed));
        });
        cmd.forge_fuse().args(["test", "--match-test", test_name, "-j1"]).assert_success();

        // the fuzzer is ABLE to find a breaking input when seeding from the AST
        prj.update_config(|config| {
            config.fuzz.dictionary.max_fuzz_dictionary_literals = 10_000;
        });

        let expected_output = expected_fail(test_name, type_sig, expected_value);
        cmd.forge_fuse()
            .args(["test", "--match-test", test_name, "-j1"])
            .assert_failure()
            .stdout_eq(expected_output);
    };

    test_literal(101, "testFuzz_Addr", "address", "0x6B175474E89094C44Da98b954EedeAC495271d0F");
    test_literal(200, "testFuzz_Number", "uint64", "1122334455 [1.122e9]");
    test_literal(300, "testFuzz_Integer", "int32", "-777");
    test_literal(
        400,
        "testFuzz_Word",
        "bytes32",
        "0x6162636431323334000000000000000000000000000000000000000000000000", /* bytes32("abcd1234") */
    );
    test_literal(500, "testFuzz_BytesFromHex", "bytes", "0xdeadbeef");
    test_literal(600, "testFuzz_String", "string", "\"xyzzy\"");
    test_literal(999, "testFuzz_BytesFromString", "bytes", "0x78797a7a79"); // abi.encodePacked("xyzzy")
}

// Literals of sources that weren't recompiled still seed the fuzz dictionary, so a fixed seed
// finds the same counterexample after a partial recompile as from scratch.
#[forgetest]
fn should_fuzz_literals_after_partial_recompile(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.runs = 100;
        config.fuzz.seed = Some(U256::from(600));
    });
    // The string reaches the dictionary only as a source literal: the bytecode holds its hash.
    prj.add_test(
        "MagicFuzz.t.sol",
        r#"
contract MagicTest {
    function testFuzz_String(string memory v) public pure {
        assert(keccak256(bytes(v)) != keccak256("xyzzy"));
    }
}
"#,
    );
    prj.add_source("Unrelated.sol", "contract Unrelated { function one() external {} }");

    let expected_output = str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/MagicFuzz.t.sol:MagicTest
[FAIL: panic: assertion failed (0x01); counterexample: calldata=[..] args=["xyzzy"]] testFuzz_String(string) (runs: [..], [AVG_GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/MagicFuzz.t.sol:MagicTest
[FAIL: panic: assertion failed (0x01); counterexample: calldata=[..] args=["xyzzy"]] testFuzz_String(string) (runs: [..], [AVG_GAS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

[SEED] (use `--fuzz-seed` to reproduce)

"#]];
    cmd.arg("test").assert_failure().stdout_eq(expected_output.clone());

    // Only `Unrelated.sol` is recompiled. Remove the persisted failure, so that the fuzzer has to
    // find the counterexample again.
    std::fs::remove_dir_all(prj.root().join("cache/fuzz")).unwrap();
    prj.add_source("Unrelated.sol", "contract Unrelated { function two() external {} }");
    cmd.forge_fuse().arg("test").assert_failure().stdout_eq(expected_output);
}

// Tests that `vm.randomUint()` produces different values across fuzz runs.
// Regression test for https://github.com/foundry-rs/foundry/issues/12817
//
// The issue was that `vm.randomUint()` would produce the same sequence of values
// in every fuzz run because the RNG was seeded identically for each run.
// This test verifies that with many fuzz runs and a small range, we eventually
// hit value 0, which proves the RNG varies across runs.
#[forgetest_init]
fn test_fuzz_random_uint_varies_across_runs(prj: _, cmd: _) {
    prj.add_test(
        "RandomFuzzTest.t.sol",
        r#"
pragma solidity >=0.8.0;

import {Test} from "forge-std/Test.sol";

contract RandomFuzzTest is Test {
    function testFuzz_randomUint_shouldFail(uint256) public {
        uint256 rand = vm.randomUint(0, 4);
        assertTrue(rand != 0, "hit value 0");
    }
}
   "#,
    );

    cmd.args(["test", "--fuzz-seed", "1", "--mt", "testFuzz_randomUint_shouldFail"])
        .assert_failure()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/RandomFuzzTest.t.sol:RandomFuzzTest
[FAIL: hit value 0; counterexample: [..]] testFuzz_randomUint_shouldFail(uint256) (runs: [..], [AVG_GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)
...
"#]]);
}

#[forgetest_init]
fn test_fuzz_run_replays_random_uint_failure(prj: _, cmd: _) {
    prj.add_test(
        "RandomFuzzTest.t.sol",
        r#"
pragma solidity >=0.8.0;

import {Test} from "forge-std/Test.sol";

contract RandomFuzzTest is Test {
    function testFuzz_randomUint_shouldFail(uint256) public {
        uint256 rand = vm.randomUint(0, 4);
        assertTrue(rand != 0, "hit value 0");
    }
}
   "#,
    );

    let expected_output = str![[r#"
...
Ran 1 test for test/RandomFuzzTest.t.sol:RandomFuzzTest
[FAIL: hit value 0; counterexample: [..]] testFuzz_randomUint_shouldFail(uint256) (runs: [..], [AVG_GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]];

    cmd.args(["test", "--fuzz-seed", "1", "--mt", "testFuzz_randomUint_shouldFail", "-j1"])
        .assert_failure()
        .stdout_eq(expected_output.clone());

    let failure_file =
        prj.root().join("cache/fuzz/failures/RandomFuzzTest/testFuzz_randomUint_shouldFail");
    let persisted_failure: BaseCounterExample =
        serde_json::from_slice(&std::fs::read(&failure_file).unwrap()).unwrap();
    assert_eq!(persisted_failure.fuzz.seed, Some(U256::ONE));
    assert_eq!(persisted_failure.fuzz.worker, Some(0));
    let fuzz_run = persisted_failure.fuzz.run.unwrap().to_string();

    cmd.forge_fuse()
        .args([
            "test",
            "--fuzz-seed",
            "1",
            "--fuzz-run",
            &fuzz_run,
            "--mt",
            "testFuzz_randomUint_shouldFail",
            "-j1",
        ])
        .assert_failure()
        .stdout_eq(expected_output.clone());

    cmd.forge_fuse().args(["test", "--rerun", "-j1"]).assert_failure().stdout_eq(expected_output);
}

#[forgetest_init]
fn test_fuzz_run_replays_calldata_failure_after_rejects(prj: _, cmd: _) {
    prj.add_test(
        "FuzzReplayTest.t.sol",
        r#"
pragma solidity >=0.8.0;

import {Test} from "forge-std/Test.sol";

contract FuzzReplayTest is Test {
    function testFuzz_replayAfterReject(uint256 x) public pure {
        vm.assume(x != 0);
        assert(x != 1);
    }
}
   "#,
    );

    cmd.args(["test", "--fuzz-seed", "1", "--mt", "testFuzz_replayAfterReject", "-j1"])
        .assert_failure();

    let failure_file =
        prj.root().join("cache/fuzz/failures/FuzzReplayTest/testFuzz_replayAfterReject");
    let persisted_failure: BaseCounterExample =
        serde_json::from_slice(&std::fs::read(&failure_file).unwrap()).unwrap();
    assert_eq!(persisted_failure.fuzz.run, Some(3));

    cmd.forge_fuse()
        .args([
            "test",
            "--fuzz-seed",
            "1",
            "--fuzz-run",
            "2",
            "--mt",
            "testFuzz_replayAfterReject",
            "-j1",
        ])
        .assert_success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/FuzzReplayTest.t.sol:FuzzReplayTest
[PASS] testFuzz_replayAfterReject(uint256) (runs: 1, [AVG_GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);

    cmd.forge_fuse()
        .args([
            "test",
            "--fuzz-seed",
            "1",
            "--fuzz-run",
            "3",
            "--mt",
            "testFuzz_replayAfterReject",
            "-j1",
        ])
        .assert_failure().stdout_eq(str![[r#"
...
Ran 1 test for test/FuzzReplayTest.t.sol:FuzzReplayTest
[FAIL: panic: assertion failed (0x01); counterexample: calldata=0xffdf48cd0000000000000000000000000000000000000000000000000000000000000001 args=[1]] testFuzz_replayAfterReject(uint256) (runs: 0, [AVG_GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn test_fuzz_rerun_replays_random_uint_failure_without_seed(prj: _, cmd: _) {
    prj.add_test(
        "RandomFuzzTest.t.sol",
        r#"
pragma solidity >=0.8.0;

import {Test} from "forge-std/Test.sol";

contract RandomFuzzTest is Test {
    error Random(uint256 value);

    function testFuzz_randomUint_shouldFail(uint256) public {
        revert Random(vm.randomUint());
    }
}
   "#,
    );

    let expected_output = str![[r#"
...
Ran 1 test for test/RandomFuzzTest.t.sol:RandomFuzzTest
[FAIL: Random([..]); counterexample: [..]] testFuzz_randomUint_shouldFail(uint256) (runs: [..], [AVG_GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
Tip: Run `forge test --rerun` to retry only the 1 failed test
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

[SEED] (use `--fuzz-seed` to reproduce)

"#]];

    let assert = cmd
        .args(["test", "--mt", "testFuzz_randomUint_shouldFail", "-j1"])
        .assert_failure()
        .stdout_eq(expected_output.clone());
    let stdout = String::from_utf8_lossy(&assert.get_output().stdout);
    let reason = random_failure_reason(&stdout);

    let failure_file =
        prj.root().join("cache/fuzz/failures/RandomFuzzTest/testFuzz_randomUint_shouldFail");
    let persisted_failure: BaseCounterExample =
        serde_json::from_slice(&std::fs::read(&failure_file).unwrap()).unwrap();
    let fuzz_seed = format!("{:#x}", persisted_failure.fuzz.seed.unwrap());
    let fuzz_run = persisted_failure.fuzz.run.unwrap().to_string();

    let assert = cmd
        .forge_fuse()
        .args([
            "test",
            "--fuzz-seed",
            &fuzz_seed,
            "--fuzz-run",
            &fuzz_run,
            "--mt",
            "testFuzz_randomUint_shouldFail",
            "-j1",
        ])
        .assert_failure()
        .stdout_eq(expected_output.clone());
    let stdout = String::from_utf8_lossy(&assert.get_output().stdout);
    assert_eq!(random_failure_reason(&stdout), reason, "{stdout}");

    let assert = cmd
        .forge_fuse()
        .args(["test", "--rerun", "-j1"])
        .assert_failure()
        .stdout_eq(expected_output);
    let stdout = String::from_utf8_lossy(&assert.get_output().stdout);
    assert_eq!(random_failure_reason(&stdout), reason, "{stdout}");

    let assert = cmd.forge_fuse().args(["test", "--rerun", "-j1"]).assert_failure();
    let stdout = String::from_utf8_lossy(&assert.get_output().stdout);
    assert_eq!(random_failure_reason(&stdout), reason, "{stdout}");
}

// Fuzzed enum inputs must stay within `0..variant_count`, else the contract rejects them with
// `Panic(0x21)` when decoding, before the test body runs. https://github.com/foundry-rs/foundry/issues/6623
#[forgetest_init]
fn fuzz_bounds_enum_inputs(prj: _, cmd: _) {
    // File-level enum in a non-test source, used as a struct field below, to exercise enum
    // collection from outside the test file.
    prj.add_source(
        "LibEnum.sol",
        r#"
enum LibEnumVal { L0, L1 }
   "#,
    );

    prj.add_test(
        "FuzzEnum.t.sol",
        r#"
import "forge-std/Test.sol";
import {LibEnumVal} from "src/LibEnum.sol";

contract FuzzEnum is Test {
    enum EnumVal { VAL_0, VAL_1, VAL_2 }

    struct WithEnum {
        EnumVal e;
        uint8 raw;
        LibEnumVal lib;
    }

    function testScalarEnum(EnumVal val) public pure {
        assert(uint8(val) < 3);
    }

    function testEnumArray(EnumVal[] memory vals) public pure {
        for (uint256 i; i < vals.length; ++i) {
            assert(uint8(vals[i]) < 3);
        }
    }

    function testEnumInStruct(WithEnum memory s) public pure {
        assert(uint8(s.e) < 3);
        assert(uint8(s.lib) < 2);
    }

    function testEnumInStructArray(WithEnum[] memory xs) public pure {
        for (uint256 i; i < xs.length; ++i) {
            assert(uint8(xs[i].e) < 3);
            assert(uint8(xs[i].lib) < 2);
        }
    }
}
   "#,
    );

    cmd.args(["test", "--mc", "FuzzEnum", "--fuzz-runs", "512"]).assert_success().stdout_eq(str![
        [r#"
...
Ran 4 tests for test/FuzzEnum.t.sol:FuzzEnum
[PASS] testEnumArray(uint8[]) (runs: 512, [AVG_GAS])
[PASS] testEnumInStruct((uint8,uint8,uint8)) (runs: 512, [AVG_GAS])
[PASS] testEnumInStructArray((uint8,uint8,uint8)[]) (runs: 512, [AVG_GAS])
[PASS] testScalarEnum(uint8) (runs: 512, [AVG_GAS])
Suite result: ok. 4 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 4 tests passed, 0 failed, 0 skipped (4 total tests)

"#]
    ]);
}

#[forgetest_init]
fn fuzz_mutations_preserve_enum_bounds(prj: _, cmd: _) {
    let corpus_dir = prj.root().join("enum-corpus");
    prj.update_config(|config| {
        config.fuzz.runs = 256;
        config.fuzz.seed = Some(U256::ONE);
        config.fuzz.corpus.corpus_dir = Some(corpus_dir.clone());
        config.fuzz.corpus.corpus_random_sequence_weight = 0;
        let weights = &mut config.fuzz.corpus.mutation_weights;
        weights.mutation_weight_splice = 0;
        weights.mutation_weight_repeat = 0;
        weights.mutation_weight_interleave = 0;
        weights.mutation_weight_prefix = 0;
        weights.mutation_weight_suffix = 0;
        weights.mutation_weight_abi = 1;
        weights.mutation_weight_cmp = 0;
    });
    prj.add_test(
        "FuzzEnumMutation.t.sol",
        r#"
contract FuzzEnumMutation {
    enum Choice { A, B, C }

    function testEnum(Choice) public pure {}
}
   "#,
    );

    cmd.args(["test", "--mc", "FuzzEnumMutation", "-j1"]).assert_success().stdout_eq(str![[r#"
...
Ran 1 test for test/FuzzEnumMutation.t.sol:FuzzEnumMutation
[PASS] testEnum(uint8) (runs: 256, [AVG_GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);

    std::fs::remove_dir_all(&corpus_dir).unwrap();
    prj.clear_cache_dir();
    prj.update_config(|config| {
        let weights = &mut config.fuzz.corpus.mutation_weights;
        weights.mutation_weight_abi = 0;
        weights.mutation_weight_cmp = 1;
    });
    prj.add_test(
        "FuzzEnumMutation.t.sol",
        r#"
contract FuzzEnumMutation {
    enum Choice { A, B, C }

    function testEnum(Choice) public pure {
        uint256 raw;
        assembly {
            raw := calldataload(4)
        }
        require(raw != 255, "unreachable for a valid enum");
    }
}
   "#,
    );

    cmd.forge_fuse().args(["test", "--mc", "FuzzEnumMutation", "-j1"]).assert_success().stdout_eq(
        str![[r#"
...
Ran 1 test for test/FuzzEnumMutation.t.sol:FuzzEnumMutation
[PASS] testEnum(uint8) (runs: 256, [AVG_GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]],
    );
}

const FUZZ_CASE_ISOLATION: &str = r#"
import {Test} from "forge-std/Test.sol";

abstract contract FuzzCaseIsolation is Test {
    address constant TARGET = address(0x10000);
    address constant PRANK = address(0x20000);
    uint256 counter;

    function setUp() public virtual {
        vm.label(TARGET, "owner");
        counter = 7;
        vm.warp(123);
        vm.roll(456);
    }

    function sender() external view returns (address) {
        return msg.sender;
    }

    function testFuzzAcceptedCaseIsolation(uint256) public {
        checkAndMutate();
    }

    function testFuzzRejectedCaseIsolation(bool accept) public {
        checkAndMutate();
        vm.label(TARGET, accept ? "recipient" : "rejected");
        // Rejection must discard both EVM writes and cheatcode environment and prank changes.
        vm.assume(accept);
    }

    function checkAndMutate() internal {
        assertEq(vm.getLabel(TARGET), "owner");
        require(counter == 7, "case storage leaked");
        require(block.timestamp == 123, "case timestamp leaked");
        require(block.number == 456, "case block leaked");
        require(this.sender() == address(this), "case prank leaked");
        (bool ok, bytes memory output) = TARGET.staticcall("");
        require(ok && abi.decode(output, (uint256)) == 41, "backing storage leaked");

        counter = 8;
        vm.store(TARGET, bytes32(0), bytes32(uint256(99)));
        (ok, output) = TARGET.staticcall("");
        require(ok && abi.decode(output, (uint256)) == 99, "case write missing");
        vm.warp(124);
        vm.roll(457);
        vm.startPrank(PRANK);
        require(this.sender() == PRANK, "case prank missing");
        // Leave the prank and environment changes active at the end of the case.
    }
}

contract LocalFuzzCaseIsolationTest is FuzzCaseIsolation {
    function setUp() public override {
        super.setUp();
        // Returns storage slot zero for any calldata.
        vm.etch(TARGET, hex"60005460005260206000f3");
        vm.store(TARGET, bytes32(0), bytes32(uint256(41)));
    }
}

// The fork supplies TARGET's code and storage.
contract ForkFuzzCaseIsolationTest is FuzzCaseIsolation {}
"#;

// Each stateless fuzz case starts from the post-setup state, whether the previous case was
// accepted or rejected by `vm.assume`.
#[forgetest_init]
fn fuzz_cases_start_from_setup_state(prj: _, cmd: _) {
    prj.add_test("FuzzCaseIsolation.t.sol", FUZZ_CASE_ISOLATION);

    cmd.args([
        "test",
        "--mc",
        "^LocalFuzzCaseIsolationTest$",
        "--fuzz-runs",
        "16",
        "--fuzz-seed",
        "1",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
...
Ran 2 tests for test/FuzzCaseIsolation.t.sol:LocalFuzzCaseIsolationTest
[PASS] testFuzzAcceptedCaseIsolation(uint256) (runs: 16, [AVG_GAS])
[PASS] testFuzzRejectedCaseIsolation(bool) (runs: 16, [AVG_GAS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 2 tests passed, 0 failed, 0 skipped (2 total tests)

"#]]);

    cmd.arg("--json").assert_json_stdout(str![[r#"
{
  "test/FuzzCaseIsolation.t.sol:LocalFuzzCaseIsolationTest": {
    "test_results": {
      "testFuzzRejectedCaseIsolation(bool)": {
        "labeled_addresses": { "0x0000000000000000000000000000000000010000": "recipient" },
        "...": "{...}"
      },
      "...": "{...}"
    },
    "...": "{...}"
  }
}
"#]]);
}

// Same as `fuzz_cases_start_from_setup_state`, with the target's code and storage read from a
// fork.
#[forgetest_init]
async fn fuzz_cases_start_from_setup_state_fork(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let target = Address::from_word(B256::from(U256::from(0x10000)));
    api.anvil_set_code(target, bytes!("60005460005260206000f3")).await.unwrap();
    api.anvil_set_storage_at(target, U256::ZERO, B256::from(U256::from(41))).await.unwrap();
    api.anvil_mine(Some(U256::ONE), None).await.unwrap();

    prj.add_test("FuzzCaseIsolation.t.sol", FUZZ_CASE_ISOLATION);

    cmd.args([
        "test",
        "--mc",
        "^ForkFuzzCaseIsolationTest$",
        "--fuzz-runs",
        "16",
        "--fuzz-seed",
        "1",
        "--fork-url",
        &handle.http_endpoint(),
        "--fork-block-number",
        "1",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
...
Ran 2 tests for test/FuzzCaseIsolation.t.sol:ForkFuzzCaseIsolationTest
[PASS] testFuzzAcceptedCaseIsolation(uint256) (runs: 16, [AVG_GAS])
[PASS] testFuzzRejectedCaseIsolation(bool) (runs: 16, [AVG_GAS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 2 tests passed, 0 failed, 0 skipped (2 total tests)

"#]]);
}

fn random_failure_reason(stdout: &str) -> String {
    Regex::new(r"\[FAIL: (Random\([^)]+\))")
        .unwrap()
        .captures(stdout)
        .unwrap_or_else(|| panic!("{stdout}"))[1]
        .to_string()
}

// `forge fuzz replay` warns when a persisted failure is replayed at a different fork block, and
// keeps persisted handler failures it cannot judge on the changed state. Forks selected by
// `beforeTestSetup` count as the recorded fork block.
#[forgetest_init]
async fn fuzz_replay_warns_on_fork_block_change(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let fork_url = handle.http_endpoint();
    prj.update_config(|config| {
        config.invariant.runs = 1;
        config.invariant.depth = 5;
    });
    prj.add_test(
        "ForkBlockReplay.t.sol",
        &r#"
contract Touch {
    bool public touched;
    function touch() external { touched = true; }
}

contract BlockAssert {
    function poke() external { assert(block.number != 0); }
}

contract ForkBlockFuzzTest {
    function testFuzz_block(uint256) public view {
        require(block.number != 0, "block 0");
    }
}

contract ForkBlockInvariantTest {
    Touch target;
    function setUp() public { target = new Touch(); }
    function invariant_block() public view {
        require(block.number != 0 || !target.touched(), "block 0");
    }
}

contract ForkBlockHandlerTest {
    BlockAssert target;
    function setUp() public { target = new BlockAssert(); }
    function invariant_ok() public view {}
}

interface Vm {
    function createSelectFork(string calldata url) external returns (uint256);
}

contract BeforeSetupForkTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function beforeTestSetup(bytes4) public view returns (bytes[] memory calls) {
        calls = new bytes[](1);
        calls[0] = abi.encodeCall(this.forkAnvil, ());
    }

    function forkAnvil() public {
        vm.createSelectFork("FORK_URL");
    }

    function testFuzz_beforeSetupBlock(uint256) public view {
        require(block.number != 0, "block 0");
    }
}
   "#
        .replace("FORK_URL", &fork_url),
    );

    cmd.args(["test", "--fork-url", &fork_url, "--mc", "^ForkBlock"]).assert_failure();
    let handlers_dir = prj.root().join("cache/invariant/failures/ForkBlockHandlerTest/handlers");
    assert_eq!(find_json_files(&handlers_dir).len(), 1);
    cmd.forge_fuse().args(["test", "--mc", "BeforeSetupForkTest"]).assert_failure();

    api.anvil_mine(Some(U256::ONE), None).await.unwrap();

    cmd.forge_fuse()
        .args(["fuzz", "replay", "--mc", "BeforeSetupForkTest"])
        .assert_success()
        .stdout_eq(str![[r#"
...
[PASS] testFuzz_beforeSetupBlock(uint256) (runs: 1, [AVG_GAS])
...
"#]])
        .stderr_eq(str![[r#"
Warning: Persisted failure for testFuzz_beforeSetupBlock was recorded at fork block 0 but is replayed at block 1; pin the fork block (e.g. `--fork-block-number 0` or a block in `vm.createSelectFork`) to replay it against the recorded state.

"#]]);

    cmd.forge_fuse()
        .args(["fuzz", "replay", "--fork-url", &fork_url, "--mt", "testFuzz_block"])
        .assert_success()
        .stdout_eq(str![[r#"
...
[PASS] testFuzz_block(uint256) (runs: 1, [AVG_GAS])
...
"#]])
        .stderr_eq(str![[r#"
Warning: Persisted failure for testFuzz_block was recorded at fork block 0 but is replayed at block 1; pin the fork block (e.g. `--fork-block-number 0` or a block in `vm.createSelectFork`) to replay it against the recorded state.

"#]]);

    cmd.forge_fuse()
        .args(["fuzz", "replay", "--fork-url", &fork_url, "--mt", "invariant_block"])
        .assert_success()
        .stdout_eq(str![[r#"
...
[SKIP: no persisted invariant failure reproduced for selected invariants] invariant_block() ([GAS])
...
"#]])
        .stderr_eq(str![[r#"
Warning: Persisted failure for invariant_block was recorded at fork block 0 but is replayed at block 1; pin the fork block (e.g. `--fork-block-number 0` or a block in `vm.createSelectFork`) to replay it against the recorded state.

"#]]);

    cmd.forge_fuse()
        .args(["fuzz", "replay", "--fork-url", &fork_url, "--mc", "ForkBlockHandlerTest"])
        .assert_success()
        .stderr_eq(str![[r#"
Warning: Persisted failure for [..] was recorded at fork block 0 but is replayed at block 1; pin the fork block (e.g. `--fork-block-number 0` or a block in `vm.createSelectFork`) to replay it against the recorded state.

"#]]);
    assert_eq!(find_json_files(&handlers_dir).len(), 1);

    cmd.forge_fuse()
        .args([
            "fuzz",
            "replay",
            "--fork-url",
            &fork_url,
            "--fork-block-number",
            "0",
            "--mt",
            "testFuzz_block",
        ])
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: block 0; counterexample: [..]] testFuzz_block(uint256) (block: 0) (runs: 0, [AVG_GAS])
...
"#]])
        .stderr_eq(str![""]);
}

#[forgetest_init]
async fn fork_setup_storage_guidance(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let target = Address::from_word(B256::from(U256::from(0x10000)));
    let key = keccak256(
        DynSolValue::Tuple(vec![
            DynSolValue::Address(target),
            DynSolValue::Uint(U256::from(0x123456), 256),
        ])
        .abi_encode(),
    );
    let value = keccak256(
        DynSolValue::Tuple(vec![
            DynSolValue::Address(target),
            DynSolValue::Uint(U256::from(3), 256),
        ])
        .abi_encode(),
    );
    api.anvil_set_code(target, bytes!("00")).await.unwrap();
    api.anvil_mine(Some(U256::from(2)), None).await.unwrap();
    api.anvil_set_storage_at(target, key.into(), value).await.unwrap();
    api.anvil_mine(Some(U256::ONE), None).await.unwrap();
    prj.update_config(|config| {
        config.fuzz.seed = Some(U256::from(1));
        config.fuzz.runs = 512;
        config.fuzz.dictionary.dictionary_weight = 100;
        config.fuzz.dictionary.include_push_bytes = false;
    });
    prj.add_test(
        "ForkSetupStorage.t.sol",
        &r#"
interface Vm {
    function createSelectFork(string calldata) external returns (uint256);
    function createSelectFork(string calldata, uint256) external returns (uint256);
    function selectFork(uint256) external;
    function rollFork(uint256) external;
    function makePersistent(address) external;
    function setNonceUnsafe(address, uint64) external;
    function load(address, bytes32) external view returns (bytes32);
}

contract GuidedStorage {
    function slot(uint256 salt) public view returns (uint256) {
        return uint256(keccak256(abi.encode(address(this), salt)));
    }

    function probe(uint256 salt) external view {
        uint256 key = slot(salt);
        uint256 value;
        assembly { value := sload(key) }
        require(value == 0);
    }
}

contract RoundTripGuidance {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    GuidedStorage child;
    uint256 forkA;

    function persistent() internal pure virtual returns (bool) { return false; }
    function returnInSetup() internal pure virtual returns (bool) { return true; }

    function setUp() public virtual {
        forkA = vm.createSelectFork("RPC_URL", 0);
        child = new GuidedStorage();
        child.probe(0x123456);
        if (persistent()) vm.makePersistent(address(child));
        vm.createSelectFork("RPC_URL", 0);
        if (returnInSetup()) vm.selectFork(forkA);
    }

    function testFuzz_seed(uint256 value) public view {
        require(value != child.slot(0x123456), "SLOT_FOUND");
    }
}

contract CrossPersistentGuidance is RoundTripGuidance {
    function persistent() internal pure override returns (bool) { return true; }
    function returnInSetup() internal pure override returns (bool) { return false; }
}

contract SameSetupForkedGuidance is RoundTripGuidance {
    function returnInSetup() internal pure override returns (bool) { return false; }

    function setUp() public override {
        super.setUp();
        address previous = address(child);
        vm.setNonceUnsafe(address(this), 1);
        child = new GuidedStorage();
        require(address(child) == previous, "different child address");
    }
}

contract DeferredReturnGuidance is RoundTripGuidance {
    function returnInSetup() internal pure override returns (bool) { return false; }

    function beforeTestSetup(bytes4 selector) public view returns (bytes[] memory calls) {
        calls = new bytes[](1);
        calls[0] = abi.encodeCall(this.prepare, (selector == this.testFuzz_sibling.selector));
    }

    function prepare(bool sibling) public {
        vm.selectFork(forkA);
        if (sibling) child.probe(2);
    }

    function testFuzz_sibling(uint256 value) public view {
        require(value != child.slot(2), "SIBLING_SLOT_FOUND");
    }
}

contract RolledGuidance {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    address constant target = address(0x10000);

    function slot(uint256 salt) internal pure returns (bytes32) {
        return keccak256(abi.encode(target, salt));
    }

    function setUp() public {
        vm.createSelectFork("RPC_URL", 1);
        require(vm.load(target, slot(0x123456)) == 0);
    }

    function beforeTestSetup(bytes4) public pure returns (bytes[] memory calls) {
        calls = new bytes[](1);
        calls[0] = abi.encodeWithSelector(this.prepare.selector);
    }

    function prepare() public {
        // Rolling discards nonpersistent storage from the accepted cache. Seeding must read
        // the new backing value, not assume an observed but uncached slot is still zero.
        vm.rollFork(3);
    }

    function testFuzz_current(uint256 value) public pure {
        require(value != uint256(slot(3)), "BACKING_VALUE_FOUND");
    }
}
"#
        .replace("RPC_URL", &handle.http_endpoint()),
    );

    for contract in ["RoundTripGuidance", "CrossPersistentGuidance", "DeferredReturnGuidance"] {
        cmd.forge_fuse()
            .args(["test", "--mc", &format!("^{contract}$")])
            .assert_failure()
            .stdout_eq(str![[r#"
...
[FAIL: SLOT_FOUND; counterexample: [..]] testFuzz_seed(uint256) (block: 0) (runs: [..], [AVG_GAS])
...
Suite result: FAILED. 0 passed; [..] failed; 0 skipped; [ELAPSED]
...
"#]]);
    }
    cmd.forge_fuse().args(["test", "--mc", "^SameSetupForkedGuidance$"]).assert_success();
    cmd.forge_fuse()
        .args(["test", "--mc", "^RolledGuidance$", "--mt", "testFuzz_current"])
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: BACKING_VALUE_FOUND; counterexample: [..]] testFuzz_current(uint256) (block: 3) (runs: [..], [AVG_GAS])
...
"#]]);

    // Fresh runs must miss these runtime-derived seeds when storage guidance is disabled.
    prj.clear_cache_dir();
    cmd.forge_fuse().env("FOUNDRY_FUZZ_INCLUDE_STORAGE", "false");
    cmd.args([
        "test",
        "--mc",
        "^(RoundTrip|CrossPersistent|DeferredReturn|Rolled|SameSetupForked)Guidance$",
    ])
    .assert_success();
}

// Corpus metrics reported during a fuzz campaign go to stderr, so `--json` stdout stays one JSON
// document.
#[forgetest_init]
fn fuzz_corpus_metrics_keep_json_stdout_clean(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.runs = u32::MAX;
        config.fuzz.timeout = Some(7);
        config.fuzz.corpus.corpus_dir = Some("fuzz_corpus".into());
    });
    prj.add_test(
        "FuzzMetrics.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract FuzzMetricsTest is Test {
    function testFuzz_metrics(uint256) public pure {}
}
   "#,
    );

    // The campaign keeps every worker busy until its timeout, so do not start one per core.
    let output = cmd.args(["test", "--json", "-j2"]).assert_success();
    serde_json::from_slice::<Value>(&output.get_output().stdout).unwrap();
    output.stderr_eq(str![[r#"
...
{"timestamp":[..],"test":"testFuzz_metrics","metrics":[..]}
...
"#]]);
}

// Failing fuzz inputs are minimized to the smallest values that fail the same way.
#[forgetest_init]
fn fuzz_minimizes_counterexample_values(prj: _, cmd: _) {
    prj.add_test(
        "Minimize.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract Checker is Test {
    constructor(uint256 x) {
        assertEq(x, 7);
    }
}

contract Fails {
    function fail() external pure { revert("same"); }
}

contract Bounded {
    error TooBig(uint256 x);

    function check(uint256 x) external pure {
        if (x > 1000) revert TooBig(x);
    }
}

contract Coded {
    error Failed(uint8 code);

    function check(uint256 x) external pure {
        uint8 code;
        if (x > 1e30) code = 1;
        else if (x > 1000) code = 2;
        if (code != 0) revert Failed(code);
    }
}

contract MinimizeTest is Test {
    Fails cleanup = new Fails();
    Fails early = new Fails();
    Fails intended = new Fails();
    Bounded bounded = new Bounded();
    Coded coded = new Coded();
    address halting = address(0x12345);

    function setUp() public {
        vm.etch(halting, hex"fd");
    }

    // Both assertions share the optimized `assertEq` wrapper and differ only by call site.
    function testFuzz_site(uint256 a, uint256 b) public pure {
        if (a > 1000) {
            if (b > 5000) assertEq(b, 0);
            else assertEq(a, 7);
        }
    }

    // Constructor arguments must not keep the assertion from minimizing.
    function testFuzz_ctor(uint256 x) public {
        if (x > 1000) new Checker(x);
    }

    // Every input first reverts in `cleanup`, and zero would fail in `early` instead.
    function testFuzz_caught(uint256 x) public {
        try cleanup.fail() {} catch {}
        if (x == 0) early.fail();
        intended.fail();
    }

    // `halting` halts at a `REVERT` on an empty stack.
    function testFuzz_halt(uint256 x) public {
        (bool ok,) = halting.call{gas: 10000}("");
        assertFalse(ok);
        assertLe(x, 1000);
    }

    // Custom error arguments are compared in full, so values they carry are not minimized.
    function testFuzz_custom(uint256 x) public view {
        bounded.check(x);
    }

    // A failure code raised from one shared revert shrinks only within its own code.
    function testFuzz_code(uint256 x) public view {
        coded.check(x);
    }
}
"#,
    );

    for isolate in [false, true] {
        prj.update_config(|config| {
            config.isolate = isolate;
            config.optimizer = Some(true);
            config.fuzz.seed = Some(U256::ONE);
        });
        cmd.forge_fuse().args(["test", "-j1", "--mc", "MinimizeTest"]).assert_failure().stdout_eq(
            str![[r#"
...
Ran 6 tests for test/Minimize.t.sol:MinimizeTest
[FAIL: same; counterexample: calldata=[..] args=[1]] testFuzz_caught(uint256) (runs: 0, [AVG_GAS])
[FAIL: Failed(1); counterexample: calldata=[..] args=[1000000000000000000000000000001 [1e30]]] testFuzz_code(uint256) (runs: 0, [AVG_GAS])
[FAIL: assertion failed: 1001 != 7; counterexample: calldata=0x1e23fbd300000000000000000000000000000000000000000000000000000000000003e9 args=[1001]] testFuzz_ctor(uint256) (runs: 0, [AVG_GAS])
[FAIL: TooBig(742886487892369547698386939959150855759913659 [7.428e44]); counterexample: calldata=[..] args=[742886487892369547698386939959150855759913659 [7.428e44]]] testFuzz_custom(uint256) (runs: 0, [AVG_GAS])
[FAIL: assertion failed: 1001 > 1000; counterexample: calldata=[..] args=[1001]] testFuzz_halt(uint256) (runs: 0, [AVG_GAS])
[FAIL: assertion failed: 5001 != 0; counterexample: calldata=0x11e5359500000000000000000000000000000000000000000000000000000000000003e90000000000000000000000000000000000000000000000000000000000001389 args=[1001, 5001]] testFuzz_site(uint256,uint256) (runs: 0, [AVG_GAS])
...
"#]],
        );
    }
}

// Counterexamples are kept when their failure cannot be identified or their replay fails
// differently from the campaign.
#[forgetest_init]
fn fuzz_minimization_keeps_unidentified_counterexamples(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.seed = Some(U256::ONE);
        config.optimizer = Some(true);
        config.fs_permissions.add(PathPermission::read_write(prj.root()));
        config.ffi = true;
    });
    prj.add_test(
        "Unidentified.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

// Jumps to the calldata and reverts empty from either 3 or 7, at the same cost.
address constant CHECK = address(0x12345);
// Jumps to the calldata and branches from either 3 or 10, at the same cost, to a shared revert.
address constant BRANCH = address(0x12346);
// Halts at an invalid jump.
address constant HALT = address(0x12347);

contract Checker is Test {
    uint256 public marker;

    function first() external {
        marker = 1;
        assertEq(uint256(1), uint256(0));
    }

    function alternate() external {
        marker = 2;
        assertEq(uint256(1), uint256(0));
    }
}

contract UnidentifiedTest is Test {
    Checker checker = new Checker();

    function setUp() public {
        vm.etch(CHECK, hex"5f35565b5f5ffd5b5f5ffd");
        vm.etch(BRANCH, hex"5f35565b6001601157005b6001601157005b5f5ffd");
        vm.etch(HALT, hex"5f56");
    }

    // Replays fail with the same data as the campaign, which only failed for nonzero inputs,
    // but from another function.
    function testFuzz_replay(uint256 x) public {
        string memory marker = string.concat(vm.projectRoot(), "/replayed");
        bool replay = vm.exists(marker);
        if (!replay) vm.writeFile(marker, "");
        if (replay) checker.alternate();
        else if (x != 0) checker.first();
    }

    // Both `fail()` calls set the same global failure flag, but are told apart by call site.
    function testFuzz_fail(uint256 x) public {
        if (x == 0) fail();
        if (x >= 1000) fail();
    }

    // Replays fail with the same data and gas as the campaign, which only failed for nonzero
    // inputs, but from another revert. Only the campaign creates the marker, through a cheatcode
    // call that costs as much as the replay's environment read and that the replay never makes.
    function testFuzz_drift(uint256 x) public {
        drift(x, "/drifted", CHECK, 4);
    }

    // As above, but both reach the same revert, from another branch.
    function testFuzz_branch(uint256 x) public {
        drift(x, "/branched", BRANCH, 7);
    }

    function drift(uint256 x, string memory file, address target, uint256 offset) internal {
        string memory marker = string.concat(vm.projectRoot(), file);
        bool replay = vm.exists(marker);
        bytes4 write = bytes4(keccak256("writeFile(string,string)"));
        bytes4 read = bytes4(keccak256("envOr(string,string)"));
        bytes4 selector;
        assembly {
            selector := xor(write, mul(replay, xor(write, read)))
        }
        bytes memory data = abi.encodeWithSelector(selector, marker, "");
        address cheats = address(vm);
        assembly {
            pop(call(gas(), cheats, 0, add(data, 32), mload(data), 0, 0))
        }
        bool valid;
        uint256 dest;
        assembly {
            valid := or(replay, iszero(iszero(x)))
            dest := add(3, mul(replay, offset))
        }
        vm.assume(valid);
        (bool ok,) = target.call(abi.encode(dest));
        require(ok);
    }

    // Replays cannot tell where the call halted.
    function testFuzz_halt(uint256) public {
        (bool ok,) = HALT.call{gas: 10000}("");
        require(ok);
    }

    // Replays skip writes and commands outside the EVM, so later reads would see the campaign's.
    function testFuzz_writes(uint256 x) public {
        string memory root = vm.projectRoot();
        vm.writeLine(string.concat(root, "/fuzz-log.txt"), vm.toString(x));
        string[] memory append = new string[](3);
        append[0] = "bash";
        append[1] = "-c";
        append[2] = string.concat("echo >> '", root, "/ffi-log.txt'");
        vm.ffi(append);
        revert();
    }

    // Replays do not start after the test's deadline.
    /// forge-config: default.fuzz.timeout = 1
    function testFuzz_deadline(uint256) public {
        vm.sleep(1100);
        revert();
    }
}
"#,
    );

    // One worker, so only the campaign's first run sees no markers.
    cmd.args(["test", "-j1", "--mc", "UnidentifiedTest", "-q"]).assert_failure();
    // Only the campaign wrote. Windows runners may not have bash.
    let mut logs = vec!["fuzz-log.txt"];
    if cfg!(unix) {
        logs.push("ffi-log.txt");
    }
    for log in logs {
        let lines = std::fs::read_to_string(prj.root().join(log)).unwrap().lines().count();
        assert_eq!(lines, 1, "{log}");
    }
    // All would be minimized to zero.
    for function in [
        "testFuzz_replay",
        "testFuzz_fail",
        "testFuzz_drift",
        "testFuzz_branch",
        "testFuzz_halt",
        "testFuzz_writes",
        "testFuzz_deadline",
    ] {
        let path = prj.root().join("cache/fuzz/failures/UnidentifiedTest").join(function);
        let failure = foundry_common::fs::read_json_file::<BaseCounterExample>(&path).unwrap();
        assert!(!U256::from_be_slice(&failure.calldata[4..]).is_zero(), "{function}");
    }
}

// The seed of a persisted failure that passes by now does not carry over to the next runs. Their
// replays do not have it, so failures would not be minimized.
#[forgetest_init]
fn fuzz_minimizes_failures_after_persisted_replay(prj: _, cmd: _) {
    let mut add_test = |limit: u32| {
        prj.add_test(
            "PersistedSeed.t.sol",
            &format!(
                r#"
import {{Test}} from "forge-std/Test.sol";

contract PersistedSeedTest is Test {{
    function testFuzz_assert(uint256 x) public pure {{
        assertLt(x, {limit});
    }}

    function testFuzz_random(uint256 x) public {{
        vm.randomUint();
        assertLt(x, {limit});
    }}
}}
"#
            ),
        );
    };

    add_test(1);
    cmd.args(["test", "-j1", "--mc", "PersistedSeedTest", "--fuzz-seed", "1"])
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: assertion failed: 1 >= 1; counterexample: calldata=[..] args=[1]] testFuzz_assert(uint256) (runs: 0, [AVG_GAS])
[FAIL: assertion failed: 1 >= 1; counterexample: calldata=[..] args=[1]] testFuzz_random(uint256) (runs: 0, [AVG_GAS])
...
"#]]);

    add_test(1000);
    cmd.forge_fuse()
        .args(["test", "-j1", "--mc", "PersistedSeedTest"])
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: assertion failed: 1000 >= 1000; counterexample: calldata=[..] args=[1000]] testFuzz_assert(uint256) (runs: [..], [AVG_GAS])
[FAIL: assertion failed: 1000 >= 1000; counterexample: calldata=[..] args=[1000]] testFuzz_random(uint256) (runs: [..], [AVG_GAS])
...
"#]]);
}

// A replay can read remote state that the campaign failed to load, whether the test starts on the
// fork or selects it.
#[forgetest_init]
async fn fuzz_minimization_keeps_counterexamples_of_failed_requests(prj: _, cmd: _) {
    let (_api, anvil) = spawn(NodeConfig::test()).await;
    let upstream = anvil.http_endpoint();
    let requested = Arc::new(Mutex::new(BTreeSet::new()));
    let app = post(move |Json(request): Json<Value>| {
        let upstream = upstream.clone();
        // The first request for each storage slot fails.
        let fails = request["method"] == "eth_getStorageAt"
            && requested.lock().insert(request["params"][1].to_string());
        async move {
            if fails {
                return Json(json!({"jsonrpc": "2.0", "id": request["id"],
                    "error": {"code": -32000, "message": "unavailable"}}));
            }
            let response = reqwest::Client::new().post(upstream).json(&request).send().await;
            Json(response.unwrap().json::<Value>().await.unwrap())
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let _server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    prj.update_config(|config| {
        config.fuzz.seed = Some(U256::ONE);
        config.no_storage_caching = true;
        config.optimizer = Some(true);
    });
    prj.add_test(
        "FailedRequests.t.sol",
        &r#"
import {Test} from "forge-std/Test.sol";

// Jumps to the calldata and reverts empty from either 3 or 7, at the same cost.
address constant CHECK = address(0x12345);

abstract contract RemoteTest is Test {
    uint256 fork;

    function setUp() public virtual {
        vm.etch(CHECK, hex"5f35565b5f5ffd5b5f5ffd");
        vm.makePersistent(CHECK);
        fork = vm.createFork("<endpoint>");
    }

    // Both outcomes of the request cost the same, end in an empty revert and have the same reverter,
    // which is the first frame that reverts.
    function check(uint256 slot) internal {
        (bool ok,) = CHECK.call(abi.encode(3));
        // Storage is only requested for accounts that exist, such as Anvil's first one.
        address account = 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266;
        bytes memory data = abi.encodeCall(vm.load, (account, bytes32(slot)));
        address cheats = address(vm);
        uint256 dest;
        assembly {
            let loaded := call(gas(), cheats, 0, add(data, 32), mload(data), 0, 0)
            dest := add(3, mul(loaded, 4))
        }
        (ok,) = CHECK.call(abi.encode(dest));
        require(ok);
    }
}

contract SelectsForkTest is RemoteTest {
    function testFuzz_select(uint256) public {
        vm.selectFork(fork);
        check(1);
    }
}

contract OnForkTest is RemoteTest {
    function setUp() public override {
        super.setUp();
        vm.selectFork(fork);
    }

    function testFuzz_fork(uint256) public {
        check(2);
    }
}
"#
        .replace("<endpoint>", &endpoint),
    );

    cmd.args(["test", "-j1", "--mc", "ForkTest", "-q"]).assert_failure();
    // Both would be minimized to zero.
    for failure in ["SelectsForkTest/testFuzz_select", "OnForkTest/testFuzz_fork"] {
        let path = prj.root().join("cache/fuzz/failures").join(failure);
        let failure = foundry_common::fs::read_json_file::<BaseCounterExample>(&path).unwrap();
        assert!(!U256::from_be_slice(&failure.calldata[4..]).is_zero(), "{}", path.display());
    }
}

// Concurrent corpus-enabled fuzz tests must finish when their workers outnumber rayon threads.
#[forgetest_init]
fn concurrent_corpus_fuzz_tests_finish(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.corpus.corpus_dir = Some(prj.root().join("fuzz_corpus"));
    });
    prj.add_test(
        "ConcurrentCorpus.t.sol",
        r#"
contract ConcurrentCorpusTest {
    function testFuzz_a(uint256) public pure {}
    function testFuzz_b(uint256) public pure {}
    function testFuzz_c(uint256) public pure {}
    function testFuzz_d(uint256) public pure {}
}
   "#,
    );

    cmd.args(["test", "--mc", "ConcurrentCorpusTest", "--threads", "2"]).assert_success();
}

// With `instrumented_edges`, every test executor runs the `EDGECOV` and `CMPLOG` probes, so
// instrumented artifacts also deploy and run outside coverage-guided campaigns.
#[forgetest_init]
fn instrumented_edges_run_probes_in_unit_tests(prj: _, cmd: _) {
    prj.add_test(
        "Probes.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ProbesTest is Test {
    address probed = address(0x1234);

    function setUp() public {
        // PUSH2 1; EDGECOV; PUSH1 2; PUSH1 1; PUSH2 0x0114; CMPLOG; EQ; STOP
        vm.etch(probed, hex"610001c0600260016101" hex"14c11400");
    }

    function test_probes() public {
        (bool ok,) = probed.call("");
        assertTrue(ok);
    }
}
"#,
    );

    cmd.args(["test", "--mc", "ProbesTest"]).assert_failure();
    prj.update_config(|config| config.fuzz.corpus.instrumented_edges = true);
    cmd.assert_success();
}

// With a fixed seed, the outcome of a fuzz campaign does not depend on the worker that is first in
// time. Each worker has its own input stream, and the campaign reports the failure and the cases
// that are first in worker order. The inputs that are first in this order are slow, so the other
// workers complete their runs before.
#[forgetest_init]
fn fuzz_outcome_does_not_depend_on_worker_timing(prj: _, cmd: _) {
    prj.add_test(
        "FuzzWorkerOrder.t.sol",
        r#"
import {console} from "forge-std/console.sol";

contract FuzzWorkerOrderTest {
    // Fails with one of two reasons. The inputs that fail with the first reason are slow.
    function testFuzz_failure(uint256 x) public pure {
        if (x % 8 == 0) {
            burn();
            revert("slow failure");
        }
        require(x % 8 != 1, "fast failure");
    }

    // Passes for every input. One input in eight is slow.
    function testFuzz_success(uint256 x) public pure {
        console.log(x);
        if (x % 8 == 2) {
            burn();
        }
    }

    function burn() internal pure {
        for (uint256 i; i < 5000; ++i) {
            keccak256(abi.encode(i));
        }
    }
}
   "#,
    );

    // Four workers with 64 runs each. With this seed, the second run of the second worker is the
    // first failure, and it is slow. The first worker finds a fast failure in its third run. The
    // first run of the first worker is slow in the passing test.
    let args =
        ["test", "--mc", "FuzzWorkerOrderTest", "--fuzz-seed", "185", "--threads", "4", "-vv"];
    cmd.args(args).assert_failure().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 2 tests for test/FuzzWorkerOrder.t.sol:FuzzWorkerOrderTest
[FAIL: slow failure; counterexample: calldata=0xbcb54bf10000000000000000000000000000000000000000000000000000000000000000 args=[0]] testFuzz_failure(uint256) (runs: 5, [AVG_GAS])
[PASS] testFuzz_success(uint256) (runs: 256, [AVG_GAS])
Logs:
  20545516810883930015437282216

Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 1 failed, 0 skipped (2 total tests)

Failing tests:
Encountered 1 failing test in test/FuzzWorkerOrder.t.sol:FuzzWorkerOrderTest
[FAIL: slow failure; counterexample: calldata=0xbcb54bf10000000000000000000000000000000000000000000000000000000000000000 args=[0]] testFuzz_failure(uint256) (runs: 5, [AVG_GAS])

Encountered a total of 1 failing tests, 1 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);

    // The first worker replays the persisted failure before its first run, so the campaign reports
    // this failure again.
    cmd.forge_fuse().args(args).arg("--json").assert_json_stdout_with_status(
        false,
        str![[r#"
{
  "test/FuzzWorkerOrder.t.sol:FuzzWorkerOrderTest": {
    "test_results": {
      "testFuzz_failure(uint256)": {
        "status": "Failure",
        "reason": "slow failure",
        "counterexample": {
          "Single": {
            "warp": null,
            "roll": null,
            "sender": "0x1804c8ab1f12e6bbf3894d4083f33e07309d1f38",
            "addr": "0x7fa9385be102ac3eac297483dd6233d62b3e1496",
            "calldata": "0xbcb54bf10000000000000000000000000000000000000000000000000000000000000000",
            "contract_name": null,
            "func_name": null,
            "signature": null,
            "args": "0",
            "raw_args": "0",
            "fuzz_seed": "0xb9",
            "fuzz_run": 2,
            "fuzz_worker": 1
          }
        },
        "kind": {
          "Fuzz": {
            "first_case": {
              "gas": 0,
              "stipend": 0
            },
            "runs": 0,
            "mean_gas": 0,
            "median_gas": 0,
            "failed_corpus_replays": 0
          }
        },
        "...": "{...}"
      },
      "testFuzz_success(uint256)": {
        "status": "Success",
        "reason": null,
        "counterexample": null,
        "decoded_logs": [
          "20545516810883930015437282216"
        ],
        "kind": {
          "Fuzz": {
            "first_case": {
              "gas": 1755752,
              "stipend": 21492
            },
            "runs": 256,
            "mean_gas": 240230,
            "median_gas": 3619,
            "failed_corpus_replays": 0
          }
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

// Cmp mutations solve a Solidity `balance == value`, which solc compiles to `SUB` + `JUMPI`,
// where the balance is the input plus a large balance read from another contract.
#[forgetest_init]
fn fuzz_cmp_solves_balance_offset(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.runs = 1000;
        config.fuzz.seed = Some(U256::ONE);
        config.fuzz.corpus.corpus_dir = Some(prj.root().join("corpus"));
    });
    prj.add_test(
        "FuzzCmpBalance.t.sol",
        r#"
contract Token {
    mapping(address => uint256) public balanceOf;

    constructor(address holder, address bob) {
        balanceOf[holder] = type(uint256).max - 1e24;
        balanceOf[bob] = 1e24;
    }

    function transfer(address to, uint256 amount) external {
        unchecked {
            balanceOf[msg.sender] -= amount;
            balanceOf[to] += amount;
        }
    }
}

contract FuzzCmpBalance {
    address constant BOB = address(0xB0B);
    Token token;

    function setUp() public {
        token = new Token(address(this), BOB);
    }

    function testFuzz_balance(uint256 amount) public {
        token.transfer(BOB, amount);
        uint256 value = uint256(keccak256(abi.encode(address(this))));
        if (token.balanceOf(BOB) == value) revert("hit");
    }
}
   "#,
    );

    cmd.args(["test", "--mc", "FuzzCmpBalance", "-j1"]).assert_failure().stdout_eq(str![[r#"
...
Ran 1 test for test/FuzzCmpBalance.t.sol:FuzzCmpBalance
[FAIL: hit; counterexample: [..]] testFuzz_balance(uint256) (runs: [..], [AVG_GAS])
...
"#]]);
}

// Cmp mutations solve a comparison from a reloaded corpus, whose replay already covers it.
#[forgetest_init]
fn fuzz_cmp_solves_from_replayed_corpus(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.runs = 1;
        config.fuzz.seed = Some(U256::ONE);
        config.fuzz.corpus.corpus_dir = Some(prj.root().join("corpus"));
    });
    prj.add_test(
        "FuzzCmpReplay.t.sol",
        r#"
contract FuzzCmpReplay {
    function testFuzz_replay(uint256 x) public view {
        uint256 value = uint256(keccak256(abi.encode(address(this))));
        unchecked {
            if (value - x == 7) revert("hit");
        }
    }
}
   "#,
    );

    cmd.args(["test", "--mc", "FuzzCmpReplay", "-j1"]).assert_success();
    prj.update_config(|config| config.fuzz.runs = 1000);
    cmd.assert_failure().stdout_eq(str![[r#"
...
[FAIL: hit; counterexample: [..]] testFuzz_replay(uint256) (runs: [..], [AVG_GAS])
...
"#]]);
}

// Cmp probe runs of a call with new coverage leave no effects outside the EVM, so the log holds
// one line per fuzz run.
#[forgetest_init]
fn fuzz_cmp_probes_skip_host_effects(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.runs = 50;
        config.fuzz.seed = Some(U256::ONE);
        config.fuzz.corpus.corpus_dir = Some(prj.root().join("corpus"));
        config.fs_permissions.add(PathPermission::read_write(prj.root()));
    });
    prj.add_test(
        "FuzzCmpProbe.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract FuzzCmpProbe is Test {
    uint256 hits;

    function testFuzz_probe(uint256 a, uint256 b) public {
        vm.writeLine("probe.log", string.concat(vm.toString(a), " ", vm.toString(b)));
        vm.setEnv("FUZZ_CMP_PROBE", vm.toString(a));
        if (a % 1000 + 5 == 700) hits += 1;
        if (b % 1000 == 300) hits += 2;
    }
}
   "#,
    );

    cmd.args(["test", "--mc", "FuzzCmpProbe", "-j1"]).assert_success().stdout_eq(str![[r#"
...
[PASS] testFuzz_probe(uint256,uint256) (runs: 50, [AVG_GAS])
...
"#]]);
    let log = std::fs::read_to_string(prj.root().join("probe.log")).unwrap();
    assert_eq!(log.lines().count(), 50);
}
