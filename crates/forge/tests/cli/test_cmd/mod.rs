//! Contains various tests for `forge test`.

use crate::utils::assert_debug_dump_identifies_contract;
use alloy_primitives::{Address, B256, Bytes, U256, address, bytes};
use alloy_provider::Provider;
use anvil::{EthereumHardfork, NodeConfig, spawn};
use foundry_common::LIBRARY_DEPLOYER;
use foundry_compilers::artifacts::ConfigurableContractArtifact;
use foundry_config::{CompilationRestrictions, SettingsOverrides, filter::GlobMatcher};
use foundry_evm_networks::NetworkConfigs;
use foundry_test_utils::{
    TestCommand,
    rpc::{self, next_etherscan_api_key, rpc_endpoints},
    snapbox::IntoData,
    str,
    util::{OTHER_SOLC_VERSION, OutputExt, SOLC_VERSION},
};
use similar_asserts::assert_eq;
use std::{io::Write, path::PathBuf, str::FromStr};

#[cfg(unix)]
use std::fs;

#[cfg(feature = "base")]
mod base;
mod brutalize;
mod cheatcode_access;
mod cheatcode_libraries;
mod core;
mod discovery;
mod exact_fork;
mod fork_bal;
mod fork_cache;
mod fork_prefetch;
mod fork_state_by_number;
mod fuzz;
mod halts;
mod internal_calls;
mod invariant;
mod logs;
mod mutation;
mod no_z3;
mod repros;
mod showmap;
mod spec;
mod symbolic;
mod symbolic_calls;
mod symbolic_cheatcodes;
mod symbolic_conformance;
mod symbolic_creates;
mod symbolic_cse;
mod symbolic_engine_capabilities;
mod symbolic_equivalence;
mod symbolic_false_pass_prevention;
mod symbolic_helpers;
mod symbolic_inductive;
mod symbolic_invariant;
mod symbolic_limits;
mod symbolic_live;
mod symbolic_loops;
mod symbolic_memory;
mod symbolic_opcodes;
mod symbolic_parity;
mod symbolic_precompiles;
mod symbolic_storage;
mod symbolic_unbounded;
mod symbolic_unbounded_abi;
mod table;
mod trace;

/// Sets up a [`TestCommand`] to run `forge test` on the `/testdata` directory with RPC
/// endpoints written to a `.env` file.
fn setup_testdata_cmd(cmd: &mut TestCommand) {
    let testdata =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testdata").canonicalize().unwrap();
    cmd.current_dir(&testdata);

    let mut dotenv = std::fs::File::create(testdata.join(".env")).unwrap();
    for (name, endpoint) in rpc_endpoints().iter() {
        if let Some(url) = endpoint.endpoint.as_url() {
            let key = format!("RPC_{}", name.to_uppercase());
            writeln!(dotenv, "{key}={url}").unwrap();
        }
    }
    drop(dotenv);
}

/// Contracts excluded from the main `testdata` run because they depend on flaky external RPCs.
/// These are run separately by the `flaky_testdata` test below.
/// Format: pipe-separated regex alternation, e.g. `"Foo|Bar|Baz"`.
const FLAKY_TESTDATA_CONTRACTS: &str = "Issue4232Test|Issue4640Test|Issue14212Test";

// Issue4232Test depends on the public Moonbeam RPC, while Issue14212Test depends on Base
// transaction lookups that are not reliably served by the public Base RPC endpoint used in CI.
const FLAKY_TESTDATA_RUN_CONTRACTS: &str = "Issue4232Test|Issue4640Test";

// Run `forge test` on `/testdata`.
#[forgetest]
fn testdata(cmd: _) {
    setup_testdata_cmd(&mut cmd);

    let mut args = vec!["test"];
    let nmc = format!("--nmc=({FLAKY_TESTDATA_CONTRACTS})");
    args.push(&nmc);

    let orig_assert = cmd.args(args).assert();
    if orig_assert.get_output().status.success() {
        return;
    }
    // Only test failures are retried: a crash writes no `--rerun` failures, so a retry would
    // either rerun everything or only unrelated flaky failures and hide the crash.
    if orig_assert.get_output().status.code() != Some(1) {
        orig_assert.success();
        return;
    }
    let stdout = orig_assert.get_output().stdout_lossy();
    if let Some(i) = stdout.rfind("Suite result:") {
        test_debug!("--- short stdout ---\n\n{}\n\n---", &stdout[i..]);
    }

    // Retry failed tests.
    cmd.args(["--rerun"]);
    let n = 3;
    for i in 1..=n {
        test_debug!("retrying failed tests... ({i}/{n})");
        let assert = cmd.assert();
        if assert.get_output().status.success() {
            return;
        }
    }

    orig_assert.success();
}

#[cfg(feature = "monad")]
#[forgetest]
fn monad_testdata(cmd: _) {
    setup_testdata_cmd(&mut cmd);
    cmd.args(["test", "--network", "monad", "--mc=(MonadStakingTest|MonadReserveBalanceTest)"])
        .assert_success();
}

// Run flaky testdata contracts excluded from the main `testdata` test above.
// Picked up by the nightly `test-flaky` workflow via `cargo nextest run --profile flaky`.
#[forgetest]
fn flaky_testdata(cmd: _) {
    setup_testdata_cmd(&mut cmd);
    let mc = format!("--mc=({FLAKY_TESTDATA_RUN_CONTRACTS})");
    cmd.args(["test", &mc]).assert_success();
}

// Ensures `vm.deployCode` works with the optimism network family active, covering the OP EVM's
// nested frame execution path which is only reachable through this cheatcode.
#[forgetest_init]
fn deploy_code_cheatcode_on_optimism_network(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.networks = foundry_evm_networks::NetworkConfigs::with_optimism();
    });

    prj.add_source(
        "OpCounter.sol",
        r#"
contract OpCounter {
    uint256 public number;

    constructor(uint256 initial) {
        number = initial;
    }

    function increment() external {
        number++;
    }
}
"#,
    );

    prj.add_test(
        "OpDeployCode.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";
import {OpCounter} from "../src/OpCounter.sol";

contract OpDeployCodeTest is Test {
    function testDeployCodeOnOptimism() public {
        address deployed = vm.deployCode("src/OpCounter.sol:OpCounter", abi.encode(41));
        assertGt(deployed.code.length, 0);

        OpCounter counter = OpCounter(deployed);
        assertEq(counter.number(), 41);
        counter.increment();
        assertEq(counter.number(), 42);
    }
}
"#,
    );

    cmd.args(["test", "--match-contract", "OpDeployCodeTest"]).assert_success().stdout_eq(str![[
        r#"
...
Ran 1 test for test/OpDeployCode.t.sol:OpDeployCodeTest
[PASS] testDeployCodeOnOptimism() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#
    ]]);
}

#[forgetest_init]
fn broadcast_deploy_code_cleans_up_after_revert(prj: _, cmd: _) {
    prj.add_source(
        "DeployCodeCleanup.sol",
        r#"
contract DeployCodeCleanup {
    address public caller;

    constructor(bool shouldRevert) {
        require(!shouldRevert, "constructor reverted");
        caller = msg.sender;
    }

    function recordCaller() external {
        caller = msg.sender;
    }
}
"#,
    );

    prj.add_test(
        "DeployCodeCleanup.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";
import {DeployCodeCleanup} from "../src/DeployCodeCleanup.sol";

contract DeployCodeCleanupTest is Test {
    function testBroadcastCleanupAfterRevert() public {
        DeployCodeCleanup local = new DeployCodeCleanup(false);

        vm.broadcast(address(0xA11CE));
        try vm.deployCode(
            "src/DeployCodeCleanup.sol:DeployCodeCleanup",
            abi.encode(true),
            bytes32(uint256(1))
        ) returns (address) {
            fail();
        } catch {}

        local.recordCaller();
        assertEq(local.caller(), address(this));

        vm.broadcast(address(0xB0B));
        address deployed = vm.deployCode(
            "src/DeployCodeCleanup.sol:DeployCodeCleanup",
            abi.encode(false),
            bytes32(uint256(2))
        );
        assertGt(deployed.code.length, 0);

        vm.broadcast(address(0xB0B));
        try vm.deployCode(
            "src/DeployCodeCleanup.sol:DeployCodeCleanup",
            abi.encode(false),
            bytes32(uint256(2))
        ) returns (address) {
            fail();
        } catch {}

        local.recordCaller();
        assertEq(local.caller(), address(this));

        vm.broadcast(address(0xCAFE));
        address finalDeployment = vm.deployCode(
            "src/DeployCodeCleanup.sol:DeployCodeCleanup",
            abi.encode(false),
            bytes32(uint256(3))
        );
        assertGt(finalDeployment.code.length, 0);
    }
}
"#,
    );

    cmd.args(["test", "--match-contract", "DeployCodeCleanupTest"]).assert_success().stdout_eq(
        str![[r#"
...
Ran 1 test for test/DeployCodeCleanup.t.sol:DeployCodeCleanupTest
[PASS] testBroadcastCleanupAfterRevert() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]],
    );
}

// tests that test filters are handled correctly
#[forgetest]
fn can_set_filter_values(prj: _, cmd: _) {
    let patt = regex::Regex::new("test*").unwrap();
    let glob = globset::Glob::from_str("foo/bar/baz*").unwrap();

    // explicitly set patterns
    prj.update_config(|config| {
        config.test_pattern = Some(patt.clone().into());
        config.test_pattern_inverse = None;
        config.contract_pattern = Some(patt.clone().into());
        config.contract_pattern_inverse = None;
        config.path_pattern = Some(glob.clone());
        config.path_pattern_inverse = None;
        config.coverage_pattern_inverse = None;
    });

    let config = cmd.config();

    assert_eq!(config.test_pattern.unwrap().as_str(), patt.as_str());
    assert_eq!(config.test_pattern_inverse, None);
    assert_eq!(config.contract_pattern.unwrap().as_str(), patt.as_str());
    assert_eq!(config.contract_pattern_inverse, None);
    assert_eq!(config.path_pattern.unwrap(), glob);
    assert_eq!(config.path_pattern_inverse, None);
    assert_eq!(config.coverage_pattern_inverse, None);
}

fn dummy_test_filter(cmd: &mut TestCommand) {
    cmd.args(["test", "--match-test", "testA.*", "--no-match-test", "testB.*"]);
    cmd.args(["--match-contract", "TestC.*", "--no-match-contract", "TestD.*"]);
    cmd.args(["--match-path", "*TestE*", "--no-match-path", "*TestF*"]);
}

// tests that a warning is displayed when there are no tests in project, regardless of filters
#[forgetest]
fn warn_no_tests(prj: _, cmd: _) {
    // Must add at least one source to not fail earlier.
    prj.add_source(
        "dummy",
        r"
contract Dummy {}
",
    );

    cmd.arg("test").assert_success().stderr_eq(str![[r#"
Warning: No tests found in project! Forge looks for functions that start with `test`

"#]]);

    cmd.forge_fuse();
    dummy_test_filter(&mut cmd);
    cmd.assert_success().stderr_eq(str![[r#"
Warning: No tests found in project! Forge looks for functions that start with `test`

"#]]);
}

// Test that `--decode-external-storage` decodes storage layouts of external contracts
// fetched from Etherscan when using state diff recording on a fork.
// Uses 1inch token (non-proxy, Solidity 0.6.12) which supports storageLayout output.
#[forgetest_init]
fn decode_external_storage_on_fork(prj: _, cmd: _) {
    let endpoint = rpc::next_http_archive_rpc_url();
    let etherscan_api_key = next_etherscan_api_key();

    prj.add_test(
        "DecodeExternalStorage.t.sol",
        &r#"
import {Test} from "forge-std/Test.sol";

interface IERC20 {
    function transfer(address to, uint256 amount) external returns (bool);
}

contract DecodeExternalStorageTest is Test {
    // 1inch token on mainnet (non-proxy, compiled with Solidity 0.6.12)
    address constant ONE_INCH = 0x111111111117dC0aa78b770fA6A738034120C302;
    // A large 1inch holder
    address constant WHALE = 0xF977814e90dA44bFA03b6295A0616a897441aceC;

    function test_externalStorageDecoding() public {
        vm.createSelectFork("<url>");

        vm.prank(WHALE);

        vm.startStateDiffRecording();
        IERC20(ONE_INCH).transfer(address(this), 1 ether);
        string memory diff = vm.getStateDiffJson();

        // When external storage decoding is enabled, the JSON should contain
        // the decoded mapping label "_balances" from the 1inch token's storage layout.
        assertTrue(vm.contains(diff, "_balances"), "expected decoded '_balances' label in state diff");
    }
}
   "#
        .replace("<url>", &endpoint),
    );

    cmd.args([
        "test",
        "-vvvv",
        "--mt",
        "test_externalStorageDecoding",
        "--decode-external-storage",
        "--etherscan-api-key",
        &etherscan_api_key,
    ])
    .assert_success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/DecodeExternalStorage.t.sol:DecodeExternalStorageTest
[PASS] test_externalStorageDecoding() ([GAS])
...
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Test that `--decode-external-storage` correctly resolves proxy contracts
// by fetching the implementation's storage layout (e.g., USDC is an EIP-1967 proxy).
#[forgetest_init]
fn decode_external_storage_proxy_on_fork(prj: _, cmd: _) {
    let endpoint = rpc::next_http_archive_rpc_url();
    let etherscan_api_key = next_etherscan_api_key();

    prj.add_test(
        "DecodeExternalStorageProxy.t.sol",
        &r#"
import {Test} from "forge-std/Test.sol";

interface IUSDC {
    function transfer(address to, uint256 amount) external returns (bool);
    function balanceOf(address account) external view returns (uint256);
}

contract DecodeExternalStorageProxyTest is Test {
    // USDC on mainnet (EIP-1967 proxy -> FiatTokenV2_2 implementation)
    address constant USDC = 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48;
    // A large USDC holder (Circle/Centre)
    address constant USDC_WHALE = 0x55FE002aefF02F77364de339a1292923A15844B8;

    function test_externalStorageDecodingProxy() public {
        vm.createSelectFork("<url>");

        // Impersonate a whale to perform a transfer
        vm.prank(USDC_WHALE);

        vm.startStateDiffRecording();
        IUSDC(USDC).transfer(address(this), 1_000_000); // 1 USDC (6 decimals)
        string memory diff = vm.getStateDiffJson();

        // The implementation contract (FiatTokenV2_2) has a `balanceAndBlacklistStates` mapping.
        // If proxy resolution works, the decoded JSON should contain the label
        // from the implementation's storage layout, not raw hex slots.
        assertTrue(vm.contains(diff, "balanceAndBlacklistStates"), "expected decoded 'balanceAndBlacklistStates' label from implementation storage layout");
    }
}
   "#
        .replace("<url>", &endpoint),
    );

    cmd.args([
        "test",
        "-vvvv",
        "--mt",
        "test_externalStorageDecodingProxy",
        "--decode-external-storage",
        "--etherscan-api-key",
        &etherscan_api_key,
    ])
    .assert_success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/DecodeExternalStorageProxy.t.sol:DecodeExternalStorageProxyTest
[PASS] test_externalStorageDecodingProxy() ([GAS])
...
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// A local proxy artifact must not override the layout of the bytecode that executed a delegated
// storage write.
#[forgetest_init]
fn decode_external_storage_prefers_delegatecall_layout(prj: _, cmd: _) {
    prj.add_test(
        "DecodeDelegatecallStorage.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract Implementation {
    uint256 public implementationValue;
    bytes32 public constant IMPLEMENTATION_SLOT =
        0x360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc;

    function setValue(uint256 value) external {
        implementationValue = value;
    }
}

contract TransparentUpgradeableProxy {
    uint256 public guessedProxyValue;
}

contract Proxy {
    uint256 public misleadingProxyValue;
    bytes32 private constant IMPLEMENTATION_SLOT =
        0x360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc;

    constructor(address implementation) {
        bytes32 slot = IMPLEMENTATION_SLOT;
        assembly {
            sstore(slot, implementation)
        }
    }

    fallback() external payable {
        bytes32 slot = IMPLEMENTATION_SLOT;
        assembly {
            let implementation := sload(slot)
            calldatacopy(0, 0, calldatasize())
            let success := delegatecall(gas(), implementation, 0, calldatasize(), 0, 0)
            returndatacopy(0, 0, returndatasize())
            if iszero(success) { revert(0, returndatasize()) }
            return(0, returndatasize())
        }
    }
}

contract DecodeDelegatecallStorageTest is Test {
    function test_usesRecordedImplementationLayout() public {
        Implementation implementation = new Implementation();
        Proxy proxy = new Proxy(address(implementation));

        vm.chainId(42);
        vm.startStateDiffRecording();
        Implementation(address(proxy)).setValue(42);
        string memory diff = vm.getStateDiffJson();

        assertTrue(vm.contains(diff, "implementationValue"));
        assertFalse(vm.contains(diff, "misleadingProxyValue"));
        assertFalse(vm.contains(diff, "guessedProxyValue"));

        vm.startStateDiffRecording();
        Implementation(address(proxy)).setValue(43);
        vm.chainId(1);
        string memory priorChainDiff = vm.getStateDiffJson();

        // The current journal can no longer prove the code identity recorded on the prior chain.
        assertFalse(vm.contains(priorChainDiff, "implementationValue"));
        assertFalse(vm.contains(priorChainDiff, "misleadingProxyValue"));
        assertFalse(vm.contains(priorChainDiff, "guessedProxyValue"));
    }
}
"#,
    );

    cmd.args([
        "test",
        "--mt",
        "test_usesRecordedImplementationLayout",
        "--decode-external-storage",
        "--extra-output",
        "storageLayout",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/DecodeDelegatecallStorage.t.sol:DecodeDelegatecallStorageTest
[PASS] test_usesRecordedImplementationLayout() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// Proxy storage written by both the proxy's own code and its implementations decodes each slot
// with the layout of the code that wrote it last, even for proxies created during the recording.
// Libraries write with their caller's layout under both the legacy and the IR pipeline.
// The EIP-1967 slots, which no layout covers, are labeled too.
#[forgetest_init]
fn state_diff_decodes_proxy_storage_by_writer(prj: _, cmd: _) {
    prj.add_test(
        "StateDiffProxy.t.sol",
        r#"
import {Test, console} from "forge-std/Test.sol";

library MintLib {
    struct Stats {
        uint256 minted;
    }

    function add(Stats storage stats, uint256 amount) external {
        stats.minted += amount;
    }
}

contract TokenV1 {
    address public owner;
    uint256 public value;
    MintLib.Stats public stats;

    function initialize(address owner_) external {
        owner = owner_;
    }

    function setValue(uint256 value_) external {
        value = value_;
    }

    function mint(uint256 amount) external {
        MintLib.add(stats, amount);
    }
}

contract TokenV2 {
    address public owner;
    uint256 public balance;
    MintLib.Stats public stats;
    uint256 public extra;

    function setExtra(uint256 extra_) external {
        extra = extra_;
    }
}

contract ERC1967Proxy {
    bytes32 private constant IMPLEMENTATION_SLOT =
        0x360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc;

    constructor(address implementation, bytes memory data) {
        _upgradeTo(implementation, data);
    }

    function upgradeTo(address implementation) external {
        _upgradeTo(implementation, "");
    }

    function _upgradeTo(address implementation, bytes memory data) internal {
        bytes32 slot = IMPLEMENTATION_SLOT;
        assembly {
            sstore(slot, implementation)
        }
        if (data.length > 0) {
            (bool success,) = implementation.delegatecall(data);
            require(success);
        }
    }

    receive() external payable {}

    fallback() external payable {
        bytes32 slot = IMPLEMENTATION_SLOT;
        assembly {
            let implementation := sload(slot)
            calldatacopy(0, 0, calldatasize())
            let success := delegatecall(gas(), implementation, 0, calldatasize(), 0, 0)
            returndatacopy(0, 0, returndatasize())
            if iszero(success) { revert(0, returndatasize()) }
            return(0, returndatasize())
        }
    }
}

contract AdminBeaconProxy {
    constructor(address admin, address beacon) {
        assembly {
            sstore(0xb53127684a568b3173ae13b9f8a6016e243e63b6e8ee1178d6a717850b5d6103, admin)
            sstore(0xa3f0ad74e5423aebfd80d3ef4346578335a9a72aeaee59ff6cb3582b35133d50, beacon)
        }
    }
}

contract LegacyImplementation {
    address private reserved;
    uint256 public value;

    function setValue(uint256 value_) external {
        value = value_;
    }
}

contract LegacyProxy {
    address public target;

    function upgradeTo(address target_) external {
        target = target_;
    }

    receive() external payable {}

    fallback() external payable {
        address implementation = target;
        assembly {
            calldatacopy(0, 0, calldatasize())
            let success := delegatecall(gas(), implementation, 0, calldatasize(), 0, 0)
            returndatacopy(0, 0, returndatasize())
            if iszero(success) { revert(0, returndatasize()) }
            return(0, returndatasize())
        }
    }
}

contract FacetA {
    uint256 public a;

    function setA(uint256 a_) external {
        a = a_;
    }
}

contract FacetB {
    uint256 private reservedB;
    uint256 public b;

    function setB(uint256 b_) external {
        b = b_;
    }
}

contract Router {
    address private immutable FACET_A;
    address private immutable FACET_B;

    constructor(address facetA, address facetB) {
        FACET_A = facetA;
        FACET_B = facetB;
    }

    receive() external payable {}

    fallback() external payable {
        address facet = msg.sig == FacetA.setA.selector ? FACET_A : FACET_B;
        assembly {
            calldatacopy(0, 0, calldatasize())
            let success := delegatecall(gas(), facet, 0, calldatasize(), 0, 0)
            returndatacopy(0, 0, returndatasize())
            if iszero(success) { revert(0, returndatasize()) }
            return(0, returndatasize())
        }
    }
}

contract StateDiffProxyTest is Test {
    function test_createdProxy() public {
        TokenV1 implementation = new TokenV1();

        vm.startStateDiffRecording();
        ERC1967Proxy proxy = new ERC1967Proxy(
            address(implementation), abi.encodeCall(TokenV1.initialize, (address(0xBEEF)))
        );
        TokenV1(address(proxy)).mint(5);
        console.log(vm.getStateDiff());
    }

    function test_upgradedProxy() public {
        TokenV1 v1 = new TokenV1();
        TokenV2 v2 = new TokenV2();
        ERC1967Proxy proxy = new ERC1967Proxy(address(v1), "");

        vm.startStateDiffRecording();
        TokenV1(address(proxy)).setValue(7);
        ERC1967Proxy(payable(address(proxy))).upgradeTo(address(v2));
        TokenV2(address(proxy)).setExtra(9);
        console.log(vm.getStateDiff());
    }

    function test_disjointFacets() public {
        Router router = new Router(address(new FacetA()), address(new FacetB()));

        vm.startStateDiffRecording();
        FacetA(address(router)).setA(1);
        FacetB(address(router)).setB(2);
        console.log(vm.getStateDiff());
    }

    function test_legacyProxy() public {
        LegacyImplementation implementation = new LegacyImplementation();
        LegacyProxy proxy = new LegacyProxy();

        vm.startStateDiffRecording();
        proxy.upgradeTo(address(implementation));
        LegacyImplementation(address(proxy)).setValue(3);
        console.log(vm.getStateDiff());
    }

    function test_adminAndBeaconSlots() public {
        vm.startStateDiffRecording();
        new AdminBeaconProxy(address(0xA11CE), address(0xBEAC0));
        console.log(vm.getStateDiff());
    }
}
"#,
    );

    cmd.args(["test", "-vv", "--mc", "StateDiffProxyTest", "--extra-output", "storageLayout"])
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 5 tests for test/StateDiffProxy.t.sol:StateDiffProxyTest
[PASS] test_adminAndBeaconSlots() ([GAS])
Logs:
  0x4e59b44847b379578588920cA78FbF26c0B4956C
  - nonce diff: 1 → 0
  
  0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f
  contract: test/StateDiffProxy.t.sol:AdminBeaconProxy
  - nonce diff: 0 → 1
  - state diff:
  @ 0xa3f0ad74e5423aebfd80d3ef4346578335a9a72aeaee59ff6cb3582b35133d50 (eip1967.proxy.beacon, address): 0x0000000000000000000000000000000000000000 → 0x00000000000000000000000000000000000bEaC0
  @ 0xb53127684a568b3173ae13b9f8a6016e243e63b6e8ee1178d6a717850b5d6103 (eip1967.proxy.admin, address): 0x0000000000000000000000000000000000000000 → 0x00000000000000000000000000000000000A11cE
  
  0xdac9037487c61494313C4e5133237D130bAd814d
  - nonce diff: 0 → 1
  

[PASS] test_createdProxy() ([GAS])
Logs:
  0x2e234DAe75C793f67A35089C9d99245E1C58470b
  contract: test/StateDiffProxy.t.sol:ERC1967Proxy
  - nonce diff: 0 → 1
  - state diff:
  @ 0x0000000000000000000000000000000000000000000000000000000000000000 (owner, address): 0x0000000000000000000000000000000000000000 → 0x000000000000000000000000000000000000bEEF
  @ 0x0000000000000000000000000000000000000000000000000000000000000002 (stats, (uint256,)): 0x0000000000000000000000000000000000000000000000000000000000000000 → 0x0000000000000000000000000000000000000000000000000000000000000005
      minted (uint256): 0 → 5
  @ 0x360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc (eip1967.proxy.implementation, address): 0x0000000000000000000000000000000000000000 → 0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f
  
  0x4e59b44847b379578588920cA78FbF26c0B4956C
  - nonce diff: 1 → 0
  
  0xdac9037487c61494313C4e5133237D130bAd814d
  contract: test/StateDiffProxy.t.sol:MintLib
  - nonce diff: 0 → 1
  

[PASS] test_disjointFacets() ([GAS])
Logs:
  0x4e59b44847b379578588920cA78FbF26c0B4956C
  - nonce diff: 1 → 0
  
  0xdac9037487c61494313C4e5133237D130bAd814d
  - nonce diff: 0 → 1
  
  0xF62849F9A0B5Bf2913b396098F7c7019b51A820a
  contract: test/StateDiffProxy.t.sol:Router
  - state diff:
  @ 0x0000000000000000000000000000000000000000000000000000000000000000 (a, uint256): 0 → 1
  @ 0x0000000000000000000000000000000000000000000000000000000000000001 (b, uint256): 0 → 2
  

[PASS] test_legacyProxy() ([GAS])
Logs:
  0x2e234DAe75C793f67A35089C9d99245E1C58470b
  contract: test/StateDiffProxy.t.sol:LegacyProxy
  - state diff:
  @ 0x0000000000000000000000000000000000000000000000000000000000000000 (target, address): 0x0000000000000000000000000000000000000000 → 0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f
  @ 0x0000000000000000000000000000000000000000000000000000000000000001 (value, uint256): 0 → 3
  
  0x4e59b44847b379578588920cA78FbF26c0B4956C
  - nonce diff: 1 → 0
  
  0xdac9037487c61494313C4e5133237D130bAd814d
  - nonce diff: 0 → 1
  

[PASS] test_upgradedProxy() ([GAS])
Logs:
  0x4e59b44847b379578588920cA78FbF26c0B4956C
  - nonce diff: 1 → 0
  
  0xdac9037487c61494313C4e5133237D130bAd814d
  - nonce diff: 0 → 1
  
  0xF62849F9A0B5Bf2913b396098F7c7019b51A820a
  contract: test/StateDiffProxy.t.sol:ERC1967Proxy
  - state diff:
  @ 0x0000000000000000000000000000000000000000000000000000000000000001 (value, uint256): 0 → 7
  @ 0x0000000000000000000000000000000000000000000000000000000000000003 (extra, uint256): 0 → 9
  @ 0x360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc (eip1967.proxy.implementation, address): 0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f → 0x2e234DAe75C793f67A35089C9d99245E1C58470b
  

Suite result: ok. 5 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 5 tests passed, 0 failed, 0 skipped (5 total tests)

"#]]);

    cmd.forge_fuse()
        .args([
            "test",
            "-vv",
            "--mt",
            "test_createdProxy",
            "--extra-output",
            "storageLayout",
            "--via-ir",
        ])
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/StateDiffProxy.t.sol:StateDiffProxyTest
[PASS] test_createdProxy() ([GAS])
Logs:
  0x2e234DAe75C793f67A35089C9d99245E1C58470b
  contract: test/StateDiffProxy.t.sol:ERC1967Proxy
  - nonce diff: 0 → 1
  - state diff:
  @ 0x0000000000000000000000000000000000000000000000000000000000000000 (owner, address): 0x0000000000000000000000000000000000000000 → 0x000000000000000000000000000000000000bEEF
  @ 0x0000000000000000000000000000000000000000000000000000000000000002 (stats, (uint256,)): 0x0000000000000000000000000000000000000000000000000000000000000000 → 0x0000000000000000000000000000000000000000000000000000000000000005
      minted (uint256): 0 → 5
  @ 0x360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc (eip1967.proxy.implementation, address): 0x0000000000000000000000000000000000000000 → 0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f
  
  0x4e59b44847b379578588920cA78FbF26c0B4956C
  - nonce diff: 1 → 0
  
  0xEcf409D3202F9C14Ad68524d737c4aa63bA94bB2
  contract: test/StateDiffProxy.t.sol:MintLib
  - nonce diff: 0 → 1
  

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

// Dynamic array elements are labeled at their own slots, whether the array sits at a slot the
// layout knows or at a computed one, and elements packed several to a slot share one label.
#[forgetest_init]
fn state_diff_labels_dynamic_array_elements(prj: _, cmd: _) {
    prj.add_test(
        "StateDiffDynamicArray.t.sol",
        r#"
import {Test, console} from "forge-std/Test.sol";

contract DynamicArrays {
    struct Item {
        uint256 a;
        address b;
    }

    struct Holder {
        uint256 count;
        address[] list;
    }

    struct Pair {
        uint256 a;
        uint256 b;
    }

    uint256[] public nums;
    uint128[] public packed;
    bool[] public flags;
    Item[] public items;
    Holder internal holder;
    mapping(address => uint256[]) public byOwner;
    uint256[][] public nested;
    Item[][] internal grid;
    // An element spanning several slots without an ABI type is not labeled as a whole.
    Pair[2][] internal pairs;

    function push(address owner) public {
        nums.push(7);
        nums.push(9);
        packed.push(5);
        packed.push(6);
        flags.push(true);
        items.push(Item(1, address(0x1234)));
        holder.count = 1;
        holder.list.push(address(0x1234));
        byOwner[owner].push(42);
        nested.push();
        nested[0].push(5);
        grid.push();
        grid[0].push(Item(3, address(0x9abc)));
        pairs.push();
        pairs[0][0].a = 1;
    }
}

contract PackedFlags {
    bool[] public flags;

    function push() public {
        flags.push(true);
    }
}

// OpenZeppelin's `EnumerableSet.AddressSet`, kept in an ERC-7201 namespace.
contract NamespacedSet {
    struct Set {
        bytes32[] _values;
        mapping(bytes32 => uint256) _positions;
    }

    struct AddressSet {
        Set _inner;
    }

    /// @custom:storage-location erc7201:example.storage.Registry
    struct RegistryStorage {
        AddressSet set;
    }

    function _registry() internal pure returns (RegistryStorage storage $) {
        bytes32 slot = keccak256(abi.encode(uint256(keccak256("example.storage.Registry")) - 1))
            & ~bytes32(uint256(0xff));
        assembly {
            $.slot := slot
        }
    }

    function add(address value) public {
        Set storage inner = _registry().set._inner;
        inner._values.push(bytes32(uint256(uint160(value))));
        inner._positions[bytes32(uint256(uint160(value)))] = inner._values.length;
    }
}

contract StateDiffDynamicArrayTest is Test {
    function test_dynamicArrays() public {
        DynamicArrays arrays = new DynamicArrays();
        NamespacedSet set = new NamespacedSet();

        vm.startStateDiffRecording();
        // Keys passed at runtime, since solc folds the hashes of constant keys.
        arrays.push(address(0xAA));
        set.add(address(0x1234));
        console.log(vm.getStateDiff());
    }

    function test_packedArrayJson() public {
        PackedFlags flags = new PackedFlags();

        vm.startStateDiffRecording();
        flags.push();
        console.log(vm.getStateDiffJson());
    }
}
"#,
    );

    cmd.args(["test", "-vv", "--mc", "StateDiffDynamicArrayTest", "--extra-output", "storageLayout"])
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 2 tests for test/StateDiffDynamicArray.t.sol:StateDiffDynamicArrayTest
[PASS] test_dynamicArrays() ([GAS])
Logs:
  0x2e234DAe75C793f67A35089C9d99245E1C58470b
  contract: test/StateDiffDynamicArray.t.sol:NamespacedSet
  - state diff:
  @ 0x1bc5dea3fd74b23c7b599ce4170b61140394f82a0bfca71d7bd6b3e85e8d499f (example.storage.Registry.set._inner._positions[0x0000000000000000000000000000000000000000000000000000000000001234], uint256): 0 → 1
  @ 0x9059e8fd9c5070bf26463002743d587936571e76c7911ed0ac60ce4e404c5200 (example.storage.Registry.set._inner._values, bytes32[]): 0 → 1
  @ 0xae6cff763a4cb355f07f5b0c1bce1427ea6d7a53d2f7e76d57b4d613203b0cf6 (example.storage.Registry.set._inner._values[0], bytes32): 0x0000000000000000000000000000000000000000000000000000000000000000 → 0x0000000000000000000000000000000000000000000000000000000000001234
  
  0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f
  contract: test/StateDiffDynamicArray.t.sol:DynamicArrays
  - state diff:
  @ 0x0000000000000000000000000000000000000000000000000000000000000000 (nums, uint256[]): 0 → 2
  @ 0x0000000000000000000000000000000000000000000000000000000000000001 (packed, uint128[]): 0 → 2
  @ 0x0000000000000000000000000000000000000000000000000000000000000002 (flags, bool[]): 0 → 1
  @ 0x0000000000000000000000000000000000000000000000000000000000000003 (items, DynamicArrays.Item[]): 0 → 1
  @ 0x0000000000000000000000000000000000000000000000000000000000000004 (holder.count, uint256): 0 → 1
  @ 0x0000000000000000000000000000000000000000000000000000000000000005 (holder.list, address[]): 0 → 1
  @ 0x0000000000000000000000000000000000000000000000000000000000000007 (nested, uint256[][]): 0 → 1
  @ 0x0000000000000000000000000000000000000000000000000000000000000008 (grid, DynamicArrays.Item[][]): 0 → 1
  @ 0x0000000000000000000000000000000000000000000000000000000000000009 (pairs, DynamicArrays.Pair[2][]): 0 → 1
  @ 0x036b6384b5eca791c62761152d0c79bb0604c104a5fb6f4eb0703f3154bb3db0 (holder.list[0], address): 0x0000000000000000000000000000000000000000 → 0x0000000000000000000000000000000000001234
  @ 0x2497362b1265b72a2d08ffe21ad6eae809e05da456ede5913d1c8c28d6751f15 (byOwner[0x00000000000000000000000000000000000000AA], uint256[]): 0 → 1
  @ 0x290decd9548b62a8d60345a988386fc84ba6bc95484008f6362f93160ef3e563 (nums[0], uint256): 0 → 7
  @ 0x290decd9548b62a8d60345a988386fc84ba6bc95484008f6362f93160ef3e564 (nums[1], uint256): 0 → 9
  @ 0x405787fa12a823e0f2b7631cc41b3ba8828b3321ca811111fa75cd3aa3bb5ace (flags[0..31], bool[32]): [false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false] → [true, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false]
  @ 0x607bca8f7c1c56da874da29cd62c3769b9880d38a258a91fc6dd1cfb6b4d1a8e (nested[0][0], uint256): 0 → 5
  @ 0x6e1540171b6c0c960b71a7020d9f60077f6af931a8bbf590da0223dacf75c7af: 0x0000000000000000000000000000000000000000000000000000000000000000 → 0x0000000000000000000000000000000000000000000000000000000000000001
  @ 0x9c973ba2c6604c7aed8b01a10af981baaad177814235fed50ee801a71cbd5eb7 (byOwner[0x00000000000000000000000000000000000000AA][0], uint256): 0 → 42
  @ 0xa66cc928b5edb82af9bd49922954155ab7b0942694bea4ce44661d9a8736c688 (nested[0], uint256[]): 0 → 1
  @ 0xa7c46294ffa3fad92dc8422b2e38b688ccf1b86172f5beaf864af9368d2844e5 (grid[0][0].a, uint256): 0 → 3
  @ 0xa7c46294ffa3fad92dc8422b2e38b688ccf1b86172f5beaf864af9368d2844e6 (grid[0][0].b, address): 0x0000000000000000000000000000000000000000 → 0x0000000000000000000000000000000000009ABc
  @ 0xb10e2d527612073b26eecdfd717e6a320cf44b4afac2b0732d9fcbe2b7fa0cf6 (packed[0..1], uint128[2]): [0, 0] → [5, 6]
  @ 0xc2575a0e9e593c00f959f8c92f12db2869c3395a3b0502d05e2516446f71f85b (items[0].a, uint256): 0 → 1
  @ 0xc2575a0e9e593c00f959f8c92f12db2869c3395a3b0502d05e2516446f71f85c (items[0].b, address): 0x0000000000000000000000000000000000000000 → 0x0000000000000000000000000000000000001234
  @ 0xf3f7a9fe364faab93b216da50a3214154f22a0a2b415b23a84c8169e8b636ee3 (grid[0], DynamicArrays.Item[]): 0 → 1
  

[PASS] test_packedArrayJson() ([GAS])
Logs:
  {"0x5615deb798bb3e4dfa0139dfa1b3d433cc23b72f":{"label":null,"contract":"test/StateDiffDynamicArray.t.sol:PackedFlags","balanceDiff":null,"nonceDiff":null,"stateDiff":{"0x0000000000000000000000000000000000000000000000000000000000000000":{"previousValue":"0x0000000000000000000000000000000000000000000000000000000000000000","newValue":"0x0000000000000000000000000000000000000000000000000000000000000001","label":"flags","type":"bool[]","offset":0,"slot":"0","decoded":{"previousValue":"0","newValue":"1"}},"0x290decd9548b62a8d60345a988386fc84ba6bc95484008f6362f93160ef3e563":{"previousValue":"0x0000000000000000000000000000000000000000000000000000000000000000","newValue":"0x0000000000000000000000000000000000000000000000000000000000000001","label":"flags[0..31]","type":"bool[32]","offset":0,"slot":"18569430475105882587588266137607568536673111973893317399460219858819262702947","decoded":{"previousValue":"[false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false]","newValue":"[true, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false, false]"}}}}}

Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 2 tests passed, 0 failed, 0 skipped (2 total tests)

"#]]);
}

// Library attribution must not guess a missing caller or use code from another chain context.
#[forgetest_init]
fn state_diff_library_writer_context(prj: _, cmd: _) {
    prj.add_test(
        "LibraryWriter.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";
import {Vm} from "forge-std/Vm.sol";

library WriterLib {
    struct Stats { uint256 amount; }
    function set(Stats storage stats) external { stats.amount = 42; }
}

contract LibraryWriter {
    WriterLib.Stats public stats;
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function recordAndSet() external returns (string memory) {
        vm.startStateDiffRecording();
        // Clear pending runner accesses so the enclosing frame is absent.
        vm.startStateDiffRecording();
        WriterLib.set(stats);
        return vm.getStateDiffJson();
    }

    function set() external { WriterLib.set(stats); }

    function switchContextAndSet() external returns (string memory) {
        vm.chainId(vm.envUint("STATE_DIFF_CHAIN_ID") + 1);
        vm.etch(address(0x2000), type(Caller).runtimeCode);
        WriterLib.set(stats);
        return vm.getStateDiffJson();
    }
}

contract Caller {
    uint256 public actual;
    function set() external { actual = 42; }
    function run(address target) external returns (string memory) {
        return LibraryWriter(target).recordAndSet();
    }
}

contract Proxy {
    uint256 public proxyDecoy;
    fallback() external {
        (bool ok, bytes memory result) = address(0x2000).delegatecall(msg.data);
        require(ok);
        assembly { return(add(result, 32), mload(result)) }
    }
}

contract PrefixWriterTest {
    WriterLib.Stats public stats;
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function test_completedPrefix() public {
        vm.etch(0x4e59b44847b379578588920cA78FbF26c0B4956C, type(Caller).runtimeCode);
        vm.startStateDiffRecording();
        WriterLib.set(stats);
        string memory slot = string.concat(
            ".", vm.toLowercase(vm.toString(address(this))), ".stateDiff.", vm.toString(bytes32(0))
        );
        string memory diff = vm.getStateDiffJson();
        require(vm.parseJsonKeys(diff, slot).length == 2, "unrecorded parent must stay raw");
        require(vm.parseJsonBytes32(diff, string.concat(slot, ".newValue")) == bytes32(uint256(42)));
    }
}

contract LibraryWriterTest is Test {
    string constant SLOT = ".0x0000000000000000000000000000000000001000.stateDiff.0x0000000000000000000000000000000000000000000000000000000000000000";

    function assertRaw(string memory diff) internal pure {
        assertEq(vm.parseJsonKeys(diff, SLOT).length, 2);
        assertEq(vm.parseJsonBytes32(diff, string.concat(SLOT, ".newValue")), bytes32(uint256(42)));
        assertEq(vm.parseJsonBytes32(diff, string.concat(SLOT, ".previousValue")), bytes32(0));
    }

    function test_missingParentDirect() public {
        vm.etch(address(0x1000), type(LibraryWriter).runtimeCode);
        assertRaw(new Caller().run(address(0x1000)));
    }

    function test_missingParentDelegated() public {
        vm.etch(address(0x1000), type(Proxy).runtimeCode);
        vm.etch(address(0x2000), type(LibraryWriter).runtimeCode);
        assertRaw(new Caller().run(address(0x1000)));
    }

    function test_recordedParent() public {
        vm.etch(address(0x1000), type(LibraryWriter).runtimeCode);
        vm.startStateDiffRecording();
        vm.startStateDiffRecording();
        LibraryWriter(address(0x1000)).set();
        assertEq(vm.parseJsonString(vm.getStateDiffJson(), string.concat(SLOT, ".label")), "stats");
    }

    function test_parentContextChanged() public {
        vm.etch(address(0x1000), type(Proxy).runtimeCode);
        vm.etch(address(0x2000), type(LibraryWriter).runtimeCode);
        vm.chainId(vm.envUint("STATE_DIFF_CHAIN_ID"));
        vm.startStateDiffRecording();
        vm.startStateDiffRecording();
        assertRaw(LibraryWriter(address(0x1000)).switchContextAndSet());
    }

    function checkPriorContext(bool replaceCode) internal {
        vm.etch(address(0x1000), type(Proxy).runtimeCode);
        vm.etch(address(0x2000), type(Caller).runtimeCode);
        vm.chainId(vm.envUint("STATE_DIFF_CHAIN_ID"));
        vm.startStateDiffRecording();
        vm.startStateDiffRecording();
        Caller(address(0x1000)).set();
        vm.chainId(vm.envUint("STATE_DIFF_CHAIN_ID") + 1);
        if (replaceCode) vm.etch(address(0x2000), type(WriterLib).runtimeCode);
        string memory diff = vm.getStateDiffJson();
        assertEq(vm.parseJsonString(diff, string.concat(SLOT, ".label")), "actual");
        assertEq(vm.parseJsonBytes32(diff, string.concat(SLOT, ".newValue")), bytes32(uint256(42)));
    }

    function test_priorContextChangedCode() public { checkPriorContext(true); }
    function test_priorContextControl() public { checkPriorContext(false); }
}
"#,
    );

    cmd.args(["build", "--extra-output", "storageLayout"]).assert_success();

    // Windows resolves the home directory through the known-folder API, not HOME or USERPROFILE.
    // Seed a disposable, unique chain cache at the canonical location on every platform.
    let chain_id = (1u64 << 32) + u64::from(rand::random::<u32>());
    let chain_cache = foundry_config::Config::foundry_etherscan_chain_cache_dir(chain_id).unwrap();
    std::fs::create_dir_all(chain_cache.parent().unwrap()).unwrap();
    let chain_cache = tempfile::Builder::new()
        .prefix(chain_cache.file_name().unwrap().to_str().unwrap())
        .rand_bytes(0)
        .tempdir_in(chain_cache.parent().unwrap())
        .unwrap();
    let cache = chain_cache.path().join("storage_layouts");
    std::fs::create_dir_all(&cache).unwrap();
    for (address, contract) in [(0x1000, "Proxy"), (0x2000, "Caller")] {
        let artifact = foundry_common::fs::read_json_file::<ConfigurableContractArtifact>(
            &prj.artifacts().join(format!("LibraryWriter.t.sol/{contract}.json")),
        )
        .unwrap();
        let layout = serde_json::json!({
            "version": 4,
            "contractName": contract,
            "storageLayout": artifact.storage_layout.unwrap(),
        });
        foundry_common::fs::write_json_file(&cache.join(format!("0x{address:040x}.json")), &layout)
            .unwrap();
    }

    for via_ir in [false, true] {
        cmd.forge_fuse();
        cmd.env("STATE_DIFF_CHAIN_ID", chain_id.to_string());
        cmd.args([
            "test",
            "--mc",
            "LibraryWriterTest|PrefixWriterTest",
            "--decode-external-storage",
            "--offline",
            "--extra-output",
            "storageLayout",
        ]);
        if via_ir {
            cmd.arg("--via-ir");
        }
        cmd.assert_success().stdout_eq(str![[r#"
...
Ran 2 test suites [ELAPSED]: 7 tests passed, 0 failed, 0 skipped (7 total tests)
...
"#]]);
    }
}

// tests that a warning is displayed if there are tests but none match a non-empty filter
#[forgetest]
fn suggest_when_no_tests_match(prj: _, cmd: _) {
    prj.add_source(
        "TestE.t.sol",
        r"
contract TestC {
    function test1() public {
    }
}
   ",
    );

    dummy_test_filter(&mut cmd);
    cmd.assert_success().stderr_eq(str![[r#"
Warning: no tests match the provided pattern:
	match-test: `testA.*`
	no-match-test: `testB.*`
	match-contract: `TestC.*`
	no-match-contract: `TestD.*`
	match-path: `*TestE*`
	no-match-path: `*TestF*`

Did you mean `test1`?

"#]]);
}

// Tests that ABI discovery preserves diagnostics for excluded test contracts.
#[forgetest]
fn warn_when_filtered_tests_are_not_compiled(prj: _, cmd: _) {
    prj.add_source("Dummy.sol", "contract Dummy {}");
    prj.add_test("Filtered.t.sol", "contract Filtered { function testFoo(uint256) public {} }");

    for (dynamic_test_linking, cache) in
        [(false, true), (true, true), (false, false), (true, false)]
    {
        prj.update_config(|config| {
            config.dynamic_test_linking = dynamic_test_linking;
            config.cache = cache;
        });
        cmd.forge_fuse().args(["test", "--mt", "testFoo$"]).assert_success().stderr_eq(str![[r#"
Warning: no tests match the provided pattern:
	match-test: `testFoo$`

Did you mean `testFoo`?

"#]]);
        cmd.forge_fuse().args(["test", "--mc", "Missing"]).assert_success().stderr_eq(str![[r#"
Warning: no tests match the provided pattern:
	match-contract: `Missing`


"#]]);
    }
}

#[forgetest]
fn do_not_count_non_runnable_tests(prj: _, cmd: _) {
    prj.add_source("Dummy.sol", "contract Dummy {}");
    prj.add_test(
        "NotRunnable.t.sol",
        r#"
interface TestInterface { function testInterface() external; }
abstract contract AbstractTest { function testAbstract() public {} }
contract ConstructorTest {
    constructor(uint256) {}
    function testConstructor() public {}
}
"#,
    );

    cmd.args(["test", "--mc", "Missing"]).assert_success().stderr_eq(str![[r#"
Warning: No tests found in project! Forge looks for functions that start with `test`

"#]]);

    prj.add_test("Library.t.sol", "library LibraryTest { function testLibrary() public pure {} }");
    cmd.forge_fuse().args(["test", "--mc", "Missing"]).assert_success().stderr_eq(str![[r#"
Warning: no tests match the provided pattern:
	match-contract: `Missing`


"#]]);
}

// tests that direct import paths are handled correctly
#[forgetest]
fn can_fuzz_array_params(prj: _, cmd: _) {
    prj.insert_ds_test();

    prj.add_source(
        "ATest.t.sol",
        r#"
import "./test.sol";
contract ATest is DSTest {
    function testArray(uint64[2] calldata) external {
        assertTrue(true);
    }
}
   "#,
    );

    cmd.arg("test").assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for src/ATest.t.sol:ATest
[PASS] testArray(uint64[2]) (runs: 256, [AVG_GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

// tests that `bytecode_hash` will be sanitized
#[forgetest]
fn can_test_pre_bytecode_hash(prj: _, cmd: _) {
    prj.insert_ds_test();

    prj.add_source(
        "ATest.t.sol",
        r#"
// pre bytecode hash version, was introduced in 0.6.0
pragma solidity 0.5.17;
import "./test.sol";
contract ATest is DSTest {
    function testArray(uint64[2] calldata) external {
        assertTrue(true);
    }
}
   "#,
    );

    cmd.arg("test").assert_success().stdout_eq(str![[r#"
...
Compiler run successful!

Ran 1 test for src/ATest.t.sol:ATest
[PASS] testArray(uint64[2]) (runs: 256, [AVG_GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

// tests that using the --match-path option only runs files matching the path
#[forgetest]
fn can_test_with_match_path(prj: _, cmd: _) {
    prj.insert_ds_test();

    prj.add_source(
        "ATest.t.sol",
        r#"
import "./test.sol";
contract ATest is DSTest {
    function testPass() external {
        assertTrue(true);
    }
}
   "#,
    );

    prj.add_source(
        "FailTest.t.sol",
        r#"
import "./test.sol";
contract FailTest is DSTest {
    function testNothing() external {
        assertTrue(false);
    }
}
   "#,
    );

    cmd.args(["test", "--match-path", "*src/ATest.t.sol"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for src/ATest.t.sol:ATest
[PASS] testPass() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

// tests that using the --match-path option works with absolute paths
#[forgetest]
fn can_test_with_match_path_absolute(prj: _, cmd: _) {
    prj.insert_ds_test();

    prj.add_source(
        "ATest.t.sol",
        r#"
import "./test.sol";
contract ATest is DSTest {
    function testPass() external {
        assertTrue(true);
    }
}
   "#,
    );

    prj.add_source(
        "FailTest.t.sol",
        r#"
import "./test.sol";
contract FailTest is DSTest {
    function testNothing() external {
        assertTrue(false);
    }
}
   "#,
    );

    let test_path = prj.root().join("src/ATest.t.sol");
    let test_path = test_path.to_string_lossy();

    cmd.args(["test", "--match-path", test_path.as_ref()]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for src/ATest.t.sol:ATest
[PASS] testPass() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

const SIMPLE_CONTRACT: &str = r#"
import "./test.sol";
import "./console.sol";

contract SimpleContract {
    uint256 public num;

    function setValues(uint256 _num) public {
        num = _num;
    }
}

contract SimpleContractTest is DSTest {
    function test() public {
        SimpleContract c = new SimpleContract();
        c.setValues(100);
        console.logUint(100);
    }
}
   "#;

#[forgetest]
fn can_run_test_with_json_output_verbose(prj: _, cmd: _) {
    prj.insert_ds_test();
    prj.insert_console();

    prj.add_source("Simple.t.sol", SIMPLE_CONTRACT);

    // Assert that with verbose output the json output includes the traces
    cmd.args(["test", "-vvvvv", "--json"])
        .assert_success()
        .stdout_eq(file!["../../fixtures/SimpleContractTestVerbose.json": Json]);
}

#[forgetest]
fn test_json_trace_depth_removes_nested_nodes(prj: _, cmd: _) {
    prj.insert_ds_test();
    prj.insert_console();
    prj.add_source("Simple.t.sol", SIMPLE_CONTRACT);

    let output = cmd
        .args(["test", "-vvvvv", "--json", "--trace-depth", "0"])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let output: serde_json::Value = serde_json::from_slice(&output).unwrap();
    let traces = output["src/Simple.t.sol:SimpleContractTest"]["test_results"]["test()"]["traces"]
        .as_array()
        .unwrap();
    assert!(!traces.is_empty());

    for trace in traces {
        let arena = trace[1]["arena"].as_array().unwrap();
        assert_eq!(arena.len(), 1);
        assert!(arena[0]["children"].as_array().unwrap().is_empty());
    }
}

#[forgetest]
fn json_output_suppresses_successful_traces(prj: _, cmd: _) {
    prj.add_test(
        "Mixed.t.sol",
        r#"
contract MixedTest {
    function test_Pass() public pure {}

    function test_Reverts() public pure {
        require(false, "boom");
    }
}
"#,
    );
    let traces = |results: &serde_json::Value, test: &str| {
        results["test/Mixed.t.sol:MixedTest"]["test_results"][test]["traces"]
            .as_array()
            .unwrap()
            .len()
    };

    // Without `-s`, passing tests keep their traces.
    let output = cmd.args(["test", "-vvv", "--json"]).assert_failure().get_output().stdout.clone();
    let results: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_ne!(traces(&results, "test_Pass()"), 0);

    // With `-s`, only failing tests keep their traces.
    let output = cmd
        .forge_fuse()
        .args(["test", "-vvv", "--json", "-s"])
        .assert_failure()
        .get_output()
        .stdout
        .clone();
    let results: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(traces(&results, "test_Pass()"), 0);
    assert_ne!(traces(&results, "test_Reverts()"), 0);

    let json_path = prj.root().join("results.json");
    cmd.forge_fuse().args(["test", "-vvv", "-s", "--json-file"]).arg(&json_path).assert_failure();
    let results: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&json_path).unwrap()).unwrap();
    assert_eq!(traces(&results, "test_Pass()"), 0);
    assert_ne!(traces(&results, "test_Reverts()"), 0);

    // With `--debug`, both JSON outputs still suppress traces while the debugger keeps them.
    let dump_dir = prj.root().join("dump");
    let output = cmd
        .forge_fuse()
        .args(["test", "-vvv", "-s", "--json", "--mt", "test_Pass", "--debug", "--dump"])
        .arg(&dump_dir)
        .arg("--json-file")
        .arg(&json_path)
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let results: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(traces(&results, "test_Pass()"), 0);
    let results: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&json_path).unwrap()).unwrap();
    assert_eq!(traces(&results, "test_Pass()"), 0);
    let dump: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dump_dir.join("trace.json")).unwrap()).unwrap();
    assert_ne!(dump, serde_json::Value::Null);
}

#[forgetest]
fn can_run_test_with_json_output_non_verbose(prj: _, cmd: _) {
    prj.insert_ds_test();
    prj.insert_console();

    prj.add_source("Simple.t.sol", SIMPLE_CONTRACT);

    // Assert that without verbose output the json output does not include the traces
    cmd.args(["test", "--json"])
        .assert_success()
        .stdout_eq(file!["../../fixtures/SimpleContractTestNonVerbose.json": Json]);
}

#[forgetest]
fn json_and_junit_emit_empty_documents_without_matches(prj: _, cmd: _) {
    prj.insert_ds_test();
    prj.insert_console();
    prj.add_source("Simple.t.sol", SIMPLE_CONTRACT);

    // A filter that matches nothing must still produce a parseable document on stdout.
    cmd.args(["test", "--json", "--match-test", "testNoSuch"]).assert_success().stdout_eq(str![[
        r#"
{}

"#
    ]]);

    cmd.forge_fuse().args(["test", "--junit", "--match-test", "testNoSuch"]).assert_success().stdout_eq(str![[
        r#"
<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="Test run" tests="0" skipped="0" failures="0" errors="0" timestamp="[..]" time="0.000">
</testsuites>


"#
    ]]);
}

#[forgetest]
fn can_write_json_results_without_changing_stdout(prj: _, cmd: _) {
    prj.insert_ds_test();
    prj.insert_console();
    prj.add_source("Simple.t.sol", SIMPLE_CONTRACT);

    let json_path = prj.root().join("test-results.json");
    cmd.forge_fuse().args(["test", "--json-file"]).arg(&json_path).assert_success().stdout_eq(
        str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for src/Simple.t.sol:SimpleContractTest
[PASS] test() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]],
    );

    let results: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&json_path).unwrap()).unwrap();
    let result = &results["src/Simple.t.sol:SimpleContractTest"]["test_results"]["test()"];
    assert_eq!(result["status"], "Success");
    assert_eq!(result["logs"], serde_json::json!([]));

    let json_stdout = cmd
        .forge_fuse()
        .args(["test", "-vvvv", "--json"])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    cmd.forge_fuse().args(["test", "-vvvv", "--json-file"]).arg(&json_path).assert_success();
    let mut stdout_results: serde_json::Value = serde_json::from_slice(&json_stdout).unwrap();
    let mut file_results: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&json_path).unwrap()).unwrap();
    for results in [&mut stdout_results, &mut file_results] {
        let suite = &mut results["src/Simple.t.sol:SimpleContractTest"];
        suite.as_object_mut().unwrap().remove("duration");
        suite["test_results"]["test()"].as_object_mut().unwrap().remove("duration");
    }
    assert_eq!(file_results, stdout_results);

    prj.add_test(
        "Failing.t.sol",
        r#"
contract FailingTest {
    function testFail() public pure {
        require(false, "boom");
    }
}
"#,
    );
    cmd.forge_fuse()
        .args(["test", "--match-test", "testFail", "--json-file"])
        .arg(&json_path)
        .assert_failure();
    let failed_results: serde_json::Value =
        serde_json::from_slice(&std::fs::read(json_path).unwrap()).unwrap();
    assert_eq!(
        failed_results["test/Failing.t.sol:FailingTest"]["test_results"]["testFail()"]["status"],
        "Failure"
    );
}

#[forgetest]
fn json_file_fail_fast_preserves_completed_suites(prj: _, cmd: _) {
    prj.add_test(
        "Failing.t.sol",
        r#"
interface VmFail {
    function sleep(uint256 milliseconds) external;
}

contract FailingTest {
    VmFail constant vm = VmFail(address(uint160(uint256(keccak256("hevm cheat code")))));

    function testBreaks() public {
        // Let both suites start, but finish this one first.
        vm.sleep(100);
        require(false, "boom");
    }
}
"#,
    );
    prj.add_test(
        "Passing.t.sol",
        r#"
interface VmPass {
    function sleep(uint256 milliseconds) external;
}

contract PassingTest {
    VmPass constant vm = VmPass(address(uint160(uint256(keccak256("hevm cheat code")))));

    function testPass() public {
        // Complete after the failing suite has stopped console output.
        vm.sleep(500);
    }
}
"#,
    );

    let json_path = prj.root().join("test-results.json");
    let output = cmd
        .args(["test", "--fail-fast", "-j", "2", "--json-file"])
        .arg(&json_path)
        .assert_failure();

    assert!(
        json_path.exists(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.get_output().stdout),
        String::from_utf8_lossy(&output.get_output().stderr)
    );
    let stdout = String::from_utf8_lossy(&output.get_output().stdout);
    assert!(!stdout.contains("Ran 1 test for test/Passing.t.sol:PassingTest"));
    assert!(stdout.contains("Encountered a total of 1 failing tests, 0 tests succeeded"));

    let results: serde_json::Value =
        serde_json::from_slice(&std::fs::read(json_path).unwrap()).unwrap();
    assert_eq!(
        results["test/Failing.t.sol:FailingTest"]["test_results"]["testBreaks()"]["status"],
        "Failure"
    );
    assert_eq!(
        results["test/Passing.t.sol:PassingTest"]["test_results"]["testPass()"]["status"],
        "Success"
    );
}

// tests that `forge test` will pick up tests that are stored in the `test = <path>` config value
#[forgetest]
fn can_run_test_in_custom_test_folder(prj: _, cmd: _) {
    prj.insert_ds_test();

    // explicitly set the test folder
    prj.update_config(|config| config.test = "nested/forge-tests".into());

    let config = cmd.config();
    assert_eq!(config.test, PathBuf::from("nested/forge-tests"));

    prj.add_source(
        "nested/forge-tests/MyTest.t.sol",
        r#"
import "../../test.sol";
contract MyTest is DSTest {
    function testTrue() public {
        assertTrue(true);
    }
}
   "#,
    );

    cmd.arg("test").assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for src/nested/forge-tests/MyTest.t.sol:MyTest
[PASS] testTrue() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

// checks that forge test repeatedly produces the same output
#[forgetest_init]
fn can_test_repeatedly(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    prj.clear();

    cmd.arg("test").assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 2 tests for test/Counter.t.sol:CounterTest
[PASS] testFuzz_SetNumber(uint256) (runs: 256, [AVG_GAS])
[PASS] test_Increment() ([GAS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 2 tests passed, 0 failed, 0 skipped (2 total tests)

"#]]);

    for _ in 0..5 {
        cmd.assert_success().stdout_eq(str![[r#"
No files changed, compilation skipped

Ran 2 tests for test/Counter.t.sol:CounterTest
[PASS] testFuzz_SetNumber(uint256) (runs: 256, [AVG_GAS])
[PASS] test_Increment() ([GAS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 2 tests passed, 0 failed, 0 skipped (2 total tests)

"#]]);
    }
}

// tests that `forge test` will run a test only once after changing the version
#[forgetest]
fn runs_tests_exactly_once_with_changed_versions(prj: _, cmd: _) {
    prj.insert_ds_test();

    prj.add_source(
        "Contract.t.sol",
        r#"
pragma solidity *;

import "./test.sol";

contract ContractTest is DSTest {
    function setUp() public {}

    function testExample() public {
        assertTrue(true);
    }
}
   "#,
    );

    // pin version
    prj.update_config(|config| {
        config.solc = Some(SOLC_VERSION.into());
    });

    cmd.arg("test").assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for src/Contract.t.sol:ContractTest
[PASS] testExample() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);

    // pin version
    prj.update_config(|config| {
        config.solc = Some(OTHER_SOLC_VERSION.into());
    });

    cmd.forge_fuse().arg("test").assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for src/Contract.t.sol:ContractTest
[PASS] testExample() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

#[forgetest_init]
fn links_library_artifacts_across_versions(prj: _, cmd: _) {
    prj.wipe_contracts();
    prj.update_config(|config| config.solc = None);

    prj.add_source(
        "Lib.sol",
        r#"
pragma solidity >=0.8.0;

library Lib {
    function identity(uint256 value) external pure returns (uint256) {
        return value;
    }
}
"#,
    );
    prj.add_test(
        "New.t.sol",
        &format!(
            r#"
pragma solidity {SOLC_VERSION};

import "src/Lib.sol";

contract NewTest {{
    function testIdentity() public {{
        require(Lib.identity(1) == 1);
    }}
}}
"#
        ),
    );
    prj.add_test(
        "Old.t.sol",
        &format!(
            r#"
pragma solidity {OTHER_SOLC_VERSION};

import "src/Lib.sol";

contract OldTest {{
    function testIdentity() public {{
        require(Lib.identity(1) == 1);
    }}
}}
"#
        ),
    );

    cmd.arg("test").assert_success();

    prj.update_config(|config| config.create2_deployer = Address::ZERO);
    cmd.forge_fuse().arg("test").assert_success();
}

#[forgetest_init]
fn links_library_artifacts_across_compiler_profiles(prj: _, cmd: _) {
    prj.wipe_contracts();
    prj.add_source(
        "Lib.sol",
        r#"
pragma solidity >=0.8.0;

library Lib {
    function identity(uint256 value) external pure returns (uint256) {
        return value;
    }
}
"#,
    );
    prj.add_source(
        "Prod.sol",
        r#"
pragma solidity >=0.8.0;

import "src/Lib.sol";

contract Prod {
    function identity(uint256 value) external view returns (uint256) {
        return Lib.identity(value);
    }
}
"#,
    );
    prj.add_test(
        "Profiles.t.sol",
        r#"
pragma solidity >=0.8.0;

import "src/Lib.sol";
import "src/Prod.sol";

contract ProfilesTest {
    function testProfiles() public {
        require(Lib.identity(1) == 1);
        require(new Prod().identity(2) == 2);
    }
}
"#,
    );
    prj.update_config(|config| {
        config.additional_compiler_profiles = vec![SettingsOverrides {
            name: "prod".to_string(),
            via_ir: Some(true),
            evm_version: None,
            optimizer: Some(true),
            optimizer_runs: Some(1),
            bytecode_hash: None,
        }];
        config.compilation_restrictions = vec![CompilationRestrictions {
            paths: GlobMatcher::from_str("src/Prod.sol").unwrap(),
            version: None,
            compiler: None,
            via_ir: Some(true),
            bytecode_hash: None,
            min_optimizer_runs: None,
            optimizer_runs: Some(1),
            max_optimizer_runs: None,
            min_evm_version: None,
            evm_version: None,
            max_evm_version: None,
        }];
    });

    cmd.arg("test").assert_success();
    assert!(prj.artifacts().join("Lib.sol/Lib.json").exists());
    assert!(prj.artifacts().join("Lib.sol/Lib.prod.json").exists());

    prj.add_source(
        "Prod.sol",
        r#"
pragma solidity >=0.8.0;

import "src/Lib.sol";

contract Prod {
    function identity(uint256 value) external view returns (uint256) {
        return Lib.identity(value + 0);
    }
}
"#,
    );
    cmd.forge_fuse().arg("test").assert_success();

    prj.update_config(|config| config.create2_deployer = Address::ZERO);
    cmd.forge_fuse().arg("test").assert_success();
}

#[cfg(unix)]
#[forgetest_init]
fn links_libraries_through_workspace_symlinks(prj: _, cmd: _) {
    let workspace = prj.root().join("workspace");
    let airdrops = workspace.join("airdrops");
    let libraries = workspace.join("library/src/libraries");
    let package_scope = workspace.join("node_modules/@workspace");
    fs::create_dir_all(airdrops.join("src")).unwrap();
    fs::create_dir_all(airdrops.join("test")).unwrap();
    fs::create_dir_all(&libraries).unwrap();
    fs::create_dir_all(&package_scope).unwrap();
    std::os::unix::fs::symlink("../../library", package_scope.join("library")).unwrap();

    fs::write(
        airdrops.join("foundry.toml"),
        r#"
[profile.default]
allow_paths = ["../"]
src = "src"
test = "test"
out = "out"
remappings = ["@workspace/=../node_modules/@workspace/"]
"#,
    )
    .unwrap();
    fs::write(
        libraries.join("Math.sol"),
        r#"
pragma solidity >=0.8.0;

library Math {
    function increment(uint256 value) external pure returns (uint256) {
        return value + 1;
    }
}
"#,
    )
    .unwrap();
    fs::write(
        libraries.join("Helpers.sol"),
        r#"
pragma solidity >=0.8.0;

import {Math} from "./Math.sol";

library Helpers {
    function addTwo(uint256 value) external pure returns (uint256) {
        return Math.increment(Math.increment(value));
    }
}
"#,
    )
    .unwrap();
    fs::write(
        airdrops.join("src/Consumer.sol"),
        r#"
pragma solidity >=0.8.0;

import {Helpers} from "@workspace/library/src/libraries/Helpers.sol";

contract Consumer {
    function addTwo(uint256 value) external pure returns (uint256) {
        return Helpers.addTwo(value);
    }
}
"#,
    )
    .unwrap();
    fs::write(
        airdrops.join("test/Consumer.t.sol"),
        r#"
pragma solidity >=0.8.0;

import {Consumer} from "../src/Consumer.sol";

contract ConsumerTest {
    function testAddTwo() external {
        Consumer consumer = new Consumer();
        require(consumer.addTwo(1) == 3);
    }
}
"#,
    )
    .unwrap();
    cmd.current_dir(&airdrops).arg("build").assert_success();
    cmd.forge_fuse().current_dir(&airdrops).arg("test").assert_success();
    cmd.forge_fuse()
        .current_dir(&airdrops)
        .args(["test", "--create2-deployer", "0x0000000000000000000000000000000000000000"])
        .assert_success();
    writeln!(
        fs::OpenOptions::new().append(true).open(airdrops.join("foundry.toml")).unwrap(),
        "libraries = [\"../library/src/libraries/Helpers.sol:Helpers:0x1111111111111111111111111111111111111111\"]"
    )
    .unwrap();
    let stdout = cmd
        .forge_fuse()
        .current_dir(&airdrops)
        .args(["test", "-vvvv"])
        .assert_failure()
        .get_output()
        .stdout_lossy();
    assert!(stdout.contains("0x1111111111111111111111111111111111111111"), "{stdout}");
}

#[forgetest_init]
fn create2_factory_is_installed_after_constructor_when_no_libraries(prj: _, cmd: _) {
    prj.wipe_contracts();
    prj.add_test(
        "Factory.t.sol",
        r#"
pragma solidity >=0.8.0;

contract FactoryTest {
    address constant CREATE2_FACTORY = 0x4e59b44847b379578588920cA78FbF26c0B4956C;

    constructor() {
        require(CREATE2_FACTORY.code.length == 0, "factory installed before constructor");
    }

    function testFactoryInstalledAfterConstructor() public view {
        require(CREATE2_FACTORY.code.length > 0, "factory not installed after constructor");
    }
}
"#,
    );

    cmd.arg("test").assert_success();
}

// tests that libraries are handled correctly in multiforking mode
#[forgetest_init]
fn can_use_libs_in_multi_fork(prj: _, cmd: _) {
    prj.add_source(
        "Contract.sol",
        r"
library Library {
    function f(uint256 a, uint256 b) public pure returns (uint256) {
        return a + b;
    }
}

contract Contract {
    uint256 c;

    constructor() {
        c = Library.f(1, 2);
    }
}
   ",
    );

    let endpoint = rpc::next_http_archive_rpc_url();

    prj.add_test(
        "Contract.t.sol",
        &r#"
import "forge-std/Test.sol";
import "src/Contract.sol";

contract ContractTest is Test {
    function setUp() public {
        vm.createSelectFork("<url>");
    }

    function test() public {
        new Contract();
    }
}
   "#
        .replace("<url>", &endpoint),
    );

    cmd.arg("test").assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/Contract.t.sol:ContractTest
[PASS] test() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

static FAILING_TEST: &str = r#"
import "forge-std/Test.sol";

contract FailingTest is Test {
    function testShouldFail() public {
        assertTrue(false);
    }
}
"#;

#[forgetest_init]
fn exit_code_error_on_fail_fast(prj: _, cmd: _) {
    prj.add_source("failing_test", FAILING_TEST);

    cmd.args(["test", "--fail-fast"]);

    cmd.assert_empty_stderr();
}

#[forgetest_init]
fn exit_code_error_on_fail_fast_with_json(prj: _, cmd: _) {
    prj.add_source("failing_test", FAILING_TEST);
    cmd.args(["test", "--fail-fast", "--json"]);

    cmd.assert_empty_stderr();
}

// Verify that --show-progress doesn't stop tests after first failure
#[forgetest_init]
fn show_progress_runs_all_tests(prj: _, cmd: _) {
    prj.add_test(
        "MultiTest.t.sol",
        r#"
import "forge-std/Test.sol";

contract MultiTest is Test {
    function test_1_Fail() public {
        assertTrue(false);
    }

    function test_2_Pass() public {
        assertTrue(true);
    }

    function test_3_Pass() public {
        assertTrue(true);
    }
}
"#,
    );

    // With --show-progress, all 3 tests should run despite first one failing
    let output = cmd.args(["test", "--show-progress", "-j1"]).assert_failure();
    let stdout = String::from_utf8_lossy(&output.get_output().stdout);

    // Verify all 3 tests were executed
    assert!(stdout.contains("test_1_Fail"), "test_1_Fail should run");
    assert!(stdout.contains("test_2_Pass"), "test_2_Pass should run");
    assert!(stdout.contains("test_3_Pass"), "test_3_Pass should run");
    assert!(stdout.contains("2 passed; 1 failed"), "Should show 2 passed and 1 failed");
}

// Verify that --show-progress with --fail-fast DOES stop after first failure
#[forgetest_init]
fn show_progress_with_fail_fast_exits_early(prj: _, cmd: _) {
    prj.add_test(
        "MultiTest.t.sol",
        r#"
import "forge-std/Test.sol";

contract MultiTest is Test {
    function test_1_Fail() public {
        assertTrue(false);
    }

    function test_2_SlowPass() public {
        vm.sleep(60000); // Sleep for 60 seconds to ensure fail-fast stops before this completes
        assertTrue(true);
    }

    function test_3_SlowPass() public {
        vm.sleep(60000); // Sleep for 60 seconds to ensure fail-fast stops before this completes
        assertTrue(true);
    }
}
"#,
    );

    // With both --show-progress and --fail-fast, should stop after first failure
    let output = cmd.args(["test", "--show-progress", "--fail-fast", "-j1"]).assert_failure();
    let stdout = String::from_utf8_lossy(&output.get_output().stdout);

    // Verify first test ran and failed
    assert!(stdout.contains("test_1_Fail"), "test_1_Fail should run");

    // With -j1 (sequential execution) and fail-fast, the slow tests should not run
    // since test_1_Fail will fail first
    let slow_tests_count = (if stdout.contains("test_2_SlowPass") { 1 } else { 0 })
        + (if stdout.contains("test_3_SlowPass") { 1 } else { 0 });

    assert!(
        slow_tests_count < 2,
        "With --fail-fast and sequential execution, not all slow tests should run after first failure"
    );
}

// Regression: a `setUp()` failure in one suite must trip the global fail-fast flag so that
// long-running invariant campaigns in sibling suites (dispatched in parallel via rayon) exit
// at their next run boundary instead of running to their configured timeout.
#[forgetest_init]
fn fail_fast_cancels_invariant_after_setup_failure(prj: _, cmd: _) {
    // Need at least 2 worker threads so the two suites run concurrently.
    if std::thread::available_parallelism().map_or(1, |n| n.get()) < 2 {
        return;
    }

    // Use a very large invariant timeout so the with-fix vs without-fix behavior is
    // dramatically different: with the fix the campaign sees `should_stop()` and exits within
    // one fuzz sequence (~seconds); without the fix it would run for the full timeout. Same
    // canary pattern as `test_fail_fast_config`.
    prj.update_config(|config| {
        config.invariant.timeout = Some(3600);
    });

    prj.add_test(
        "BrokenSetup.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract BrokenSetupTest is Test {
    function setUp() public pure {
        require(false, "setUp failure");
    }

    function test_Noop() public pure {}
}
"#,
    );

    prj.add_test(
        "LongInvariant.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract Target {
    uint256 public x;
    function bump() external { x += 1; }
}

contract LongInvariantTest is Test {
    Target internal target;

    function setUp() public {
        target = new Target();
        targetContract(address(target));
    }

    function invariant_alwaysTrue() public view {
        require(true);
    }
}
"#,
    );

    let started = std::time::Instant::now();
    cmd.args(["test", "--fail-fast", "--mc", "BrokenSetupTest|LongInvariantTest"]).assert_failure();
    let elapsed = started.elapsed();

    // The two suites run in parallel; the broken `setUp()` reverts within milliseconds and must
    // cancel the in-flight invariant campaign almost immediately. The 1h invariant timeout above
    // gives us a huge margin: with the fix elapsed is ~seconds; without it elapsed approaches
    // 1h. 60s is generous slack for CI but still catches the regression unambiguously.
    assert!(
        elapsed < std::time::Duration::from_secs(60),
        "fail-fast did not cancel the in-flight invariant campaign: elapsed {elapsed:?}",
    );
}

// Fuzz, table and invariant campaigns cut short by fail-fast must not be reported as passing,
// while a timed campaign that already finished its planned runs still passes.
#[forgetest]
fn fail_fast_reports_interrupted_campaigns_as_skipped(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.runs = 50;
        config.invariant.runs = 50;
        config.invariant.depth = 1;
        config.invariant.show_metrics = false;
    });

    prj.add_test(
        "Interrupted.t.sol",
        r#"
interface Vm {
    function sleep(uint256 milliseconds) external;
}

contract SlowTarget {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function bump() external {
        vm.sleep(200);
    }
}

contract InterruptedTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    SlowTarget target;
    uint256[] public fixtureX = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];

    function setUp() public {
        target = new SlowTarget();
    }

    function invariant_slow() public view {}

    function invariant_slowToo() public view {}

    function testFuzz_slow(uint256) public {
        vm.sleep(200);
    }

    /// forge-config: default.fuzz.runs = 1
    /// forge-config: default.fuzz.timeout = 3600
    function testFuzz_completes(uint256) public {
        vm.sleep(2000);
    }

    function tableSlow(uint256 x) public {
        vm.sleep(200 + x);
    }

    function test_fails() public {
        vm.sleep(1000);
        revert("boom");
    }
}
"#,
    );

    // One thread per test so all campaigns are in flight when `test_fails` trips fail-fast.
    cmd.args(["test", "--fail-fast", "-j5"]).assert_failure().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 6 tests for test/Interrupted.t.sol:InterruptedTest
[SKIP]
InterruptedTest invariants:
[SKIP: interrupted] invariant_slow
[SKIP: interrupted] invariant_slowToo
 InterruptedTest invariants (runs: [..], calls: [..], reverts: 0)
[SKIP: interrupted] tableSlow(uint256) (runs: [..], [AVG_GAS])
[PASS] testFuzz_completes(uint256) (runs: 1, [AVG_GAS])
[SKIP: interrupted] testFuzz_slow(uint256) (runs: [..], [AVG_GAS])
[FAIL: boom] test_fails() ([GAS])
Suite result: FAILED. 1 passed; 1 failed; 4 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 1 failed, 4 skipped (6 total tests)

Failing tests:
Encountered 1 failing test in test/Interrupted.t.sol:InterruptedTest
[FAIL: boom] test_fails() ([GAS])

Encountered a total of 1 failing tests, 1 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

"#]]);
}

// https://github.com/foundry-rs/foundry/pull/6531
#[forgetest_init]
fn fork_traces(prj: _, cmd: _) {
    let endpoint = rpc::next_http_archive_rpc_url();

    prj.add_test(
        "Contract.t.sol",
        &r#"
import {Test} from "forge-std/Test.sol";

interface IERC20 {
    function name() external view returns (string memory);
}

contract USDTCallingTest is Test {
    function test() public {
        vm.createSelectFork("<url>");
        IERC20(0xdAC17F958D2ee523a2206206994597C13D831ec7).name();
    }
}
   "#
        .replace("<url>", &endpoint),
    );

    cmd.args(["test", "-vvvv"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/Contract.t.sol:USDTCallingTest
[PASS] test() ([GAS])
Traces:
  [..] USDTCallingTest::test()
    ├─ [0] VM::createSelectFork("[..]")
    │   └─ ← [Return] 0
    ├─ [3110] 0xdAC17F958D2ee523a2206206994597C13D831ec7::name() [staticcall]
    │   └─ ← [Return] "Tether USD"
    └─ ← [Stop]

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

// <https://github.com/foundry-rs/foundry/issues/16413>
#[forgetest]
async fn fork_endpoint_without_anvil_node_info(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test().with_chain_id(Some(1u64))).await;
    api.anvil_mine(Some(U256::ONE), None).await.unwrap();
    let endpoint =
        rpc::spawn_rpc_proxy_rejecting_method_after(handle.http_endpoint(), "anvil_nodeInfo", 0)
            .await;

    prj.add_test(
        "NonAnvilFork.t.sol",
        r#"
contract NonAnvilForkTest {
    function testFork() external view {
        require(block.chainid == 1, "wrong chain");
        require(block.number == 1, "wrong block");
    }
}
"#,
    );

    cmd.args(["test", "--fork-url", &endpoint, "--match-test", "testFork"])
        .assert_success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/NonAnvilFork.t.sol:NonAnvilForkTest
[PASS] testFork() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// `vm.transact` executes a Celo CIP-64 transaction as its EIP-1559 body with native fees.
#[forgetest]
async fn fork_transact_celo_cip64(prj: _, cmd: _) {
    let config = NodeConfig::test().with_chain_id(Some(42_220u64));
    let (api, handle) = spawn(config.with_networks(NetworkConfigs::with_celo())).await;
    let sender = handle.dev_wallets().next().unwrap().address();
    let request = serde_json::json!({
        "from": sender,
        "to": "0x0000000000000000000000000000000000001234",
        "value": "0x1",
        "feeCurrency": "0x2222222222222222222222222222222222222222",
    });
    let hash = api.send_transaction(serde_json::from_value(request).unwrap()).await.unwrap();
    let tx = handle.http_provider().get_transaction_by_hash(hash).await.unwrap().unwrap();
    assert_eq!(serde_json::to_value(tx).unwrap()["type"], "0x7b");

    prj.add_test(
        "Cip64Transact.t.sol",
        &r#"
interface Vm {
    function createSelectFork(string calldata url, bytes32 txHash) external returns (uint256);
    function getNonce(address account) external view returns (uint64);
    function transact(bytes32 txHash) external;
}

contract Cip64TransactTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function testTransact() external {
        vm.createSelectFork("<rpc>", <hash>);
        require(address(0x1234).balance == 0, "recipient before");
        vm.transact(<hash>);
        require(address(0x1234).balance == 1, "recipient after");
        require(vm.getNonce(<sender>) == 1, "sender nonce");
    }
}
"#
        .replace("<rpc>", &handle.http_endpoint())
        .replace("<hash>", &hash.to_string())
        .replace("<sender>", &sender.to_checksum(None)),
    );

    cmd.args(["test", "--match-test", "testTransact"]).assert_success().stdout_eq(str![[r#"
...
[PASS] testTransact() ([GAS])
...
"#]]);
}

// A cheatcode fork whose alias auth differs from the `--fork-url` credentials must not reuse the
// endpoint identity discovered for the same URL, since the credentials may reach another backend.
#[forgetest]
async fn fork_alias_auth_rediscovers_same_url_endpoint(prj: _, cmd: _) {
    let (_, anonymous) = spawn(NodeConfig::test().with_chain_id(Some(1u64))).await;
    let anonymous =
        rpc::spawn_rpc_proxy_rejecting_method_after(anonymous.http_endpoint(), "anvil_nodeInfo", 0)
            .await;
    let (_, authenticated) = spawn(NodeConfig::test().with_chain_id(Some(31337u64))).await;
    let authenticated = authenticated.http_endpoint();
    let client = reqwest::Client::new();
    let router = axum::Router::new().route(
        "/",
        axum::routing::post(
            move |headers: axum::http::HeaderMap,
                  axum::Json(request): axum::Json<serde_json::Value>| {
                let target = if headers.contains_key("authorization") {
                    authenticated.clone()
                } else {
                    anonymous.clone()
                };
                let client = client.clone();
                async move {
                    let response = client.post(target).json(&request).send().await.unwrap();
                    axum::Json(response.json::<serde_json::Value>().await.unwrap())
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    std::fs::write(
        prj.config(),
        format!(
            r#"[rpc_endpoints]
authenticated = {{ endpoint = "{endpoint}", auth = "Bearer secret" }}
"#
        ),
    )
    .unwrap();

    prj.add_test(
        "ForkAliasAuth.t.sol",
        r#"
interface Vm {
    function createSelectFork(string calldata urlOrAlias) external returns (uint256 forkId);
}

contract ForkAliasAuthTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function testForkAliasAuth() external {
        require(block.chainid == 1, "wrong base chain");
        vm.createSelectFork("authenticated");
        require(block.chainid == 31337, "wrong alias chain");
    }
}
"#,
    );

    cmd.args(["test", "--fork-url", &endpoint, "--match-test", "testForkAliasAuth"])
        .assert_success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/ForkAliasAuth.t.sol:ForkAliasAuthTest
[PASS] testForkAliasAuth() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// A cheatcode fork takes the `--fork-retries` and `--fork-retry-backoff` of the run, and the
// retry settings of the `rpc_endpoints` entry it names by alias or by the URL `vm.rpcUrl` returns.
// <https://github.com/foundry-rs/foundry/issues/18071>
#[forgetest]
async fn fork_cheatcode_retry_settings(prj: _, cmd: _) {
    let chain_id_requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = chain_id_requests.clone();
    let router =
        axum::Router::new().fallback(move |axum::Json(body): axum::Json<serde_json::Value>| {
            let requests =
                if let serde_json::Value::Array(requests) = body { requests } else { vec![body] };
            let chain_id = requests.iter().filter(|request| request["method"] == "eth_chainId");
            counter.fetch_add(chain_id.count(), std::sync::atomic::Ordering::SeqCst);
            async {
                (
                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                    axum::Json(serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "error": { "code": -32005, "message": "Too Many Requests" },
                    })),
                )
            }
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    std::fs::write(
        prj.config(),
        format!(
            r#"[rpc_endpoints]
stub = {{ endpoint = "{endpoint}/stub", retries = 2, retry_backoff = 1 }}
late = {{ endpoint = "${{FORK_RETRY_SETTINGS_LATE_URL}}", retries = 2, retry_backoff = 1 }}
plain = "{endpoint}/plain"
"#
        ),
    )
    .unwrap();

    prj.add_test(
        "ForkRetries.t.sol",
        &format!(
            r#"
interface Vm {{
    function createSelectFork(string calldata urlOrAlias) external returns (uint256 forkId);
    function rpcUrl(string calldata rpcAlias) external view returns (string memory json);
    function setEnv(string calldata name, string calldata value) external;
}}

Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

contract ByUrl {{
    function testFork() public {{
        vm.createSelectFork(vm.rpcUrl("stub"));
    }}
}}

contract ByLateUrl {{
    function testFork() public {{
        vm.setEnv("FORK_RETRY_SETTINGS_LATE_URL", "{endpoint}/late");
        vm.createSelectFork(vm.rpcUrl("late"));
    }}
}}

contract ByAlias {{
    function testFork() public {{
        vm.createSelectFork("stub");
    }}
}}

contract Plain {{
    function testFork() public {{
        vm.createSelectFork("plain");
    }}
}}
"#
        ),
    );

    // Each attempt sends one `eth_chainId`, so a fork with `n` retries sends `n + 1`.
    let mut attempts = |args: &[&str]| {
        cmd.forge_fuse().args(["test", "--no-storage-caching"]).args(args).assert_failure();
        chain_id_requests.swap(0, std::sync::atomic::Ordering::SeqCst)
    };
    let cli = ["--fork-retries", "4", "--fork-retry-backoff", "1"];
    assert_eq!(attempts(&["--mc", "ByUrl"]), 3);
    assert_eq!(attempts(&[&["--mc", "ByLateUrl"][..], &cli].concat()), 3);
    assert_eq!(attempts(&[&["--mc", "ByAlias"][..], &cli].concat()), 3);
    assert_eq!(attempts(&[&["--mc", "Plain"][..], &cli].concat()), 5);
}

// <https://github.com/foundry-rs/foundry/issues/7574>
#[forgetest]
async fn failed_fork_test_reports_block_number(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test()).await;
    api.anvil_mine(Some(U256::from(7)), None).await.unwrap();
    let endpoint = handle.http_endpoint();

    prj.add_test(
        "ForkBlock.t.sol",
        &format!(
            r#"
interface Vm {{
    function createSelectFork(string calldata url, uint256 blockNumber)
        external
        returns (uint256 forkId);
    function roll(uint256 newHeight) external;
    function rollFork(uint256 blockNumber) external;
    function snapshotState() external returns (uint256 snapshotId);
    function revertToState(uint256 snapshotId) external returns (bool success);
}}

contract ForkBlockTest {{
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function testForkFailure() public {{
        vm.createSelectFork("{endpoint}", 7);
        require(false, "fork failure");
    }}

    function testForkFailureAfterRoll() public {{
        vm.createSelectFork("{endpoint}", 7);
        vm.roll(99);
        require(false, "fork failure after roll");
    }}

    function testForkFailureAfterRevert() public {{
        vm.createSelectFork("{endpoint}", 7);
        uint256 snapshot = vm.snapshotState();
        vm.rollFork(6);
        vm.revertToState(snapshot);
        require(false, "fork failure after revert");
    }}

    function testForkSuccess() public {{
        vm.createSelectFork("{endpoint}", 7);
    }}

    function testLocalFailure() public pure {{
        require(false, "local failure");
    }}

    function testLocalSuccess() public pure {{}}
}}
"#
        ),
    );

    cmd.arg("test").assert_failure().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 6 tests for test/ForkBlock.t.sol:ForkBlockTest
[FAIL: fork failure] testForkFailure() (block: 7) ([GAS])
[FAIL: fork failure after revert] testForkFailureAfterRevert() (block: 7) ([GAS])
[FAIL: fork failure after roll] testForkFailureAfterRoll() (block: 7) ([GAS])
[PASS] testForkSuccess() ([GAS])
[FAIL: local failure] testLocalFailure() ([GAS])
[PASS] testLocalSuccess() ([GAS])
Suite result: FAILED. 2 passed; 4 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 2 tests passed, 4 failed, 0 skipped (6 total tests)

Failing tests:
Encountered 4 failing tests in test/ForkBlock.t.sol:ForkBlockTest
[FAIL: fork failure] testForkFailure() (block: 7) ([GAS])
[FAIL: fork failure after revert] testForkFailureAfterRevert() (block: 7) ([GAS])
[FAIL: fork failure after roll] testForkFailureAfterRoll() (block: 7) ([GAS])
[FAIL: local failure] testLocalFailure() ([GAS])

Encountered a total of 4 failing tests, 2 tests succeeded

Tip: Run `forge test --rerun` to retry only the 4 failed tests
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

"#]]);
}

// Validates BPO1 blob gas price calculation during fork transaction replay.
// Block 24127158 has a blob tx at index 0, target tx at index 1.
// Forking at the target tx replays the blob tx with correct BPO1 blob base fee calculation.
#[forgetest_init]
fn fork_tx_replay_bpo1_blob_base_fee(prj: _, cmd: _) {
    let endpoint = rpc::next_http_archive_rpc_url();

    prj.add_test(
        "BlobFork.t.sol",
        &r#"
import {Test} from "forge-std/Test.sol";

contract BlobForkTest is Test {
    function test_fork_with_blob_replay() public {
        // Fork at tx index 1 in block 24127158, which replays blob tx at index 0
        bytes32 txHash = 0xa0f349b16e0f338ee760a9954ff5dbf2a402cff3320f3fe2c3755aee8babc335;
        vm.createSelectFork("<url>", txHash);
        // If we get here, blob tx replay succeeded
        assertTrue(true);
    }
}
    "#
        .replace("<url>", &endpoint),
    );

    cmd.args(["test", "-vvvv"]).assert_success();
}

// https://github.com/foundry-rs/foundry/issues/10689
#[forgetest_init]
fn flaky_roll_fork_arbitrum_priority_fee_above_max_fee(prj: _, cmd: _) {
    let endpoint = "https://arb-mainnet.g.alchemy.com/public";

    prj.add_test(
        "ArbitrumFork.t.sol",
        &r#"
import {Test} from "forge-std/Test.sol";

contract ArbitrumForkTest is Test {
    function test_rollFork() public {
        uint256 forkId = vm.createFork("<url>");
        bytes32 txHash = 0x2e43e9ececcbb9cd08ce061edc3b4d39ca2b0ba480034e5f4650ba0065bf6b62;
        vm.rollFork(forkId, txHash);
    }
}
    "#
        .replace("<url>", endpoint),
    );

    cmd.arg("test").assert_success();
}

// https://github.com/foundry-rs/foundry/issues/6579
#[forgetest_init]
fn include_custom_types_in_traces(prj: _, cmd: _) {
    prj.add_test(
        "Contract.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

error PoolNotInitialized();
event MyEvent(uint256 a);

contract CustomTypesTest is Test {
    function testErr() public pure {
       revert PoolNotInitialized();
    }
    function testEvent() public {
       emit MyEvent(100);
    }
}
   "#,
    );

    cmd.args(["test", "-vvvvv"]).assert_failure().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 2 tests for test/Contract.t.sol:CustomTypesTest
[FAIL: PoolNotInitialized()] testErr() ([GAS])
Traces:
  [247] CustomTypesTest::testErr()
    └─ ← [Revert] PoolNotInitialized()

Backtrace:
  at CustomTypesTest.testErr (test/Contract.t.sol:[..]:[..])

[PASS] testEvent() ([GAS])
Traces:
  [1524] CustomTypesTest::testEvent()
    ├─ emit MyEvent(a: 100)
    └─ ← [Stop]

Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 1 failed, 0 skipped (2 total tests)

Failing tests:
Encountered 1 failing test in test/Contract.t.sol:CustomTypesTest
[FAIL: PoolNotInitialized()] testErr() ([GAS])

Encountered a total of 1 failing tests, 1 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

"#]]);
}

#[forgetest_init]
fn can_test_transient_storage_with_isolation(prj: _, cmd: _) {
    prj.add_test(
        "Contract.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract TransientTester {
    function locked() public view returns (bool isLocked) {
        assembly {
            isLocked := tload(0)
        }
    }

    modifier lock() {
        require(!locked(), "locked");
        assembly {
            tstore(0, 1)
        }
        _;
    }

    function maybeReentrant(address target, bytes memory data) public lock {
        (bool success, bytes memory ret) = target.call(data);
        if (!success) {
            // forwards revert reason
            assembly {
                let ret_size := mload(ret)
                revert(add(32, ret), ret_size)
            }
        }
    }
}

contract TransientTest is Test {
    function test() public {
        TransientTester t = new TransientTester();
        vm.expectRevert(bytes("locked"));
        t.maybeReentrant(address(t), abi.encodeCall(TransientTester.maybeReentrant, (address(0), new bytes(0))));

        t.maybeReentrant(address(0), new bytes(0));
        assertEq(t.locked(), false);
    }
}
   "#,
    );

    cmd.args(["test", "-vvvv", "--isolate", "--evm-version", "cancun"]).assert_success();
}

// An isolated call restarts the call-depth limit at its nested transaction.
#[forgetest_init]
fn can_test_call_depth_limit_with_isolation(prj: _, cmd: _) {
    prj.add_test(
        "CallDepth.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract Descender {
    function descend(uint256 remaining) external returns (uint256) {
        if (remaining == 0) return 0;
        (bool ok, bytes memory out) = address(this).call(abi.encodeCall(this.descend, (remaining - 1)));
        return ok ? abi.decode(out, (uint256)) + 1 : 0;
    }
}

contract CallDepthTest is Test {
    /// forge-config: default.isolate = true
    function testIsolatedCallDepth() public {
        assertEq(new Descender().descend(1025), 1024);
    }

    /// forge-config: default.isolate = false
    function testCallDepth() public {
        assertEq(new Descender().descend(1025), 1023);
    }
}
   "#,
    );
    // Leave enough gas after the 63/64 rule at every depth.
    prj.update_config(|config| {
        config.gas_limit = (1u64 << 60).into();
        config.block_gas_limit = Some((1u64 << 60).into());
    });

    cmd.args(["test", "--evm-version", "cancun"]).assert_success();
}

#[forgetest_init]
fn eip2935_history_storage_in_prague_tests(prj: _, cmd: _) {
    prj.add_test(
        "EIP2935.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract EIP2935Test is Test {
    address constant HISTORY = 0x0000F90827F1C53a10cb7A02335B175320002935;

    function firstAccessGas(address target) internal view returns (uint256 used, bytes32 codehash) {
        assembly {
            let gasBefore := gas()
            codehash := extcodehash(target)
            used := sub(gasBefore, gas())
        }
    }

    function historyReadGas(uint256 blockNumber) internal view returns (uint256 used) {
        bytes memory data = abi.encodePacked(bytes32(blockNumber));
        bool ok;
        bytes memory ret;
        uint256 gasBefore = gasleft();
        (ok, ret) = HISTORY.staticcall(data);
        used = gasBefore - gasleft();
        assertTrue(ok, "history call failed");
        assertEq(ret.length, 32, "history return length");
    }

    function testHistoryContractDeployed() public {
        assertGt(HISTORY.code.length, 0, "history contract missing");
    }

    function testInitialHistoryWindowSeeded() public {
        bytes32 expected = blockhash(99);

        (bool ok, bytes memory ret) = HISTORY.staticcall(abi.encodePacked(bytes32(uint256(99))));
        assertTrue(ok, "history call failed");
        assertEq(ret.length, 32, "history return length");
        assertEq(bytes32(ret), expected, "initial history hash");
    }

    function testRollStoresParentBlockHash() public {
        vm.roll(1000);
        bytes32 expected = keccak256("parent");
        vm.setBlockhash(1000, expected);

        vm.roll(1001);

        (bool ok, bytes memory ret) = HISTORY.staticcall(abi.encodePacked(bytes32(uint256(1000))));
        assertTrue(ok, "history call failed");
        assertEq(ret.length, 32, "history return length");
        assertEq(bytes32(ret), expected, "stored parent hash");
    }

    function testSetBlockhashPopulatesHistory() public {
        vm.roll(2000);
        bytes32 expected = keccak256("history");
        vm.setBlockhash(1999, expected);

        assertEq(blockhash(1999), expected);

        (bool ok, bytes memory ret) = HISTORY.staticcall(abi.encodePacked(bytes32(uint256(1999))));
        assertTrue(ok, "history call failed");
        assertEq(ret.length, 32, "history return length");
        assertEq(bytes32(ret), expected, "stored history hash");
    }

    function testSetBlockhashUpdatesCachedHistorySlot() public {
        vm.roll(2000);
        bytes32 expected = keccak256("cached history");

        (bool ok, bytes memory ret) = HISTORY.staticcall(abi.encodePacked(bytes32(uint256(1998))));
        assertTrue(ok, "history call failed");
        assertEq(ret.length, 32, "history return length");
        assertNotEq(bytes32(ret), expected, "history precondition");

        vm.setBlockhash(1998, expected);

        (ok, ret) = HISTORY.staticcall(abi.encodePacked(bytes32(uint256(1998))));
        assertTrue(ok, "history call failed");
        assertEq(ret.length, 32, "history return length");
        assertEq(bytes32(ret), expected, "cached history hash");
    }

    function testLargeRollBackfillsHistoryWindow() public {
        vm.roll(1000);
        vm.setBlockhash(1000, keccak256("block 1000"));

        vm.roll(2000);

        (bool ok, bytes memory ret) = HISTORY.staticcall(abi.encodePacked(bytes32(uint256(1000))));
        assertTrue(ok, "history call failed");
        assertEq(ret.length, 32, "history return length");
        assertEq(bytes32(ret), keccak256("block 1000"), "block 1000 hash");
    }

    function testRollDoesNotWarmHistoryAccountOrSlot() public {
        vm.roll(3000);

        (uint256 accountGas, bytes32 codehash) = firstAccessGas(HISTORY);
        assertNotEq(codehash, bytes32(0), "history code hash");
        assertGt(accountGas, 2000, "history account warm after roll");
        uint256 firstRead = historyReadGas(2999);
        assertGt(firstRead, 2000, "history slot warm after roll");
    }

    function testSetBlockhashDoesNotCorruptHistoryRing() public {
        vm.roll(20000);
        bytes32 ancient = keccak256("ancient");
        vm.setBlockhash(0, ancient);

        (bool ok, bytes memory ret) = HISTORY.staticcall(abi.encodePacked(bytes32(uint256(16382))));
        assertTrue(ok, "history call failed");
        assertEq(ret.length, 32, "history return length");
        assertNotEq(bytes32(ret), ancient, "ring collision");
    }

    function testSetBlockhashCurrentBlockDoesNotCorruptOldestSlot() public {
        vm.roll(8192);
        bytes32 oldest = keccak256("oldest");
        bytes32 current = keccak256("current");
        vm.setBlockhash(1, oldest);

        vm.setBlockhash(8192, current);

        (bool ok, bytes memory ret) = HISTORY.staticcall(abi.encodePacked(bytes32(uint256(1))));
        assertTrue(ok, "history call failed");
        assertEq(ret.length, 32, "history return length");
        assertEq(bytes32(ret), oldest, "oldest slot corrupted");
    }

    function testSetBlockhashDoesNotWarmHistoryAccountOrSlot() public {
        vm.roll(4000);
        vm.setBlockhash(3999, keccak256("warmth"));

        (uint256 accountGas, bytes32 codehash) = firstAccessGas(HISTORY);
        assertNotEq(codehash, bytes32(0), "history code hash");
        assertGt(accountGas, 2000, "history account warm after setBlockhash");
        uint256 firstRead = historyReadGas(3999);
        assertGt(firstRead, 2000, "history slot warm after setBlockhash");
    }

    function testRollDoesNotPopulateReplacedHistoryContract() public {
        vm.etch(HISTORY, hex"00");

        uint256 parent = 3000;
        vm.roll(parent + 1);

        assertEq(vm.load(HISTORY, bytes32(parent % 8191)), bytes32(0), "replaced history slot");
    }

    function testRollDoesNotExposeSeededHistorySlotAfterEtch() public {
        vm.etch(HISTORY, hex"00");

        uint256 parent = 8191 * 1000 + 12;
        vm.roll(parent + 1);

        assertEq(vm.load(HISTORY, bytes32(parent % 8191)), bytes32(0), "replaced seeded history slot");
    }

    function testSetBlockhashDoesNotPopulateReplacedHistoryContract() public {
        vm.etch(HISTORY, hex"00");

        uint256 blockNumber = 3999;
        vm.roll(blockNumber + 1);
        vm.setBlockhash(blockNumber, keccak256("replaced"));

        assertEq(blockhash(blockNumber), keccak256("replaced"));
        assertEq(vm.load(HISTORY, bytes32(blockNumber % 8191)), bytes32(0), "replaced history slot");
    }
}
"#,
    );

    cmd.args(["test", "--evm-version", "prague", "--block-number", "100"]).assert_success();
}

// Replacing the history contract clears its ring buffer; reverts must restore that storage.
#[forgetest_init]
fn eip2935_history_storage_etch_rollback(prj: _, cmd: _) {
    prj.add_test(
        "EIP2935EtchRollback.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract EIP2935EtchRollbackTest is Test {
    address constant HISTORY = 0x0000F90827F1C53a10cb7A02335B175320002935;
    // Seeded ring slot that is read before the etch.
    bytes32 constant LOADED = bytes32(uint256(1));
    // Seeded ring slot that is never read before the etch.
    bytes32 constant UNLOADED = bytes32(uint256(50));
    // Ring slot written by the test.
    bytes32 constant WRITTEN = bytes32(uint256(7000));
    // Slot outside the ring buffer.
    bytes32 constant OUTSIDE = bytes32(uint256(9000));

    bytes original;
    bytes32 loadedValue;
    uint64 nonce;

    function setUp() public {
        original = HISTORY.code;
        nonce = vm.getNonce(HISTORY);
        loadedValue = vm.load(HISTORY, LOADED);
        vm.store(HISTORY, WRITTEN, bytes32(uint256(17)));
        vm.store(HISTORY, OUTSIDE, bytes32(uint256(18)));
    }

    function child(bool fail) external {
        vm.etch(HISTORY, hex"00");
        assertEq(vm.load(HISTORY, LOADED), bytes32(0), "loaded slot not cleared");
        assertEq(vm.load(HISTORY, UNLOADED), bytes32(0), "unloaded slot not cleared");
        assertEq(vm.load(HISTORY, WRITTEN), bytes32(0), "written slot not cleared");
        vm.store(HISTORY, WRITTEN, bytes32(uint256(0x22)));
        if (fail) revert("child");
    }

    function parent(bool childFail, bool parentFail) external {
        vm.store(HISTORY, WRITTEN, bytes32(uint256(0x44)));
        if (childFail) {
            try this.child(true) {
                revert("child did not revert");
            } catch Error(string memory reason) {
                assertEq(reason, "child");
            }
        } else {
            this.child(false);
        }
        if (parentFail) revert("parent");
    }

    function assertRestored() internal view {
        assertEq(keccak256(HISTORY.code), keccak256(original), "code not restored");
        assertEq(vm.getNonce(HISTORY), nonce, "nonce changed");
        assertNotEq(loadedValue, bytes32(0), "loaded slot not seeded");
        assertEq(vm.load(HISTORY, LOADED), loadedValue, "loaded slot not restored");
        assertEq(vm.load(HISTORY, UNLOADED), blockhash(50), "unloaded slot not restored");
        assertEq(vm.load(HISTORY, OUTSIDE), bytes32(uint256(18)), "outside slot changed");
    }

    function testChildRevertRestoresHistoryStorage() public {
        this.parent(true, false);
        assertRestored();
        assertEq(vm.load(HISTORY, WRITTEN), bytes32(uint256(0x44)), "parent write lost");
    }

    function testParentRevertRestoresHistoryStorage() public {
        try this.parent(false, true) {
            revert("parent did not revert");
        } catch Error(string memory reason) {
            assertEq(reason, "parent");
        }
        assertRestored();
        assertEq(vm.load(HISTORY, WRITTEN), bytes32(uint256(17)), "written slot not restored");
    }

    function testSuccessfulEtchClearsHistoryStorage() public {
        this.parent(false, false);
        assertEq(HISTORY.code, hex"00", "code not replaced");
        assertEq(vm.load(HISTORY, LOADED), bytes32(0), "loaded slot not cleared");
        assertEq(vm.load(HISTORY, UNLOADED), bytes32(0), "unloaded slot not cleared");
        assertEq(vm.load(HISTORY, WRITTEN), bytes32(uint256(0x22)), "child write lost");
        assertEq(vm.load(HISTORY, OUTSIDE), bytes32(uint256(18)), "outside slot changed");

        // Replacing a replacement keeps its storage.
        vm.etch(HISTORY, hex"01");
        assertEq(vm.load(HISTORY, WRITTEN), bytes32(uint256(0x22)), "replacement storage lost");

        // Reinstalling the history contract and replacing it again clears the ring buffer again.
        vm.etch(HISTORY, original);
        vm.store(HISTORY, LOADED, bytes32(uint256(0x55)));
        vm.etch(HISTORY, hex"00");
        assertEq(vm.load(HISTORY, LOADED), bytes32(0), "ring buffer not cleared again");
        assertEq(vm.load(HISTORY, WRITTEN), bytes32(0), "written slot not cleared again");
    }

    function testStateSnapshotsAroundHistoryEtch() public {
        uint256 beforeEtch = vm.snapshotState();
        vm.etch(HISTORY, hex"00");
        uint256 afterEtch = vm.snapshotState();
        vm.store(HISTORY, WRITTEN, bytes32(uint256(0x22)));

        vm.revertToState(afterEtch);
        assertEq(vm.load(HISTORY, WRITTEN), bytes32(0), "post-etch snapshot not restored");

        vm.revertToState(beforeEtch);
        assertRestored();
        assertEq(vm.load(HISTORY, WRITTEN), bytes32(uint256(17)), "pre-etch snapshot not restored");
    }
}

contract EIP2935EtchInSetUpTest is Test {
    address constant HISTORY = 0x0000F90827F1C53a10cb7A02335B175320002935;

    function setUp() public {
        vm.etch(HISTORY, hex"00");
        vm.store(HISTORY, bytes32(uint256(7000)), bytes32(uint256(0x22)));
    }

    function testHistoryEtchInSetUpPersists() public view {
        assertEq(HISTORY.code, hex"00", "code not replaced");
        assertEq(vm.load(HISTORY, bytes32(uint256(50))), bytes32(0), "seeded slot exposed");
        assertEq(vm.load(HISTORY, bytes32(uint256(7000))), bytes32(uint256(0x22)), "write lost");
    }
}
"#,
    );

    cmd.args(["test", "--evm-version", "prague", "--block-number", "100"]).assert_success();
}

// On a fork the history storage is the chain's real storage, so replacing the contract keeps it.
#[forgetest]
async fn eip2935_history_storage_etch_keeps_fork_storage(prj: _, cmd: _) {
    let (api, handle) =
        spawn(NodeConfig::test().with_hardfork(Some(EthereumHardfork::Prague.into()))).await;
    api.anvil_mine(Some(U256::from(10)), None).await.unwrap();
    let endpoint = handle.http_endpoint();

    prj.add_test(
        "EIP2935EtchForkStorage.t.sol",
        r#"
interface Vm {
    function etch(address target, bytes calldata newRuntimeBytecode) external;
    function load(address target, bytes32 slot) external view returns (bytes32 data);
}

contract EIP2935EtchForkStorageTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    address constant HISTORY = 0x0000F90827F1C53a10cb7A02335B175320002935;
    bytes32 constant SLOT = bytes32(uint256(5));

    function child() external {
        vm.etch(HISTORY, hex"00");
        require(vm.load(HISTORY, SLOT) == blockhash(5), "fork slot cleared");
        revert("child");
    }

    function testForkHistoryEtchKeepsStorage() public {
        require(blockhash(5) != bytes32(0), "block hash unavailable");
        vm.etch(HISTORY, hex"00");
        require(keccak256(HISTORY.code) == keccak256(hex"00"), "code not replaced");
        require(vm.load(HISTORY, SLOT) == blockhash(5), "fork slot cleared");
    }

    function testForkHistoryEtchRevertRestoresCode() public {
        bytes32 codehash = HISTORY.codehash;
        require(blockhash(5) != bytes32(0), "block hash unavailable");
        try this.child() {
            revert("child did not revert");
        } catch Error(string memory reason) {
            require(keccak256(bytes(reason)) == keccak256("child"), reason);
        }
        require(HISTORY.codehash == codehash, "code not restored");
        require(vm.load(HISTORY, SLOT) == blockhash(5), "fork slot changed");
    }
}
"#,
    );

    cmd.args(["test", "--fork-url", &endpoint, "--evm-version", "prague"]).assert_success();
}

#[forgetest_init]
fn eip2935_history_storage_not_deployed_before_prague(prj: _, cmd: _) {
    prj.add_test(
        "EIP2935.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract EIP2935Test is Test {
    address constant HISTORY = 0x0000F90827F1C53a10cb7A02335B175320002935;

    function testHistoryContractNotDeployed() public {
        assertEq(HISTORY.code.length, 0, "history contract deployed before Prague");
    }
}
"#,
    );

    cmd.args(["test", "--evm-version", "cancun"]).assert_success();
}

#[forgetest_init]
fn setup_selfdestruct_deletes_same_tx_created_contracts(prj: _, cmd: _) {
    prj.add_test(
        "SetupSelfdestruct.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract A {
    function codeLength() public view returns (uint256) {
        return address(this).code.length;
    }

    function kill() public {
        selfdestruct(payable(address(0)));
    }
}

contract B {
    uint256 private x;

    constructor(uint256 x_) {
        x = x_;
    }
}

contract Factory {
    function helloA() public returns (address) {
        return address(new A());
    }

    function helloB() public returns (address) {
        return address(new B(1337));
    }

    function kill() public {
        selfdestruct(payable(address(0)));
    }
}

contract SetupSelfdestructTest is Test {
    A private a;
    B private b;
    Factory private factory;

    function setUp() public {
        factory = new Factory{salt: keccak256(abi.encode("evil"))}();
        a = A(factory.helloA());

        (bool success, bytes memory data) = address(a).staticcall(abi.encodeCall(A.codeLength, ()));
        assertTrue(success);
        assertEq(abi.decode(data, (uint256)), address(a).code.length);

        a.kill();
        factory.kill();
    }

    function testMorphingContract() public {
        assertEq(address(a).code.length, 0);
        assertEq(address(factory).code.length, 0);

        factory = new Factory{salt: keccak256(abi.encode("evil"))}();
        b = B(factory.helloB());
        assertEq(address(a), address(b));
    }
}
   "#,
    );

    cmd.args(["test", "--match-path", "test/SetupSelfdestruct.t.sol", "--evm-version", "cancun"])
        .assert_success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/SetupSelfdestruct.t.sol:SetupSelfdestructTest
[PASS] testMorphingContract() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn selfdestruct_keeps_setup_created_contract_in_test_body(prj: _, cmd: _) {
    prj.add_test(
        "SetupThenTestSelfdestruct.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract A {
    function kill() public {
        selfdestruct(payable(address(0)));
    }
}

contract SetupThenTestSelfdestructTest is Test {
    A private a;

    function setUp() public {
        a = new A();
    }

    function testCodePersistsAcrossSetupBoundary() public {
        a.kill();
        assertGt(address(a).code.length, 0);
    }
}
   "#,
    );

    cmd.args([
        "test",
        "--match-path",
        "test/SetupThenTestSelfdestruct.t.sol",
        "--evm-version",
        "cancun",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/SetupThenTestSelfdestruct.t.sol:SetupThenTestSelfdestructTest
[PASS] testCodePersistsAcrossSetupBoundary() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

// `waste()` spends more gas than the forked block's gas limit, so it only succeeds with
// `--disable-block-gas-limit`.
#[forgetest_init]
async fn can_disable_block_gas_limit_on_fork(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test().with_gas_limit(Some(30_000_000))).await;

    prj.add_test(
        "Contract.t.sol",
        &r#"
import {Test} from "forge-std/Test.sol";

contract C is Test {}

contract GasWaster {
    function waste() public {
        for (uint256 i = 0; i < 100; i++) {
            new C();
        }
    }
}

contract GasLimitTest is Test {
    function test() public {
        vm.createSelectFork("<rpc>");

        GasWaster waster = new GasWaster();
        waster.waste();
    }
}
   "#
        .replace("<rpc>", &handle.http_endpoint()),
    );

    cmd.args(["test", "--isolate"]).assert_failure().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/Contract.t.sol:GasLimitTest
[FAIL: EvmError: Revert] test() (block: 0) ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/Contract.t.sol:GasLimitTest
[FAIL: EvmError: Revert] test() (block: 0) ([GAS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

"#]]);

    cmd.forge_fuse()
        .args(["test", "--isolate", "--disable-block-gas-limit"])
        .assert_success()
        .stdout_eq(str![[r#"
No files changed, compilation skipped

Ran 1 test for test/Contract.t.sol:GasLimitTest
[PASS] test() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

#[forgetest]
fn test_match_path(prj: _, cmd: _) {
    prj.add_source(
        "dummy",
        r"
contract Dummy {
    function testDummy() public {}
}
",
    );

    cmd.args(["test", "--match-path", "src/dummy.sol"]);
    cmd.assert_success().stdout_eq(str![[r#"
...
Ran 1 test for src/dummy.sol:Dummy
[PASS] testDummy() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest_init]
fn should_not_shrink_fuzz_failure(prj: _, cmd: _) {
    // deterministic test so we always have 54 runs until test fails with overflow
    prj.update_config(|config| {
        config.fuzz.runs = 256;
        config.fuzz.seed = Some(U256::from(100));
    });

    prj.add_test(
        "CounterFuzz.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract Counter {
    uint256 public number = 0;

    function addOne(uint256 x) external pure returns (uint256) {
        return x + 100_000_000;
    }
}

contract CounterTest is Test {
    Counter public counter;

    function setUp() public {
        counter = new Counter();
    }

    function testAddOne(uint256 x) public view {
        assertEq(counter.addOne(x), x + 100_000_000);
    }
}
     "#,
    );

    // make sure there are only 61 runs (with proptest shrinking same test results in 298 runs)
    cmd.args(["test"]).assert_failure().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/CounterFuzz.t.sol:CounterTest
[FAIL: panic: arithmetic underflow or overflow (0x11); counterexample: calldata=[..] args=[..]] testAddOne(uint256) (runs: [..], [AVG_GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/CounterFuzz.t.sol:CounterTest
[FAIL: panic: arithmetic underflow or overflow (0x11); counterexample: calldata=[..] args=[..]] testAddOne(uint256) (runs: [..], [AVG_GAS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);
}

#[forgetest_init]
fn should_exit_early_on_invariant_failure(prj: _, cmd: _) {
    prj.add_test(
        "CounterInvariant.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract Counter {
    uint256 public number = 0;

    function inc() external {
        number += 1;
    }
}

contract CounterTest is Test {
    Counter public counter;

    function setUp() public {
        counter = new Counter();
    }

    function invariant_early_exit() public view {
        assertTrue(counter.number() == 10, "wrong count");
    }
}
     "#,
    );

    // make sure a pre-run invariant failure exits after the first campaign call and keeps the
    // predicate failure attribution.
    cmd.args(["test"]).assert_failure().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/CounterInvariant.t.sol:CounterTest
[FAIL: wrong count] invariant_early_exit() (runs: 1, calls: 1, reverts: 0)

╭----------+----------+-------+---------+----------╮
| Contract | Selector | Calls | Reverts | Discards |
+==================================================+
| Counter  | inc      | 1     | 0       | 0        |
╰----------+----------+-------+---------+----------╯

Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/CounterInvariant.t.sol:CounterTest
[FAIL: wrong count] invariant_early_exit() (runs: 1, calls: 1, reverts: 0)

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);
}

#[forgetest_init]
fn should_replay_failures_only(prj: _, cmd: _) {
    prj.add_test(
        "ReplayFailures.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ReplayFailuresTest is Test {
    function testA() public pure {
        require(2 > 1);
    }

    function testB() public pure {
        require(1 > 2, "testB failed");
    }

    function testC() public pure {
        require(2 > 1);
    }

    function testD() public pure {
        require(1 > 2, "testD failed");
    }
}
     "#,
    );

    cmd.args(["test"]).assert_failure().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 4 tests for test/ReplayFailures.t.sol:ReplayFailuresTest
[PASS] testA() ([GAS])
[FAIL: testB failed] testB() ([GAS])
[PASS] testC() ([GAS])
[FAIL: testD failed] testD() ([GAS])
Suite result: FAILED. 2 passed; 2 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 2 tests passed, 2 failed, 0 skipped (4 total tests)

Failing tests:
Encountered 2 failing tests in test/ReplayFailures.t.sol:ReplayFailuresTest
[FAIL: testB failed] testB() ([GAS])
[FAIL: testD failed] testD() ([GAS])

Encountered a total of 2 failing tests, 2 tests succeeded

Tip: Run `forge test --rerun` to retry only the 2 failed tests
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

"#]]);

    // Test failure filter should be persisted.
    assert!(prj.root().join("cache/test-failures").exists());

    // Perform only the 2 failing tests from last run.
    cmd.forge_fuse().args(["test", "--rerun"]).assert_failure().stdout_eq(str![[r#"
No files changed, compilation skipped

Ran 2 tests for test/ReplayFailures.t.sol:ReplayFailuresTest
[FAIL: testB failed] testB() ([GAS])
[FAIL: testD failed] testD() ([GAS])
Suite result: FAILED. 0 passed; 2 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 2 failed, 0 skipped (2 total tests)

Failing tests:
Encountered 2 failing tests in test/ReplayFailures.t.sol:ReplayFailuresTest
[FAIL: testB failed] testB() ([GAS])
[FAIL: testD failed] testD() ([GAS])

Encountered a total of 2 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 2 failed tests
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

"#]]);
}

// <https://github.com/foundry-rs/foundry/issues/9285>
#[forgetest_init]
fn should_not_record_setup_failures(prj: _, cmd: _) {
    prj.add_test(
        "ReplayFailures.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract SetupFailureTest is Test {
    function setUp() public {
        require(2 > 1);
    }

    function testA() public pure {
    }
}
     "#,
    );

    cmd.args(["test"]).assert_success();
    // Test failure filter should not be persisted if `setUp` failed.
    assert!(!prj.root().join("cache/test-failures").exists());
}

// https://github.com/foundry-rs/foundry/issues/7530
#[forgetest_init]
fn should_show_precompile_labels(prj: _, cmd: _) {
    prj.add_test(
        "Contract.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract PrecompileLabelsTest is Test {
    function testPrecompileLabels() public {
        vm.deal(address(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D), 1 ether);
        vm.deal(address(0x000000000000000000636F6e736F6c652e6c6f67), 1 ether);
        vm.deal(address(0x4e59b44847b379578588920cA78FbF26c0B4956C), 1 ether);
        vm.deal(address(0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38), 1 ether);
        vm.deal(address(0x7FA9385bE102ac3EAc297483Dd6233D62b3e1496), 1 ether);
        vm.deal(address(1), 1 ether);
        vm.deal(address(2), 1 ether);
        vm.deal(address(3), 1 ether);
        vm.deal(address(4), 1 ether);
        vm.deal(address(5), 1 ether);
        vm.deal(address(6), 1 ether);
        vm.deal(address(7), 1 ether);
        vm.deal(address(8), 1 ether);
        vm.deal(address(9), 1 ether);
        vm.deal(address(10), 1 ether);
    }
}
   "#,
    );

    cmd.args(["test", "-vvvv"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/Contract.t.sol:PrecompileLabelsTest
[PASS] testPrecompileLabels() ([GAS])
Traces:
  [..] PrecompileLabelsTest::testPrecompileLabels()
    ├─ [0] VM::deal(VM: [0x7109709ECfa91a80626fF3989D68f67F5b1DD12D], 1000000000000000000 [1e18])
    │   └─ ← [Return]
    ├─ [0] VM::deal(console: [0x000000000000000000636F6e736F6c652e6c6f67], 1000000000000000000 [1e18])
    │   └─ ← [Return]
    ├─ [0] VM::deal(Create2Deployer: [0x4e59b44847b379578588920cA78FbF26c0B4956C], 1000000000000000000 [1e18])
    │   └─ ← [Return]
    ├─ [0] VM::deal(DefaultSender: [0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38], 1000000000000000000 [1e18])
    │   └─ ← [Return]
    ├─ [0] VM::deal(PrecompileLabelsTest: [0x7FA9385bE102ac3EAc297483Dd6233D62b3e1496], 1000000000000000000 [1e18])
    │   └─ ← [Return]
    ├─ [0] VM::deal(ECRecover: [0x0000000000000000000000000000000000000001], 1000000000000000000 [1e18])
    │   └─ ← [Return]
    ├─ [0] VM::deal(SHA-256: [0x0000000000000000000000000000000000000002], 1000000000000000000 [1e18])
    │   └─ ← [Return]
    ├─ [0] VM::deal(RIPEMD-160: [0x0000000000000000000000000000000000000003], 1000000000000000000 [1e18])
    │   └─ ← [Return]
    ├─ [0] VM::deal(Identity: [0x0000000000000000000000000000000000000004], 1000000000000000000 [1e18])
    │   └─ ← [Return]
    ├─ [0] VM::deal(ModExp: [0x0000000000000000000000000000000000000005], 1000000000000000000 [1e18])
    │   └─ ← [Return]
    ├─ [0] VM::deal(ECAdd: [0x0000000000000000000000000000000000000006], 1000000000000000000 [1e18])
    │   └─ ← [Return]
    ├─ [0] VM::deal(ECMul: [0x0000000000000000000000000000000000000007], 1000000000000000000 [1e18])
    │   └─ ← [Return]
    ├─ [0] VM::deal(ECPairing: [0x0000000000000000000000000000000000000008], 1000000000000000000 [1e18])
    │   └─ ← [Return]
    ├─ [0] VM::deal(Blake2F: [0x0000000000000000000000000000000000000009], 1000000000000000000 [1e18])
    │   └─ ← [Return]
    ├─ [0] VM::deal(PointEvaluation: [0x000000000000000000000000000000000000000A], 1000000000000000000 [1e18])
    │   └─ ← [Return]
    └─ ← [Stop]

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

// tests that `forge test` with config `show_logs: true` for fuzz tests will
// display `console.log` info
#[forgetest_init]
fn should_show_logs_when_fuzz_test(prj: _, cmd: _) {
    // run fuzz test 3 times
    prj.update_config(|config| {
        config.fuzz.runs = 3;
        config.fuzz.show_logs = true;
    });
    let config = cmd.config();
    assert_eq!(config.fuzz.runs, 3);

    prj.add_test(
        "ContractFuzz.t.sol",
        r#"
import {Test, console} from "forge-std/Test.sol";

contract ContractFuzz is Test {
    function testFuzzConsoleLog(uint256 x) public pure {
        console.log("inside fuzz test, x is:", x);
    }
}
    "#,
    );
    cmd.args(["test", "-vv"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/ContractFuzz.t.sol:ContractFuzz
[PASS] testFuzzConsoleLog(uint256) (runs: 3, [AVG_GAS])
Logs:
  inside fuzz test, x is: [..]
  inside fuzz test, x is: [..]
  inside fuzz test, x is: [..]

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

// tests that `forge test` with inline config `show_logs = true` for fuzz tests will
// display `console.log` info
#[forgetest_init]
fn should_show_logs_when_fuzz_test_inline_config(prj: _, cmd: _) {
    // run fuzz test 3 times
    prj.update_config(|config| {
        config.fuzz.runs = 3;
    });
    let config = cmd.config();
    assert_eq!(config.fuzz.runs, 3);

    prj.add_test(
        "ContractFuzz.t.sol",
        r#"
import {Test, console} from "forge-std/Test.sol";

contract ContractFuzz is Test {
    /// forge-config: default.fuzz.show-logs = true
    function testFuzzConsoleLog(uint256 x) public pure {
        console.log("inside fuzz test, x is:", x);
    }
}
    "#,
    );
    cmd.args(["test", "-vv"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/ContractFuzz.t.sol:ContractFuzz
[PASS] testFuzzConsoleLog(uint256) (runs: 3, [AVG_GAS])
Logs:
  inside fuzz test, x is: [..]
  inside fuzz test, x is: [..]
  inside fuzz test, x is: [..]

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

// tests that `forge test` with config `show_logs: false` for fuzz tests will
// still display `console.log` from the last run at verbosity >= 2 (issue #11039)
#[forgetest_init]
fn should_not_show_logs_when_fuzz_test(prj: _, cmd: _) {
    // run fuzz test 3 times
    prj.update_config(|config| {
        config.fuzz.runs = 3;
        config.fuzz.show_logs = false;
    });
    let config = cmd.config();
    assert_eq!(config.fuzz.runs, 3);

    prj.add_test(
        "ContractFuzz.t.sol",
        r#"
        import {Test, console} from "forge-std/Test.sol";
    contract ContractFuzz is Test {

      function testFuzzConsoleLog(uint256 x) public pure {
        console.log("inside fuzz test, x is:", x);
      }
    }
     "#,
    );
    // At verbosity >= 2, logs from the last run should be shown even when show_logs is false
    cmd.args(["test", "-vv"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/ContractFuzz.t.sol:ContractFuzz
[PASS] testFuzzConsoleLog(uint256) (runs: 3, [AVG_GAS])
Logs:
  inside fuzz test, x is: [..]

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

#[forgetest_init]
fn failed_fuzz_test_shows_only_failure_logs(prj: _, cmd: _) {
    let persist_dir = prj.cache().parent().unwrap().join("persist");
    prj.update_config(|config| {
        config.fuzz.runs = 5;
        config.fuzz.show_logs = false;
        config.fuzz.failure_persist_dir = Some(persist_dir);
    });
    prj.add_test(
        "FuzzLogs.t.sol",
        r#"
contract FuzzLogsTest {
    event log_named_uint(string key, uint256 value);

    function testFuzzLogs(uint256 value) public {
        if (value == 154) {
            emit log_named_uint("FAILING CASE", value);
            revert("target value");
        }
        emit log_named_uint("SUCCESSFUL CASE", value);
    }
}
"#,
    );

    cmd.args([
        "test",
        "--match-test",
        "testFuzzLogs",
        "--fuzz-seed",
        "1",
        "--threads",
        "1",
        "-vv",
    ])
    .assert_failure()
    .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/FuzzLogs.t.sol:FuzzLogsTest
[FAIL: target value; counterexample: calldata=[..] args=[154]] testFuzzLogs(uint256) (runs: 2, [AVG_GAS])
Logs:
  FAILING CASE: 154

Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/FuzzLogs.t.sol:FuzzLogsTest
[FAIL: target value; counterexample: calldata=[..] args=[154]] testFuzzLogs(uint256) (runs: 2, [AVG_GAS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);

    prj.update_config(|config| config.fuzz.runs = 128);
    prj.add_test(
        "FuzzLogs.t.sol",
        r#"
interface Vm {
    function sleep(uint256 duration) external;
}

contract FuzzLogsTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    event log_named_uint(string key, uint256 value);

    function testFuzzLogs(uint256 value) public {
        if (value == 154) {
            emit log_named_uint("FAILING CASE", value);
            vm.sleep(100);
            revert("target value");
        }
        emit log_named_uint("SUCCESSFUL CASE", value);
    }
}
"#,
    );

    cmd.forge_fuse()
        .args([
            "test",
            "--match-test",
            "testFuzzLogs",
            "--fuzz-seed",
            "1",
            "--threads",
            "2",
            "-vv",
        ])
        .assert_failure()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/FuzzLogs.t.sol:FuzzLogsTest
[FAIL: target value; counterexample: calldata=[..] args=[154]] testFuzzLogs(uint256) (runs: [..], [AVG_GAS])
Logs:
  FAILING CASE: 154

Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/FuzzLogs.t.sol:FuzzLogsTest
[FAIL: target value; counterexample: calldata=[..] args=[154]] testFuzzLogs(uint256) (runs: [..], [AVG_GAS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

[SEED] (use `--fuzz-seed` to reproduce)

"#]]);
}

// tests that `forge test` with inline config `show_logs = false` for fuzz tests will
// still display `console.log` from the last run at verbosity >= 2 (issue #11039)
#[forgetest_init]
fn should_not_show_logs_when_fuzz_test_inline_config(prj: _, cmd: _) {
    // run fuzz test 3 times
    prj.update_config(|config| {
        config.fuzz.runs = 3;
    });
    let config = cmd.config();
    assert_eq!(config.fuzz.runs, 3);

    prj.add_test(
        "ContractFuzz.t.sol",
        r#"
import {Test, console} from "forge-std/Test.sol";

contract ContractFuzz is Test {
    /// forge-config: default.fuzz.show-logs = false
    function testFuzzConsoleLog(uint256 x) public pure {
        console.log("inside fuzz test, x is:", x);
    }
}
     "#,
    );
    // At verbosity >= 2, logs from the last run should be shown even when show_logs is false
    cmd.args(["test", "-vv"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/ContractFuzz.t.sol:ContractFuzz
[PASS] testFuzzConsoleLog(uint256) (runs: 3, [AVG_GAS])
Logs:
  inside fuzz test, x is: [..]

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

// tests internal functions trace
#[forgetest_init]
fn internal_functions_trace(prj: _, cmd: _) {
    prj.clear();

    prj.add_test(
        "Simple",
        r#"
import {Test, console} from "forge-std/Test.sol";

contract SimpleContract {
    uint256 public num;
    address public addr;

    function _setNum(uint256 _num) internal returns(uint256 prev) {
        prev = num;
        num = _num;
    }

    function _setAddr(address _addr) internal returns(address prev) {
        prev = addr;
        addr = _addr;
    }

    function increment() public {
        _setNum(num + 1);
    }

    function setValues(uint256 _num, address _addr) public {
        _setNum(_num);
        _setAddr(_addr);
    }
}

contract SimpleContractTest is Test {
    function test() public {
        SimpleContract c = new SimpleContract();
        c.increment();
        c.setValues(100, address(0x123));
    }
}
     "#,
    );
    cmd.args(["test", "-vvvv", "--decode-internal"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/Simple.sol:SimpleContractTest
[PASS] test() ([GAS])
Traces:
  [..] SimpleContractTest::test()
    ├─ [231452] → new SimpleContract@0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f
    │   └─ ← [Return] 826 bytes of code
    ├─ [43694] SimpleContract::increment()
    │   ├─ [20147] SimpleContract::_setNum(uint256)(1)
    │   │   └─ ← 0
    │   └─ ← [Stop]
    ├─ [49360] SimpleContract::setValues(100, 0x0000000000000000000000000000000000000123)
    │   ├─ [5047] SimpleContract::_setNum(uint256)(100)
    │   │   └─ ← 1
    │   ├─ [22336] SimpleContract::_setAddr(address)(0x0000000000000000000000000000000000000123)
    │   │   └─ ← 0x0000000000000000000000000000000000000000
    │   └─ ← [Stop]
    └─ ← [Stop]

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

// tests internal functions trace with memory decoding
#[forgetest_init]
fn internal_functions_trace_memory(prj: _, cmd: _) {
    prj.clear();

    prj.add_test(
        "Simple",
        r#"
import {Test, console} from "forge-std/Test.sol";

contract SimpleContract {
    string public str = "initial value";

    function _setStr(string memory _str) internal returns(string memory prev) {
        prev = str;
        str = _str;
    }

    function setStr(string memory _str) public {
        _setStr(_str);
    }
}

contract SimpleContractTest is Test {
    function test() public {
        SimpleContract c = new SimpleContract();
        c.setStr("new value");
    }
}
     "#,
    );
    cmd.args(["test", "-vvvv", "--decode-internal"]).assert_success().stdout_eq(str![[r#"
...
Traces:
  [..] SimpleContractTest::test()
    ├─ [..] → new SimpleContract@0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f
    │   └─ ← [Return] [..] bytes of code
    ├─ [..] SimpleContract::setStr("new value")
    │   ├─ [..] SimpleContract::_setStr(string)("new value")
    │   │   └─ ← "initial value"
    │   └─ ← [Stop]
    └─ ← [Stop]
...
"#]]);
}

// <https://github.com/foundry-rs/foundry/issues/15224>
#[forgetest_init]
fn internal_functions_trace_calldata_bytes(prj: _, cmd: _) {
    prj.clear();

    prj.add_test(
        "DecodeInternalCalldata",
        r#"
contract DecodeInternalCalldataTraceTest {
    function test_decodeInternalCalldataBytes() public {
        DecodeInternalTarget target = new DecodeInternalTarget();

        bytes[] memory wrappedSignatures = new bytes[](1);
        wrappedSignatures[0] = hex"11223344556677889900";

        bytes32 expectedDigest = keccak256("digest that should appear in the internal trace");

        bool ok = target.outer(wrappedSignatures, expectedDigest);
        require(ok, "target returned false");
    }
}

contract DecodeInternalTarget {
    function outer(bytes[] calldata signatures, bytes32 digest) external pure returns (bool) {
        bytes calldata signature = signatures[0];
        return _internalValidate(digest, signature);
    }

    function _internalValidate(bytes32 digest, bytes calldata signature)
        internal
        pure
        returns (bool)
    {
        return digest == keccak256("digest that should appear in the internal trace")
            && signature.length == 10;
    }
}
     "#,
    );

    let stdout = cmd
        .args(["test", "-vvvv", "--decode-internal"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert!(
        stdout.contains(
            "DecodeInternalTarget::_internalValidate(bytes32,bytes)(\
             0x9a707a44f6e6038d2b03f3947e82f6403612c5d5b923868f6a759e9c38e16a28, \
             0x11223344556677889900)"
        ),
        "{stdout}"
    );
}

// tests that `forge test` with a seed produces deterministic random values for uint and addresses.
#[forgetest_init]
fn deterministic_randomness_with_seed(prj: _, cmd: _) {
    prj.add_test(
        "DeterministicRandomnessTest.t.sol",
        r#"
import {Test, console} from "forge-std/Test.sol";

contract DeterministicRandomnessTest is Test {

    function testDeterministicRandomUint() public {
        console.log(vm.randomUint());
        console.log(vm.randomUint());
        console.log(vm.randomUint());
    }

    function testDeterministicRandomUintRange() public {
        uint256 min = 0;
        uint256 max = 1000000000;
        console.log(vm.randomUint(min, max));
        console.log(vm.randomUint(min, max));
        console.log(vm.randomUint(min, max));
    }

    function testDeterministicRandomAddress() public {
        console.log(vm.randomAddress());
        console.log(vm.randomAddress());
        console.log(vm.randomAddress());
    }
}
"#,
    );

    // Extracts the test result section from the DeterministicRandomnessTest contract output.
    fn extract_test_result(out: &str) -> &str {
        let start = out
            .find("for test/DeterministicRandomnessTest.t.sol:DeterministicRandomnessTest")
            .unwrap();
        let end = out.find("Suite result: ok.").unwrap();
        &out[start..end]
    }

    // Run the test twice with the same seed and verify the outputs are the same.
    let seed1 = "0xa1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0c1d2e3f4a5b6c7d8e9f0a1b2";
    let out1 = cmd
        .args(["test", "--fuzz-seed", seed1, "-vv"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let res1 = extract_test_result(&out1);

    let out2 = cmd
        .forge_fuse()
        .args(["test", "--fuzz-seed", seed1, "-vv"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let res2 = extract_test_result(&out2);

    assert_eq!(res1, res2);

    // Run the test with another seed and verify the output differs.
    let seed2 = "0xb1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0c1d2e3f4a5b6c7d8e9f0a1b2";
    let out3 = cmd
        .forge_fuse()
        .args(["test", "--fuzz-seed", seed2, "-vv"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let res3 = extract_test_result(&out3);
    assert_ne!(res3, res1);

    // Run the test without a seed and verify the outputs differs once again.
    cmd.forge_fuse();
    let out4 = cmd.args(["test", "-vv"]).assert_success().get_output().stdout_lossy();
    let res4 = extract_test_result(&out4);
    assert_ne!(res4, res1);
    assert_ne!(res4, res3);
}

// Tests that `pauseGasMetering` used at the end of test does not produce meaningless values.
// https://github.com/foundry-rs/foundry/issues/5491
#[forgetest_init]
fn gas_metering_pause_last_call(prj: _, cmd: _) {
    prj.add_test(
        "ATest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ATest is Test {
    function testWeirdGas1() public {
        vm.pauseGasMetering();
    }

    function testWeirdGas2() public {
        uint256 a = 1;
        uint256 b = a + 1;
        require(b == 2, "b is not 2");
        vm.pauseGasMetering();
    }

    function testNormalGas() public {
        vm.pauseGasMetering();
        vm.resumeGasMetering();
    }

    function testWithAssembly() public {
        vm.pauseGasMetering();
        assembly {
            return(0, 0)
        }
    }
}
   "#,
    );

    cmd.args(["test"]).with_no_redact().assert_success().stdout_eq(str![[r#"
...
[PASS] testNormalGas() (gas: 3148)
[PASS] testWeirdGas1() (gas: 2986)
[PASS] testWeirdGas2() (gas: 3213)
[PASS] testWithAssembly() (gas: 3029)
...
"#]]);
}

// https://github.com/foundry-rs/foundry/issues/5564
#[forgetest_init]
fn gas_metering_expect_revert(prj: _, cmd: _) {
    prj.add_test(
        "ATest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";
contract ATest is Test {
    error MyError();
    function testSelfMeteringRevert() public {
        vm.pauseGasMetering();
        vm.expectRevert(MyError.selector);
        this.selfReverts();
    }
    function selfReverts() external {
        vm.resumeGasMetering();
        revert MyError();
    }
}
   "#,
    );

    cmd.args(["test"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/ATest.t.sol:ATest
[PASS] testSelfMeteringRevert() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

// https://github.com/foundry-rs/foundry/issues/4523
#[forgetest_init]
fn gas_metering_gasleft(prj: _, cmd: _) {
    prj.add_test(
        "ATest.t.sol",
        r#"
import "forge-std/Test.sol";

contract ATest is Test {
    mapping(uint256 => bytes32) map;

    function test_GasMeter() public {
        vm.pauseGasMetering();
        consumeGas();
        vm.resumeGasMetering();

        consumeGas();
    }

    function test_GasLeft() public {
        consumeGas();

        uint256 start = gasleft();
        consumeGas();
        console.log("Gas cost:", start - gasleft());
    }

    function consumeGas() private {
        for (uint256 i = 0; i < 100; i++) {
            map[i] = keccak256(abi.encode(i));
        }
    }
}
   "#,
    );

    // Log and test gas cost should be similar.
    cmd.args(["test", "-vvvv"]).with_no_redact().assert_success().stdout_eq(str![[r#"
...
Logs:
  Gas cost: 50068

Traces:
  [2303684] ATest::test_GasLeft()
    ├─ [0] console::log("Gas cost:", 50068 [5.006e4]) [staticcall]
    │   └─ ← [Stop]
    └─ ← [Stop]

[PASS] test_GasMeter() (gas: 53097)
Traces:
  [53097] ATest::test_GasMeter()
    ├─ [0] VM::pauseGasMetering()
    │   └─ ← [Return]
    ├─ [0] VM::resumeGasMetering()
    │   └─ ← [Return]
    └─ ← [Stop]
...
"#]]);
}

// https://github.com/foundry-rs/foundry/issues/4370
#[forgetest_init]
fn pause_gas_metering_with_delete(prj: _, cmd: _) {
    prj.add_test(
        "ATest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";
contract ATest is Test {
    uint a;
    function test_negativeGas () public {
        vm.pauseGasMetering();
        a = 100;
        vm.resumeGasMetering();
        delete a;
    }
}
   "#,
    );

    cmd.args(["test"]).with_no_redact().assert_success().stdout_eq(str![[r#"
...
[PASS] test_negativeGas() (gas: 96)
...
"#]]);
}

// tests `pauseTracing` and `resumeTracing` functions
#[forgetest_init]
fn pause_tracing(prj: _, cmd: _) {
    prj.insert_ds_test();
    prj.insert_vm();
    prj.clear();

    prj.add_source(
        "Pause.t.sol",
        r#"
import {Vm} from "./Vm.sol";
import {DSTest} from "./test.sol";
contract TraceGenerator is DSTest {
    Vm vm = Vm(HEVM_ADDRESS);
    event DummyEvent(uint256 i);
    function call(uint256 i) public {
        emit DummyEvent(i);
    }
    function generate() public {
        for (uint256 i = 0; i < 10; i++) {
            if (i == 3) {
                vm.pauseTracing();
            }
            this.call(i);
            if (i == 7) {
                vm.resumeTracing();
            }
        }
    }
}
contract PauseTracingTest is DSTest {
    Vm vm = Vm(HEVM_ADDRESS);
    event DummyEvent(uint256 i);
    function setUp() public {
        emit DummyEvent(1);
        vm.pauseTracing();
        emit DummyEvent(2);
    }
    function test() public {
        emit DummyEvent(3);
        TraceGenerator t = new TraceGenerator();
        vm.resumeTracing();
        t.generate();
    }
}
     "#,
    );
    cmd.args(["test", "-vvvvv"]).assert_success().stdout_eq(str![[r#"
...
Traces:
  [7757] PauseTracingTest::setUp()
    ├─ emit DummyEvent(i: 1)
    ├─ [0] VM::pauseTracing() [staticcall]
    │   └─ ← [Return]
    └─ ← [Stop]

  [558957] PauseTracingTest::test()
    ├─ [0] VM::resumeTracing() [staticcall]
    │   └─ ← [Return]
    ├─ [48460] TraceGenerator::generate()
    │   ├─ [1589] TraceGenerator::call(0)
    │   │   ├─ emit DummyEvent(i: 0)
    │   │   └─ ← [Stop]
    │   ├─ [1589] TraceGenerator::call(1)
    │   │   ├─ emit DummyEvent(i: 1)
    │   │   └─ ← [Stop]
    │   ├─ [1589] TraceGenerator::call(2)
    │   │   ├─ emit DummyEvent(i: 2)
    │   │   └─ ← [Stop]
    │   ├─ [0] VM::pauseTracing() [staticcall]
    │   │   └─ ← [Return]
    │   ├─ [0] VM::resumeTracing() [staticcall]
    │   │   └─ ← [Return]
    │   ├─ [1589] TraceGenerator::call(8)
    │   │   ├─ emit DummyEvent(i: 8)
    │   │   └─ ← [Stop]
    │   ├─ [1589] TraceGenerator::call(9)
    │   │   ├─ emit DummyEvent(i: 9)
    │   │   └─ ← [Stop]
    │   └─ ← [Stop]
    └─ ← [Stop]
...
"#]]);
}

#[forgetest_init]
fn gas_metering_reset(prj: _, cmd: _) {
    prj.insert_ds_test();
    prj.insert_vm();
    prj.clear();

    prj.add_source(
        "ATest.t.sol",
        r#"
import {Vm} from "./Vm.sol";
import {DSTest} from "./test.sol";
contract B {
    function a() public returns (uint256) {
        return 100;
    }
}
contract ATest is DSTest {
    Vm vm = Vm(HEVM_ADDRESS);
    B b;
    uint256 a;

    function testResetGas() public {
        vm.resetGasMetering();
    }

    function testResetGas1() public {
        vm.resetGasMetering();
        b = new B();
        vm.resetGasMetering();
    }

    function testResetGas2() public {
        b = new B();
        b = new B();
        vm.resetGasMetering();
    }

    function testResetGas3() public {
        vm.resetGasMetering();
        b = new B();
        b = new B();
    }

    function testResetGas4() public {
        vm.resetGasMetering();
        b = new B();
        vm.resetGasMetering();
        b = new B();
    }

    function testResetGas5() public {
        vm.resetGasMetering();
        b = new B();
        vm.resetGasMetering();
        b = new B();
        vm.resetGasMetering();
    }

    function testResetGas6() public {
        vm.resetGasMetering();
        b = new B();
        b = new B();
        _reset();
        vm.resetGasMetering();
    }

    function testResetGas7() public {
        vm.resetGasMetering();
        b = new B();
        b = new B();
        _reset();
    }

    function testResetGas8() public {
        this.resetExternal();
    }

    function testResetGas9() public {
        this.resetExternal();
        vm.resetGasMetering();
    }

    function testResetNegativeGas() public {
        a = 100;
        vm.resetGasMetering();

        delete a;
    }

    function _reset() internal {
        vm.resetGasMetering();
    }

    function resetExternal() external {
        b = new B();
        b = new B();
        vm.resetGasMetering();
    }

    // https://github.com/foundry-rs/foundry/issues/12474
    function testMemoryOnReset(uint8[1] memory x) public {
        uint8[1] memory z;
        z[0] = x[0];
        assertEq(z[0], x[0]);
        vm.resetGasMetering();
        assertEq(x[0], z[0]);
    }
}
     "#,
    );

    cmd.args(["test"]).with_no_redact().assert_success().stdout_eq(str![[r#"
...
[PASS] testResetGas() (gas: 96)
[PASS] testResetGas1() (gas: 96)
[PASS] testResetGas2() (gas: 96)
[PASS] testResetGas3() (gas: [..])
[PASS] testResetGas4() (gas: [..])
[PASS] testResetGas5() (gas: 96)
[PASS] testResetGas6() (gas: 96)
[PASS] testResetGas7() (gas: 96)
[PASS] testResetGas8() (gas: [..])
[PASS] testResetGas9() (gas: 96)
[PASS] testResetNegativeGas() (gas: 96)
...
"#]]);
}

// https://github.com/foundry-rs/foundry/issues/8705
#[forgetest_init]
fn test_expect_revert_decode(prj: _, cmd: _) {
    prj.add_test(
        "Counter.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";
contract Counter {
    uint256 public number;
    error NumberNotEven(uint256 number);
    error RandomError();
    function setNumber(uint256 newNumber) public {
        if (newNumber % 2 != 0) {
            revert NumberNotEven(newNumber);
        }
        number = newNumber;
    }
    function revertWithData(bytes memory data) public pure {
        assembly ("memory-safe") {
            revert(add(data, 0x20), mload(data))
        }
    }
}
contract CounterTest is Test {
    Counter public counter;
    function setUp() public {
        counter = new Counter();
        counter.setNumber(0);
    }
    function test_decode() public {
        vm.expectRevert(Counter.RandomError.selector);
        counter.setNumber(1);
    }
    function test_decode_with_args() public {
        vm.expectRevert(abi.encodePacked(Counter.NumberNotEven.selector, uint(2)));
        counter.setNumber(1);
    }
    function test_raw_message_matches_error_with_trailing_data() public {
        vm.expectRevert(bytes("reason"));
        counter.revertWithData(
            abi.encodePacked(abi.encodeWithSignature("Error(string)", "reason"), uint256(2))
        );
    }
    function test_rejects_trailing_expected_error_data() public {
        vm.expectRevert(
            abi.encodePacked(abi.encodeWithSignature("Error(string)", "reason"), uint256(2))
        );
        counter.revertWithData(abi.encodeWithSignature("Error(string)", "reason"));
    }
    // https://github.com/foundry-rs/foundry/issues/16424
    function test_rejects_trailing_expected_custom_error_data() public {
        vm.expectRevert(
            abi.encodeWithSelector(Counter.NumberNotEven.selector, uint256(1), uint256(2))
        );
        counter.setNumber(1);
    }
    function test_rejects_bare_string_actual() public {
        vm.expectRevert(abi.encodeWithSignature("Error(string)", "reason"));
        counter.revertWithData(bytes("reason"));
    }
    function test_rejects_padded_custom_error_data() public {
        vm.expectRevert(abi.encodeWithSelector(Counter.NumberNotEven.selector, uint256(1)));
        counter.revertWithData(
            abi.encodePacked(abi.encodeWithSelector(Counter.NumberNotEven.selector, uint256(1)), bytes28(0))
        );
    }
}
   "#,
    );

    cmd.args(["test"]).assert_failure().stdout_eq(str![[r#"
...
[FAIL: Error != expected error: NumberNotEven(1) != RandomError()] test_decode() ([GAS])
[FAIL: Error != expected error: NumberNotEven(1) != NumberNotEven(2)] test_decode_with_args() ([GAS])
[PASS] test_raw_message_matches_error_with_trailing_data() ([GAS])
[FAIL: Error != expected error: reason (raw 0x726561736f6e) != reason (raw 0x08c379a000000000000000000000000000000000000000000000000000000000000000200000000000000000000000000000000000000000000000000000000000000006726561736f6e0000000000000000000000000000000000000000000000000000)] test_rejects_bare_string_actual() ([GAS])
[FAIL: Error != expected error: NumberNotEven(1) (raw 0xeb598fa3000000000000000000000000000000000000000000000000000000000000000100000000000000000000000000000000000000000000000000000000) != NumberNotEven(1) (raw 0xeb598fa30000000000000000000000000000000000000000000000000000000000000001)] test_rejects_padded_custom_error_data() ([GAS])
[FAIL: Error != expected error: NumberNotEven(1) (raw 0xeb598fa30000000000000000000000000000000000000000000000000000000000000001) != NumberNotEven(1) (raw 0xeb598fa300000000000000000000000000000000000000000000000000000000000000010000000000000000000000000000000000000000000000000000000000000002)] test_rejects_trailing_expected_custom_error_data() ([GAS])
[FAIL: Error != expected error: reason (raw 0x08c379a000000000000000000000000000000000000000000000000000000000000000200000000000000000000000000000000000000000000000000000000000000006726561736f6e0000000000000000000000000000000000000000000000000000) != reason (raw 0x08c379a000000000000000000000000000000000000000000000000000000000000000200000000000000000000000000000000000000000000000000000000000000006726561736f6e00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000002)] test_rejects_trailing_expected_error_data() ([GAS])
...
"#]]);
}

// Tests that `expectPartialRevert` cheatcode partially matches revert data.
#[forgetest_init]
fn test_expect_partial_revert(prj: _, cmd: _) {
    prj.insert_ds_test();
    prj.insert_vm();
    prj.clear();

    prj.add_source(
        "Counter.t.sol",
        r#"
import {Vm} from "./Vm.sol";
import {DSTest} from "./test.sol";
contract Counter {
    error WrongNumber(uint256 number);
    function count() public pure {
        revert WrongNumber(0);
    }
}
contract CounterTest is DSTest {
    Vm vm = Vm(HEVM_ADDRESS);
    function testExpectPartialRevertWithSelector() public {
        Counter counter = new Counter();
        vm.expectPartialRevert(Counter.WrongNumber.selector);
        counter.count();
    }
    function testExpectPartialRevertWith4Bytes() public {
        Counter counter = new Counter();
        vm.expectPartialRevert(bytes4(0x238ace70));
        counter.count();
    }
    function testExpectRevert() public {
        Counter counter = new Counter();
        vm.expectRevert(Counter.WrongNumber.selector);
        counter.count();
    }
}
     "#,
    );

    cmd.args(["test"]).assert_failure().stdout_eq(str![[r#"
...
[PASS] testExpectPartialRevertWith4Bytes() ([GAS])
[PASS] testExpectPartialRevertWithSelector() ([GAS])
[FAIL: Error != expected error: WrongNumber(0) != custom error 0x238ace70] testExpectRevert() ([GAS])
...
"#]]);
}

#[forgetest_init]
fn test_assume_no_revert(prj: _, cmd: _) {
    prj.insert_ds_test();
    prj.insert_vm();
    prj.clear();

    prj.update_config(|config| {
        config.fuzz.runs = 100;
        config.fuzz.seed = Some(U256::from(100));
    });

    prj.add_source(
        "Counter.t.sol",
        r#"
import {Vm} from "./Vm.sol";
import {DSTest} from "./test.sol";
contract CounterWithRevert {
    error CountError();
    error CheckError();

    function count(uint256 a) public pure returns (uint256) {
        if (a > 1000 || a < 10) {
            revert CountError();
        }
        return 99999999;
    }
    function check(uint256 a) public pure {
        if (a == 99999999) {
            revert CheckError();
        }
    }
    function dummy() public pure {}
}

contract CounterRevertTest is DSTest {
    Vm vm = Vm(HEVM_ADDRESS);

    function test_assume_no_revert_pass(uint256 a) public {
        CounterWithRevert counter = new CounterWithRevert();
        vm.assumeNoRevert();
        a = counter.count(a);
        assertEq(a, 99999999);
    }
    function test_assume_no_revert_fail_assert(uint256 a) public {
        CounterWithRevert counter = new CounterWithRevert();
        vm.assumeNoRevert();
        a = counter.count(a);
        // Test should fail on next assertion.
        assertEq(a, 1);
    }
    function test_assume_no_revert_fail_in_2nd_call(uint256 a) public {
        CounterWithRevert counter = new CounterWithRevert();
        vm.assumeNoRevert();
        a = counter.count(a);
        // Test should revert here (not in scope of `assumeNoRevert` cheatcode).
        counter.check(a);
        assertEq(a, 99999999);
    }
    function test_assume_no_revert_fail_in_3rd_call(uint256 a) public {
        CounterWithRevert counter = new CounterWithRevert();
        vm.assumeNoRevert();
        a = counter.count(a);
        // Test `assumeNoRevert` applied to non reverting call should not be available for next reverting call.
        vm.assumeNoRevert();
        counter.dummy();
        // Test will revert here (not in scope of `assumeNoRevert` cheatcode).
        counter.check(a);
        assertEq(a, 99999999);
    }
}
     "#,
    );

    cmd.args(["test"]).with_no_redact().assert_failure().stdout_eq(str![[r#"
...
[FAIL; counterexample: [..]] test_assume_no_revert_fail_assert(uint256) [..]
[FAIL: CheckError(); counterexample: [..]] test_assume_no_revert_fail_in_2nd_call(uint256) [..]
[FAIL: CheckError(); counterexample: [..]] test_assume_no_revert_fail_in_3rd_call(uint256) [..]
[PASS] test_assume_no_revert_pass(uint256) [..]
...
"#]]);
}

#[forgetest_init]
fn skip_output(prj: _, cmd: _) {
    prj.insert_ds_test();
    prj.insert_vm();
    prj.clear();

    prj.add_source(
        "Counter.t.sol",
        r#"
        import {Vm} from "./Vm.sol";
        import {DSTest} from "./test.sol";

        contract Skips is DSTest {
            Vm constant vm = Vm(HEVM_ADDRESS);

            function test_skipUnit() public {
                vm.skip(true);
            }
            function test_skipUnitReason() public {
                vm.skip(true, "unit");
            }

            function test_skipFuzz(uint) public {
                vm.skip(true);
            }
            function test_skipFuzzReason(uint) public {
                vm.skip(true, "fuzz");
            }

            function invariant_skipInvariant() public {
                vm.skip(true);
            }
            function invariant_skipInvariantReason() public {
                vm.skip(true, "invariant");
            }
        }
    "#,
    );

    cmd.arg("test").assert_success().stdout_eq(str![[r#"
...
Ran 6 tests for src/Counter.t.sol:Skips
[SKIP]
Skips invariants:
[SKIP] invariant_skipInvariant
[SKIP: invariant] invariant_skipInvariantReason
 Skips invariants (runs: 1, calls: 1, reverts: 1)
[SKIP] test_skipFuzz(uint256) (runs: 0, [AVG_GAS])
[SKIP: fuzz] test_skipFuzzReason(uint256) (runs: 0, [AVG_GAS])
[SKIP] test_skipUnit() ([GAS])
[SKIP: unit] test_skipUnitReason() ([GAS])
Suite result: ok. 0 passed; 0 failed; 6 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 0 failed, 6 skipped (6 total tests)

"#]]);

    // A revert reason that starts with "skipped" is a failure, not a skip.
    prj.add_source(
        "SkippedReason.t.sol",
        r#"
        contract SkippedReasonTest {
            function testFuzz_skippedReason(uint256) public pure {
                revert("skipped: fee was not charged");
            }
        }
    "#,
    );

    cmd.forge_fuse().args(["test", "--mc", "SkippedReasonTest"]).assert_failure().stdout_eq(str![[
        r#"
...
Ran 1 test for src/SkippedReason.t.sol:SkippedReasonTest
[FAIL: skipped: fee was not charged; counterexample: [..]] testFuzz_skippedReason(uint256) (runs: 0, [AVG_GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#
    ]]);
}

#[forgetest_init]
fn skip_setup(prj: _, cmd: _) {
    prj.add_test(
        "Counter.t.sol",
        r#"
import "forge-std/Test.sol";

contract SkipCounterSetup is Test {

    function setUp() public {
        vm.skip(true, "skip counter test");
    }

    function test_require1() public pure {
        require(1 > 2);
    }

    function test_require2() public pure {
        require(1 > 2);
    }

    function test_require3() public pure {
        require(1 > 2);
    }
}
    "#,
    );

    cmd.args(["test", "--mc", "SkipCounterSetup"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/Counter.t.sol:SkipCounterSetup
[SKIP: skipped: skip counter test] setUp() ([GAS])
Suite result: ok. 0 passed; 0 failed; 1 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 0 failed, 1 skipped (1 total tests)

"#]]);

    // A skipped suite is not a failure, so fail-fast still runs the suite after it. With one
    // thread the skipped suite runs first.
    prj.add_test(
        "Failing.t.sol",
        r#"
contract FailingAfterSkipTest {
    function test_fails() public pure {
        revert("real failure");
    }
}
    "#,
    );

    cmd.forge_fuse().args(["test", "--fail-fast", "-j1"]).assert_failure().stdout_eq(str![[r#"
...
Ran 1 test for test/Counter.t.sol:SkipCounterSetup
[SKIP: skipped: skip counter test] setUp() ([GAS])
Suite result: ok. 0 passed; 0 failed; 1 skipped; [ELAPSED]

Ran 1 test for test/Failing.t.sol:FailingAfterSkipTest
[FAIL: real failure] test_fails() ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]
...
"#]]);
}

#[forgetest]
async fn fork_setup_error_containing_skipped_fails(prj: _, cmd: _) {
    let (_, handle) = spawn(NodeConfig::test()).await;
    let upstream = handle.http_endpoint();
    let client = reqwest::Client::new();
    let router = axum::Router::new().route(
        "/",
        axum::routing::post(move |axum::Json(request): axum::Json<serde_json::Value>| {
            let upstream = upstream.clone();
            let client = client.clone();
            async move {
                let answer = async |request: serde_json::Value| {
                    let error = match request["method"].as_str() {
                        // Force the separate account requests even when Anvil supports account
                        // info.
                        Some("eth_getAccountInfo") => Some((-32601, "method not found")),
                        Some("eth_getBalance") => {
                            Some((-32603, "account lookup skipped by provider"))
                        }
                        _ => None,
                    };
                    if let Some((code, message)) = error {
                        return serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": request["id"],
                            "error": { "code": code, "message": message },
                        });
                    }
                    let response = client.post(&upstream).json(&request).send().await.unwrap();
                    response.json::<serde_json::Value>().await.unwrap()
                };
                axum::Json(match request {
                    serde_json::Value::Array(calls) => {
                        let mut responses = Vec::with_capacity(calls.len());
                        for call in calls {
                            responses.push(answer(call).await);
                        }
                        serde_json::Value::Array(responses)
                    }
                    request => answer(request).await,
                })
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    prj.add_test(
        "ForkSetup.t.sol",
        r#"
contract ForkSetup {
    function test_shouldRun() public pure {}
}
"#,
    );

    cmd.env("RUST_LOG", "off");
    cmd.args(["test", "--fork-url", &endpoint, "--no-storage-caching"])
        .assert_failure()
        .stderr_eq(str![""])
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/ForkSetup.t.sol:ForkSetup
[FAIL: failed to get account for 0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38: server returned an error response: error code -32603: account lookup skipped by provider] setUp() ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/ForkSetup.t.sol:ForkSetup
[FAIL: failed to get account for 0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38: server returned an error response: error code -32603: account lookup skipped by provider] setUp() ([GAS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

"#]]);
}

// <https://github.com/foundry-rs/foundry/issues/16197>
#[forgetest_init]
fn skip_setup_after_caught_revert(prj: _, cmd: _) {
    prj.add_test(
        "SkipAfterCaughtRevert.t.sol",
        r#"
import "forge-std/Test.sol";

contract Reverter {
    fallback() external {
        revert("caught");
    }
}

contract SkipAfterCaughtRevert is Test {
    function setUp() public {
        (bool success,) = address(new Reverter()).call("");
        require(!success);
        vm.skip(true, "skip after caught revert");
    }

    function test_neverRuns() public pure {}
}
    "#,
    );

    cmd.args(["test", "--isolate", "--mc", "SkipAfterCaughtRevert"]).assert_success().stdout_eq(
        str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/SkipAfterCaughtRevert.t.sol:SkipAfterCaughtRevert
[SKIP: skipped: skip after caught revert] setUp() ([GAS])
Suite result: ok. 0 passed; 0 failed; 1 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 0 failed, 1 skipped (1 total tests)

"#]],
    );
}

#[forgetest_init]
fn forged_skip_payload_fails_setup(prj: _, cmd: _) {
    prj.add_test(
        "ForgedSkip.t.sol",
        r#"
import "forge-std/Test.sol";

contract ForgedSkip is Test {
    uint256 internal marker;

    function setUp() public {
        marker = 1;
        bytes memory reason = bytes("FOUNDRY::SKIPnot a real skip");
        assembly {
            revert(add(reason, 32), mload(reason))
        }
    }

    function test_neverRuns() public pure {}
}
    "#,
    );

    cmd.args(["test", "--mc", "ForgedSkip"]).assert_failure().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/ForgedSkip.t.sol:ForgedSkip
[FAIL: FOUNDRY::SKIPnot a real skip] setUp() ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/ForgedSkip.t.sol:ForgedSkip
[FAIL: FOUNDRY::SKIPnot a real skip] setUp() ([GAS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

"#]]);
}

#[forgetest_init]
fn forged_skip_after_caught_skip_fails_setup(prj: _, cmd: _) {
    prj.add_test(
        "ForgedSkipAfterCaughtSkip.t.sol",
        r#"
import "forge-std/Test.sol";

contract ForgedSkipAfterCaughtSkip is Test {
    function setUp() public {
        // Catch a genuine skip so a payload is recorded, then revert with different skip bytes.
        (bool success,) = address(vm).call(
            abi.encodeWithSignature("skip(bool,string)", true, "genuine")
        );
        require(!success);

        bytes memory reason = bytes("FOUNDRY::SKIPforged");
        assembly {
            revert(add(reason, 32), mload(reason))
        }
    }

    function test_neverRuns() public pure {}
}
    "#,
    );

    cmd.args(["test", "--mc", "ForgedSkipAfterCaughtSkip"]).assert_failure().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/ForgedSkipAfterCaughtSkip.t.sol:ForgedSkipAfterCaughtSkip
[FAIL: FOUNDRY::SKIPforged] setUp() ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/ForgedSkipAfterCaughtSkip.t.sol:ForgedSkipAfterCaughtSkip
[FAIL: FOUNDRY::SKIPforged] setUp() ([GAS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

"#]]);
}

// A caught genuine skip that is re-raised byte-identically still counts as a skip: the payload
// provenance is byte equality with what the skip cheatcode minted, not the revert call chain.
#[forgetest_init]
fn caught_skip_reraised_identical_is_skipped(prj: _, cmd: _) {
    prj.add_test(
        "ReraisedSkip.t.sol",
        r#"
import "forge-std/Test.sol";

contract ReraisedSkip is Test {
    function setUp() public {
        (bool success, bytes memory data) = address(vm).call(
            abi.encodeWithSignature("skip(bool,string)", true, "reraised")
        );
        require(!success);
        assembly {
            revert(add(data, 32), mload(data))
        }
    }

    function test_neverRuns() public pure {}
}
    "#,
    );

    cmd.args(["test", "--mc", "ReraisedSkip"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/ReraisedSkip.t.sol:ReraisedSkip
[SKIP: skipped: reraised] setUp() ([GAS])
Suite result: ok. 0 passed; 0 failed; 1 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 0 failed, 1 skipped (1 total tests)

"#]]);
}

#[forgetest_init]
fn should_generate_junit_xml_report(prj: _, cmd: _) {
    prj.insert_ds_test();
    prj.insert_vm();
    prj.clear();

    prj.add_source(
        "JunitReportTest.t.sol",
        r#"
        import {Vm} from "./Vm.sol";
        import {DSTest} from "./test.sol";

        contract AJunitReportTest is DSTest {
            function test_junit_assert_fail() public {
                assert(1 > 2);
            }

            function test_junit_revert_fail() public {
                require(1 > 2, "Revert");
            }
        }

        contract BJunitReportTest is DSTest {
            Vm constant vm = Vm(HEVM_ADDRESS);
            function test_junit_pass() public {
                require(1 < 2, "Revert");
            }

            function test_junit_skip() public {
                vm.skip(true);
            }

            function test_junit_skip_with_message() public {
                vm.skip(true, "skipped test");
            }

            function test_junit_pass_fuzz(uint256 a) public {
            }
        }
   "#,
    );

    cmd.args(["test", "--junit"]).assert_failure().stdout_eq(str![[r#"
<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="Test run" tests="6" skipped="2" failures="2" errors="0" timestamp="[..]" time="[..]">
    <testsuite name="src/JunitReportTest.t.sol:AJunitReportTest" tests="2" skipped="0" errors="0" failures="2" time="[..]">
        <testcase name="test_junit_assert_fail()" time="[..]">
            <failure message="panic: assertion failed (0x01)"/>
            <system-out>[FAIL: panic: assertion failed (0x01)] test_junit_assert_fail() ([GAS])</system-out>
        </testcase>
        <testcase name="test_junit_revert_fail()" time="[..]">
            <failure message="Revert"/>
            <system-out>[FAIL: Revert] test_junit_revert_fail() ([GAS])</system-out>
        </testcase>
        <system-out>Suite result: FAILED. 0 passed; 2 failed; 0 skipped; [ELAPSED]</system-out>
    </testsuite>
    <testsuite name="src/JunitReportTest.t.sol:BJunitReportTest" tests="4" skipped="2" errors="0" failures="0" time="[..]">
        <testcase name="test_junit_pass()" time="[..]">
            <system-out>[PASS] test_junit_pass() ([GAS])</system-out>
        </testcase>
        <testcase name="test_junit_pass_fuzz(uint256)" time="[..]">
            <system-out>[PASS] test_junit_pass_fuzz(uint256) (runs: 256, [AVG_GAS])</system-out>
        </testcase>
        <testcase name="test_junit_skip()" time="[..]">
            <skipped/>
            <system-out>[SKIP] test_junit_skip() ([GAS])</system-out>
        </testcase>
        <testcase name="test_junit_skip_with_message()" time="[..]">
            <skipped message="skipped test"/>
            <system-out>[SKIP: skipped test] test_junit_skip_with_message() ([GAS])</system-out>
        </testcase>
        <system-out>Suite result: ok. 2 passed; 0 failed; 2 skipped; [ELAPSED]</system-out>
    </testsuite>
</testsuites>


"#]]);
}

#[forgetest_init]
fn should_generate_junit_xml_report_with_logs(prj: _, cmd: _) {
    prj.add_source(
        "JunitReportTest.t.sol",
        r#"
import "forge-std/Test.sol";
contract JunitReportTest is Test {
    function test_junit_with_logs() public {
        console.log("Step1");
        console.log("Step2");
        console.log("Step3");
        assert(2 > 1);
    }
}
   "#,
    );

    cmd.args(["test", "--junit", "-vvvv"]).assert_success().stdout_eq(str![[r#"
<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="Test run" tests="1" skipped="0" failures="0" errors="0" timestamp="[..]" time="[..]">
    <testsuite name="src/JunitReportTest.t.sol:JunitReportTest" tests="1" skipped="0" errors="0" failures="0" time="[..]">
        <testcase name="test_junit_with_logs()" time="[..]">
            <system-out>[PASS] test_junit_with_logs() ([GAS])/nLogs:/n  Step1/n  Step2/n  Step3/n</system-out>
        </testcase>
        <system-out>Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]</system-out>
    </testsuite>
</testsuites>


"#]]);
}

// Enable this if no cheatcodes are deprecated.
// #[ignore = "no cheatcodes are deprecated"]
#[forgetest_init]
fn test_deprecated_cheatcode_warning(prj: _, cmd: _) {
    prj.add_test(
        "DeprecatedCheatcodeTest.t.sol",
        r#"
        import "forge-std/Test.sol";
        contract DeprecatedCheatcodeTest is Test {
            function test_deprecated_cheatcode() public view {
                vm.keyExists('{"a": 123}', ".a");
                vm.keyExists('{"a": 123}', ".a");
            }
        }

        contract DeprecatedCheatcodeFuzzTest is Test {
            function test_deprecated_cheatcode(uint256 a) public view {
                vm.keyExists('{"a": 123}', ".a");
            }
        }

        contract Counter {
            uint256 a;

            function count() public {
                a++;
            }
        }

        contract DeprecatedCheatcodeInvariantTest is Test {
            function setUp() public {
                Counter counter = new Counter();
            }

            /// forge-config: default.invariant.runs = 1
            function invariant_deprecated_cheatcode() public {
                vm.keyExists('{"a": 123}', ".a");
            }
        }
   "#,
    );

    // Tests deprecated cheatcode warning for unit tests.
    cmd.args(["test", "--mc", "DeprecatedCheatcodeTest"]).assert_success().stderr_eq(str![[r#"
Warning: the following cheatcode(s) are deprecated and will be removed in future versions:
  keyExists(string,string): replaced by `keyExistsJson`

"#]]);

    // Tests deprecated cheatcode warning for fuzz tests.
    cmd.forge_fuse()
        .args(["test", "--mc", "DeprecatedCheatcodeFuzzTest"])
        .assert_success()
        .stderr_eq(str![[r#"
Warning: the following cheatcode(s) are deprecated and will be removed in future versions:
  keyExists(string,string): replaced by `keyExistsJson`

"#]]);

    // Tests deprecated cheatcode warning for invariant tests.
    cmd.forge_fuse()
        .args(["test", "--mc", "DeprecatedCheatcodeInvariantTest"])
        .assert_success()
        .stderr_eq(str![[r#"
Warning: the following cheatcode(s) are deprecated and will be removed in future versions:
  keyExists(string,string): replaced by `keyExistsJson`

"#]]);
}

#[forgetest_init]
fn requires_single_test(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    cmd.args(["test", "--debug"]).assert_failure().stderr_eq(str![[r#"
Error: 2 tests matched your criteria, but exactly 1 test must match in order to run the debugger.

Matching tests:
  test/Counter.t.sol:CounterTest.testFuzz_SetNumber
  test/Counter.t.sol:CounterTest.test_Increment

Use --match-test <TEST_NAME>, --match-contract, and --match-path to further limit the search.

"#]]);
    cmd.forge_fuse().args(["test", "--flamegraph"]).assert_failure().stderr_eq(str![[r#"
Error: 2 tests matched your criteria, but exactly 1 test must match in order to generate a flamegraph.

Use --match-contract and --match-path to further limit the search.

"#]]);
    cmd.forge_fuse().args(["test", "--flamechart"]).assert_failure().stderr_eq(str![[r#"
Error: 2 tests matched your criteria, but exactly 1 test must match in order to generate a flamechart.

Use --match-contract and --match-path to further limit the search.

"#]]);
    cmd.forge_fuse().args(["test", "--evm-profile"]).assert_failure().stderr_eq(str![[r#"
Error: 2 tests matched your criteria, but exactly 1 test must match in order to generate an EVM profile.

Use --match-contract and --match-path to further limit the search.

"#]]);
}

// Test a script that calls vm.rememberKeys
#[forgetest_init]
fn script_testing(prj: _, cmd: _) {
    prj
    .add_source(
        "Foo",
        r#"
import "forge-std/Script.sol";

interface Vm {
function rememberKeys(string calldata mnemonic, string calldata derivationPath, uint32 count) external returns (address[] memory keyAddrs);
}

contract WalletScript is Script {
function run() public {
    string memory mnemonic = "test test test test test test test test test test test junk";
    string memory derivationPath = "m/44'/60'/0'/0/";
    address[] memory wallets = Vm(address(vm)).rememberKeys(mnemonic, derivationPath, 3);
    for (uint256 i = 0; i < wallets.length; i++) {
        console.log(wallets[i]);
    }
}
}

contract FooTest {
    WalletScript public script;


    function setUp() public {
        script = new WalletScript();
    }

    function testWalletScript() public {
        script.run();
    }
}

"#,
    );

    cmd.args(["test", "--mt", "testWalletScript", "-vvv"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for src/Foo.sol:FooTest
[PASS] testWalletScript() ([GAS])
Logs:
  0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266
  0x70997970C51812dc3A010C7d01b50e0d17dc79C8
  0x3C44CdDdB6a900fa2b585dd299e03d12FA4293BC
...
"#]]);
}

// <https://github.com/foundry-rs/foundry/issues/8995>
#[forgetest_init]
fn metadata_bytecode_traces(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    prj.add_source(
        "ParentProxy.sol",
        r#"
import {Counter} from "./Counter.sol";

abstract contract ParentProxy {
    Counter impl;
    bytes data;

    constructor(Counter _implementation, bytes memory _data) {
        impl = _implementation;
        data = _data;
    }
}
   "#,
    );
    prj.add_source(
        "Proxy.sol",
        r#"
import {ParentProxy} from "./ParentProxy.sol";
import {Counter} from "./Counter.sol";

contract Proxy is ParentProxy {
    constructor(Counter _implementation, bytes memory _data)
        ParentProxy(_implementation, _data)
    {}
}
   "#,
    );

    prj.add_test(
        "MetadataTraceTest.t.sol",
        r#"
import {Counter} from "src/Counter.sol";
import {Proxy} from "src/Proxy.sol";

import {Test} from "forge-std/Test.sol";

contract MetadataTraceTest is Test {
    function test_proxy_trace() public {
        Counter counter = new Counter();
        new Proxy(counter, "");
    }
}
   "#,
    );

    cmd.args(["test", "--mt", "test_proxy_trace", "-vvvv", "--no-dynamic-test-linking"])
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/MetadataTraceTest.t.sol:MetadataTraceTest
[PASS] test_proxy_trace() ([GAS])
Traces:
  [..] MetadataTraceTest::test_proxy_trace()
    ├─ [..] → new Counter@0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f
    │   └─ ← [Return] 481 bytes of code
    ├─ [..] → new Proxy@0x2e234DAe75C793f67A35089C9d99245E1C58470b
    │   └─ ← [Return] 62 bytes of code
    └─ ← [Stop]

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);

    // Check consistent traces for running with no metadata.
    cmd.forge_fuse()
        .args([
            "test",
            "--mt",
            "test_proxy_trace",
            "-vvvv",
            "--no-metadata",
            "--no-dynamic-test-linking",
        ])
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/MetadataTraceTest.t.sol:MetadataTraceTest
[PASS] test_proxy_trace() ([GAS])
Traces:
  [..] MetadataTraceTest::test_proxy_trace()
    ├─ [..] → new Counter@0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f
    │   └─ ← [Return] 427 bytes of code
    ├─ [..] → new Proxy@0x2e234DAe75C793f67A35089C9d99245E1C58470b
    │   └─ ← [Return] 8 bytes of code
    └─ ← [Stop]

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

// Tests if dump of execution was created.
#[forgetest]
fn test_debug_with_dump(prj: _, cmd: _) {
    prj.add_source(
        "dummy",
        r"
contract Dummy {
    function testDummy() public {}
}
",
    );

    let dump_path = prj.root().join("dump.json");

    cmd.args(["test", "--mt", "testDummy", "--debug", "--dump", dump_path.to_str().unwrap()]);
    cmd.assert_success();

    assert!(dump_path.exists());

    // A file, such as a dump in the single-file format of 1.8, is rejected before the run.
    let file_path = prj.root().join("old_dump.json");
    std::fs::write(&file_path, "{}").unwrap();
    cmd.forge_fuse()
        .args(["test", "--mt", "testDummy", "--debug", "--dump", file_path.to_str().unwrap()])
        .assert_failure()
        .stdout_eq(str![""])
        .stderr_eq(str![[r#"
Error: --dump now takes a directory, but [..]old_dump.json is not one; remove it or pass a directory path

"#]]);
}

#[forgetest]
fn debug_dump_marks_precompile_call_steps(prj: _, cmd: _) {
    prj.add_test(
        "PrecompileDebug.t.sol",
        r#"
contract PrecompileDebugTest {
    function testSha256PrecompileDebug() public {
        (bool ok, bytes memory output) = address(0x02).staticcall(hex"68656c6c6f");
        require(ok, "sha256 precompile failed");
        require(output.length == 32, "bad sha256 output");
    }
}
"#,
    );

    let dump_path = prj.root().join("precompile_dump.json");

    cmd.args([
        "test",
        "--mt",
        "testSha256PrecompileDebug",
        "--debug",
        "--dump",
        dump_path.to_str().unwrap(),
    ]);
    cmd.assert_success();

    let dump: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dump_path.join("trace.json")).unwrap())
            .unwrap();
    let calls = dump["artifacts"]["calls"].as_array().unwrap();
    let call = calls
        .iter()
        .find(|call| call["to"] == "0x0000000000000000000000000000000000000002")
        .unwrap();
    assert_eq!(call["input"], "0x68656c6c6f");
    assert_eq!(
        call["output"],
        "0x2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
    );
    assert_eq!(call["success"], true);
}

#[forgetest]
fn debug_dump_marks_tempo_precompile_call_steps(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.networks = foundry_evm_networks::NetworkConfigs::with_tempo();
        config.hardfork = Some("tempo:T5".parse::<foundry_config::FoundryHardfork>().unwrap());
    });

    prj.add_test(
        "TempoPrecompileDebug.t.sol",
        r#"
contract TempoPrecompileDebugTest {
    address constant TIP_FEE_MANAGER = 0xfeEC000000000000000000000000000000000000;

    function testTempoFeeManagerPrecompileDebug() public view {
        (bool ok, bytes memory output) = TIP_FEE_MANAGER.staticcall(
            abi.encodeWithSignature("userTokens(address)", address(0))
        );
        require(ok, "FeeManager precompile failed");
        require(output.length == 32, "bad FeeManager output");
    }
}
"#,
    );

    let dump_path = prj.root().join("tempo_precompile_dump.json");

    cmd.args([
        "test",
        "--mt",
        "testTempoFeeManagerPrecompileDebug",
        "--debug",
        "--dump",
        dump_path.to_str().unwrap(),
    ]);
    cmd.assert_success();

    let dump: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dump_path.join("trace.json")).unwrap())
            .unwrap();
    let calls = dump["artifacts"]["calls"].as_array().unwrap();
    let call = calls
        .iter()
        .find(|call| call["to"] == "0xfeec000000000000000000000000000000000000")
        .unwrap();
    assert_eq!(call["call_type"], "STATICCALL");
    assert_eq!(call["success"], true);
    assert_eq!(call["output"].as_str().unwrap().len(), 66);
}

// Progresses <https://github.com/foundry-rs/foundry/issues/927>: debugger storage view.
#[forgetest]
fn debug_dump_includes_storage_changes(prj: _, cmd: _) {
    prj.add_source(
        "DebugStorage",
        r"
contract DebugStorageTest {
    uint256 value;
    uint256 untouched;

    function testStorage() public {
        value = 42;
        uint256 loaded = value;
        uint256 coldLoaded = untouched;
        require(loaded == 42 && coldLoaded == 0);
    }
}
",
    );

    let dump_path = prj.root().join("storage_dump.json");

    cmd.args(["test", "--mt", "testStorage", "--debug", "--dump", dump_path.to_str().unwrap()]);
    cmd.assert_success();

    let dump: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dump_path.join("trace.json")).unwrap())
            .unwrap();
    let steps = dump["steps"].as_array().unwrap();
    for op in ["SSTORE", "SLOAD"] {
        assert!(
            steps
                .iter()
                .any(|step| step["op"] == op && !step["storage"].as_object().unwrap().is_empty()),
            "missing storage snapshot for {op}"
        );
    }
}

// <https://github.com/foundry-rs/foundry/issues/10322>
#[forgetest]
fn test_debug_with_dump_setup_revert(prj: _, cmd: _) {
    prj.add_test(
        "SetupRevertDebug.t.sol",
        r#"
contract SetupRevertDebugTest {
    function setUp() public {
        revert("setUp failed");
    }

    function testDummy() public {}
}
"#,
    );

    let dump_path = prj.root().join("setup_revert_dump.json");

    let out = cmd
        .args(["test", "--mt", "testDummy", "--debug", "--dump", dump_path.to_str().unwrap()])
        .execute();

    assert!(out.status.success(), "debug run with --dump should complete even when setUp reverts");
    assert!(dump_path.exists(), "debugger dump should still be generated");
    assert!(
        !out.stderr_lossy().contains("debug arena is empty"),
        "debugger should not fail with an empty arena on setUp revert"
    );
    assert!(
        out.stdout_lossy().contains("[FAIL: setUp failed] setUp()"),
        "expected setup failure output in forge test report"
    );
}

// <https://github.com/foundry-rs/foundry/issues/10322>
#[forgetest]
fn test_debug_with_dump_setup_revert_invariant(prj: _, cmd: _) {
    prj.add_test(
        "SetupRevertInvariantDebug.t.sol",
        r#"
contract SetupRevertInvariantDebugTest {
    function setUp() public {
        revert("setUp failed");
    }

    function invariant_dummy() public {}
}
"#,
    );

    let dump_path = prj.root().join("setup_revert_invariant_dump.json");

    let out = cmd
        .args(["test", "--mt", "invariant_dummy", "--debug", "--dump", dump_path.to_str().unwrap()])
        .execute();

    assert!(
        out.status.success(),
        "debug run with --dump should complete even when invariant setUp reverts"
    );
    assert!(dump_path.exists(), "debugger dump should still be generated");
    assert!(
        !out.stderr_lossy().contains("debug arena is empty"),
        "debugger should not fail with an empty arena on invariant setUp revert"
    );
    assert!(
        out.stdout_lossy().contains("[FAIL: setUp failed] setUp()"),
        "expected setup failure output in forge test report"
    );
}

#[forgetest]
async fn debug_dump_identifies_contracts_loaded_from_selected_fork(prj: _, cmd: _) {
    prj.add_source(
        "ForkDebugTarget.sol",
        r#"
contract ForkDebugTarget {
    uint256 public value;

    function set(uint256 newValue) public {
        value = newValue;
    }
}
"#,
    );

    let (_api, handle) = spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();
    let pk = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";

    cmd.forge_fuse()
        .args([
            "create",
            "./src/ForkDebugTarget.sol:ForkDebugTarget",
            "--rpc-url",
            rpc.as_str(),
            "--private-key",
            pk,
            "--broadcast",
        ])
        .assert_success();
    let deployed = address!("0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266").create(0);
    let deployed = deployed.to_string();

    prj.add_test(
        "ForkDebug.t.sol",
        &format!(
            r#"
interface Vm {{
    function createSelectFork(string calldata url) external returns (uint256 forkId);
}}

interface IForkDebugTarget {{
    function set(uint256 newValue) external;
    function value() external view returns (uint256);
}}

contract ForkDebugTest {{
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    uint256[] public fixtureNewValue = [7];

    function testDebugForkTarget() public {{
        vm.createSelectFork("{rpc}");
        IForkDebugTarget target = IForkDebugTarget({deployed});
        target.set(7);
        require(target.value() == 7, "value");
    }}

    /// forge-config: default.fuzz.runs = 1
    function testDebugForkTargetFuzz(uint256 newValue) public {{
        vm.createSelectFork("{rpc}");
        IForkDebugTarget target = IForkDebugTarget({deployed});
        target.set(newValue);
        require(target.value() == newValue, "value");
    }}

    function tableDebugForkTarget(uint256 newValue) public {{
        vm.createSelectFork("{rpc}");
        IForkDebugTarget target = IForkDebugTarget({deployed});
        target.set(newValue);
        require(target.value() == newValue, "value");
    }}
}}
"#
        ),
    );

    let dump_path = prj.root().join("dump.json");
    cmd.forge_fuse().args([
        "test",
        "--mt",
        "^testDebugForkTarget\\(\\)$",
        "--debug",
        "--dump",
        dump_path.to_str().unwrap(),
    ]);
    cmd.assert_success();
    assert_debug_dump_identifies_contract(&dump_path, &deployed, "ForkDebugTarget");

    let fuzz_dump_path = prj.root().join("fuzz_dump.json");
    cmd.forge_fuse().args([
        "test",
        "--mt",
        "^testDebugForkTargetFuzz\\(uint256\\)$",
        "--debug",
        "--dump",
        fuzz_dump_path.to_str().unwrap(),
    ]);
    cmd.assert_success();
    assert_debug_dump_identifies_contract(&fuzz_dump_path, &deployed, "ForkDebugTarget");

    let table_dump_path = prj.root().join("table_dump.json");
    cmd.forge_fuse().args([
        "test",
        "--mt",
        "^tableDebugForkTarget\\(uint256\\)$",
        "--debug",
        "--dump",
        table_dump_path.to_str().unwrap(),
    ]);
    cmd.assert_success();
    assert_debug_dump_identifies_contract(&table_dump_path, &deployed, "ForkDebugTarget");
}

#[forgetest_init]
fn test_assume_no_revert_with_data(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.seed = Some(U256::from(111));
        config.fuzz.dictionary.max_fuzz_dictionary_literals = 0;
    });

    prj.add_source(
        "AssumeNoRevertTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

interface Vm {
    struct PotentialRevert {
        address reverter;
        bool partialMatch;
        bytes revertData;
    }
    function expectRevert() external;
    function assumeNoRevert() external pure;
    function assumeNoRevert(PotentialRevert calldata revertData) external pure;
    function assumeNoRevert(PotentialRevert[] calldata revertData) external pure;
    function expectRevert(bytes4 revertData, uint64 count) external;
    function assume(bool condition) external pure;
}

contract ReverterB {
    /// @notice has same error selectors as contract below to test the `reverter` param
    error MyRevert();
    error SpecialRevertWithData(uint256 x);

    function revertIf2(uint256 x) public pure returns (bool) {
        if (x == 2) {
            revert MyRevert();
        }
        return true;
    }

    function revertWithData() public pure returns (bool) {
        revert SpecialRevertWithData(2);
    }
}

contract Reverter {
    error MyRevert();
    error RevertWithData(uint256 x);
    error UnusedError();
    error ExpectedRevertCountZero();

    ReverterB public immutable subReverter;

    constructor() {
        subReverter = new ReverterB();
    }

    function myFunction() public pure returns (bool) {
        revert MyRevert();
    }

    function revertIf2(uint256 value) public pure returns (bool) {
        if (value == 2) {
            revert MyRevert();
        }
        return true;
    }

    function revertWithDataIf2(uint256 value) public pure returns (bool) {
        if (value == 2) {
            revert RevertWithData(2);
        }
        return true;
    }

    function twoPossibleReverts(uint256 x) public pure returns (bool) {
        if (x == 2) {
            revert MyRevert();
        } else if (x == 3) {
            revert RevertWithData(3);
        }
        return true;
    }

    function revertIf2Or3ExpectedRevertZero(uint256 x) public pure returns (bool) {
        if (x == 2) {
            revert ExpectedRevertCountZero();
        } else if (x == 3) {
            revert MyRevert();
        }
        return true;
    }
}

contract ReverterTest is Test {
    Reverter reverter;
    Vm _vm = Vm(VM_ADDRESS);

    function setUp() public {
        reverter = new Reverter();
    }

    /// @dev Test that `assumeNoRevert` does not reject an unanticipated error selector
    function testAssume_wrongSelector_fails(uint256 x) public view {
        _vm.assumeNoRevert(Vm.PotentialRevert({revertData: abi.encodeWithSelector(Reverter.UnusedError.selector), partialMatch: false, reverter: address(0)}));
        reverter.revertIf2(x);
    }

    /// @dev Test that `assumeNoRevert` does not reject an unanticipated error with extra data
    function testAssume_wrongData_fails(uint256 x) public view {
        _vm.assumeNoRevert(Vm.PotentialRevert({revertData: abi.encodeWithSelector(Reverter.RevertWithData.selector, 3), partialMatch: false, reverter: address(0)}));
        reverter.revertWithDataIf2(x);
    }

    /// @dev Test that `assumeNoRevert` correctly rejects an error selector from a different contract
    function testAssumeWithReverter_fails(uint256 x) public view {
        ReverterB subReverter = (reverter.subReverter());
        _vm.assumeNoRevert(Vm.PotentialRevert({revertData: abi.encodeWithSelector(Reverter.MyRevert.selector), partialMatch: false, reverter: address(reverter)}));
        subReverter.revertIf2(x);
    }

    /// @dev Test that `assumeNoRevert` correctly rejects one of two different error selectors when supplying a specific reverter
    function testMultipleAssumes_OneWrong_fails(uint256 x) public view {
        Vm.PotentialRevert[] memory revertData = new Vm.PotentialRevert[](2);
        revertData[0] = Vm.PotentialRevert({revertData: abi.encodeWithSelector(Reverter.MyRevert.selector), partialMatch: false, reverter: address(reverter)});
        revertData[1] = Vm.PotentialRevert({revertData: abi.encodeWithSelector(Reverter.RevertWithData.selector, 4), partialMatch: false, reverter: address(reverter)});
        _vm.assumeNoRevert(revertData);
        reverter.twoPossibleReverts(x);
    }

    /// @dev Test that `assumeNoRevert` assumptions are cleared after the first non-cheatcode external call
    function testMultipleAssumesClearAfterCall_fails(uint256 x) public view {
        _vm.assume(x != 3);
        Vm.PotentialRevert[] memory revertData = new Vm.PotentialRevert[](2);
        revertData[0] = Vm.PotentialRevert({revertData: abi.encodeWithSelector(Reverter.MyRevert.selector), partialMatch: false, reverter: address(0)});
        revertData[1] = Vm.PotentialRevert({revertData: abi.encodeWithSelector(Reverter.RevertWithData.selector, 4), partialMatch: false, reverter: address(reverter)});
        _vm.assumeNoRevert(revertData);
        reverter.twoPossibleReverts(x);

        reverter.twoPossibleReverts(2);
    }

    /// @dev Test that `assumeNoRevert` correctly rejects a generic assumeNoRevert call after any specific reason is provided
    function testMultipleAssumes_ThrowOnGenericNoRevert_AfterSpecific_fails(bytes4 selector) public view {
        _vm.assumeNoRevert(Vm.PotentialRevert({revertData: abi.encode(selector), partialMatch: false, reverter: address(0)}));
        _vm.assumeNoRevert();
        reverter.twoPossibleReverts(2);
    }

    function testAssumeThenExpectCountZeroFails(uint256 x) public {
        _vm.assumeNoRevert(
            Vm.PotentialRevert({
                revertData: abi.encodeWithSelector(Reverter.MyRevert.selector),
                partialMatch: false,
                reverter: address(0)
            })
        );
        _vm.expectRevert(Reverter.ExpectedRevertCountZero.selector, 0);
        reverter.revertIf2Or3ExpectedRevertZero(x);
    }

    function testExpectCountZeroThenAssumeFails(uint256 x) public {
        _vm.expectRevert(Reverter.ExpectedRevertCountZero.selector, 0);
        _vm.assumeNoRevert(
            Vm.PotentialRevert({
                revertData: abi.encodeWithSelector(Reverter.MyRevert.selector),
                partialMatch: false,
                reverter: address(0)
            })
        );
        reverter.revertIf2Or3ExpectedRevertZero(x);
    }

}"#,
    );
    cmd.args(["test", "--mc", "ReverterTest"]).assert_failure().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 8 tests for src/AssumeNoRevertTest.t.sol:ReverterTest
[FAIL: call reverted with 'FOUNDRY::ASSUME' when it was expected not to revert; counterexample: [..] testAssumeThenExpectCountZeroFails(uint256) (runs: [..], [AVG_GAS])
[FAIL: MyRevert(); counterexample: calldata=[..]] testAssumeWithReverter_fails(uint256) (runs: [..], [AVG_GAS])
[FAIL: RevertWithData(2); counterexample: [..]] testAssume_wrongData_fails(uint256) (runs: [..], [AVG_GAS])
[FAIL: MyRevert(); counterexample: [..]] testAssume_wrongSelector_fails(uint256) (runs: [..], [AVG_GAS])
[FAIL: call reverted with 'FOUNDRY::ASSUME' when it was expected not to revert; counterexample: [..]] testExpectCountZeroThenAssumeFails(uint256) (runs: [..], [AVG_GAS])
[FAIL: MyRevert(); counterexample: [..]] testMultipleAssumesClearAfterCall_fails(uint256) (runs: 0, [AVG_GAS])
[FAIL: RevertWithData(3); counterexample: [..]] testMultipleAssumes_OneWrong_fails(uint256) (runs: [..], [AVG_GAS])
[FAIL: vm.assumeNoRevert: you must make another external call prior to calling assumeNoRevert again; counterexample: [..]] testMultipleAssumes_ThrowOnGenericNoRevert_AfterSpecific_fails(bytes4) (runs: [..], [AVG_GAS])
...

"#]]);
}

#[forgetest_init]
async fn flaky_can_get_broadcast_txs(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test().silent()).await;

    prj.insert_vm();
    prj.insert_ds_test();
    prj.insert_console();

    prj.add_source(
        "Counter.sol",
        r#"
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

    prj.add_script(
        "DeployCounter",
        r#"
        import "forge-std/Script.sol";
        import "src/Counter.sol";

        contract DeployCounter is Script {
            function run() public {
                vm.startBroadcast();

                Counter counter = new Counter();

                counter.increment();

                counter.setNumber(10);

                vm.stopBroadcast();
            }
        }
    "#,
    );

    prj.add_script(
        "DeployCounterWithCreate2",
        r#"
        import "forge-std/Script.sol";
        import "src/Counter.sol";

        contract DeployCounterWithCreate2 is Script {
            function run() public {
                vm.startBroadcast();

                bytes32 salt = bytes32(uint256(1337));
                Counter counter = new Counter{salt: salt}();

                counter.increment();

                counter.setNumber(20);

                vm.stopBroadcast();
            }
        }
    "#,
    );

    let test = r#"
        import {Vm} from "../src/Vm.sol";
        import {DSTest} from "../src/test.sol";
        import {console} from "../src/console.sol";

        contract GetBroadcastTest is DSTest {
            Vm constant vm = Vm(HEVM_ADDRESS);

            function test_getLatestBroadcast() external {
                // Gets the latest create
                Vm.BroadcastTxSummary memory broadcast = vm.getBroadcast(
                    "Counter",
                    31337,
                    Vm.BroadcastTxType.Create
                );

                console.log("latest create");
                console.log(broadcast.blockNumber);

                assertEq(broadcast.blockNumber, 1);

                // Gets the latest create2
                Vm.BroadcastTxSummary memory broadcast2 = vm.getBroadcast(
                    "Counter",
                    31337,
                    Vm.BroadcastTxType.Create2
                );

                console.log("latest create2");
                console.log(broadcast2.blockNumber);
                assertEq(broadcast2.blockNumber, 4);

                // Gets the latest call
                Vm.BroadcastTxSummary memory broadcast3 = vm.getBroadcast(
                    "Counter",
                    31337,
                    Vm.BroadcastTxType.Call
                );

                console.log("latest call");
                assertEq(broadcast3.blockNumber, 6);
            }

            function test_getBroadcasts() public {
                // Gets all calls
                Vm.BroadcastTxSummary[] memory broadcasts = vm.getBroadcasts(
                    "Counter",
                    31337,
                    Vm.BroadcastTxType.Call
                );

                assertEq(broadcasts.length, 4);
            }

            function test_getAllBroadcasts() public {
                // Gets all broadcasts
                Vm.BroadcastTxSummary[] memory broadcasts2 = vm.getBroadcasts(
                    "Counter",
                    31337
                );

                assertEq(broadcasts2.length, 6);
            }

            function test_getLatestDeployment() public {
                address deployedAddress = vm.getDeployment(
                    "Counter",
                    31337
                );

                assertGt(uint160(deployedAddress), 0);
            }

            function test_getDeployments() public {
                address[] memory deployments = vm.getDeployments(
                    "Counter",
                    31337
                );

                assertEq(deployments.length, 2);
                // Verify valid addresses returned and they're different (CREATE vs CREATE2)
                assertGt(uint160(deployments[0]), 0);
                assertGt(uint160(deployments[1]), 0);
                assertTrue(deployments[0] != deployments[1]);
            }
}
    "#;

    prj.add_test("GetBroadcast", test);

    let sender = "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266";

    cmd.args([
        "script",
        "DeployCounter",
        "--rpc-url",
        &handle.http_endpoint(),
        "--sender",
        sender,
        "--unlocked",
        "--broadcast",
        "--slow",
    ])
    .assert_success();

    cmd.forge_fuse()
        .args([
            "script",
            "DeployCounterWithCreate2",
            "--rpc-url",
            &handle.http_endpoint(),
            "--sender",
            sender,
            "--unlocked",
            "--broadcast",
            "--slow",
        ])
        .assert_success();

    let broadcast_path = prj.root().join("broadcast");

    // Check if the broadcast folder exists
    assert!(broadcast_path.exists() && broadcast_path.is_dir());

    cmd.forge_fuse().args(["test", "--mc", "GetBroadcastTest", "-vvv"]).assert_success().stdout_eq(
        str![[r#"
...
Ran 5 tests for test/GetBroadcast.sol:GetBroadcastTest
[PASS] test_getAllBroadcasts() ([GAS])
[PASS] test_getBroadcasts() ([GAS])
[PASS] test_getDeployments() ([GAS])
[PASS] test_getLatestBroadcast() ([GAS])
Logs:
  latest create
  1
  latest create2
  4
  latest call

[PASS] test_getLatestDeployment() ([GAS])
Suite result: ok. 5 passed; 0 failed; 0 skipped; [ELAPSED]
...
"#]],
    );
}

// Test that failed fork errors still surface the provider hostname.
#[forgetest_init]
fn test_display_provider_on_error(prj: _, cmd: _) {
    prj.add_test(
        "ForkTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract ForkTest is Test {
    function test_fork_err_message() public {
        vm.createSelectFork("https://eth-mainnet.g.alchemy.com/v2/DUMMY_KEY");
    }
}
   "#,
    );

    cmd.args(["test", "--mt", "test_fork_err_message"]).assert_failure().stdout_eq(str![[r#"
...
Ran 1 test for test/ForkTest.t.sol:ForkTest
[FAIL: vm.createSelectFork: could not instantiate forked environment with provider eth-mainnet.g.alchemy.com; [..]

...

"#]]);
}

// Tests that test traces display state changes when running with verbosity.
#[forgetest_init]
fn should_show_state_changes(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    cmd.args(["test", "--mt", "test_Increment", "-vvvvv", "--no-dynamic-test-linking"])
        .assert_success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/Counter.t.sol:CounterTest
[PASS] test_Increment() ([GAS])
Traces:
  [218902] CounterTest::setUp()
    ├─ [156813] → new Counter@0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f
    │   └─ ← [Return] 481 bytes of code
    ├─ [23784] Counter::setNumber(0)
    │   └─ ← [Stop]
    └─ ← [Stop]

  [51847] CounterTest::test_Increment()
    ├─ [43482] Counter::increment()
    │   ├─  storage changes:
    │   │   @ 0: 0 → 1
    │   └─ ← [Stop]
    ├─ [2424] Counter::number() [staticcall]
    │   └─ ← [Return] 1
    └─ ← [Stop]

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

#[forgetest_init]
fn tracing_verbosity_shows_state_changes_independently(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    prj.update_config(|config| {
        config.verbosity = 0;
        config.tracing.verbosity = 5;
        config.tracing.labels.insert(
            address!("0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f"),
            "ConfiguredCounter".to_string(),
        );
    });

    cmd.args(["test", "--mt", "test_Increment", "--no-dynamic-test-linking"])
        .assert_success()
        .stdout_eq(str![[r#"
...
Ran 1 test for test/Counter.t.sol:CounterTest
[PASS] test_Increment() ([GAS])
Traces:
  [218902] CounterTest::setUp()
    ├─ [156813] → new ConfiguredCounter@0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f
    │   └─ ← [Return] 481 bytes of code
    ├─ [23784] ConfiguredCounter::setNumber(0)
    │   └─ ← [Stop]
    └─ ← [Stop]

  [51847] CounterTest::test_Increment()
    ├─ [43482] ConfiguredCounter::increment()
    │   ├─  storage changes:
    │   │   @ 0: 0 → 1
    │   └─ ← [Stop]
    ├─ [2424] ConfiguredCounter::number() [staticcall]
    │   └─ ← [Return] 1
    └─ ← [Stop]

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

// Tests that test traces display opcodes when verbosity level is 5
#[forgetest_init]
fn should_show_opcodes(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    cmd.args([
        "test",
        "--mt",
        "test_Increment",
        "-vvvvv",
        "--opcodes",
        "SLOAD,MLOAD",
        "--no-dynamic-test-linking",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/Counter.t.sol:CounterTest
[PASS] test_Increment() ([GAS])
Traces:
  [..] CounterTest::setUp()
    ├─ [..] → new Counter@0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f
    │   └─ ← [Return] 481 bytes of code
    ├─ [..] Counter::setNumber(0)
    │   └─ ← [Stop]
    └─ ← [Stop]

  [..] CounterTest::test_Increment()
    ├─ [..] SLOAD 0x1f → (0x5615deb798bb3e4dfa0139dfa1b3d433cc23b72f01)
    ├─ [..] MLOAD
    ├─ [..] MLOAD
    ├─ [..] Counter::increment()
    │   ├─ [..] SLOAD 0x0 → (0x0)
    │   ├─  storage changes:
    │   │   @ 0: 0 → 1
    │   └─ ← [Stop]
    ├─ [..] SLOAD 0x1f → (0x5615deb798bb3e4dfa0139dfa1b3d433cc23b72f01)
    ├─ [..] MLOAD
    ├─ [..] MLOAD
    ├─ [..] Counter::number() [staticcall]
    │   ├─ [..] SLOAD 0x0 → (0x1)
    │   ├─ [..] MLOAD
    │   ├─ [..] MLOAD
    │   └─ ← [Return] 1
    ├─ [..] MLOAD
    ├─ [..] MLOAD
    └─ ← [Stop]

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

// Tests that --opcodes properly errors (fails early) with wrong opcode names
#[forgetest_init]
fn opcodes_invalid_name(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    cmd.args(["test", "--mt", "test_Increment", "-vvvvv", "--opcodes", "BOGUS"])
        .assert_failure()
        .stderr_eq(str![[r#"
...
error: invalid value 'BOGUS' for '--opcodes <OPCODES>': invalid opcode: BOGUS

For more information, try '--help'.

"#]]);
}

// Tests that --opcodes errors when not provided with -vvvvv
#[forgetest_init]
fn opcodes_not_enough_verbosity(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    cmd.args(["test", "--mt", "test_Increment", "-vvv", "--opcodes", "ADD"])
        .assert_failure()
        .stderr_eq(str![[r#"
...
Error: Not enough verbosity. Use -vvvvv to show opcodes.

"#]]);
}

#[forgetest_init]
fn opcodes_conflict_with_non_trace_outputs(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    for flag in ["--json", "--junit", "--list", "--debug"] {
        let output =
            cmd.forge_fuse().args(["test", "-vvvvv", "--opcodes", "SLOAD", flag]).assert_failure();
        let stderr = String::from_utf8_lossy(&output.get_output().stderr);
        assert!(stderr.contains("--opcodes"), "stderr should mention --opcodes: {stderr}");
        assert!(stderr.contains(flag), "stderr should mention {flag}: {stderr}");
        assert!(stderr.contains("cannot be used with"), "stderr should explain conflict: {stderr}");
    }
}

// Tests that the test file path is not swallowed by the --opcodes flag
#[forgetest_init]
fn opcodes_path_after_flag(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    cmd.args([
        "test",
        "--mt",
        "test_Increment",
        "-vvvvv",
        "--opcodes",
        "SSTORE",
        "test/Counter.t.sol",
        "--no-dynamic-test-linking",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
...
Ran 1 test for test/Counter.t.sol:CounterTest
[PASS] test_Increment() ([GAS])
Traces:
  [..] CounterTest::setUp()
    ├─ [..] → new Counter@0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f
    │   └─ ← [Return] 481 bytes of code
    ├─ [..] Counter::setNumber(0)
    │   └─ ← [Stop]
    └─ ← [Stop]

  [..] CounterTest::test_Increment()
    ├─ [..] Counter::increment()
    │   ├─ [..] SSTORE 0x0: 0x0 → 0x1
    │   └─ ← [Stop]
    ├─ [..] Counter::number() [staticcall]
    │   └─ ← [Return] 1
    └─ ← [Stop]

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

// Tests that chained errors are properly displayed.
// <https://github.com/foundry-rs/foundry/issues/9161>
#[forgetest]
fn displays_chained_error(prj: _, cmd: _) {
    prj.add_test(
        "Foo.t.sol",
        r#"
contract ContractTest {
    function test_anything(uint) public {}
}
   "#,
    );

    cmd.arg("test").arg("--gas-limit=100").assert_failure().stdout_eq(str![[r#"
...
Failing tests:
Encountered 1 failing test in test/Foo.t.sol:ContractTest
[FAIL: EVM error; transaction validation error: call [GAS_COST] exceeds the [GAS_LIMIT]] setUp() ([GAS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

"#]]);
}

// Tests that `start/stopAndReturn` debugTraceRecording does not panic when running with
// verbosity > 3. <https://github.com/foundry-rs/foundry/issues/9526>
#[forgetest_init]
fn should_not_panic_on_debug_trace_verbose(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    prj.add_test(
        "DebugTraceRecordingTest.t.sol",
        r#"
import "forge-std/Test.sol";
import {Counter} from "../src/Counter.sol";

contract DebugTraceRecordingTest is Test {
    function test_start_stop_recording() public {
        vm.startDebugTraceRecording();
        Counter counter = new Counter();
        counter.increment();
        vm.stopAndReturnDebugTraceRecording();
    }
}
     "#,
    );

    cmd.args(["test", "--mt", "test_start_stop_recording", "-vvvv"]).assert_success().stdout_eq(
        str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/DebugTraceRecordingTest.t.sol:DebugTraceRecordingTest
[PASS] test_start_stop_recording() ([GAS])
Traces:
  [..] DebugTraceRecordingTest::test_start_stop_recording()
...
    └─ ← [Stop]

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]],
    );
}

#[forgetest_init]
fn colored_traces(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    cmd.args([
        "test",
        "--mt",
        "test_Increment",
        "--color",
        "always",
        "-vvvvv",
        "--no-dynamic-test-linking",
    ])
    .assert_success()
    .stdout_eq(file!["../../fixtures/colored_traces.svg": TermSvg]);
}

// Tests that traces for successful tests can be suppressed by using `-s` flag.
// <https://github.com/foundry-rs/foundry/issues/9864>
#[forgetest_init]
fn should_only_show_failed_tests_trace(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    prj.add_test(
        "SuppressTracesTest.t.sol",
        r#"
import "forge-std/Test.sol";
import {Counter} from "../src/Counter.sol";

contract SuppressTracesTest is Test {
    Counter public counter;

    function setUp() public {
        counter = new Counter();
        counter.setNumber(0);
    }

    function test_increment_success() public {
        console.log("test increment success");
        counter.increment();
        assertEq(counter.number(), 1);
    }

    function test_increment_failure() public {
        console.log("test increment failure");
        counter.increment();
        assertEq(counter.number(), 100);
    }
}
     "#,
    );

    // Show traces and logs for failed test only.
    cmd.args(["test", "--mc", "SuppressTracesTest", "-vvvvv", "-s", "--no-dynamic-test-linking"])
        .assert_failure()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 2 tests for test/SuppressTracesTest.t.sol:SuppressTracesTest
[FAIL: assertion failed: 1 != 100] test_increment_failure() ([GAS])
Logs:
  test increment failure

Traces:
  [218902] SuppressTracesTest::setUp()
    ├─ [156813] → new Counter@0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f
    │   └─ ← [Return] 481 bytes of code
    ├─ [23784] Counter::setNumber(0)
    │   └─ ← [Stop]
    └─ ← [Stop]

  [58264] SuppressTracesTest::test_increment_failure()
    ├─ [0] console::log("test increment failure") [staticcall]
    │   └─ ← [Stop]
    ├─ [43482] Counter::increment()
    │   ├─  storage changes:
    │   │   @ 0: 0 → 1
    │   └─ ← [Stop]
    ├─ [2424] Counter::number() [staticcall]
    │   └─ ← [Return] 1
    ├─ [0] VM::assertEq(1, 100) [staticcall]
    │   └─ ← [Revert] assertion failed: 1 != 100
    └─ ← [Revert] assertion failed: 1 != 100

Backtrace:
  at VM.assertEq
  at SuppressTracesTest.test_increment_failure (lib/forge-std/src/StdAssertions.sol:[..]:[..])

[PASS] test_increment_success() ([GAS])
Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 1 failed, 0 skipped (2 total tests)

Failing tests:
Encountered 1 failing test in test/SuppressTracesTest.t.sol:SuppressTracesTest
[FAIL: assertion failed: 1 != 100] test_increment_failure() ([GAS])

Encountered a total of 1 failing tests, 1 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

"#]]);

    // Show traces and logs for all tests.
    cmd.forge_fuse()
        .args(["test", "--mc", "SuppressTracesTest", "-vvvv", "--no-dynamic-test-linking"])
        .assert_failure()
        .stdout_eq(str![[r#"
No files changed, compilation skipped

Ran 2 tests for test/SuppressTracesTest.t.sol:SuppressTracesTest
[FAIL: assertion failed: 1 != 100] test_increment_failure() ([GAS])
Logs:
  test increment failure

Traces:
  [218902] SuppressTracesTest::setUp()
    ├─ [156813] → new Counter@0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f
    │   └─ ← [Return] 481 bytes of code
    ├─ [23784] Counter::setNumber(0)
    │   └─ ← [Stop]
    └─ ← [Stop]

  [58264] SuppressTracesTest::test_increment_failure()
    ├─ [0] console::log("test increment failure") [staticcall]
    │   └─ ← [Stop]
    ├─ [43482] Counter::increment()
    │   └─ ← [Stop]
    ├─ [2424] Counter::number() [staticcall]
    │   └─ ← [Return] 1
    ├─ [0] VM::assertEq(1, 100) [staticcall]
    │   └─ ← [Revert] assertion failed: 1 != 100
    └─ ← [Revert] assertion failed: 1 != 100

Backtrace:
  at VM.assertEq
  at SuppressTracesTest.test_increment_failure

[PASS] test_increment_success() ([GAS])
Logs:
  test increment success

Traces:
  [55228] SuppressTracesTest::test_increment_success()
    ├─ [0] console::log("test increment success") [staticcall]
    │   └─ ← [Stop]
    ├─ [43482] Counter::increment()
    │   └─ ← [Stop]
    ├─ [2424] Counter::number() [staticcall]
    │   └─ ← [Return] 1
    └─ ← [Stop]

Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 1 failed, 0 skipped (2 total tests)

Failing tests:
Encountered 1 failing test in test/SuppressTracesTest.t.sol:SuppressTracesTest
[FAIL: assertion failed: 1 != 100] test_increment_failure() ([GAS])

Encountered a total of 1 failing tests, 1 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

"#]]);
}

#[forgetest_init]
fn catch_test_deployment_failure(prj: _, cmd: _) {
    prj.add_test(
        "TestDeploymentFailure.t.sol",
        r#"
import "forge-std/Test.sol";
contract TestDeploymentFailure is Test {

    constructor() {
        require(false);
    }

    function setUp() public {
        require(true);
    }

    function test_something() public {
        require(1 == 1);
    }
}
    "#,
    );

    cmd.args(["t", "--mt", "test_something"]).assert_failure().stdout_eq(str![[r#"
...
Failing tests:
Encountered 1 failing test in test/TestDeploymentFailure.t.sol:TestDeploymentFailure
[FAIL: EvmError: Revert] constructor() ([GAS])
..."#]]);
}

// <https://github.com/foundry-rs/foundry/issues/10012>
#[forgetest_init]
fn state_diff_recording_with_revert(prj: _, cmd: _) {
    prj.add_test(
        "TestStateDiffRevertFailure.t.sol",
        r#"
import "forge-std/Test.sol";
contract StateDiffRevertAtSameDepthTest is Test {
    function test_something() public {
        CounterTestA counter = new CounterTestA();
        counter.doSomething();
    }
}

contract CounterTestA is Test {
    function doSomething() public {
        vm.startStateDiffRecording();
        require(1 > 2);
    }
}
    "#,
    );

    cmd.args(["t", "--mt", "test_something"]).assert_failure();
}

// <https://github.com/foundry-rs/foundry/issues/5521>
#[forgetest_init]
fn should_apply_pranks_per_recorded_depth(prj: _, cmd: _) {
    prj.add_test(
        "Counter.t.sol",
        r#"
import "forge-std/Test.sol";
contract CounterTest is Test {
    function test_stackPrank() public {
        address player = makeAddr("player");
        SenderLogger senderLogger = new SenderLogger();
        Contract c = new Contract();

        senderLogger.log(); // Log(ContractTest, DefaultSender)
        vm.startPrank(player, player);
        senderLogger.log(); // Log(player, player)
        c.f(); // vm.startPrank(player)
        senderLogger.log(); // Log(ContractTest, player) <- ContractTest should be player
        vm.stopPrank();
    }
}

contract Contract {
    Vm public constant vm = Vm(address(bytes20(uint160(uint256(keccak256("hevm cheat code"))))));

    function f() public {
        vm.startPrank(msg.sender);
    }
}

contract SenderLogger {
    event Log(address, address);

    function log() public {
        emit Log(msg.sender, tx.origin);
    }
}
    "#,
    );
    // Emits
    // Log(: player: [], : player: []) instead
    // Log(: ContractTest: [], : player: [])
    cmd.args(["test", "--mt", "test_stackPrank", "-vvvv"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/Counter.t.sol:CounterTest
[PASS] test_stackPrank() ([GAS])
Traces:
  [..] CounterTest::test_stackPrank()
    ├─ [..] VM::addr(<pk>) [staticcall]
    │   └─ ← [Return] player: [0x44E97aF4418b7a17AABD8090bEA0A471a366305C]
    ├─ [..] VM::label(player: [0x44E97aF4418b7a17AABD8090bEA0A471a366305C], "player")
    │   └─ ← [Return]
    ├─ [..] → new SenderLogger@0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f
    │   └─ ← [Return] 255 bytes of code
    ├─ [..] → new Contract@0x2e234DAe75C793f67A35089C9d99245E1C58470b
    │   └─ ← [Return] 542 bytes of code
    ├─ [..] SenderLogger::log()
    │   ├─ emit Log(: CounterTest: [0x7FA9385bE102ac3EAc297483Dd6233D62b3e1496], : DefaultSender: [0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38])
    │   └─ ← [Stop]
    ├─ [..] VM::startPrank(player: [0x44E97aF4418b7a17AABD8090bEA0A471a366305C], player: [0x44E97aF4418b7a17AABD8090bEA0A471a366305C])
    │   └─ ← [Return]
    ├─ [..] SenderLogger::log()
    │   ├─ emit Log(: player: [0x44E97aF4418b7a17AABD8090bEA0A471a366305C], : player: [0x44E97aF4418b7a17AABD8090bEA0A471a366305C])
    │   └─ ← [Stop]
    ├─ [..] Contract::f()
    │   ├─ [..] VM::startPrank(player: [0x44E97aF4418b7a17AABD8090bEA0A471a366305C])
    │   │   └─ ← [Return]
    │   └─ ← [Stop]
    ├─ [..] SenderLogger::log()
    │   ├─ emit Log(: player: [0x44E97aF4418b7a17AABD8090bEA0A471a366305C], : player: [0x44E97aF4418b7a17AABD8090bEA0A471a366305C])
    │   └─ ← [Stop]
    ├─ [..] VM::stopPrank()
    │   └─ ← [Return]
    └─ ← [Stop]

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

// <https://github.com/foundry-rs/foundry/issues/10060>
#[forgetest_init]
fn should_redact_pk_in_sign_delegation(prj: _, cmd: _) {
    prj.add_test(
        "Counter.t.sol",
        r#"
import "forge-std/Test.sol";
contract CounterTest is Test {
    function testCheckDelegation() external {
        (address alice, uint256 key) = makeAddrAndKey("alice");
        vm.signDelegation(address(0), key);
        vm.signAndAttachDelegation(address(0), key);
    }
}
    "#,
    );

    cmd.args(["test", "--mt", "testCheckDelegation", "-vvvv"]).assert_success().stdout_eq(str![[r#"
...
Ran 1 test for test/Counter.t.sol:CounterTest
[PASS] testCheckDelegation() ([GAS])
Traces:
  [..] CounterTest::testCheckDelegation()
    ├─ [0] VM::addr(<pk>) [staticcall]
    │   └─ ← [Return] alice: [0x328809Bc894f92807417D2dAD6b7C998c1aFdac6]
    ├─ [0] VM::label(alice: [0x328809Bc894f92807417D2dAD6b7C998c1aFdac6], "alice")
    │   └─ ← [Return]
    ├─ [0] VM::signDelegation(0x0000000000000000000000000000000000000000, "<pk>")
    │   └─ ← [Return] (0, 0x3d6ad67cc3dc94101a049f85f96937513a05485ae0f8b27545d25c4f71b12cf9, 0x3c0f2d62834f59d6ef0209e8a935f80a891a236eb18ac0e3700dd8f7ac8ae279, 0, 0x0000000000000000000000000000000000000000)
    ├─ [0] VM::signAndAttachDelegation(0x0000000000000000000000000000000000000000, "<pk>")
    │   └─ ← [Return] (0, 0x3d6ad67cc3dc94101a049f85f96937513a05485ae0f8b27545d25c4f71b12cf9, 0x3c0f2d62834f59d6ef0209e8a935f80a891a236eb18ac0e3700dd8f7ac8ae279, 0, 0x0000000000000000000000000000000000000000)
    └─ ← [Stop]
...

"#]]);
}

// <https://github.com/foundry-rs/foundry/issues/10068>
#[forgetest_init]
fn flaky_can_upload_selectors_with_path(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    prj.add_source(
        "CounterV1.sol",
        r#"
contract Counter {
    uint256 public number;

    function setNumberV1(uint256 newNumber) public {
        number = newNumber;
    }

    function incrementV1() public {
        number++;
    }
}
    "#,
    );

    prj.add_source(
        "CounterV2.sol",
        r#"
contract CounterV2 {
    uint256 public number;

    function setNumberV2(uint256 newNumber) public {
        number = newNumber;
    }

    function incrementV2() public {
        number++;
    }
}
    "#,
    );

    // Upload Counter without path fails as there are multiple contracts with same name.
    cmd.args(["selectors", "upload", "Counter"]).assert_failure().stderr_eq(str![[r#"
...
Error: Multiple contracts found with the name `Counter`
...

"#]]);

    // Upload without contract name should fail.
    cmd.forge_fuse().args(["selectors", "upload", "src/Counter.sol"]).assert_failure().stderr_eq(
        str![[r#"
...
Error: No contract name provided.
...

"#]],
    );

    // Upload single CounterV2.
    cmd.forge_fuse()
        .args(["selectors", "upload", "CounterV2"])
        .assert_success()
        .stdout_eq(str![[r#"
...
Selectors successfully uploaded to OpenChain
...

"#]])
        .stderr_eq(str![[r#"
Uploading selectors for CounterV2...

"#]]);

    // Upload CounterV1 with path.
    cmd.forge_fuse()
        .args(["selectors", "upload", "src/CounterV1.sol:Counter"])
        .assert_success()
        .stdout_eq(str![[r#"
...
Selectors successfully uploaded to OpenChain
...

"#]])
        .stderr_eq(str![[r#"
Uploading selectors for Counter...

"#]]);

    // Upload Counter with path.
    cmd.forge_fuse()
        .args(["selectors", "upload", "src/Counter.sol:Counter"])
        .assert_success()
        .stdout_eq(str![[r#"
...
Selectors successfully uploaded to OpenChain
...

"#]])
        .stderr_eq(str![[r#"
Uploading selectors for Counter...

"#]]);
}

#[forgetest_init]
fn selectors_collision_does_not_write_artifacts(prj: _, cmd: _) {
    prj.add_source(
        "First.sol",
        r"
contract First {
    function burn(uint256 value) public pure {
        value;
    }
}
   ",
    );
    prj.add_source(
        "Second.sol",
        r"
contract Second {
    function collate_propagate_storage(bytes16 value) public pure {
        value;
    }
}
   ",
    );

    let first_artifact = prj.paths().artifacts.join("First.sol/First.json");
    let second_artifact = prj.paths().artifacts.join("Second.sol/Second.json");

    let output = cmd.args(["selectors", "collision", "First", "Second"]).assert_success();
    let stdout = output.get_output().stdout_lossy();

    assert!(stdout.contains("1 collisions found:"), "unexpected stdout:\n{stdout}");
    assert!(stdout.contains("42966c68"), "unexpected stdout:\n{stdout}");
    assert!(stdout.contains("burn(uint256)"), "unexpected stdout:\n{stdout}");
    assert!(stdout.contains("collate_propagate_storage(bytes16)"), "unexpected stdout:\n{stdout}");
    assert!(!first_artifact.exists());
    assert!(!second_artifact.exists());
}

#[forgetest_init]
fn selectors_list_does_not_write_artifacts(prj: _, cmd: _) {
    prj.add_source(
        "Counter.sol",
        r"
contract Counter {
    uint256 public number;

    function setNumber(uint256 newNumber) public {
        number = newNumber;
    }
}
   ",
    );
    prj.add_source("Broken.sol", "contract Broken { function broken() public { missing(); } }");

    let artifact = prj.paths().artifacts.join("Counter.sol/Counter.json");
    let output = cmd.args(["selectors", "list", "Counter"]).assert_success();
    let stdout = output.get_output().stdout_lossy();

    assert!(stdout.contains("Counter"), "unexpected stdout:\n{stdout}");
    assert!(stdout.contains("setNumber(uint256)"), "unexpected stdout:\n{stdout}");
    assert!(!artifact.exists());
}

#[forgetest_init]
fn selectors_list_cmd(prj: _, cmd: _) {
    prj.add_source(
        "Counter.sol",
        r"
contract Counter {
    uint256 public number;
    event Incremented(uint256 newNumber);
    error IncrementError();

    function setNumber(uint256 newNumber) public {
        number = newNumber;
    }

    function increment() public {
        number++;
    }
}
   ",
    );

    prj.add_source(
        "CounterV2.sol",
        r"
contract CounterV2 {
    uint256 public number;

    function setNumberV2(uint256 newNumber) public {
        number = newNumber;
    }

    function incrementV2() public {
        number++;
    }
}
   ",
    );

    cmd.args(["selectors", "list"])
        .assert_success()
        .stdout_eq(str![[r#"
Counter

╭----------+----------------------+--------------------------------------------------------------------╮
| Type     | Signature            | Selector                                                           |
+======================================================================================================+
| Function | increment()          | 0xd09de08a                                                         |
|----------+----------------------+--------------------------------------------------------------------|
| Function | number()             | 0x8381f58a                                                         |
|----------+----------------------+--------------------------------------------------------------------|
| Function | setNumber(uint256)   | 0x3fb5c1cb                                                         |
|----------+----------------------+--------------------------------------------------------------------|
| Event    | Incremented(uint256) | 0x20d8a6f5a693f9d1d627a598e8820f7a55ee74c183aa8f1a30e8d4e8dd9a8d84 |
|----------+----------------------+--------------------------------------------------------------------|
| Error    | IncrementError()     | 0x46544c04                                                         |
╰----------+----------------------+--------------------------------------------------------------------╯

CounterV2

╭----------+----------------------+------------╮
| Type     | Signature            | Selector   |
+==============================================+
| Function | incrementV2()        | 0x49365a69 |
|----------+----------------------+------------|
| Function | number()             | 0x8381f58a |
|----------+----------------------+------------|
| Function | setNumberV2(uint256) | 0xb525b68c |
╰----------+----------------------+------------╯

"#]])
        .stderr_eq(str![[r#"
Listing selectors for contracts in the project...

"#]]);

    cmd.forge_fuse()
        .args(["selectors", "list", "--no-group"])
        .assert_success()
        .stdout_eq(str![[r#"

╭----------+----------------------+--------------------------------------------------------------------+-----------╮
| Type     | Signature            | Selector                                                           | Contract  |
+==================================================================================================================+
| Function | increment()          | 0xd09de08a                                                         | Counter   |
|----------+----------------------+--------------------------------------------------------------------+-----------|
| Function | number()             | 0x8381f58a                                                         | Counter   |
|----------+----------------------+--------------------------------------------------------------------+-----------|
| Function | setNumber(uint256)   | 0x3fb5c1cb                                                         | Counter   |
|----------+----------------------+--------------------------------------------------------------------+-----------|
| Event    | Incremented(uint256) | 0x20d8a6f5a693f9d1d627a598e8820f7a55ee74c183aa8f1a30e8d4e8dd9a8d84 | Counter   |
|----------+----------------------+--------------------------------------------------------------------+-----------|
| Error    | IncrementError()     | 0x46544c04                                                         | Counter   |
|----------+----------------------+--------------------------------------------------------------------+-----------|
| Function | incrementV2()        | 0x49365a69                                                         | CounterV2 |
|----------+----------------------+--------------------------------------------------------------------+-----------|
| Function | number()             | 0x8381f58a                                                         | CounterV2 |
|----------+----------------------+--------------------------------------------------------------------+-----------|
| Function | setNumberV2(uint256) | 0xb525b68c                                                         | CounterV2 |
╰----------+----------------------+--------------------------------------------------------------------+-----------╯

"#]])
        .stderr_eq(str![[r#"
Listing selectors for contracts in the project...

"#]]);
}

#[forgetest_init]
fn selectors_list_cmd_md(prj: _, cmd: _) {
    prj.add_source(
        "Counter.sol",
        r"
contract Counter {
    uint256 public number;
    event Incremented(uint256 newNumber);
    error IncrementError();

    function setNumber(uint256 newNumber) public {
        number = newNumber;
    }

    function increment() public {
        number++;
    }
}
   ",
    );

    prj.add_source(
        "CounterV2.sol",
        r"
contract CounterV2 {
    uint256 public number;

    function setNumberV2(uint256 newNumber) public {
        number = newNumber;
    }

    function incrementV2() public {
        number++;
    }
}
   ",
    );

    cmd.args(["selectors", "list", "--md"])
        .assert_success()
        .stdout_eq(str![[r#"
Counter

| Type     | Signature            | Selector                                                           |
|----------|----------------------|--------------------------------------------------------------------|
| Function | increment()          | 0xd09de08a                                                         |
| Function | number()             | 0x8381f58a                                                         |
| Function | setNumber(uint256)   | 0x3fb5c1cb                                                         |
| Event    | Incremented(uint256) | 0x20d8a6f5a693f9d1d627a598e8820f7a55ee74c183aa8f1a30e8d4e8dd9a8d84 |
| Error    | IncrementError()     | 0x46544c04                                                         |

CounterV2

| Type     | Signature            | Selector   |
|----------|----------------------|------------|
| Function | incrementV2()        | 0x49365a69 |
| Function | number()             | 0x8381f58a |
| Function | setNumberV2(uint256) | 0xb525b68c |

"#]])
        .stderr_eq(str![[r#"
Listing selectors for contracts in the project...

"#]]);

    cmd.forge_fuse()
        .args(["selectors", "list", "--no-group", "--md"])
        .assert_success()
        .stdout_eq(str![[r#"

| Type     | Signature            | Selector                                                           | Contract  |
|----------|----------------------|--------------------------------------------------------------------|-----------|
| Function | increment()          | 0xd09de08a                                                         | Counter   |
| Function | number()             | 0x8381f58a                                                         | Counter   |
| Function | setNumber(uint256)   | 0x3fb5c1cb                                                         | Counter   |
| Event    | Incremented(uint256) | 0x20d8a6f5a693f9d1d627a598e8820f7a55ee74c183aa8f1a30e8d4e8dd9a8d84 | Counter   |
| Error    | IncrementError()     | 0x46544c04                                                         | Counter   |
| Function | incrementV2()        | 0x49365a69                                                         | CounterV2 |
| Function | number()             | 0x8381f58a                                                         | CounterV2 |
| Function | setNumberV2(uint256) | 0xb525b68c                                                         | CounterV2 |

"#]])
        .stderr_eq(str![[r#"
Listing selectors for contracts in the project...

"#]]);
}

// tests `interceptInitcode` function
#[forgetest_init]
fn intercept_initcode(prj: _, cmd: _) {
    prj.insert_ds_test();
    prj.insert_vm();
    prj.clear();

    prj.add_source(
        "InterceptInitcode.t.sol",
        r#"
import {Vm} from "./Vm.sol";
import {DSTest} from "./test.sol";

contract SimpleContract {
    uint256 public value;
    constructor(uint256 _value) {
        value = _value;
    }
}

contract InterceptInitcodeTest is DSTest {
    Vm vm = Vm(HEVM_ADDRESS);

    function testInterceptRegularCreate() public {
        // Set up interception
        vm.interceptInitcode();

        // Try to create a contract - this should revert with the initcode
        bytes memory initcode;
        try new SimpleContract(42) {
            assert(false);
        } catch (bytes memory interceptedInitcode) {
            initcode = interceptedInitcode;
        }

        // Verify the initcode contains the constructor argument
        assertTrue(initcode.length > 0, "initcode should not be empty");

        // The constructor argument is encoded as a 32-byte value at the end of the initcode
        // We need to convert the last 32 bytes to uint256
        uint256 value;
        assembly {
            value := mload(add(add(initcode, 0x20), sub(mload(initcode), 32)))
        }
        assertEq(value, 42, "initcode should contain constructor arg");
    }

    function testInterceptCreate2() public {
        // Set up interception
        vm.interceptInitcode();

        // Try to create a contract with CREATE2 - this should revert with the initcode
        bytes memory initcode;
        try new SimpleContract(1337) {
            assert(false);
        } catch (bytes memory interceptedInitcode) {
            initcode = interceptedInitcode;
        }

        // Verify the initcode contains the constructor argument
        assertTrue(initcode.length > 0, "initcode should not be empty");

        // The constructor argument is encoded as a 32-byte value at the end of the initcode
        uint256 value;
        assembly {
            value := mload(add(add(initcode, 0x20), sub(mload(initcode), 32)))
        }
        assertEq(value, 1337, "initcode should contain constructor arg");
    }

    function testInterceptMultiple() public {
        // First interception
        vm.interceptInitcode();
        bytes memory initcode1;
        try new SimpleContract(1) {
            assert(false);
        } catch (bytes memory interceptedInitcode) {
            initcode1 = interceptedInitcode;
        }

        // Second interception
        vm.interceptInitcode();
        bytes memory initcode2;
        try new SimpleContract(2) {
            assert(false);
        } catch (bytes memory interceptedInitcode) {
            initcode2 = interceptedInitcode;
        }

        // Verify different initcodes
        assertTrue(initcode1.length > 0, "first initcode should not be empty");
        assertTrue(initcode2.length > 0, "second initcode should not be empty");

        // Extract constructor arguments from both initcodes
        uint256 value1;
        uint256 value2;
        assembly {
            value1 := mload(add(add(initcode1, 0x20), sub(mload(initcode1), 32)))
            value2 := mload(add(add(initcode2, 0x20), sub(mload(initcode2), 32)))
        }
        assertEq(value1, 1, "first initcode should contain first arg");
        assertEq(value2, 2, "second initcode should contain second arg");
    }
}
     "#,
    );
    cmd.args(["test", "-vvvvv"]).assert_success();
}

// <https://github.com/foundry-rs/foundry/issues/10296>
// <https://github.com/foundry-rs/foundry/issues/10552>
#[forgetest_init]
fn should_preserve_fork_state_setup(prj: _, cmd: _) {
    prj.add_test(
        "Counter.t.sol",
        &r#"
import "forge-std/Test.sol";
import {StdChains} from "forge-std/StdChains.sol";

contract CounterTest is Test {
    struct Domain {
        StdChains.Chain chain;
        uint256 forkId;
    }

    struct Bridge {
        Domain source;
        Domain destination;
        uint256 someVal;
    }

    struct SomeStruct {
        Domain domain;
        Bridge[] bridges;
    }

    mapping(uint256 => SomeStruct) internal data;

    function setUp() public {
        // Temporary workaround for `https://eth.llamarpc.com/` being down
        setChain("mainnet", ChainData({
            name: "mainnet",
            rpcUrl: "<url>",
            chainId: 1
        }));

        StdChains.Chain memory chain1 = getChain("mainnet");
        StdChains.Chain memory chain2 = getChain("base");
        Domain memory domain1 = Domain(chain1, vm.createFork(chain1.rpcUrl, 22253716));
        Domain memory domain2 = Domain(chain2, vm.createFork(chain2.rpcUrl, 28839981));
        data[1].domain = domain1;
        data[2].domain = domain2;

        vm.selectFork(domain1.forkId);

        data[2].bridges.push(Bridge(domain1, domain2, 123));
        vm.selectFork(data[2].domain.forkId);
        vm.selectFork(data[1].domain.forkId);
        data[2].bridges.push(Bridge(domain1, domain2, 456));

        assertEq(data[2].bridges.length, 2);
    }

    function test_assert_storage() public {
        vm.selectFork(data[2].domain.forkId);
        assertEq(data[2].bridges.length, 2);
    }

    function test_modify_and_storage() public {
        data[3].domain = Domain(getChain("base"), vm.createFork(getChain("base").rpcUrl, 28839981));
        data[3].bridges.push(Bridge(data[1].domain, data[2].domain, 123));
        data[3].bridges.push(Bridge(data[1].domain, data[2].domain, 456));

        vm.selectFork(data[2].domain.forkId);
        assertEq(data[3].bridges.length, 2);
    }
}
    "#
        .replace("<url>", &rpc::next_http_archive_rpc_url()),
    );

    cmd.args(["test", "--mc", "CounterTest"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 2 tests for test/Counter.t.sol:CounterTest
[PASS] test_assert_storage() ([GAS])
[PASS] test_modify_and_storage() ([GAS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 2 tests passed, 0 failed, 0 skipped (2 total tests)

"#]]);
}

// <https://github.com/foundry-rs/foundry/issues/10544>
#[forgetest_init]
fn flaky_should_not_panic_on_cool(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    prj.add_test(
        "Counter.t.sol",
        r#"
import "forge-std/Test.sol";
import {Counter} from "../src/Counter.sol";

contract CounterTest is Test {
    Counter counter = new Counter();

    function testCoolPanic() public {
        address alice = makeAddr("alice");
        vm.deal(alice, 10000 ether);
        counter.setNumber(1);
        vm.cool(address(counter));
        vm.prank(alice);
        payable(address(counter)).transfer(1 ether);
    }
}
    "#,
    );

    cmd.args(["test", "--mc", "CounterTest"]).assert_failure().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/Counter.t.sol:CounterTest
[FAIL: EvmError: Revert] testCoolPanic() ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/Counter.t.sol:CounterTest
[FAIL: EvmError: Revert] testCoolPanic() ([GAS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

"#]]);
}

#[forgetest_init]
fn detailed_revert_when_calling_non_contract_address(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    prj.add_test(
        "NonContractCallRevertTest.t.sol",
        r#"
import "forge-std/Test.sol";
import {Counter} from "../src/Counter.sol";

interface ICounter {
    function increment() external;
    function number() external returns (uint256);
    function random() external returns (uint256);
}

contract NonContractCallRevertTest is Test {
    Counter public counter;
    address constant ADDRESS = 0xdEADBEeF00000000000000000000000000000000;

    function setUp() public {
        counter = new Counter();
        counter.setNumber(1);
    }

    function test_non_supported_selector_call_failure() public {
        console.log("test non supported fn selector call failure");
        ICounter(address(counter)).random();
    }

    function test_non_contract_call_failure() public {
        console.log("test non contract call failure");
        ICounter(ADDRESS).number();
    }

    function test_non_contract_void_call_failure() public {
        console.log("test non contract (void) call failure");
        ICounter(ADDRESS).increment();
    }

    function test_revert_data_exact_diagnostic() public {
        vm.expectRevert(
            abi.encodePacked("call to non-contract address ", vm.toString(ADDRESS))
        );
        this.call_non_contract(ADDRESS);
    }

    function call_non_contract(address target) external {
        ICounter(target).number();
    }
}
     "#,
    );

    cmd.args([
        "test",
        "--mc",
        "NonContractCallRevertTest",
        "--no-match-test",
        "test_revert_data_",
        "-vvvvv",
        "--no-dynamic-test-linking",
    ])
        .assert_failure()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 3 tests for test/NonContractCallRevertTest.t.sol:NonContractCallRevertTest
[FAIL: EvmError: Revert] test_non_contract_call_failure() ([GAS])
Logs:
  test non contract call failure

Traces:
  [238815] NonContractCallRevertTest::setUp()
    ├─ [156813] → new Counter@0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f
    │   └─ ← [Return] 481 bytes of code
    ├─ [43696] Counter::setNumber(1)
    │   └─ ← [Stop]
    └─ ← [Stop]

  [27488] NonContractCallRevertTest::test_non_contract_call_failure()
    ├─ [0] console::log("test non contract call failure") [staticcall]
    │   └─ ← [Stop]
    ├─ [21160] 0xdEADBEeF00000000000000000000000000000000::number()
    │   └─ ← [Stop]
    └─ ← [Revert] call to non-contract address 0xdEADBEeF00000000000000000000000000000000

Backtrace:
  at NonContractCallRevertTest.test_non_contract_call_failure

[FAIL: EvmError: Revert] test_non_contract_void_call_failure() ([GAS])
Logs:
  test non contract (void) call failure

Traces:
  [238815] NonContractCallRevertTest::setUp()
    ├─ [156813] → new Counter@0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f
    │   └─ ← [Return] 481 bytes of code
    ├─ [43696] Counter::setNumber(1)
    │   └─ ← [Stop]
    └─ ← [Stop]

  [6303] NonContractCallRevertTest::test_non_contract_void_call_failure()
    ├─ [0] console::log("test non contract (void) call failure") [staticcall]
    │   └─ ← [Stop]
    └─ ← [Revert] call to non-contract address 0xdEADBEeF00000000000000000000000000000000

Backtrace:
  at NonContractCallRevertTest.test_non_contract_void_call_failure (test/NonContractCallRevertTest.t.sol:[..]:[..])

[FAIL: EvmError: Revert] test_non_supported_selector_call_failure() ([GAS])
Logs:
  test non supported fn selector call failure

Traces:
  [238815] NonContractCallRevertTest::setUp()
    ├─ [156813] → new Counter@0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f
    │   └─ ← [Return] 481 bytes of code
    ├─ [43696] Counter::setNumber(1)
    │   └─ ← [Stop]
    └─ ← [Stop]

  [29684] NonContractCallRevertTest::test_non_supported_selector_call_failure()
    ├─ [0] console::log("test non supported fn selector call failure") [staticcall]
    │   └─ ← [Stop]
    ├─ [21209] Counter::random()
    │   └─ ← [Revert] unrecognized function selector 0x5ec01e4d for contract 0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f, which has no fallback function.
    └─ ← [Revert] EvmError: Revert

Backtrace:
  at Counter.random (src/Counter.sol:[..]:[..])
  at NonContractCallRevertTest.test_non_supported_selector_call_failure (test/NonContractCallRevertTest.t.sol:[..]:[..])

Suite result: FAILED. 0 passed; 3 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 3 failed, 0 skipped (3 total tests)

Failing tests:
Encountered 3 failing tests in test/NonContractCallRevertTest.t.sol:NonContractCallRevertTest
[FAIL: EvmError: Revert] test_non_contract_call_failure() ([GAS])
[FAIL: EvmError: Revert] test_non_contract_void_call_failure() ([GAS])
[FAIL: EvmError: Revert] test_non_supported_selector_call_failure() ([GAS])

Encountered a total of 3 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 3 failed tests
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

"#]]);

    cmd.forge_fuse()
        .args([
            "test",
            "--mc",
            "NonContractCallRevertTest",
            "--mt",
            "test_revert_data_exact_diagnostic",
            "-vv",
            "--no-dynamic-test-linking",
        ])
        .assert_failure()
        .stdout_eq(str![[r#"
No files changed, compilation skipped

Ran 1 test for test/NonContractCallRevertTest.t.sol:NonContractCallRevertTest
[FAIL: call reverted as expected, but without data] test_revert_data_exact_diagnostic() ([GAS])
Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/NonContractCallRevertTest.t.sol:NonContractCallRevertTest
[FAIL: call reverted as expected, but without data] test_revert_data_exact_diagnostic() ([GAS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

"#]]);

    cmd.forge_fuse()
        .args([
            "test",
            "--mc",
            "NonContractCallRevertTest",
            "--mt",
            "test_revert_data_exact_diagnostic",
            "-vvvv",
            "--no-dynamic-test-linking",
        ])
        .assert_failure()
        .stdout_eq(str![[r#"
No files changed, compilation skipped

Ran 1 test for test/NonContractCallRevertTest.t.sol:NonContractCallRevertTest
[FAIL: call reverted as expected, but without data] test_revert_data_exact_diagnostic() ([GAS])
Traces:
  [238815] NonContractCallRevertTest::setUp()
    ├─ [156813] → new Counter@0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f
    │   └─ ← [Return] 481 bytes of code
    ├─ [43696] Counter::setNumber(1)
    │   └─ ← [Stop]
    └─ ← [Stop]

  [30284] NonContractCallRevertTest::test_revert_data_exact_diagnostic()
    ├─ [0] VM::toString(0xdEADBEeF00000000000000000000000000000000) [staticcall]
    │   └─ ← [Return] "0xdEADBEeF00000000000000000000000000000000"
    ├─ [0] VM::expectRevert(call to non-contract address 0xdEADBEeF00000000000000000000000000000000)
    │   └─ ← [Return]
    ├─ [24558] NonContractCallRevertTest::call_non_contract(0xdEADBEeF00000000000000000000000000000000)
    │   ├─ [0] 0xdEADBEeF00000000000000000000000000000000::number()
    │   │   └─ ← [Stop]
    │   └─ ← [Revert] call to non-contract address 0xdEADBEeF00000000000000000000000000000000
    └─ ← [Revert] call reverted as expected, but without data

Backtrace:
  at NonContractCallRevertTest.call_non_contract
  at NonContractCallRevertTest.test_revert_data_exact_diagnostic

Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/NonContractCallRevertTest.t.sol:NonContractCallRevertTest
[FAIL: call reverted as expected, but without data] test_revert_data_exact_diagnostic() ([GAS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

"#]]);

    let output = cmd
        .forge_fuse()
        .args([
            "test",
            "--mc",
            "NonContractCallRevertTest",
            "--mt",
            "test_revert_data_exact_diagnostic",
            "-vvvv",
            "--json",
            "--no-dynamic-test-linking",
        ])
        .assert_failure();
    let json: serde_json::Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
    let result = &json.as_object().unwrap().values().next().unwrap()["test_results"]["test_revert_data_exact_diagnostic()"];
    let traces = result["traces"].as_array().unwrap();
    assert!(traces.iter().all(|trace| trace[1].get("diagnostics").is_none()));

    let diagnostic_nodes = traces
        .iter()
        .flat_map(|trace| trace[1]["arena"].as_array().unwrap())
        .filter(|node| {
            node["trace"]["decoded"]["return_data"]
                == "call to non-contract address 0xdEADBEeF00000000000000000000000000000000"
        })
        .collect::<Vec<_>>();
    assert_eq!(diagnostic_nodes.len(), 1);
    assert_eq!(diagnostic_nodes[0]["trace"]["output"], "0x");
}

// After `vm.chainId`, calls run on a frame EVM built with the new chain ID, and the diagnostic
// still explains the caller's empty revert.
#[forgetest_init]
fn detailed_revert_when_calling_non_contract_address_after_chain_id(prj: _, cmd: _) {
    prj.add_test(
        "NonContractCallAfterChainIdTest.t.sol",
        r#"
import "forge-std/Test.sol";

interface ICounter {
    function number() external returns (uint256);
}

contract NonContractCallAfterChainIdTest is Test {
    function test_non_contract_call_after_chain_id() public {
        vm.chainId(5);
        ICounter(0xdEADBEeF00000000000000000000000000000000).number();
    }
}
     "#,
    );

    cmd.args(["test", "--mc", "NonContractCallAfterChainIdTest", "-vvv"])
        .assert_failure()
        .stdout_eq(str![[r#"
...
[FAIL: EvmError: Revert] test_non_contract_call_after_chain_id() ([GAS])
Traces:
  [..] NonContractCallAfterChainIdTest::test_non_contract_call_after_chain_id()
    ├─ [0] VM::chainId(5)
    │   └─ ← [Return]
    ├─ [..] 0xdEADBEeF00000000000000000000000000000000::number()
    │   └─ ← [Stop]
    └─ ← [Revert] call to non-contract address 0xdEADBEeF00000000000000000000000000000000
...
"#]]);
}

// After `vm.chainId`, calls run on a frame EVM, and the debugger records the calling step with the
// caller's stack and gas.
#[forgetest]
fn debug_dump_records_call_step_after_chain_id(prj: _, cmd: _) {
    prj.add_test(
        "DebugCallAfterChainId.t.sol",
        r#"
interface Vm {
    function chainId(uint256 newChainId) external;
}

contract Counter {
    function number() external pure returns (uint256) {
        return 1;
    }
}

contract DebugCallAfterChainIdTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function testCallAfterChainId() public {
        Counter counter = new Counter();
        vm.chainId(5);
        counter.number();
    }
}
"#,
    );

    let dump_path = prj.root().join("chain_id_dump");
    cmd.args([
        "test",
        "--mt",
        "testCallAfterChainId",
        "--debug",
        "--dump",
        dump_path.to_str().unwrap(),
    ])
    .assert_success();

    let dump: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dump_path.join("trace.json")).unwrap())
            .unwrap();
    let steps = dump["steps"].as_array().unwrap();
    let call = steps.iter().find(|step| step["op"] == "STATICCALL").unwrap();
    // The call costs the gas it forwards and the account access, and the stack holds the caller's
    // words and the call inputs.
    assert_eq!(call["gas_cost"], 1056819103, "{call:#}");
    assert_eq!(
        call["stack"],
        serde_json::json!([
            "0x9f09e3a1",
            "0x35",
            "0x5615deb798bb3e4dfa0139dfa1b3d433cc23b72f",
            "0x5615deb798bb3e4dfa0139dfa1b3d433cc23b72f",
            "0x8381f58a",
            "0x84",
            "0x20",
            "0x80",
            "0x4",
            "0x80",
            "0x5615deb798bb3e4dfa0139dfa1b3d433cc23b72f",
            "0x3ffdbe97"
        ]),
        "{call:#}"
    );
}

#[forgetest_init]
fn detailed_revert_when_delegatecalling_unlinked_library(prj: _, cmd: _) {
    prj.add_test(
        "NonContractDelegateCallRevertTest.t.sol",
        r#"
import "forge-std/Test.sol";

library TestLibrary {
    function foo(uint256 a) public pure returns (uint256) {
        return a * 2;
    }
}

contract LibraryCaller {
    address public lib;

    constructor(address _lib) {
        lib = _lib;
    }

    function foobar(uint256 val) public returns (uint256) {
        (bool success, bytes memory data) = lib.delegatecall(
            abi.encodeWithSelector(TestLibrary.foo.selector, val)
        );

        assert(success);
        return abi.decode(data, (uint256));
    }
}

contract NonContractDelegateCallRevertTest is Test {
    function test_unlinked_library_call_failure() public {
        console.log("Test: Simulating call to unlinked library");
        LibraryCaller caller = new LibraryCaller(0xdEADBEeF00000000000000000000000000000000);

        caller.foobar(10);
    }
}
     "#,
    );

    cmd.args(["test", "--mc", "NonContractDelegateCallRevertTest", "-vvvvv"])
        .assert_failure()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/NonContractDelegateCallRevertTest.t.sol:NonContractDelegateCallRevertTest
[FAIL: EvmError: Revert] test_unlinked_library_call_failure() ([GAS])
Logs:
  Test: Simulating call to unlinked library

Traces:
  [350673] NonContractDelegateCallRevertTest::test_unlinked_library_call_failure()
    ├─ [0] console::log("Test: Simulating call to unlinked library") [staticcall]
    │   └─ ← [Stop]
    ├─ [286930] → new LibraryCaller@0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f
    │   ├─  storage changes:
    │   │   @ 0: 0 → 0x000000000000000000000000deadbeef00000000000000000000000000000000
    │   └─ ← [Return] 960 bytes of code
    ├─ [27100] LibraryCaller::foobar(10)
    │   ├─ [0] 0xdEADBEeF00000000000000000000000000000000::foo(10) [delegatecall]
    │   │   └─ ← [Stop]
    │   └─ ← [Revert] delegatecall to non-contract address 0xdEADBEeF00000000000000000000000000000000 (usually an unliked library)
    └─ ← [Revert] EvmError: Revert

Backtrace:
  at LibraryCaller.foobar
  at NonContractDelegateCallRevertTest.test_unlinked_library_call_failure (test/NonContractDelegateCallRevertTest.t.sol:[..]:[..])

Suite result: FAILED. 0 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 1 failed, 0 skipped (1 total tests)

Failing tests:
Encountered 1 failing test in test/NonContractDelegateCallRevertTest.t.sol:NonContractDelegateCallRevertTest
[FAIL: EvmError: Revert] test_unlinked_library_call_failure() ([GAS])

Encountered a total of 1 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

"#]]);
}

// This test is a copy of `error_event_decode_with_cache` in cast/tests/cli/selectors.rs
// but it uses `forge build` to check that the project selectors are cached by default.
#[forgetest_init]
fn flaky_build_with_selectors_cache(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    prj.add_source(
        "LocalProjectContract",
        r#"
contract ContractWithCustomError {
    error AnotherValueTooHigh(uint256, address);
    event MyUniqueEventWithinLocalProject(uint256 a, address b);
}
   "#,
    );
    // Build and cache project selectors.
    cmd.forge_fuse().args(["build", "--force"]).assert_success();

    // Assert cast can decode custom error with local cache.
    cmd.cast_fuse()
        .args(["decode-error", "0x7191bc6200000000000000000000000000000000000000000000000000000000000000650000000000000000000000000000000000000000000000000000000000D0004F"])
        .assert_success()
        .stdout_eq(str![[r#"
AnotherValueTooHigh(uint256,address)
101
0x0000000000000000000000000000000000D0004F

"#]]);
    // Assert cast can decode event with local cache.
    cmd.cast_fuse()
        .args(["decode-event", "0xbd3699995dcc867b64dbb607be2c33be38df9134bef1178df13bfb9446e73104000000000000000000000000000000000000000000000000000000000000004e00000000000000000000000000000000000000000000000000000dd00000004e"])
        .assert_success()
        .stdout_eq(str![[r#"
MyUniqueEventWithinLocalProject(uint256,address)
78
0x00000000000000000000000000000DD00000004e

"#]]);
}

// <https://github.com/foundry-rs/foundry/issues/11021>
#[forgetest_init]
fn revm_27_prank_bug_fix(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    prj.add_test(
        "PrankBug.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";
import {Counter} from "../src/Counter.sol";

contract PrankTest is Test {
    Counter public counter;

    function setUp() public {
        vm.startPrank(address(0x123));
        counter = new Counter();
        vm.stopPrank();
    }

    function test_Increment() public {
        vm.startPrank(address(0x123));
        counter = new Counter();
        vm.stopPrank();

        counter.increment();
        assertEq(counter.number(), 1);
    }
}
"#,
    );

    cmd.args(["test", "--mc", "PrankTest", "-vvvvv", "--no-dynamic-test-linking"])
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/PrankBug.t.sol:PrankTest
[PASS] test_Increment() ([GAS])
Traces:
  [..] PrankTest::setUp()
    ├─ [0] VM::startPrank(0x0000000000000000000000000000000000000123)
    │   └─ ← [Return]
    ├─ [..] → new Counter@0x6cdBd1b486b8FBD4140e8cd6daAED05bE13eD914
    │   └─ ← [Return] 481 bytes of code
    ├─ [0] VM::stopPrank()
    │   └─ ← [Return]
    └─ ← [Stop]

  [..] PrankTest::test_Increment()
    ├─ [0] VM::startPrank(0x0000000000000000000000000000000000000123)
    │   └─ ← [Return]
    ├─ [..] → new Counter@0xc4B957Cd61beB9b9afD76204b30683EDAaaB51Ec
    │   └─ ← [Return] 481 bytes of code
    ├─ [0] VM::stopPrank()
    │   └─ ← [Return]
    ├─ [..] Counter::increment()
    │   ├─  storage changes:
    │   │   @ 0: 0 → 1
    │   └─ ← [Stop]
    ├─ [..] Counter::number() [staticcall]
    │   └─ ← [Return] 1
    ├─  storage changes:
    │   @ 31: 0x00000000000000000000006cdbd1b486b8fbd4140e8cd6daaed05be13ed91401 → 0x0000000000000000000000c4b957cd61beb9b9afd76204b30683edaaab51ec01
    └─ ← [Stop]

Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

// tests proper reverts in fork mode for contracts with non-existent linked libraries.
// <https://github.com/foundry-rs/foundry/issues/11185>
#[forgetest_init]
fn can_fork_test_with_non_existent_linked_library(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.libraries =
            vec!["src/Counter.sol:LibCounter:0x530008d2b058137d9c475b1b7d83984f1fcf1dd0".into()];
    });
    prj.add_source(
        "Counter.sol",
        r"
library LibCounter {
    function dummy() external pure returns (uint) {
        return 1;
    }
}

contract Counter {
    uint256 public number;

    constructor() {
        LibCounter.dummy();
    }

    function setNumber(uint256 newNumber) public {
        number = newNumber;
    }

    function increment() public {
        number++;
    }

    function dummy() external pure returns (uint) {
        return LibCounter.dummy();
    }
}
   ",
    );

    let endpoint = rpc::next_http_archive_rpc_url();

    prj.add_test(
        "Counter.t.sol",
        &r#"
import "forge-std/Test.sol";
import "src/Counter.sol";

contract CounterTest is Test {
    function test_select_fork() public {
        vm.createSelectFork("<url>");
        new Counter();
    }

    function test_roll_fork() public {
        vm.rollFork(block.number - 100);
        new Counter();
    }
}
   "#
        .replace("<url>", &endpoint),
    );

    for dynamic_test_linking in [false, true] {
        prj.update_config(|config| config.dynamic_test_linking = dynamic_test_linking);
        cmd.forge_fuse()
            .args(["test", "--force", "--fork-url", &endpoint])
            .assert_failure()
            .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 2 tests for test/Counter.t.sol:CounterTest
[FAIL: EvmError: Revert] test_roll_fork() (block: [..]) ([GAS])
[FAIL: EvmError: Revert] test_select_fork() (block: [..]) ([GAS])
Suite result: FAILED. 0 passed; 2 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 0 tests passed, 2 failed, 0 skipped (2 total tests)

Failing tests:
Encountered 2 failing tests in test/Counter.t.sol:CounterTest
[FAIL: EvmError: Revert] test_roll_fork() (block: [..]) ([GAS])
[FAIL: EvmError: Revert] test_select_fork() (block: [..]) ([GAS])

Encountered a total of 2 failing tests, 0 tests succeeded

Tip: Run `forge test --rerun` to retry only the 2 failed tests
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

"#]]);
    }
}

// Nonce-linked libraries must deploy at their linked addresses even if the fork reports a nonzero
// library deployer nonce.
#[forgetest]
async fn fork_test_ignores_library_deployer_nonce(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test()).await;
    api.anvil_set_nonce(LIBRARY_DEPLOYER, U256::ONE).await.unwrap();

    prj.add_source(
        "Lib.sol",
        r"
library Lib {
    function answer() external pure returns (uint256) {
        return 42;
    }
}
",
    );
    prj.add_test(
        "Lib.t.sol",
        r#"
import {Lib} from "src/Lib.sol";

contract LibTest {
    function testLinkedLibrary() public pure {
        require(Lib.answer() == 42);
    }
}
"#,
    );

    cmd.args([
        "test",
        "--fork-url",
        &handle.http_endpoint(),
        "--create2-deployer",
        &Address::ZERO.to_string(),
    ])
    .assert_success()
    .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!

Ran 1 test for test/Lib.t.sol:LibTest
[PASS] testLinkedLibrary() ([GAS])
Suite result: ok. 1 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 0 failed, 0 skipped (1 total tests)

"#]]);
}

// <https://github.com/foundry-rs/foundry/issues/11632>
#[forgetest_init]
fn invariant_consistent_output(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.fuzz.seed = Some(U256::from(100u32));
        config.invariant.runs = 10;
        config.invariant.depth = 100;
        config.invariant.show_metrics = false;
    });
    prj.add_test(
        "InvariantOutputTest.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract InvariantOutputTest is Test {
    uint256 count;

    function setCond(uint256 cond) public {
        if (cond > type(uint256).max / 2) {
            count++;
        }
    }

    function setUp() public {
        targetContract(address(this));
    }

    function invariant_check_count() public view {
        require(count < 2, "failed invariant");
    }
}
   "#,
    );

    cmd.args(["test", "--mt", "invariant_check_count", "--color", "always"])
        .assert_failure()
        .stdout_eq(file!["../../fixtures/invariant_traces.svg": TermSvg]);
}

#[forgetest_init]
fn memory_limit(prj: _, cmd: _) {
    prj.wipe_contracts();
    prj.update_config(|config| {
        config.memory_limit = 500 * 32;
    });
    prj.add_test(
        "MemoryLimit.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract Memory {
    function allocate(uint256 n) external pure returns (uint256[] memory) {
        return new uint256[](n);
    }
}

contract MemoryLimitTest is Test {
    Memory public m = new Memory();

    function test_inBounds() public {
        m.allocate(100);
    }

    function test_oom() public {
        m.allocate(1000);
    }
}
"#,
    );

    cmd.arg("test").assert_failure().stdout_eq(str![[r#"
...
Ran 2 tests for test/MemoryLimit.t.sol:MemoryLimitTest
[PASS] test_inBounds() ([GAS])
[FAIL: EvmError: Revert] test_oom() ([GAS])
Suite result: FAILED. 1 passed; 1 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 1 tests passed, 1 failed, 0 skipped (2 total tests)

Failing tests:
Encountered 1 failing test in test/MemoryLimit.t.sol:MemoryLimitTest
[FAIL: EvmError: Revert] test_oom() ([GAS])

Encountered a total of 1 failing tests, 1 tests succeeded

Tip: Run `forge test --rerun` to retry only the 1 failed test
Tip: Run `forge test --debug --match-test <TEST_NAME>` to inspect one failing test in the debugger

"#]]);
}

#[forgetest_init]
fn zero_invariant_runs(prj: _, cmd: _) {
    prj.wipe_contracts();
    prj.add_test(
        "ZeroRuns.t.sol",
        r#"
import {Test} from "forge-std/Test.sol";

contract Handler is Test {
    function doSomething(uint256 param) public {
        revert("unreachable");
    }
}

contract ZeroRuns is Test {
    Handler handler = new Handler();

    /// forge-config: default.invariant.runs = 0
    function invariant_zeroRuns() public {}

    /// forge-config: default.invariant.depth = 0
    function invariant_zeroDepth() public {}
}
"#,
    );

    cmd.args(["test"]).assert_success().stdout_eq(str![[r#"
...
Ran 2 tests for test/ZeroRuns.t.sol:ZeroRuns
[PASS] invariant_zeroDepth() (runs: 256, calls: 0, reverts: 0)
[PASS] invariant_zeroRuns() (runs: 0, calls: 0, reverts: 0)
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 2 tests passed, 0 failed, 0 skipped (2 total tests)

"#]]);
}

// <https://github.com/foundry-rs/foundry/issues/9886>
#[forgetest]
async fn fork_eth_get_proof(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let target = Address::repeat_byte(0x42);
    let slot = B256::with_last_byte(1);

    api.anvil_set_code(target, Bytes::from_static(&[0x00])).await.unwrap();
    api.anvil_set_balance(target, U256::from(1337)).await.unwrap();
    api.anvil_set_storage_at(target, slot.into(), B256::with_last_byte(0xaa)).await.unwrap();
    api.anvil_mine(Some(U256::ONE), None).await.unwrap();

    let provider = handle.http_provider();
    let historical_block = provider.get_block_number().await.unwrap();
    let historical_state_root =
        provider.get_block(historical_block.into()).await.unwrap().unwrap().header.state_root;

    api.anvil_mine(Some(U256::ONE), None).await.unwrap();
    api.anvil_set_balance(target, U256::from(7331)).await.unwrap();
    api.anvil_set_storage_at(target, slot.into(), B256::with_last_byte(0xbb)).await.unwrap();
    api.anvil_mine(Some(U256::ONE), None).await.unwrap();
    let fork_block = provider.get_block_number().await.unwrap();

    let (_, fork_handle) = spawn(
        NodeConfig::test()
            .with_eth_rpc_url(Some(handle.http_endpoint()))
            .with_fork_block_number(Some(fork_block)),
    )
    .await;
    let endpoint = rpc::spawn_rpc_proxy_requiring_header(
        fork_handle.http_endpoint(),
        "authorization",
        "Bearer secret",
    )
    .await;
    std::fs::write(
        prj.config(),
        format!(
            r#"[rpc_endpoints]
authenticated = {{ endpoint = "{endpoint}", auth = "Bearer secret" }}
"#
        ),
    )
    .unwrap();

    prj.add_test(
        "EthGetProofFork.t.sol",
        &format!(
            r#"
interface Vm {{
    struct EthStorageProof {{ bytes32 key; uint256 value; bytes[] proof; }}
    struct EthGetProof {{ address account; uint256 balance; bytes32 codeHash; uint64 nonce; bytes32 storageHash; bytes[] accountProof; EthStorageProof[] storageProof; }}
    function createSelectFork(string calldata urlOrAlias) external returns (uint256 forkId);
    function deal(address account, uint256 newBalance) external;
    function eth_getProof(address target, bytes32[] calldata slots, uint256 blockNumber) external view returns (EthGetProof memory proof);
    function store(address target, bytes32 slot, bytes32 value) external;
}}

contract EthGetProofForkTest {{
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function testForkEthGetProof() public {{
        vm.createSelectFork("authenticated");
        address target = {target};
        bytes32[] memory slots = new bytes32[](2);
        slots[0] = {slot};
        slots[1] = bytes32(uint256(2));
        vm.deal(target, 9999);
        vm.store(target, slots[0], bytes32(uint256(0xcc)));

        Vm.EthGetProof memory proof = vm.eth_getProof(target, slots, {historical_block});

        require(proof.account == target, "account");
        require(proof.balance == 1337, "balance");
        require(proof.codeHash == target.codehash, "code hash");
        require(proof.nonce == 0, "nonce");
        require(keccak256(proof.accountProof[0]) == {historical_state_root}, "account proof root");

        require(proof.storageProof.length == 2, "storage proof length");
        require(proof.storageProof[0].key == slots[0], "first key");
        require(proof.storageProof[0].value == 0xaa, "first value");
        require(keccak256(proof.storageProof[0].proof[0]) == proof.storageHash, "storage proof root");
        require(proof.storageProof[1].key == slots[1], "second key");
        require(proof.storageProof[1].value == 0, "second value");

        proof = vm.eth_getProof(target, slots, {fork_block});
        require(proof.balance == 7331, "current balance");
        require(proof.storageProof[0].value == 0xbb, "current storage");
    }}

    function testForkEthGetProofUnknownBlock() public {{
        vm.createSelectFork("authenticated");
        try vm.eth_getProof({target}, new bytes32[](0), {fork_block} + 100) {{
            revert("expected an unknown block to fail");
        }} catch {{}}
    }}
}}
"#
        ),
    );

    cmd.args(["test", "--match-test", "testForkEthGetProof"]).assert_success().stdout_eq(str![[
        r#"
...
Ran 2 tests for test/EthGetProofFork.t.sol:EthGetProofForkTest
[PASS] testForkEthGetProof() ([GAS])
[PASS] testForkEthGetProofUnknownBlock() ([GAS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 2 tests passed, 0 failed, 0 skipped (2 total tests)

"#
    ]]);
}

// `eth_getLogs` and `getRawBlockHeader` must reach the fork with its configured auth.
#[forgetest]
async fn fork_eth_get_logs_and_raw_block_header_with_auth(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let target = Address::repeat_byte(0x42);
    let topic = B256::repeat_byte(0x11);

    // PUSH32 topic, PUSH1 0, PUSH1 0, LOG1, STOP
    let code = [&[0x7f][..], topic.as_slice(), &[0x60, 0x00, 0x60, 0x00, 0xa1, 0x00]].concat();
    api.anvil_set_code(target, Bytes::from(code)).await.unwrap();

    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();
    let tx_hash: B256 = provider
        .raw_request(
            "eth_sendTransaction".into(),
            (serde_json::json!({ "from": from, "to": target }),),
        )
        .await
        .unwrap();
    api.anvil_mine(Some(U256::ONE), None).await.unwrap();
    let block =
        provider.get_transaction_receipt(tx_hash).await.unwrap().unwrap().block_number.unwrap();
    let block_hash = provider.get_block(block.into()).await.unwrap().unwrap().header.hash;

    let endpoint = rpc::spawn_rpc_proxy_requiring_header(
        handle.http_endpoint(),
        "authorization",
        "Bearer secret",
    )
    .await;
    std::fs::write(
        prj.config(),
        format!(
            r#"[rpc_endpoints]
authenticated = {{ endpoint = "{endpoint}", auth = "Bearer secret" }}
"#
        ),
    )
    .unwrap();

    prj.add_test(
        "ForkAuth.t.sol",
        &format!(
            r#"
interface Vm {{
    struct EthGetLogs {{ address emitter; bytes32[] topics; bytes data; bytes32 blockHash; uint64 blockNumber; bytes32 transactionHash; uint64 transactionIndex; uint256 logIndex; bool removed; }}
    function createSelectFork(string calldata urlOrAlias) external returns (uint256 forkId);
    function eth_getLogs(uint256 fromBlock, uint256 toBlock, address target, bytes32[] calldata topics) external view returns (EthGetLogs[] memory logs);
    function getRawBlockHeader(uint256 blockNumber) external view returns (bytes memory rlpHeader);
}}

contract ForkAuthTest {{
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function testForkEthGetLogs() public {{
        vm.createSelectFork("authenticated");
        bytes32[] memory topics = new bytes32[](1);
        topics[0] = {topic};

        Vm.EthGetLogs[] memory logs = vm.eth_getLogs({block}, {block}, {target}, topics);

        require(logs.length == 1, "logs length");
        require(logs[0].emitter == {target}, "emitter");
        require(logs[0].topics[0] == {topic}, "topic");
        require(logs[0].blockNumber == {block}, "block number");
    }}

    function testForkGetRawBlockHeader() public {{
        vm.createSelectFork("authenticated");
        require(keccak256(vm.getRawBlockHeader({block})) == {block_hash}, "block hash");
    }}
}}
"#
        ),
    );

    cmd.args(["test", "--match-contract", "ForkAuthTest"]).assert_success().stdout_eq(str![[r#"
...
Ran 2 tests for test/ForkAuth.t.sol:ForkAuthTest
[PASS] testForkEthGetLogs() ([GAS])
[PASS] testForkGetRawBlockHeader() ([GAS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 2 tests passed, 0 failed, 0 skipped (2 total tests)

"#]]);
}

// Rolling the active fork keeps the state of a non-default test sender, which is not persistent
// by default, as the caller of the test.
#[forgetest_init]
fn fork_roll_keeps_sender_state(prj: _, cmd: _) {
    let endpoint = rpc::next_http_archive_rpc_url();
    prj.add_test(
        "ForkRollSender.t.sol",
        &r#"
import {Test} from "forge-std/Test.sol";

contract ForkRollSenderTest is Test {
    function test_rollKeepsSenderBalance() public {
        vm.createSelectFork("<url>", 21_000_000);
        vm.deal(msg.sender, 123 ether);
        vm.rollFork(21_000_001);
        assertEq(msg.sender.balance, 123 ether);
    }
}
   "#
        .replace("<url>", &endpoint),
    );

    cmd.args([
        "test",
        "--mt",
        "test_rollKeepsSenderBalance",
        "--sender",
        "0x000000000000000000000000000000000000Ab0B",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
...
[PASS] test_rollKeepsSenderBalance() ([GAS])
...
"#]]);
}

// Slots that an account created in an earlier transaction, or by an isolated call that switched
// forks, never wrote read as zero on a fork rather than as the fork's storage at its address.
#[forgetest]
async fn fork_created_account_unwritten_storage(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test()).await;
    // The test contract and the contracts it creates: at nonce 1 in `setUp`, and at nonce 2, or 3
    // when the switching call is an isolated transaction.
    let test = address!("0x7FA9385bE102ac3EAc297483Dd6233D62b3e1496");
    for account in [test, test.create(1), test.create(2), test.create(3)] {
        api.anvil_set_storage_at(account, U256::from(100), B256::with_last_byte(1)).await.unwrap();
    }
    api.anvil_mine(Some(U256::ONE), None).await.unwrap();

    prj.add_test(
        "CreatedStorage.t.sol",
        &r#"
interface Vm {
    function createFork(string calldata url) external returns (uint256);
    function selectFork(uint256 forkId) external;
    function makePersistent(address account) external;
}

contract Store {
    uint256 public written = 1;

    function get() external view returns (uint256 value) {
        assembly {
            value := sload(100)
        }
    }
}

contract CreatedStorageForkTest is Store {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    Store created;
    uint256 fork;

    function setUp() public {
        created = new Store();
        vm.makePersistent(address(created));
        fork = vm.createFork("<url>");
    }

    function selectAndCreate() external returns (Store) {
        vm.selectFork(fork);
        return new Store();
    }

    function poke() external {}

    function testForkCreatedInEarlierTransaction() public {
        vm.selectFork(fork);
        require(created.get() == 0, "created in setUp");
        require(created.written() == 1, "written in setUp");
        require(this.get() == 0, "test contract");
    }

    function testForkCreatedInSwitchingCall() public {
        Store store = this.selectAndCreate();
        require(store.get() == 0, "created in a switching call");
        require(store.written() == 1, "written in a switching call");
        this.poke();
        require(store.written() == 1, "written after a later call");
    }
}
"#
        .replace("<url>", &handle.http_endpoint()),
    );

    let output = str![[r#"
...
Ran 2 tests for test/CreatedStorage.t.sol:CreatedStorageForkTest
[PASS] testForkCreatedInEarlierTransaction() ([GAS])
[PASS] testForkCreatedInSwitchingCall() ([GAS])
Suite result: ok. 2 passed; 0 failed; 0 skipped; [ELAPSED]

Ran 1 test suite [ELAPSED]: 2 tests passed, 0 failed, 0 skipped (2 total tests)

"#]];
    cmd.args(["test"]).assert_success().stdout_eq(output.clone());
    cmd.forge_fuse().args(["test", "--no-isolate"]).assert_success().stdout_eq(output);
}

// A creation that `vm.transact` replays on the active fork discards the storage at its address
// only until the call that replayed it reverts.
#[forgetest]
async fn fork_transact_reverted_creation_keeps_storage(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();
    // The fork holds storage at the address the creation writes to, with a slot for each replay
    // to read only after the creation.
    let created = from.create(0);
    api.anvil_set_balance(created, U256::ONE).await.unwrap();
    api.anvil_set_storage_at(created, U256::from(1), B256::with_last_byte(5)).await.unwrap();
    api.anvil_set_storage_at(created, U256::from(2), B256::with_last_byte(6)).await.unwrap();
    api.anvil_set_storage_at(created, U256::from(3), B256::with_last_byte(8)).await.unwrap();
    api.anvil_mine(Some(U256::ONE), None).await.unwrap();
    // Init code that stores 1 at slot 1 and deploys an empty contract.
    let tx_hash: B256 = provider
        .raw_request(
            "eth_sendTransaction".into(),
            (serde_json::json!({ "from": from, "data": "0x600160015500" }),),
        )
        .await
        .unwrap();
    api.anvil_mine(Some(U256::ONE), None).await.unwrap();
    let receipt = provider.get_transaction_receipt(tx_hash).await.unwrap().unwrap();
    assert_eq!(receipt.contract_address, Some(created));

    prj.add_test(
        "TransactCreation.t.sol",
        &r#"
interface Vm {
    function createSelectFork(string calldata url, bytes32 txHash) external returns (uint256);
    function transact(bytes32 txHash) external;
    function store(address target, bytes32 slot, bytes32 value) external;
    function load(address target, bytes32 slot) external view returns (bytes32);
    function etch(address target, bytes calldata code) external;
}

contract TransactCreationForkTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    address constant CREATED = <created>;

    function replayAndRevert(bytes32 unloaded) external {
        vm.transact(<tx>);
        require(vm.load(CREATED, bytes32(0)) == 0, "replayed creation");
        require(vm.load(CREATED, bytes32(uint256(1))) == bytes32(uint256(1)), "replayed write");
        require(vm.load(CREATED, unloaded) == 0, "replayed unloaded slot");
        revert("rolled back");
    }

    function testForkTransactRevertedCreation() public {
        vm.createSelectFork("<url>", <tx>);
        vm.store(CREATED, bytes32(0), bytes32(uint256(7)));
        try this.replayAndRevert(bytes32(uint256(2))) {} catch Error(string memory reason) {
            require(keccak256(bytes(reason)) == keccak256("rolled back"), reason);
        }
        require(CREATED.code.length == 0, "rolled back creation");
        require(vm.load(CREATED, bytes32(0)) == bytes32(uint256(7)), "seeded");
        require(vm.load(CREATED, bytes32(uint256(1))) == bytes32(uint256(5)), "fork storage");
        require(vm.load(CREATED, bytes32(uint256(2))) == bytes32(uint256(6)), "slot read in replay");
        // Clearing that slot costs a clean slot's SSTORE, so its original is its fork value.
        vm.etch(CREATED, hex"5a5f6002555a90035f5260205ff3");
        (, bytes memory used) = CREATED.call("");
        require(abi.decode(used, (uint256)) >= 2900, "original of slot read in replay");
        vm.etch(CREATED, "");
        // A slot loaded before another replay keeps its value after the replay reverts.
        vm.store(CREATED, bytes32(uint256(2)), 0);
        try this.replayAndRevert(bytes32(uint256(3))) {} catch Error(string memory reason) {
            require(keccak256(bytes(reason)) == keccak256("rolled back"), reason);
        }
        require(vm.load(CREATED, bytes32(uint256(2))) == 0, "slot stored before replay");
    }
}
"#
        .replace("<url>", &handle.http_endpoint())
        .replace("<tx>", &tx_hash.to_string())
        .replace("<created>", &created.to_checksum(None)),
    );

    let output = str![[r#"
...
[PASS] testForkTransactRevertedCreation() ([GAS])
...
"#]];
    cmd.args(["test"]).assert_success().stdout_eq(output.clone());
    cmd.forge_fuse().args(["test", "--no-isolate"]).assert_success().stdout_eq(output);
}

// Under EIP-8037 a gas limit above the EIP-7825 cap is divided into regular gas and the state gas
// reservoir, so `vm.transact` and the transactions a fork at a transaction replays keep the cap.
#[forgetest]
async fn fork_replay_keeps_state_gas_reservoir(prj: _, cmd: _) {
    let (api, handle) = spawn(
        NodeConfig::test()
            .with_hardfork(Some(EthereumHardfork::Amsterdam.into()))
            .with_no_mining(true),
    )
    .await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();
    // Stores 1 at slot 0 unless the regular gas left is over 2^24, the EIP-7825 cap.
    let probe = Address::with_last_byte(0xaa);
    api.anvil_set_code(probe, bytes!("0x63010000005a11600f5760015f55005b5f5ffd")).await.unwrap();
    api.anvil_mine(Some(U256::ONE), None).await.unwrap();
    let send = async |tx: serde_json::Value| -> B256 {
        provider.raw_request("eth_sendTransaction".into(), (tx,)).await.unwrap()
    };
    let stored = send(serde_json::json!({ "from": from, "to": probe, "gas": "0x18cba80" })).await;
    let next = send(serde_json::json!({ "from": from, "to": from })).await;
    api.anvil_mine(Some(U256::ONE), None).await.unwrap();
    let receipt = provider.get_transaction_receipt(stored).await.unwrap().unwrap();
    let block = receipt.block_number.unwrap();
    assert_eq!(provider.get_storage_at(probe, U256::ZERO).await.unwrap(), U256::ONE);

    prj.add_test(
        "ReplayReservoir.t.sol",
        &r#"
interface Vm {
    function createSelectFork(string calldata url, uint256 blockNumber) external returns (uint256);
    function createSelectFork(string calldata url, bytes32 txHash) external returns (uint256);
    function transact(bytes32 txHash) external;
    function load(address target, bytes32 slot) external view returns (bytes32);
}

contract ReplayReservoirTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    address constant PROBE = <probe>;

    function testTransact() public {
        vm.createSelectFork("<url>", <parent>);
        vm.transact(<stored>);
        require(vm.load(PROBE, 0) == bytes32(uint256(1)), "reverted");
    }

    function testForkAtLaterTransaction() public {
        vm.createSelectFork("<url>", bytes32(<next>));
        require(vm.load(PROBE, 0) == bytes32(uint256(1)), "reverted");
    }
}
"#
        .replace("<url>", &handle.http_endpoint())
        .replace("<probe>", &probe.to_checksum(None))
        .replace("<parent>", &(block - 1).to_string())
        .replace("<stored>", &stored.to_string())
        .replace("<next>", &next.to_string()),
    );

    prj.update_config(|config| config.hardfork = Some(EthereumHardfork::Amsterdam.into()));
    let output = str![[r#"
...
[PASS] testForkAtLaterTransaction() ([GAS])
[PASS] testTransact() ([GAS])
...
"#]];
    cmd.args(["test"]).assert_success().stdout_eq(output.clone());
    cmd.forge_fuse().args(["test", "--no-isolate"]).assert_success().stdout_eq(output);
}

// An account created on one fork does not make the account at its address on another fork a
// created one, whose storage a later call or a roll of that fork would discard, even once it is
// persistent or carried back to the first fork.
#[forgetest]
async fn fork_created_account_other_fork(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test()).await;
    // The account has code and storage on the latest block but not on the first one. State
    // changes apply to the latest block, so they follow a second one.
    let deployer = address!("0x1000000000000000000000000000000000000001");
    let created = deployer.create(0);
    api.anvil_mine(Some(U256::from(2)), None).await.unwrap();
    api.anvil_set_code(created, Bytes::from_static(&[0x00])).await.unwrap();
    api.anvil_set_storage_at(created, U256::ZERO, B256::with_last_byte(7)).await.unwrap();
    api.anvil_mine(Some(U256::ONE), None).await.unwrap();

    prj.add_test(
        "OtherForkCreation.t.sol",
        &r#"
interface Vm {
    function createSelectFork(string calldata url, uint256 blockNumber) external returns (uint256);
    function createSelectFork(string calldata url) external returns (uint256);
    function prank(address sender) external;
    function rollFork(uint256 blockNumber) external;
    function makePersistent(address account) external;
    function selectFork(uint256 forkId) external;
    function load(address target, bytes32 slot) external view returns (bytes32);
}

contract Empty {}

contract OtherForkCreationForkTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    address constant DEPLOYER = <deployer>;
    address constant CREATED = <created>;

    function createOnFirstBlock() internal returns (uint256 forkId) {
        forkId = vm.createSelectFork("<url>", 1);
        vm.prank(DEPLOYER);
        require(address(new Empty()) == CREATED, "created address");
    }

    function selectLatest() external {
        vm.createSelectFork("<url>");
    }

    function poke() external {}

    function testForkCreatedOnOtherForkKeepsStorage() public {
        createOnFirstBlock();
        vm.createSelectFork("<url>");
        require(vm.load(CREATED, bytes32(0)) == bytes32(uint256(7)), "before call");
        this.poke();
        require(vm.load(CREATED, bytes32(0)) == bytes32(uint256(7)), "after call");
    }

    function testForkCreatedOnOtherForkKeepsStorageAcrossRoll() public {
        createOnFirstBlock();
        this.selectLatest();
        vm.rollFork(block.number);
        require(vm.load(CREATED, bytes32(0)) == bytes32(uint256(7)), "after roll");
    }

    function testForkCreatedOnOtherForkKeepsStorageWhenPersistent() public {
        createOnFirstBlock();
        vm.createSelectFork("<url>");
        vm.makePersistent(CREATED);
        this.poke();
        require(vm.load(CREATED, bytes32(0)) == bytes32(uint256(7)), "after call");
    }

    function testForkCreatedOnOtherForkKeepsStorageWhenCarriedBack() public {
        uint256 first = createOnFirstBlock();
        vm.createSelectFork("<url>");
        require(vm.load(CREATED, bytes32(0)) == bytes32(uint256(7)), "before carry");
        vm.makePersistent(CREATED);
        vm.selectFork(first);
        require(vm.load(CREATED, bytes32(0)) == bytes32(uint256(7)), "carried back");
        this.poke();
        require(vm.load(CREATED, bytes32(0)) == bytes32(uint256(7)), "after call");
    }
}
"#
        .replace("<url>", &handle.http_endpoint())
        .replace("<deployer>", &deployer.to_checksum(None))
        .replace("<created>", &created.to_checksum(None)),
    );

    let output = str![[r#"
...
[PASS] testForkCreatedOnOtherForkKeepsStorage() ([GAS])
[PASS] testForkCreatedOnOtherForkKeepsStorageAcrossRoll() ([GAS])
[PASS] testForkCreatedOnOtherForkKeepsStorageWhenCarriedBack() ([GAS])
[PASS] testForkCreatedOnOtherForkKeepsStorageWhenPersistent() ([GAS])
...
"#]];
    cmd.args(["test"]).assert_success().stdout_eq(output.clone());
    cmd.forge_fuse().args(["test", "--no-isolate"]).assert_success().stdout_eq(output);
}

// An account the running transaction created on a fork stays created after a frame that selected
// that fork reverts, so that EIP-6780 SELFDESTRUCT in a later isolated call still deletes it.
// Without isolation the running state itself loses the mark with the revert, so only isolated
// calls are checked.
#[forgetest]
async fn fork_created_account_reverted_switch(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    prj.add_test(
        "RevertedSwitch.t.sol",
        &r#"
interface Vm {
    function createSelectFork(string calldata url) external returns (uint256);
    function selectFork(uint256 forkId) external;
    function deal(address account, uint256 balance) external;
}

contract Bomb {
    function boom() external {
        selfdestruct(payable(address(this)));
    }
}

contract RevertedSwitchForkTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function selectAndRevert(uint256 forkId) external {
        vm.selectFork(forkId);
        revert();
    }

    function testForkCreatedAccountSelfDestructsAfterRevertedSwitch() public {
        uint256 first = vm.createSelectFork("<url>");
        Bomb bomb = new Bomb();
        vm.deal(address(bomb), 42);
        vm.createSelectFork("<url>");
        (bool ok,) = address(this).delegatecall(abi.encodeCall(this.selectAndRevert, (first)));
        require(!ok, "reverted");
        bomb.boom();
        require(address(bomb).balance == 0, "destroyed");
    }
}
"#
        .replace("<url>", &handle.http_endpoint()),
    );

    cmd.args(["test"]).assert_success().stdout_eq(str![[r#"
...
[PASS] testForkCreatedAccountSelfDestructsAfterRevertedSwitch() ([GAS])
...
"#]]);
}

// An account counts as created, which EIP-6780 SELFDESTRUCT deletes, only while the account the
// running transaction holds on a fork is the one it created there, however isolated calls switch
// forks, restore snapshots or carry persistent accounts around it.
#[forgetest]
async fn fork_created_account_lifecycle(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test()).await;
    // The account self-destructs to itself with 42 wei and has storage on the latest block, and
    // does not exist on the first one. State changes apply to the latest block, so they follow a
    // second one.
    let deployer = address!("0x1000000000000000000000000000000000000001");
    let created = deployer.create(0);
    api.anvil_mine(Some(U256::from(2)), None).await.unwrap();
    api.anvil_set_code(created, Bytes::from_static(&[0x30, 0xff])).await.unwrap();
    api.anvil_set_balance(created, U256::from(42)).await.unwrap();
    api.anvil_set_storage_at(created, U256::ZERO, B256::with_last_byte(7)).await.unwrap();
    api.anvil_mine(Some(U256::ONE), None).await.unwrap();

    prj.add_test(
        "CreatedLifecycle.t.sol",
        &r#"
interface Vm {
    function createFork(string calldata url, uint256 blockNumber) external returns (uint256);
    function createFork(string calldata url) external returns (uint256);
    function createSelectFork(string calldata url, uint256 blockNumber) external returns (uint256);
    function createSelectFork(string calldata url) external returns (uint256);
    function selectFork(uint256 forkId) external;
    function rollFork(uint256 blockNumber) external;
    function makePersistent(address account) external;
    function revokePersistent(address account) external;
    function prank(address sender) external;
    function deal(address account, uint256 balance) external;
    function snapshotState() external returns (uint256);
    function revertToState(uint256 snapshotId) external returns (bool);
    function load(address target, bytes32 slot) external view returns (bytes32);
}

contract Bomb {
    fallback() external payable {
        selfdestruct(payable(address(this)));
    }
}

contract CreatedLifecycleForkTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    address constant DEPLOYER = <deployer>;
    address constant CREATED = <created>;

    function deploy() internal {
        vm.prank(DEPLOYER);
        require(address(new Bomb()) == CREATED, "created address");
    }

    function boom() internal {
        (bool ok,) = CREATED.call("");
        require(ok, "boom");
    }

    function select(uint256 forkId) external {
        vm.selectFork(forkId);
    }

    function carryBack(uint256 first, uint256 second) external {
        vm.selectFork(second);
        require(CREATED.balance == 42, "before carry");
        vm.makePersistent(CREATED);
        vm.selectFork(first);
    }

    function restore(uint256 snapshotId) external {
        require(vm.revertToState(snapshotId), "restored");
    }

    function deployAndLeave(uint256 forkId) external {
        deploy();
        vm.deal(CREATED, 42);
        vm.selectFork(forkId);
    }

    function testForkCarriedBackAccountIsNotCreated() public {
        uint256 first = vm.createSelectFork("<url>", 1);
        deploy();
        uint256 second = vm.createFork("<url>");
        this.carryBack(first, second);
        require(CREATED.code.length == 2 && CREATED.balance == 42, "carried back");
        boom();
        require(CREATED.balance == 42, "kept balance");
    }

    function testForkRevokedCarriedBackAccountIsNotCreated() public {
        uint256 first = vm.createSelectFork("<url>", 1);
        deploy();
        uint256 second = vm.createSelectFork("<url>");
        require(CREATED.balance == 42, "before carry");
        vm.makePersistent(CREATED);
        vm.selectFork(first);
        require(CREATED.code.length == 2 && CREATED.balance == 42, "carried back");
        vm.revokePersistent(CREATED);
        vm.selectFork(second);
        this.select(first);
        boom();
        require(CREATED.balance == 42, "kept balance");
    }

    function testForkSnapshotBeforeCreationKeepsStorage() public {
        vm.createSelectFork("<url>");
        uint256 snapshotId = vm.snapshotState();
        vm.rollFork(1);
        deploy();
        this.restore(snapshotId);
        vm.rollFork(3);
        require(vm.load(CREATED, bytes32(0)) == bytes32(uint256(7)), "after roll");
    }

    function testForkCreatedOnLeftForkIsCreated() public {
        uint256 first = vm.createSelectFork("<url>", 1);
        uint256 second = vm.createFork("<url>", 1);
        this.deployAndLeave(second);
        vm.selectFork(first);
        require(CREATED.code.length > 0 && CREATED.balance == 42, "deployed");
        boom();
        require(CREATED.balance == 0, "destroyed");
    }
}
"#
        .replace("<url>", &handle.http_endpoint())
        .replace("<deployer>", &deployer.to_checksum(None))
        .replace("<created>", &created.to_checksum(None)),
    );

    let output = str![[r#"
...
[PASS] testForkCarriedBackAccountIsNotCreated() ([GAS])
[PASS] testForkCreatedOnLeftForkIsCreated() ([GAS])
[PASS] testForkRevokedCarriedBackAccountIsNotCreated() ([GAS])
[PASS] testForkSnapshotBeforeCreationKeepsStorage() ([GAS])
...
"#]];
    cmd.args(["test"]).assert_success().stdout_eq(output.clone());
    cmd.forge_fuse().args(["test", "--no-isolate"]).assert_success().stdout_eq(output);
}

// An account the previous transaction created on a fork is not created in the next one, even when
// the next one creates an account at its address on another fork or restores a snapshot the
// previous one took.
#[forgetest]
async fn fork_created_account_previous_transaction(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test()).await;
    api.anvil_mine(Some(U256::ONE), None).await.unwrap();
    let deployer = address!("0x1000000000000000000000000000000000000001");
    prj.add_test(
        "PreviousCreation.t.sol",
        &r#"
interface Vm {
    function createSelectFork(string calldata url, uint256 blockNumber) external returns (uint256);
    function selectFork(uint256 forkId) external;
    function prank(address sender) external;
    function deal(address account, uint256 balance) external;
    function snapshotState() external returns (uint256);
    function revertToState(uint256 snapshotId) external returns (bool);
    function rollFork(uint256 blockNumber) external;
}

contract Bomb {
    fallback() external payable {
        selfdestruct(payable(address(this)));
    }
}

contract PreviousCreationForkTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    address constant DEPLOYER = <deployer>;
    address constant CREATED = <created>;
    uint256 first;
    uint256 onFirst;
    uint256 onSecond;
    uint256 switchedBack;

    function deploy() internal {
        vm.prank(DEPLOYER);
        require(address(new Bomb()) == CREATED, "created address");
    }

    function setUp() public {
        first = vm.createSelectFork("<url>", 1);
        deploy();
        vm.deal(CREATED, 42);
        onFirst = vm.snapshotState();
        uint256 second = vm.createSelectFork("<url>", 1);
        onSecond = vm.snapshotState();
        vm.selectFork(first);
        switchedBack = vm.snapshotState();
        vm.selectFork(second);
    }

    function boom() internal {
        (bool ok,) = CREATED.call("");
        require(ok, "boom");
        require(CREATED.balance == 42, "kept balance");
    }

    function testForkCreatedInSetUpIsNotCreated() public {
        deploy();
        vm.selectFork(first);
        boom();
    }

    function testForkCreatedInSetUpIsNotCreatedAfterRevert() public {
        require(vm.revertToState(onFirst), "reverted");
        boom();
    }

    function testForkCreatedInSetUpIsNotCreatedAfterRevertAndSwitch() public {
        require(vm.revertToState(onSecond), "reverted");
        vm.selectFork(first);
        boom();
    }

    function testForkCreatedInSetUpIsNotCreatedAfterSwitchBackRevertAndRoll() public {
        require(vm.revertToState(switchedBack), "reverted");
        vm.rollFork(block.number);
        boom();
    }
}
"#
        .replace("<url>", &handle.http_endpoint())
        .replace("<deployer>", &deployer.to_checksum(None))
        .replace("<created>", &deployer.create(0).to_checksum(None)),
    );

    let output = str![[r#"
...
[PASS] testForkCreatedInSetUpIsNotCreated() ([GAS])
[PASS] testForkCreatedInSetUpIsNotCreatedAfterRevert() ([GAS])
[PASS] testForkCreatedInSetUpIsNotCreatedAfterRevertAndSwitch() ([GAS])
[PASS] testForkCreatedInSetUpIsNotCreatedAfterSwitchBackRevertAndRoll() ([GAS])
...
"#]];
    cmd.args(["test"]).assert_success().stdout_eq(output.clone());
    cmd.forge_fuse().args(["test", "--no-isolate"]).assert_success().stdout_eq(output);
}

// What the test loaded stays loaded across an isolated call that switches or rolls forks.
#[forgetest]
async fn fork_copy_storage_isolated_call(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let forked = Address::with_last_byte(0xF0);
    api.anvil_set_code(forked, Bytes::from_static(&[0x00])).await.unwrap();
    api.anvil_set_storage_at(forked, U256::ZERO, B256::with_last_byte(7)).await.unwrap();
    api.anvil_mine(Some(U256::from(2)), None).await.unwrap();

    prj.add_test(
        "IsolatedCopy.t.sol",
        &r#"
interface Vm {
    function createFork(string calldata url) external returns (uint256);
    function selectFork(uint256 forkId) external;
    function rollFork(uint256 blockNumber) external;
    function makePersistent(address account) external;
    function snapshotState() external returns (uint256);
    function revertToState(uint256 snapshotId) external returns (bool);
    function copyStorage(address from, address to) external;
    function load(address target, bytes32 slot) external view returns (bytes32);
}

contract Value {
    uint256 value = 5;

    function set(uint256 newValue) external {
        value = newValue;
    }
}

contract IsolatedCopyTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    Value constant FORKED = Value(<forked>);
    uint256 first;
    uint256 second;
    uint256 afterSetUp;
    Value source;
    Value target;

    function setUp() public {
        first = vm.createFork("<url>");
        second = vm.createFork("<url>");
        vm.selectFork(first);
        source = new Value();
        target = new Value();
        vm.makePersistent(address(target));
        loadForked();
        afterSetUp = this.snapshot();
    }

    function snapshot() external returns (uint256) {
        return vm.snapshotState();
    }

    function loadForked() internal view {
        require(vm.load(address(FORKED), 0) == bytes32(uint256(7)), "not loaded");
    }

    function copy() public {
        vm.copyStorage(address(source), address(target));
    }

    function switchForks() public {
        vm.selectFork(second);
        vm.selectFork(first);
    }

    function switchForksAndCopy() external {
        switchForks();
        copy();
    }

    function copyOnOtherFork() external {
        vm.selectFork(second);
        copy();
    }

    function rollAndCopy() external {
        vm.rollFork(1);
        copy();
    }

    function restoreAndCopy() external {
        uint256 snapshot = vm.snapshotState();
        source.set(9);
        vm.revertToState(snapshot);
        copy();
    }

    modifier copies() {
        source.set(7);
        _;
        require(vm.load(address(target), 0) == bytes32(uint256(7)), "not copied");
    }

    function testCopyAfterSwitch() public copies {
        this.switchForks();
        copy();
    }

    function testSwitchAndCopy() public copies {
        this.switchForksAndCopy();
    }

    function testCopyPersistentOnOtherFork() public copies {
        vm.makePersistent(address(source));
        this.copyOnOtherFork();
    }

    function testRollAndCopyPersistent() public copies {
        vm.makePersistent(address(source));
        this.rollAndCopy();
    }

    modifier copiesNothing() {
        source = FORKED;
        _;
        require(vm.load(address(target), 0) == bytes32(uint256(5)), "copied");
    }

    // The slot was only loaded before the roll.
    function testRollAndCopyForked() public copiesNothing {
        loadForked();
        this.rollAndCopy();
    }

    // The slot was only loaded in `setUp`.
    function testRestoreSetUpAndCopy() public copiesNothing {
        vm.revertToState(afterSetUp);
        source = FORKED;
        copy();
    }

    function testRestoreAndCopy() public copies {
        this.restoreAndCopy();
    }

    function balanceCost(address account) internal view returns (uint256 cost) {
        assembly {
            cost := gas()
            let value := balance(account) // solc removes a popped read
            cost := sub(cost, gas())
        }
    }

    function rollTwice() external {
        vm.rollFork(1);
        uint256 cost = balanceCost(address(0xBEEF));
        vm.rollFork(2);
        require(balanceCost(address(0xCAFE)) == cost, "warmed by the second roll");
    }

    // An isolated call pays for what only the test accessed, also after several rolls.
    function testRollTwice() public {
        balanceCost(address(0xBEEF));
        balanceCost(address(0xCAFE));
        this.rollTwice();
    }

    function accessAndRevert() external view {
        balanceCost(address(0xBEEF));
        revert();
    }

    function testRollKeepsColdAccount() public {
        try this.accessAndRevert() {} catch {}
        vm.rollFork(1);
        require(balanceCost(address(0xBEEF)) == balanceCost(address(0xCAFE)), "warmed by the roll");
    }
}
"#
        .replace("<forked>", &forked.to_checksum(None))
        .replace("<url>", &handle.http_endpoint()),
    );

    let output = str![[r#"
...
[PASS] testCopyAfterSwitch() ([GAS])
[PASS] testCopyPersistentOnOtherFork() ([GAS])
[PASS] testRestoreAndCopy() ([GAS])
[PASS] testRestoreSetUpAndCopy() ([GAS])
[PASS] testRollAndCopyForked() ([GAS])
[PASS] testRollAndCopyPersistent() ([GAS])
[PASS] testRollKeepsColdAccount() ([GAS])
[PASS] testRollTwice() ([GAS])
[PASS] testSwitchAndCopy() ([GAS])
...
"#]];
    cmd.args(["test"]).assert_success().stdout_eq(output.clone());
    cmd.forge_fuse().args(["test", "--no-isolate"]).assert_success().stdout_eq(output);
}

// Raw trace data in JSON output applies the same cheatcode redaction as decoded traces.
#[forgetest]
fn test_json_redacts_raw_cheatcode_secrets(prj: _, cmd: _) {
    prj.add_test(
        "Secret.t.sol",
        r#"
interface Vm {
    function deriveKey(string calldata mnemonic, uint32 index) external pure returns (uint256);
    function addr(uint256 privateKey) external pure returns (address);
}

contract SecretTest {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function testSecret() public pure {
        uint256 pk =
            vm.deriveKey("test test test test test test test test test test test junk", 0);
        require(vm.addr(pk) == 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266);
    }
}
   "#,
    );

    let output: serde_json::Value = serde_json::from_slice(
        &cmd.args(["test", "-vvv", "--json"]).assert_success().get_output().stdout,
    )
    .unwrap();
    let traces = output["test/Secret.t.sol:SecretTest"]["test_results"]["testSecret()"]["traces"]
        .as_array()
        .unwrap();
    let execution = traces.iter().find(|trace| trace[0] == "Execution").unwrap();
    let vm_calls = execution[1]["arena"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| &node["trace"])
        .filter(|trace| trace["address"] == "0x7109709ecfa91a80626ff3989d68f67f5b1dd12d")
        .map(|trace| serde_json::json!({ "data": trace["data"], "output": trace["output"] }))
        .collect::<Vec<_>>();
    assert_data_eq!(
        serde_json::to_string(&vm_calls).unwrap().is_json(),
        str![[r#"
[
  { "data": "0x6229498b", "output": "0x" },
  {
    "data": "0xffa18649",
    "output": "0x000000000000000000000000f39fd6e51aad88f6f4ce6ab8827279cfffb92266"
  }
]
"#]]
        .is_json(),
    );
}

#[forgetest]
fn verbosity_cheatcode_reflects_cli_flags(prj: _, cmd: _) {
    prj.add_test(
        "Verbosity.t.sol",
        r#"
        interface Vm { function verbosity() external view returns (uint8); }
        contract VerbosityTest {
            Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
            function testDefault() public view { require(vm.verbosity() == 0); }
            function testVerbose() public view { require(vm.verbosity() == 3); }
        }
    "#,
    );
    cmd.args(["test", "--match-test", "testDefault"]).assert_success();
    cmd.forge_fuse().args(["test", "-vvv", "--match-test", "testVerbose"]).assert_success();
}

#[forgetest]
fn verbosity_cheatcode_reflects_project_config(prj: _, cmd: _) {
    prj.update_config(|config| config.verbosity = 2);
    prj.add_test(
        "Verbosity.t.sol",
        r#"
        interface Vm { function verbosity() external view returns (uint8); }
        contract VerbosityTest {
            Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
            function testConfigured() public view { require(vm.verbosity() == 2); }
        }
    "#,
    );
    cmd.arg("test").assert_success();
}

#[forgetest]
fn verbosity_cheatcode_reflects_environment_variable(prj: _, cmd: _) {
    prj.add_test(
        "Verbosity.t.sol",
        r#"
        interface Vm { function verbosity() external view returns (uint8); }
        contract VerbosityTest {
            Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
            function testConfigured() public view { require(vm.verbosity() == 2); }
        }
    "#,
    );
    cmd.env("FOUNDRY_VERBOSITY", "2");
    cmd.arg("test").assert_success();
}

#[forgetest]
fn verbosity_cheatcode_ignores_gas_report_bump(prj: _, cmd: _) {
    prj.add_test(
        "Verbosity.t.sol",
        r#"
        interface Vm { function verbosity() external view returns (uint8); }
        contract VerbosityTest {
            Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
            function testGasReportDefault() public view { require(vm.verbosity() == 0); }
            function testGasReportVerbose() public view { require(vm.verbosity() == 2); }
        }
    "#,
    );
    cmd.args(["test", "--gas-report", "--mt", "testGasReportDefault"]).assert_success();
    cmd.forge_fuse()
        .args(["test", "--gas-report", "-vv", "--mt", "testGasReportVerbose"])
        .assert_success();
}

// Forking a Tempo chain inside a non-Tempo run warns once; a non-Tempo fork does not.
#[forgetest]
async fn tempo_fork_without_tempo_mode_warns(prj: _, cmd: _) {
    let (_tempo_api, tempo_handle) = spawn(NodeConfig::test_tempo()).await;
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let tempo = tempo_handle.http_endpoint();
    let eth = handle.http_endpoint();
    let celo_config = NodeConfig::test().with_chain_id(Some(42_220u64));
    let (_celo_api, celo_handle) =
        spawn(celo_config.with_networks(NetworkConfigs::with_celo())).await;
    let celo = celo_handle.http_endpoint();

    prj.add_test(
        "TempoFork.t.sol",
        &format!(
            r#"
interface Vm {{
    function createSelectFork(string calldata url) external returns (uint256 forkId);
}}

contract TempoForkTest {{
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function test_tempoFork() public {{
        vm.createSelectFork("{tempo}");
        vm.createSelectFork("{tempo}");
    }}
}}

contract EthForkTest {{
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function test_ethFork() public {{
        vm.createSelectFork("{eth}");
    }}

    // Celo runs on the Ethereum family, which has no `--network` selector of its own.
    function test_celoFork() public {{
        vm.createSelectFork("{celo}");
    }}
}}
"#
        ),
    );

    cmd.args(["test", "--mc", "EthForkTest"]).assert_success().stderr_eq(str![[""]]);

    cmd.forge_fuse().args(["test", "--mc", "TempoForkTest"]).assert_success().stderr_eq(str![[r#"
Warning: fork of chain [..] belongs to `tempo`, but the selected network is `ethereum`, so some `tempo` precompiles are unavailable. Set `network = "tempo"` in foundry.toml or pass `--network tempo`

"#]]);
}

// A local test that fails after calling a Tempo precompile without Tempo mode names the setting
// once per run; passing tests and an explicit network get no hint.
#[forgetest]
fn tempo_precompile_call_without_tempo_mode_warns(prj: _, cmd: _) {
    prj.add_test(
        "TempoPrecompile.t.sol",
        r#"
interface IERC20 {
    function balanceOf(address) external view returns (uint256);
}

contract TempoPrecompileTest {
    IERC20 constant PATH_USD = IERC20(0x20C0000000000000000000000000000000000000);

    function test_pathUsd() public view {
        PATH_USD.balanceOf(address(this));
    }

    function test_feeManager() public {
        (bool ok, bytes memory output) = address(0xfeEC000000000000000000000000000000000000).call(
            abi.encodeWithSignature("userTokens(address)", address(0))
        );
        require(ok && output.length == 32, "fee manager");
    }

    function test_plainFailure() public pure {
        revert("plain");
    }

    function test_passesAfterCall() public {
        address(PATH_USD).call(abi.encodeCall(IERC20.balanceOf, (address(this))));
    }
}
"#,
    );

    cmd.args(["test", "--mc", "TempoPrecompileTest"]).assert_failure().stderr_eq(str![[r#"
Warning: a failed test called Tempo precompile [..], but the selected network is `ethereum`, so it is unavailable. Set `network = "tempo"` in foundry.toml or pass `--network tempo`

"#]]);

    // A passing test that calls a Tempo precompile, or a failure that never calls one, is silent.
    cmd.forge_fuse()
        .args(["test", "--mt", "test_passesAfterCall|test_plainFailure"])
        .assert_failure()
        .stderr_eq(str![[""]]);

    // In Tempo mode the precompiles exist and the token call passes without a hint.
    cmd.forge_fuse()
        .args(["test", "--mt", "test_pathUsd", "--network", "tempo"])
        .assert_success()
        .stderr_eq(str![[""]]);

    // An explicit Ethereum network is the user's choice, so it gets no hint.
    prj.update_config(|config| config.networks = NetworkConfigs::with_ethereum());
    cmd.forge_fuse().args(["test", "--mt", "test_pathUsd"]).assert_failure().stderr_eq(str![[""]]);
}
