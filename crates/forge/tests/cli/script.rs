//! Contains various tests related to `forge script`.

use crate::{
    constants::TEMPLATE_CONTRACT,
    utils::{KillOnDrop, assert_debug_dump_identifies_contract, generate_large_runtime_contract},
};
use alloy_consensus::{SignableTransaction, Transaction as _, TxEip1559, TxEip7702, TxEnvelope};
use alloy_dyn_abi::DynSolValue;
use alloy_hardforks::EthereumHardfork;
use alloy_network::{
    Ethereum, ReceiptResponse, TransactionBuilder, TxSignerSync,
    eip2718::{Decodable2718, Encodable2718},
};
use alloy_primitives::{Address, B256, Bytes, TxKind, U256, address, b256, bytes, hex, keccak256};
use alloy_provider::{Provider, ProviderBuilder};
use alloy_rpc_types::{AccessList, AccessListItem, Authorization, TransactionRequest};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use anvil::{NodeConfig, spawn};
use axum::{Router, body::Bytes as BodyBytes, http::StatusCode, response::IntoResponse};
use evm2::interpreter::op as opcode;
use forge_script_sequence::ScriptSequence;
use foundry_common::tempo::lane_nonce;
use foundry_compilers::{PathStyle, artifacts::EvmVersion};
use foundry_evm::{constants::CALLER, hardfork::TempoHardfork};
use foundry_test_utils::{
    ScriptOutcome, ScriptTester,
    rpc::{
        self, next_http_archive_rpc_url, spawn_rpc_proxy_blocking_first_submission,
        spawn_rpc_proxy_mapping_method, spawn_rpc_proxy_recording_method,
        spawn_rpc_proxy_rejecting_method_after_when_enabled,
    },
    snapbox::IntoData,
    util::{OTHER_SOLC_VERSION, OutputExt, SOLC_VERSION, TestCommand, TestProject},
};
use regex::Regex;
use serde_json::Value;
use std::{
    collections::BTreeSet,
    env, fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tempo_alloy::{TempoNetwork, primitives::TempoTxEnvelope};

#[cfg(feature = "monad")]
use alloy_network::TransactionResponse as _;

#[cfg(unix)]
use rexpect::{Encoding, process::wait::WaitStatus, reader::Options, spawn_with_options};
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;

fn successful_broadcast_stdout() -> impl IntoData {
    str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Script ran successfully.

## Setting up 1 EVM.

==========================

Chain 31337

[ESTIMATED_MAX_FEE_PER_GAS]
[ESTIMATED_BASE_FEE_PER_GAS]
[ESTIMATED_PRIORITY_FEE_PER_GAS]

[ESTIMATED_TOTAL_GAS_USED]

[ESTIMATED_AMOUNT_REQUIRED]

==========================


==========================

ONCHAIN EXECUTION COMPLETE & SUCCESSFUL.

[SAVED_TRANSACTIONS]

[SAVED_SENSITIVE_VALUES]


"#]]
}

#[forgetest]
fn script_non_interactive_help_covers_confirmations(cmd: _) {
    cmd.args(["script", "--help"]).assert_success().stderr_eq(str![""]).stdout_eq(str![[r#"
...
      --non-interactive
          Skips script confirmation prompts, including no-code targets, oversized contracts and
          transactions above the chain's transaction gas limit
...
"#]]);
}

#[forgetest]
async fn script_no_code_target_without_terminal(prj: _, cmd: _) {
    prj.add_script(
        "NoCodeTarget.s.sol",
        r#"
interface Vm { function startBroadcast() external; }

contract NoCodeTarget {
    Vm constant VM = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function run() external {
        VM.startBroadcast();
        (bool success,) = address(0xBEEF).call("");
        require(success);
    }
}
"#,
    );

    let (_api, handle) = spawn(NodeConfig::test()).await;
    let sender = handle.dev_wallets().next().unwrap().address();
    let rpc = handle.http_endpoint();
    let args = [
        "script",
        "NoCodeTarget",
        "--rpc-url",
        rpc.as_str(),
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--broadcast",
    ];

    cmd.args(args).assert_failure().stderr_eq(str![[r#"
...
Warning: Script contains a transaction to 0x000000000000000000000000000000000000bEEF which does not contain any code.
Error: transaction to 0x000000000000000000000000000000000000bEEF has no code; pass --non-interactive to continue without confirmation

"#]]);
    assert_eq!(handle.http_provider().get_transaction_count(sender).await.unwrap(), 0);

    cmd.forge_fuse().args(args).arg("--non-interactive").assert_success();
    assert_eq!(handle.http_provider().get_transaction_count(sender).await.unwrap(), 1);
}

#[forgetest]
fn script_missing_file_names_path(cmd: _) {
    cmd.args(["script", "src/Missing.sol:Foo"]).assert_failure().stderr_eq(str![[r#"
Error: could not resolve `src/Missing.sol`

Context:
- [..] (os error 2)

"#]]);
}

#[forgetest]
fn script_slow_help_explains_presimulation(cmd: _) {
    cmd.args(["script", "--help"]).assert_success().stderr_eq(str![""]).stdout_eq(str![[r#"
...
      --slow
          Makes sure a transaction is sent, only after its previous one has been confirmed and
          succeeded.
[..]
          Transactions are prepared during local script execution, before broadcasting. This flag
          does not re-run the script or update transaction destinations and calldata derived from
          simulated return values.
[..]
          State changes or front-running can make those values stale, even with this flag.

...
"#]]);
}

fn latest_dry_run_sequence(root: &Path) -> ScriptSequence<Ethereum> {
    let path = foundry_common::fs::json_files(&root.join("broadcast"))
        .find(|path| path.ends_with("dry-run/run-latest.json"))
        .unwrap();
    foundry_common::fs::read_json_file(&path).unwrap()
}

#[forgetest]
async fn script_debug_dump_identifies_contracts_loaded_from_fork(prj: _, cmd: _) {
    prj.add_source(
        "ScriptForkDebugTarget.sol",
        r#"
contract ScriptForkDebugTarget {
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

    let create_output = cmd
        .forge_fuse()
        .args([
            "create",
            "./src/ScriptForkDebugTarget.sol:ScriptForkDebugTarget",
            "--rpc-url",
            rpc.as_str(),
            "--private-key",
            pk,
            "--broadcast",
            "--json",
        ])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let create_output: Value = serde_json::from_slice(&create_output).unwrap();
    let deployed = create_output["deployedTo"].as_str().unwrap().to_owned();

    prj.add_script(
        "DebugRemote.s.sol",
        &format!(
            r#"
interface IScriptForkDebugTarget {{
    function set(uint256 newValue) external;
    function value() external view returns (uint256);
}}

contract DebugRemote {{
    IScriptForkDebugTarget private target = IScriptForkDebugTarget({deployed});

    function setUp() public {{
        target.set(7);
        require(target.value() == 7, "setup value");
    }}

    function run() public {{
        target.set(19);
        require(target.value() == 19, "value");
    }}
}}
"#
        ),
    );

    let dump_path = prj.root().join("script_dump.json");
    cmd.forge_fuse().args([
        "script",
        "script/DebugRemote.s.sol:DebugRemote",
        "--fork-url",
        rpc.as_str(),
        "--debug",
        "--dump",
        dump_path.to_str().unwrap(),
    ]);
    cmd.assert_success();
    assert_debug_dump_identifies_contract(&dump_path, &deployed, "ScriptForkDebugTarget");
}

#[cfg(feature = "monad")]
#[forgetest]
async fn monad_simulation_advances_transaction_context(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let sender = handle.dev_wallets().next().unwrap().address();
    api.anvil_set_balance(sender, U256::from(12_000_000_000_000_000_000u128)).await.unwrap();
    // Payable runtime calls `dippedIntoReserve()` and reverts when it returns true.
    api.anvil_set_code(
        address!("0x000000000000000000000000000000000000bEEF"),
        bytes!("633a61584e5f5260205f6004601c5f6110015af1505f5115601e575f5ffd5b00"),
    )
    .await
    .unwrap();

    prj.add_script(
        "SequentialMonadContext.s.sol",
        r#"
interface Vm {
    function broadcast(uint256 privateKey) external;
    function deal(address account, uint256 newBalance) external;
}

contract SequentialMonadContextScript {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    uint256 constant FIRST_KEY = 0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80;
    uint256 constant SECOND_KEY = 0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d;
    uint256 constant THIRD_KEY = 0x5de4111afa1a4b94908f83103eb1f1706367c2e68ca870fc3fb9a804cdab365a;
    address constant FIRST = 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266;
    address payable constant RECIPIENT = payable(address(0xBEEF));

    function send(uint256 privateKey, uint256 value) internal {
        vm.broadcast(privateKey);
        (bool success,) = RECIPIENT.call{value: value}("");
        require(success, "sender dipped unexpectedly");
    }

    function run() external {
        // This only affects local script execution, not the separate on-chain simulation runner.
        vm.deal(FIRST, 100 ether);

        send(FIRST_KEY, 1 wei);
        send(SECOND_KEY, 1 wei);
        send(THIRD_KEY, 1 wei);
        send(FIRST_KEY, 3 ether);
    }
}
"#,
    );
    prj.update_config(|config| {
        config.hardfork = Some("monad:MonadNine".parse().unwrap());
    });

    let endpoint = handle.http_endpoint();
    let common = [
        "script",
        "SequentialMonadContextScript",
        "--rpc-url",
        endpoint.as_str(),
        "--network",
        "monad",
        "--non-interactive",
    ];

    // Batched simulation keeps all four transactions in one block. The final sender therefore
    // cannot dip into reserve after already appearing earlier in that block.
    cmd.forge_fuse().args(common).assert_failure();

    // Slow simulation places one transaction in each block. By the fourth transaction, the first
    // sender is outside Monad's parent/grandparent window and may dip again.
    cmd.forge_fuse().args(common).arg("--slow").assert_success();
}

#[cfg(feature = "monad")]
#[forgetest]
async fn monad_multi_rpc_sequence_uses_per_fork_decoder(prj: _, cmd: _) {
    let (monad_eight_api, monad_eight) =
        spawn(NodeConfig::test_monad().with_hardfork(Some("monad:MonadEight".parse().unwrap())))
            .await;
    let (monad_nine_api, monad_nine) =
        spawn(NodeConfig::test_monad().with_hardfork(Some("monad:MonadNine".parse().unwrap())))
            .await;
    monad_eight_api.mine_one().await.unwrap();
    monad_nine_api.mine_one().await.unwrap();
    let monad_eight_rpc = monad_eight.http_endpoint();
    let monad_nine_rpc = monad_nine.http_endpoint();

    let script = r#"
interface Vm {
    function createSelectFork(string calldata urlOrAlias) external returns (uint256 forkId);
    function startBroadcast() external;
    function stopBroadcast() external;
}

contract PerForkMetadataScript {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    address constant RESERVE_BALANCE = 0x0000000000000000000000000000000000001001;

    function recordReserveCall() internal {
        vm.startBroadcast();
        (bool success,) = RESERVE_BALANCE.call(abi.encodeWithSignature("dippedIntoReserve()"));
        require(success, "reserve call failed");
        vm.stopBroadcast();
    }

    function run() external {
        vm.createSelectFork("<MONAD_EIGHT_RPC>");
        recordReserveCall();

        vm.createSelectFork("<MONAD_NINE_RPC>");
        recordReserveCall();
    }
}
"#
    .replace("<MONAD_EIGHT_RPC>", &monad_eight_rpc)
    .replace("<MONAD_NINE_RPC>", &monad_nine_rpc);
    prj.add_script("PerForkMetadata.s.sol", &script);

    let common = [
        "script",
        "PerForkMetadataScript",
        "--rpc-url",
        monad_eight_rpc.as_str(),
        "--network",
        "monad",
        "--non-interactive",
    ];

    let assert_metadata = || {
        let run_latest = foundry_common::fs::json_files(&prj.root().join("broadcast"))
            .find(|path| path.to_string_lossy().contains("-latest") && path.ends_with("run.json"))
            .expect("No multi-RPC broadcast artifact");
        let sequence: Value = foundry_common::fs::read_json_file(&run_latest).unwrap();
        let deployments = sequence["deployments"].as_array().expect("multi-RPC deployments");
        assert_eq!(deployments.len(), 2);

        let monad_eight_tx = &deployments[0]["transactions"][0];
        assert!(monad_eight_tx["function"].is_null());
        assert!(monad_eight_tx["functionAbi"].is_null());
        assert!(monad_eight_tx["arguments"].is_null());

        let monad_nine_tx = &deployments[1]["transactions"][0];
        assert_eq!(monad_nine_tx["function"], "dippedIntoReserve()");
        assert_eq!(
            monad_nine_tx["functionAbi"],
            "function dippedIntoReserve() returns (bool dipped)"
        );
        assert_eq!(monad_nine_tx["arguments"], serde_json::json!([]));
    };

    cmd.forge_fuse().args(common).assert_success();
    assert_metadata();

    cmd.forge_fuse().args(common).arg("--skip-simulation").assert_success();
    assert_metadata();
}

// Tests that the `run` command works correctly
#[forgetest]
fn can_execute_script_command2(prj: _, cmd: _) {
    let script = prj.add_source(
        "Foo",
        r#"
contract Demo {
    event log_string(string);
    function run() external {
        emit log_string("script ran");
    }
}
   "#,
    );

    cmd.arg("script").arg(script).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Script ran successfully.
[GAS]

== Logs ==
  script ran

"#]]);
}

#[forgetest_init]
fn verbosity_five_shows_script_storage_changes(prj: _, cmd: _) {
    let script = prj.add_script(
        "StorageChanges",
        r#"
import "forge-std/Script.sol";

contract Counter {
    uint256 public number;

    function setNumber(uint256 newNumber) external {
        number = newNumber;
    }
}

contract StorageChanges is Script {
    Counter public counter = new Counter();

    function run() external {
        counter.setNumber(1);
    }
}
   "#,
    );

    let target = format!("{}:StorageChanges", script.display());
    cmd.args(["script", &target, "-vvvvv"]).assert_success().stdout_eq(str![[r#"
...
Traces:
  [..] StorageChanges::run()
    ├─ [..] Counter::setNumber(1)
    │   ├─  storage changes:
    │   │   @ 0: 0 → 1
    │   └─ ← [Stop]
    └─ ← [Stop]


Script ran successfully.
[GAS]

"#]]);
}

// Tests that the `run` command works correctly when path *and* script name is specified
#[forgetest]
fn can_execute_script_command_fqn(prj: _, cmd: _) {
    let script = prj.add_source(
        "Foo",
        r#"
contract Demo {
    event log_string(string);
    function run() external {
        emit log_string("script ran");
    }
}
   "#,
    );

    cmd.arg("script").arg(format!("{}:Demo", script.display())).assert_success().stdout_eq(str![[
        r#"
...
Script ran successfully.
[GAS]

== Logs ==
  script ran
...
"#
    ]]);
}

// Tests that the run command can run arbitrary functions
#[forgetest]
fn can_execute_script_command_with_sig(prj: _, cmd: _) {
    let script = prj.add_source(
        "Foo",
        r#"
contract Demo {
    event log_string(string);
    function myFunction() external {
        emit log_string("script ran");
    }
}
   "#,
    );

    cmd.arg("script").arg(script).arg("--sig").arg("myFunction()").assert_success().stdout_eq(
        str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Script ran successfully.
[GAS]

== Logs ==
  script ran

"#]],
    );
}

static FAILING_SCRIPT: &str = r#"
import "forge-std/Script.sol";

contract FailingScript is Script {
    function run() external {
        revert("failed");
    }
}
"#;

static OUT_OF_GAS_SCRIPT: &str = r#"
import "forge-std/Script.sol";

contract OutOfGasScript is Script {
    function run() external {
        uint256 i;
        while (true) {
            unchecked {
                ++i;
            }
        }
    }
}
"#;

static MULTI_DEPLOY_SCRIPT: &str = r#"
import "forge-std/Script.sol";

contract A { function ping() external pure returns (uint256) { return 1; } }
contract B { address public a; constructor(address _a) { a = _a; } }
contract C { bytes32 public tag; constructor(bytes32 _t) { tag = _t; } }

contract MultiDeploy is Script {
    function run() external {
        vm.startBroadcast();
        A a = new A();
        new B(address(a));
        new C(bytes32(uint256(0x1234)));
        vm.stopBroadcast();
    }
}
"#;

// Tests that execution throws upon encountering a revert in the script.
#[forgetest_init]
async fn assert_exit_code_error_on_failure_script(prj: _, cmd: _) {
    let script = prj.add_source("FailingScript", FAILING_SCRIPT);

    for json in [false, true] {
        cmd.forge_fuse().arg("script").arg(&script);
        if json {
            cmd.arg("--json");
        }

        cmd.assert_failure().stderr_eq(str![[r#"
Error: script failed: failed

"#]]);
    }
}

// Tests that script failures surface halt reasons for empty revert data.
#[forgetest_init]
async fn assert_exit_code_error_on_out_of_gas_script(prj: _, cmd: _) {
    let script = prj.add_source("OutOfGasScript", OUT_OF_GAS_SCRIPT);

    for json in [false, true] {
        // Use a small block gas limit so the infinite loop exhausts gas in milliseconds rather than
        // >25s at the default ~1B limit, which often exceeds the nextest slow-timeout window on CI.
        cmd.forge_fuse().arg("script").arg(&script).args(["--block-gas-limit", "1000000"]);
        if json {
            cmd.arg("--json");
        }

        cmd.assert_failure().stderr_eq(str![[r#"
Error: script failed: EvmError: OutOfGas

"#]]);
    }
}

// Tests that the manually specified gas limit is used when using the --unlocked option
#[forgetest_init]
async fn can_execute_script_command_with_manual_gas_limit_unlocked(prj: _, cmd: _) {
    let _handle = prepare_manual_gas_limit(&prj, &mut cmd, true).await;
    cmd.assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Traces:
  [..] DeployScript::run()
    ├─ [0] VM::startBroadcast()
    │   └─ ← [Return]
    ├─ [..] → new GasWaster@[..]
    │   └─ ← [Return] 415 bytes of code
    ├─ [..] GasWaster::wasteGas(200000 [2e5])
    │   └─ ← [Stop]
    └─ ← [Stop]


Script ran successfully.

## Setting up 1 EVM.
==========================
Simulated On-chain Traces:

  [..] → new GasWaster@[..]
    └─ ← [Return] 415 bytes of code

  [..] GasWaster::wasteGas(200000 [2e5])
    └─ ← [Stop]


==========================

Chain 1

[ESTIMATED_MAX_FEE_PER_GAS]
[ESTIMATED_BASE_FEE_PER_GAS]
[ESTIMATED_PRIORITY_FEE_PER_GAS]

[ESTIMATED_TOTAL_GAS_USED]

[ESTIMATED_AMOUNT_REQUIRED]

==========================


==========================

ONCHAIN EXECUTION COMPLETE & SUCCESSFUL.

[SAVED_TRANSACTIONS]

[SAVED_SENSITIVE_VALUES]


"#]]);
}

// Tests that the manually specified gas limit is used.
#[forgetest_init]
async fn can_execute_script_command_with_manual_gas_limit(prj: _, cmd: _) {
    let _handle = prepare_manual_gas_limit(&prj, &mut cmd, false).await;
    cmd.assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful with warnings:
Warning (2018): Function state mutability can be restricted to view
 [FILE]:7:5:
  |
7 |     function wasteGas(uint256 minGas) public {
  |     ^ (Relevant source part starts here and spans across multiple lines).

Traces:
  [..] DeployScript::run()
    ├─ [0] VM::startBroadcast()
    │   └─ ← [Return]
    ├─ [..] → new GasWaster@[..]
    │   └─ ← [Return] 415 bytes of code
    ├─ [..] GasWaster::wasteGas(200000 [2e5])
    │   └─ ← [Stop]
    └─ ← [Stop]


Script ran successfully.

## Setting up 1 EVM.
==========================
Simulated On-chain Traces:

  [..] → new GasWaster@[..]
    └─ ← [Return] 415 bytes of code

  [..] GasWaster::wasteGas(200000 [2e5])
    └─ ← [Stop]


==========================

Chain 1

[ESTIMATED_MAX_FEE_PER_GAS]
[ESTIMATED_BASE_FEE_PER_GAS]
[ESTIMATED_PRIORITY_FEE_PER_GAS]

[ESTIMATED_TOTAL_GAS_USED]

[ESTIMATED_AMOUNT_REQUIRED]

==========================


==========================

ONCHAIN EXECUTION COMPLETE & SUCCESSFUL.

[SAVED_TRANSACTIONS]

[SAVED_SENSITIVE_VALUES]


"#]]);
}

// Tests that the run command can run functions with arguments
#[forgetest]
fn can_execute_script_command_with_args(prj: _, cmd: _) {
    let script = prj.add_source(
        "Foo",
        r#"
contract Demo {
    event log_string(string);
    event log_uint(uint);
    function run(uint256 a, uint256 b) external {
        emit log_string("script ran");
        emit log_uint(a);
        emit log_uint(b);
    }
}
   "#,
    );

    cmd.arg("script")
        .arg(script)
        .arg("--sig")
        .arg("run(uint256,uint256)")
        .arg("1")
        .arg("2")
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Script ran successfully.
[GAS]

== Logs ==
  script ran
  1
  2

"#]]);
}

#[forgetest]
fn rejects_script_args_with_raw_calldata(prj: _, cmd: _) {
    prj.add_source(
        "Demo",
        "contract Demo { function run(uint256 amount) external pure { require(amount == 100); } }",
    );
    let calldata = "0xa444f5e90000000000000000000000000000000000000000000000000000000000000064";
    cmd.args(["script", "Demo", "--sig", calldata]).assert_success();
    cmd.arg("200").assert_failure().stderr_eq(str![[r#"
Error: Arguments cannot be used with raw calldata. Use a function signature to encode arguments, or provide the complete calldata without arguments.

"#]]);
}

// Tests that the run command can run functions with arguments without specifying the signature
// <https://github.com/foundry-rs/foundry/issues/11240>
#[forgetest]
fn can_execute_script_command_with_args_no_sig(prj: _, cmd: _) {
    let script = prj.add_source(
        "Foo",
        r#"
contract Demo {
    event log_string(string);
    event log_uint(uint);
    function run(uint256 a, uint256 b) external {
        emit log_string("script ran");
        emit log_uint(a);
        emit log_uint(b);
    }
}
   "#,
    );

    cmd.arg("script").arg(script).arg("1").arg("2").assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Script ran successfully.
[GAS]

== Logs ==
  script ran
  1
  2

"#]]);
}

// Tests that the run command can run functions with return values
#[forgetest]
fn can_execute_script_command_with_returned(prj: _, cmd: _) {
    let script = prj.add_source(
        "Foo",
        r#"
contract Demo {
    event log_string(string);
    function run() external returns (uint256 result, uint8) {
        emit log_string("script ran");
        return (255, 3);
    }
}"#,
    );

    cmd.arg("script").arg(script).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Script ran successfully.
[GAS]

== Return ==
result: uint256 255
1: uint8 3

== Logs ==
  script ran

"#]]);
}

#[forgetest_init]
async fn can_broadcast_script_skipping_simulation(prj: _, cmd: _) {
    // This example script would fail in on-chain simulation
    let deploy_script = prj.add_source(
        "DeployScript",
        r#"
import "forge-std/Script.sol";

contract HashChecker {
    bytes32 public lastHash;

    function update() public {
        bytes32 newHash = blockhash(block.number - 1);
        require(newHash != lastHash, "Hash didn't change");
        lastHash = newHash;
    }

    function checkLastHash() public view {
        require(lastHash != bytes32(0), "Hash shouldn't be zero");
    }
}

contract DeployScript is Script {
    HashChecker public hashChecker;

    function run() external {
        vm.startBroadcast();
        hashChecker = new HashChecker();
    }
}"#,
    );

    let deploy_contract = deploy_script.display().to_string() + ":DeployScript";

    let node_config = NodeConfig::test().with_eth_rpc_url(Some(rpc::next_http_archive_rpc_url()));
    let (_api, handle) = spawn(node_config).await;
    let private_key =
        "ac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80".to_string();
    cmd.set_current_dir(prj.root());

    cmd.args([
        "script",
        &deploy_contract,
        "--root",
        prj.root().to_str().unwrap(),
        "--fork-url",
        &handle.http_endpoint(),
        "-vvvvv",
        "--broadcast",
        "--slow",
        "--skip-simulation",
        "--private-key",
        &private_key,
    ])
    .assert_success()
    .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Traces:
  [..] DeployScript::run()
    ├─ [0] VM::startBroadcast()
    │   └─ ← [Return]
    ├─ [..] → new HashChecker@[..]
    │   └─ ← [Return] 718 bytes of code
    ├─  storage changes:
    │   @ 12: 65537 → [..]
    └─ ← [Stop]


Script ran successfully.

SKIPPING ON CHAIN SIMULATION.


==========================

ONCHAIN EXECUTION COMPLETE & SUCCESSFUL.

[SAVED_TRANSACTIONS]

[SAVED_SENSITIVE_VALUES]


"#]]);

    let run_log = std::fs::read_to_string("broadcast/DeployScript.sol/1/run-latest.json").unwrap();
    let run_object: Value = serde_json::from_str(&run_log).unwrap();
    let contract_address = &run_object["receipts"][0]["contractAddress"]
        .as_str()
        .unwrap()
        .parse::<Address>()
        .unwrap()
        .to_string();

    let run_code = r#"
import "forge-std/Script.sol";
import { HashChecker } from "./DeployScript.sol";

contract RunScript is Script {
    HashChecker public hashChecker;

    function run() external {
        vm.startBroadcast();
        hashChecker = HashChecker(CONTRACT_ADDRESS);
        uint numUpdates = 8;
        vm.roll(block.number - numUpdates);
        for(uint i = 0; i < numUpdates; i++) {
            vm.roll(block.number + 1);
            hashChecker.update();
            hashChecker.checkLastHash();
        }
    }
}"#
    .replace("CONTRACT_ADDRESS", contract_address);

    let run_script = prj.add_source("RunScript", &run_code);
    let run_contract = run_script.display().to_string() + ":RunScript";

    cmd.forge_fuse()
        .args([
            "script",
            &run_contract,
            "--root",
            prj.root().to_str().unwrap(),
            "--fork-url",
            &handle.http_endpoint(),
            "-vvvvv",
            "--broadcast",
            "--slow",
            "--skip-simulation",
            "--gas-estimate-multiplier",
            "200",
            "--private-key",
            &private_key,
        ])
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Traces:
  [..] RunScript::run()
    ├─ [0] VM::startBroadcast()
    │   └─ ← [Return]
    ├─ [0] VM::roll([..])
    │   └─ ← [Return]
    ├─ [0] VM::roll([..])
    │   └─ ← [Return]
    ├─ [..] [..]::update()
    │   ├─  storage changes:
    │   │   @ 0: [..]
    │   └─ ← [Stop]
    ├─ [..] [..]::checkLastHash() [staticcall]
    │   └─ ← [Stop]
    ├─ [0] VM::roll([..])
    │   └─ ← [Return]
    ├─ [..] [..]::update()
    │   ├─  storage changes:
    │   │   @ 0: [..]
    │   └─ ← [Stop]
    ├─ [..] [..]::checkLastHash() [staticcall]
    │   └─ ← [Stop]
    ├─ [0] VM::roll([..])
    │   └─ ← [Return]
    ├─ [..] [..]::update()
    │   ├─  storage changes:
    │   │   @ 0: [..]
    │   └─ ← [Stop]
    ├─ [..] [..]::checkLastHash() [staticcall]
    │   └─ ← [Stop]
    ├─ [0] VM::roll([..])
    │   └─ ← [Return]
    ├─ [..] [..]::update()
    │   ├─  storage changes:
    │   │   @ 0: [..]
    │   └─ ← [Stop]
    ├─ [..] [..]::checkLastHash() [staticcall]
    │   └─ ← [Stop]
    ├─ [0] VM::roll([..])
    │   └─ ← [Return]
    ├─ [..] [..]::update()
    │   ├─  storage changes:
    │   │   @ 0: [..]
    │   └─ ← [Stop]
    ├─ [..] [..]::checkLastHash() [staticcall]
    │   └─ ← [Stop]
    ├─ [0] VM::roll([..])
    │   └─ ← [Return]
    ├─ [..] [..]::update()
    │   ├─  storage changes:
    │   │   @ 0: [..]
    │   └─ ← [Stop]
    ├─ [..] [..]::checkLastHash() [staticcall]
    │   └─ ← [Stop]
    ├─ [0] VM::roll([..])
    │   └─ ← [Return]
    ├─ [..] [..]::update()
    │   ├─  storage changes:
    │   │   @ 0: [..]
    │   └─ ← [Stop]
    ├─ [..] [..]::checkLastHash() [staticcall]
    │   └─ ← [Stop]
    ├─ [0] VM::roll([..])
    │   └─ ← [Return]
    ├─ [..] [..]::update()
    │   ├─  storage changes:
    │   │   @ 0: [..]
    │   └─ ← [Stop]
    ├─ [..] [..]::checkLastHash() [staticcall]
    │   └─ ← [Stop]
    ├─  storage changes:
    │   @ 12: 65537 → [..]
    └─ ← [Stop]


Script ran successfully.

SKIPPING ON CHAIN SIMULATION.


==========================

ONCHAIN EXECUTION COMPLETE & SUCCESSFUL.

[SAVED_TRANSACTIONS]

[SAVED_SENSITIVE_VALUES]


"#]]);
}

#[forgetest]
async fn can_deploy_script_without_lib(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let mut tester = ScriptTester::new_broadcast(cmd, &handle.http_endpoint(), prj.root());

    tester
        .load_private_keys(&[0, 1])
        .await
        .add_sig("BroadcastTestNoLinking", "deployDoesntPanic()")
        .simulate(ScriptOutcome::OkSimulation)
        .broadcast(ScriptOutcome::OkBroadcast)
        .assert_nonce_increment(&[(0, 1), (1, 2)])
        .await;
}

#[forgetest]
async fn can_deploy_script_with_lib(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let mut tester = ScriptTester::new_broadcast(cmd, &handle.http_endpoint(), prj.root());

    tester
        .load_private_keys(&[0, 1])
        .await
        .add_sig("BroadcastTest", "deploy()")
        .simulate(ScriptOutcome::OkSimulation)
        .broadcast(ScriptOutcome::OkBroadcast)
        .assert_nonce_increment(&[(0, 2), (1, 1)])
        .await;
}

#[forgetest]
async fn can_deploy_script_private_key(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let mut tester = ScriptTester::new_broadcast(cmd, &handle.http_endpoint(), prj.root());

    tester
        .load_addresses(&[address!("0x90F79bf6EB2c4f870365E785982E1f101E93b906")])
        .await
        .add_sig("BroadcastTest", "deployPrivateKey()")
        .simulate(ScriptOutcome::OkSimulation)
        .broadcast(ScriptOutcome::OkBroadcast)
        .assert_nonce_increment_addresses(&[(
            address!("0x90F79bf6EB2c4f870365E785982E1f101E93b906"),
            3,
        )])
        .await;
}

#[forgetest]
async fn can_deploy_unlocked(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let mut tester = ScriptTester::new_broadcast(cmd, &handle.http_endpoint(), prj.root());

    tester
        .sender(address!("0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266"))
        .unlocked()
        .add_sig("BroadcastTest", "deployOther()")
        .simulate(ScriptOutcome::OkSimulation)
        .broadcast(ScriptOutcome::OkBroadcast);
}

#[forgetest]
async fn delegated_transport_error_is_not_retried(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let upstream = handle.http_endpoint();
    let client = reqwest::Client::new();
    let submissions = std::sync::Arc::new(AtomicUsize::new(0));
    let submitted_request = std::sync::Arc::new(std::sync::Mutex::new(None));
    let recorded_submissions = submissions.clone();
    let recorded_request = submitted_request.clone();
    let app = Router::new().fallback(move |body: BodyBytes| {
        let upstream = upstream.clone();
        let client = client.clone();
        let submissions = recorded_submissions.clone();
        let submitted_request = recorded_request.clone();
        async move {
            let request: Value = serde_json::from_slice(&body).unwrap();
            let is_submission =
                request.get("method").and_then(Value::as_str) == Some("eth_sendTransaction");
            if is_submission {
                submissions.fetch_add(1, Ordering::Relaxed);
                *submitted_request.lock().unwrap() = Some(request["params"][0].clone());
            }
            let response = client
                .post(upstream)
                .header("content-type", "application/json")
                .body(body)
                .send()
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap();
            if is_submission {
                (StatusCode::SERVICE_UNAVAILABLE, response).into_response()
            } else {
                response.into_response()
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let _proxy = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut tester = ScriptTester::new_broadcast(cmd, &endpoint, prj.root());
    tester
        .sender(address!("0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266"))
        .unlocked()
        .add_sig("BroadcastTest", "deployOther()")
        .arg("--broadcast");
    tester.cmd.assert_failure().stderr_eq(str![[r#"
Error: submission outcome for delegated operation 0 is unknown; refusing to risk a duplicate transaction

"#]]);
    assert_eq!(submissions.load(Ordering::Relaxed), 1);
    let recovery_path = foundry_common::fs::json_files(&prj.root().join("cache"))
        .find(|path| path.to_string_lossy().ends_with(".recovery.json"))
        .unwrap();
    let recovery: Value = foundry_common::fs::read_json_file(&recovery_path).unwrap();
    assert_eq!(
        recovery["deployments"][0]["attempts"][0]["kind"]["request"],
        submitted_request.lock().unwrap().clone().unwrap()
    );
    let attempt = recovery["deployments"][0]["attempts"][0]["id"].as_str().unwrap();

    tester.clear();
    tester
        .sender(address!("0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266"))
        .unlocked()
        .add_sig("BroadcastTest", "deployOther()")
        .arg("--resume");
    tester.cmd.assert_failure().stderr_eq(format!(
        "Error: submission outcome for delegated attempt {attempt} on chain 31337 is unknown; target it with --resume-attempt and provide --resume-tx-hash, or use --resume-retry only after proving it was not submitted\n"
    ));
    assert_eq!(submissions.load(Ordering::Relaxed), 1);
}

// Polling must not wait forever on transactions queued behind one the endpoint stopped returning,
// even when that one was answered last, and resume must replay it before waiting on them.
#[forgetest_init]
async fn broadcast_stops_polling_after_invisible_transaction(prj: _, cmd: _) {
    let script = prj.add_script(
        "InvisibleSubmission.s.sol",
        r#"
import "forge-std/Script.sol";

contract InvisibleSubmissionTarget {}

contract InvisibleSubmission is Script {
    function run() external {
        vm.startBroadcast();
        for (uint256 i; i < 12; i++) {
            new InvisibleSubmissionTarget();
        }
        vm.stopBroadcast();
    }
}
"#,
    );
    let private_key = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
    let path = prj.root().join("broadcast/InvisibleSubmission.s.sol/31337/run-latest.json");
    prj.update_config(|config| config.transaction_timeout = 1);

    // A load-balanced endpoint forgets the first transaction while returning its successors, either
    // only temporarily or after the node really dropped it.
    for dropped in [false, true] {
        let (api, handle) = spawn(NodeConfig::test()).await;
        api.anvil_set_auto_mine(false).await.unwrap();
        // The first transaction is returned once, which confirms its submission if that failed, and
        // then forgotten.
        let forgotten = Arc::new(AtomicBool::new(true));
        let lookups = Arc::new(AtomicUsize::new(0));
        let rpc =
            spawn_rpc_proxy_mapping_method(handle.http_endpoint(), "eth_getTransactionByHash", {
                let forgotten = forgotten.clone();
                move |_, result| {
                    if result["nonce"] == "0x0"
                        && lookups.fetch_add(1, Ordering::SeqCst) > 0
                        && forgotten.load(Ordering::SeqCst)
                    {
                        Value::Null
                    } else {
                        result
                    }
                }
            })
            .await;
        // The first submission is answered last, so its hash is pending after ten successors. It is
        // not always the first transaction, because Forge sends all of them at once.
        let (rpc, submissions, reached, release) =
            spawn_rpc_proxy_blocking_first_submission(rpc, "eth_sendRawTransaction", true).await;

        cmd.forge_fuse().arg("script").arg(&script).args([
            "--tc",
            "InvisibleSubmission",
            "--rpc-url",
            &rpc,
            "--private-key",
            private_key,
            "--broadcast",
        ]);
        let mut child = KillOnDrop::spawn(cmd.cmd());
        tokio::time::timeout(Duration::from_secs(30), async {
            reached.notified().await;
            while foundry_common::fs::read_json_file::<Value>(&path)
                .ok()
                .and_then(|sequence| sequence["pending"].as_array().map(Vec::len))
                != Some(11)
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("successors of the first transaction were not checkpointed");
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(30), async {
            while child.is_running() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("forge did not finish");
        let output = child.kill_and_wait();
        assert!(output.status.success());
        // Successors that time out before the first one is found dropped warn that they are
        // still waited on.
        assert_data_eq!(
            String::from_utf8(output.stderr).unwrap(),
            str![[r#"
...
Warning: Some transactions were discarded by the RPC node. Use `--resume` to retry these transactions.
...
"#]]
        );
        let sequence: Value = foundry_common::fs::read_json_file(&path).unwrap();
        let hashes = sequence["transactions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tx| tx["hash"].clone())
            .collect::<Vec<_>>();
        // The invisible transaction is removed so that resume can replay it, while its visible
        // successors stay pending.
        let mut pending = sequence["pending"].as_array().unwrap().clone();
        pending.sort_by_key(|hash| hashes.iter().position(|h| h == hash));
        assert_eq!(pending, hashes[1..]);
        assert!(sequence["receipts"].as_array().unwrap().is_empty());
        let original = submissions.lock().unwrap().clone();

        // Resume records every receipt. Transactions that only looked dropped are not submitted
        // again, and a dropped one is replayed with the identical signed bytes before its
        // successors are waited on.
        if dropped {
            let first_hash = hashes[0].as_str().unwrap().parse::<B256>().unwrap();
            api.anvil_drop_transaction(first_hash).await.unwrap();
            // The node drops the successors too, so they are added back to stay visible but
            // unmineable. One of them can be the held submission, which is sent twice.
            let successors = original
                .iter()
                .map(|payload| hex::decode(payload[0].as_str().unwrap()).unwrap())
                .filter(|payload| keccak256(payload) != first_hash)
                .collect::<BTreeSet<_>>();
            for payload in successors {
                api.send_raw_transaction(payload.into()).await.unwrap();
            }
            api.anvil_set_auto_mine(true).await.unwrap();
        } else {
            api.mine_one().await.unwrap();
        }
        forgotten.store(false, Ordering::SeqCst);
        cmd.forge_fuse().arg("script").arg(&script).args([
            "--tc",
            "InvisibleSubmission",
            "--rpc-url",
            &rpc,
            "--private-key",
            private_key,
            "--resume",
        ]);
        let sender = handle.dev_accounts().next().unwrap();
        let deployments = (0..12)
            .map(|nonce| format!("  InvisibleSubmissionTarget  {}\n", sender.create(nonce)))
            .collect::<String>();
        cmd.assert_success()
            .stderr_eq(format!("\nDeployed contracts (chain 31337):\n{deployments}"));
        let sequence: Value = foundry_common::fs::read_json_file(&path).unwrap();
        assert_eq!(sequence["receipts"].as_array().unwrap().len(), 12);
        assert!(sequence["pending"].as_array().unwrap().is_empty());
        let submissions = submissions.lock().unwrap();
        if dropped {
            assert!(submissions.len() > original.len());
            assert!(submissions[original.len()..].iter().all(|payload| original.contains(payload)));
        } else {
            assert_eq!(submissions.len(), original.len());
        }
    }
}

// After polling stops early, receipts of the unpolled transactions are still recorded and a mined
// revert among them still fails the broadcast.
#[forgetest_init]
async fn broadcast_checks_unpolled_receipts_once(prj: _, cmd: _) {
    let gate = address!("0x000000000000000000000000000000000000bEEF");
    let script = prj.add_script(
        "UnpolledReceipts.s.sol",
        r#"
import "forge-std/Script.sol";

contract UnpolledReceipts is Script {
    function run() external {
        vm.startBroadcast();
        for (uint256 i; i < 12; i++) {
            (bool success,) = address(0x000000000000000000000000000000000000bEEF).call("");
            require(success);
        }
        vm.stopBroadcast();
    }
}
"#,
    );
    let path = prj.root().join("broadcast/UnpolledReceipts.s.sol/31337/run-latest.json");
    let recovery_path =
        prj.root().join("cache/UnpolledReceipts.s.sol/31337/run-latest.json.recovery.json");
    prj.update_config(|config| config.transaction_timeout = 1);

    for revert in [false, true] {
        // Each iteration broadcasts to a new chain, so the unfinished previous broadcast is
        // dropped rather than resumed.
        for path in [&path, &recovery_path] {
            if path.exists() {
                fs::remove_file(path).unwrap();
            }
        }
        let (api, handle) = spawn(NodeConfig::test()).await;
        // Runtime that reverts once storage slot 0 is set.
        api.anvil_set_code(gate, bytes!("60005415600b57600080fd5b00")).await.unwrap();
        api.anvil_set_auto_mine(false).await.unwrap();
        // Until the transactions are mined, receipts are withheld so that polling keeps waiting.
        let mined = Arc::new(AtomicBool::new(false));
        let hidden = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        // Hidden transactions only disappear once mined, so none can look dropped earlier.
        let is_hidden = {
            let mined = mined.clone();
            let hidden = hidden.clone();
            move |params: &Value| {
                mined.load(Ordering::SeqCst)
                    && params.get(0).is_some_and(|hash| hidden.lock().unwrap().contains(hash))
            }
        };
        let rpc =
            spawn_rpc_proxy_mapping_method(handle.http_endpoint(), "eth_getTransactionByHash", {
                let is_hidden = is_hidden.clone();
                move |params, result| if is_hidden(params) { Value::Null } else { result }
            })
            .await;
        let rpc = spawn_rpc_proxy_mapping_method(rpc, "eth_getTransactionReceipt", {
            let mined = mined.clone();
            move |params, result| {
                if !mined.load(Ordering::SeqCst) || is_hidden(params) {
                    Value::Null
                } else {
                    result
                }
            }
        })
        .await;
        cmd.forge_fuse().arg("script").arg(&script).args([
            "--tc",
            "UnpolledReceipts",
            "--rpc-url",
            &rpc,
            "--private-key",
            "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
            "--broadcast",
        ]);
        let mut child = KillOnDrop::spawn(cmd.cmd());
        let hashes = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Ok(sequence) = foundry_common::fs::read_json_file::<Value>(&path)
                    && sequence["pending"].as_array().is_some_and(|pending| pending.len() == 12)
                {
                    break sequence["transactions"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|tx| tx["hash"].clone())
                        .collect::<Vec<_>>();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("submitted transactions were not checkpointed");

        // The first ten fill every polling slot and look dropped, so the rest are only checked
        // once after polling stops.
        *hidden.lock().unwrap() = hashes[..10].to_vec();
        if revert {
            api.anvil_set_storage_at(gate, U256::ZERO, B256::with_last_byte(1)).await.unwrap();
        }
        api.mine_one().await.unwrap();
        mined.store(true, Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(30), async {
            while child.is_running() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("forge did not finish");
        let output = child.kill_and_wait();
        let stderr = String::from_utf8(output.stderr).unwrap();
        let sequence: Value = foundry_common::fs::read_json_file(&path).unwrap();
        let mut receipts = sequence["receipts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|receipt| receipt["transactionHash"].clone())
            .collect::<Vec<_>>();
        if revert {
            // Transactions still waited on when a receipt timeout elapses warn about it first.
            let stderr = stderr
                .lines()
                .filter(|line| !line.ends_with("still waiting for its receipt."))
                .map(|line| format!("{line}\n"))
                .collect::<String>();
            assert!(!output.status.success());
            assert_eq!(
                stderr,
                format!(
                    "Error: Transaction Failure: {}\nTransaction Failure: {}\n\nAdd `--resume` to your command to try and continue broadcasting the transactions. This will attempt to resend transactions that were discarded by the RPC.\n",
                    hashes[10].as_str().unwrap(),
                    hashes[11].as_str().unwrap()
                )
            );
            assert!(receipts.is_empty());
        } else {
            assert!(output.status.success());
            assert_data_eq!(
                stderr,
                str![[r#"
...
Warning: Some transactions were discarded by the RPC node. Use `--resume` to retry these transactions.
...
"#]]
            );
            receipts.sort_by_key(|hash| hashes.iter().position(|h| h == hash));
            assert_eq!(receipts, hashes[10..]);
        }
        // The invisible transactions are removed so that resume can replay them.
        assert!(sequence["pending"].as_array().unwrap().is_empty());
    }
}

// A transaction that stays pending past the receipt timeout is named once, without aborting or
// changing the eventual result.
#[forgetest_init]
async fn broadcast_warns_once_while_waiting_for_receipt(prj: _, cmd: _) {
    let script = prj.add_script(
        "WaitingReceipt.s.sol",
        r#"
import "forge-std/Script.sol";

contract WaitingReceipt is Script {
    function run() external {
        vm.broadcast();
        payable(address(0xBEEF)).transfer(1);
    }
}
"#,
    );
    let (api, handle) = spawn(NodeConfig::test()).await;
    api.anvil_set_auto_mine(false).await.unwrap();
    // Each receipt timeout is followed by a lookup that finds the transaction still pending.
    let lookups = Arc::new(AtomicUsize::new(0));
    let rpc = spawn_rpc_proxy_mapping_method(handle.http_endpoint(), "eth_getTransactionByHash", {
        let lookups = lookups.clone();
        move |_, result| {
            if !result.is_null() {
                lookups.fetch_add(1, Ordering::SeqCst);
            }
            result
        }
    })
    .await;
    prj.update_config(|config| config.transaction_timeout = 1);

    cmd.arg("script").arg(&script).args([
        "--rpc-url",
        &rpc,
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--broadcast",
    ]);
    let mut child = KillOnDrop::spawn(cmd.cmd().env("RUST_LOG", "off"));
    tokio::time::timeout(Duration::from_secs(30), async {
        while lookups.load(Ordering::SeqCst) < 2 {
            assert!(child.is_running(), "a receipt timeout stopped the broadcast");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("forge did not keep waiting after receipt timeouts");

    api.mine_one().await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while child.is_running() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("forge did not finish after the transaction mined");
    let output = child.kill_and_wait();
    assert!(output.status.success());
    let sequence: Value = foundry_common::fs::read_json_file(
        &prj.root().join("broadcast/WaitingReceipt.s.sol/31337/run-latest.json"),
    )
    .unwrap();
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        format!(
            "Warning: Transaction {} has not been mined after 1s; still waiting for its receipt.\n",
            sequence["transactions"][0]["hash"].as_str().unwrap()
        )
    );
}

// Other tools parse broadcast files, so renaming or removing a key breaks them. A new key only
// updates this snapshot.
#[forgetest_init]
async fn broadcast_file_keys(prj: _, cmd: _) {
    let script = prj.add_script(
        "BroadcastKeys.s.sol",
        r#"
import "forge-std/Script.sol";

contract Child {}

contract Factory {
    constructor() {
        new Child();
    }

    function deploy() external returns (Child) {
        return new Child();
    }
}

contract BroadcastKeys is Script {
    function run() external returns (Factory factory) {
        vm.startBroadcast();
        factory = new Factory();
        factory.deploy();
        vm.stopBroadcast();
    }
}
"#,
    );
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let factory = handle.dev_accounts().next().unwrap().create(0);
    cmd.args([
        "script",
        script.to_str().unwrap(),
        "--tc",
        "BroadcastKeys",
        "--rpc-url",
        &handle.http_endpoint(),
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--broadcast",
    ])
    .assert_success()
    .stderr_eq(format!(
        "\nDeployed contracts (chain 31337):\n  Factory  {factory}\n  Child    {}\n  Child    {}\n",
        factory.create(1),
        factory.create(2),
    ));

    let sequence: Value = foundry_common::fs::read_json_file(
        &prj.root().join("broadcast/BroadcastKeys.s.sol/31337/run-latest.json"),
    )
    .unwrap();
    let transactions = sequence["transactions"].as_array().unwrap();
    let additional_contracts =
        transactions.iter().flat_map(|tx| tx["additionalContracts"].as_array().unwrap());
    let keys = |values: Vec<&Value>| {
        values
            .into_iter()
            .flat_map(|value| value.as_object().unwrap().keys().cloned())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
            .join(", ")
    };
    assert_data_eq!(
        format!(
            "top level: {}\ntransaction: {}\nadditional contract: {}\n",
            keys(vec![&sequence]),
            keys(transactions.iter().collect()),
            keys(additional_contracts.collect()),
        ),
        str![[r#"
top level: chain, commit, libraries, pending, receipts, recovery_generation, returns, timestamp, transactions
transaction: additionalContracts, arguments, contractAddress, contractName, exactArtifactMatch, function, functionAbi, hash, isFixedGasLimit, transaction, transactionType
additional contract: address, contractName, creatorCodeAddresses, exactArtifactMatch, initCode, transactionType

"#]]
    );
}

// A mined revert is recorded outside `receipts`. The script would have stopped at it, so resume
// never resubmits it and refuses to send the operations planned after it.
#[forgetest_init]
async fn resume_refuses_operations_after_recorded_revert(prj: _, cmd: _) {
    let gate = address!("0x000000000000000000000000000000000000bEEF");
    let script = prj.add_script(
        "RevertedResume.s.sol",
        r#"
import "forge-std/Script.sol";

contract RevertedResume is Script {
    function run() external {
        vm.startBroadcast();
        (bool success,) = address(0x000000000000000000000000000000000000bEEF).call("");
        require(success);
        payable(address(0xdEaD)).transfer(1);
        payable(address(0xdEaD)).transfer(1);
        vm.stopBroadcast();
    }
}
"#,
    );
    let path = prj.root().join("broadcast/RevertedResume.s.sol/31337/run-latest.json");
    let (api, handle) = spawn(NodeConfig::test()).await;
    // Runtime that reverts once storage slot 0 is set.
    api.anvil_set_code(gate, bytes!("60005415600b57600080fd5b00")).await.unwrap();
    api.anvil_set_auto_mine(false).await.unwrap();
    let rpc = handle.http_endpoint();
    let sender = handle.dev_accounts().next().unwrap();
    let args = [
        "--tc",
        "RevertedResume",
        "--rpc-url",
        &rpc,
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--slow",
    ];

    // The gate call passes simulation, then reverts on chain before later calls are sent.
    cmd.forge_fuse().arg("script").arg(&script).args(args).arg("--broadcast");
    let mut child = KillOnDrop::spawn(cmd.cmd());
    let reverted = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Ok(sequence) = foundry_common::fs::read_json_file::<Value>(&path)
                && let Some(hash) = sequence["pending"].get(0)
            {
                break hash.as_str().unwrap().to_string();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the gate call was not checkpointed");
    api.anvil_set_storage_at(gate, U256::ZERO, B256::with_last_byte(1)).await.unwrap();
    api.mine_one().await.unwrap();
    api.anvil_set_auto_mine(true).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while child.is_running() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("forge did not finish");
    let output = child.kill_and_wait();
    assert!(!output.status.success());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        format!("Error: Transaction Failure: {reverted}\n")
    );
    let sequence: Value = foundry_common::fs::read_json_file(&path).unwrap();
    assert_eq!(sequence["reverted"], serde_json::json!([reverted]));
    assert!(sequence["receipts"].as_array().unwrap().is_empty());

    // Every resume refuses without sending the transfers that `require(success)` blocks.
    let provider = handle.http_provider();
    for _ in 0..2 {
        cmd.forge_fuse().arg("script").arg(&script).args(args).arg("--resume");
        cmd.assert_failure().stderr_eq(format!(
            "Error: transaction {reverted} reverted, so the script would not have sent the operations after it; resume will not send them. Pass `--broadcast --start-fresh` to archive this broadcast and run the script again\n"
        ));
        let sequence: Value = foundry_common::fs::read_json_file(&path).unwrap();
        assert_eq!(sequence["reverted"], serde_json::json!([reverted]));
        assert!(sequence["receipts"].as_array().unwrap().is_empty());
        assert_eq!(provider.get_transaction_count(sender).await.unwrap(), 1);
    }
}

#[forgetest_init]
async fn resume_replays_dropped_signed_checkpoint(prj: _, cmd: _) {
    let script = prj.add_script(
        "InterruptedResume.s.sol",
        r#"
import "forge-std/Script.sol";

contract InterruptedResumeTarget {}

contract InterruptedResume is Script {
    function run() external {
        vm.startBroadcast();
        new InterruptedResumeTarget();
        new InterruptedResumeTarget();
        vm.stopBroadcast();
    }
}
"#,
    );
    let (api, handle) = spawn(NodeConfig::test()).await;
    api.anvil_set_auto_mine(false).await.unwrap();
    let (submission_rpc, submissions) =
        spawn_rpc_proxy_recording_method(handle.http_endpoint(), "eth_sendRawTransaction").await;
    let (rpc, receipt_requests) =
        spawn_rpc_proxy_recording_method(submission_rpc, "eth_getTransactionReceipt").await;
    let private_key = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
    let sender = handle.dev_accounts().next().unwrap();
    let path = prj.root().join("broadcast/InterruptedResume.s.sol/31337/run-latest.json");
    let sensitive_path = prj.root().join("cache/InterruptedResume.s.sol/31337/run-latest.json");
    let recovery_path =
        prj.root().join("cache/InterruptedResume.s.sol/31337/run-latest.json.recovery.json");

    cmd.arg("script").arg(&script).args([
        "--tc",
        "InterruptedResume",
        "--rpc-url",
        &rpc,
        "--private-key",
        private_key,
        "--broadcast",
        "--slow",
    ]);
    let mut child = KillOnDrop::spawn(cmd.cmd());
    let sequence = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Ok(sequence) = foundry_common::fs::read_json_file::<Value>(&path)
                && sequence["pending"].as_array().is_some_and(|pending| pending.len() == 1)
                && sequence["transactions"][0]["hash"].is_string()
            {
                break sequence;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("first transaction was not checkpointed");
    let first_hash = sequence["transactions"][0]["hash"].clone();
    let first_address = sequence["transactions"][0]["contractAddress"]
        .as_str()
        .unwrap()
        .parse::<Address>()
        .unwrap();
    assert!(sequence["transactions"][1]["hash"].is_null());
    assert!(sequence["receipts"].as_array().unwrap().is_empty());
    assert_eq!(submissions.lock().unwrap().len(), 1);
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if receipt_requests
                .lock()
                .unwrap()
                .iter()
                .any(|params| params.get(0) == Some(&first_hash))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("forge did not poll for the checkpointed transaction receipt");
    assert!(child.is_running(), "forge exited before it could be interrupted");
    let output = child.kill_and_wait();
    assert!(!output.status.success(), "forge unexpectedly succeeded");
    #[cfg(unix)]
    assert_eq!(output.status.signal(), Some(9), "forge was not terminated by SIGKILL");
    assert!(recovery_path.exists(), "authoritative recovery snapshot was not checkpointed");

    // A new broadcast refuses to replace the unfinished one, and sends nothing.
    let snapshot = std::fs::read(&recovery_path).unwrap();
    cmd.forge_fuse().arg("script").arg(&script).args([
        "--tc",
        "InterruptedResume",
        "--rpc-url",
        &rpc,
        "--private-key",
        private_key,
        "--broadcast",
        "--slow",
    ]);
    cmd.assert_failure().stderr_eq(str![[r#"
Error: the previous broadcast `[..]/broadcast/InterruptedResume.s.sol/31337/run-latest.json` has unfinished operations; finish it with `--resume`, or pass `--start-fresh` to archive it and broadcast anew

"#]]);
    assert_eq!(std::fs::read(&recovery_path).unwrap(), snapshot);
    assert_eq!(submissions.lock().unwrap().len(), 1);

    std::fs::remove_file(&path).unwrap();
    std::fs::remove_file(&sensitive_path).unwrap();

    api.anvil_drop_transaction(first_hash.as_str().unwrap().parse().unwrap()).await.unwrap();
    api.anvil_set_auto_mine(true).await.unwrap();
    prj.update_config(|config| config.transaction_timeout = 1);
    cmd.forge_fuse().arg("script").arg(&script).args([
        "--tc",
        "InterruptedResume",
        "--rpc-url",
        &rpc,
        "--private-key",
        private_key,
        "--resume",
        "--slow",
    ]);
    cmd.assert_success();

    let sequence: Value = foundry_common::fs::read_json_file(&path).unwrap();
    assert_eq!(sequence["transactions"][0]["hash"], first_hash);
    assert!(sequence["transactions"][1]["hash"].is_string());
    assert_eq!(sequence["receipts"].as_array().unwrap().len(), 2);
    assert!(sequence["pending"].as_array().unwrap().is_empty());
    assert_eq!(submissions.lock().unwrap().len(), 3);
    let provider = handle.http_provider();
    assert_eq!(provider.get_transaction_count(sender).await.unwrap(), 2);
    assert!(!provider.get_code_at(first_address).await.unwrap().is_empty());
    let second_address =
        sequence["transactions"][1]["contractAddress"].as_str().unwrap().parse().unwrap();
    assert!(!provider.get_code_at(second_address).await.unwrap().is_empty());
}

// `--start-fresh` archives an unfinished broadcast before broadcasting anew, while a completed
// broadcast is replaced without it.
#[forgetest_init]
async fn start_fresh_archives_unfinished_broadcast(prj: _, cmd: _) {
    let script = prj.add_script(
        "StartFresh.s.sol",
        r#"
import "forge-std/Script.sol";

contract StartFreshTarget {}

contract StartFresh is Script {
    function run() external {
        vm.startBroadcast();
        new StartFreshTarget();
        new StartFreshTarget();
        vm.stopBroadcast();
    }
}
"#,
    );
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let (rpc, reject_after_first) = spawn_rpc_proxy_rejecting_method_after_when_enabled(
        handle.http_endpoint(),
        "eth_sendRawTransaction",
        1,
    )
    .await;
    let provider = handle.http_provider();
    let sender = handle.dev_accounts().next().unwrap();
    let cache = prj.root().join("cache/StartFresh.s.sol/31337");
    let recovery_path = cache.join("run-latest.json.recovery.json");
    let archives = || {
        fs::read_dir(&cache)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path != &recovery_path
                    && path.to_string_lossy().contains(".recovery.")
                    && path.extension().is_some_and(|ext| ext == "json")
            })
            .collect::<Vec<_>>()
    };
    let args = [
        "--tc",
        "StartFresh",
        "--rpc-url",
        &rpc,
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--broadcast",
    ];

    // Only the first operation is sent.
    cmd.env("FOUNDRY_SCRIPT_RETRY_DELAY_MS", "10");
    cmd.arg("script").arg(&script).args(args);
    // The endpoint accepts only one operation, and without `--slow` that can be the second.
    cmd.arg("--slow").assert_failure();
    assert_eq!(provider.get_transaction_count(sender).await.unwrap(), 1);
    let unfinished = fs::read(&recovery_path).unwrap();

    reject_after_first.store(false, Ordering::SeqCst);
    cmd.forge_fuse().arg("script").arg(&script).args(args).arg("--start-fresh");
    cmd.assert_success().stderr_eq(str![[r#"
Archived `[..]/cache/StartFresh.s.sol/31337/run-latest.json.recovery.json` to `[..]/cache/StartFresh.s.sol/31337/run-latest.json.recovery.[..].json`
Archived `[..]/broadcast/StartFresh.s.sol/31337/run-latest.json` to `[..]/broadcast/StartFresh.s.sol/31337/run-latest.[..].json`
Archived `[..]/cache/StartFresh.s.sol/31337/run-latest.json` to `[..]/cache/StartFresh.s.sol/31337/run-latest.[..].json`

Deployed contracts (chain 31337):
  StartFreshTarget  0xe7f1725E7734CE288F8367e1Bb143E90bb3F0512
  StartFreshTarget  0x9fE46736679d2D9a65F0992F2272dE9f3c7fa6e0

"#]]);
    assert_eq!(provider.get_transaction_count(sender).await.unwrap(), 3);
    let [archive] = archives().try_into().unwrap();
    assert_eq!(fs::read(archive).unwrap(), unfinished);
    let unfinished: Value = serde_json::from_slice(&unfinished).unwrap();
    let fresh: Value = foundry_common::fs::read_json_file(&recovery_path).unwrap();
    assert_ne!(fresh["generation"], unfinished["generation"]);

    cmd.forge_fuse().arg("script").arg(&script).args(args);
    cmd.assert_success().stderr_eq(format!(
        "\nDeployed contracts (chain 31337):\n  StartFreshTarget  {}\n  StartFreshTarget  {}\n",
        sender.create(3),
        sender.create(4),
    ));
    assert_eq!(provider.get_transaction_count(sender).await.unwrap(), 5);
    assert_eq!(archives().len(), 1);

    // Without its snapshot, an unreadable export, including a dangling link, blocks until
    // `--start-fresh` archives it.
    let export = prj.root().join("broadcast/StartFresh.s.sol/31337/run-latest.json");
    let refused = str![[r#"
Error: the previous broadcast `[..]/broadcast/StartFresh.s.sol/31337/run-latest.json` is unreadable and its recovery snapshot `[..]/cache/StartFresh.s.sol/31337/run-latest.json.recovery.json` is missing, so forge cannot tell whether it left unfinished operations; pass `--start-fresh` to archive it and broadcast anew after confirming that none of its transactions is still pending, or restore the snapshot and finish with `--resume`

Context:
- [..]

"#]];
    fs::remove_file(&recovery_path).unwrap();
    fs::write(&export, r#"{"transactions":["#).unwrap();
    cmd.forge_fuse().arg("script").arg(&script).args(args);
    cmd.assert_failure().stderr_eq(refused.clone());
    #[cfg(unix)]
    {
        fs::remove_file(&export).unwrap();
        std::os::unix::fs::symlink(prj.root().join("missing.json"), &export).unwrap();
        cmd.assert_failure().stderr_eq(refused);
    }
    assert_eq!(provider.get_transaction_count(sender).await.unwrap(), 5);

    cmd.arg("--start-fresh");
    cmd.assert_success().stderr_eq(format!(
        "Archived `{0}/broadcast/StartFresh.s.sol/31337/run-latest.json` to `{0}/broadcast/StartFresh.s.sol/31337/run-latest.[..].json`\nArchived `{0}/cache/StartFresh.s.sol/31337/run-latest.json` to `{0}/cache/StartFresh.s.sol/31337/run-latest.[..].json`\n\nDeployed contracts (chain 31337):\n  StartFreshTarget  {1}\n  StartFreshTarget  {2}\n",
        "[..]",
        sender.create(5),
        sender.create(6),
    ));
    assert_eq!(provider.get_transaction_count(sender).await.unwrap(), 7);
    assert!(!prj.root().join("missing.json").exists());
    assert!(!fs::symlink_metadata(&export).unwrap().is_symlink());
}

#[forgetest_init]
async fn resume_uses_rpc_url_instead_of_saved_endpoint(prj: _, cmd: _) {
    let script = prj.add_script(
        "RebindResume.s.sol",
        r#"
import "forge-std/Script.sol";

contract RebindResumeTarget {}

contract RebindResume is Script {
    function run() external {
        vm.startBroadcast();
        new RebindResumeTarget();
        new RebindResumeTarget();
        vm.stopBroadcast();
    }
}
"#,
    );
    let (api, handle) = spawn(NodeConfig::test()).await;
    api.anvil_set_auto_mine(false).await.unwrap();
    let (submission_a, submissions_a) =
        spawn_rpc_proxy_recording_method(handle.http_endpoint(), "eth_sendRawTransaction").await;
    let (rpc_a, receipts_a) =
        spawn_rpc_proxy_recording_method(submission_a, "eth_getTransactionReceipt").await;
    let (submission_b, submissions_b) =
        spawn_rpc_proxy_recording_method(handle.http_endpoint(), "eth_sendRawTransaction").await;
    let (rpc_b, receipts_b) =
        spawn_rpc_proxy_recording_method(submission_b, "eth_getTransactionReceipt").await;
    let private_key = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
    let sender = handle.dev_accounts().next().unwrap();
    let path = prj.root().join("broadcast/RebindResume.s.sol/31337/run-latest.json");
    let sensitive_path = prj.root().join("cache/RebindResume.s.sol/31337/run-latest.json");
    let recovery_path =
        prj.root().join("cache/RebindResume.s.sol/31337/run-latest.json.recovery.json");

    // Operator A is interrupted while the first deployment is pending.
    cmd.arg("script").arg(&script).args([
        "--tc",
        "RebindResume",
        "--rpc-url",
        &rpc_a,
        "--private-key",
        private_key,
        "--broadcast",
        "--slow",
    ]);
    let mut child = KillOnDrop::spawn(cmd.cmd());
    let first_hash = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Ok(sequence) = foundry_common::fs::read_json_file::<Value>(&path)
                && sequence["pending"].as_array().is_some_and(|pending| pending.len() == 1)
                && sequence["transactions"][0]["hash"].is_string()
            {
                break sequence["transactions"][0]["hash"].clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("first transaction was not checkpointed");
    assert!(child.is_running(), "forge exited before it could be interrupted");
    drop(child.kill_and_wait());
    api.mine_one().await.unwrap();
    api.anvil_set_auto_mine(true).await.unwrap();
    let submitted_a = submissions_a.lock().unwrap().len();
    let polled_a = receipts_a.lock().unwrap().len();
    assert_eq!(submitted_a, 1);

    // Operator B resumes through its own endpoint.
    cmd.forge_fuse().arg("script").arg(&script).args([
        "--tc",
        "RebindResume",
        "--rpc-url",
        &rpc_b,
        "--private-key",
        private_key,
        "--resume",
        "--slow",
    ]);
    cmd.assert_success();

    assert_eq!(submissions_a.lock().unwrap().len(), submitted_a);
    assert_eq!(receipts_a.lock().unwrap().len(), polled_a);
    assert_eq!(submissions_b.lock().unwrap().len(), 1);
    assert!(receipts_b.lock().unwrap().iter().any(|params| params.get(0) == Some(&first_hash)));
    let sequence: Value = foundry_common::fs::read_json_file(&path).unwrap();
    assert_eq!(sequence["receipts"].as_array().unwrap().len(), 2);
    assert!(sequence["pending"].as_array().unwrap().is_empty());
    assert_eq!(handle.http_provider().get_transaction_count(sender).await.unwrap(), 2);

    // The saved endpoint is not rewritten.
    let recovery: Value = foundry_common::fs::read_json_file(&recovery_path).unwrap();
    let sensitive: Value = foundry_common::fs::read_json_file(&sensitive_path).unwrap();
    let saved = recovery["deployments"][0]["operations"]
        .as_array()
        .unwrap()
        .iter()
        .chain(sensitive["transactions"].as_array().unwrap())
        .map(|entry| entry["rpc"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(saved, [rpc_a.as_str(); 4]);
}

#[forgetest_init]
async fn resume_without_rpc_url_uses_saved_endpoint(prj: _, cmd: _) {
    let script = prj.add_script(
        "SavedResume.s.sol",
        r#"
import "forge-std/Script.sol";

contract SavedResumeTarget {}

contract SavedResume is Script {
    function run() external {
        vm.startBroadcast();
        new SavedResumeTarget();
        new SavedResumeTarget();
        vm.stopBroadcast();
    }
}
"#,
    );
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let (rpc_a, submissions_a) =
        spawn_rpc_proxy_recording_method(handle.http_endpoint(), "eth_sendRawTransaction").await;
    let (rpc_b, submissions_b) =
        spawn_rpc_proxy_recording_method(handle.http_endpoint(), "eth_sendRawTransaction").await;
    let private_key = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
    let sender = handle.dev_accounts().next().unwrap();

    // Simulate through A, then make B the configured RPC for the same chain.
    cmd.arg("script").arg(&script).args([
        "--tc",
        "SavedResume",
        "--rpc-url",
        &rpc_a,
        "--private-key",
        private_key,
    ]);
    cmd.assert_success();
    prj.update_config(|config| config.eth_rpc_url = Some(rpc_b));

    // Without `--rpc-url`, the configured RPC selects the chain but the saved endpoint submits.
    cmd.forge_fuse().arg("script").arg(&script).args([
        "--tc",
        "SavedResume",
        "--private-key",
        private_key,
        "--resume",
    ]);
    cmd.assert_success();

    assert_eq!(submissions_a.lock().unwrap().len(), 2);
    assert!(submissions_b.lock().unwrap().is_empty());
    assert_eq!(handle.http_provider().get_transaction_count(sender).await.unwrap(), 2);
}

#[forgetest_init]
async fn broadcast_reports_submission_without_receipt(prj: _, cmd: _) {
    let script = prj.add_script(
        "InvisibleSubmission.s.sol",
        r#"
import "forge-std/Script.sol";

contract InvisibleSubmissionTarget {}

contract InvisibleSubmission is Script {
    function run() external {
        vm.startBroadcast();
        new InvisibleSubmissionTarget();
        vm.stopBroadcast();
    }
}
"#,
    );
    let (api, handle) = spawn(NodeConfig::test()).await;
    api.anvil_set_auto_mine(false).await.unwrap();
    let (rpc, submissions) =
        spawn_rpc_proxy_recording_method(handle.http_endpoint(), "eth_sendRawTransaction").await;
    // A load-balanced endpoint can briefly forget a transaction that later mines.
    let hidden = Arc::new(AtomicBool::new(true));
    let rpc = spawn_rpc_proxy_mapping_method(rpc, "eth_getTransactionByHash", {
        let hidden = hidden.clone();
        move |_, result| if hidden.load(Ordering::SeqCst) { Value::Null } else { result }
    })
    .await;
    let private_key = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
    let path = prj.root().join("broadcast/InvisibleSubmission.s.sol/31337/run-latest.json");
    prj.update_config(|config| config.transaction_timeout = 1);

    // The submitted transaction has no receipt, so the broadcast is incomplete rather than
    // successful.
    cmd.arg("script").arg(&script).args([
        "--tc",
        "InvisibleSubmission",
        "--rpc-url",
        &rpc,
        "--private-key",
        private_key,
        "--broadcast",
    ]);
    cmd.assert_success()
        .stdout_eq(str![[r#"
...
[ESTIMATED_AMOUNT_REQUIRED]

==========================


==========================

[SAVED_TRANSACTIONS]

[SAVED_SENSITIVE_VALUES]


"#]])
        .stderr_eq(str![[r#"
Warning: Some transactions were discarded by the RPC node. Use `--resume` to retry these transactions.
Warning: ONCHAIN EXECUTION INCOMPLETE: submitted transactions have no receipt:
chain 31337: 0x[..]
Add `--resume` to your command to check them again and replay dropped signed transactions.

"#]]);
    let sequence: Value = foundry_common::fs::read_json_file(&path).unwrap();
    let hash = sequence["transactions"][0]["hash"].clone();
    assert!(sequence["receipts"].as_array().unwrap().is_empty());

    // Once it mines and the endpoint returns it again, resume records its receipt without
    // submitting anything.
    hidden.store(false, Ordering::SeqCst);
    api.mine_one().await.unwrap();
    cmd.forge_fuse().arg("script").arg(&script).args([
        "--tc",
        "InvisibleSubmission",
        "--rpc-url",
        &rpc,
        "--private-key",
        private_key,
        "--resume",
    ]);
    cmd.assert_success()
        .stderr_eq(str![[r#"

Deployed contracts (chain 31337):
  InvisibleSubmissionTarget  0x5FbDB2315678afecb367f032d93F642f64180aa3

"#]])
        .stdout_eq(str![[r#"
...
ONCHAIN EXECUTION COMPLETE & SUCCESSFUL.
...
"#]]);
    let sequence: Value = foundry_common::fs::read_json_file(&path).unwrap();
    assert_eq!(sequence["receipts"][0]["transactionHash"], hash);
    assert!(sequence["pending"].as_array().unwrap().is_empty());
    assert_eq!(submissions.lock().unwrap().len(), 1);
}

#[forgetest_init]
async fn broadcast_reports_submission_without_receipt_before_later_failure(prj: _, cmd: _) {
    let script = prj.add_script(
        "InvisibleSubmission.s.sol",
        r#"
import "forge-std/Script.sol";

contract InvisibleSubmissionTarget {}

contract InvisibleSubmission is Script {
    function run() external {
        vm.startBroadcast();
        new InvisibleSubmissionTarget();
        new InvisibleSubmissionTarget();
        vm.stopBroadcast();
    }
}
"#,
    );
    let (api, handle) = spawn(NodeConfig::test()).await;
    api.anvil_set_auto_mine(false).await.unwrap();
    let rpc = spawn_rpc_proxy_mapping_method(
        handle.http_endpoint(),
        "eth_getTransactionByHash",
        |_, _| Value::Null,
    )
    .await;
    prj.update_config(|config| config.transaction_timeout = 1);

    // RPC gas estimation forces sequential sends without --slow. The second batch fails after
    // the first hash lost visibility, so the guidance must already be on stderr.
    cmd.env("FOUNDRY_SCRIPT_RETRY_DELAY_MS", "10");
    cmd.arg("script").arg(&script).args([
        "--tc",
        "InvisibleSubmission",
        "--rpc-url",
        &rpc,
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--broadcast",
        "--skip-simulation",
        "--json",
    ]);
    cmd.assert_failure().stderr_eq(str![[r#"
Warning: Some transactions were discarded by the RPC node. Use `--resume` to retry these transactions.
Error: After 5 attempts, provider nonce (0) is still behind expected nonce (1).

"#]]);
}

#[forgetest]
async fn resume_waits_for_receipt_across_senders(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test()).await;
    api.anvil_set_auto_mine(false).await.unwrap();
    prj.update_config(|config| config.transaction_timeout = 1);
    let (rpc, _) = rpc::spawn_rpc_proxy_canned_method(
        handle.http_endpoint(),
        "eth_getTransactionByHash",
        Value::Null,
    )
    .await;
    let (rpc, submissions) = spawn_rpc_proxy_recording_method(rpc, "eth_sendRawTransaction").await;
    let mut tester = ScriptTester::new_broadcast(cmd, &rpc, prj.root());
    tester
        .load_private_keys(&[0, 1])
        .await
        .add_sig("BroadcastTestNoLinking", "deployDoesntPanic()")
        .simulate(ScriptOutcome::OkSimulation)
        .arg("--resume");

    // The second sender's nonce is already valid even though the first deployment is unconfirmed.
    let output = tester.cmd.assert();
    assert_eq!(submissions.lock().unwrap().len(), 1);
    output.failure().stderr_eq(str![[r#"
Warning: Some transactions were discarded by the RPC node. Use `--resume` to retry these transactions.
Error: ONCHAIN EXECUTION INCOMPLETE: submitted transactions have no receipt:
chain 31337: 0x[..]
Add `--resume` to your command to check them again and replay dropped signed transactions.
On resume, Forge sends the 2 unsent operations once the listed transactions succeed.

"#]]);

    // Resume replays the same signed bytes before sending the second sender's transactions.
    api.anvil_drop_all_transactions().await.unwrap();
    api.anvil_set_auto_mine(true).await.unwrap();
    tester.run(ScriptOutcome::OkBroadcast).assert_nonce_increment(&[(0, 1), (1, 2)]).await;
    let submissions = submissions.lock().unwrap();
    assert_eq!(submissions.len(), 4);
    assert_eq!(submissions[0], submissions[1]);
}

#[forgetest]
async fn can_deploy_script_remember_key(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let mut tester = ScriptTester::new_broadcast(cmd, &handle.http_endpoint(), prj.root());

    tester
        .load_addresses(&[address!("0x90F79bf6EB2c4f870365E785982E1f101E93b906")])
        .await
        .add_sig("BroadcastTest", "deployRememberKey()")
        .simulate(ScriptOutcome::OkSimulation)
        .broadcast(ScriptOutcome::OkBroadcast)
        .assert_nonce_increment_addresses(&[(
            address!("0x90F79bf6EB2c4f870365E785982E1f101E93b906"),
            2,
        )])
        .await;
}

#[forgetest]
async fn can_deploy_script_remember_key_and_resume(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let mut tester = ScriptTester::new_broadcast(cmd, &handle.http_endpoint(), prj.root());

    tester
        .add_deployer(0)
        .load_addresses(&[address!("0x90F79bf6EB2c4f870365E785982E1f101E93b906")])
        .await
        .add_sig("BroadcastTest", "deployRememberKeyResume()")
        .simulate(ScriptOutcome::OkSimulation)
        .resume(ScriptOutcome::MissingWallet)
        // load missing wallet
        .load_private_keys(&[0])
        .await
        .run(ScriptOutcome::OkBroadcast)
        .assert_nonce_increment_addresses(&[(
            address!("0x90F79bf6EB2c4f870365E785982E1f101E93b906"),
            1,
        )])
        .await
        .assert_nonce_increment(&[(0, 2)])
        .await;
}

#[forgetest]
async fn can_resume_script(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let mut tester = ScriptTester::new_broadcast(cmd, &handle.http_endpoint(), prj.root());

    tester
        .load_private_keys(&[0])
        .await
        .add_sig("BroadcastTest", "deploy()")
        .simulate(ScriptOutcome::OkSimulation)
        .resume(ScriptOutcome::MissingWallet)
        // load missing wallet
        .load_private_keys(&[1])
        .await
        .run(ScriptOutcome::OkBroadcast)
        .assert_nonce_increment(&[(0, 2), (1, 1)])
        .await;
}

// Resume reports a failed signer-collecting run from `setUp` or `run`, and only fails if signers
// are still missing.
#[forgetest_init]
async fn resume_reports_failed_signer_rerun(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();
    let private_key = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
    let script = prj.add_script(
        "ResumeRerun.s.sol",
        r#"
import "forge-std/Script.sol";

contract ResumeRerunTarget {}

contract ResumeRerun is Script {
    uint256 key;

    function setUp() public {
        key = vm.envUint("RESUME_RERUN_PK");
    }

    function run() external {
        vm.startBroadcast(key);
        new ResumeRerunTarget();
        vm.stopBroadcast();
        require(vm.envOr("RESUME_RERUN_GO", false), "resume gate closed");
    }
}
"#,
    );

    cmd.forge_fuse().arg("script").arg(&script).args(["--rpc-url", &rpc]);
    cmd.env("RESUME_RERUN_PK", private_key);
    cmd.env("RESUME_RERUN_GO", "true");
    cmd.assert_success();

    // `setUp` fails before the signer is reached.
    cmd.forge_fuse().arg("script").arg(&script).args(["--rpc-url", &rpc, "--resume"]);
    cmd.assert_failure().stderr_eq(str![[r#"
Error: No associated wallet for addresses: [0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266]. Unlocked wallets: []
Resume re-ran the script to collect signers, but it failed: vm.envUint: environment variable "RESUME_RERUN_PK" not found

"#]]);

    // `run` fails after the signer is collected, so resume still broadcasts.
    cmd.forge_fuse().arg("script").arg(&script).args(["--rpc-url", &rpc, "--resume"]);
    cmd.env("RESUME_RERUN_PK", private_key);
    cmd.assert_success().stderr_eq(str![[r#"
Warning: Resume re-ran the script to collect signers, but it failed: resume gate closed

Deployed contracts (chain 31337):
  ResumeRerunTarget  0x5FbDB2315678afecb367f032d93F642f64180aa3

"#]]);
    let sender = address!("0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266");
    assert_eq!(handle.http_provider().get_transaction_count(sender).await.unwrap(), 1);
}

#[forgetest]
async fn can_deploy_broadcast_wrap(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let mut tester = ScriptTester::new_broadcast(cmd, &handle.http_endpoint(), prj.root());

    tester
        .add_deployer(2)
        .load_private_keys(&[0, 1, 2])
        .await
        .add_sig("BroadcastTest", "deployOther()")
        .simulate(ScriptOutcome::OkSimulation)
        .broadcast(ScriptOutcome::OkBroadcast)
        .assert_nonce_increment(&[(0, 4), (1, 4), (2, 1)])
        .await;
}

#[forgetest]
async fn panic_no_deployer_set(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let mut tester = ScriptTester::new_broadcast(cmd, &handle.http_endpoint(), prj.root());

    tester
        .load_private_keys(&[0, 1])
        .await
        .add_sig("BroadcastTest", "deployOther()")
        .simulate(ScriptOutcome::WarnSpecifyDeployer)
        .broadcast(ScriptOutcome::MissingSender);
}

#[forgetest]
async fn can_deploy_no_arg_broadcast(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let mut tester = ScriptTester::new_broadcast(cmd, &handle.http_endpoint(), prj.root());

    tester
        .add_deployer(0)
        .load_private_keys(&[0])
        .await
        .add_sig("BroadcastTest", "deployNoArgs()")
        .simulate(ScriptOutcome::OkSimulation)
        .broadcast(ScriptOutcome::OkBroadcast)
        .assert_nonce_increment(&[(0, 3)])
        .await;
}

#[forgetest]
async fn can_deploy_with_create2(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let mut tester = ScriptTester::new_broadcast(cmd, &handle.http_endpoint(), prj.root());

    // Prepare CREATE2 Deployer
    api.anvil_set_code(
        foundry_evm::constants::DEFAULT_CREATE2_DEPLOYER,
        Bytes::from_static(foundry_evm::constants::DEFAULT_CREATE2_DEPLOYER_RUNTIME_CODE),
    )
    .await
    .unwrap();

    tester
        .add_deployer(0)
        .load_private_keys(&[0])
        .await
        .add_sig("BroadcastTestNoLinking", "deployCreate2()")
        .simulate(ScriptOutcome::OkSimulation)
        .broadcast(ScriptOutcome::OkBroadcast)
        .assert_nonce_increment(&[(0, 2)])
        .await
        // Running again results in error, since we're repeating the salt passed to CREATE2
        .run(ScriptOutcome::ScriptFailed);
}

#[forgetest]
async fn can_deploy_with_custom_create2(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let mut tester = ScriptTester::new_broadcast(cmd, &handle.http_endpoint(), prj.root());
    let create2 = address!("0x0000000000000000000000000000000000b4956c");

    // Prepare CREATE2 Deployer
    api.anvil_set_code(
        create2,
        Bytes::from_static(foundry_evm::constants::DEFAULT_CREATE2_DEPLOYER_RUNTIME_CODE),
    )
    .await
    .unwrap();

    tester
        .add_deployer(0)
        .load_private_keys(&[0])
        .await
        .add_create2_deployer(create2)
        .add_sig("BroadcastTestNoLinking", "deployCreate2(address)")
        .arg(&create2.to_string())
        .simulate(ScriptOutcome::OkSimulation)
        .broadcast(ScriptOutcome::OkBroadcast)
        .assert_nonce_increment(&[(0, 2)])
        .await;
}

#[forgetest]
async fn can_deploy_with_custom_create2_notmatched_bytecode(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let mut tester = ScriptTester::new_broadcast(cmd, &handle.http_endpoint(), prj.root());
    let create2 = address!("0x0000000000000000000000000000000000b4956c");

    // Prepare CREATE2 Deployer
    api.anvil_set_code(
        create2,
        bytes!("7fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffe03601600081602082378035828234f58015156039578182fd5b8082525050506014600cef"),
    )
    .await
    .unwrap();

    tester
        .add_deployer(0)
        .load_private_keys(&[0])
        .await
        .add_create2_deployer(create2)
        .add_sig("BroadcastTestNoLinking", "deployCreate2()")
        .simulate(ScriptOutcome::ScriptFailed)
        .broadcast(ScriptOutcome::ScriptFailed);
}

#[forgetest]
async fn cannot_deploy_with_nonexist_create2(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let mut tester = ScriptTester::new_broadcast(cmd, &handle.http_endpoint(), prj.root());
    let create2 = address!("0x0000000000000000000000000000000000b4956c");

    tester
        .add_deployer(0)
        .load_private_keys(&[0])
        .await
        .add_create2_deployer(create2)
        .add_sig("BroadcastTestNoLinking", "deployCreate2()")
        .simulate(ScriptOutcome::ScriptFailed)
        .broadcast(ScriptOutcome::ScriptFailed);
}

// Tests that broadcast salted creates go through the CREATE2 factory on Optimism, with Ethereum as
// the control.
// <https://github.com/foundry-rs/foundry/issues/18048>
#[forgetest]
fn broadcast_create2_uses_factory_on_optimism(prj: _, cmd: _) {
    prj.add_script(
        "Create2Factory.s.sol",
        r#"
interface Vm {
    function startBroadcast() external;
    function stopBroadcast() external;
    function computeCreate2Address(bytes32 salt, bytes32 initCodeHash) external pure returns (address);
}

contract C {}

contract Create2Factory {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function run() external {
        vm.startBroadcast();
        address deployed = address(new C{salt: 0}());
        vm.stopBroadcast();
        require(
            deployed == vm.computeCreate2Address(0, keccak256(type(C).creationCode)),
            "not deployed through the CREATE2 factory"
        );
    }
}
"#,
    );

    for network in ["ethereum", "optimism"] {
        cmd.forge_fuse()
            .args(["script", "script/Create2Factory.s.sol:Create2Factory", "--network", network])
            .assert_success();
    }
}

async fn deploy_many(root: &Path, cmd: TestCommand, config: NodeConfig) {
    let (_api, handle) = spawn(config).await;
    let mut tester = ScriptTester::new_broadcast(cmd, &handle.http_endpoint(), root);

    tester
        .load_private_keys(&[0])
        .await
        .add_sig("BroadcastTestNoLinking", "deployMany()")
        .simulate(ScriptOutcome::OkSimulation)
        .broadcast(ScriptOutcome::OkBroadcast)
        .assert_nonce_increment(&[(0, 25)])
        .await;
}

#[forgetest]
async fn can_deploy_and_simulate_25_txes_concurrently(prj: _, cmd: _) {
    deploy_many(prj.root(), cmd, NodeConfig::test()).await;
}

// <https://github.com/foundry-rs/foundry/issues/17264>.
#[forgetest]
async fn can_deploy_25_txes_concurrently_across_full_blocks(prj: _, cmd: _) {
    // Only a few of the deployments fit into one block, the rest must be mined in later blocks.
    deploy_many(prj.root(), cmd, NodeConfig::test().with_gas_limit(Some(1_000_000))).await;
}

#[forgetest]
async fn can_deploy_25_txes_concurrently_with_interval_mining(prj: _, cmd: _) {
    // The batch is only mined on the next interval tick.
    let config = NodeConfig::test().with_blocktime(Some(Duration::from_secs(1)));
    deploy_many(prj.root(), cmd, config).await;
}

#[forgetest]
async fn can_deploy_25_txes_concurrently_with_mixed_mining(prj: _, cmd: _) {
    // The chain keeps advancing on the interval while the batch is mined instantly.
    let config = NodeConfig::test().with_mixed_mining(true, Some(Duration::from_secs(1)));
    deploy_many(prj.root(), cmd, config).await;
}

// <https://github.com/foundry-rs/foundry/issues/16851>.
#[forgetest]
async fn fork_nested_broadcast_nonces(prj: _, cmd: _) {
    prj.add_script(
        "NestedBroadcast.s.sol",
        r#"
interface Vm {
    function startBroadcast(address sender) external;
    function stopBroadcast() external;
}

contract Counter {
    uint256 public value;

    function set(uint256 newValue) external {
        value = newValue;
    }
}

contract SubScript {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function run(address sender) external {
        vm.startBroadcast(sender);
        Counter counter = new Counter{salt: bytes32(uint256(1))}();
        counter.set(7);
        new Counter();
        vm.stopBroadcast();
    }
}

contract NestedBroadcast {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function run() external {
        address sender = msg.sender;
        vm.startBroadcast(sender);
        Counter counter = new Counter();
        vm.stopBroadcast();

        new SubScript().run(sender);

        vm.startBroadcast(sender);
        counter.set(9);
        new Counter();
        vm.stopBroadcast();
    }
}
"#,
    );

    for isolate in [true, false] {
        prj.update_config(|config| config.isolate = isolate);
        let (_api, handle) = spawn(NodeConfig::test().with_auto_impersonate(true)).await;
        let sender = handle.dev_accounts().next().unwrap();
        cmd.forge_fuse()
            .args([
                "script",
                "script/NestedBroadcast.s.sol:NestedBroadcast",
                "--rpc-url",
                &handle.http_endpoint(),
                "--broadcast",
                "--slow",
                "--unlocked",
                "--sender",
                &sender.to_string(),
            ])
            .assert_success();

        let path = prj.root().join("broadcast/NestedBroadcast.s.sol/31337/run-latest.json");
        let sequence: ScriptSequence<Ethereum> = foundry_common::fs::read_json_file(&path).unwrap();
        assert_eq!(sequence.transactions.len(), 6);
        assert_eq!(sequence.receipts.len(), 6);
        for (nonce, transaction) in sequence.transactions.iter().enumerate() {
            assert_eq!(transaction.transaction.nonce(), Some(nonce as u64));
        }
        let provider = handle.http_provider();
        assert_eq!(provider.get_transaction_count(sender).await.unwrap(), 6);
        assert!(!provider.get_code_at(sender.create(3)).await.unwrap().is_empty());
    }
}

#[forgetest]
async fn broadcast_records_hashes_in_submission_order(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let upstream = handle.http_endpoint();
    let client = reqwest::Client::new();
    let submissions = std::sync::Arc::new(AtomicUsize::new(0));
    let release_first = std::sync::Arc::new(tokio::sync::Notify::new());
    let app = Router::new().fallback(move |body: BodyBytes| {
        let upstream = upstream.clone();
        let client = client.clone();
        let submissions = submissions.clone();
        let release_first = release_first.clone();
        async move {
            let request: Value = serde_json::from_slice(&body).unwrap();
            let position = (request["method"] == "eth_sendRawTransaction")
                .then(|| submissions.fetch_add(1, Ordering::SeqCst));
            let response = client
                .post(upstream)
                .header("content-type", "application/json")
                .body(body)
                .send()
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap();
            if position == Some(0) {
                release_first.notified().await;
                // Let the later submission's response reach the broadcaster first.
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            } else if position == Some(1) {
                release_first.notify_one();
            }
            response
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let proxy = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    ScriptTester::new_broadcast(cmd, &endpoint, prj.root())
        .load_private_keys(&[0])
        .await
        .add_sig("BroadcastTestNoLinking", "deployMany()")
        .simulate(ScriptOutcome::OkSimulation)
        .broadcast(ScriptOutcome::OkBroadcast);
    let path = prj.root().join("broadcast/Broadcast.t.sol/31337/deployMany-latest.json");
    let sequence: ScriptSequence<Ethereum> = foundry_common::fs::read_json_file(&path).unwrap();
    assert_eq!(sequence.transactions.len(), 25);
    let client = reqwest::Client::new();
    for (nonce, transaction) in sequence.transactions.iter().enumerate() {
        let response: Value = client
            .post(handle.http_endpoint())
            .json(&serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "eth_getTransactionByHash",
                "params": [transaction.hash.unwrap()]
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(response["result"]["nonce"], format!("0x{nonce:x}"));
    }
    proxy.abort();
}

#[forgetest]
async fn fork_script_reuses_chain_ids(prj: _, cmd: _) {
    static CHAIN_ID_REQUESTS: AtomicUsize = AtomicUsize::new(0);
    CHAIN_ID_REQUESTS.store(0, Ordering::Relaxed);

    let (_api, handle) = spawn(NodeConfig::test()).await;
    let upstream = handle.http_endpoint();
    let client = reqwest::Client::new();
    let app = Router::new().fallback(move |body: BodyBytes| {
        let upstream = upstream.clone();
        let client = client.clone();
        async move {
            let request: Value = serde_json::from_slice(&body).unwrap();
            if request.get("method").and_then(Value::as_str) == Some("eth_chainId") {
                CHAIN_ID_REQUESTS.fetch_add(1, Ordering::Relaxed);
            }
            client
                .post(upstream)
                .header("content-type", "application/json")
                .body(body)
                .send()
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let _proxy = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    ScriptTester::new_broadcast(cmd, &endpoint, prj.root())
        .add_deployer(0)
        .add_sig("ScriptAdditionalContracts", "run()")
        .args(&["--chain", "1"])
        .simulate(ScriptOutcome::OkSimulation);

    assert_eq!(CHAIN_ID_REQUESTS.load(Ordering::Relaxed), 2);
    assert_eq!(latest_dry_run_sequence(prj.root()).chain, 31337);
}

#[forgetest]
async fn can_deploy_and_simulate_mixed_broadcast_modes(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let mut tester = ScriptTester::new_broadcast(cmd, &handle.http_endpoint(), prj.root());

    tester
        .load_private_keys(&[0])
        .await
        .add_sig("BroadcastMix", "deployMix()")
        .simulate(ScriptOutcome::OkSimulation)
        .broadcast(ScriptOutcome::OkBroadcast)
        .assert_nonce_increment(&[(0, 15)])
        .await;
}

#[forgetest]
async fn deploy_with_setup(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let mut tester = ScriptTester::new_broadcast(cmd, &handle.http_endpoint(), prj.root());

    tester
        .load_private_keys(&[0])
        .await
        .add_sig("BroadcastTestSetup", "run()")
        .simulate(ScriptOutcome::OkSimulation)
        .broadcast(ScriptOutcome::OkBroadcast)
        .assert_nonce_increment(&[(0, 6)])
        .await;
}

#[forgetest]
async fn fail_broadcast_staticcall(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let mut tester = ScriptTester::new_broadcast(cmd, &handle.http_endpoint(), prj.root());

    tester
        .load_private_keys(&[0])
        .await
        .add_sig("BroadcastTestNoLinking", "errorStaticCall()")
        .simulate(ScriptOutcome::StaticCallNotAllowed);
}

#[forgetest]
async fn check_broadcast_log(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let mut tester = ScriptTester::new_broadcast(cmd, &handle.http_endpoint(), prj.root());

    // Prepare CREATE2 Deployer
    let addr = address!("0x4e59b44847b379578588920ca78fbf26c0b4956c");
    let code = hex::decode("7fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffe03601600081602082378035828234f58015156039578182fd5b8082525050506014600cf3").expect("Could not decode create2 deployer init_code").into();
    api.anvil_set_code(addr, code).await.unwrap();

    tester
        .load_private_keys(&[0])
        .await
        .add_sig("BroadcastTestSetup", "run()")
        .simulate(ScriptOutcome::OkSimulation)
        .broadcast(ScriptOutcome::OkBroadcast)
        .assert_nonce_increment(&[(0, 6)])
        .await;

    // Uncomment to recreate the broadcast log
    // std::fs::copy(
    //     "broadcast/Broadcast.t.sol/31337/run-latest.json",
    //     PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../testdata/fixtures/broadcast.
    // log. json" ), );

    // Check broadcast logs
    // Ignore timestamp, blockHash, blockNumber, cumulativeGasUsed, effectiveGasPrice,
    // transactionIndex and logIndex values since they can change in between runs
    let re = Regex::new(r#"((timestamp":).[0-9]*)|((blockHash":).*)|((blockNumber":).*)|((cumulativeGasUsed":).*)|((effectiveGasPrice":).*)|((transactionIndex":).*)|((logIndex":).*)"#).unwrap();

    let fixtures_log = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../testdata/fixtures/broadcast.log.json"),
    )
    .unwrap();
    let _fixtures_log = re.replace_all(&fixtures_log, "");

    let run_log =
        std::fs::read_to_string("broadcast/Broadcast.t.sol/31337/run-latest.json").unwrap();
    let _run_log = re.replace_all(&run_log, "");

    // similar_asserts::assert_eq!(fixtures_log, run_log);

    // Uncomment to recreate the sensitive log
    // std::fs::copy(
    //     "cache/Broadcast.t.sol/31337/run-latest.json",
    //     PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    //         .join("../../testdata/fixtures/broadcast.sensitive.log.json"),
    // );

    // Check sensitive logs
    // Ignore port number and recovery generation since they can change in between runs.
    let re = Regex::new(r#":[0-9]+|0x[0-9a-f]{64}"#).unwrap();

    let fixtures_log = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../testdata/fixtures/broadcast.sensitive.log.json"),
    )
    .unwrap();
    let fixtures_log = re.replace_all(&fixtures_log, "");

    let run_log = std::fs::read_to_string("cache/Broadcast.t.sol/31337/run-latest.json").unwrap();
    let run_log = re.replace_all(&run_log, "");

    // Clean up carriage return OS differences
    let fixtures_log = fixtures_log.replace("\r\n", "\n");
    let run_log = run_log.replace("\r\n", "\n");

    similar_asserts::assert_eq!(fixtures_log.trim_end(), run_log.trim_end());
}

#[forgetest]
async fn test_default_sender_balance(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let mut tester = ScriptTester::new_broadcast(cmd, &handle.http_endpoint(), prj.root());

    // Expect the default sender to have uint256.max balance.
    tester
        .add_sig("TestInitialBalance", "runDefaultSender()")
        .simulate(ScriptOutcome::OkSimulation);
}

#[forgetest]
async fn test_custom_sender_balance(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let mut tester = ScriptTester::new_broadcast(cmd, &handle.http_endpoint(), prj.root());

    // Expect the sender to have its starting balance.
    tester
        .add_deployer(0)
        .add_sig("TestInitialBalance", "runCustomSender()")
        .simulate(ScriptOutcome::OkSimulation);
}

// <https://github.com/foundry-rs/foundry/issues/3887>
#[forgetest_init]
async fn broadcast_log_includes_full_function_abi(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let script = prj.add_script(
        "FullSignature.s.sol",
        r#"
interface Vm {
    function startBroadcast() external;
    function stopBroadcast() external;
}

contract Target {
    uint256 configuredAmount;
    address configuredRecipient;

    function configure(uint256 amount, address recipient)
        external
        returns (bool accepted)
    {
        configuredAmount = amount;
        configuredRecipient = recipient;
        return amount > 0 && recipient != address(0);
    }
}

contract SignatureScript {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function run() external {
        vm.startBroadcast();
        Target target = new Target();
        target.configure(1, address(1));
        vm.stopBroadcast();
    }
}
"#,
    );

    cmd.forge_fuse()
        .arg("script")
        .arg(script)
        .args(["--tc", "SignatureScript", "--rpc-url", &handle.http_endpoint()])
        .assert_success();

    let run_latest = foundry_common::fs::json_files(&prj.root().join("broadcast"))
        .find(|path| path.ends_with("run-latest.json"))
        .expect("No broadcast artifacts");
    let sequence: ScriptSequence<Ethereum> =
        foundry_common::fs::read_json_file(&run_latest).unwrap();

    assert_eq!(sequence.transactions.len(), 2);
    assert_eq!(sequence.transactions[1].function.as_deref(), Some("configure(uint256,address)"));
    assert_eq!(
        sequence.transactions[1].function_abi.as_deref(),
        Some("function configure(uint256 amount, address recipient) returns (bool accepted)")
    );
}

fn init_script_project(prj: &TestProject, cmd: &mut TestCommand) {
    cmd.args(["init", "--force"]).arg(prj.root()).assert_success().stdout_eq(str![""]).stderr_eq(
        str![[r#"
Warning: Target directory is not empty, but `--force` was specified
Initializing [..]...
Installing forge-std in [..] (url: https://github.com/foundry-rs/forge-std, tag: None)
...
    Installed forge-std[..]
    Initialized forge project

"#]],
    );
}

// <https://github.com/foundry-rs/foundry/issues/3053>
#[forgetest]
async fn can_execute_script_with_arguments(prj: _, cmd: _) {
    let arguments = deployment_arguments(&prj, &mut cmd, r#"
import "forge-std/Script.sol";

struct Point {
    uint256 x;
    uint256 y;
}

contract A {
    address a;
    uint b;
    int c;
    bytes32 d;
    bool e;
    bytes f;
    Point g;
    string h;

  constructor(address _a, uint _b, int _c, bytes32 _d, bool _e, bytes memory _f, Point memory _g, string memory _h) {
    a = _a;
    b = _b;
    c = _c;
    d = _d;
    e = _e;
    f = _f;
    g = _g;
    h = _h;
  }
}

contract Script0 is Script {
  function run() external {
    vm.broadcast();

    new A(msg.sender, 2 ** 32, -1 * (2 ** 32), keccak256(abi.encode(1)), true, "abcdef", Point(10, 99), "hello");
  }
}
   "#).await;
    assert_eq!(
        arguments,
        [
            "0x00a329c0648769A73afAc7F9381E08FB43dBEA72",
            "4294967296",
            "-4294967296",
            "0xb10e2d527612073b26eecdfd717e6a320cf44b4afac2b0732d9fcbe2b7fa0cf6",
            "true",
            "0x616263646566",
            "(10, 99)",
            "hello",
        ]
    );
}

// test we output arguments <https://github.com/foundry-rs/foundry/issues/3053>
#[forgetest]
async fn can_execute_script_with_arguments_nested_deploy(prj: _, cmd: _) {
    let arguments = deployment_arguments(
        &prj,
        &mut cmd,
        r#"
import "forge-std/Script.sol";

contract A {
  address a;
  uint b;
  int c;
  bytes32 d;
  bool e;
  bytes f;
  string g;

  constructor(address _a, uint _b, int _c, bytes32 _d, bool _e, bytes memory _f, string memory _g) {
    a = _a;
    b = _b;
    c = _c;
    d = _d;
    e = _e;
    f = _f;
    g = _g;
  }
}

contract B {
  constructor(address _a, uint _b, int _c, bytes32 _d, bool _e, bytes memory _f, string memory _g) {
    new A(_a, _b, _c, _d, _e, _f, _g);
  }
}

contract Script0 is Script {
  function run() external {
    vm.broadcast();
    new B(msg.sender, 2 ** 32, -1 * (2 ** 32), keccak256(abi.encode(1)), true, "abcdef", "hello");
  }
}
   "#,
    )
    .await;
    assert_eq!(
        arguments,
        [
            "0x00a329c0648769A73afAc7F9381E08FB43dBEA72",
            "4294967296",
            "-4294967296",
            "0xb10e2d527612073b26eecdfd717e6a320cf44b4afac2b0732d9fcbe2b7fa0cf6",
            "true",
            "0x616263646566",
            "hello",
        ]
    );
}

async fn deployment_arguments(
    prj: &TestProject,
    cmd: &mut TestCommand,
    source: &str,
) -> Vec<String> {
    init_script_project(prj, cmd);
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let script = prj.add_script("Counter.s.sol", source);

    cmd
        .forge_fuse()
        .arg("script")
        .arg(script)
        .args([
            "--tc",
            "Script0",
            "--sender",
            "0x00a329c0648769A73afAc7F9381E08FB43dBEA72",
            "--rpc-url",
            handle.http_endpoint().as_str(),
        ])
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
...
Script ran successfully.

## Setting up 1 EVM.

==========================

Chain 31337

[ESTIMATED_MAX_FEE_PER_GAS]
[ESTIMATED_BASE_FEE_PER_GAS]
[ESTIMATED_PRIORITY_FEE_PER_GAS]

[ESTIMATED_TOTAL_GAS_USED]

[ESTIMATED_AMOUNT_REQUIRED]

==========================

SIMULATION COMPLETE. To broadcast these transactions, add --broadcast and wallet configuration(s) to the previous command. See forge script --help for more.

[SAVED_TRANSACTIONS]

[SAVED_SENSITIVE_VALUES]


"#]]);

    let mut sequence = latest_dry_run_sequence(prj.root());
    assert_eq!(sequence.transactions.len(), 1);
    sequence.transactions.pop_front().unwrap().arguments.unwrap()
}

// checks that skipping build
#[forgetest_init]
fn can_execute_script_and_skip_contracts(prj: _, cmd: _) {
    let script = prj.add_source(
        "Foo",
        r#"
contract Demo {
    event log_string(string);
    function run() external returns (uint256 result, uint8) {
        emit log_string("script ran");
        return (255, 3);
    }
}"#,
    );
    cmd.arg("script")
        .arg(script)
        .args(["--skip", "tests", "--skip", TEMPLATE_CONTRACT])
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Script ran successfully.
[GAS]

== Return ==
result: uint256 255
1: uint8 3

== Logs ==
  script ran

"#]]);
}

#[forgetest]
async fn can_run_script_with_empty_setup(prj: _, cmd: _) {
    let mut tester = ScriptTester::new_broadcast_without_endpoint(cmd, prj.root());

    tester.add_sig("BroadcastEmptySetUp", "run()").simulate(ScriptOutcome::OkNoEndpoint);
}

#[forgetest]
async fn does_script_override_correctly(prj: _, cmd: _) {
    let mut tester = ScriptTester::new_broadcast_without_endpoint(cmd, prj.root());

    tester.add_sig("CheckOverrides", "run()").simulate(ScriptOutcome::OkNoEndpoint);
}

#[forgetest]
async fn assert_tx_origin_is_not_overwritten(prj: _, cmd: _) {
    init_script_project(&prj, &mut cmd);

    let script = prj.add_script(
        "ScriptTxOrigin.s.sol",
        r#"
import { Script } from "forge-std/Script.sol";

contract ScriptTxOrigin is Script {
    function run() public {
        uint256 pk = 0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80;
        vm.startBroadcast(pk); // 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266

        ContractA contractA = new ContractA();
        ContractB contractB = new ContractB();

        contractA.test(address(contractB));
        contractB.method(0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266);

        require(tx.origin == 0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38);
        vm.stopBroadcast();
    }
}

contract ContractA {
    function test(address _contractB) public {
        require(msg.sender == 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266, "sender 1");
        require(tx.origin == 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266, "origin 1");
        ContractB contractB = ContractB(_contractB);
        ContractC contractC = new ContractC();
        require(msg.sender == 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266, "sender 2");
        require(tx.origin == 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266, "origin 2");
        contractB.method(address(this));
        contractC.method(address(this));
        require(msg.sender == 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266, "sender 3");
        require(tx.origin == 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266, "origin 3");
    }
}

contract ContractB {
    function method(address sender) public view {
        require(msg.sender == sender, "sender");
        require(tx.origin == 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266, "origin");
    }
}

contract ContractC {
    function method(address sender) public view {
        require(msg.sender == sender, "sender");
        require(tx.origin == 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266, "origin");
    }
}
   "#,
    );

    cmd.forge_fuse()
        .arg("script")
        .arg(script)
        .args(["--tc", "ScriptTxOrigin"])
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Script ran successfully.
[GAS]

If you wish to simulate on-chain transactions pass a RPC URL.

"#]]);
}

#[forgetest]
async fn assert_can_create_multiple_contracts_with_correct_nonce(prj: _, cmd: _) {
    init_script_project(&prj, &mut cmd);

    let script = prj.add_script(
        "ScriptTxOrigin.s.sol",
        r#"
import {Script, console} from "forge-std/Script.sol";

contract Contract {
  constructor() {
    console.log(tx.origin);
  }
}

contract SubContract {
  constructor() {
    console.log(tx.origin);
  }
}

contract BadContract {
  constructor() {
    new SubContract();
    console.log(tx.origin);
  }
}
contract NestedCreate is Script {
  function run() public {
    address sender = address(uint160(uint(keccak256("woops"))));

    vm.broadcast(sender);
    new BadContract();

    vm.broadcast(sender);
    new Contract();
  }
}
   "#,
    );

    cmd.forge_fuse()
        .arg("script")
        .arg(script)
        .args(["--tc", "NestedCreate"])
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Script ran successfully.
[GAS]

== Logs ==
  0x159E2f2F1C094625A2c6c8bF59526d91454c2F3c
  0x159E2f2F1C094625A2c6c8bF59526d91454c2F3c
  0x159E2f2F1C094625A2c6c8bF59526d91454c2F3c

If you wish to simulate on-chain transactions pass a RPC URL.

"#]]);
}

#[forgetest]
async fn assert_can_detect_target_contract_with_interfaces(prj: _, cmd: _) {
    let script = prj.add_script(
        "ScriptWithInterface.s.sol",
        r#"
contract Script {
  function run() external {}
}

interface Interface {}
            "#,
    );

    cmd.arg("script").arg(script).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Script ran successfully.
[GAS]

"#]]);
}

#[forgetest]
async fn assert_can_detect_unlinked_target_with_libraries(prj: _, cmd: _) {
    let script = prj.add_script(
        "ScriptWithExtLib.s.sol",
        r#"
library Lib {
    function f() public {}
}

contract Script {
    function run() external {
        Lib.f();
    }
}
            "#,
    );

    cmd.arg("script").arg(script).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Script ran successfully.
[GAS]

If you wish to simulate on-chain transactions pass a RPC URL.

"#]]);
}

#[forgetest]
async fn assert_can_resume_with_additional_contracts(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let mut tester = ScriptTester::new_broadcast(cmd, &handle.http_endpoint(), prj.root());

    tester
        .add_deployer(0)
        .add_sig("ScriptAdditionalContracts", "run()")
        .broadcast(ScriptOutcome::MissingWallet)
        .load_private_keys(&[0])
        .await
        .resume(ScriptOutcome::OkBroadcast);
}

#[forgetest_init]
async fn can_detect_contract_when_multiple_versions(prj: _, cmd: _) {
    prj.add_script(
        "A.sol",
        &format!(
            r#"
pragma solidity {SOLC_VERSION};
import "./B.sol";

contract ScriptA {{}}
"#
        ),
    );

    prj.add_script(
        "B.sol",
        &format!(
            r#"
pragma solidity >={OTHER_SOLC_VERSION} <={SOLC_VERSION};
import 'forge-std/Script.sol';

contract ScriptB is Script {{
    function run() external {{
        vm.broadcast();
        address(0).call("");
    }}
}}
"#
        ),
    );

    prj.add_script(
        "C.sol",
        &format!(
            r#"
pragma solidity {OTHER_SOLC_VERSION};
import "./B.sol";

contract ScriptC {{}}
"#
        ),
    );

    let mut tester = ScriptTester::new(cmd, None, prj.root(), "script/B.sol");
    tester.cmd.forge_fuse().args(["script", "script/B.sol"]);
    tester.simulate(ScriptOutcome::OkNoEndpoint);
}

#[forgetest_init]
async fn can_sign_with_script_wallet_single(prj: _, cmd: _) {
    let mut tester = ScriptTester::new_broadcast_without_endpoint(cmd, prj.root());
    tester
        .add_sig("ScriptSign", "run()")
        .load_private_keys(&[0])
        .await
        .simulate(ScriptOutcome::OkNoEndpoint);
}

#[forgetest]
async fn can_sign_with_script_wallet_multiple(prj: _, cmd: _) {
    let mut tester = ScriptTester::new_broadcast_without_endpoint(cmd, prj.root());
    let acc = tester.accounts_pub[0].to_checksum(None);
    tester
        .add_sig("ScriptSign", "run(address)")
        .arg(&acc)
        .load_private_keys(&[0, 1, 2])
        .await
        .simulate(ScriptOutcome::OkRun);
}

#[forgetest]
async fn fails_with_function_name_and_overloads(prj: _, cmd: _) {
    let script = prj.add_script(
        "Script.s.sol",
        r#"
contract Script {
    function run() external {}

    function run(address,uint256) external {}
}
            "#,
    );

    cmd.arg("script").args([&script.to_string_lossy(), "--sig", "run"]);
    cmd.assert_failure().stderr_eq(str![[r#"
Error: Multiple functions with the same name `run` found in the ABI

"#]]);
}

#[forgetest]
async fn can_decode_custom_errors(prj: _, cmd: _) {
    init_script_project(&prj, &mut cmd);

    let script = prj.add_script(
        "CustomErrorScript.s.sol",
        r#"
import { Script } from "forge-std/Script.sol";

contract ContractWithCustomError {
    error CustomError();

    constructor() {
        revert CustomError();
    }
}

contract CustomErrorScript is Script {
    ContractWithCustomError test;

    function run() public {
        test = new ContractWithCustomError();
    }
}
"#,
    );

    cmd.forge_fuse().arg("script").arg(script).args(["--tc", "CustomErrorScript"]);
    cmd.assert_failure().stderr_eq(str![[r#"
Error: script failed: CustomError()

"#]]);
}

// https://github.com/foundry-rs/foundry/issues/7620
#[forgetest_init]
async fn can_run_zero_base_fee(prj: _, cmd: _) {
    prj.add_script(
        "Foo",
        r#"
import "forge-std/Script.sol";

contract SimpleScript is Script {
    function run() external returns (bool success) {
        vm.startBroadcast();
        (success, ) = address(0).call("");
    }
}
   "#,
    );

    let node_config = NodeConfig::test().with_base_fee(Some(0));
    let (_api, handle) = spawn(node_config).await;
    let dev = handle.dev_accounts().next().unwrap();

    // Firstly run script with non-zero gas prices to ensure that eth_feeHistory contains non-zero
    // values.
    cmd.args([
        "script",
        "SimpleScript",
        "--fork-url",
        &handle.http_endpoint(),
        "--sender",
        format!("{dev:?}").as_str(),
        "--broadcast",
        "--unlocked",
        "--with-gas-price",
        "2000000",
        "--priority-gas-price",
        "100000",
        "--non-interactive",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
...
Script ran successfully.

== Return ==
success: bool true

## Setting up 1 EVM.

==========================

Chain 31337

[ESTIMATED_GAS_PRICE]

[ESTIMATED_TOTAL_GAS_USED]

[ESTIMATED_AMOUNT_REQUIRED]

==========================


==========================

ONCHAIN EXECUTION COMPLETE & SUCCESSFUL.

[SAVED_TRANSACTIONS]

[SAVED_SENSITIVE_VALUES]


"#]]).stderr_eq(str![[r#"
Warning: Script contains a transaction to 0x0000000000000000000000000000000000000000 which does not contain any code.

"#]]);

    // Ensure that we can correctly estimate gas when base fee is zero but priority fee is not.
    cmd.forge_fuse()
        .args([
            "script",
            "SimpleScript",
            "--fork-url",
            &handle.http_endpoint(),
            "--sender",
            format!("{dev:?}").as_str(),
            "--broadcast",
            "--unlocked",
            "--non-interactive",
        ])
        .assert_success()
        .stdout_eq(str![[r#"
No files changed, compilation skipped
...
Script ran successfully.

== Return ==
success: bool true

## Setting up 1 EVM.

==========================

Chain 31337

[ESTIMATED_MAX_FEE_PER_GAS]
[ESTIMATED_BASE_FEE_PER_GAS]
[ESTIMATED_PRIORITY_FEE_PER_GAS]

[ESTIMATED_TOTAL_GAS_USED]

[ESTIMATED_AMOUNT_REQUIRED]

==========================


==========================

ONCHAIN EXECUTION COMPLETE & SUCCESSFUL.

[SAVED_TRANSACTIONS]

[SAVED_SENSITIVE_VALUES]


"#]]).stderr_eq(str![[r#"
Warning: Script contains a transaction to 0x0000000000000000000000000000000000000000 which does not contain any code.

"#]]);
}

// Asserts that the script runs with expected non-output using `--quiet` flag
#[forgetest_init]
async fn adheres_to_quiet_flag(prj: _, cmd: _) {
    prj.add_script(
        "Foo",
        r#"
import "forge-std/Script.sol";

contract SimpleScript is Script {
    function run() external returns (bool success) {
        vm.startBroadcast();
        (success, ) = address(0).call("");
    }
}
   "#,
    );

    let (_api, handle) = spawn(NodeConfig::test()).await;

    cmd.args([
        "script",
        "SimpleScript",
        "--fork-url",
        &handle.http_endpoint(),
        "--sender",
        "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266",
        "--broadcast",
        "--unlocked",
        "--non-interactive",
        "--quiet",
    ])
    .assert_empty_stdout();
}

// Asserts that the script runs with expected non-output using `--quiet` flag
#[forgetest_init]
async fn adheres_to_json_flag(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.tracing.verbosity = 4;
        config.tracing.trace_depth = Some(1);
    });
    prj.add_script(
        "Foo",
        r#"
import "forge-std/Script.sol";

contract SimpleScript is Script {
    function run() external returns (bool success) {
        vm.startBroadcast();
        (success, ) = address(0).call("");
    }
}
   "#,
    );

    let (_api, handle) = spawn(NodeConfig::test()).await;

    cmd.args([
        "script",
        "SimpleScript",
        "--fork-url",
        &handle.http_endpoint(),
        "--sender",
        "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266",
        "--broadcast",
        "--unlocked",
        "--non-interactive",
        "--json",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
{"logs":[],"returns":{"success":{"internal_type":"bool","value":"true"}},"success":true,"raw_logs":[],"traces":[["Deployment",{"arena":[{"parent":null,"children":[],"idx":0,"trace":{"depth":0,"success":true,"caller":"0x1804c8ab1f12e6bbf3894d4083f33e07309d1f38","address":"0x5b73c5498c1e3b4dba84de0f1833c4a029d90519","maybe_precompile":false,"selfdestruct_address":null,"selfdestruct_refund_target":null,"selfdestruct_transferred_value":null,"kind":"CREATE","value":"0x0","data":"[..]","output":"[..]","bytecode":null,"gas_used":"{...}","gas_limit":"{...}","gas_refund_counter":0,"status":"Return","steps":[],"step_deltas":[],"decoded":{"label":"SimpleScript","return_data":null,"call_data":null}},"logs":[],"ordering":[]}]}],["Execution",{"arena":[{"parent":null,"children":[1,2],"idx":0,"trace":{"depth":0,"success":true,"caller":"0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266","address":"0x5b73c5498c1e3b4dba84de0f1833c4a029d90519","maybe_precompile":null,"selfdestruct_address":null,"selfdestruct_refund_target":null,"selfdestruct_transferred_value":null,"kind":"CALL","value":"0x0","data":"0xc0406226","output":"0x0000000000000000000000000000000000000000000000000000000000000001","bytecode":null,"gas_used":"{...}","gas_limit":1073720760,"gas_refund_counter":0,"status":"Return","steps":[],"step_deltas":[],"decoded":{"label":"SimpleScript","return_data":"true","call_data":{"signature":"run()","args":[]}}},"logs":[],"ordering":[{"Call":0},{"Call":1}]},{"parent":0,"children":[],"idx":1,"trace":{"depth":1,"success":true,"caller":"0x5b73c5498c1e3b4dba84de0f1833c4a029d90519","address":"0x7109709ecfa91a80626ff3989d68f67f5b1dd12d","maybe_precompile":null,"selfdestruct_address":null,"selfdestruct_refund_target":null,"selfdestruct_transferred_value":null,"kind":"CALL","value":"0x0","data":"0x7fb5297f","output":"0x","bytecode":null,"gas_used":"{...}","gas_limit":1056940999,"gas_refund_counter":0,"status":"Return","steps":[],"step_deltas":[],"decoded":{"label":"VM","return_data":null,"call_data":{"signature":"startBroadcast()","args":[]}}},"logs":[],"ordering":[]},{"parent":0,"children":[],"idx":2,"trace":{"depth":1,"success":true,"caller":"0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266","address":"0x0000000000000000000000000000000000000000","maybe_precompile":null,"selfdestruct_address":null,"selfdestruct_refund_target":null,"selfdestruct_transferred_value":null,"kind":"CALL","value":"0x0","data":"0x","output":"0x","bytecode":null,"gas_used":"{...}","gas_limit":1056940650,"gas_refund_counter":0,"status":"Stop","steps":[],"step_deltas":[],"decoded":{"label":null,"return_data":null,"call_data":null}},"logs":[],"ordering":[]}]}]],"gas_used":"{...}","labeled_addresses":{},"returned":"0x0000000000000000000000000000000000000000000000000000000000000001","address":null,"broadcastable_transactions":[{"from":"0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266","to":"0x0000000000000000000000000000000000000000","value":"0x0","input":"0x","nonce":"0x0","chainId":"0x7a69"}]}
{"chain":31337,"estimated_gas_price":"{...}","estimated_total_gas_used":"{...}","estimated_amount_required":"{...}","token_symbol":"ETH","estimated_max_fee_per_gas":"{...}","estimated_base_fee_per_gas":"{...}","estimated_max_priority_fee_per_gas":"{...}"}
{"chain":"anvil-hardhat","status":"success","tx_hash":"0x4f78afe915fceb282c7625a68eb350bc0bf78acb59ad893e5c62b710a37f3156","contract_address":null,"block_number":1,"gas_used":"{...}","gas_price":"{...}"}
{"status":"success","transactions":"[..]/broadcast/Foo.sol/31337/run-latest.json","sensitive":"[..]/cache/Foo.sol/31337/run-latest.json"}

"#]].is_jsonlines());
}

// `--json` reports the recorded transactions, including when no RPC is given.
#[forgetest]
async fn script_json_broadcastable_transactions_fork(prj: _, cmd: _) {
    prj.add_script(
        "Foo",
        r#"
interface Vm {
    function startBroadcast() external;
}

contract Dummy {}

contract SimpleScript {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function run() external {
        vm.startBroadcast();
        new Dummy();
        (bool success, ) = address(0).call("");
        success;
    }

    function none() external {}
}
   "#,
    );
    let sender = "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266";

    cmd.args(["script", "SimpleScript", "--sig", "none()", "--sender", sender, "--json"])
        .assert_success()
        .stdout_eq(
            str![[r#"
{"logs":[],"returns":{},"success":true,"raw_logs":[],"traces":"{...}","gas_used":"{...}","labeled_addresses":{},"returned":"0x","address":null,"broadcastable_transactions":[]}

"#]]
            .is_jsonlines(),
        );

    // Without an RPC, the sender's nonce starts at 1 and the CREATE has no chain ID.
    cmd.forge_fuse()
        .args(["script", "SimpleScript", "--sender", sender, "--json"])
        .assert_success()
        .stdout_eq(
            str![[r#"
{"logs":[],"returns":{},"success":true,"raw_logs":[],"traces":"{...}","gas_used":"{...}","labeled_addresses":{},"returned":"0x","address":null,"broadcastable_transactions":[{"from":"0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266","to":null,"value":"0x0","input":"{...}","nonce":"0x1"},{"from":"0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266","to":"0x0000000000000000000000000000000000000000","value":"0x0","input":"0x","nonce":"0x2","chainId":"0x7a69"}]}

"#]]
            .is_jsonlines(),
        );

    // With an RPC, every unsigned transaction gets the RPC's chain ID, as in the broadcast file.
    let (_api, handle) = spawn(NodeConfig::test().with_chain_id(Some(1234u64))).await;
    cmd.forge_fuse()
        .args([
            "script",
            "SimpleScript",
            "--fork-url",
            &handle.http_endpoint(),
            "--sender",
            sender,
            "--json",
        ])
        .assert_success()
        .stdout_eq(
            str![[r#"
{"logs":[],"returns":{},"success":true,"raw_logs":[],"traces":"{...}","gas_used":"{...}","labeled_addresses":{},"returned":"0x","address":null,"broadcastable_transactions":[{"from":"0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266","to":null,"value":"0x0","input":"{...}","nonce":"0x0","chainId":"0x4d2"},{"from":"0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266","to":"0x0000000000000000000000000000000000000000","value":"0x0","input":"0x","nonce":"0x1","chainId":"0x4d2"}]}
{"chain":1234,"estimated_gas_price":"{...}","estimated_total_gas_used":"{...}","estimated_amount_required":"{...}","token_symbol":"ETH","estimated_max_fee_per_gas":"{...}","estimated_base_fee_per_gas":"{...}","estimated_max_priority_fee_per_gas":"{...}"}
{"status":"success","transactions":"[..]/broadcast/Foo.sol/1234/dry-run/run-latest.json","sensitive":"[..]/cache/Foo.sol/1234/dry-run/run-latest.json"}

"#]]
            .is_jsonlines(),
        );
}

#[forgetest]
fn script_json_trace_depth_removes_nested_nodes(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.verbosity = 0;
        config.tracing.verbosity = 4;
        config.tracing.trace_depth = Some(0);
    });
    prj.add_script(
        "DepthScript",
        r#"
contract Child {
    function call() external {}
}

contract DepthScript {
    function run() external {
        Child child = new Child();
        child.call();
    }
}
   "#,
    );

    let output =
        cmd.args(["script", "DepthScript", "--json"]).assert_success().get_output().stdout.clone();
    let output: Value = serde_json::from_slice(&output).unwrap();
    let traces = output["traces"].as_array().unwrap();
    assert!(!traces.is_empty());

    for trace in traces {
        let arena = trace[1]["arena"].as_array().unwrap();
        assert_eq!(arena.len(), 1);
        assert!(arena[0]["children"].as_array().unwrap().is_empty());
    }
}

// https://github.com/foundry-rs/foundry/issues/10050
#[forgetest_init]
fn json_trace_uses_pranked_caller(prj: _, cmd: _) {
    prj.add_source(
        "Target",
        r#"
contract Target {
    address public observedCaller;

    function increment() external {
        observedCaller = msg.sender;
    }
}
   "#,
    );
    prj.add_script(
        "PrankTrace",
        r#"
import "forge-std/Script.sol";
import {Target} from "../src/Target.sol";

contract PrankTrace is Script {
    function run() external {
        vm.startPrank(address(0x1234));
        Target target = Target(vm.deployCode("src/Target.sol:Target"));
        target.increment();
        require(target.observedCaller() == address(0x1234));
        vm.stopPrank();
    }
}
   "#,
    );

    let output = cmd
        .args(["script", "PrankTrace", "-vvvv", "--json"])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let output: Value = serde_json::from_slice(&output).unwrap();
    let execution =
        output["traces"].as_array().unwrap().iter().find(|trace| trace[0] == "Execution").unwrap();
    let increment = execution[1]["arena"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["trace"]["data"] == "0xd09de08a")
        .unwrap();
    let deployment = execution[1]["arena"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["trace"]["kind"] == "CREATE")
        .unwrap();

    assert_eq!(increment["trace"]["caller"], "0x0000000000000000000000000000000000001234");
    assert_eq!(deployment["trace"]["caller"], "0x0000000000000000000000000000000000001234");
}

#[forgetest_init]
fn json_trace_uses_pranked_create_caller(prj: _, cmd: _) {
    prj.add_script(
        "PrankCreateTrace",
        r#"
import "forge-std/Script.sol";

contract Target {
    address public creator = msg.sender;
}

contract PrankCreateTrace is Script {
    function run() external {
        vm.startPrank(address(0x1234));
        Target created = new Target();
        Target created2 = new Target{salt: bytes32(uint256(1))}();
        require(created.creator() == address(0x1234));
        require(created2.creator() == address(0x1234));
        vm.stopPrank();
    }
}
   "#,
    );

    let output = cmd
        .args(["script", "PrankCreateTrace", "-vvvv", "--json"])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let output: Value = serde_json::from_slice(&output).unwrap();
    let execution =
        output["traces"].as_array().unwrap().iter().find(|trace| trace[0] == "Execution").unwrap();
    let deployments = execution[1]["arena"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|node| matches!(node["trace"]["kind"].as_str(), Some("CREATE" | "CREATE2")))
        .collect::<Vec<_>>();

    assert_eq!(deployments.len(), 2);
    assert!(deployments.iter().any(|node| node["trace"]["kind"] == "CREATE2"));
    assert!(
        deployments
            .iter()
            .all(|node| node["trace"]["caller"] == "0x0000000000000000000000000000000000001234")
    );
}

// https://github.com/foundry-rs/foundry/pull/7742
#[forgetest_init]
async fn unlocked_no_sender(prj: _, cmd: _) {
    prj.add_script(
        "Foo",
        r#"
import "forge-std/Script.sol";

contract SimpleScript is Script {
    function run() external returns (bool success) {
        vm.startBroadcast(0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266);
        (success, ) = address(0).call("");
    }
}
   "#,
    );

    let (_api, handle) = spawn(NodeConfig::test()).await;

    cmd.args([
        "script",
        "SimpleScript",
        "--fork-url",
        &handle.http_endpoint(),
        "--broadcast",
        "--unlocked",
        "--non-interactive",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
...
Script ran successfully.

== Return ==
success: bool true

## Setting up 1 EVM.

==========================

Chain 31337

[ESTIMATED_MAX_FEE_PER_GAS]
[ESTIMATED_BASE_FEE_PER_GAS]
[ESTIMATED_PRIORITY_FEE_PER_GAS]

[ESTIMATED_TOTAL_GAS_USED]

[ESTIMATED_AMOUNT_REQUIRED]

==========================


==========================

ONCHAIN EXECUTION COMPLETE & SUCCESSFUL.

[SAVED_TRANSACTIONS]

[SAVED_SENSITIVE_VALUES]


"#]]).stderr_eq(str![[r#"
Warning: Script contains a transaction to 0x0000000000000000000000000000000000000000 which does not contain any code.

"#]]);
}

// https://github.com/foundry-rs/foundry/issues/7833
#[forgetest_init]
async fn error_no_create2(prj: _, cmd: _) {
    let (_api, handle) =
        spawn(NodeConfig::test().with_disable_default_create2_deployer(true)).await;

    prj.add_script(
        "Foo",
        r#"
import "forge-std/Script.sol";

contract SimpleContract {}

contract SimpleScript is Script {
    function run() external {
        vm.startBroadcast(0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266);
        new SimpleContract{salt: bytes32(0)}();
    }
}
   "#,
    );

    cmd.args([
        "script",
        "SimpleScript",
        "--fork-url",
        &handle.http_endpoint(),
        "--broadcast",
        "--unlocked",
    ]);

    cmd.assert_failure().stderr_eq(str![[r#"
Error: script failed: missing CREATE2 deployer: 0x4e59b44847b379578588920cA78FbF26c0B4956C

"#]]);
}

#[forgetest_init]
async fn can_switch_forks_in_setup(prj: _, cmd: _) {
    let (_api, handle) =
        spawn(NodeConfig::test().with_disable_default_create2_deployer(true)).await;

    let url = handle.http_endpoint();

    prj.add_script(
        "Foo",
        &r#"
import "forge-std/Script.sol";

contract SimpleScript is Script {
    function setUp() external {
        uint256 initialFork = vm.activeFork();
        vm.createSelectFork("<url>");
        vm.selectFork(initialFork);
    }

    function run() external {
        assert(vm.getNonce(msg.sender) == 0);
    }
}
   "#
        .replace("<url>", &url),
    );

    cmd.args([
        "script",
        "SimpleScript",
        "--fork-url",
        &url,
        "--sender",
        "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful with warnings:
Warning (2018): Function state mutability can be restricted to view
  [FILE]:13:5:
   |
13 |     function run() external {
   |     ^ (Relevant source part starts here and spans across multiple lines).

Script ran successfully.

"#]]);
}

// Asserts that running the same script twice only deploys library once.
#[forgetest]
async fn can_deploy_library_create2(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;

    let mut tester = ScriptTester::new_broadcast(cmd, &handle.http_endpoint(), prj.root());

    tester
        .load_private_keys(&[0, 1])
        .await
        .add_sig("BroadcastTest", "deploy()")
        .simulate(ScriptOutcome::OkSimulation)
        .broadcast(ScriptOutcome::OkBroadcast)
        .assert_nonce_increment(&[(0, 2), (1, 1)])
        .await;

    tester.clear();

    tester
        .load_private_keys(&[0, 1])
        .await
        .add_sig("BroadcastTest", "deploy()")
        .simulate(ScriptOutcome::OkSimulation)
        .broadcast(ScriptOutcome::OkBroadcast)
        .assert_nonce_increment(&[(0, 1), (1, 1)])
        .await;
}

// Asserts that running the same script twice only deploys library once when using different
// senders.
#[forgetest]
async fn can_deploy_library_create2_different_sender(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;

    let mut tester = ScriptTester::new_broadcast(cmd, &handle.http_endpoint(), prj.root());

    tester
        .load_private_keys(&[0, 1])
        .await
        .add_sig("BroadcastTest", "deploy()")
        .simulate(ScriptOutcome::OkSimulation)
        .broadcast(ScriptOutcome::OkBroadcast)
        .assert_nonce_increment(&[(0, 2), (1, 1)])
        .await;

    tester.clear();

    // Run different script from the same contract (which requires the same library).
    tester
        .load_private_keys(&[2])
        .await
        .add_sig("BroadcastTest", "deployNoArgs()")
        .simulate(ScriptOutcome::OkSimulation)
        .broadcast(ScriptOutcome::OkBroadcast)
        .assert_nonce_increment(&[(2, 2)])
        .await;
}

// <https://github.com/foundry-rs/foundry/issues/8993>
#[forgetest_init]
async fn test_broadcast_raw_create2_deployer(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test().with_disable_default_create2_deployer(true)).await;

    prj.add_script(
        "Foo",
        r#"
import "forge-std/Script.sol";

contract SimpleScript is Script {
    function run() external {
        // send funds to create2 factory deployer
        vm.startBroadcast();
        payable(0x3fAB184622Dc19b6109349B94811493BF2a45362).transfer(10000000 gwei);
        // deploy create2 factory
        vm.broadcastRawTransaction(
            hex"f8a58085174876e800830186a08080b853604580600e600039806000f350fe7fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffe03601600081602082378035828234f58015156039578182fd5b8082525050506014600cf31ba02222222222222222222222222222222222222222222222222222222222222222a02222222222222222222222222222222222222222222222222222222222222222"
        );
    }
}
   "#,
    );

    cmd.args([
        "script",
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--rpc-url",
        &handle.http_endpoint(),
        "--broadcast",
        "--slow",
        "SimpleScript",
    ]);

    cmd.assert_success().stdout_eq(successful_broadcast_stdout());

    assert!(
        !api.get_code(address!("0x4e59b44847b379578588920cA78FbF26c0B4956C"), Default::default())
            .await
            .unwrap()
            .is_empty()
    );
}

// A raw transaction signed with too little gas must fail the on-chain simulation instead of being
// broadcast and running out of gas on-chain.
#[forgetest_init]
async fn test_broadcast_raw_transaction_tight_gas_fails_simulation(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;

    // The raw transaction is an EIP-1559 transaction on chain 31337, signed by anvil account 1
    // with nonce 0. It calls `Sink.set()` at the address of the first deployment from account 0
    // with a gas limit of 30,000, below the ~43,000 the call needs.
    prj.add_script(
        "TightGas",
        r#"
import "forge-std/Script.sol";

contract Sink {
    uint256 public x;

    function set() external {
        x = 1;
    }
}

contract TightGasScript is Script {
    function run() external {
        vm.startBroadcast();
        new Sink();
        vm.broadcastRawTransaction(
            hex"02f86c827a6980018477359401827530945fbdb2315678afecb367f032d93f642f64180aa38084b8e010dec001a0cad6fbbb0b7a55a6db6fc622dcd6630ef848367bb5977fac9d6c3a464e893dd1a051f767f64247e57f7e3756d08f15383d3e0f7da8551abadeacf0d8d23998f1e5"
        );
        vm.stopBroadcast();
    }
}
"#,
    );

    cmd.args([
        "script",
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--rpc-url",
        &handle.http_endpoint(),
        "--broadcast",
        "TightGasScript",
    ]);

    cmd.assert_failure().stderr_eq(str![[r#"
Error: Simulated execution failed.

"#]]);

    let provider = handle.http_provider();
    for sender in [
        address!("0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266"),
        address!("0x70997970C51812dc3A010C7d01b50e0d17dc79C8"),
    ] {
        assert_eq!(provider.get_transaction_count(sender).await.unwrap(), 0);
    }
}

// A transaction's fixed gas limit must not replace the block gas limit observed by contracts.
#[forgetest]
async fn broadcast_raw_transaction_preserves_block_gas_limit_fork(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test().with_gas_limit(Some(30_000_000))).await;
    let sender = handle.dev_wallets().next().unwrap().address();
    let signer = handle.dev_wallets().nth(1).unwrap();
    let target = sender.create(0);
    let mut transaction = TxEip1559 {
        chain_id: 31337,
        gas_limit: 500_000,
        max_fee_per_gas: 2_000_000_001,
        max_priority_fee_per_gas: 1,
        to: TxKind::Call(target),
        input: keccak256("check()")[..4].to_vec().into(),
        ..Default::default()
    };
    let signature = signer.sign_transaction_sync(&mut transaction).unwrap();
    let transaction = transaction.into_signed(signature);
    let hash = *transaction.hash();
    let mut raw = Vec::new();
    transaction.eip2718_encode(&mut raw);

    prj.add_script(
        "BlockGasLimit.s.sol",
        &format!(
            r#"
interface Vm {{
    function startBroadcast() external;
    function stopBroadcast() external;
    function broadcastRawTransaction(bytes calldata data) external;
}}

contract BlockGasLimit {{
    uint256 public observed;

    function check() external {{
        require(block.gaslimit > 1_000_000, "block gas too low");
        observed = block.gaslimit;
    }}
}}

contract BlockGasLimitScript {{
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function run() external {{
        vm.startBroadcast();
        new BlockGasLimit();
        vm.broadcastRawTransaction(hex"{}");
        vm.stopBroadcast();
    }}
}}
"#,
            hex::encode(raw)
        ),
    );

    cmd.args([
        "script",
        "BlockGasLimitScript",
        "--rpc-url",
        &handle.http_endpoint(),
        "--unlocked",
        "--sender",
        &sender.to_string(),
        "--broadcast",
    ])
    .assert_success()
    .stderr_eq(format!("\nDeployed contracts (chain 31337):\n  BlockGasLimit  {target}\n"))
    .stdout_eq(str![[r#"
...
ONCHAIN EXECUTION COMPLETE & SUCCESSFUL.
...
"#]]);

    let provider = handle.http_provider();
    let receipt = provider.get_transaction_receipt(hash).await.unwrap().unwrap();
    assert!(receipt.status());
    assert_eq!(provider.get_transaction_count(sender).await.unwrap(), 1);
    assert_eq!(provider.get_transaction_count(signer.address()).await.unwrap(), 1);
    assert_eq!(provider.get_storage_at(target, U256::ZERO).await.unwrap(), U256::from(30_000_000));
}

#[forgetest]
async fn broadcast_raw_transaction_preserves_access_list_fork(prj: _, cmd: _) {
    assert_raw_transaction_access_list(&prj, &mut cmd, NodeConfig::test()).await;
}

#[cfg(feature = "monad")]
#[forgetest]
async fn monad_broadcast_raw_transaction_preserves_access_list_fork(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.networks = foundry_evm_networks::NetworkConfigs::with_monad();
        config.hardfork = Some("monad:MonadNine".parse().unwrap());
    });
    assert_raw_transaction_access_list(
        &prj,
        &mut cmd,
        NodeConfig::test_monad().with_hardfork(Some("monad:MonadNine".parse().unwrap())),
    )
    .await;
}

async fn assert_raw_transaction_access_list(
    prj: &TestProject,
    cmd: &mut TestCommand,
    config: NodeConfig,
) {
    let (api, handle) = spawn(config.with_gas_limit(Some(30_000_000))).await;
    let provider = handle.http_provider();
    let signer = handle.dev_wallets().nth(1).unwrap();
    let endpoint = handle.http_endpoint();
    let sender = handle.dev_wallets().next().unwrap().address().to_string();
    add_raw_transaction_script(prj);
    let common = [
        "script",
        "RawTransactionScript",
        "--offline",
        "--rpc-url",
        endpoint.as_str(),
        "--unlocked",
        "--sender",
        sender.as_str(),
        "--broadcast",
    ];

    // Read 400 distinct slots, then record successful execution in slot 400. The same code
    // serves as a call's runtime or a creation's initcode, returning a one-byte STOP runtime.
    let mut code = Vec::new();
    for slot in 0u16..400 {
        code.push(opcode::PUSH2);
        code.extend_from_slice(&slot.to_be_bytes());
        code.extend_from_slice(&[opcode::SLOAD, opcode::POP]);
    }
    code.extend_from_slice(&[opcode::PUSH1, 1, opcode::PUSH2]);
    code.extend_from_slice(&400u16.to_be_bytes());
    code.extend_from_slice(&[opcode::SSTORE, opcode::PUSH1, 1, opcode::PUSH0, opcode::RETURN]);

    for create in [false, true] {
        let target =
            if create { signer.address().create(0) } else { Address::with_last_byte(0x42) };
        if !create {
            api.anvil_set_code(target, code.clone().into()).await.unwrap();
        }
        let access_list = AccessList(vec![AccessListItem {
            address: target,
            storage_keys: (0..400).map(|slot| B256::from(U256::from(slot))).collect(),
        }]);
        for transaction_type in [1, 2] {
            let sign = |gas_limit, access_list: AccessList| -> TxEnvelope {
                let to = if create { TxKind::Create } else { TxKind::Call(target) };
                let input = if create { code.clone().into() } else { Bytes::new() };
                let mut transaction = TransactionRequest {
                    transaction_type: Some(transaction_type),
                    chain_id: Some(31337),
                    nonce: Some(0),
                    gas: Some(gas_limit),
                    gas_price: (transaction_type == 1).then_some(2_000_000_001),
                    max_fee_per_gas: (transaction_type == 2).then_some(2_000_000_001),
                    max_priority_fee_per_gas: (transaction_type == 2).then_some(1),
                    to: Some(to),
                    input: input.into(),
                    access_list: Some(access_list),
                    ..Default::default()
                }
                .build_typed_tx()
                .unwrap();
                let signature = signer.sign_transaction_sync(&mut transaction).unwrap();
                transaction.into_signed(signature).into()
            };

            // Size a tight cap from the estimate, which reports consumption on every network.
            // Missing the access list must make this exact cap insufficient, for both CALL and
            // CREATE and both typed envelopes.
            let transaction = sign(2_000_000, access_list.clone());
            let request =
                TransactionRequest::from_transaction_with_sender(transaction, signer.address());
            let gas_limit = provider.estimate_gas(request.into()).await.unwrap() + 1_000;

            let snapshot = api.evm_snapshot().await.unwrap();
            let without_list = sign(gas_limit, AccessList::default());
            let receipt = provider
                .send_raw_transaction(&without_list.encoded_2718())
                .await
                .unwrap()
                .get_receipt()
                .await
                .unwrap();
            assert!(!receipt.status());
            assert_eq!(receipt.gas_used(), gas_limit);
            assert!(api.evm_revert(snapshot).await.unwrap());

            let failure = cmd
                .forge_fuse()
                .args(common)
                .args(["--sig", "run(bytes)", &hex::encode_prefixed(without_list.encoded_2718())])
                .assert_failure();
            if create {
                failure.stderr_eq(str![[r#"
Error: Failed with `EvmError: OutOfGas`:

Error: Simulated execution failed.

"#]]);
            } else {
                failure.stderr_eq(str![[r#"
Error: Simulated execution failed.

"#]]);
            }
            assert_eq!(provider.get_transaction_count(signer.address()).await.unwrap(), 0);
            assert_eq!(provider.get_storage_at(target, U256::from(400)).await.unwrap(), U256::ZERO);

            let snapshot = api.evm_snapshot().await.unwrap();
            let transaction = sign(gas_limit, access_list.clone());
            cmd.forge_fuse()
                .args(common)
                .args(["--sig", "run(bytes)", &hex::encode_prefixed(transaction.encoded_2718())])
                .assert_success()
                .stderr_eq(if create {
                    format!("\nDeployed contracts (chain 31337):\n  -  {target}\n")
                } else {
                    String::new()
                })
                .stdout_eq(str![[r#"
...
ONCHAIN EXECUTION COMPLETE & SUCCESSFUL.
...
"#]]);
            let receipt =
                provider.get_transaction_receipt(*transaction.tx_hash()).await.unwrap().unwrap();
            assert!(receipt.status());
            assert!(receipt.gas_used() <= gas_limit);
            assert_eq!(provider.get_transaction_count(signer.address()).await.unwrap(), 1);
            assert_eq!(
                provider.get_storage_at(target, U256::from(400)).await.unwrap(),
                U256::from(1)
            );
            if create {
                assert_eq!(receipt.contract_address(), Some(target));
                assert_eq!(provider.get_code_at(target).await.unwrap(), bytes!("00"));
            }
            assert!(api.evm_revert(snapshot).await.unwrap());
        }
    }
}

#[forgetest]
async fn broadcast_raw_transaction_preserves_authorization_and_access_list_fork(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let signer = handle.dev_wallets().nth(1).unwrap();
    let authority = handle.dev_wallets().nth(2).unwrap();
    let delegate = Address::with_last_byte(0x42);
    // Delegated execution increments slot zero in the authority's storage.
    api.anvil_set_code(delegate, bytes!("5f546001015f5500")).await.unwrap();
    let authorization = Authorization { chain_id: U256::from(31337), address: delegate, nonce: 0 };
    let signature = authority.sign_hash_sync(&authorization.signature_hash()).unwrap();
    let mut transaction = TxEip7702 {
        chain_id: 31337,
        gas_limit: 150_000,
        max_fee_per_gas: 2_000_000_001,
        max_priority_fee_per_gas: 1,
        to: authority.address(),
        access_list: AccessList(vec![AccessListItem {
            address: authority.address(),
            storage_keys: vec![B256::ZERO],
        }]),
        authorization_list: vec![authorization.into_signed(signature)],
        ..Default::default()
    };
    let signature = signer.sign_transaction_sync(&mut transaction).unwrap();
    let transaction = TxEnvelope::from(transaction.into_signed(signature));
    add_raw_transaction_script(&prj);
    cmd.args([
        "script",
        "RawTransactionScript",
        "--rpc-url",
        &handle.http_endpoint(),
        "--unlocked",
        "--sender",
        &handle.dev_wallets().next().unwrap().address().to_string(),
        "--broadcast",
        "--sig",
        "run(bytes)",
        &hex::encode_prefixed(transaction.encoded_2718()),
    ])
    .assert_success()
    .stderr_eq(str![""])
    .stdout_eq(str![[r#"
...
ONCHAIN EXECUTION COMPLETE & SUCCESSFUL.
...
"#]]);

    let provider = handle.http_provider();
    let receipt = provider.get_transaction_receipt(*transaction.tx_hash()).await.unwrap().unwrap();
    assert!(receipt.status());
    assert_eq!(provider.get_transaction_count(signer.address()).await.unwrap(), 1);
    assert_eq!(provider.get_transaction_count(authority.address()).await.unwrap(), 1);
    assert_eq!(
        provider.get_storage_at(authority.address(), U256::ZERO).await.unwrap(),
        U256::from(1)
    );
    let mut delegation = hex!("ef0100").to_vec();
    delegation.extend_from_slice(delegate.as_slice());
    assert_eq!(provider.get_code_at(authority.address()).await.unwrap(), Bytes::from(delegation));
}

fn add_raw_transaction_script(prj: &TestProject) {
    prj.add_script(
        "RawTransaction.s.sol",
        r#"
interface Vm {
    function startBroadcast() external;
    function stopBroadcast() external;
    function broadcastRawTransaction(bytes calldata data) external;
}

contract RawTransactionScript {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function run(bytes calldata transaction) external {
        vm.startBroadcast();
        vm.broadcastRawTransaction(transaction);
        vm.stopBroadcast();
    }
}
"#,
    );
}

#[forgetest_init]
fn can_get_script_wallets(prj: _, cmd: _) {
    let script = prj.add_source(
        "Foo",
        r#"
import "forge-std/Script.sol";

interface Vm {
    function getWallets() external view returns (address[] memory wallets);
}

contract WalletScript is Script {
    function run() public view {
        address[] memory wallets = Vm(address(vm)).getWallets();
        console.log(wallets[0]);
    }
}"#,
    );
    cmd.arg("script")
        .arg(script)
        .args([
            "--private-key",
            "0x2a871d0798f97d79848a013d4936a73bf4cc922c825d33c1cf7073dff6d409c6",
            "-v",
        ])
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Script ran successfully.
[GAS]

== Logs ==
  0xa0Ee7A142d267C1f36714E4a8F75612F20a79720

"#]]);
}

#[cfg(unix)]
#[forgetest_init]
fn get_script_wallets_interactive_keystore_errors(prj: _, cmd: _) {
    let script = prj.add_source(
        "WalletScript",
        r#"
import {Script} from "forge-std/Script.sol";

contract WalletScript is Script {
    function run(uint256 count) public view {
        address[] memory wallets = vm.getWallets();
        require(wallets.length == count, "unexpected wallet count");
        if (count != 0) {
            require(wallets[0] == 0xeC554aeAFE75601AaAb43Bd4621A22284dB566C2, "unexpected wallet");
        }
    }
}"#,
    );
    cmd.args(["script", "--sig", "run(uint256)"])
        .arg(&script)
        .arg("0")
        .assert_success()
        .stderr_eq(str![""]);

    let keystore = Path::new(env!("CARGO_MANIFEST_DIR")).join(
        "../cast/tests/fixtures/keystore/UTC--2022-12-20T10-30-43.591916000Z--ec554aeafe75601aaab43bd4621a22284db566c2",
    );
    for (password, exit_code) in [("wrong-password", 1), ("keystorepassword", 0)] {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_forge"));
        command
            .current_dir(prj.root())
            .env_remove("CI")
            .env("NO_COLOR", "1")
            .env("TERM", "dumb")
            .args(["script", "--sig", "run(uint256)"])
            .arg(&script)
            .arg("1")
            .arg("--keystore")
            .arg(&keystore);
        let mut session = spawn_with_options(
            command,
            Options {
                timeout_ms: Some(30_000),
                strip_ansi_escape_codes: true,
                encoding: Encoding::UTF8,
            },
        )
        .unwrap();
        session.exp_string("Enter keystore password:").unwrap();
        session.send_line(password).unwrap();
        if exit_code != 0 {
            session
                .exp_string("vm.getWallets: Failed to decrypt keystore: incorrect password")
                .unwrap();
        } else {
            session.exp_string("Script ran successfully.").unwrap();
        }
        let output = session.exp_eof().unwrap();
        assert!(
            matches!(session.process.wait().unwrap(), WaitStatus::Exited(_, code) if code == exit_code),
            "unexpected script exit: {output}"
        );
    }
}

// A keystore without an `address` field, as written by `cast wallet new` and `cast wallet import`,
// is unlocked to find the script sender instead of running as the default sender.
#[cfg(unix)]
#[forgetest_init]
fn keystore_without_address_sets_script_sender(prj: _, cmd: _) {
    let script = prj.add_source(
        "SenderScript",
        r#"
import {Script} from "forge-std/Script.sol";

contract SenderScript is Script {
    function run() public {
        require(msg.sender == 0xeC554aeAFE75601AaAb43Bd4621A22284dB566C2, "unexpected sender");
        vm.startBroadcast();
        vm.stopBroadcast();
    }
}"#,
    );
    let mut keystore: serde_json::Value = serde_json::from_str(include_str!(
        "../../../cast/tests/fixtures/keystore/UTC--2022-12-20T10-30-43.591916000Z--ec554aeafe75601aaab43bd4621a22284db566c2"
    ))
    .unwrap();
    keystore.as_object_mut().unwrap().remove("address");
    let keystore_path = prj.root().join("keystore-without-address");
    fs::write(&keystore_path, keystore.to_string()).unwrap();
    cmd.args(["build"]).assert_success();

    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_forge"));
    command
        .current_dir(prj.root())
        .env_remove("CI")
        .env("NO_COLOR", "1")
        .env("TERM", "dumb")
        .arg("script")
        .arg(&script)
        .arg("--keystore")
        .arg(&keystore_path);
    let mut session = spawn_with_options(
        command,
        Options {
            timeout_ms: Some(30_000),
            strip_ansi_escape_codes: true,
            encoding: Encoding::UTF8,
        },
    )
    .unwrap();
    session.exp_string("Enter keystore password:").unwrap();
    session.send_line("keystorepassword").unwrap();
    // `vm.startBroadcast` reuses the unlocked keystore: a second prompt would time out here.
    session.exp_string("Script ran successfully.").unwrap();
    let output = session.exp_eof().unwrap();
    assert!(
        matches!(session.process.wait().unwrap(), WaitStatus::Exited(_, 0)),
        "unexpected script exit: {output}"
    );
}

#[forgetest_init]
fn can_remember_keys(prj: _, cmd: _) {
    let script = prj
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
}"#,
        );
    cmd.arg("script").arg(script).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Script ran successfully.
[GAS]

== Logs ==
  0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266
  0x70997970C51812dc3A010C7d01b50e0d17dc79C8
  0x3C44CdDdB6a900fa2b585dd299e03d12FA4293BC

"#]]);
}

#[forgetest_init]
async fn can_simulate_with_default_sender(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;

    prj.update_config(|config| {
        config.verbosity = 0;
        config.tracing.verbosity = 4;
        config.tracing.trace_depth = Some(0);
    });
    prj.add_script(
        "Script.s.sol",
        r#"
import "forge-std/Script.sol";
contract A {
    function getValue() external pure returns (uint256) {
        return 100;
    }
}
contract B {
    constructor(A a) {
        require(a.getValue() == 100);
    }
}
contract SimpleScript is Script {
    function run() external {
        vm.startBroadcast();
        A a = new A();
        new B(a);
    }
}
            "#,
    );

    cmd.arg("script").args(["SimpleScript", "--fork-url", &handle.http_endpoint()]);
    cmd.assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Traces:
  [..] SimpleScript::run()
    └─ ← [Stop]


Script ran successfully.

## Setting up 1 EVM.
==========================
Simulated On-chain Traces:

  [..] → new A@0x5b73C5498c1E3b4dbA84de0F1833c4a029d90519
    └─ ← [Return] 175 bytes of code

  [..] → new B@0x7FA9385bE102ac3EAc297483Dd6233D62b3e1496
    └─ ← [Return] 62 bytes of code
...
"#]]);
}

#[forgetest_init]
async fn should_detect_additional_contracts(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;

    prj.add_source(
        "Foo",
        r#"
import "forge-std/Script.sol";

contract Simple {}

contract Deployer {
    function deploy() public {
        new Simple();
    }
}

contract ContractScript is Script {
    function run() public {
        vm.startBroadcast();
        Deployer deployer = new Deployer();
        deployer.deploy();
    }
}
   "#,
    );
    cmd.arg("script")
        .args([
            "ContractScript",
            "--private-key",
            "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
            "--rpc-url",
            &handle.http_endpoint(),
        ])
        .assert_success();

    let run_latest = foundry_common::fs::json_files(&prj.root().join("broadcast"))
        .find(|file| file.ends_with("run-latest.json"))
        .expect("No broadcast artifacts");

    let sequence: ScriptSequence<Ethereum> =
        foundry_common::fs::read_json_file(&run_latest).unwrap();

    assert_eq!(sequence.transactions.len(), 2);
    assert_eq!(sequence.transactions[1].additional_contracts.len(), 1);
}

// <https://github.com/foundry-rs/foundry/issues/9661>
#[forgetest_init]
async fn should_set_correct_sender_nonce_via_cli(prj: _, cmd: _) {
    prj.add_script(
        "MyScript.s.sol",
        r#"
        import {Script, console} from "forge-std/Script.sol";

    contract MyScript is Script {
        function run() public view {
            console.log("sender nonce", vm.getNonce(msg.sender));
        }
    }
    "#,
    );

    let rpc_url = next_http_archive_rpc_url();

    let fork_bn = 21614115;

    cmd.forge_fuse()
        .args([
            "script",
            "MyScript",
            "--sender",
            "0x4838B106FCe9647Bdf1E7877BF73cE8B0BAD5f97",
            "--fork-block-number",
            &fork_bn.to_string(),
            "--rpc-url",
            &rpc_url,
        ])
        .assert_success()
        .stdout_eq(str![[r#"[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
...
== Logs ==
  sender nonce 1124703[..]"#]]);
}

#[forgetest_init]
async fn should_override_sender_nonce_via_cli(prj: _, cmd: _) {
    let (_api, handle) =
        spawn(NodeConfig::test().with_disable_default_create2_deployer(true)).await;

    prj.add_script(
        "MyScript.s.sol",
        r#"
        import {Script} from "forge-std/Script.sol";

        library Lib {
            function value() public pure returns (uint256) {
                return 42;
            }
        }

        contract UsesLib {
            uint256 public immutable value;

            constructor() {
                value = Lib.value();
            }
        }

        contract MyScript is Script {
            function run() public {
                vm.startBroadcast();
                new UsesLib();
                vm.stopBroadcast();
            }
        }
        "#,
    );

    cmd.args([
        "script",
        "MyScript",
        "--sender",
        "0x1000000000000000000000000000000000000000",
        "--sender-nonce",
        "7",
        "--rpc-url",
        &handle.http_endpoint(),
    ])
    .assert_success()
    .stdout_eq(str![[r#"[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Script ran successfully.

## Setting up 1 EVM.

==========================

Chain 31337

[ESTIMATED_MAX_FEE_PER_GAS]
[ESTIMATED_BASE_FEE_PER_GAS]
[ESTIMATED_PRIORITY_FEE_PER_GAS]

[ESTIMATED_TOTAL_GAS_USED]

[ESTIMATED_AMOUNT_REQUIRED]

==========================

SIMULATION COMPLETE. To broadcast these transactions, add --broadcast and wallet configuration(s) to the previous command. See forge script --help for more.

[SAVED_TRANSACTIONS]

[SAVED_SENSITIVE_VALUES]


"#]]);
}

#[forgetest_init]
async fn dryrun_without_broadcast(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;

    prj.add_source(
        "Foo",
        r#"
import "forge-std/Script.sol";

contract Called {
    event log_string(string);
    uint256 public x;
    uint256 public y;
    function run(uint256 _x, uint256 _y) external returns (uint256 result) {
        x = _x;
        y = _y;
        emit log_string("script ran");
        return _x + _y;
    }
}

contract DryRunTest is Script {
    function run() external {
        vm.startBroadcast();
        Called called = new Called();
        called.run(123, 456);
    }
}
   "#,
    );

    cmd.arg("script")
        .args([
            "DryRunTest",
            "--private-key",
            "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
            "--rpc-url",
            &handle.http_endpoint(),
            "-vvvv",
        ])
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Traces:
  [..] DryRunTest::run()
    ├─ [0] VM::startBroadcast()
    │   └─ ← [Return]
    ├─ [..] → new Called@0x5FbDB2315678afecb367f032d93F642f64180aa3
    │   └─ ← [Return] 700 bytes of code
    ├─ [..] Called::run(123, 456)
    │   ├─ emit log_string(val: "script ran")
    │   └─ ← [Return] 579
    └─ ← [Stop]


Script ran successfully.

== Logs ==
  script ran

## Setting up 1 EVM.
==========================
Simulated On-chain Traces:

  [140181] → new Called@0x5FbDB2315678afecb367f032d93F642f64180aa3
    └─ ← [Return] 700 bytes of code

  [46966] Called::run(123, 456)
    ├─ emit log_string(val: "script ran")
    └─ ← [Return] 579


==========================

Chain 31337

[ESTIMATED_MAX_FEE_PER_GAS]
[ESTIMATED_BASE_FEE_PER_GAS]
[ESTIMATED_PRIORITY_FEE_PER_GAS]

[ESTIMATED_TOTAL_GAS_USED]

[ESTIMATED_AMOUNT_REQUIRED]

==========================

=== Transactions that will be broadcast ===


Chain 31337

### Transaction 1 ###

accessList           []
chainId              31337
gasLimit             [..]
gasPrice             
input                [..]
maxFeePerBlobGas     
maxFeePerGas         
maxPriorityFeePerGas 
nonce                0
to                   
type                 EIP-1559
value                0

### Transaction 2 ###

accessList           []
chainId              31337
gasLimit             99920
gasPrice             
input                0x7357f5d2000000000000000000000000000000000000000000000000000000000000007b00000000000000000000000000000000000000000000000000000000000001c8
maxFeePerBlobGas     
maxFeePerGas         
maxPriorityFeePerGas 
nonce                1
to                   0x5FbDB2315678afecb367f032d93F642f64180aa3
type                 EIP-1559
value                0
contract: Called(0x5FbDB2315678afecb367f032d93F642f64180aa3)
data (decoded): run(
  123,
  456
)


SIMULATION COMPLETE. To broadcast these transactions, add --broadcast and wallet configuration(s) to the previous command. See forge script --help for more.

[SAVED_TRANSACTIONS]

[SAVED_SENSITIVE_VALUES]


"#]]);
}

#[forgetest_init]
async fn dryrun_with_default_sender_warns(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;

    prj.add_source(
        "Foo",
        r#"
import "forge-std/Script.sol";

contract Called {}

contract DryRunTest is Script {
    function run() external {
        vm.startBroadcast();
        new Called();
    }
}
   "#,
    );

    cmd.args(["script", "DryRunTest", "--rpc-url", &handle.http_endpoint()])
        .assert_success()
        .stderr_eq(str![[r#"
Warning: Simulated with Foundry's default sender, so addresses and nonces may not match your deployer. Set your own --sender.

"#]]);
}

#[forgetest_init]
async fn unused_libraries_conditional_6215(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    prj.add_source(
        "UnusedLibraries",
        r#"
import "forge-std/Script.sol";
library Lib1 { function value() external pure returns (uint256) { return 1; } }
library Lib2 { function value() external pure returns (uint256) { return 2; } }
contract ContractUsingLib1 { function value() external view returns (uint256) { return Lib1.value(); } }
contract ContractUsingLib2 { function value() external view returns (uint256) { return Lib2.value(); } }
contract UnusedLibraries is Script {
    function run(uint256 which) external {
        vm.startBroadcast();
        if (which == 1) new ContractUsingLib1();
        else new ContractUsingLib2();
        vm.stopBroadcast();
    }
}
"#,
    );
    cmd.arg("script")
        .args(["UnusedLibraries", "--sig", "run(uint256)", "1", "--rpc-url"])
        .arg(handle.http_endpoint())
        .assert_success();
    let sequence = latest_dry_run_sequence(prj.root());
    let names = sequence
        .transactions
        .iter()
        .filter_map(|tx| tx.contract_name.as_deref())
        .collect::<Vec<_>>();
    assert_eq!(names, ["Lib1", "ContractUsingLib1"]);
    assert_eq!(sequence.libraries.len(), 1);
    assert!(sequence.libraries[0].contains(":Lib1:"));
}

#[forgetest]
#[cfg(unix)]
fn wallet_signing_reports_unlock_errors(prj: _, cmd: _) {
    prj.add_source(
        "WalletSigning.sol",
        r#"
interface Vm {
    function sign(bytes32 digest) external returns (uint8, bytes32, bytes32);
    function sign(address signer, bytes32 digest) external returns (uint8, bytes32, bytes32);
    function signCompact(bytes32 digest) external returns (bytes32, bytes32);
    function signCompact(address signer, bytes32 digest) external returns (bytes32, bytes32);
}
contract WalletSigning {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    function run(uint256 overload) public {
        bytes32 digest = keccak256("digest");
        address signer = address(bytes20(hex"ec554aeafe75601aaab43bd4621a22284db566c2"));
        bytes32 r;
        if (overload == 0) (, r,) = vm.sign(digest);
        else if (overload == 1) (, r,) = vm.sign(signer, digest);
        else if (overload == 2) (r,) = vm.signCompact(digest);
        else (r,) = vm.signCompact(signer, digest);
        require(r != bytes32(0));
    }
}
"#,
    );
    let keystore = prj.root().join("test-keystore");
    fs::write(&keystore, include_str!("../../../cast/tests/fixtures/keystore/UTC--2022-12-20T10-30-43.591916000Z--ec554aeafe75601aaab43bd4621a22284db566c2")).unwrap();
    cmd.args(["build"]).assert_success();
    for overload in 0..4 {
        for correct_password in [false, true] {
            let mut command = prj.forge_bin();
            command
                .env("TERM", "dumb")
                .args(["script", "WalletSigning", "--sig", "run(uint256)"])
                .arg(overload.to_string())
                .arg("--keystore")
                .arg(&keystore);
            let mut session = spawn_with_options(
                command,
                Options {
                    timeout_ms: Some(30_000),
                    strip_ansi_escape_codes: true,
                    encoding: Encoding::UTF8,
                },
            )
            .unwrap();
            session.exp_string("Enter keystore password:").unwrap();
            session
                .send_line(if correct_password {
                    "keystorepassword"
                } else {
                    "incorrect-test-password"
                })
                .unwrap();
            session
                .exp_string(if correct_password {
                    "Script ran successfully."
                } else {
                    "Failed to decrypt keystore: incorrect password"
                })
                .unwrap();
            let output = session.exp_eof().unwrap();
            assert!(
                matches!(session.process.wait().unwrap(), WaitStatus::Exited(_, code) if code == i32::from(!correct_password)),
                "{output}"
            );
        }
    }
}

#[forgetest_init]
async fn wallet_signing_skips_library_optimization(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    prj.add_source(
        "WalletSigningLibraries",
        r#"
import "forge-std/Script.sol";
library SignLib1 { function value() external pure returns (uint256) { return 1; } }
library SignLib2 { function value() external pure returns (uint256) { return 2; } }
contract UsesSignLib1 { function value() external view returns (uint256) { return SignLib1.value(); } }
contract UsesSignLib2 { function value() external view returns (uint256) { return SignLib2.value(); } }
contract WalletSigningLibraries is Script {
    function run(uint256 overload) external {
        bytes32 digest = keccak256("digest");
        address signer = vm.rememberKey(1);
        bytes32 r;
        if (overload == 0) (, r,) = vm.sign(digest);
        else if (overload == 1) (, r,) = vm.sign(signer, digest);
        else if (overload == 2) (r,) = vm.signCompact(digest);
        else (r,) = vm.signCompact(signer, digest);
        require(r != bytes32(0));

        vm.startBroadcast(1);
        if (overload < 4) new UsesSignLib1();
        else new UsesSignLib2();
        vm.stopBroadcast();
    }
}
"#,
    );
    for overload in 0..4 {
        cmd.forge_fuse()
            .arg("script")
            .args(["WalletSigningLibraries", "--sig", "run(uint256)"])
            .arg(overload.to_string())
            .args([
                "--rpc-url",
                handle.http_endpoint().as_str(),
                "--sender",
                "0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf",
            ])
            .assert_success();
        let sequence = latest_dry_run_sequence(prj.root());
        let names = sequence
            .transactions
            .iter()
            .filter_map(|tx| tx.contract_name.as_deref())
            .collect::<Vec<_>>();
        assert_eq!(names, ["SignLib1", "SignLib2", "UsesSignLib1"], "overload {overload}");
    }
}

#[forgetest_init]
async fn candidate_rpc_side_effect_is_blocked(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test()).await;
    assert_eq!(
        foundry_common::LIBRARY_DEPLOYER.create(0),
        address!("0x5F65cD7D792E9746EF82929D60de9a1C526f93A5")
    );
    prj.add_source(
        "CandidateRpcSideEffect",
        r#"
import "forge-std/Script.sol";
library LocalLib { function value() external pure returns (uint256) { return 2; } }
library RequiredLib { function value() external pure returns (uint256) { return 1; } }
contract UsesRequiredLib { function value() external view returns (uint256) { return RequiredLib.value(); } }
contract CandidateRpcSideEffect is Script {
    address constant LOCAL_LIB = 0x5F65cD7D792E9746EF82929D60de9a1C526f93A5;
    address constant MUTATED = 0x0000000000000000000000000000000000001234;

    function run() external {
        if (address(LocalLib) == LOCAL_LIB) {
            vm.rpc("anvil_setBalance", string.concat("[\"", vm.toString(MUTATED), "\", \"0x1\"]"));
        }
        vm.startBroadcast();
        new UsesRequiredLib();
        vm.stopBroadcast();
    }
}
"#,
    );
    cmd.arg("script")
        .args(["CandidateRpcSideEffect", "--rpc-url"])
        .arg(handle.http_endpoint())
        .assert_success();

    let sequence = latest_dry_run_sequence(prj.root());
    let names = sequence
        .transactions
        .iter()
        .filter_map(|tx| tx.contract_name.as_deref())
        .collect::<Vec<_>>();
    assert_eq!(names, ["LocalLib", "RequiredLib", "UsesRequiredLib"]);
    let mutated = address!("0x0000000000000000000000000000000000001234");
    assert_eq!(api.balance(mutated, None).await.unwrap(), U256::ZERO);
}

#[forgetest_init]
async fn library_optimization_skips_changed_fork_block(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    prj.add_source(
        "ChangedForkLibraries",
        r#"
import "forge-std/Script.sol";
library ForkLib1 { function value() external pure returns (uint256) { return 1; } }
library ForkLib2 { function value() external pure returns (uint256) { return 2; } }
contract UsesForkLib1 { function value() external view returns (uint256) { return ForkLib1.value(); } }
contract UsesForkLib2 { function value() external view returns (uint256) { return ForkLib2.value(); } }
contract ChangedForkLibraries is Script {
    function run(uint256 which) external {
        vm.rollFork(block.number);
        vm.startBroadcast();
        if (which == 1) new UsesForkLib1();
        else new UsesForkLib2();
        vm.stopBroadcast();
    }
}
"#,
    );
    cmd.arg("script")
        .args(["ChangedForkLibraries", "--sig", "run(uint256)", "1", "--rpc-url"])
        .arg(handle.http_endpoint())
        .assert_success();
    let sequence = latest_dry_run_sequence(prj.root());
    let names = sequence
        .transactions
        .iter()
        .filter_map(|tx| tx.contract_name.as_deref())
        .collect::<Vec<_>>();
    assert_eq!(names, ["ForkLib1", "ForkLib2", "UsesForkLib1"]);
}

#[forgetest_init]
async fn unused_library_called_locally_before_direct_create(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    prj.add_source(
        "OutsideLibrary",
        r#"
import "forge-std/Script.sol";
library OutsideLib { function value() external pure returns (uint256) { return 1; } }
library RequiredLib { function value() external pure returns (uint256) { return 2; } }
contract UsesRequiredLib { function value() external view returns (uint256) { return RequiredLib.value(); } }
contract OutsideLibrary is Script {
    function run() external {
        OutsideLib.value();
        vm.startBroadcast();
        new UsesRequiredLib();
        vm.stopBroadcast();
    }
}
"#,
    );
    cmd.arg("script")
        .args(["OutsideLibrary", "--rpc-url"])
        .arg(handle.http_endpoint())
        .assert_success();
    let sequence = latest_dry_run_sequence(prj.root());
    let names = sequence
        .transactions
        .iter()
        .filter_map(|tx| tx.contract_name.as_deref())
        .collect::<Vec<_>>();
    assert_eq!(names, ["RequiredLib", "UsesRequiredLib"]);
    assert_eq!(sequence.libraries.len(), 1);
    assert!(sequence.libraries[0].contains(":RequiredLib:"));
}

// Tests warn when artifact source file no longer exists.
// <https://github.com/foundry-rs/foundry/issues/9068>
#[forgetest_init]
fn should_warn_if_artifact_source_no_longer_exists(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    cmd.args(["script", "script/Counter.s.sol"]).assert_success().stdout_eq(str![[r#"
...
Script ran successfully.
...

"#]]);
    fs::rename(
        prj.paths().scripts.join("Counter.s.sol"),
        prj.paths().scripts.join("Counter1.s.sol"),
    )
    .unwrap();
    cmd.forge_fuse().args(["script", "script/Counter1.s.sol"]).assert_success().stderr_eq(str![[r#"
...
Warning: Detected artifacts built from source files that no longer exist. Run `forge clean` to make sure builds are in sync with project files.
 - [..]script/Counter.s.sol
...

"#]])
        .stdout_eq(str![[r#"
...
Script ran successfully.
...

"#]]);
}

// Tests that script reverts if it uses `address(this)`.
#[forgetest_init]
fn should_revert_on_address_opcode(prj: _, cmd: _) {
    prj.add_script(
        "ScriptWithAddress.s.sol",
        r#"
        import {Script, console} from "forge-std/Script.sol";

    contract ScriptWithAddress is Script {
        function run() public view {
            console.log("script address", address(this));
        }
    }
    "#,
    );

    cmd.arg("script").arg("ScriptWithAddress").assert_failure().stderr_eq(str![[r#"
Error: script failed: Usage of `address(this)` detected in script contract. Script contracts are ephemeral and their addresses should not be relied upon.

"#]]);

    // Disable script protection.
    prj.update_config(|config| {
        config.script_execution_protection = false;
    });
    cmd.assert_success().stdout_eq(str![[r#"
...
Script ran successfully.
...

"#]]);
}

// Protect both broadcast overloads and durations, including calldata/constructor arguments.
#[forgetest_init]
fn script_broadcast_sender_mismatch(prj: _, cmd: _) {
    for broadcast in [
        "vm.startBroadcast(address(0x1337))",
        "vm.broadcast(address(0x1337))",
        "vm.startBroadcast(uint256(1))",
        "vm.broadcast(uint256(1))",
    ] {
        prj.add_script(
            "SenderMismatch.s.sol",
            &format!(
                r#"
import {{Script}} from "forge-std/Script.sol";

contract Recipient {{
    address public owner;
    constructor(address owner_) {{ owner = owner_; }}
}}

contract SenderMismatch is Script {{
    function run() public {{
        {broadcast};
        new Recipient(msg.sender);
    }}
}}
"#
            ),
        );
        prj.update_config(|config| config.script_execution_protection = true);
        cmd.forge_fuse().args(["script", "SenderMismatch"]).assert_failure().stderr_eq(str![[r#"
Error: script failed: Usage of `msg.sender` inside a `broadcast` in script contract detected. `msg.sender` is `0x1804c8ab1f12e6bbf3894d4083f33e07309d1f38`, not the broadcast sender `[..]`. Use the `--sender` flag or pass the deployer address directly instead.

"#]]);

        prj.update_config(|config| config.script_execution_protection = false);
        cmd.forge_fuse().args(["script", "SenderMismatch"]).assert_success();
    }
}

// Explicit and inferred senders, and the default no-argument broadcast, must remain usable.
#[forgetest_init]
fn script_broadcast_sender_matching(prj: _, cmd: _) {
    prj.add_script(
        "SenderMatching.s.sol",
        r#"
import {Script, console} from "forge-std/Script.sol";

contract SenderMatching is Script {
    function run() public {
        vm.startBroadcast();
        console.log(msg.sender);
        vm.stopBroadcast();
    }

    function explicitSender() public {
        vm.startBroadcast(address(0x1337));
        console.log(msg.sender);
        vm.stopBroadcast();
    }
}
"#,
    );
    cmd.forge_fuse().args(["script", "SenderMatching"]).assert_success();
    cmd.forge_fuse()
        .args([
            "script",
            "SenderMatching",
            "--private-key",
            "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        ])
        .assert_success();
    cmd.forge_fuse()
        .args([
            "script",
            "SenderMatching",
            "--sig",
            "explicitSender()",
            "--sender",
            "0x0000000000000000000000000000000000001337",
        ])
        .assert_success();
}

// Outgoing calls and callbacks have their own msg.sender; only the broadcasting frame is guarded.
#[forgetest_init]
fn script_broadcast_sender_scope(prj: _, cmd: _) {
    prj.add_script(
        "SenderScope.s.sol",
        r#"
import {Script} from "forge-std/Script.sol";

contract Callback {
    address public creator;
    constructor() { creator = msg.sender; }

    function check(SenderScope script) external {
        require(msg.sender == address(0x1337));
        require(script.callback() == address(this));
    }
}

contract SenderScope is Script {
    // The address guard is installed after the script constructor runs.
    SenderScope private self = SenderScope(address(this));

    function callback() external view returns (address) {
        return msg.sender;
    }

    function run() public {
        address caller = msg.sender;
        vm.startBroadcast(address(0x1337));
        require(tx.origin == caller);
        Callback target = new Callback();
        require(target.creator() == address(0x1337));
        target.check(self);
        vm.stopBroadcast();
        require(msg.sender == caller);
    }
}
"#,
    );
    cmd.args(["script", "SenderScope"]).assert_success();
}

// An external script helper's caller can differ from tx.origin in either direction.
#[forgetest_init]
fn script_broadcast_sender_uses_frame_caller(prj: _, cmd: _) {
    prj.add_script(
        "FrameCaller.s.sol",
        r#"
import {Script, console} from "forge-std/Script.sol";

contract FrameCaller is Script {
    FrameCaller private self = FrameCaller(address(this));

    function run() public {
        self.helper(address(self));
    }

    function mismatch() public {
        self.helper(0x1804c8AB1F12E6bbf3894d4083f33e07309d1f38);
    }

    function helper(address sender) external {
        vm.startBroadcast(sender);
        console.log(msg.sender);
        vm.stopBroadcast();
    }
}
"#,
    );
    cmd.forge_fuse().args(["script", "FrameCaller"]).assert_success();
    cmd.forge_fuse()
        .args(["script", "FrameCaller", "--sig", "mismatch()"])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: script failed: Usage of `msg.sender` inside a `broadcast` in script contract detected. `msg.sender` is `[..]`, not the broadcast sender `0x1804c8ab1f12e6bbf3894d4083f33e07309d1f38`. Use the `--sender` flag or pass the deployer address directly instead.

"#]]);
}

// Tests that script warns if no tx to broadcast.
// <https://github.com/foundry-rs/foundry/issues/10015>
#[forgetest_init]
async fn warns_if_no_transactions_to_broadcast(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    prj.add_script(
        "NoTxScript.s.sol",
        r#"
        import {Script} from "forge-std/Script.sol";

    contract NoTxScript is Script {
        function run() public {
            vm.startBroadcast();
            // No real tx created
            vm.stopBroadcast();
        }
    }
    "#,
    );

    cmd.args([
        "script",
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--rpc-url",
        &handle.http_endpoint(),
        "--broadcast",
        "NoTxScript",
    ])
    .assert_success()
    .stderr_eq(str![
        r#"
Warning: No transactions to broadcast.

"#
    ]);
}

// Tests EIP-7702 broadcast <https://github.com/foundry-rs/foundry/issues/10461>
#[forgetest_init]
async fn can_broadcast_txes_with_signed_auth(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    prj.add_script(
            "EIP7702Script.s.sol",
            r#"
import "forge-std/Script.sol";
import {Vm} from "forge-std/Vm.sol";
import {Counter} from "../src/Counter.sol";
contract EIP7702Script is Script {
    uint256 constant PRIVATE_KEY = uint256(bytes32(0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80));
    address constant SENDER = 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266;
    function setUp() public {}
    function run() public {
        vm.startBroadcast(PRIVATE_KEY);
        Counter counter = new Counter();
        Counter counter1 = new Counter();
        Counter counter2 = new Counter();
        vm.signAndAttachDelegation(address(counter), PRIVATE_KEY);
        Counter(SENDER).increment();
        Counter(SENDER).increment();
        vm.signAndAttachDelegation(address(counter1), PRIVATE_KEY);
        Counter(SENDER).setNumber(0);
        vm.signAndAttachDelegation(address(counter2), PRIVATE_KEY);
        Counter(SENDER).setNumber(0);
        vm.stopBroadcast();
    }
}
   "#,
        );

    let node_config = NodeConfig::test().with_hardfork(Some(EthereumHardfork::Prague.into()));
    let (_api, handle) = spawn(node_config).await;

    cmd.args([
        "script",
        "script/EIP7702Script.s.sol",
        "--rpc-url",
        &handle.http_endpoint(),
        "-vvvvv",
        "--non-interactive",
        "--slow",
        "--broadcast",
        "--evm-version",
        "prague",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Traces:
  [..] EIP7702Script::setUp()
    └─ ← [Stop]

  [..] EIP7702Script::run()
    ├─ [0] VM::startBroadcast(<pk>)
    │   └─ ← [Return]
    ├─ [..] → new Counter@0x5FbDB2315678afecb367f032d93F642f64180aa3
    │   └─ ← [Return] 481 bytes of code
    ├─ [..] → new Counter@0xe7f1725E7734CE288F8367e1Bb143E90bb3F0512
    │   └─ ← [Return] 481 bytes of code
    ├─ [..] → new Counter@0x9fE46736679d2D9a65F0992F2272dE9f3c7fa6e0
    │   └─ ← [Return] 481 bytes of code
    ├─ [0] VM::signAndAttachDelegation(0x5FbDB2315678afecb367f032d93F642f64180aa3, "<pk>")
    │   └─ ← [Return] (0, 0xd4301eb9f82f747137a5f2c3dc3a5c2d253917cf99ecdc0d49f7bb85313c3159, 0x786d354f0bbd456f44116ddd3aa50475e989d72d8396005e5b3a12cede83fb68, 4, 0x5FbDB2315678afecb367f032d93F642f64180aa3)
    ├─ [..] 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266::increment()
    │   ├─  storage changes:
    │   │   @ 0: 0 → 1
    │   └─ ← [Stop]
    ├─ [..] 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266::increment()
    │   ├─  storage changes:
    │   │   @ 0: 1 → 2
    │   └─ ← [Stop]
    ├─ [0] VM::signAndAttachDelegation(0xe7f1725E7734CE288F8367e1Bb143E90bb3F0512, "<pk>")
    │   └─ ← [Return] (0, 0xaba9128338f7ff036a0d2ecb96d4f4376389005cd565f87aba33b312570af962, 0x69acbe0831fb8ca95338bc4b908dcfebaf7b81b0f770a12c073ceb07b89fbdf3, 7, 0xe7f1725E7734CE288F8367e1Bb143E90bb3F0512)
    ├─ [..] 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266::setNumber(0)
    │   ├─  storage changes:
    │   │   @ 0: 2 → 0
    │   └─ ← [Stop]
    ├─ [0] VM::signAndAttachDelegation(0x9fE46736679d2D9a65F0992F2272dE9f3c7fa6e0, "<pk>")
    │   └─ ← [Return] (1, 0x3a3427b66e589338ce7ea06135650708f9152e93e257b4a5ec6eb86a3e09a2ce, 0x444651c354c89fd3312aafb05948e12c0a16220827a5e467705253ab4d8aa8d3, 9, 0x9fE46736679d2D9a65F0992F2272dE9f3c7fa6e0)
    ├─ [..] 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266::setNumber(0)
    │   └─ ← [Stop]
    ├─ [0] VM::stopBroadcast()
    │   └─ ← [Return]
    └─ ← [Stop]


Script ran successfully.

## Setting up 1 EVM.
==========================
Simulated On-chain Traces:

  [..] → new Counter@0x5FbDB2315678afecb367f032d93F642f64180aa3
    └─ ← [Return] 481 bytes of code

  [..] → new Counter@0xe7f1725E7734CE288F8367e1Bb143E90bb3F0512
    └─ ← [Return] 481 bytes of code

  [..] → new Counter@0x9fE46736679d2D9a65F0992F2272dE9f3c7fa6e0
    └─ ← [Return] 481 bytes of code

  [..] 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266::increment()
    ├─  storage changes:
    │   @ 0: 0 → 1
    └─ ← [Stop]

  [..] 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266::increment()
    ├─  storage changes:
    │   @ 0: 1 → 2
    └─ ← [Stop]

  [..] 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266::setNumber(0)
    ├─  storage changes:
    │   @ 0: 2 → 0
    └─ ← [Stop]

  [..] 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266::setNumber(0)
    └─ ← [Stop]


==========================

Chain 31337

[ESTIMATED_MAX_FEE_PER_GAS]
[ESTIMATED_BASE_FEE_PER_GAS]
[ESTIMATED_PRIORITY_FEE_PER_GAS]

[ESTIMATED_TOTAL_GAS_USED]

[ESTIMATED_AMOUNT_REQUIRED]

==========================


==========================

ONCHAIN EXECUTION COMPLETE & SUCCESSFUL.

[SAVED_TRANSACTIONS]

[SAVED_SENSITIVE_VALUES]


"#]]);
}

// Tests EIP-7702 with multiple auth <https://github.com/foundry-rs/foundry/issues/10551>
// Alice sends 5 ETH from Bob to Receiver1 and 1 ETH to Receiver2
#[forgetest_init]
async fn can_broadcast_txes_with_multiple_auth(prj: _, cmd: _) {
    prj.add_source(
        "BatchCallDelegation.sol",
        r#"
contract BatchCallDelegation {
    event CallExecuted(address indexed to, uint256 indexed value, bytes data, bool success);

    struct Call {
        bytes data;
        address to;
        uint256 value;
    }

    function execute(Call[] calldata calls) external payable {
        for (uint256 i = 0; i < calls.length; i++) {
            Call memory call = calls[i];
            (bool success,) = call.to.call{value: call.value}(call.data);
            require(success, "call reverted");
            emit CallExecuted(call.to, call.value, call.data, success);
        }
    }
}
   "#,
    );

    prj.add_script(
            "BatchCallDelegationScript.s.sol",
            r#"
import {Script, console} from "forge-std/Script.sol";
import {Vm} from "forge-std/Vm.sol";
import {BatchCallDelegation} from "../src/BatchCallDelegation.sol";

contract BatchCallDelegationScript is Script {
    // Alice's address and private key (EOA with no initial contract code).
    address payable ALICE_ADDRESS = payable(0x70997970C51812dc3A010C7d01b50e0d17dc79C8);
    uint256 constant ALICE_PK = 0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d;

    // Bob's address and private key (Bob will execute transactions on Alice's behalf).
    address constant BOB_ADDRESS = 0x3C44CdDdB6a900fa2b585dd299e03d12FA4293BC;
    uint256 constant BOB_PK = 0x5de4111afa1a4b94908f83103eb1f1706367c2e68ca870fc3fb9a804cdab365a;

    address constant RECEIVER_1 = 0x14dC79964da2C08b23698B3D3cc7Ca32193d9955;
    address constant RECEIVER_2 = 0x9965507D1a55bcC2695C58ba16FB37d819B0A4dc;

    uint256 constant DEPLOYER_PK = 0x2a871d0798f97d79848a013d4936a73bf4cc922c825d33c1cf7073dff6d409c6;

    function run() public {
        BatchCallDelegation.Call[] memory aliceCalls = new BatchCallDelegation.Call[](1);
        aliceCalls[0] = BatchCallDelegation.Call({to: RECEIVER_1, value: 5 ether, data: ""});

        BatchCallDelegation.Call[] memory bobCalls = new BatchCallDelegation.Call[](2);
        bobCalls[0] = BatchCallDelegation.Call({to: RECEIVER_1, value: 5 ether, data: ""});
        bobCalls[1] = BatchCallDelegation.Call({to: RECEIVER_2, value: 1 ether, data: ""});

        vm.startBroadcast(DEPLOYER_PK);
        BatchCallDelegation batcher = new BatchCallDelegation();
        vm.stopBroadcast();

        vm.startBroadcast(ALICE_PK);
        vm.signAndAttachDelegation(address(batcher), ALICE_PK);
        vm.signAndAttachDelegation(address(batcher), BOB_PK);
        vm.signAndAttachDelegation(address(batcher), BOB_PK);

        BatchCallDelegation(BOB_ADDRESS).execute(bobCalls);

        vm.stopBroadcast();
    }
}
   "#,
        );

    let node_config = NodeConfig::test().with_hardfork(Some(EthereumHardfork::Prague.into()));
    let (api, handle) = spawn(node_config).await;

    cmd.args([
        "script",
        "script/BatchCallDelegationScript.s.sol",
        "--rpc-url",
        &handle.http_endpoint(),
        "--non-interactive",
        "--slow",
        "--broadcast",
        "--evm-version",
        "prague",
    ])
    .assert_success()
    .stdout_eq(successful_broadcast_stdout());

    // Alice nonce should be 2 (tx sender and one auth)
    let alice_acc = api
        .get_account(address!("0x70997970C51812dc3A010C7d01b50e0d17dc79C8"), None)
        .await
        .unwrap();
    assert_eq!(alice_acc.nonce, 2);

    // Bob nonce should be 2 (two auths) and balance reduced by 6 ETH.
    let bob_acc = api
        .get_account(address!("0x3C44CdDdB6a900fa2b585dd299e03d12FA4293BC"), None)
        .await
        .unwrap();
    assert_eq!(bob_acc.nonce, 2);
    assert_eq!(bob_acc.balance.to_string(), "94000000000000000000");

    // Receiver balances should be updated with 5 ETH and 1 ETH.
    let receiver1 = api
        .get_account(address!("0x14dC79964da2C08b23698B3D3cc7Ca32193d9955"), None)
        .await
        .unwrap();
    assert_eq!(receiver1.nonce, 0);
    assert_eq!(receiver1.balance.to_string(), "105000000000000000000");
    let receiver2 = api
        .get_account(address!("0x9965507D1a55bcC2695C58ba16FB37d819B0A4dc"), None)
        .await
        .unwrap();
    assert_eq!(receiver2.nonce, 0);
    assert_eq!(receiver2.balance.to_string(), "101000000000000000000");
}

// Tests that sponsored EIP-7702 authorities have their nonce bumped after a broadcast
// transaction consumes their authorization.
// Bob sponsors two delegations for Alice in separate transactions, then Alice broadcasts herself.
#[forgetest_init]
async fn can_broadcast_txes_with_sponsored_auth_nonces(prj: _, cmd: _) {
    prj.add_source(
        "Implementation.sol",
        r#"
contract Implementation {
    event Called(uint256 id);

    uint256 immutable id;

    constructor(uint256 id_) {
        id = id_;
    }

    function ping() external returns (uint256) {
        emit Called(id);
        return id;
    }
}
   "#,
    );

    prj.add_script(
        "SponsoredDelegationScript.s.sol",
        r#"
import {Script} from "forge-std/Script.sol";
import {Vm} from "forge-std/Vm.sol";
import {Implementation} from "../src/Implementation.sol";

contract SponsoredDelegationScript is Script {
    address constant ALICE_ADDRESS = 0x70997970C51812dc3A010C7d01b50e0d17dc79C8;
    uint256 constant ALICE_PK = 0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d;
    uint256 constant BOB_PK = 0x5de4111afa1a4b94908f83103eb1f1706367c2e68ca870fc3fb9a804cdab365a;

    function run() public {
        vm.startBroadcast(BOB_PK);
        Implementation implementation1 = new Implementation(1);
        Implementation implementation2 = new Implementation(2);

        Vm.SignedDelegation memory first = vm.signAndAttachDelegation(address(implementation1), ALICE_PK);
        require(first.nonce == 0, "first auth nonce");
        require(Implementation(ALICE_ADDRESS).ping() == 1, "first local call");

        Vm.SignedDelegation memory second = vm.signAndAttachDelegation(address(implementation2), ALICE_PK);
        require(second.nonce == 1, "second auth nonce");
        require(Implementation(ALICE_ADDRESS).ping() == 2, "second local call");
        vm.stopBroadcast();

        vm.startBroadcast(ALICE_PK);
        new Implementation(3);
        vm.stopBroadcast();
    }
}
   "#,
    );

    let node_config = NodeConfig::test().with_hardfork(Some(EthereumHardfork::Prague.into()));
    let (api, handle) = spawn(node_config).await;

    cmd.args([
        "script",
        "script/SponsoredDelegationScript.s.sol",
        "--rpc-url",
        &handle.http_endpoint(),
        "--non-interactive",
        "--slow",
        "--broadcast",
        "--evm-version",
        "prague",
    ])
    .assert_success()
    .stdout_eq(successful_broadcast_stdout());

    let alice = address!("0x70997970C51812dc3A010C7d01b50e0d17dc79C8");
    let bob = address!("0x3C44CdDdB6a900fa2b585dd299e03d12FA4293BC");

    // Alice should be delegated to the second implementation.
    let mut expected_code = hex!("ef0100").to_vec();
    expected_code.extend_from_slice(bob.create(1).as_slice());
    assert_eq!(api.get_code(alice, None).await.unwrap(), Bytes::from(expected_code));

    // Alice nonce should be 3 (two auths and one tx sent).
    assert_eq!(api.get_account(alice, None).await.unwrap().nonce, 3);
    assert!(!api.get_code(alice.create(2), None).await.unwrap().is_empty());
}

// <https://github.com/foundry-rs/foundry/issues/11159>
#[forgetest_init]
async fn check_broadcast_log_with_additional_contracts(prj: _, cmd: _) {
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
    prj.add_source(
        "Factory.sol",
        r#"
import {Counter} from "./Counter.sol";

contract Factory {
    Counter public initial = new Counter();

    function deployCounter() public returns (Counter) {
        return new Counter();
    }
}
   "#,
    );
    let deploy_script = prj.add_script(
        "Factory.s.sol",
        r#"
import "forge-std/Script.sol";
import {Factory} from "../src/Factory.sol";
import {Counter} from "../src/Counter.sol";

contract FactoryScript is Script {
    Factory public factory;
    Counter public counter;

    function setUp() public {}

    function run() public {
        vm.startBroadcast();

        factory = new Factory();
        counter = factory.deployCounter();

        vm.stopBroadcast();
        vm.label(address(factory.initial()), "ConstructorCounter");
        vm.label(address(counter), "FactoryCounter");
    }
}
   "#,
    );

    let deploy_contract = deploy_script.display().to_string() + ":FactoryScript";
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let factory = handle.dev_accounts().next().unwrap().create(0);
    cmd.args([
        "script",
        &deploy_contract,
        "--root",
        prj.root().to_str().unwrap(),
        "--fork-url",
        &handle.http_endpoint(),
        "--slow",
        "--broadcast",
        "--private-key",
        "ac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
    ])
    .assert_success()
    .stderr_eq(format!(
        "\nDeployed contracts (chain 31337):\n  -                   Factory  {factory}\n  ConstructorCounter  Counter  {}\n  FactoryCounter      Counter  {}\n",
        factory.create(1), factory.create(2),
    ));

    let script_sequence: ScriptSequence<Ethereum> = foundry_common::fs::read_json_file(
        &prj.root().join("broadcast/Factory.s.sol/31337/run-latest.json"),
    )
    .unwrap();

    let counter_contract = script_sequence
        .transactions
        .get(1)
        .expect("no tx")
        .additional_contracts
        .first()
        .expect("no Counter contract");
    assert_eq!(counter_contract.contract_name, Some("Counter".to_string()));
    assert_eq!(counter_contract.label.as_deref(), Some("FactoryCounter"));
    assert_eq!(
        script_sequence.transactions[0].additional_contracts[0].label.as_deref(),
        Some("ConstructorCounter"),
    );
}

// <https://github.com/foundry-rs/foundry/issues/11213>
#[forgetest_init]
async fn call_to_non_contract_address_does_not_panic(prj: _, cmd: _) {
    let endpoint = rpc::next_http_archive_rpc_url();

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

    let deploy_script = prj.add_script(
        "Counter.s.sol",
        &r#"
import "forge-std/Script.sol";
import {Counter} from "../src/Counter.sol";

contract CounterScript is Script {
    Counter public counter;
    function setUp() public {}
    function run() public {
        vm.createSelectFork("<url>");
        vm.startBroadcast();
        counter = new Counter();
        vm.stopBroadcast();

        vm.createSelectFork("<url>");
        vm.startBroadcast();
        counter.increment();
        vm.stopBroadcast();
    }
}
   "#
        .replace("<url>", &endpoint),
    );

    let (_api, handle) = spawn(NodeConfig::test()).await;
    cmd.args([
        "script",
        &deploy_script.display().to_string(),
        "--root",
        prj.root().to_str().unwrap(),
        "--fork-url",
        &handle.http_endpoint(),
        "--slow",
        "--broadcast",
        "--private-key",
        "ac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
    ])
    .assert_failure()
    .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Traces:
  [..] → new CounterScript@[..]
    └─ ← [Return] 2162 bytes of code

  [..] CounterScript::setUp()
    └─ ← [Stop]

  [..] CounterScript::run()
    ├─ [..] VM::createSelectFork("<rpc url>")
    │   └─ ← [Return] 1
    ├─ [..] VM::startBroadcast()
    │   └─ ← [Return]
    ├─ [..] → new Counter@[..]
    │   └─ ← [Return] 481 bytes of code
    ├─ [..] VM::stopBroadcast()
    │   └─ ← [Return]
    ├─ [..] VM::createSelectFork("<rpc url>")
    │   └─ ← [Return] 2
    ├─ [..] VM::startBroadcast()
    │   └─ ← [Return]
    └─ ← [Revert] call to non-contract address [..]



"#]])
    .stderr_eq(str![[r#"
Error: script failed: EvmError: Revert

"#]]);
}

// Test that --verify without --broadcast fails with a clear error message
#[forgetest]
fn verify_without_broadcast_fails(prj: _, cmd: _) {
    let script = prj.add_source(
        "Counter",
        r#"
import "forge-std/Script.sol";

contract CounterScript is Script {
    function run() external {
        // Simple script that does nothing
    }
}
   "#,
    );

    cmd.args([
        "script",
        script.to_str().unwrap(),
        "--verify",
        "--rpc-url",
        "https://sepolia.infura.io/v3/test",
    ])
    .assert_failure()
    .stderr_eq(str![[r#"
error: the following required arguments were not provided:
  --broadcast

Usage: [..] script --broadcast --verify --rpc-url <URL> <PATH> [ARGS]...

For more information, try '--help'.

"#]]);
}

// <https://github.com/foundry-rs/foundry/issues/11855>
#[forgetest_init]
async fn can_broadcast_from_deploy_code_cheatcode(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    prj.add_script(
        "Counter.s.sol",
        r#"
import "forge-std/Script.sol";
import {Vm} from "forge-std/Vm.sol";
import {Counter} from "../src/Counter.sol";
contract CounterScript is Script {
    function run() public {
        vm.startBroadcast();
        address addr1 = vm.deployCode("src/Counter.sol:Counter");
        Counter(addr1).increment();
        vm.stopBroadcast();
    }
}
   "#,
    );

    let node_config = NodeConfig::test().with_hardfork(Some(EthereumHardfork::Prague.into()));
    let (_api, handle) = spawn(node_config).await;

    cmd.args([
        "script",
        "script/Counter.s.sol:CounterScript",
        "--rpc-url",
        &handle.http_endpoint(),
        "-vvvv",
        "--broadcast",
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Traces:
  [..] CounterScript::run()
    ├─ [0] VM::startBroadcast()
    │   └─ ← [Return]
    ├─ [..] VM::deployCode("src/Counter.sol:Counter")
    │   ├─ [..] → new Counter@0x5FbDB2315678afecb367f032d93F642f64180aa3
    │   │   └─ ← [Return] 481 bytes of code
    │   └─ ← [Return] Counter: [0x5FbDB2315678afecb367f032d93F642f64180aa3]
    ├─ [..] Counter::increment()
    │   └─ ← [Stop]
    ├─ [0] VM::stopBroadcast()
    │   └─ ← [Return]
    └─ ← [Stop]


Script ran successfully.

## Setting up 1 EVM.
==========================
Simulated On-chain Traces:

  [..] → new Counter@0x5FbDB2315678afecb367f032d93F642f64180aa3
    └─ ← [Return] 481 bytes of code

  [..] Counter::increment()
    └─ ← [Stop]


==========================

Chain 31337

[ESTIMATED_MAX_FEE_PER_GAS]
[ESTIMATED_BASE_FEE_PER_GAS]
[ESTIMATED_PRIORITY_FEE_PER_GAS]

[ESTIMATED_TOTAL_GAS_USED]

[ESTIMATED_AMOUNT_REQUIRED]

==========================


==========================

ONCHAIN EXECUTION COMPLETE & SUCCESSFUL.

[SAVED_TRANSACTIONS]

[SAVED_SENSITIVE_VALUES]


"#]]);
}

// Regression: Salted `new Foo{salt: ...}(args)` in scripts must NOT be rewritten to
// `vm.deployCode(...)` by the dynamic test linking preprocessor.
//
// NOTE: `dynamic_test_linking` config option is not yet taken into account by `forge script`.
// The config is set explicitly here so the test fails if there is a regression.
#[forgetest_init]
async fn can_broadcast_salted_create2_in_script(prj: _, cmd: _) {
    prj.update_config(|c| c.dynamic_test_linking = true);
    prj.add_source(
        "Token.sol",
        r#"
contract Token {
    string public name;
    constructor(string memory _name) { name = _name; }
}
        "#,
    );
    prj.add_script(
        "Salted.s.sol",
        r#"
import "forge-std/Script.sol";
import {Token} from "../src/Token.sol";
contract SaltedScript is Script {
    function run() external {
        vm.startBroadcast();
        new Token{salt: bytes32(uint256(0xDEADBEEF))}("SaltedTok");
        vm.stopBroadcast();
    }
}
        "#,
    );

    let (_api, handle) = spawn(NodeConfig::test()).await;
    cmd.args([
        "script",
        "script/Salted.s.sol:SaltedScript",
        "--rpc-url",
        &handle.http_endpoint(),
        "--broadcast",
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
    ])
    .assert_success();

    let run_latest = foundry_common::fs::json_files(&prj.root().join("broadcast"))
        .find(|path| path.ends_with("run-latest.json"))
        .expect("No broadcast artifacts");
    let content = foundry_common::fs::read_to_string(run_latest).unwrap();
    let json: Value = serde_json::from_str(&content).unwrap();
    let tx = &json["transactions"][0];

    assert_eq!(
        tx["transactionType"], "CREATE2",
        "salted broadcast must be recorded as CREATE2, got: {tx}"
    );
    assert_eq!(tx["contractName"], "Token");
    assert_eq!(tx["exactArtifactMatch"], true);
    assert_eq!(tx["arguments"][0], "SaltedTok");
}

// Regression: same as above but the script contract lives under `src/` (not the configured
// script directory). The preprocessor must still detect it as a script via inheritance
// (`is Script`) and leave salted new-expressions untouched.
#[forgetest_init]
async fn can_broadcast_salted_create2_in_src_script(prj: _, cmd: _) {
    prj.update_config(|c| c.dynamic_test_linking = true);
    prj.add_source(
        "Token.sol",
        r#"
contract Token {
    string public name;
    constructor(string memory _name) { name = _name; }
}
        "#,
    );
    prj.add_source(
        "SaltedSrc.s.sol",
        r#"
import "forge-std/Script.sol";
import {Token} from "./Token.sol";
contract SaltedSrcScript is Script {
    function run() external {
        vm.startBroadcast();
        new Token{salt: bytes32(uint256(0xDEADBEEF))}("SaltedSrc");
        vm.stopBroadcast();
    }
}
        "#,
    );

    let (_api, handle) = spawn(NodeConfig::test()).await;
    cmd.args([
        "script",
        "src/SaltedSrc.s.sol:SaltedSrcScript",
        "--rpc-url",
        &handle.http_endpoint(),
        "--broadcast",
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
    ])
    .assert_success();

    let run_latest = foundry_common::fs::json_files(&prj.root().join("broadcast"))
        .find(|path| path.ends_with("run-latest.json"))
        .expect("No broadcast artifacts");
    let content = foundry_common::fs::read_to_string(run_latest).unwrap();
    let json: Value = serde_json::from_str(&content).unwrap();
    let tx = &json["transactions"][0];

    assert_eq!(
        tx["transactionType"], "CREATE2",
        "salted broadcast must be recorded as CREATE2, got: {tx}"
    );
    assert_eq!(tx["contractName"], "Token");
    assert_eq!(tx["arguments"][0], "SaltedSrc");
}

// Regression: salted `vm.deployCode` must be broadcast through the CREATE2 factory so the
// on-chain address matches the address returned to the script, and must consume a single-call
// `vm.broadcast()`.
#[forgetest_init]
async fn can_broadcast_salted_deploy_code_in_script(prj: _, cmd: _) {
    prj.add_source(
        "Token.sol",
        r#"
contract Child {
    string public name;
    constructor(string memory _name) { name = _name; }
    function setName(string memory _name) external { name = _name; }
}

contract Token {
    string public name;
    address public child;
    constructor(string memory _name) payable {
        name = _name;
        child = address(new Child(_name));
        Child(child).setName("Child");
    }
    function setName(string memory _name) external { name = _name; }
}
        "#,
    );
    prj.add_script(
        "SaltedDeployCode.s.sol",
        r#"
import "forge-std/Script.sol";
import {Token} from "../src/Token.sol";
contract SaltedDeployCodeScript is Script {
    function run() external returns (address first, address second) {
        vm.broadcast();
        first = vm.deployCode("src/Token.sol:Token", abi.encode("First"), 1, bytes32(uint256(1)));
        Token(first).setName("Local");

        vm.startBroadcast();
        Token(first).setName("Updated");
        second = vm.deployCode("src/Token.sol:Token", abi.encode("Second"), bytes32(uint256(2)));
        vm.stopBroadcast();
    }
}
        "#,
    );

    for isolate in [false, true] {
        prj.update_config(|config| config.isolate = isolate);
        let (api, handle) = spawn(NodeConfig::test()).await;
        cmd.forge_fuse()
            .args([
                "script",
                "script/SaltedDeployCode.s.sol:SaltedDeployCodeScript",
                "--rpc-url",
                &handle.http_endpoint(),
                "--broadcast",
                "--private-key",
                "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
            ])
            .assert_success();

        let run_latest = foundry_common::fs::json_files(&prj.root().join("broadcast"))
            .find(|path| path.ends_with("run-latest.json"))
            .expect("No broadcast artifacts");
        let json: Value = foundry_common::fs::read_json_file(&run_latest).unwrap();
        let returned = |name: &str| -> Address {
            json["returns"][name]["value"].as_str().unwrap().parse().unwrap()
        };
        let (first, second) = (returned("first"), returned("second"));
        let transactions = json["transactions"].as_array().unwrap();
        let transaction_types = transactions
            .iter()
            .map(|tx| tx["transactionType"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(transaction_types, ["CREATE2", "CALL", "CREATE2"]);
        assert_eq!(transactions[0]["contractAddress"], first.to_string().to_lowercase());
        assert_eq!(transactions[1]["transaction"]["to"], first.to_string().to_lowercase());
        assert_eq!(transactions[2]["contractAddress"], second.to_string().to_lowercase());
        for (nonce, transaction) in transactions.iter().enumerate() {
            let recorded_nonce =
                transaction["transaction"]["nonce"].as_str().unwrap().parse::<U256>().unwrap();
            assert_eq!(recorded_nonce, U256::from(nonce));
        }

        for deployed in [first, second] {
            assert!(!api.get_code(deployed, None).await.unwrap().is_empty());
        }
        assert_eq!(api.balance(first, None).await.unwrap(), U256::ONE);
    }
}

// Regression: `type(Foo).creationCode` in scripts must not be rewritten to `vm.getCode(...)`.
// The injected cheatcode is `view`, so using it in a `pure` script helper breaks compilation.
#[forgetest_init]
fn can_build_script_creation_code_in_pure_function(prj: _, cmd: _) {
    prj.update_config(|c| c.dynamic_test_linking = true);
    prj.add_source(
        "Token.sol",
        r#"
contract Token {
    string public name;
    constructor(string memory _name) { name = _name; }
}
        "#,
    );
    prj.add_script(
        "CreationCode.s.sol",
        r#"
import "forge-std/Script.sol";
import {Token} from "../src/Token.sol";

contract CreationCodeScript is Script {
    function run() public {
        vm.broadcast();
        (bool ok,) = address(0).call(_getCreationCode());
        ok;
    }

    function _getCreationCode() internal pure returns (bytes memory) {
        return type(Token).creationCode;
    }
}
        "#,
    );

    cmd.args(["build"]).assert_success();
}

// Regression: tests and scripts must link shared libraries to the same CREATE2 address so that
// `type(Consumer).creationCode` is stable across both commands.
#[forgetest_init]
fn test_and_script_use_same_create2_library_linking(prj: _, cmd: _) {
    prj.update_config(|c| {
        c.dynamic_test_linking = false;
        c.create2_library_salt = alloy_primitives::B256::with_last_byte(0x42);
    });
    prj.add_source(
        "Consumer.sol",
        r#"
library ExternalLibrary {
    function value() external pure returns (uint256) { return 42; }
}

contract Consumer {
    function value() external pure returns (uint256) { return ExternalLibrary.value(); }
}
        "#,
    );
    prj.add_test(
        "CreationCode.t.sol",
        r#"
import {Test, console2} from "forge-std/Test.sol";
import {Consumer} from "../src/Consumer.sol";

contract CreationCodeTest is Test {
    function testCreationCodeHash() external {
        console2.log("CREATION_CODE_HASH", vm.toString(keccak256(type(Consumer).creationCode)));
        assertEq(new Consumer().value(), 42);
    }
}
        "#,
    );
    prj.add_script(
        "CreationCode.s.sol",
        r#"
import {Script, console2} from "forge-std/Script.sol";
import {Consumer} from "../src/Consumer.sol";

contract CreationCodeScript is Script {
    function run() external {
        console2.log("CREATION_CODE_HASH", vm.toString(keccak256(type(Consumer).creationCode)));
        require(new Consumer().value() == 42);
    }
}
        "#,
    );

    fn creation_code_hash(output: &[u8]) -> String {
        let output = String::from_utf8_lossy(output);
        let marker = "CREATION_CODE_HASH ";
        let start = output.find(marker).expect("missing creation code hash marker") + marker.len();
        output[start..].split_whitespace().next().unwrap().to_owned()
    }

    let test_output = cmd
        .forge_fuse()
        .args(["test", "--match-test", "testCreationCodeHash", "-vv"])
        .assert_success()
        .get_output()
        .stdout
        .clone();
    let script_output = cmd
        .forge_fuse()
        .args(["script", "script/CreationCode.s.sol:CreationCodeScript", "-vv"])
        .assert_success()
        .get_output()
        .stdout
        .clone();

    assert_eq!(creation_code_hash(&test_output), creation_code_hash(&script_output));
}

#[forgetest_init]
async fn flaky_can_deploy_with_broadcast_in_setup(prj: _, cmd: _) {
    prj.add_script(
        "Deploy.s.sol",
        r#"
import "forge-std/Script.sol";
import {Vm} from "forge-std/Vm.sol";
contract DeployScript is Script {
    function setUp() public {
        vm.startBroadcast();
    }

    function run() public {
        payable(address(0)).transfer(1 ether);

        vm.stopBroadcast();
    }
}
   "#,
    );

    let node_config = NodeConfig::test().with_hardfork(Some(EthereumHardfork::Prague.into()));
    let (_api, handle) = spawn(node_config).await;

    cmd.args([
        "script",
        "script/Deploy.s.sol:DeployScript",
        "--rpc-url",
        &handle.http_endpoint(),
        "-vvvv",
        "--broadcast",
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Traces:
  [37182] DeployScript::run()
    ├─ [2300] 0x0000000000000000000000000000000000000000::receive{value: 1000000000000000000}()
    │   └─ ← [Stop]
    ├─ [0] VM::stopBroadcast()
    │   └─ ← [Return]
    └─ ← [Stop]


Script ran successfully.

## Setting up 1 EVM.
==========================
Simulated On-chain Traces:

  [0] 0x0000000000000000000000000000000000000000::receive{value: 1000000000000000000}()
    └─ ← [Stop]


==========================

Chain 31337

[ESTIMATED_MAX_FEE_PER_GAS]
[ESTIMATED_BASE_FEE_PER_GAS]
[ESTIMATED_PRIORITY_FEE_PER_GAS]

[ESTIMATED_TOTAL_GAS_USED]

[ESTIMATED_AMOUNT_REQUIRED]

==========================


==========================

ONCHAIN EXECUTION COMPLETE & SUCCESSFUL.

[SAVED_TRANSACTIONS]

[SAVED_SENSITIVE_VALUES]


"#]]);
}

// <https://github.com/foundry-rs/foundry/issues/12151>
#[forgetest_init]
async fn can_execute_script_with_createx_and_via_ir(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.optimizer = Some(true);
        config.via_ir = true;
    });
    prj.add_script("CreateXScript.s.sol", include_str!("../fixtures/CreateXScript.sol"));

    let (_api, handle) = spawn(NodeConfig::test().with_auto_impersonate(true)).await;
    cmd.cast_fuse()
        .args([
            "send",
            "0xeD456e05CaAb11d66C4c797dD6c1D6f9A7F352b5",
            "--value",
            "1000000000000000000",
            "--from",
            "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266",
            "--unlocked",
            "--rpc-url",
            &handle.http_endpoint(),
        ])
        .assert_success();
    cmd.cast_fuse()
        .args(["publish", "0xf92f698085174876e800832dc6c08080b92f1660a06040523060805234801561001457600080fd5b50608051612e3e6100d860003960008181610603015281816107050152818161082b015281816108d50152818161127f01528181611375015281816113e00152818161141f015281816114a7015281816115b3015281816117d20152818161183d0152818161187c0152818161190401528181611ac501528181611c7801528181611ce301528181611d2201528181611daa01528181611fe901528181612206015281816122f20152818161244d015281816124a601526125820152612e3e6000f3fe60806040526004361061018a5760003560e01c806381503da1116100d6578063d323826a1161007f578063e96deee411610059578063e96deee414610395578063f5745aba146103a8578063f9664498146103bb57600080fd5b8063d323826a1461034f578063ddda0acb1461036f578063e437252a1461038257600080fd5b80639c36a286116100b05780639c36a28614610316578063a7db93f214610329578063c3fe107b1461033c57600080fd5b806381503da1146102d0578063890c283b146102e357806398e810771461030357600080fd5b80632f990e3f116101385780636cec2536116101125780636cec25361461027d57806374637a7a1461029d5780637f565360146102bd57600080fd5b80632f990e3f1461023757806331a7c8c81461024a57806342d654fc1461025d57600080fd5b806327fe18221161016957806327fe1822146101f15780632852527a1461020457806328ddd0461461021757600080fd5b8062d84acb1461018f57806326307668146101cb57806326a32fc7146101de575b600080fd5b6101a261019d366004612915565b6103ce565b60405173ffffffffffffffffffffffffffffffffffffffff909116815260200160405180910390f35b6101a26101d9366004612994565b6103e6565b6101a26101ec3660046129db565b610452565b6101a26101ff3660046129db565b6104de565b6101a2610212366004612a39565b610539565b34801561022357600080fd5b506101a2610232366004612a90565b6106fe565b6101a2610245366004612aa9565b61072a565b6101a2610258366004612aa9565b6107bb565b34801561026957600080fd5b506101a2610278366004612b1e565b6107c9565b34801561028957600080fd5b506101a2610298366004612a90565b610823565b3480156102a957600080fd5b506101a26102b8366004612b4a565b61084f565b6101a26102cb3660046129db565b611162565b6101a26102de366004612b74565b6111e8565b3480156102ef57600080fd5b506101a26102fe366004612bac565b611276565b6101a2610311366004612bce565b6112a3565b6101a2610324366004612994565b611505565b6101a2610337366004612c49565b6116f1565b6101a261034a366004612aa9565b611964565b34801561035b57600080fd5b506101a261036a366004612cd9565b6119ed565b6101a261037d366004612c49565b611a17565b6101a2610390366004612bce565b611e0c565b6101a26103a3366004612915565b611e95565b6101a26103b6366004612bce565b611ea4565b6101a26103c9366004612b74565b611f2d565b60006103dd8585858533611a17565b95945050505050565b6000806103f2846120db565b90508083516020850134f59150610408826123d3565b604051819073ffffffffffffffffffffffffffffffffffffffff8416907fb8fda7e00c6b06a2b54e58521bc5894fee35f1090e5a3bb6390bfe2b98b497f790600090a35092915050565b60006104d86104d260408051437fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffe08101406020830152419282019290925260608101919091524260808201524460a08201524660c08201523360e08201526000906101000160405160208183030381529060405280519060200120905090565b836103e6565b92915050565b600081516020830134f090506104f3816123d3565b60405173ffffffffffffffffffffffffffffffffffffffff8216907f4db17dd5e4732fb6da34a148104a592783ca119a1e7bb8829eba6cbadef0b51190600090a2919050565b600080610545856120db565b905060008460601b90506040517f3d602d80600a3d3981f3363d3d373d3d3d363d7300000000000000000000000081528160148201527f5af43d82803e903d91602b57fd5bf300000000000000000000000000000000006028820152826037826000f593505073ffffffffffffffffffffffffffffffffffffffff8316610635576040517fc05cee7a00000000000000000000000000000000000000000000000000000000815273ffffffffffffffffffffffffffffffffffffffff7f00000000000000000000000000000000000000000000000000000000000000001660048201526024015b60405180910390fd5b604051829073ffffffffffffffffffffffffffffffffffffffff8516907fb8fda7e00c6b06a2b54e58521bc5894fee35f1090e5a3bb6390bfe2b98b497f790600090a36000808473ffffffffffffffffffffffffffffffffffffffff1634876040516106a19190612d29565b60006040518083038185875af1925050503d80600081146106de576040519150601f19603f3d011682016040523d82523d6000602084013e6106e3565b606091505b50915091506106f382828961247d565b505050509392505050565b60006104d87f00000000000000000000000000000000000000000000000000000000000000008361084f565b60006107b36107aa60408051437fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffe08101406020830152419282019290925260608101919091524260808201524460a08201524660c08201523360e08201526000906101000160405160208183030381529060405280519060200120905090565b85858533611a17565b949350505050565b60006107b3848484336112a3565b60006040518260005260ff600b53836020527f21c35dbe1b344a2488cf3321d6ce542f8e9f305544ff09e4993a62319a497c1f6040526055600b20601452806040525061d694600052600160345350506017601e20919050565b60006104d8827f00000000000000000000000000000000000000000000000000000000000000006107c9565b600060607f9400000000000000000000000000000000000000000000000000000000000000610887600167ffffffffffffffff612d45565b67ffffffffffffffff16841115610902576040517f3c55ab3b00000000000000000000000000000000000000000000000000000000815273ffffffffffffffffffffffffffffffffffffffff7f000000000000000000000000000000000000000000000000000000000000000016600482015260240161062c565b836000036109c7576040517fd60000000000000000000000000000000000000000000000000000000000000060208201527fff00000000000000000000000000000000000000000000000000000000000000821660218201527fffffffffffffffffffffffffffffffffffffffff000000000000000000000000606087901b1660228201527f800000000000000000000000000000000000000000000000000000000000000060368201526037015b6040516020818303038152906040529150611152565b607f8411610a60576040517fd60000000000000000000000000000000000000000000000000000000000000060208201527fff0000000000000000000000000000000000000000000000000000000000000080831660218301527fffffffffffffffffffffffffffffffffffffffff000000000000000000000000606088901b16602283015260f886901b1660368201526037016109b1565b60ff8411610b1f576040517fd70000000000000000000000000000000000000000000000000000000000000060208201527fff0000000000000000000000000000000000000000000000000000000000000080831660218301527fffffffffffffffffffffffffffffffffffffffff000000000000000000000000606088901b1660228301527f8100000000000000000000000000000000000000000000000000000000000000603683015260f886901b1660378201526038016109b1565b61ffff8411610bff576040517fd80000000000000000000000000000000000000000000000000000000000000060208201527fff00000000000000000000000000000000000000000000000000000000000000821660218201527fffffffffffffffffffffffffffffffffffffffff000000000000000000000000606087901b1660228201527f820000000000000000000000000000000000000000000000000000000000000060368201527fffff00000000000000000000000000000000000000000000000000000000000060f086901b1660378201526039016109b1565b62ffffff8411610ce0576040517fd90000000000000000000000000000000000000000000000000000000000000060208201527fff00000000000000000000000000000000000000000000000000000000000000821660218201527fffffffffffffffffffffffffffffffffffffffff000000000000000000000000606087901b1660228201527f830000000000000000000000000000000000000000000000000000000000000060368201527fffffff000000000000000000000000000000000000000000000000000000000060e886901b166037820152603a016109b1565b63ffffffff8411610dc2576040517fda0000000000000000000000000000000000000000000000000000000000000060208201527fff00000000000000000000000000000000000000000000000000000000000000821660218201527fffffffffffffffffffffffffffffffffffffffff000000000000000000000000606087901b1660228201527f840000000000000000000000000000000000000000000000000000000000000060368201527fffffffff0000000000000000000000000000000000000000000000000000000060e086901b166037820152603b016109b1565b64ffffffffff8411610ea5576040517fdb0000000000000000000000000000000000000000000000000000000000000060208201527fff00000000000000000000000000000000000000000000000000000000000000821660218201527fffffffffffffffffffffffffffffffffffffffff000000000000000000000000606087901b1660228201527f850000000000000000000000000000000000000000000000000000000000000060368201527fffffffffff00000000000000000000000000000000000000000000000000000060d886901b166037820152603c016109b1565b65ffffffffffff8411610f89576040517fdc0000000000000000000000000000000000000000000000000000000000000060208201527fff00000000000000000000000000000000000000000000000000000000000000821660218201527fffffffffffffffffffffffffffffffffffffffff000000000000000000000000606087901b1660228201527f860000000000000000000000000000000000000000000000000000000000000060368201527fffffffffffff000000000000000000000000000000000000000000000000000060d086901b166037820152603d016109b1565b66ffffffffffffff841161106e576040517fdd0000000000000000000000000000000000000000000000000000000000000060208201527fff00000000000000000000000000000000000000000000000000000000000000821660218201527fffffffffffffffffffffffffffffffffffffffff000000000000000000000000606087901b1660228201527f870000000000000000000000000000000000000000000000000000000000000060368201527fffffffffffffff0000000000000000000000000000000000000000000000000060c886901b166037820152603e016109b1565b6040517fde0000000000000000000000000000000000000000000000000000000000000060208201527fff00000000000000000000000000000000000000000000000000000000000000821660218201527fffffffffffffffffffffffffffffffffffffffff000000000000000000000000606087901b1660228201527f880000000000000000000000000000000000000000000000000000000000000060368201527fffffffffffffffff00000000000000000000000000000000000000000000000060c086901b166037820152603f0160405160208183030381529060405291505b5080516020909101209392505050565b60006104d86111e260408051437fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffe08101406020830152419282019290925260608101919091524260808201524460a08201524660c08201523360e08201526000906101000160405160208183030381529060405280519060200120905090565b83611505565b600061126f61126860408051437fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffe08101406020830152419282019290925260608101919091524260808201524460a08201524660c08201523360e08201526000906101000160405160208183030381529060405280519060200120905090565b8484610539565b9392505050565b600061126f83837f00000000000000000000000000000000000000000000000000000000000000006119ed565b60008451602086018451f090506112b9816123d3565b60405173ffffffffffffffffffffffffffffffffffffffff8216907f4db17dd5e4732fb6da34a148104a592783ca119a1e7bb8829eba6cbadef0b51190600090a26000808273ffffffffffffffffffffffffffffffffffffffff168560200151876040516113279190612d29565b60006040518083038185875af1925050503d8060008114611364576040519150601f19603f3d011682016040523d82523d6000602084013e611369565b606091505b5091509150816113c9577f0000000000000000000000000000000000000000000000000000000000000000816040517fa57ca23900000000000000000000000000000000000000000000000000000000815260040161062c929190612d94565b73ffffffffffffffffffffffffffffffffffffffff7f00000000000000000000000000000000000000000000000000000000000000001631156114fb578373ffffffffffffffffffffffffffffffffffffffff167f000000000000000000000000000000000000000000000000000000000000000073ffffffffffffffffffffffffffffffffffffffff163160405160006040518083038185875af1925050503d8060008114611495576040519150601f19603f3d011682016040523d82523d6000602084013e61149a565b606091505b509092509050816114fb577f0000000000000000000000000000000000000000000000000000000000000000816040517fc2b3f44500000000000000000000000000000000000000000000000000000000815260040161062c929190612d94565b5050949350505050565b600080611511846120db565b905060006040518060400160405280601081526020017f67363d3d37363d34f03d5260086018f30000000000000000000000000000000081525090506000828251602084016000f5905073ffffffffffffffffffffffffffffffffffffffff81166115e0576040517fc05cee7a00000000000000000000000000000000000000000000000000000000815273ffffffffffffffffffffffffffffffffffffffff7f000000000000000000000000000000000000000000000000000000000000000016600482015260240161062c565b604051839073ffffffffffffffffffffffffffffffffffffffff8316907f2feea65dd4e9f9cbd86b74b7734210c59a1b2981b5b137bd0ee3e208200c906790600090a361162c83610823565b935060008173ffffffffffffffffffffffffffffffffffffffff1634876040516116569190612d29565b60006040518083038185875af1925050503d8060008114611693576040519150601f19603f3d011682016040523d82523d6000602084013e611698565b606091505b505090506116a681866124ff565b60405173ffffffffffffffffffffffffffffffffffffffff8616907f4db17dd5e4732fb6da34a148104a592783ca119a1e7bb8829eba6cbadef0b51190600090a25050505092915050565b6000806116fd876120db565b9050808651602088018651f59150611714826123d3565b604051819073ffffffffffffffffffffffffffffffffffffffff8416907fb8fda7e00c6b06a2b54e58521bc5894fee35f1090e5a3bb6390bfe2b98b497f790600090a36000808373ffffffffffffffffffffffffffffffffffffffff168660200151886040516117849190612d29565b60006040518083038185875af1925050503d80600081146117c1576040519150601f19603f3d011682016040523d82523d6000602084013e6117c6565b606091505b509150915081611826577f0000000000000000000000000000000000000000000000000000000000000000816040517fa57ca23900000000000000000000000000000000000000000000000000000000815260040161062c929190612d94565b73ffffffffffffffffffffffffffffffffffffffff7f0000000000000000000000000000000000000000000000000000000000000000163115611958578473ffffffffffffffffffffffffffffffffffffffff167f000000000000000000000000000000000000000000000000000000000000000073ffffffffffffffffffffffffffffffffffffffff163160405160006040518083038185875af1925050503d80600081146118f2576040519150601f19603f3d011682016040523d82523d6000602084013e6118f7565b606091505b50909250905081611958577f0000000000000000000000000000000000000000000000000000000000000000816040517fc2b3f44500000000000000000000000000000000000000000000000000000000815260040161062c929190612d94565b50505095945050505050565b60006107b36119e460408051437fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffe08101406020830152419282019290925260608101919091524260808201524460a08201524660c08201523360e08201526000906101000160405160208183030381529060405280519060200120905090565b858585336116f1565b6000604051836040820152846020820152828152600b8101905060ff815360559020949350505050565b600080611a23876120db565b905060006040518060400160405280601081526020017f67363d3d37363d34f03d5260086018f30000000000000000000000000000000081525090506000828251602084016000f5905073ffffffffffffffffffffffffffffffffffffffff8116611af2576040517fc05cee7a00000000000000000000000000000000000000000000000000000000815273ffffffffffffffffffffffffffffffffffffffff7f000000000000000000000000000000000000000000000000000000000000000016600482015260240161062c565b604051839073ffffffffffffffffffffffffffffffffffffffff8316907f2feea65dd4e9f9cbd86b74b7734210c59a1b2981b5b137bd0ee3e208200c906790600090a3611b3e83610823565b935060008173ffffffffffffffffffffffffffffffffffffffff1687600001518a604051611b6c9190612d29565b60006040518083038185875af1925050503d8060008114611ba9576040519150601f19603f3d011682016040523d82523d6000602084013e611bae565b606091505b50509050611bbc81866124ff565b60405173ffffffffffffffffffffffffffffffffffffffff8616907f4db17dd5e4732fb6da34a148104a592783ca119a1e7bb8829eba6cbadef0b51190600090a260608573ffffffffffffffffffffffffffffffffffffffff1688602001518a604051611c299190612d29565b60006040518083038185875af1925050503d8060008114611c66576040519150601f19603f3d011682016040523d82523d6000602084013e611c6b565b606091505b50909250905081611ccc577f0000000000000000000000000000000000000000000000000000000000000000816040517fa57ca23900000000000000000000000000000000000000000000000000000000815260040161062c929190612d94565b73ffffffffffffffffffffffffffffffffffffffff7f0000000000000000000000000000000000000000000000000000000000000000163115611dfe578673ffffffffffffffffffffffffffffffffffffffff167f000000000000000000000000000000000000000000000000000000000000000073ffffffffffffffffffffffffffffffffffffffff163160405160006040518083038185875af1925050503d8060008114611d98576040519150601f19603f3d011682016040523d82523d6000602084013e611d9d565b606091505b50909250905081611dfe577f0000000000000000000000000000000000000000000000000000000000000000816040517fc2b3f44500000000000000000000000000000000000000000000000000000000815260040161062c929190612d94565b505050505095945050505050565b60006103dd611e8c60408051437fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffe08101406020830152419282019290925260608101919091524260808201524460a08201524660c08201523360e08201526000906101000160405160208183030381529060405280519060200120905090565b868686866116f1565b60006103dd85858585336116f1565b60006103dd611f2460408051437fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffe08101406020830152419282019290925260608101919091524260808201524460a08201524660c08201523360e08201526000906101000160405160208183030381529060405280519060200120905090565b86868686611a17565b6000808360601b90506040517f3d602d80600a3d3981f3363d3d373d3d3d363d7300000000000000000000000081528160148201527f5af43d82803e903d91602b57fd5bf3000000000000000000000000000000000060288201526037816000f092505073ffffffffffffffffffffffffffffffffffffffff8216612016576040517fc05cee7a00000000000000000000000000000000000000000000000000000000815273ffffffffffffffffffffffffffffffffffffffff7f000000000000000000000000000000000000000000000000000000000000000016600482015260240161062c565b60405173ffffffffffffffffffffffffffffffffffffffff8316907f4db17dd5e4732fb6da34a148104a592783ca119a1e7bb8829eba6cbadef0b51190600090a26000808373ffffffffffffffffffffffffffffffffffffffff1634866040516120809190612d29565b60006040518083038185875af1925050503d80600081146120bd576040519150601f19603f3d011682016040523d82523d6000602084013e6120c2565b606091505b50915091506120d282828861247d565b50505092915050565b60008060006120e9846125b3565b9092509050600082600281111561210257612102612e02565b1480156121205750600081600281111561211e5761211e612e02565b145b1561215e57604080513360208201524691810191909152606081018590526080016040516020818303038152906040528051906020012092506123cc565b600082600281111561217257612172612e02565b1480156121905750600181600281111561218e5761218e612e02565b145b156121b0576121a9338560009182526020526040902090565b92506123cc565b60008260028111156121c4576121c4612e02565b03612233576040517f13b3a2a100000000000000000000000000000000000000000000000000000000815273ffffffffffffffffffffffffffffffffffffffff7f000000000000000000000000000000000000000000000000000000000000000016600482015260240161062c565b600182600281111561224757612247612e02565b1480156122655750600081600281111561226357612263612e02565b145b1561227e576121a9468560009182526020526040902090565b600182600281111561229257612292612e02565b1480156122b0575060028160028111156122ae576122ae612e02565b145b1561231f576040517f13b3a2a100000000000000000000000000000000000000000000000000000000815273ffffffffffffffffffffffffffffffffffffffff7f000000000000000000000000000000000000000000000000000000000000000016600482015260240161062c565b61239a60408051437fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffe08101406020830152419282019290925260608101919091524260808201524460a08201524660c08201523360e08201526000906101000160405160208183030381529060405280519060200120905090565b84036123a657836123c9565b604080516020810186905201604051602081830303815290604052805190602001205b92505b5050919050565b73ffffffffffffffffffffffffffffffffffffffff8116158061240b575073ffffffffffffffffffffffffffffffffffffffff81163b155b1561247a576040517fc05cee7a00000000000000000000000000000000000000000000000000000000815273ffffffffffffffffffffffffffffffffffffffff7f000000000000000000000000000000000000000000000000000000000000000016600482015260240161062c565b50565b82158061249f575073ffffffffffffffffffffffffffffffffffffffff81163b155b156124fa577f0000000000000000000000000000000000000000000000000000000000000000826040517fa57ca23900000000000000000000000000000000000000000000000000000000815260040161062c929190612d94565b505050565b811580612520575073ffffffffffffffffffffffffffffffffffffffff8116155b80612540575073ffffffffffffffffffffffffffffffffffffffff81163b155b156125af576040517fc05cee7a00000000000000000000000000000000000000000000000000000000815273ffffffffffffffffffffffffffffffffffffffff7f000000000000000000000000000000000000000000000000000000000000000016600482015260240161062c565b5050565b600080606083901c3314801561261057508260141a60f81b7effffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff19167f0100000000000000000000000000000000000000000000000000000000000000145b1561262057506000905080915091565b606083901c3314801561265a57507fff00000000000000000000000000000000000000000000000000000000000000601484901a60f81b16155b1561266b5750600090506001915091565b33606084901c036126825750600090506002915091565b606083901c1580156126db57508260141a60f81b7effffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff19167f0100000000000000000000000000000000000000000000000000000000000000145b156126ec5750600190506000915091565b606083901c15801561272557507fff00000000000000000000000000000000000000000000000000000000000000601484901a60f81b16155b1561273557506001905080915091565b606083901c61274a5750600190506002915091565b8260141a60f81b7effffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff19167f0100000000000000000000000000000000000000000000000000000000000000036127a55750600290506000915091565b8260141a60f81b7effffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff19166000036127e15750600290506001915091565b506002905080915091565b7f4e487b7100000000000000000000000000000000000000000000000000000000600052604160045260246000fd5b600082601f83011261282c57600080fd5b813567ffffffffffffffff80821115612847576128476127ec565b604051601f83017fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffe0908116603f0116810190828211818310171561288d5761288d6127ec565b816040528381528660208588010111156128a657600080fd5b836020870160208301376000602085830101528094505050505092915050565b6000604082840312156128d857600080fd5b6040516040810181811067ffffffffffffffff821117156128fb576128fb6127ec565b604052823581526020928301359281019290925250919050565b60008060008060a0858703121561292b57600080fd5b84359350602085013567ffffffffffffffff8082111561294a57600080fd5b6129568883890161281b565b9450604087013591508082111561296c57600080fd5b506129798782880161281b565b92505061298986606087016128c6565b905092959194509250565b600080604083850312156129a757600080fd5b82359150602083013567ffffffffffffffff8111156129c557600080fd5b6129d18582860161281b565b9150509250929050565b6000602082840312156129ed57600080fd5b813567ffffffffffffffff811115612a0457600080fd5b6107b38482850161281b565b803573ffffffffffffffffffffffffffffffffffffffff81168114612a3457600080fd5b919050565b600080600060608486031215612a4e57600080fd5b83359250612a5e60208501612a10565b9150604084013567ffffffffffffffff811115612a7a57600080fd5b612a868682870161281b565b9150509250925092565b600060208284031215612aa257600080fd5b5035919050565b600080600060808486031215612abe57600080fd5b833567ffffffffffffffff80821115612ad657600080fd5b612ae28783880161281b565b94506020860135915080821115612af857600080fd5b50612b058682870161281b565b925050612b1585604086016128c6565b90509250925092565b60008060408385031215612b3157600080fd5b82359150612b4160208401612a10565b90509250929050565b60008060408385031215612b5d57600080fd5b612b6683612a10565b946020939093013593505050565b60008060408385031215612b8757600080fd5b612b9083612a10565b9150602083013567ffffffffffffffff8111156129c557600080fd5b60008060408385031215612bbf57600080fd5b50508035926020909101359150565b60008060008060a08587031215612be457600080fd5b843567ffffffffffffffff80821115612bfc57600080fd5b612c088883890161281b565b95506020870135915080821115612c1e57600080fd5b50612c2b8782880161281b565b935050612c3b86604087016128c6565b915061298960808601612a10565b600080600080600060c08688031215612c6157600080fd5b85359450602086013567ffffffffffffffff80821115612c8057600080fd5b612c8c89838a0161281b565b95506040880135915080821115612ca257600080fd5b50612caf8882890161281b565b935050612cbf87606088016128c6565b9150612ccd60a08701612a10565b90509295509295909350565b600080600060608486031215612cee57600080fd5b8335925060208401359150612b1560408501612a10565b60005b83811015612d20578181015183820152602001612d08565b50506000910152565b60008251612d3b818460208701612d05565b9190910192915050565b67ffffffffffffffff828116828216039080821115612d8d577f4e487b7100000000000000000000000000000000000000000000000000000000600052601160045260246000fd5b5092915050565b73ffffffffffffffffffffffffffffffffffffffff831681526040602082015260008251806040840152612dcf816060850160208701612d05565b601f017fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffe016919091016060019392505050565b7f4e487b7100000000000000000000000000000000000000000000000000000000600052602160045260246000fdfea164736f6c6343000817000a1ca005f70bf8a1493291468f36ef23b05eb3a4f1807f6b4022942a4104b7537bfc36a029528c0c29546c81e7d78b0277ef87031541bdc96427b246ecedb6d74cd3ed62", "--rpc-url", &handle.http_endpoint()])
        .assert_success();
    cmd.forge_fuse()
        .args([
            "script",
            "script/CreateXScript.s.sol:CreateXScript",
            "--rpc-url",
            &handle.http_endpoint(),
            "--slow",
            "--sender",
            "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266",
            "--private-key",
            "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
            "--broadcast",
        ])
        .assert_success();
}

#[forgetest_init]
async fn script_can_run_with_live_logs_flag(prj: _, cmd: _) {
    prj.add_script(
        "Foo.s.sol",
        r#"
import {Script, console} from "forge-std/Script.sol";

contract Foo is Script {
    function setUp() pure public {
        console.log("Setup");
    }

    function run() pure public {
        console.log("Run %d", uint256(1));
    }
}
    "#,
    );

    cmd.forge_fuse()
        .args(["script", "script/Foo.s.sol", "--live-logs"])
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Setup
Run 1
Script ran successfully.
[GAS]

"#]]);

    // `--json` keeps stdout for the result, which carries the logs instead.
    cmd.forge_fuse()
        .args(["script", "script/Foo.s.sol", "--live-logs", "--json"])
        .assert_json_stdout(str![[r#"
{
  "logs": [
    "Setup",
    "Run 1"
  ],
  "...": "{...}"
}
"#]]);
}

#[forgetest_init]
async fn script_can_run_with_live_logs_config(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.live_logs = true;
    });

    prj.add_script(
        "Foo.s.sol",
        r#"
import {Script, console} from "forge-std/Script.sol";

contract Foo is Script {
    function setUp() pure public {
        console.log("Setup");
    }

    function run() pure public {
        console.log("Run %d", uint256(1));
    }
}
    "#,
    );

    cmd.forge_fuse().args(["script", "script/Foo.s.sol"]).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Setup
Run 1
Script ran successfully.
[GAS]

"#]]);
}

// Regression test for https://github.com/foundry-rs/foundry/issues/13576
// On Arbitrum, `block.number` is remapped to the L1 block number. Previously,
// fork block pinning used the remapped L1 block number, causing the fork to
// fetch state from an ancient block where contracts did not exist.
#[forgetest_init]
fn flaky_can_call_arbitrum_contract_in_script(prj: _, cmd: _) {
    let script = prj.add_source(
        "ArbScript",
        r#"
import "forge-std/Script.sol";

interface IERC20 {
    function name() external view returns (string memory);
}

contract ArbScript is Script {
    function run() external view {
        // USDC on Arbitrum — a contract with zero ETH balance.
        // Before the fix, the fork pinned to the L1 block number, fetching state from
        // an ancient block (Sept 2022) where USDC did not exist, causing
        // "call to non-contract address".
        IERC20 usdc = IERC20(0xaf88d065e77c8cC2239327C5EDb3A432268e5831);
        string memory n = usdc.name();
        require(bytes(n).length > 0, "name should not be empty");
    }
}
    "#,
    );

    let rpc = foundry_test_utils::rpc::next_rpc_endpoint(alloy_chains::NamedChain::Arbitrum);

    cmd.arg("script").arg(script).args(["--fork-url", rpc.as_str(), "-vvvv"]).assert_success();
}

#[forgetest]
fn script_rejects_unsupported_remote_sponsor(cmd: _) {
    cmd.args([
        "script",
        "src/Counter.s.sol:CounterScript",
        "--sponsor-url",
        "https://sponsor.tempo.xyz/tp_test",
    ])
    .assert_failure()
    .stderr_eq(str![[r#"
Error: --sponsor-url is not supported by forge script; use --tempo.sponsor with --tempo.sponsor-signer or --tempo.sponsor-sig

"#]]);
}

#[forgetest]
fn script_rejects_post_quantum_key(cmd: _) {
    cmd.args(["script", "script/Counter.s.sol", "--tempo.pq-key", "ml-dsa-65+env://KEY"])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: --tempo.pq-key is not supported by forge script; use cast send, or --tempo.owner for a post-quantum owner of a configurable account

"#]]);
}

#[forgetest_init]
async fn script_batch_rejects_non_tempo_network(prj: _, cmd: _) {
    let script = prj.add_source(
        "BatchOnly",
        r#"
import "forge-std/Script.sol";
contract BatchOnly is Script {
    function run() external {
        vm.startBroadcast();
        vm.stopBroadcast();
    }
}
"#,
    );

    let (_api, handle) = spawn(NodeConfig::test()).await;

    cmd.arg("script")
        .arg(script)
        .args([
            "--rpc-url",
            handle.http_endpoint().as_str(),
            "--private-key",
            "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
            "--broadcast",
            "--batch",
        ])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: --batch mode is only supported on Tempo networks

"#]]);
}

/// Asserts that the dry-run sequence under `root` rewrote every CREATE to a unique CREATE2
/// call targeting the Arachnid factory.
fn assert_create2_rewrite_dry_run(root: &std::path::Path) {
    let run_latest = foundry_common::fs::json_files(&root.join("broadcast"))
        .find(|file| file.ends_with("dry-run/run-latest.json"))
        .expect("no dry-run broadcast artifact found");

    let json: Value = foundry_common::fs::read_json_file(&run_latest).unwrap();
    let txs = json["transactions"].as_array().unwrap();
    assert_eq!(txs.len(), 3, "three CREATE attempts in script");

    let factory = foundry_evm::constants::DEFAULT_CREATE2_DEPLOYER.to_string().to_lowercase();
    for tx in txs {
        assert_eq!(tx["transactionType"], "CREATE2", "plain CREATE was rewritten");
        assert_eq!(tx["transaction"]["to"].as_str().unwrap().to_lowercase(), factory);
        assert_eq!(tx["isFixedGasLimit"], false, "rewritten CREATE gas must be estimated");
    }

    let addrs: std::collections::HashSet<_> =
        txs.iter().map(|t| t["contractAddress"].as_str().unwrap().to_owned()).collect();
    assert_eq!(addrs.len(), 3, "rewritten CREATE2 addresses should be unique");
}

// Dry-run against a local anvil to verify CREATE→CREATE2 rewriting.
#[forgetest_init]
async fn script_batch_rewrites_creates_to_create2(prj: _, cmd: _) {
    let script = prj.add_source("MultiDeploy", MULTI_DEPLOY_SCRIPT);

    // Tempo mode pre-deploys the Arachnid CREATE2 factory and PATH_USD fee token.
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let dev = handle.dev_accounts().next().unwrap();

    cmd.arg("script").arg(script).args([
        "--tc",
        "MultiDeploy",
        "--rpc-url",
        &handle.http_endpoint(),
        "--sender",
        format!("{dev:?}").as_str(),
        "--batch",
        "--network",
        "tempo",
    ]);
    cmd.assert_success();

    assert_create2_rewrite_dry_run(prj.root());
}

#[forgetest_init]
async fn tempo_batch_resume_reuses_signed_payload(prj: _, cmd: _) {
    let source = MULTI_DEPLOY_SCRIPT.replace(
        "vm.startBroadcast();",
        "vm.envUint(\"BATCH_EXECUTION_REQUIRED\"); vm.startBroadcast();",
    );
    let script = prj.add_source("MultiDeploy", &source);
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    api.anvil_set_auto_mine(false).await.unwrap();
    let (rpc, submissions, reached, release) = spawn_rpc_proxy_blocking_first_submission(
        handle.http_endpoint(),
        "eth_sendRawTransaction",
        false,
    )
    .await;
    let private_key = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
    let sender = handle.dev_accounts().next().unwrap();
    cmd.env("BATCH_EXECUTION_REQUIRED", "1");

    cmd.arg("script").arg(&script).args([
        "--tc",
        "MultiDeploy",
        "--rpc-url",
        &rpc,
        "--private-key",
        private_key,
        "--broadcast",
        "--batch",
        "--network",
        "tempo",
    ]);
    let mut child = KillOnDrop::spawn(cmd.cmd());
    tokio::time::timeout(Duration::from_secs(30), reached.notified())
        .await
        .expect("Forge did not reach the blocked batch submission");

    let path = latest_broadcast_path(prj.root());
    let sequence: Value = foundry_common::fs::read_json_file(&path).unwrap();
    let transactions = sequence["transactions"].as_array().unwrap();
    assert_eq!(transactions.len(), 3);
    assert!(transactions.iter().all(|tx| tx["hash"].is_null()));
    assert!(sequence["pending"].as_array().unwrap().is_empty());
    assert!(sequence["receipts"].as_array().unwrap().is_empty());
    let deployed = transactions
        .iter()
        .map(|tx| tx["contractAddress"].as_str().unwrap().parse::<Address>().unwrap())
        .collect::<Vec<_>>();
    let recovery_path = foundry_common::fs::json_files(&prj.root().join("cache"))
        .find(|path| path.to_string_lossy().ends_with(".recovery.json"))
        .expect("no authoritative recovery snapshot");
    let recovery: Value = foundry_common::fs::read_json_file(&recovery_path).unwrap();
    let attempt = &recovery["deployments"][0]["attempts"][0];
    assert_eq!(attempt["members"].as_array().unwrap().len(), 3);
    assert_eq!(attempt["kind"]["kind"], "signed");
    assert!(attempt["kind"]["payload"]["payload"].is_string());
    assert!(child.is_running(), "Forge exited before it could be interrupted");
    let output = child.kill_and_wait();
    assert!(!output.status.success(), "Forge unexpectedly succeeded");
    #[cfg(unix)]
    assert_eq!(output.status.signal(), Some(9), "Forge was not terminated by SIGKILL");
    release.notify_one();

    api.anvil_set_auto_mine(true).await.unwrap();
    cmd.forge_fuse();
    cmd.unset_env("BATCH_EXECUTION_REQUIRED");
    cmd.arg("script").arg(&script).args([
        "--tc",
        "MultiDeploy",
        "--rpc-url",
        &rpc,
        "--resume",
        "--batch",
        "--network",
        "tempo",
    ]);
    cmd.assert_success();

    let sequence: Value = foundry_common::fs::read_json_file(&path).unwrap();
    assert!(sequence["pending"].as_array().unwrap().is_empty());
    let receipts = sequence["receipts"].as_array().unwrap();
    assert_eq!(receipts.len(), 3);
    let hash = receipts[0]["transactionHash"].as_str().unwrap();
    assert!(receipts.iter().all(|receipt| receipt["transactionHash"] == hash));
    let provider = handle.http_provider();
    assert_eq!(provider.get_transaction_count(sender).await.unwrap(), 1);
    {
        let submissions = submissions.lock().unwrap();
        assert_eq!(submissions.len(), 2);
        assert_eq!(submissions[0], submissions[1]);
    }
    for address in &deployed {
        assert!(!provider.get_code_at(*address).await.unwrap().is_empty());
    }
    assert_eq!(
        provider.get_storage_at(deployed[1], U256::ZERO).await.unwrap(),
        U256::from_be_slice(deployed[0].as_slice())
    );
    assert_eq!(provider.get_storage_at(deployed[2], U256::ZERO).await.unwrap(), U256::from(0x1234));
}

// Tempo batch fees are reported in the fee token named by the receipt, not the chain's native
// currency.
#[forgetest_init]
async fn tempo_batch_reports_fee_token(prj: _, cmd: _) {
    let script = prj.add_source("MultiDeploy", MULTI_DEPLOY_SCRIPT);
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let args = [
        "--tc",
        "MultiDeploy",
        "--rpc-url",
        &rpc,
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--network",
        "tempo",
        "--broadcast",
    ];

    cmd.arg("script").arg(&script).args(args).arg("--batch").assert_success().stdout_eq(str![[
        r#"
...
Total Paid: [..] AlphaUSD ([..] gas)
...
"#
    ]]);
}

// A reverted batch is recorded outside `receipts`, and resume warns about it without resubmitting.
#[forgetest_init]
async fn tempo_batch_resume_skips_recorded_revert(prj: _, cmd: _) {
    let gate = address!("0x000000000000000000000000000000000000bEEF");
    let script = prj.add_script(
        "RevertedBatch.s.sol",
        r#"
import "forge-std/Script.sol";

contract RevertedBatch is Script {
    function run() external {
        vm.startBroadcast();
        for (uint256 i; i < 2; i++) {
            (bool success,) = address(0x000000000000000000000000000000000000bEEF).call("");
            require(success);
        }
        vm.stopBroadcast();
    }
}
"#,
    );
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    // Runtime that reverts once storage slot 0 is set.
    api.anvil_set_code(gate, bytes!("60005415600b57600080fd5b00")).await.unwrap();
    api.anvil_set_auto_mine(false).await.unwrap();
    let rpc = handle.http_endpoint();
    let sender = handle.dev_accounts().next().unwrap();
    let args = [
        "--tc",
        "RevertedBatch",
        "--rpc-url",
        &rpc,
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--batch",
        "--network",
        "tempo",
    ];

    cmd.forge_fuse().arg("script").arg(&script).args(args).arg("--broadcast");
    let mut child = KillOnDrop::spawn(cmd.cmd());
    let (path, reverted) = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(path) =
                foundry_common::fs::json_files(&prj.root().join("broadcast")).find(|file| {
                    file.ends_with("run-latest.json") && !file.to_string_lossy().contains("dry-run")
                })
                && let Ok(sequence) = foundry_common::fs::read_json_file::<Value>(&path)
                && let Some(hash) = sequence["pending"].get(0)
            {
                break (path, hash.as_str().unwrap().to_string());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the batch was not checkpointed");
    api.anvil_set_storage_at(gate, U256::ZERO, B256::with_last_byte(1)).await.unwrap();
    api.mine_one().await.unwrap();
    api.anvil_set_auto_mine(true).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while child.is_running() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("forge did not finish");
    let output = child.kill_and_wait();
    assert!(!output.status.success());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "Paying gas in AlphaUSD (0x20C0000000000000000000000000000000000001)\nError: Batch transaction failed (reverted)\n"
    );

    let provider = handle.http_provider();
    for _ in 0..2 {
        let sequence: Value = foundry_common::fs::read_json_file(&path).unwrap();
        assert_eq!(sequence["reverted"], serde_json::json!([reverted]));
        assert!(sequence["receipts"].as_array().unwrap().is_empty());
        assert!(sequence["pending"].as_array().unwrap().is_empty());
        assert_eq!(provider.get_transaction_count(sender).await.unwrap(), 1);

        cmd.forge_fuse().arg("script").arg(&script).args(args).arg("--resume");
        cmd.assert_success().stderr_eq(format!(
            "Warning: Transaction {reverted} on chain 31337 reverted; resume will not resubmit it.\n"
        ));
    }
}

// A sponsored dry run cannot be broadcast as a batch without its sponsor.
#[forgetest_init]
async fn tempo_batch_resume_requires_original_sponsor(prj: _, cmd: _) {
    let script = prj.add_source("MultiDeploy", MULTI_DEPLOY_SCRIPT);
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let wallets = handle.dev_wallets().take(2).collect::<Vec<_>>();
    let sender = wallets[0].address();
    let sender_key = hex::encode_prefixed(wallets[0].credential().to_bytes());
    let sponsor = wallets[1].address();
    let sponsor_key =
        format!("private-key://{}", hex::encode_prefixed(wallets[1].credential().to_bytes()));
    let rpc = handle.http_endpoint();
    let args = ["--tc", "MultiDeploy", "--rpc-url", &rpc, "--private-key", &sender_key, "--batch"];

    cmd.arg("script").arg(&script).args(args).args([
        "--network",
        "tempo",
        "--tempo.fee-token",
        "PathUSD",
        "--tempo.sponsor",
        &sponsor.to_string(),
        "--tempo.sponsor-signer",
        &sponsor_key,
    ]);
    cmd.assert_success();

    cmd.forge_fuse().arg("script").arg(&script).args(args).args(["--resume", "--network", "tempo"]);
    cmd.assert_failure().stderr_eq(format!(
        "Error: this deployment is sponsored by {sponsor}; pass `--tempo.sponsor {sponsor}` with `--tempo.sponsor-signer` or `--tempo.sponsor-sig` to prepare its remaining transactions\n"
    ));
    assert_eq!(handle.http_provider().get_transaction_count(sender).await.unwrap(), 0);
}

// Resumes a PathUSD batch dry run with `resume_args` and checks which fee token pays for it.
async fn tempo_batch_resume_fee_token(
    prj: TestProject,
    mut cmd: TestCommand,
    resume_args: &[&str],
    expected: (&str, Address),
) {
    let script = prj.add_source("MultiDeploy", MULTI_DEPLOY_SCRIPT);
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let args = [
        "--tc",
        "MultiDeploy",
        "--rpc-url",
        &rpc,
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--batch",
        "--network",
        "tempo",
    ];

    cmd.arg("script").arg(&script).args(args).args(["--tempo.fee-token", "PathUSD"]);
    cmd.assert_success();

    cmd.forge_fuse().arg("script").arg(&script).args(args).arg("--resume").args(resume_args);
    cmd.assert_success().stderr_eq(format!(
        "Paying gas in {} ({})\n\nDeployed contracts (chain 31337):\n  A  0x[..]\n  B  0x[..]\n  C  0x[..]\n",
        expected.0, expected.1,
    ));
    let sequence: Value =
        foundry_common::fs::read_json_file(&latest_broadcast_path(prj.root())).unwrap();
    let receipts = sequence["receipts"].as_array().unwrap();
    assert_eq!(receipts.len(), 3);
    for receipt in receipts {
        assert_eq!(receipt["feeToken"].as_str().unwrap().parse::<Address>().unwrap(), expected.1);
    }
}

// A batch rebuilt on resume keeps the fee token recorded by the dry run.
#[forgetest_init]
async fn tempo_batch_resume_keeps_recorded_fee_token(prj: _, cmd: _) {
    let path_usd = address!("0x20C0000000000000000000000000000000000000");
    tempo_batch_resume_fee_token(prj, cmd, &[], ("PathUSD", path_usd)).await;
}

// An explicit `--tempo.fee-token` still replaces the recorded fee token on batch resume.
#[forgetest_init]
async fn tempo_batch_resume_fee_token_flag_overrides_recorded(prj: _, cmd: _) {
    let beta_usd = address!("0x20C0000000000000000000000000000000000002");
    tempo_batch_resume_fee_token(
        prj,
        cmd,
        &["--tempo.fee-token", "BetaUSD"],
        ("BetaUSD", beta_usd),
    )
    .await;
}

// With a fee token, the script runs as a Tempo AA transaction, whose calls run one level below the
// transaction. The trace keeps `run()` as its root and records its events.
#[forgetest]
fn tempo_fee_token_script_traces(prj: _, cmd: _) {
    prj.add_source(
        "Emit.s.sol",
        r#"
contract Child {
    event Pong(uint256 x);

    function ping(uint256 x) external {
        emit Pong(x);
    }
}

contract EmitScript {
    event Hello(uint256 x);

    function run() external {
        emit Hello(42);
        new Child().ping(7);
    }
}
"#,
    );

    cmd.args(["script", "EmitScript", "--network", "tempo", "-vvvv"])
        .args(["--tempo.fee-token", "0x20C0000000000000000000000000000000000000"])
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Traces:
  [..] EmitScript::run()
    ├─ emit Hello(x: 42)
    ├─ [..] → new Child@0x5aAdFB43eF8dAF45DD80F4676345b7676f1D70e3
    │   └─ ← [Return] 300 bytes of code
    ├─ [..] Child::ping(7)
    │   ├─ emit Pong(x: 7)
    │   └─ ← [Stop]
    └─ ← [Stop]


Script ran successfully.
[GAS]

"#]]);
}

#[forgetest_init]
async fn tempo_batch_unlocked_crash_blocks_resubmission(prj: _, cmd: _) {
    let script = prj.add_source("MultiDeploy", MULTI_DEPLOY_SCRIPT);
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let (rpc, submissions, reached, release) = spawn_rpc_proxy_blocking_first_submission(
        handle.http_endpoint(),
        "eth_sendTransaction",
        false,
    )
    .await;
    let sender = handle.dev_accounts().next().unwrap();

    cmd.arg("script").arg(&script).args([
        "--tc",
        "MultiDeploy",
        "--rpc-url",
        &rpc,
        "--sender",
        &sender.to_string(),
        "--unlocked",
        "--broadcast",
        "--batch",
        "--network",
        "tempo",
    ]);
    let mut child = KillOnDrop::spawn(cmd.cmd());
    tokio::time::timeout(Duration::from_secs(30), reached.notified())
        .await
        .expect("Forge did not reach the blocked delegated batch submission");

    let path = latest_broadcast_path(prj.root());
    let sequence: Value = foundry_common::fs::read_json_file(&path).unwrap();
    assert!(sequence["transactions"].as_array().unwrap().iter().all(|tx| tx["hash"].is_null()));
    assert!(sequence["pending"].as_array().unwrap().is_empty());
    let recovery_path = foundry_common::fs::json_files(&prj.root().join("cache"))
        .find(|path| path.to_string_lossy().ends_with(".recovery.json"))
        .expect("no authoritative recovery snapshot");
    let recovery: Value = foundry_common::fs::read_json_file(&recovery_path).unwrap();
    let attempt = &recovery["deployments"][0]["attempts"][0];
    assert_eq!(attempt["members"].as_array().unwrap().len(), 3);
    assert_eq!(attempt["kind"]["kind"], "delegated");
    assert_eq!(attempt["kind"]["status"]["status"], "prepared");
    let attempt_id = attempt["id"].as_str().unwrap().to_owned();

    assert!(child.is_running(), "Forge exited before it could be interrupted");
    let output = child.kill_and_wait();
    assert!(!output.status.success(), "Forge unexpectedly succeeded");
    #[cfg(unix)]
    assert_eq!(output.status.signal(), Some(9), "Forge was not terminated by SIGKILL");
    release.notify_one();

    cmd.forge_fuse().arg("script").arg(&script).args([
        "--tc",
        "MultiDeploy",
        "--rpc-url",
        &rpc,
        "--resume",
        "--batch",
        "--network",
        "tempo",
    ]);
    let stderr = String::from_utf8_lossy(&cmd.assert_failure().get_output().stderr).into_owned();
    assert!(stderr.contains(&format!("delegated attempt {attempt_id}")), "{stderr}");
    assert_eq!(submissions.lock().unwrap().len(), 1);
}

#[forgetest_init]
async fn tempo_batch_reconciles_accepted_signed_submission_error(prj: _, cmd: _) {
    let script = prj.add_source("MultiDeploy", MULTI_DEPLOY_SCRIPT);
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let upstream = handle.http_endpoint();
    let client = reqwest::Client::new();
    let submissions = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded_submissions = submissions.clone();
    let app = Router::new().fallback(move |body: BodyBytes| {
        let upstream = upstream.clone();
        let client = client.clone();
        let submissions = recorded_submissions.clone();
        async move {
            let request: Value = serde_json::from_slice(&body).unwrap();
            let is_submission =
                request.get("method").and_then(Value::as_str) == Some("eth_sendRawTransaction");
            if is_submission {
                submissions
                    .lock()
                    .unwrap()
                    .push(request.get("params").cloned().unwrap_or(Value::Null));
            }
            let response = client
                .post(upstream)
                .header("content-type", "application/json")
                .body(body)
                .send()
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap();
            if is_submission {
                (StatusCode::SERVICE_UNAVAILABLE, response).into_response()
            } else {
                response.into_response()
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rpc = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    cmd.arg("script").arg(&script).args([
        "--tc",
        "MultiDeploy",
        "--rpc-url",
        &rpc,
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--broadcast",
        "--batch",
        "--network",
        "tempo",
    ]);
    cmd.assert_success();
    let submissions = submissions.lock().unwrap();
    assert!(!submissions.is_empty());
    assert!(submissions.iter().all(|submission| submission == &submissions[0]));

    let path = latest_broadcast_path(prj.root());
    let sequence: Value = foundry_common::fs::read_json_file(&path).unwrap();
    assert!(sequence["pending"].as_array().unwrap().is_empty());
    assert_eq!(sequence["receipts"].as_array().unwrap().len(), 3);
}

#[forgetest_init]
async fn tempo_batch_unlocked_ambiguous_submission_resolves_hash(prj: _, cmd: _) {
    prj.update_config(|config| config.transaction_timeout = 1);
    let script = prj.add_source("MultiDeploy", MULTI_DEPLOY_SCRIPT);
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    api.anvil_set_auto_mine(false).await.unwrap();
    let upstream = handle.http_endpoint();
    let client = reqwest::Client::new();
    let submissions = Arc::new(AtomicUsize::new(0));
    let accepted_hash = Arc::new(std::sync::Mutex::new(None));
    let recorded_submissions = submissions.clone();
    let recorded_hash = accepted_hash.clone();
    let app = Router::new().fallback(move |body: BodyBytes| {
        let upstream = upstream.clone();
        let client = client.clone();
        let submissions = recorded_submissions.clone();
        let accepted_hash = recorded_hash.clone();
        async move {
            let request: Value = serde_json::from_slice(&body).unwrap();
            let is_submission =
                request.get("method").and_then(Value::as_str) == Some("eth_sendTransaction");
            let response = client
                .post(upstream)
                .header("content-type", "application/json")
                .body(body)
                .send()
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap();
            if is_submission {
                submissions.fetch_add(1, Ordering::Relaxed);
                let response_json: Value = serde_json::from_slice(&response).unwrap();
                *accepted_hash.lock().unwrap() =
                    Some(response_json["result"].as_str().unwrap().parse::<B256>().unwrap());
                (StatusCode::SERVICE_UNAVAILABLE, response).into_response()
            } else {
                response.into_response()
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rpc = format!("http://{}", listener.local_addr().unwrap());
    let _proxy = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let sender = handle.dev_accounts().next().unwrap();

    cmd.arg("script").arg(&script).args([
        "--tc",
        "MultiDeploy",
        "--rpc-url",
        &rpc,
        "--sender",
        &sender.to_string(),
        "--unlocked",
        "--broadcast",
        "--batch",
        "--network",
        "tempo",
    ]);
    let initial_stderr =
        String::from_utf8_lossy(&cmd.assert_failure().get_output().stderr).into_owned();
    assert!(initial_stderr.contains("HTTP error 503"), "{initial_stderr}");
    assert_eq!(submissions.load(Ordering::Relaxed), 1);
    let recovery_path = foundry_common::fs::json_files(&prj.root().join("cache"))
        .find(|path| path.to_string_lossy().ends_with(".recovery.json"))
        .unwrap();
    let recovery: Value = foundry_common::fs::read_json_file(&recovery_path).unwrap();
    let attempt = recovery["deployments"][0]["attempts"][0]["id"].as_str().unwrap().to_owned();
    assert!(initial_stderr.contains(&attempt), "{initial_stderr}");

    cmd.forge_fuse().arg("script").arg(&script).args([
        "--tc",
        "MultiDeploy",
        "--rpc-url",
        &rpc,
        "--sender",
        &sender.to_string(),
        "--unlocked",
        "--resume",
        "--batch",
        "--network",
        "tempo",
    ]);
    let stderr = String::from_utf8_lossy(&cmd.assert_failure().get_output().stderr).into_owned();
    assert!(stderr.contains(&format!("delegated attempt {attempt}")), "{stderr}");
    assert_eq!(submissions.load(Ordering::Relaxed), 1);

    let accepted_hash = accepted_hash.lock().unwrap().unwrap();
    cmd.forge_fuse().arg("script").arg(&script).args([
        "--tc",
        "MultiDeploy",
        "--rpc-url",
        &rpc,
        "--resume",
        "--resume-attempt",
        &attempt,
        "--resume-tx-hash",
        &accepted_hash.to_string(),
        "--batch",
        "--network",
        "tempo",
    ]);
    let stderr = String::from_utf8_lossy(&cmd.assert_failure().get_output().stderr).into_owned();
    assert!(stderr.contains("Timeout waiting for batch transaction receipt"), "{stderr}");
    assert_eq!(submissions.load(Ordering::Relaxed), 1);

    api.mine_one().await.unwrap();
    cmd.forge_fuse().arg("script").arg(&script).args([
        "--tc",
        "MultiDeploy",
        "--rpc-url",
        &rpc,
        "--resume",
        "--batch",
        "--network",
        "tempo",
    ]);
    cmd.assert_success();
    assert_eq!(submissions.load(Ordering::Relaxed), 1);
}

#[forgetest_init]
async fn tempo_batch_resume_waits_for_pending_hash(prj: _, cmd: _) {
    prj.update_config(|config| config.transaction_timeout = 1);
    let script = prj.add_source("MultiDeploy", MULTI_DEPLOY_SCRIPT);
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    api.anvil_set_auto_mine(false).await.unwrap();
    let null_transaction = Arc::new(AtomicBool::new(false));
    let null_transaction_once = null_transaction.clone();
    let lookup_rpc = spawn_rpc_proxy_mapping_method(
        handle.http_endpoint(),
        "eth_getTransactionByHash",
        move |_, result| {
            if null_transaction_once.swap(false, Ordering::SeqCst) { Value::Null } else { result }
        },
    )
    .await;
    let (lookup_rpc, lookups) =
        spawn_rpc_proxy_recording_method(lookup_rpc, "eth_getTransactionByHash").await;
    let null_receipt = Arc::new(AtomicBool::new(false));
    let null_receipt_once = null_receipt.clone();
    let receipt_rpc = spawn_rpc_proxy_mapping_method(
        lookup_rpc,
        "eth_getTransactionReceipt",
        move |_, result| {
            if null_receipt_once.swap(false, Ordering::SeqCst) { Value::Null } else { result }
        },
    )
    .await;
    let (receipt_rpc, receipt_requests) =
        spawn_rpc_proxy_recording_method(receipt_rpc, "eth_getTransactionReceipt").await;
    let (rpc, submissions) =
        spawn_rpc_proxy_recording_method(receipt_rpc, "eth_sendTransaction").await;
    let sender = handle.dev_accounts().next().unwrap();

    cmd.arg("script").arg(&script).args([
        "--tc",
        "MultiDeploy",
        "--rpc-url",
        &rpc,
        "--sender",
        &sender.to_string(),
        "--unlocked",
        "--broadcast",
        "--batch",
        "--network",
        "tempo",
    ]);
    let stderr = cmd.assert_failure().get_output().stderr.clone();
    assert!(
        String::from_utf8_lossy(&stderr).contains("Timeout waiting for batch transaction receipt"),
        "{}",
        String::from_utf8_lossy(&stderr)
    );
    assert_eq!(submissions.lock().unwrap().len(), 1);
    let path = latest_broadcast_path(prj.root());
    let mut sequence: Value = foundry_common::fs::read_json_file(&path).unwrap();
    let pending = sequence["pending"].as_array().unwrap();
    assert_eq!(pending.len(), 1);
    let hash = pending[0].clone();
    for transaction in sequence["transactions"].as_array_mut().unwrap() {
        transaction["hash"] = Value::Null;
    }
    sequence["pending"] = Value::Array(Vec::new());
    foundry_common::fs::write_pretty_json_file(&path, &sequence).unwrap();
    prj.update_config(|config| config.transaction_timeout = 30);
    null_receipt.store(true, Ordering::SeqCst);
    null_transaction.store(true, Ordering::SeqCst);
    cmd.forge_fuse().arg("script").arg(&script).args([
        "--tc",
        "MultiDeploy",
        "--rpc-url",
        &rpc,
        "--resume",
        "--batch",
        "--network",
        "tempo",
    ]);
    let stderr = String::from_utf8_lossy(&cmd.assert_failure().get_output().stderr).into_owned();
    assert!(stderr.contains("pending hash remains checkpointed"), "{stderr}");
    assert!(!receipt_requests.lock().unwrap().is_empty());
    assert!(!lookups.lock().unwrap().is_empty());
    assert_eq!(submissions.lock().unwrap().len(), 1);

    api.mine_one().await.unwrap();
    cmd.forge_fuse().arg("script").arg(&script).args([
        "--tc",
        "MultiDeploy",
        "--rpc-url",
        &rpc,
        "--resume",
        "--batch",
        "--network",
        "tempo",
    ]);
    cmd.assert_success();
    assert_eq!(submissions.lock().unwrap().len(), 1);
    assert_eq!(handle.http_provider().get_transaction_count(sender).await.unwrap(), 1);
    let sequence: Value = foundry_common::fs::read_json_file(&path).unwrap();
    assert!(sequence["pending"].as_array().unwrap().is_empty());
    let receipts = sequence["receipts"].as_array().unwrap();
    assert_eq!(receipts.len(), 3);
    assert!(receipts.iter().all(|receipt| receipt["transactionHash"] == hash));
}

// Tests that `forge script` works in Tempo mode without CreateCollision.
// Tempo genesis pre-deploys the Arachnid CREATE2 factory at the same address as the default
// CREATE2 deployer, so `deploy_create2_deployer` must be skipped to avoid a collision.
#[forgetest]
fn can_execute_script_command_with_tempo(prj: _, cmd: _) {
    prj.wipe();

    // Initialize a Tempo project (installs forge-std, tempo-std, generates Mail template).
    cmd.args(["init", "--network", "tempo"]).arg(prj.root()).assert_success();

    // Run the generated Mail.s.sol script with a salt argument.
    cmd.forge_fuse()
        .arg("script")
        .arg("script/Mail.s.sol")
        .arg("temposalt")
        .arg("--tempo")
        .arg("--root")
        .arg(prj.root())
        .assert_success();
}

#[forgetest_init]
async fn tempo_script_runs_with_zero_fee_token_balance(prj: _, cmd: _) {
    let script = prj.add_script(
        "TempoScript.s.sol",
        r#"
import "forge-std/Script.sol";

contract TempoScript is Script {
    uint256 public value;

    constructor() {
        value = 1;
    }

    function setUp() external {
        require(value == 1);
        value = 2;
    }

    function run() external {
        require(value == 2);
        value = 3;
    }
}
"#,
    );
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let fee_token = address!("0x20c0000000000000000000000000000000000000");
    let fee_manager = address!("0xfeec000000000000000000000000000000000000");
    // Clear both balances so synthetic execution cannot accidentally succeed through fee
    // accounting.
    api.anvil_deal_tip20(CALLER, fee_token, U256::ZERO).await.unwrap();
    api.anvil_deal_tip20(fee_manager, fee_token, U256::ZERO).await.unwrap();
    cmd.arg("script").arg(script).args([
        "--rpc-url",
        &handle.http_endpoint(),
        "--network",
        "tempo",
        "--tempo.fee-token",
        "0x20c0000000000000000000000000000000000000",
        "--with-gas-price",
        "600000000",
        "--block-gas-limit",
        "18446744073709551615",
    ]);
    cmd.assert_success();
}

// A Tempo transaction that fails validation in an isolated call after `vm.createSelectFork`
// fails the script cleanly instead of crashing.
#[forgetest_init]
async fn tempo_isolated_fork_rejected_value_transfer_fails_script(prj: _, cmd: _) {
    prj.update_config(|config| config.isolate = true);
    let script = prj.add_script(
        "TempoForkTransfer.s.sol",
        r#"
import "forge-std/Script.sol";

contract TempoForkTransfer is Script {
    function run(string memory rpc) external {
        vm.createSelectFork(rpc);
        vm.broadcast();
        // Tempo rejects native value transfers.
        payable(address(0xdEaD)).transfer(1);
    }
}
"#,
    );
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    cmd.arg("script").arg(script).args([
        "--sig",
        "run(string)",
        &handle.http_endpoint(),
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--network",
        "tempo",
    ]);
    cmd.assert_failure().stderr_eq(str![[r#"
Error: script failed: EvmError: Revert

"#]]);
}

#[forgetest_init]
async fn tempo_aa_script_broadcast_deploys_with_fee_token(prj: _, cmd: _) {
    prj.add_source(
        "TempoCodeDeployment",
        r#"
contract TempoCodeDeployment {}
"#,
    );
    let script = prj.add_script(
        "DeployTempoAA.s.sol",
        r#"
import "forge-std/Script.sol";

contract TempoAADeployment {
    function ping() external {}
}

contract DeployTempoAA is Script {
    function run() external {
        vm.startBroadcast();
        TempoAADeployment deployment = new TempoAADeployment();
        deployment.ping();
        vm.deployCode("src/TempoCodeDeployment.sol:TempoCodeDeployment");
        vm.deployCode("src/TempoCodeDeployment.sol:TempoCodeDeployment", bytes32(uint256(1)));
        vm.stopBroadcast();
    }
}
"#,
    );

    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let private_key = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
    let sender = handle.dev_accounts().next().unwrap();
    let path_usd = address!("0x20c0000000000000000000000000000000000000");
    let alpha_usd = address!("0x20c0000000000000000000000000000000000001");
    api.anvil_deal_tip20(sender, path_usd, U256::ZERO).await.unwrap();
    api.anvil_deal_tip20(sender, alpha_usd, U256::from(u64::MAX)).await.unwrap();

    cmd.arg("script").arg(script).args([
        "--rpc-url",
        &rpc,
        "--private-key",
        private_key,
        "--tc",
        "DeployTempoAA",
        "--broadcast",
        "--tempo.fee-token",
        "0x20c0000000000000000000000000000000000001",
    ]);
    cmd.assert_success();

    let run_latest = foundry_common::fs::json_files(&prj.root().join("broadcast"))
        .find(|path| path.ends_with("run-latest.json"))
        .expect("no broadcast artifact found");
    let json: Value = foundry_common::fs::read_json_file(&run_latest).unwrap();
    let transactions = json["transactions"].as_array().unwrap();
    let transaction_types =
        transactions.iter().map(|tx| tx["transactionType"].as_str().unwrap()).collect::<Vec<_>>();
    assert_eq!(transaction_types, ["CREATE", "CALL", "CREATE", "CREATE2"]);
    for transaction in transactions {
        assert_eq!(transaction["transaction"]["feeToken"], alpha_usd.to_string().to_lowercase());
    }
}

// A local Tempo node runs on chain 31337. Broadcasts must still resolve the sender's stored fee
// token, with and without `--batch`.
#[forgetest_init]
async fn tempo_script_resolves_fee_token_on_local_chain_id(prj: _, cmd: _) {
    let script = prj.add_script(
        "TempoFeeToken.s.sol",
        r#"
import "forge-std/Script.sol";

contract TempoFeeTokenTarget {
    uint256 public value;

    function set(uint256 newValue) external {
        value = newValue;
    }
}

contract TempoFeeToken is Script {
    function run() external {
        vm.startBroadcast();
        TempoFeeTokenTarget target = new TempoFeeTokenTarget();
        target.set(7);
        vm.stopBroadcast();
    }
}
"#,
    );
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let private_key = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
    let alpha_usd = "0x20c0000000000000000000000000000000000001";
    let broadcast = prj.root().join("broadcast");
    let receipts = || {
        let run_latest = foundry_common::fs::json_files(&broadcast)
            .find(|path| {
                path.ends_with("run-latest.json") && !path.to_string_lossy().contains("dry-run")
            })
            .expect("no broadcast artifact found");
        let json: Value = foundry_common::fs::read_json_file(&run_latest).unwrap();
        json["receipts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|receipt| {
                (receipt["type"].as_str().unwrap().to_owned(), receipt["feeToken"].clone())
            })
            .collect::<Vec<_>>()
    };

    cmd.arg("script").arg(&script).args([
        "--tc",
        "TempoFeeToken",
        "--rpc-url",
        &rpc,
        "--private-key",
        private_key,
        "--broadcast",
    ]);
    cmd.assert_success().stderr_eq(str![[r#"
Paying gas in AlphaUSD (0x20C0000000000000000000000000000000000001)

Deployed contracts (chain 31337):
  TempoFeeTokenTarget  0x5FbDB2315678afecb367f032d93F642f64180aa3

"#]]);
    // CREATE requests stay Ethereum transactions; the protocol still charges the stored token.
    assert_eq!(
        receipts(),
        [("0x2".to_owned(), Value::from(alpha_usd)), ("0x76".to_owned(), Value::from(alpha_usd))]
    );

    cmd.forge_fuse().arg("script").arg(&script).args([
        "--tc",
        "TempoFeeToken",
        "--rpc-url",
        &rpc,
        "--private-key",
        private_key,
        "--broadcast",
        "--batch",
    ]);
    cmd.assert_success().stderr_eq(str![[r#"
Warning: --batch rewrites CREATE → CREATE2 via the Arachnid factory; deployed addresses follow the CREATE2 formula and constructor msg.sender is the factory, not the EOA.
Paying gas in AlphaUSD (0x20C0000000000000000000000000000000000001)

Deployed contracts (chain 31337):
  TempoFeeTokenTarget  0x[..]

"#]]);
    assert_eq!(
        receipts(),
        [("0x76".to_owned(), Value::from(alpha_usd)), ("0x76".to_owned(), Value::from(alpha_usd))]
    );
}

// A transaction that changes the sender's stored fee token lands before the fee tokens of later
// transactions are resolved.
#[forgetest_init]
async fn tempo_script_resolves_fee_token_after_set_user_token(prj: _, cmd: _) {
    let script = prj.add_script(
        "TempoSetUserToken.s.sol",
        r#"
import "forge-std/Script.sol";

interface IFeeManager {
    function setUserToken(address token) external;
}

contract TempoSetUserTokenTarget {
    uint256 public value;

    function set(uint256 newValue) external {
        value = newValue;
    }
}

contract TempoSetUserToken is Script {
    function run() external {
        vm.startBroadcast();
        TempoSetUserTokenTarget target = new TempoSetUserTokenTarget();
        IFeeManager(0xfeEC000000000000000000000000000000000000).setUserToken(
            0x20C0000000000000000000000000000000000000
        );
        target.set(7);
        vm.stopBroadcast();
    }
}
"#,
    );
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    cmd.arg("script").arg(&script).args([
        "--tc",
        "TempoSetUserToken",
        "--rpc-url",
        &handle.http_endpoint(),
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--broadcast",
    ]);
    cmd.assert_success();
    let sequence: Value =
        foundry_common::fs::read_json_file(&latest_broadcast_path(prj.root())).unwrap();
    let fee_tokens = sequence["receipts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|receipt| receipt["feeToken"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(
        fee_tokens,
        [
            "0x20c0000000000000000000000000000000000001",
            "0x20c0000000000000000000000000000000000000",
            "0x20c0000000000000000000000000000000000000",
        ]
    );
}

// The same holds for a presigned Tempo AA transaction that sets the fee token in a later call.
#[forgetest_init]
async fn tempo_script_resolves_fee_token_after_presigned_set_user_token(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let sender = handle.dev_accounts().next().unwrap();
    let path_usd = address!("0x20c0000000000000000000000000000000000000");
    let mut set_user_token = keccak256("setUserToken(address)")[..4].to_vec();
    set_user_token.extend(DynSolValue::Address(path_usd).abi_encode());
    let payload = provider
        .raw_request::<_, Bytes>(
            "eth_signTransaction".into(),
            (serde_json::json!({
                "from": sender,
                "type": "0x76",
                "nonce": "0x0",
                "gas": "0x1e8480",
                "maxFeePerGas": "0x6fc23ac00",
                "maxPriorityFeePerGas": "0x3b9aca00",
                "calls": [
                    {"to": "0x000000000000000000000000000000000000beef", "value": "0x0", "input": "0x"},
                    {
                        "to": "0xfeEC000000000000000000000000000000000000",
                        "value": "0x0",
                        "input": Bytes::from(set_user_token),
                    },
                ],
            }),),
        )
        .await
        .unwrap();
    let script = prj.add_script(
        "TempoPresignedSetUserToken.s.sol",
        &format!(
            r#"
import "forge-std/Script.sol";

contract TempoPresignedSetUserToken is Script {{
    function run() external {{
        vm.startBroadcast();
        vm.broadcastRawTransaction(hex"{}");
        (bool success,) = address(0xbeef).call("");
        require(success);
        vm.stopBroadcast();
    }}
}}
"#,
            hex::encode(payload),
        ),
    );
    cmd.arg("script").arg(script).args([
        "--rpc-url",
        &handle.http_endpoint(),
        "--network",
        "tempo",
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--broadcast",
        "--non-interactive",
    ]);
    cmd.assert_success();
    let sequence: Value =
        foundry_common::fs::read_json_file(&latest_broadcast_path(prj.root())).unwrap();
    let receipts = sequence["receipts"].as_array().unwrap();
    assert_eq!(receipts.len(), 2);
    assert_eq!(receipts[1]["feeToken"], "0x20c0000000000000000000000000000000000000");
}

// Tempo broadcasts pay no tip unless asked to, and `maxFeePerGas`, which Tempo reserves from the
// fee token up front, stops at the base-fee cap plus the tip that is sent, both per transaction
// and with `--batch`.
#[forgetest_init]
async fn tempo_script_pays_no_tip_by_default(prj: _, cmd: _) {
    let script = prj.add_script(
        "TempoTip.s.sol",
        r#"
import "forge-std/Script.sol";

contract TempoTipTarget {
    uint256 public value;

    function set(uint256 newValue) external {
        value = newValue;
    }
}

contract TempoTip is Script {
    function run() external {
        vm.startBroadcast();
        TempoTipTarget target = new TempoTipTarget();
        target.set(7);
        vm.stopBroadcast();
    }
}
"#,
    );
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let rpc = handle.http_endpoint();
    let private_key = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
    let broadcast = prj.root().join("broadcast");
    // The artifact records the planned transactions; fees are set when they are sent.
    let fees = async || {
        let run_latest = foundry_common::fs::json_files(&broadcast)
            .find(|path| {
                path.ends_with("run-latest.json") && !path.to_string_lossy().contains("dry-run")
            })
            .expect("no broadcast artifact found");
        let json: Value = foundry_common::fs::read_json_file(&run_latest).unwrap();
        let mut fees = Vec::new();
        for receipt in json["receipts"].as_array().unwrap() {
            let hash = receipt["transactionHash"].as_str().unwrap().parse().unwrap();
            let raw = provider.get_raw_transaction_by_hash(hash).await.unwrap().unwrap();
            let tx = TempoTxEnvelope::decode_2718_exact(&raw).unwrap();
            fees.push((tx.max_fee_per_gas(), tx.max_priority_fee_per_gas()));
        }
        fees
    };
    let cap = u128::from(tempo_alloy::chainspec::constants::gas::TEMPO_T7_BASE_FEE_CAP);

    // The genesis header carries the fixed T1 base fee; later blocks follow TIP-1067 and their
    // base fees stay above half the cap for a few blocks, so the base-fee buffer is the cap.
    api.evm_mine(None).await.unwrap();
    cmd.arg("script").arg(&script).args([
        "--tc",
        "TempoTip",
        "--rpc-url",
        &rpc,
        "--private-key",
        private_key,
        "--broadcast",
    ]);
    // Snapshots redact the estimate, so its tip line is compared directly.
    let stdout = cmd.assert_success().get_output().stdout_lossy();
    let estimated_tip =
        stdout.lines().find(|line| line.starts_with("Estimated max priority fee per gas"));
    assert_eq!(estimated_tip, Some("Estimated max priority fee per gas: 0 gwei"));
    assert_eq!(fees().await, [(cap, Some(0)), (cap, Some(0))]);

    cmd.forge_fuse().arg("script").arg(&script).args([
        "--tc",
        "TempoTip",
        "--rpc-url",
        &rpc,
        "--private-key",
        private_key,
        "--broadcast",
        "--batch",
        "--priority-gas-price",
        "5",
    ]);
    cmd.assert_success();
    assert_eq!(fees().await, [(cap + 5, Some(5)), (cap + 5, Some(5))]);
}

// Tempo scripts keep script-specified gas and give ordinary transactions their simulated gas,
// unless their intrinsic gas is not simulated, as for an expiring nonce.
#[forgetest_init]
async fn tempo_script_preserves_fixed_gas_limit(prj: _, cmd: _) {
    let script = prj.add_script(
        "TempoFixedGas.s.sol",
        r#"
import "forge-std/Script.sol";

contract TempoFixedGas is Script {
    function run() external {
        vm.startBroadcast();
        (bool fixedSuccess,) = address(0xBEEF).call{gas: 500000}("");
        require(fixedSuccess);
        (bool estimatedSuccess,) = address(0xBEEF).call("");
        require(estimatedSuccess);
        vm.stopBroadcast();
    }
}
"#,
    );
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    api.anvil_set_code(address!("000000000000000000000000000000000000beef"), hex!("00").into())
        .await
        .unwrap();
    let (rpc, estimates) =
        spawn_rpc_proxy_recording_method(handle.http_endpoint(), "eth_estimateGas").await;
    let gas_limits = |dry_run| {
        let path = foundry_common::fs::json_files(&prj.root().join("broadcast"))
            .find(|path| {
                path.ends_with("run-latest.json")
                    && path.components().any(|part| part.as_os_str() == "dry-run") == dry_run
            })
            .expect("no script artifact found");
        let sequence =
            foundry_common::fs::read_json_file::<ScriptSequence<TempoNetwork>>(&path).unwrap();
        sequence
            .transactions
            .iter()
            .map(|tx| (tx.is_fixed_gas_limit, tx.tx().gas().unwrap()))
            .collect::<Vec<_>>()
    };
    cmd.arg("script").arg(&script).args([
        "--rpc-url",
        &rpc,
        "--network",
        "tempo",
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--gas-estimate-multiplier",
        "130",
    ]);
    cmd.assert_success();
    assert_eq!(gas_limits(true), [(true, 500000), (false, 29005)]);

    cmd.arg("--broadcast").assert_success();
    assert_eq!(gas_limits(false), [(true, 500000), (false, 29005)]);
    assert!(estimates.lock().unwrap().is_empty());

    cmd.args(["--tempo.expires", "30"]).assert_success();
    assert_eq!(estimates.lock().unwrap().len(), 1);
}

// Simulated gas covers what a call spends before Tempo's uncapped storage credit refunds (TIP-1060)
// are credited, such as clearing one slot and creating another.
#[forgetest_init]
async fn tempo_script_gas_covers_storage_credit_refunds(prj: _, cmd: _) {
    let script = prj.add_script(
        "TempoRefund.s.sol",
        r#"
import "forge-std/Script.sol";

contract Slots {
    uint256 a = 1;
    uint256 b;

    function swap() external {
        a = 0;
        b = 1;
    }
}

contract TempoRefund is Script {
    function run() external {
        vm.startBroadcast();
        new Slots().swap();
        vm.stopBroadcast();
    }
}
"#,
    );
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let (rpc, estimates) =
        spawn_rpc_proxy_recording_method(handle.http_endpoint(), "eth_estimateGas").await;
    cmd.arg("script").arg(&script).args([
        "--tc",
        "TempoRefund",
        "--rpc-url",
        &rpc,
        "--network",
        "tempo",
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--broadcast",
    ]);
    cmd.assert_success();
    let sequence: Value =
        foundry_common::fs::read_json_file(&latest_broadcast_path(prj.root())).unwrap();
    let receipts = sequence["receipts"].as_array().unwrap();
    assert_eq!(receipts.len(), 2);
    assert!(receipts.iter().all(|receipt| receipt["status"] == "0x1"), "{receipts:?}");
    assert!(estimates.lock().unwrap().is_empty());
}

// Simulation at a pinned hardfork older than the chain's prices transactions below it, so Tempo
// transactions are estimated over RPC instead.
#[forgetest_init]
async fn tempo_script_estimates_over_rpc_below_chain_hardfork(prj: _, cmd: _) {
    prj.update_config(|config| {
        config.hardfork = Some("tempo:T0".parse::<foundry_config::FoundryHardfork>().unwrap());
    });
    let script = prj.add_script(
        "TempoPinned.s.sol",
        r#"
import "forge-std/Script.sol";

contract C {
    uint256 x = 1;
}

contract TempoPinned is Script {
    function run() external {
        vm.startBroadcast();
        new C();
        vm.stopBroadcast();
    }
}
"#,
    );
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let (rpc, estimates) =
        spawn_rpc_proxy_recording_method(handle.http_endpoint(), "eth_estimateGas").await;
    cmd.arg("script").arg(&script).args([
        "--rpc-url",
        &rpc,
        "--network",
        "tempo",
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--broadcast",
    ]);
    cmd.assert_success();
    assert_eq!(estimates.lock().unwrap().len(), 1);
}

#[forgetest_init]
async fn tempo_batch_broadcasts_deploy_code_via_create2(prj: _, cmd: _) {
    prj.add_source(
        "TempoBatchCodeDeployment",
        r#"
contract TempoBatchCodeDeployment {
    uint256 public calls;
    function ping() external { calls++; }
}
"#,
    );
    let script = prj.add_script(
        "DeployTempoBatch.s.sol",
        r#"
import "forge-std/Script.sol";

interface ITempoBatchCodeDeployment {
    function ping() external;
}

contract DeployTempoBatch is Script {
    function run() external returns (address first, address second, address salted) {
        vm.startBroadcast();
        first = vm.deployCode("src/TempoBatchCodeDeployment.sol:TempoBatchCodeDeployment");
        second = vm.deployCode("src/TempoBatchCodeDeployment.sol:TempoBatchCodeDeployment");
        salted = vm.deployCode(
            "src/TempoBatchCodeDeployment.sol:TempoBatchCodeDeployment", bytes32(uint256(1))
        );
        ITempoBatchCodeDeployment(first).ping();
        vm.stopBroadcast();
        vm.label(first, "First");
        vm.label(second, "Second");
    }
}
"#,
    );

    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let args = [
        "--rpc-url",
        &rpc,
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--tc",
        "DeployTempoBatch",
        "--broadcast",
        "--batch",
        "--network",
        "tempo",
    ];
    let summary = str![[r#"
...
Deployed contracts (chain 31337):
  First   TempoBatchCodeDeployment  0x[..]
  Second  TempoBatchCodeDeployment  0x[..]
  -       TempoBatchCodeDeployment  0x[..]

"#]];
    cmd.arg("script").arg(&script).args(args).assert_success().stderr_eq(summary.clone());

    let run_latest = latest_broadcast_path(prj.root());
    let json: Value = foundry_common::fs::read_json_file(&run_latest).unwrap();
    let returned = |name: &str| -> Address {
        json["returns"][name]["value"].as_str().unwrap().parse().unwrap()
    };
    let deployed = [returned("first"), returned("second"), returned("salted")];
    assert_ne!(deployed[0], deployed[1]);

    let transactions = json["transactions"].as_array().unwrap();
    let transaction_types =
        transactions.iter().map(|tx| tx["transactionType"].as_str().unwrap()).collect::<Vec<_>>();
    assert_eq!(transaction_types, ["CREATE2", "CREATE2", "CREATE2", "CALL"]);
    let factory = foundry_evm::constants::DEFAULT_CREATE2_DEPLOYER.to_string().to_lowercase();
    for (transaction, address) in transactions.iter().zip(deployed) {
        assert_eq!(transaction["transaction"]["to"].as_str().unwrap().to_lowercase(), factory);
        assert_eq!(transaction["contractAddress"], address.to_string().to_lowercase());
        assert!(!api.get_code(address, None).await.unwrap().is_empty());
    }
    assert_eq!(transactions[3]["transaction"]["to"], deployed[0].to_string().to_lowercase());
    assert_eq!(
        handle.http_provider().get_storage_at(deployed[0], U256::ZERO).await.unwrap(),
        U256::ONE
    );

    cmd.forge_fuse()
        .arg("script")
        .arg(&script)
        .args(args)
        .arg("--resume")
        .assert_success()
        .stderr_eq(summary);
    cmd.arg("--json").assert_success().stderr_eq(str![""]);
}

#[forgetest_init]
async fn tempo_script_resume_preserves_completed_prefix(prj: _, cmd: _) {
    let script = prj.add_script(
        "TempoResume.s.sol",
        r#"
import "forge-std/Script.sol";

contract TempoResumeTarget {
    uint256 public value;

    function set(uint256 newValue) external {
        value = newValue;
    }
}

contract TempoResume is Script {
    function run() external {
        vm.startBroadcast();
        TempoResumeTarget target = new TempoResumeTarget();
        target.set(7);
        vm.stopBroadcast();
    }
}
"#,
    );
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let (recording_rpc, submissions) =
        spawn_rpc_proxy_recording_method(handle.http_endpoint(), "eth_sendRawTransaction").await;
    let (rpc, reject_after_first) = spawn_rpc_proxy_rejecting_method_after_when_enabled(
        recording_rpc,
        "eth_sendRawTransaction",
        1,
    )
    .await;
    let private_key = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
    let sender = handle.dev_accounts().next().unwrap();
    let fee_token = "0x20c0000000000000000000000000000000000001";
    api.anvil_deal_tip20(sender, fee_token.parse::<Address>().unwrap(), U256::from(u64::MAX))
        .await
        .unwrap();

    cmd.env("FOUNDRY_SCRIPT_RETRY_DELAY_MS", "10");
    cmd.arg("script").arg(&script).args([
        "--tc",
        "TempoResume",
        "--rpc-url",
        &rpc,
        "--private-key",
        private_key,
        "--broadcast",
        "--network",
        "tempo",
        "--tempo.fee-token",
        fee_token,
        // Wait for the first receipt before the second transaction is rejected.
        "--slow",
    ]);
    let stderr = String::from_utf8_lossy(&cmd.assert_failure().get_output().stderr).into_owned();
    assert!(stderr.contains("method is not allowed"), "{stderr}");

    let path = latest_broadcast_path(prj.root());
    let sequence: Value = foundry_common::fs::read_json_file(&path).unwrap();
    let transactions = sequence["transactions"].as_array().unwrap();
    assert_eq!(transactions.len(), 2);
    assert_eq!(sequence["receipts"].as_array().unwrap().len(), 1);
    assert!(sequence["pending"].as_array().unwrap().is_empty());
    assert_eq!(submissions.lock().unwrap().len(), 1);
    let first_hash = transactions[0]["hash"].as_str().unwrap().to_owned();
    let remaining_payload = transactions[1]["transaction"].clone();
    assert!(transactions[1]["hash"].is_null());
    assert!(transactions.iter().all(|tx| tx["transaction"]["feeToken"] == fee_token));

    reject_after_first.store(false, Ordering::SeqCst);
    cmd.forge_fuse().arg("script").arg(&script).args([
        "--tc",
        "TempoResume",
        "--rpc-url",
        &rpc,
        "--private-key",
        private_key,
        "--resume",
        "--network",
        "tempo",
        "--tempo.fee-token",
        fee_token,
    ]);
    cmd.assert_success();

    let sequence: Value = foundry_common::fs::read_json_file(&path).unwrap();
    let transactions = sequence["transactions"].as_array().unwrap();
    assert_eq!(transactions[0]["hash"], first_hash);
    assert!(transactions[1]["hash"].is_string());
    assert_eq!(transactions[1]["transaction"], remaining_payload);
    assert_eq!(sequence["receipts"].as_array().unwrap().len(), 2);
    assert!(sequence["pending"].as_array().unwrap().is_empty());
    let provider = handle.http_provider();
    assert_eq!(provider.get_transaction_count(sender).await.unwrap(), 2);
    assert_eq!(submissions.lock().unwrap().len(), 2);
    let target = transactions[0]["contractAddress"].as_str().unwrap().parse::<Address>().unwrap();
    assert!(!provider.get_code_at(target).await.unwrap().is_empty());
    assert_eq!(provider.get_storage_at(target, U256::ZERO).await.unwrap(), U256::from(7));
}

// A Tempo node's rejection of a batched transaction stops the batch: the sender's later
// transactions are neither signed nor sent, so none waits behind the nonce gap, and `--resume`
// retries the rejected one and sends them.
#[forgetest_init]
async fn tempo_script_stops_batch_at_rejected_transaction(prj: _, cmd: _) {
    let script = prj.add_script(
        "TempoRejected.s.sol",
        r#"
import "forge-std/Script.sol";

contract TempoRejectedTarget {
    uint256 public value;

    function set(uint256 newValue) external {
        value = newValue;
    }
}

contract TempoRejected is Script {
    function run() external {
        vm.startBroadcast();
        TempoRejectedTarget target = new TempoRejectedTarget();
        for (uint256 i = 1; i <= 4; i++) {
            target.set(i);
        }
        vm.stopBroadcast();
    }
}
"#,
    );
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let (rejecting_rpc, rejecting) = rpc::spawn_rpc_proxy_method_error_after_when_enabled(
        handle.http_endpoint(),
        "eth_sendRawTransaction",
        2,
        -32003,
        "fee token rejected",
    )
    .await;
    let (rpc, submissions) =
        spawn_rpc_proxy_recording_method(rejecting_rpc, "eth_sendRawTransaction").await;
    let sender = handle.dev_accounts().next().unwrap();
    let args = [
        "--tc",
        "TempoRejected",
        "--rpc-url",
        &rpc,
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--broadcast",
        "--network",
        "tempo",
    ];

    cmd.env("FOUNDRY_SCRIPT_RETRY_DELAY_MS", "10");
    cmd.arg("script").arg(&script).args(args).assert_failure().stderr_eq(str![[r#"
Paying gas in AlphaUSD (0x20C0000000000000000000000000000000000001)
Paying gas in AlphaUSD (0x20C0000000000000000000000000000000000001)
Warning: Transactions 3, 4 on chain 31337 were not sent after transaction 2 failed. Add `--resume` to your command to retry transaction 2 and send them.
Error: Failed to send transaction after 4 attempts Err(server returned an error response: error code -32003: fee token rejected)

"#]]);
    // The rejected transaction is resent, but nothing after it is submitted.
    let mut payloads =
        submissions.lock().unwrap().iter().map(|params| params[0].clone()).collect::<Vec<_>>();
    payloads.dedup();
    assert_eq!(payloads.len(), 3);
    let sequence: Value =
        foundry_common::fs::read_json_file(&latest_broadcast_path(prj.root())).unwrap();
    let transactions = sequence["transactions"].as_array().unwrap();
    assert_eq!(transactions.len(), 5);
    assert!(transactions[..2].iter().all(|tx| tx["hash"].is_string()));
    assert!(transactions[2..].iter().all(|tx| tx["hash"].is_null()));
    let recovery_path = foundry_common::fs::json_files(&prj.root().join("cache"))
        .find(|path| path.to_string_lossy().ends_with(".recovery.json"))
        .unwrap();
    let recovery: Value = foundry_common::fs::read_json_file(&recovery_path).unwrap();
    assert_eq!(recovery["deployments"][0]["attempts"].as_array().unwrap().len(), 3);
    let provider = handle.http_provider();
    assert_eq!(provider.get_transaction_count(sender).await.unwrap(), 2);

    rejecting.store(false, Ordering::SeqCst);
    cmd.forge_fuse().arg("script").arg(&script).args(args).arg("--resume").assert_success();
    let sequence: Value =
        foundry_common::fs::read_json_file(&latest_broadcast_path(prj.root())).unwrap();
    let receipts = sequence["receipts"].as_array().unwrap();
    assert_eq!(receipts.len(), 5);
    assert!(receipts.iter().all(|receipt| receipt["status"] == "0x1"), "{receipts:?}");
    assert_eq!(provider.get_transaction_count(sender).await.unwrap(), 5);
    let target = sequence["transactions"][0]["contractAddress"]
        .as_str()
        .unwrap()
        .parse::<Address>()
        .unwrap();
    assert_eq!(provider.get_storage_at(target, U256::ZERO).await.unwrap(), U256::from(4));
}

#[forgetest_init]
async fn tempo_aa_script_broadcasts_with_local_sponsor(prj: _, cmd: _) {
    let script = prj.add_script(
        "DeploySponsoredTempoAA.s.sol",
        r#"
import "forge-std/Script.sol";

contract SponsoredTempoAADeployment {}

contract DeploySponsoredTempoAA is Script {
    function run() external {
        vm.startBroadcast();
        new SponsoredTempoAADeployment();
        vm.stopBroadcast();
    }
}
"#,
    );

    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let wallets = handle.dev_wallets().take(2).collect::<Vec<_>>();
    let sender_key = hex::encode_prefixed(wallets[0].credential().to_bytes());
    let sponsor_key =
        format!("private-key://{}", hex::encode_prefixed(wallets[1].credential().to_bytes()));
    let sponsor = format!("{:?}", wallets[1].address());

    let assert = cmd
        .arg("script")
        .arg(script)
        .args([
            "--rpc-url",
            &rpc,
            "--private-key",
            &sender_key,
            "--broadcast",
            "--tempo.fee-token",
            "PathUSD",
            "--tempo.sponsor",
            &sponsor,
            "--tempo.sponsor-signer",
            &sponsor_key,
        ])
        .assert_success();
    let output = assert.get_output();

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Estimated amount required:"), "{stdout}");
    assert!(stdout.contains(" PathUSD"), "{stdout}");
    assert!(!stdout.contains(" ETH"), "{stdout}");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.to_ascii_lowercase().contains(&format!("tempo sponsor: {sponsor}")), "{stderr}");
}

const TEMPO_IDENTICAL_TRANSFERS_SCRIPT: &str = r#"
import "forge-std/Script.sol";

interface ITIP20Transfer {
    function transfer(address to, uint256 amount) external returns (bool);
}

contract IdenticalTransfers is Script {
    function run() external {
        ITIP20Transfer token = ITIP20Transfer(0x20C0000000000000000000000000000000000000);
        // The recipient is a funded dev account, so both transfers also cost the same gas.
        address recipient = 0x70997970C51812dc3A010C7d01b50e0d17dc79C8;
        vm.startBroadcast();
        token.transfer(recipient, 1);
        token.transfer(recipient, 1);
        vm.stopBroadcast();
    }

    function runForks(string[2] memory urls) external {
        for (uint256 i; i < urls.length; i++) {
            vm.createSelectFork(urls[i]);
            vm.broadcast();
            ITIP20Transfer(0x20C0000000000000000000000000000000000001)
                .transfer(0x70997970C51812dc3A010C7d01b50e0d17dc79C8, 1);
        }
    }
}
"#;

// TIP-1106: from T12 each expiring nonce transaction carries its complete-plan ordinal,
// which keeps identical transactions distinct.
#[forgetest_init]
async fn tempo_script_assigns_expiring_nonce_discriminators(prj: _, cmd: _) {
    let script = prj.add_script("IdenticalTransfers.s.sol", TEMPO_IDENTICAL_TRANSFERS_SCRIPT);
    let (_api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T12.into()))).await;
    let provider = handle.http_provider();

    cmd.arg("script").arg(script).args([
        "--rpc-url",
        &handle.http_endpoint(),
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--broadcast",
        "--tempo.expires",
        "30",
    ]);
    cmd.assert_success();

    let run_latest = foundry_common::fs::json_files(&prj.root().join("broadcast"))
        .find(|path| path.ends_with("run-latest.json"))
        .expect("no broadcast artifact found");
    let json: Value = foundry_common::fs::read_json_file(&run_latest).unwrap();
    let mut transactions = Vec::new();
    for transaction in json["transactions"].as_array().unwrap() {
        let hash = transaction["hash"].as_str().unwrap().to_string();
        transactions.push(
            provider
                .raw_request::<_, Value>("eth_getTransactionByHash".into(), (hash,))
                .await
                .unwrap(),
        );
    }
    let nonces = transactions.iter().map(|tx| tx["nonce"].clone()).collect::<Vec<_>>();
    assert_eq!(nonces, ["0x0", "0x1"]);

    // Only the discriminator, and what is derived from it, tells the two transactions apart.
    for transaction in &mut transactions {
        assert_eq!(transaction["nonceKey"], format!("{:#x}", U256::MAX));
        let fields = transaction.as_object_mut().unwrap();
        for derived in [
            "nonce",
            "hash",
            "signature",
            "blockHash",
            "blockNumber",
            "blockTimestamp",
            "transactionIndex",
        ] {
            fields.remove(derived);
        }
    }
    assert_eq!(transactions[0], transactions[1]);
}

// A 2D nonce lane has its own counter: each run's transactions take the lane's next nonces in
// order, not the protocol nonces they were planned with, and wait on the lane's counter between
// sends.
#[forgetest_init]
async fn tempo_script_uses_nonce_lane_nonces(prj: _, cmd: _) {
    let script = prj.add_script("IdenticalTransfers.s.sol", TEMPO_IDENTICAL_TRANSFERS_SCRIPT);
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let sender = handle.dev_accounts().next().unwrap();

    // The second run plans protocol nonces 0 and 1 while the lane is at 2.
    for lane_nonces in [["0x0", "0x1"], ["0x2", "0x3"]] {
        cmd.forge_fuse().arg("script").arg(&script).args([
            "--rpc-url",
            &handle.http_endpoint(),
            "--private-key",
            "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
            "--broadcast",
            "--tempo.nonce-key",
            "42",
        ]);
        cmd.assert_success();

        let json: Value =
            foundry_common::fs::read_json_file(&latest_broadcast_path(prj.root())).unwrap();
        let mut sent = Vec::new();
        for transaction in json["transactions"].as_array().unwrap() {
            let hash = transaction["hash"].as_str().unwrap().to_string();
            let tx = provider
                .raw_request::<_, Value>("eth_getTransactionByHash".into(), (hash,))
                .await
                .unwrap();
            sent.push((tx["nonceKey"].clone(), tx["nonce"].clone()));
        }
        assert_eq!(sent, lane_nonces.map(|nonce| (Value::from("0x2a"), Value::from(nonce))));
    }
    let lane_and_protocol_nonces = async || {
        (
            foundry_common::tempo::lane_nonce(&provider, sender, U256::from(42)).await.unwrap(),
            provider.get_transaction_count(sender).await.unwrap(),
        )
    };
    assert_eq!(lane_and_protocol_nonces().await, (4, 0));

    // A presigned transaction at the lane's next nonce, after a transfer that is assigned the same
    // nonce, is rejected before either is sent.
    let mut transfer = keccak256("transfer(address,uint256)")[..4].to_vec();
    transfer.extend(
        DynSolValue::Tuple(vec![
            DynSolValue::Address(address!("0x70997970C51812dc3A010C7d01b50e0d17dc79C8")),
            DynSolValue::Uint(U256::from(1), 256),
        ])
        .abi_encode_params(),
    );
    let payload = provider
        .raw_request::<_, Bytes>(
            "eth_signTransaction".into(),
            (serde_json::json!({
                "from": sender,
                "type": "0x76",
                "nonceKey": "0x2a",
                "nonce": "0x4",
                "gas": "0x1e8480",
                "maxFeePerGas": "0x6fc23ac00",
                "maxPriorityFeePerGas": "0x3b9aca00",
                "calls": [{
                    "to": "0x20C0000000000000000000000000000000000000",
                    "value": "0x0",
                    "input": Bytes::from(transfer),
                }],
            }),),
        )
        .await
        .unwrap();
    let script = prj.add_script(
        "LaneReuse.s.sol",
        &format!(
            r#"
import "forge-std/Script.sol";

interface ITIP20Transfer {{
    function transfer(address to, uint256 amount) external returns (bool);
}}

contract LaneReuse is Script {{
    function run() external {{
        vm.startBroadcast();
        ITIP20Transfer(0x20C0000000000000000000000000000000000000)
            .transfer(0x70997970C51812dc3A010C7d01b50e0d17dc79C8, 1);
        vm.broadcastRawTransaction(hex"{}");
        vm.stopBroadcast();
    }}
}}
"#,
            hex::encode(payload),
        ),
    );
    cmd.forge_fuse().arg("script").arg(script).args([
        "--rpc-url",
        &handle.http_endpoint(),
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--broadcast",
        "--tempo.nonce-key",
        "42",
    ]);
    cmd.assert_failure().stderr_eq(str![[r#"
...
Error: transaction 1 reuses nonce 4 of Tempo nonce key 42 from 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266, which an earlier transaction of this script already uses

"#]]);
    assert_eq!(lane_and_protocol_nonces().await, (4, 0));
}

// Independent nodes can share both a chain ID and a signed transaction hash.
#[forgetest_init]
async fn tempo_script_broadcasts_to_independent_nodes_with_same_chain_id(prj: _, cmd: _) {
    let script = prj.add_script("IdenticalTransfers.s.sol", TEMPO_IDENTICAL_TRANSFERS_SCRIPT);
    let (_api, first) = spawn(NodeConfig::test_tempo()).await;
    let (_other_api, second) = spawn(NodeConfig::test_tempo()).await;
    let (a, sent_a) =
        spawn_rpc_proxy_recording_method(first.http_endpoint(), "eth_sendRawTransaction").await;
    let (b, sent_b) =
        spawn_rpc_proxy_recording_method(second.http_endpoint(), "eth_sendRawTransaction").await;
    let key = hex::encode_prefixed(first.dev_wallets().next().unwrap().to_bytes());
    let urls = format!("[{a},{b}]");
    let args = ["script", script.to_str().unwrap(), "--sig", "runForks(string[2])", &urls];
    let opts = ["--network", "tempo", "--private-key", &key, "--with-gas-price", "300000000000"];

    for lane in [&["--tempo.nonce-key", "42"][..], &[]] {
        for mode in [&["--rpc-url", &a, "--broadcast"][..], &["--multi", "--resume"]] {
            cmd.forge_fuse().args(args).args(opts).args(lane).args(mode);
            cmd.assert_success()
                .stdout_eq(str!["...\nONCHAIN EXECUTION COMPLETE & SUCCESSFUL.\n...\n"]);
            let sent = sent_a.lock().unwrap();
            assert_eq!(sent.len(), 1);
            assert_eq!(*sent, *sent_b.lock().unwrap());
        }
        sent_a.lock().unwrap().clear();
        sent_b.lock().unwrap().clear();
    }
}

// A stale nonce from another URL on the same node must not turn one payment into two.
#[forgetest_init]
async fn tempo_script_rejects_confirmed_hash_on_same_node(prj: _, cmd: _) {
    let script = prj.add_script("IdenticalTransfers.s.sol", TEMPO_IDENTICAL_TRANSFERS_SCRIPT);
    let (_api, node) = spawn(NodeConfig::test_tempo()).await;
    let url = node.http_endpoint();
    let stale = spawn_rpc_proxy_mapping_method(url.clone(), "eth_getTransactionCount", |_, _| {
        Value::from("0x0")
    })
    .await;
    let key = hex::encode_prefixed(node.dev_wallets().next().unwrap().to_bytes());
    let urls = format!("[{url},{stale}]");
    cmd.arg("script")
        .arg(script)
        .args(["--sig", "runForks(string[2])", &urls])
        .args(["--private-key", &key, "--with-gas-price", "300000000000"])
        .args(["--network", "tempo", "--rpc-url", &url, "--broadcast"]);
    cmd.assert_failure().stderr_eq(str![[r#"
...
Error: chain 31337 (sequence #2): transaction [..] already belongs to another operation on chain 31337. Check that the RPCs report distinct node instance IDs

"#]]);
}

#[forgetest_init]
async fn tempo_script_reserves_dropped_lane_nonce_across_forks(prj: _, cmd: _) {
    let script = prj.add_script("IdenticalTransfers.s.sol", TEMPO_IDENTICAL_TRANSFERS_SCRIPT);
    let (api, node) = spawn(NodeConfig::test_tempo()).await;
    api.anvil_set_auto_mine(false).await.unwrap();
    // Drop the first transaction after acceptance but before Forge receives its hash.
    let drop_tx = move |_: &Value, result: Value| {
        if !api.anvil_get_auto_mine().unwrap() {
            let hash = result.as_str().unwrap().parse().unwrap();
            let drop_and_mine = async {
                assert_eq!(api.anvil_drop_transaction(hash).await.unwrap(), Some(hash));
                api.anvil_set_auto_mine(true).await.unwrap();
            };
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(drop_and_mine)
            });
        }
        result
    };
    let url = node.http_endpoint();
    let rpc = spawn_rpc_proxy_mapping_method(url.clone(), "eth_sendRawTransaction", drop_tx).await;
    let dev = node.dev_wallets().next().unwrap();
    let key = hex::encode_prefixed(dev.to_bytes());
    let urls = format!("[{rpc},{url}]");
    let args = ["script", script.to_str().unwrap(), "--sig", "runForks(string[2])", &urls];
    let opts = ["--private-key", &key, "--tempo.nonce-key", "42", "--timeout", "1"];

    cmd.args(args).args(opts).args(["--rpc-url", &rpc, "--broadcast"]);
    cmd.assert_failure().stderr_eq(str![[r#"
...
Error: chain 31337 (sequence #2): transaction 0 reuses nonce 0 of Tempo nonce key 42 from [..], which an earlier transaction of this script already uses. Once the earlier transaction is confirmed or dropped, rerun with `--multi --resume`

"#]]);
    cmd.forge_fuse().args(args).args(opts).args(["--multi", "--resume"]);
    cmd.assert_success().stdout_eq(str!["...\nONCHAIN EXECUTION COMPLETE & SUCCESSFUL.\n...\n"]);
    assert_eq!(lane_nonce(&node.http_provider(), dev.address(), U256::from(42)).await.unwrap(), 2);
}

// A lane transaction signed but not sent before `--resume` keeps its lane nonce, so the
// transactions after it take the lane's following nonces rather than the one it holds.
#[forgetest_init]
async fn tempo_script_resume_continues_after_signed_lane_nonce(prj: _, cmd: _) {
    let script = prj.add_script(
        "LaneTransfers.s.sol",
        &TEMPO_IDENTICAL_TRANSFERS_SCRIPT.replace(
            "vm.stopBroadcast();",
            "token.transfer(recipient, 1);\n        vm.stopBroadcast();",
        ),
    );
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let sender = handle.dev_accounts().next().unwrap();
    // Only the first transaction is sent; the second is signed and saved, then rejected.
    let failing = rpc::spawn_rpc_proxy_internal_error_after(
        handle.http_endpoint(),
        "eth_sendRawTransaction",
        1,
    )
    .await;
    let args = [
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--broadcast",
        "--tempo.nonce-key",
        "42",
    ];

    cmd.env("FOUNDRY_SCRIPT_RETRY_DELAY_MS", "10");
    cmd.arg("script").arg(&script).args(args).args(["--rpc-url", &failing]);
    cmd.assert_failure();
    assert_eq!(
        foundry_common::tempo::lane_nonce(&provider, sender, U256::from(42)).await.unwrap(),
        1
    );

    cmd.forge_fuse().arg("script").arg(&script).args(args).args([
        "--rpc-url",
        &handle.http_endpoint(),
        "--resume",
    ]);
    cmd.assert_success();
    assert_eq!(
        foundry_common::tempo::lane_nonce(&provider, sender, U256::from(42)).await.unwrap(),
        3
    );
}

// Before T12 the nonce must be 0, so identical expiring nonce transactions are one transaction.
#[forgetest_init]
async fn tempo_script_rejects_identical_expiring_nonce_transactions_before_t12(prj: _, cmd: _) {
    let script = prj.add_script("IdenticalTransfers.s.sol", TEMPO_IDENTICAL_TRANSFERS_SCRIPT);
    let (_api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T11.into()))).await;

    cmd.arg("script").arg(script).args([
        "--rpc-url",
        &handle.http_endpoint(),
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--broadcast",
        "--tempo.expires",
        "30",
    ]);
    cmd.assert_failure().stderr_eq(str![[r#"
Paying gas in AlphaUSD (0x20C0000000000000000000000000000000000001)
Paying gas in AlphaUSD (0x20C0000000000000000000000000000000000001)
Error: transaction 1 is identical to an earlier transaction of this script ([..]) and would be rejected as a replay; identical Tempo expiring nonce transactions are only distinct from the T12 hardfork (TIP-1106)

"#]]);
}

#[forgetest_init]
async fn tempo_expiring_create_resume_rejects_changed_account_nonce(prj: _, cmd: _) {
    let script = prj.add_script(
        "ExpiringCreate.s.sol",
        r#"
import "forge-std/Script.sol";

contract ExpiringCreateTarget {}

contract ExpiringCreate is Script {
    function run() external {
        vm.startBroadcast();
        new ExpiringCreateTarget();
        vm.stopBroadcast();
    }
}
"#,
    );
    let (_api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T12.into()))).await;
    let provider = handle.http_provider();
    let sender = handle.dev_accounts().next().unwrap();
    cmd.arg("script").arg(&script).args([
        "--rpc-url",
        &handle.http_endpoint(),
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
    ]);
    cmd.assert_success();

    // An intervening transaction invalidates the deployment address saved by the dry-run.
    provider
        .send_transaction(TransactionRequest::default().with_from(sender).with_to(sender).into())
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    let nonce = provider.get_transaction_count(sender).await.unwrap();
    assert_eq!(nonce, 1);
    // A 2D nonce lane's nonce is not the protocol nonce that the CREATE address derives from.
    for nonce_args in [["--tempo.expires", "30"], ["--tempo.nonce-key", "42"]] {
        cmd.forge_fuse().arg("script").arg(&script).args([
            "--rpc-url",
            &handle.http_endpoint(),
            "--private-key",
            "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
            "--resume",
        ]);
        cmd.args(nonce_args);
        cmd.assert_failure().stderr_eq(str![[r#"
Error: CREATE address changed unexpectedly while sending transactions. Expected 0x5FbDB2315678afecb367f032d93F642f64180aa3 got 0xe7f1725E7734CE288F8367e1Bb143E90bb3F0512 from provider nonce.

"#]]);
        assert_eq!(provider.get_transaction_count(sender).await.unwrap(), nonce);
        assert!(provider.get_code_at(sender.create(0)).await.unwrap().is_empty());
        assert!(provider.get_code_at(sender.create(1)).await.unwrap().is_empty());
    }
}

// A lane CREATE that Forge planned and signed keeps its address check on a `--resume` that does
// not repeat `--tempo.nonce-key`.
#[forgetest_init]
async fn tempo_signed_lane_create_resume_rejects_changed_account_nonce(prj: _, cmd: _) {
    let script = prj.add_script(
        "LaneCreate.s.sol",
        r#"
import "forge-std/Script.sol";

contract LaneCreateTarget {}

contract LaneCreate is Script {
    function run() external {
        vm.startBroadcast();
        new LaneCreateTarget();
        vm.stopBroadcast();
    }
}
"#,
    );
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let sender = handle.dev_accounts().next().unwrap();
    // The CREATE is signed and saved, then rejected.
    let failing = rpc::spawn_rpc_proxy_internal_error_after(
        handle.http_endpoint(),
        "eth_sendRawTransaction",
        0,
    )
    .await;
    let args = [
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--broadcast",
    ];
    cmd.arg("script").arg(&script).args(args).args([
        "--rpc-url",
        &failing,
        "--tempo.nonce-key",
        "42",
    ]);
    cmd.assert_failure();

    provider
        .send_transaction(TransactionRequest::default().with_from(sender).with_to(sender).into())
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    cmd.forge_fuse().arg("script").arg(&script).args(args).args([
        "--rpc-url",
        &handle.http_endpoint(),
        "--resume",
    ]);
    cmd.assert_failure().stderr_eq(str![[r#"
...
Error: CREATE address changed unexpectedly while sending transactions. Expected 0x5FbDB2315678afecb367f032d93F642f64180aa3 got 0xe7f1725E7734CE288F8367e1Bb143E90bb3F0512 from provider nonce.

"#]]);
    assert_eq!(
        foundry_common::tempo::lane_nonce(&provider, sender, U256::from(42)).await.unwrap(),
        0
    );
    assert!(provider.get_code_at(sender.create(0)).await.unwrap().is_empty());
    assert!(provider.get_code_at(sender.create(1)).await.unwrap().is_empty());
}

#[forgetest_init]
async fn tempo_presigned_expiring_create_uses_account_nonce(prj: _, cmd: _) {
    let (_api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T12.into()))).await;
    let provider = handle.http_provider();
    let sender = handle.dev_accounts().next().unwrap();
    let block = provider.get_block_by_number("latest".parse().unwrap()).await.unwrap().unwrap();
    let payload = provider
        .raw_request::<_, Bytes>(
            "eth_signTransaction".into(),
            (serde_json::json!({
                "from": sender,
                "type": "0x76",
                "nonceKey": U256::MAX,
                "nonce": "0x7",
                "gas": "0x1e8480",
                "maxFeePerGas": "0x6fc23ac00",
                "maxPriorityFeePerGas": "0x3b9aca00",
                "validBefore": block.header.timestamp + 25,
                "calls": [{"to": null, "value": "0x0", "input": "0x6001600c60003960016000f300"}],
            }),),
        )
        .await
        .unwrap();
    let script = prj.add_script(
        "PresignedExpiringCreate.s.sol",
        &format!(
            r#"
import "forge-std/Script.sol";

contract PresignedExpiringCreate is Script {{
    function run() external {{
        vm.startBroadcast();
        vm.broadcastRawTransaction(hex"{}");
        vm.stopBroadcast();
    }}
}}
"#,
            hex::encode(payload),
        ),
    );
    cmd.arg("script").arg(script).args([
        "--rpc-url",
        &handle.http_endpoint(),
        "--network",
        "tempo",
        "--broadcast",
    ]);
    cmd.assert_success();
    assert_eq!(provider.get_code_at(sender.create(0)).await.unwrap(), bytes!("00"));
    assert!(provider.get_code_at(sender.create(7)).await.unwrap().is_empty());
}

// Without `--tempo.nonce-key`, the CREATE address of a presigned lane transaction is not checked
// against the provider nonce, which does not count the transfer sent before it until it is mined.
#[forgetest_init]
async fn tempo_presigned_lane_create_after_pending_transfer(prj: _, cmd: _) {
    let (_api, handle) =
        spawn(NodeConfig::test_tempo().with_blocktime(Some(Duration::from_secs(2)))).await;
    let provider = handle.http_provider();
    let sender = handle.dev_accounts().next().unwrap();
    let payload = provider
        .raw_request::<_, Bytes>(
            "eth_signTransaction".into(),
            (serde_json::json!({
                "from": sender,
                "type": "0x76",
                "nonceKey": "0x2a",
                "nonce": "0x0",
                "gas": "0x1e8480",
                "maxFeePerGas": "0x6fc23ac00",
                // No tip, so the node orders it after the transfer.
                "maxPriorityFeePerGas": "0x0",
                "calls": [{"to": null, "value": "0x0", "input": "0x6001600c60003960016000f300"}],
            }),),
        )
        .await
        .unwrap();
    let script = prj.add_script(
        "PresignedLaneCreate.s.sol",
        &format!(
            r#"
import "forge-std/Script.sol";

interface ITIP20Transfer {{
    function transfer(address to, uint256 amount) external returns (bool);
}}

contract PresignedLaneCreate is Script {{
    function run() external {{
        vm.startBroadcast();
        ITIP20Transfer(0x20C0000000000000000000000000000000000000)
            .transfer(0x70997970C51812dc3A010C7d01b50e0d17dc79C8, 1);
        vm.broadcastRawTransaction(hex"{}");
        vm.stopBroadcast();
    }}
}}
"#,
            hex::encode(payload),
        ),
    );
    cmd.arg("script").arg(script).args([
        "--rpc-url",
        &handle.http_endpoint(),
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--broadcast",
    ]);
    cmd.assert_success();
    assert_eq!(provider.get_code_at(sender.create(1)).await.unwrap(), bytes!("00"));
    assert_eq!(
        foundry_common::tempo::lane_nonce(&provider, sender, U256::from(42)).await.unwrap(),
        1
    );
}

#[forgetest_init]
async fn tempo_sponsored_resume_needs_no_credentials(prj: _, cmd: _) {
    let script = prj.add_script(
        "DeploySponsoredTempoAA.s.sol",
        r#"
import "forge-std/Script.sol";

contract SponsoredTempoAADeployment {}

contract DeploySponsoredTempoAA is Script {
    function run() external {
        vm.startBroadcast();
        new SponsoredTempoAADeployment();
        vm.stopBroadcast();
    }
}
"#,
    );
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let (rpc, submissions, reached, release) = spawn_rpc_proxy_blocking_first_submission(
        handle.http_endpoint(),
        "eth_sendRawTransaction",
        true,
    )
    .await;
    let wallets = handle.dev_wallets().take(2).collect::<Vec<_>>();
    let sender = wallets[0].address();
    let sender_key = hex::encode_prefixed(wallets[0].credential().to_bytes());
    let sponsor_key =
        format!("private-key://{}", hex::encode_prefixed(wallets[1].credential().to_bytes()));
    let sponsor = format!("{:?}", wallets[1].address());
    let path = prj.root().join("broadcast/DeploySponsoredTempoAA.s.sol/31337/run-latest.json");

    cmd.arg("script").arg(&script).args([
        "--rpc-url",
        &rpc,
        "--private-key",
        &sender_key,
        "--broadcast",
        "--tempo.fee-token",
        "PathUSD",
        "--tempo.sponsor",
        &sponsor,
        "--tempo.sponsor-signer",
        &sponsor_key,
    ]);
    let child = KillOnDrop::spawn(cmd.cmd());
    tokio::time::timeout(Duration::from_secs(60), reached.notified())
        .await
        .expect("forge did not submit the sponsored transaction");

    // The fully sponsored and signed attempt is durable before its response is lost.
    let accepted = submissions.lock().unwrap()[0][0].clone();
    let accepted_hash = keccak256(hex::decode(accepted.as_str().unwrap()).unwrap());
    let recovery_path = foundry_common::fs::json_files(&prj.root().join("cache"))
        .find(|path| path.to_string_lossy().ends_with(".recovery.json"))
        .expect("no authoritative recovery snapshot");
    let recovery: Value = foundry_common::fs::read_json_file(&recovery_path).unwrap();
    let attempt = &recovery["deployments"][0]["attempts"][0];
    assert_eq!(attempt["kind"]["kind"], "signed");
    assert_eq!(attempt["kind"]["payload"]["payload"], accepted);
    let planned: Value = foundry_common::fs::read_json_file(&path).unwrap();
    let planned = planned["transactions"][0].clone();
    child.kill_and_wait();
    release.notify_one();
    let provider = handle.http_provider();
    tokio::time::timeout(Duration::from_secs(30), async {
        while provider.get_transaction_receipt(accepted_hash).await.unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the sponsored transaction was not mined");

    // Another operator resumes with no sender key, sponsor, fee token, or signing credentials.
    let tempo_home = tempfile::tempdir().unwrap();
    cmd.forge_fuse().arg("script").arg(&script).args([
        "--rpc-url",
        &rpc,
        "--resume",
        "--network",
        "tempo",
    ]);
    for var in [
        "ETH_FROM",
        "ETH_KEYSTORE",
        "ETH_KEYSTORE_ACCOUNT",
        "ETH_PASSWORD",
        "TEMPO_ACCESS_KEY",
        "TEMPO_ROOT_ACCOUNT",
        "TEMPO_SESSION_ID",
        "TEMPO_SPONSOR_URL",
    ] {
        cmd.unset_env(var);
    }
    cmd.env("TEMPO_HOME", tempo_home.path());
    cmd.assert_success();

    // Any rebroadcast reuses the saved bytes; no different transaction is ever sent.
    assert!(submissions.lock().unwrap().iter().all(|params| params[0] == accepted));
    let sequence: Value = foundry_common::fs::read_json_file(&path).unwrap();
    assert!(sequence["pending"].as_array().unwrap().is_empty());
    let transaction = &sequence["transactions"][0];
    for field in ["from", "to", "nonce", "input", "value", "gas", "chainId", "feeToken"] {
        assert_eq!(transaction["transaction"][field], planned["transaction"][field], "{field}");
    }
    assert_eq!(transaction["contractAddress"], planned["contractAddress"]);
    let receipts = sequence["receipts"].as_array().unwrap();
    assert_eq!(receipts.len(), 1);
    let receipt = &receipts[0];
    assert_eq!(
        receipt["transactionHash"].as_str().unwrap().parse::<B256>().unwrap(),
        accepted_hash
    );
    assert_eq!(receipt["status"], "0x1");
    assert_eq!(receipt["from"].as_str().unwrap().parse::<Address>().unwrap(), sender);
    assert_eq!(receipt["feePayer"].as_str().unwrap().to_lowercase(), sponsor.to_lowercase());
    assert_eq!(
        receipt["feeToken"].as_str().unwrap().to_lowercase(),
        planned["transaction"]["feeToken"].as_str().unwrap().to_lowercase()
    );
    let address = planned["contractAddress"].as_str().unwrap().parse::<Address>().unwrap();
    assert_eq!(receipt["contractAddress"].as_str().unwrap().parse::<Address>().unwrap(), address);
    assert_eq!(provider.get_transaction_count(sender).await.unwrap(), 1);
    assert!(!provider.get_code_at(address).await.unwrap().is_empty());
}

// Resume refuses to prepare the remaining transactions of a sponsored deployment without its
// sponsor, which would silently make the sender pay for them.
#[forgetest_init]
async fn tempo_sponsored_resume_requires_original_sponsor(prj: _, cmd: _) {
    let script = prj.add_script(
        "SponsoredTail.s.sol",
        r#"
import "forge-std/Script.sol";

contract SponsoredTailDeployment {}

contract SponsoredTail is Script {
    function run() external {
        vm.startBroadcast();
        new SponsoredTailDeployment();
        new SponsoredTailDeployment();
        vm.stopBroadcast();
    }
}
"#,
    );
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let (rpc, submissions, reached, release) = spawn_rpc_proxy_blocking_first_submission(
        handle.http_endpoint(),
        "eth_sendRawTransaction",
        true,
    )
    .await;
    let wallets = handle.dev_wallets().take(3).collect::<Vec<_>>();
    let sender = wallets[0].address();
    let sender_key = hex::encode_prefixed(wallets[0].credential().to_bytes());
    let signer = |index: usize| {
        format!("private-key://{}", hex::encode_prefixed(wallets[index].credential().to_bytes()))
    };
    let sponsor = wallets[1].address();
    let path = prj.root().join("broadcast/SponsoredTail.s.sol/31337/run-latest.json");
    let sponsored = |index: usize| {
        vec![
            "--tempo.sponsor".to_string(),
            wallets[index].address().to_string(),
            "--tempo.sponsor-signer".to_string(),
            signer(index),
        ]
    };

    // The first deployment is submitted with the sponsor, then Forge is killed before preparing
    // the second.
    cmd.arg("script")
        .arg(&script)
        .args(["--rpc-url", &rpc, "--private-key", &sender_key, "--broadcast", "--slow"])
        .args(["--tempo.fee-token", "PathUSD"])
        .args(sponsored(1));
    let child = KillOnDrop::spawn(cmd.cmd());
    tokio::time::timeout(Duration::from_secs(60), reached.notified())
        .await
        .expect("forge did not submit the sponsored transaction");
    child.kill_and_wait();
    release.notify_one();
    let accepted = submissions.lock().unwrap()[0][0].clone();
    let accepted_hash = keccak256(hex::decode(accepted.as_str().unwrap()).unwrap());
    let provider = handle.http_provider();
    tokio::time::timeout(Duration::from_secs(30), async {
        while provider.get_transaction_receipt(accepted_hash).await.unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the sponsored transaction was not mined");
    let recovery_path = foundry_common::fs::json_files(&prj.root().join("cache"))
        .find(|path| path.to_string_lossy().ends_with(".recovery.json"))
        .expect("no authoritative recovery snapshot");
    let recovery: Value = foundry_common::fs::read_json_file(&recovery_path).unwrap();
    assert_eq!(recovery["sponsor"], serde_json::json!(sponsor));
    assert_eq!(recovery["deployments"][0]["attempts"].as_array().unwrap().len(), 1);

    // Without a sponsor, or with a different one, resume stops before preparing anything.
    for sponsor_args in [vec![], sponsored(2)] {
        cmd.forge_fuse()
            .arg("script")
            .arg(&script)
            .args(["--rpc-url", &rpc, "--private-key", &sender_key, "--resume", "--slow"])
            .args(["--network", "tempo"])
            .args(sponsor_args);
        cmd.assert_failure().stderr_eq(format!(
            "Error: this deployment is sponsored by {sponsor}; pass `--tempo.sponsor {sponsor}` with `--tempo.sponsor-signer` or `--tempo.sponsor-sig` to prepare its remaining transactions\n"
        ));
        assert_eq!(submissions.lock().unwrap().len(), 1);
        assert_eq!(provider.get_transaction_count(sender).await.unwrap(), 1);
    }

    // With the original sponsor, resume completes and the sponsor pays for every deployment.
    cmd.forge_fuse()
        .arg("script")
        .arg(&script)
        .args(["--rpc-url", &rpc, "--private-key", &sender_key, "--resume", "--slow"])
        .args(["--network", "tempo"])
        .args(sponsored(1));
    cmd.assert_success();
    let sequence: Value = foundry_common::fs::read_json_file(&path).unwrap();
    let receipts = sequence["receipts"].as_array().unwrap();
    assert_eq!(receipts.len(), 2);
    for receipt in receipts {
        assert_eq!(receipt["status"], "0x1");
        assert_eq!(receipt["feePayer"].as_str().unwrap().parse::<Address>().unwrap(), sponsor);
    }
    assert_eq!(provider.get_transaction_count(sender).await.unwrap(), 2);
}

// Helper: write a script that deploys `LargeRuntime` with runtime > default limit via
// `vm.startBroadcast`.
fn write_large_runtime_deploy_script(prj: &foundry_test_utils::TestProject, runtime_bytes: usize) {
    prj.add_source("LargeRuntime.sol", generate_large_runtime_contract(runtime_bytes).as_str());
    prj.add_source(
        "DeployLarge.s.sol",
        r#"
import "forge-std/Script.sol";
import "./LargeRuntime.sol";

contract DeployLarge is Script {
    function run() external {
        vm.startBroadcast();
        new LargeRuntime();
    }
}
"#,
    );
}

#[forgetest_init]
async fn script_oversized_contract_without_terminal(prj: _, cmd: _) {
    write_large_runtime_deploy_script(&prj, 30_000);

    let (_api, handle) = spawn(NodeConfig::test()).await;
    for var in ["FOUNDRY_CODE_SIZE_LIMIT", "DAPP_CODE_SIZE_LIMIT", "DAPP_TEST_CODE_SIZE_LIMIT"] {
        cmd.unset_env(var);
    }
    cmd.args([
        "script",
        "DeployLarge",
        "--rpc-url",
        &handle.http_endpoint(),
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--broadcast",
    ])
    .assert_failure()
    .stderr_eq(str![[r#"
...
Error: `LargeRuntime` is above the contract size limit ([..] > 24576).
Error: contract above the code size limit requires confirmation; pass --non-interactive to continue without confirmation

"#]]);
}

// Tests that `forge script` reports a contract-size violation against the default runtime limit
// when neither the CLI nor foundry.toml override `code_size_limit`.
#[forgetest_init]
async fn script_check_contract_sizes_warns_at_default_limit(prj: _, cmd: _) {
    write_large_runtime_deploy_script(&prj, 30_000);

    let (_api, handle) = spawn(NodeConfig::test()).await;
    cmd.set_current_dir(prj.root());
    for var in ["FOUNDRY_CODE_SIZE_LIMIT", "DAPP_CODE_SIZE_LIMIT", "DAPP_TEST_CODE_SIZE_LIMIT"] {
        cmd.unset_env(var);
    }
    cmd.args(["script", "DeployLarge", "--rpc-url", &handle.http_endpoint()])
        .assert_success()
        .stderr_eq(str![[r#"
Error: `LargeRuntime` is above the contract size limit ([..] > 24576).
Warning: Simulated with Foundry's default sender, so addresses and nonces may not match your deployer. Set your own --sender.

"#]]);
}

#[forgetest_init]
async fn script_check_contract_sizes_uses_amsterdam_code_size_limit(prj: _, cmd: _) {
    write_large_runtime_deploy_script(&prj, 50_000);
    prj.update_config(|config| {
        config.evm_version = EvmVersion::Amsterdam;
        config.experimental = true;
    });

    let (_api, handle) = spawn(NodeConfig::test().with_gas_limit(Some(1_000_000_000))).await;
    cmd.set_current_dir(prj.root());
    for var in ["FOUNDRY_CODE_SIZE_LIMIT", "DAPP_CODE_SIZE_LIMIT", "DAPP_TEST_CODE_SIZE_LIMIT"] {
        cmd.unset_env(var);
    }
    let assert = cmd
        .args([
            "script",
            "DeployLarge",
            "--rpc-url",
            &handle.http_endpoint(),
            "--gas-limit",
            "1000000000",
        ])
        .assert_success();
    let stderr = String::from_utf8_lossy(&assert.get_output().stderr);
    assert!(!stderr.contains("above the contract size limit"), "{stderr}");
}

#[forgetest_init]
async fn script_check_contract_sizes_uses_network_specific_spec(prj: _, cmd: _) {
    write_large_runtime_deploy_script(&prj, 50_000);

    let (_api, handle) = spawn(NodeConfig::test().with_gas_limit(Some(1_000_000_000))).await;
    let (_tempo_api, tempo_handle) =
        spawn(NodeConfig::test_tempo().with_gas_limit(Some(1_000_000_000))).await;
    let rpc = handle.http_endpoint();
    let tempo_rpc = tempo_handle.http_endpoint();
    cmd.set_current_dir(prj.root());
    for (networks, hardfork, rpc_url, is_tempo) in [
        (foundry_evm_networks::NetworkConfigs::with_optimism(), None, rpc.as_str(), false),
        (Default::default(), Some("optimism:karst"), rpc.as_str(), false),
        (foundry_evm_networks::NetworkConfigs::with_tempo(), None, tempo_rpc.as_str(), true),
        (Default::default(), Some("tempo:T8"), tempo_rpc.as_str(), true),
    ] {
        prj.update_config(|config| {
            config.evm_version = EvmVersion::Amsterdam;
            config.experimental = true;
            config.networks = networks;
            config.hardfork = hardfork.map(|hardfork| hardfork.parse().unwrap());
        });

        cmd.forge_fuse();
        for var in ["FOUNDRY_CODE_SIZE_LIMIT", "DAPP_CODE_SIZE_LIMIT", "DAPP_TEST_CODE_SIZE_LIMIT"]
        {
            cmd.unset_env(var);
        }
        cmd.args(["script", "DeployLarge", "--rpc-url", rpc_url, "--gas-limit", "1000000000"]);
        if is_tempo {
            cmd.args([
                "--private-key",
                "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
                "--tempo.fee-token",
                "0x20c0000000000000000000000000000000000000",
            ]);
        }
        let assert = cmd.assert_success();
        let stderr = String::from_utf8_lossy(&assert.get_output().stderr);
        assert!(
            stderr.contains("above the contract size limit (50322 > 24576)"),
            "missing size warning for {hardfork:?}: {stderr}"
        );
    }
}

// Tests that `forge script` honors `code_size_limit` configured via foundry.toml
// (the bug fix: previously only the CLI flag was honored).
#[forgetest_init]
async fn script_check_contract_sizes_honors_config_limit(prj: _, cmd: _) {
    write_large_runtime_deploy_script(&prj, 30_000);
    prj.update_config(|config| {
        config.code_size_limit = Some(64_000);
    });

    let (_api, handle) = spawn(NodeConfig::test()).await;
    cmd.set_current_dir(prj.root());
    for var in ["FOUNDRY_CODE_SIZE_LIMIT", "DAPP_CODE_SIZE_LIMIT", "DAPP_TEST_CODE_SIZE_LIMIT"] {
        cmd.unset_env(var);
    }
    cmd.args(["script", "DeployLarge", "--rpc-url", &handle.http_endpoint()])
        .assert_success()
        .stderr_eq(str![[r#"
Warning: Simulated with Foundry's default sender, so addresses and nonces may not match your deployer. Set your own --sender.

"#]]);
}

// Tempo caps transactions at 30M gas. Foundry knows no hardfork schedule for a local Tempo chain,
// so the cap that keeps the default 130% gas estimate margin sendable comes from the node. Anvil
// lifts the cap by default, so the test checks the gas limits recorded and sent rather than a
// rejection.
#[forgetest_init]
async fn tempo_script_caps_gas_margin_on_unscheduled_chain(prj: _, cmd: _) {
    const TEMPO_TX_GAS_LIMIT_CAP: u64 = 30_000_000;
    write_large_runtime_deploy_script(&prj, 24_000);
    // Only the transaction cap limits the deployment, whatever Anvil's default block gas limit.
    let (_api, handle) = spawn(NodeConfig::test_tempo().with_gas_limit(Some(500_000_000))).await;
    let rpc = handle.http_endpoint();
    let args = [
        "DeployLarge",
        "--rpc-url",
        &rpc,
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
    ];
    let gas = |value: &Value| u64::from_str_radix(&value.as_str().unwrap()[2..], 16).unwrap();

    cmd.arg("script").args(args).assert_success();
    let dry_run = foundry_common::fs::json_files(&prj.root().join("broadcast"))
        .find(|path| path.ends_with("dry-run/run-latest.json"))
        .expect("no dry-run broadcast artifact");
    let sequence: Value = foundry_common::fs::read_json_file(&dry_run).unwrap();
    assert_eq!(gas(&sequence["transactions"][0]["transaction"]["gas"]), TEMPO_TX_GAS_LIMIT_CAP);

    cmd.forge_fuse().arg("script").args(args).arg("--broadcast").assert_success();
    let sequence: Value =
        foundry_common::fs::read_json_file(&latest_broadcast_path(prj.root())).unwrap();
    let receipt = &sequence["receipts"][0];
    assert_eq!(receipt["status"], "0x1");
    assert!(gas(&receipt["gasUsed"]) * 130 / 100 > TEMPO_TX_GAS_LIMIT_CAP);
    let tx = handle
        .http_provider()
        .raw_request::<_, Value>("eth_getTransactionByHash".into(), (&receipt["transactionHash"],))
        .await
        .unwrap();
    assert_eq!(gas(&tx["gas"]), TEMPO_TX_GAS_LIMIT_CAP);
}

// A deployment above Tempo's transaction gas limit is reported before any transaction is sent,
// instead of being rejected by the node after the deployments before it.
#[forgetest_init]
async fn tempo_script_reports_deployment_above_gas_cap(prj: _, cmd: _) {
    prj.add_script(
        "Deploy.s.sol",
        r#"
import {Script} from "forge-std/Script.sol";

contract Small {}

contract Big {
    uint256[] values;

    constructor() {
        for (uint256 i = 1; i <= 130; i++) {
            values.push(i);
        }
    }
}

contract Deploy is Script {
    function run() external {
        vm.startBroadcast();
        new Small();
        new Big();
        new Small();
    }
}
"#,
    );
    let (api, handle) = spawn(NodeConfig::test_tempo().with_gas_limit(Some(500_000_000))).await;
    let sender = handle.dev_wallets().next().unwrap().address();
    let rpc = handle.http_endpoint();
    let args = [
        "script",
        "script/Deploy.s.sol:Deploy",
        "--rpc-url",
        &rpc,
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
    ];

    cmd.args(args).assert_success().stderr_eq(str![[r#"
Warning: `Big` is above the transaction gas limit of chain 31337 ([..] > 30000000).

"#]]);

    cmd.forge_fuse().args(args).arg("--broadcast").assert_failure().stderr_eq(str![[r#"
Warning: `Big` is above the transaction gas limit of chain 31337 ([..] > 30000000).
Error: transaction above the chain's transaction gas limit requires confirmation; pass --non-interactive to continue without confirmation

"#]]);
    assert_eq!(api.transaction_count(sender, None).await.unwrap(), U256::ZERO);
}

// Ethereum's transaction gas limit is only known on chains with a hardfork schedule. Anvil lifts
// it, so `--non-interactive` still lets a script rehearse there.
#[forgetest_init]
async fn script_reports_call_above_gas_cap_on_scheduled_chain(prj: _, cmd: _) {
    prj.add_script(
        "Burn.s.sol",
        r#"
import {Script} from "forge-std/Script.sol";

contract Burner {
    uint256 burned;

    function burn(uint256 amount) external {
        uint256 start = gasleft();
        burned += amount;
        while (start - gasleft() < amount) {}
    }
}

contract Burn is Script {
    function run() external {
        vm.startBroadcast();
        Burner burner = new Burner();
        burner.burn(17_000_000);
    }
}
"#,
    );
    let (mainnet_api, mainnet) = spawn(NodeConfig::test().with_chain_id(Some(1u64))).await;
    let (local_api, local) = spawn(NodeConfig::test()).await;
    let sender = mainnet.dev_wallets().next().unwrap().address();
    let args = |rpc: String| {
        [
            "script".to_string(),
            "script/Burn.s.sol:Burn".to_string(),
            "--rpc-url".to_string(),
            rpc,
            "--private-key".to_string(),
            "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80".to_string(),
            "--broadcast".to_string(),
        ]
    };

    cmd.args(args(mainnet.http_endpoint())).assert_failure().stderr_eq(str![[r#"
Warning: `Burner.burn(uint256)` is above the transaction gas limit of chain 1 ([..] > 16777216).
Error: transaction above the chain's transaction gas limit requires confirmation; pass --non-interactive to continue without confirmation

"#]]);
    assert_eq!(mainnet_api.transaction_count(sender, None).await.unwrap(), U256::ZERO);

    cmd.forge_fuse()
        .args(args(mainnet.http_endpoint()))
        .arg("--non-interactive")
        .assert_success()
        .stderr_eq(str![[r#"
Warning: `Burner.burn(uint256)` is above the transaction gas limit of chain 1 ([..] > 16777216).

Deployed contracts (chain 1):
  Burner  0x5FbDB2315678afecb367f032d93F642f64180aa3

"#]]);
    assert_eq!(mainnet_api.transaction_count(sender, None).await.unwrap(), U256::from(2));

    cmd.forge_fuse().args(args(local.http_endpoint())).assert_success().stderr_eq(str![[r#"

Deployed contracts (chain 31337):
  Burner  0x5FbDB2315678afecb367f032d93F642f64180aa3

"#]]);
    assert_eq!(local_api.transaction_count(sender, None).await.unwrap(), U256::from(2));
}

// Regression test for https://github.com/foundry-rs/foundry/issues/15207: the broadcast simulation
// must observe an `anvil_setBalance` done via `vm.rpc` earlier in the same script.
#[forgetest_init]
async fn can_broadcast_with_vm_rpc_set_balance_on_fork(prj: _, cmd: _) {
    // Default genesis balance is 100 ETH; fund above the broadcast amount so the send only succeeds
    // if the simulation observes the mutation.
    prj.add_script(
        "FundViaRpc.s.sol",
        r#"
import {Script} from "forge-std/Script.sol";

contract FundViaRpc is Script {
    address constant SENDER = 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266;
    address constant RECIPIENT = 0x000000000000000000000000000000000000dEaD;

    function run() external {
        uint256 fundedAmount = 1000 ether;
        uint256 sendAmount = 500 ether;

        vm.deal(SENDER, fundedAmount);

        // Fund the account on the forked node directly, bypassing the fork cache.
        vm.rpc(
            "anvil_setBalance",
            string.concat("[\"", vm.toString(SENDER), "\", \"", vm.toString(fundedAmount), "\"]")
        );

        vm.startBroadcast(SENDER);
        (bool ok,) = RECIPIENT.call{value: sendAmount}("");
        require(ok, "send failed");
        vm.stopBroadcast();
    }
}
"#,
    );

    let (api, handle) = spawn(NodeConfig::test()).await;

    cmd.arg("script")
        .args([
            "FundViaRpc",
            "--rpc-url",
            &handle.http_endpoint(),
            "--sender",
            "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266",
            "--broadcast",
            "--unlocked",
        ])
        .assert_success();

    // The broadcast transaction must actually have landed on-chain.
    let recipient = address!("0x000000000000000000000000000000000000dEaD");
    let balance = api.balance(recipient, None).await.unwrap();
    assert_eq!(balance, U256::from(500) * U256::from(10).pow(U256::from(18)));
}

// The on-chain simulation replays only the broadcast transactions, so cheatcode state from script
// execution must not reach it, with or without isolation.
#[forgetest_init]
async fn simulation_ignores_execution_only_state_on_fork(prj: _, cmd: _) {
    prj.add_script(
        "ExecutionOnlyState.s.sol",
        r#"
import {Script} from "forge-std/Script.sol";

contract Vault {
    function withdraw() external {
        payable(msg.sender).transfer(1 ether);
    }
}

contract ExecutionOnlyState is Script {
    function run() external {
        vm.broadcast();
        Vault vault = new Vault();

        // Funds the vault for script execution only; this is not a broadcast transaction. The
        // extra ether stays unspent, so leaked execution state would let the withdrawal succeed.
        vm.deal(address(vault), 2 ether);

        vm.broadcast();
        vault.withdraw();
    }
}
"#,
    );

    let (_api, handle) = spawn(NodeConfig::test()).await;
    let endpoint = handle.http_endpoint();

    for isolation in ["--isolate", "--no-isolate"] {
        cmd.forge_fuse()
            .args([
                "script",
                "ExecutionOnlyState",
                "--rpc-url",
                endpoint.as_str(),
                "--sender",
                "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266",
                "--unlocked",
                isolation,
            ])
            .assert_failure()
            .stdout_eq(str![[r#"
...
Script ran successfully.
...
  [..] Vault::withdraw()
    ├─ [0] 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266::receive{value: 1000000000000000000}()
    │   └─ ← [OutOfFunds] EvmError: OutOfFunds
    └─ ← [Revert] EvmError: Revert
...
"#]])
            .stderr_eq(str![[r#"
Error: Simulated execution failed.

"#]]);
    }
}

// Regression test for https://github.com/foundry-rs/foundry/issues/13312: an account loaded before
// `anvil_setCode` must be refreshed before the next call in the same script execution.
#[forgetest]
async fn can_call_contract_after_vm_rpc_set_code_on_fork(prj: _, cmd: _) {
    prj.add_script(
        "SetCodeViaRpc.s.sol",
        r#"
interface Vm {
    function deal(address account, uint256 newBalance) external;
    function rpc(string calldata method, string calldata params) external returns (bytes memory);
    function toString(address value) external pure returns (string memory);
}

interface ITarget {
    function value() external view returns (uint256);
}

contract SetCodeViaRpc {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    address constant TARGET = 0x0000000000000000000000000000000000001331;

    function setUp() external {
        vm.deal(TARGET, 123);
    }

    function run() external {
        require(TARGET.code.length == 0, "target already has code");
        require(TARGET.balance == 123, "setup balance missing");
        vm.deal(TARGET, 456);

        vm.rpc(
            "anvil_setCode",
            string.concat("[\"", vm.toString(TARGET), "\", \"0x602a60005260206000f3\"]")
        );

        require(ITarget(TARGET).value() == 42, "unexpected value");
        require(TARGET.balance == 456, "local balance was lost");
    }
}
"#,
    );

    let (api, handle) = spawn(NodeConfig::test()).await;

    cmd.arg("script")
        .args(["SetCodeViaRpc", "--rpc-url", &handle.http_endpoint()])
        .assert_success();

    let target = address!("0x0000000000000000000000000000000000001331");
    assert_eq!(api.get_code(target, None).await.unwrap(), bytes!("602a60005260206000f3"));
}

// An out-of-band storage mutation must replace the same locally modified slot.
#[forgetest]
async fn vm_rpc_set_storage_overrides_local_fork_slot(prj: _, cmd: _) {
    prj.add_script(
        "SetStorageViaRpc.s.sol",
        r#"
interface Vm {
    function load(address target, bytes32 slot) external view returns (bytes32);
    function rpc(string calldata method, string calldata params) external returns (bytes memory);
    function store(address target, bytes32 slot, bytes32 value) external;
    function toString(address value) external pure returns (string memory);
    function toString(bytes32 value) external pure returns (string memory);
}

contract SetStorageViaRpc {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    address constant TARGET = 0x0000000000000000000000000000000000001331;
    bytes32 constant SLOT = bytes32(0);

    function setUp() external {
        vm.store(TARGET, SLOT, bytes32(uint256(1)));
    }

    function run() external {
        require(vm.load(TARGET, SLOT) == bytes32(uint256(1)), "setup value missing");

        vm.rpc(
            "anvil_setStorageAt",
            string.concat(
                "[\"", vm.toString(TARGET), "\", \"", vm.toString(SLOT), "\", \"",
                vm.toString(bytes32(uint256(42))), "\"]"
            )
        );

        require(vm.load(TARGET, SLOT) == bytes32(uint256(42)), "storage stayed stale");
    }
}
"#,
    );

    let (_api, handle) = spawn(NodeConfig::test()).await;

    cmd.arg("script")
        .args(["SetStorageViaRpc", "--rpc-url", &handle.http_endpoint()])
        .assert_success();
}

// tests that `--unlocked` cannot be combined with any remote signer
#[forgetest]
fn script_unlocked_conflicts_with_remote_signers(cmd: _) {
    for signer in ["--aws", "--gcp", "--turnkey", "--azure"] {
        cmd.forge_fuse()
            .args(["script", "Foo", "--unlocked", "--sender"])
            .args(["0x0000000000000000000000000000000000000001", signer])
            .assert_failure()
            .stderr_eq(format!(
                "error: the argument '--unlocked' cannot be used with '{signer}'\n\n\
                 Usage: forge[..] script --unlocked --sender <ADDRESS> <PATH> [ARGS]...\n\n\
                 For more information, try '--help'.\n"
            ));
    }
}

// Another operator resumes from a fresh checkout that received only the authoritative recovery
// snapshot, without the broadcast and cache exports, build artifacts, or signing credentials.
#[forgetest_init]
async fn resume_hands_off_recovery_snapshot_to_fresh_checkout(prj: _, cmd: _) {
    let script = prj.add_script(
        "HandoffResume.s.sol",
        r#"
import "forge-std/Script.sol";

contract HandoffResumeTarget {}

contract HandoffResume is Script {
    function run() external {
        vm.startBroadcast();
        new HandoffResumeTarget();
        new HandoffResumeTarget();
        vm.stopBroadcast();
    }
}
"#,
    );
    let (_api, handle) = spawn(NodeConfig::test()).await;
    // The first submission is accepted but its response is lost; the second is recorded.
    let (rpc, submissions, reached, release) = spawn_rpc_proxy_blocking_first_submission(
        handle.http_endpoint(),
        "eth_sendRawTransaction",
        true,
    )
    .await;
    let private_key = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
    let sender = handle.dev_accounts().next().unwrap();
    let provider = handle.http_provider();
    let broadcast = "broadcast/HandoffResume.s.sol/31337/run-latest.json";
    let sensitive = "cache/HandoffResume.s.sol/31337/run-latest.json";
    let snapshot = "cache/HandoffResume.s.sol/31337/run-latest.json.recovery.json";

    cmd.arg("script").arg(&script).args([
        "--tc",
        "HandoffResume",
        "--rpc-url",
        &rpc,
        "--private-key",
        private_key,
        "--broadcast",
    ]);
    let mut child = KillOnDrop::spawn(cmd.cmd());
    tokio::time::timeout(Duration::from_secs(60), reached.notified())
        .await
        .expect("forge did not submit the first transaction");
    let hashes = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let submitted = submissions.lock().unwrap().clone();
            if submitted.len() == 2 {
                break submitted
                    .iter()
                    .map(|params| keccak256(hex::decode(params[0].as_str().unwrap()).unwrap()))
                    .collect::<Vec<_>>();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("forge did not submit the second transaction");
    for hash in &hashes {
        tokio::time::timeout(Duration::from_secs(30), async {
            while provider.get_transaction_receipt(*hash).await.unwrap().is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("a submitted transaction was not mined");
    }
    // Mining does not guarantee Forge has finished checkpointing the second submission. It can be
    // either transaction, because Forge sends both at once.
    let (recovery, planned) = tokio::time::timeout(Duration::from_secs(30), async {
        let second_hash = serde_json::to_value(hashes[1]).unwrap();
        let has_second_hash = |sequence: &Value| {
            sequence["transactions"]
                .as_array()
                .is_some_and(|transactions| transactions.iter().any(|tx| tx["hash"] == second_hash))
        };
        loop {
            if let Ok(recovery) =
                foundry_common::fs::read_json_file::<Value>(&prj.root().join(snapshot))
                && has_second_hash(&recovery["data"]["sequence"])
                && let Ok(planned) =
                    foundry_common::fs::read_json_file::<Value>(&prj.root().join(broadcast))
                && has_second_hash(&planned)
                && !prj.root().join(snapshot).with_extension("pending").exists()
            {
                break (recovery, planned);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("second submission was not checkpointed in the snapshot and broadcast export");
    assert!(child.is_running(), "forge exited before it could be interrupted");
    drop(child.kill_and_wait());
    release.notify_one();

    // Both operations have durable signed attempts, so resuming needs no signer.
    let attempts = recovery["deployments"][0]["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 2);
    assert!(attempts.iter().all(|attempt| attempt["kind"]["kind"] == "signed"));
    assert!(!prj.root().join(snapshot).with_extension("pending").exists());
    let planned_addresses = planned["transactions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tx| tx["contractAddress"].as_str().unwrap().parse::<Address>().unwrap())
        .collect::<Vec<_>>();

    // The fresh checkout has sources only, plus the transferred snapshot.
    let fresh = TestProject::new("handoff-fresh-checkout", PathStyle::Dapptools);
    prj.copy_to(fresh.root());
    assert!(!fresh.root().join(broadcast).exists());
    assert!(!fresh.root().join(sensitive).exists());
    fs::create_dir_all(fresh.root().join(snapshot).parent().unwrap()).unwrap();
    fs::copy(prj.root().join(snapshot), fresh.root().join(snapshot)).unwrap();

    let mut cmd = fresh.forge_command();
    cmd.arg("script").arg(fresh.root().join("script/HandoffResume.s.sol")).args([
        "--tc",
        "HandoffResume",
        "--rpc-url",
        &rpc,
        "--resume",
    ]);
    for var in ["ETH_FROM", "ETH_KEYSTORE", "ETH_KEYSTORE_ACCOUNT", "ETH_PASSWORD"] {
        cmd.unset_env(var);
    }
    cmd.assert_success();

    // Both mined attempts are reconciled without sending anything, and the exports are rebuilt in
    // the fresh checkout with the original identities.
    assert_eq!(submissions.lock().unwrap().len(), 2);
    let sequence: Value =
        foundry_common::fs::read_json_file(&fresh.root().join(broadcast)).unwrap();
    assert!(sequence["pending"].as_array().unwrap().is_empty());
    let transactions = sequence["transactions"].as_array().unwrap();
    let receipts = sequence["receipts"].as_array().unwrap();
    assert_eq!(transactions.len(), 2);
    assert_eq!(receipts.len(), 2);
    for (index, transaction) in transactions.iter().enumerate() {
        for field in ["from", "nonce", "input", "value", "gas", "chainId"] {
            assert_eq!(
                transaction["transaction"][field],
                planned["transactions"][index]["transaction"][field],
                "{field}"
            );
        }
        let address = transaction["contractAddress"].as_str().unwrap().parse::<Address>().unwrap();
        assert_eq!(address, planned_addresses[index]);
        assert!(!provider.get_code_at(address).await.unwrap().is_empty());
    }
    let mut receipt_hashes = receipts
        .iter()
        .map(|receipt| receipt["transactionHash"].as_str().unwrap().parse::<B256>().unwrap())
        .collect::<Vec<_>>();
    receipt_hashes.sort();
    let mut expected = hashes.clone();
    expected.sort();
    assert_eq!(receipt_hashes, expected);
    assert!(receipts.iter().all(|receipt| receipt["status"] == "0x1"));
    assert!(fresh.root().join(sensitive).exists());
    assert_eq!(provider.get_transaction_count(sender).await.unwrap(), 2);
}

const DELEGATED_RESUME_SCRIPT: &str = r#"
import "forge-std/Script.sol";

contract DelegatedResumeTarget {}

contract DelegatedResume is Script {
    function run() external {
        vm.startBroadcast();
        new DelegatedResumeTarget();
        vm.stopBroadcast();
    }
}
"#;

// Runs an unlocked broadcast whose only submission fails at the RPC, and returns the id of the
// delegated attempt that is left with an unknown outcome.
async fn interrupt_delegated_submission(
    prj: &TestProject,
    cmd: &mut TestCommand,
    script: &Path,
    rpc: &str,
    sender: Address,
    reached: &tokio::sync::Notify,
    release: &tokio::sync::Notify,
) -> String {
    cmd.arg("script").arg(script).args([
        "--tc",
        "DelegatedResume",
        "--rpc-url",
        rpc,
        "--sender",
        &sender.to_string(),
        "--unlocked",
        "--broadcast",
    ]);
    let mut child = KillOnDrop::spawn(cmd.cmd());
    tokio::time::timeout(Duration::from_secs(60), reached.notified())
        .await
        .expect("forge did not submit the delegated transaction");
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(60), async {
        while child.is_running() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("forge did not stop after the ambiguous submission");
    let output = child.kill_and_wait();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(
            "submission outcome for delegated operation 0 is unknown; refusing to risk a duplicate transaction"
        ),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let recovery: Value = foundry_common::fs::read_json_file(
        &prj.root().join("cache/DelegatedResume.s.sol/31337/run-latest.json.recovery.json"),
    )
    .unwrap();
    let attempt = &recovery["deployments"][0]["attempts"][0];
    assert_eq!(attempt["kind"]["kind"], "delegated");
    assert_eq!(attempt["kind"]["status"]["status"], "outcomeUnknown");
    attempt["id"].as_str().unwrap().to_string()
}

// A delegated submission that reached the node but returned an error is resolved by the operator
// with its transaction hash, after an unrelated transaction is rejected.
#[forgetest_init]
async fn resume_resolves_unknown_delegated_outcome_with_tx_hash(prj: _, cmd: _) {
    let script = prj.add_script("DelegatedResume.s.sol", DELEGATED_RESUME_SCRIPT);
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let (rpc, submissions, reached, release) = spawn_rpc_proxy_blocking_first_submission(
        handle.http_endpoint(),
        "eth_sendTransaction",
        true,
    )
    .await;
    let mut accounts = handle.dev_accounts();
    let sender = accounts.next().unwrap();
    let other_sender = accounts.next().unwrap();
    let provider = handle.http_provider();

    let attempt =
        interrupt_delegated_submission(&prj, &mut cmd, &script, &rpc, sender, &reached, &release)
            .await;
    let block = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(block) = provider.get_block_by_number(1.into()).await.unwrap() {
                break block;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the accepted delegated transaction was not mined");
    let hashes = block.transactions.hashes().collect::<Vec<_>>();
    assert_eq!(hashes.len(), 1);
    let accepted = hashes[0];
    assert_eq!(provider.get_transaction_count(sender).await.unwrap(), 1);

    // A transaction that exists but does not match the saved request is rejected.
    let other = ProviderBuilder::new().connect_http(handle.http_endpoint().parse().unwrap());
    let unrelated = TransactionRequest::default()
        .with_from(other_sender)
        .with_to(other_sender)
        .with_value(U256::from(1));
    let unrelated = *other.send_transaction(unrelated).await.unwrap().tx_hash();
    let resume = |cmd: &mut TestCommand, hash: B256| {
        cmd.forge_fuse().arg("script").arg(&script).args([
            "--tc",
            "DelegatedResume",
            "--rpc-url",
            &rpc,
            "--sender",
            &sender.to_string(),
            "--unlocked",
            "--resume",
            "--resume-attempt",
            &attempt,
            "--resume-tx-hash",
            &hash.to_string(),
        ]);
    };
    resume(&mut cmd, unrelated);
    cmd.assert_failure().stderr_eq(str![[r#"
Error: resolved transaction does not match its delegated submission attempt

"#]]);

    // The accepted transaction completes the operation without another submission.
    resume(&mut cmd, accepted);
    cmd.assert_success();
    assert_eq!(submissions.lock().unwrap().len(), 1);
    let sequence: Value = foundry_common::fs::read_json_file(
        &prj.root().join("broadcast/DelegatedResume.s.sol/31337/run-latest.json"),
    )
    .unwrap();
    assert!(sequence["pending"].as_array().unwrap().is_empty());
    let receipts = sequence["receipts"].as_array().unwrap();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0]["transactionHash"].as_str().unwrap().parse::<B256>().unwrap(), accepted);
    let address = sequence["transactions"][0]["contractAddress"].as_str().unwrap();
    assert!(!provider.get_code_at(address.parse().unwrap()).await.unwrap().is_empty());
    assert_eq!(provider.get_transaction_count(sender).await.unwrap(), 1);
}

// A resolved delegated hash survives interruption during receipt waiting, so plain resume
// reconciles the transaction without submitting it again.
#[forgetest_init]
async fn resume_resolves_pending_delegated_outcome_across_interruption(prj: _, cmd: _) {
    prj.update_config(|config| config.transaction_timeout = 120);
    let script = prj.add_script("DelegatedResume.s.sol", DELEGATED_RESUME_SCRIPT);
    let (api, handle) = spawn(NodeConfig::test()).await;
    api.anvil_set_auto_mine(false).await.unwrap();
    let (receipt_rpc, receipt_requests) =
        spawn_rpc_proxy_recording_method(handle.http_endpoint(), "eth_getTransactionReceipt").await;
    let (rpc, submissions, reached, release) =
        spawn_rpc_proxy_blocking_first_submission(receipt_rpc, "eth_sendTransaction", true).await;
    let sender = handle.dev_accounts().next().unwrap();
    let provider = handle.http_provider();

    let attempt =
        interrupt_delegated_submission(&prj, &mut cmd, &script, &rpc, sender, &reached, &release)
            .await;
    let block = provider.get_block_by_number("pending".parse().unwrap()).await.unwrap().unwrap();
    let hashes = block.transactions.hashes().collect::<Vec<_>>();
    assert_eq!(hashes.len(), 1);
    let accepted = hashes[0];
    assert!(provider.get_transaction_receipt(accepted).await.unwrap().is_none());
    assert_eq!(provider.get_transaction_count(sender).await.unwrap(), 0);
    receipt_requests.lock().unwrap().clear();

    cmd.forge_fuse().arg("script").arg(&script).args([
        "--tc",
        "DelegatedResume",
        "--rpc-url",
        &rpc,
        "--sender",
        &sender.to_string(),
        "--unlocked",
        "--resume",
        "--resume-attempt",
        &attempt,
        "--resume-tx-hash",
        &accepted.to_string(),
    ]);
    let mut child = KillOnDrop::spawn(cmd.cmd());
    let snapshot =
        prj.root().join("cache/DelegatedResume.s.sol/31337/run-latest.json.recovery.json");
    let accepted_json = serde_json::to_value(accepted).unwrap();
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if let Ok(recovery) = foundry_common::fs::read_json_file::<Value>(&snapshot)
                && recovery["deployments"][0]["attempts"][0]["kind"]["status"]
                    == serde_json::json!({ "status": "pending", "hash": accepted_json })
                && !snapshot.with_extension("pending").exists()
                && !receipt_requests.lock().unwrap().is_empty()
            {
                break;
            }
            assert!(child.is_running(), "forge exited before checkpointing the resolved hash");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("forge did not checkpoint the resolved hash and start waiting for its receipt");
    assert!(child.is_running(), "forge exited before it could be interrupted");
    drop(child.kill_and_wait());
    assert_eq!(submissions.lock().unwrap().len(), 1);
    assert!(provider.get_transaction_receipt(accepted).await.unwrap().is_none());

    api.mine_one().await.unwrap();
    // The attempt is already resolved; no resolution flags are needed on the next invocation.
    cmd.forge_fuse().arg("script").arg(&script).args([
        "--tc",
        "DelegatedResume",
        "--rpc-url",
        &rpc,
        "--sender",
        &sender.to_string(),
        "--unlocked",
        "--resume",
    ]);
    cmd.assert_success();

    assert_eq!(submissions.lock().unwrap().len(), 1);
    let sequence: Value = foundry_common::fs::read_json_file(
        &prj.root().join("broadcast/DelegatedResume.s.sol/31337/run-latest.json"),
    )
    .unwrap();
    assert!(sequence["pending"].as_array().unwrap().is_empty());
    let receipts = sequence["receipts"].as_array().unwrap();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0]["transactionHash"], accepted_json);
    assert_eq!(receipts[0]["status"], "0x1");
    let address = sequence["transactions"][0]["contractAddress"].as_str().unwrap();
    assert!(!provider.get_code_at(address.parse().unwrap()).await.unwrap().is_empty());
    assert_eq!(provider.get_transaction_count(sender).await.unwrap(), 1);
}

// A delegated submission that never reached the node is retried once after the operator
// explicitly allows it.
#[forgetest_init]
async fn resume_retries_unsubmitted_delegated_outcome(prj: _, cmd: _) {
    let script = prj.add_script("DelegatedResume.s.sol", DELEGATED_RESUME_SCRIPT);
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let (rpc, submissions, reached, release) = spawn_rpc_proxy_blocking_first_submission(
        handle.http_endpoint(),
        "eth_sendTransaction",
        false,
    )
    .await;
    let sender = handle.dev_accounts().next().unwrap();
    let provider = handle.http_provider();

    let attempt =
        interrupt_delegated_submission(&prj, &mut cmd, &script, &rpc, sender, &reached, &release)
            .await;
    assert_eq!(provider.get_transaction_count(sender).await.unwrap(), 0);

    cmd.forge_fuse().arg("script").arg(&script).args([
        "--tc",
        "DelegatedResume",
        "--rpc-url",
        &rpc,
        "--sender",
        &sender.to_string(),
        "--unlocked",
        "--resume",
        "--resume-attempt",
        &attempt,
        "--resume-retry",
    ]);
    cmd.assert_success();

    assert_eq!(submissions.lock().unwrap().len(), 2);
    let sequence: Value = foundry_common::fs::read_json_file(
        &prj.root().join("broadcast/DelegatedResume.s.sol/31337/run-latest.json"),
    )
    .unwrap();
    assert!(sequence["pending"].as_array().unwrap().is_empty());
    let receipts = sequence["receipts"].as_array().unwrap();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0]["status"], "0x1");
    let address = sequence["transactions"][0]["contractAddress"].as_str().unwrap();
    assert!(!provider.get_code_at(address.parse().unwrap()).await.unwrap().is_empty());
    assert_eq!(provider.get_transaction_count(sender).await.unwrap(), 1);
}

async fn prepare_manual_gas_limit(
    prj: &TestProject,
    cmd: &mut TestCommand,
    unlocked: bool,
) -> anvil::NodeHandle {
    let deploy_script = prj.add_source(
        "Foo",
        r#"
import "forge-std/Script.sol";

contract GasWaster {
    function wasteGas(uint256 minGas) public {
        require(gasleft() >= minGas, "Gas left needs to be higher");
    }
}
contract DeployScript is Script {
    function run() external {
        vm.startBroadcast();
        GasWaster gasWaster = new GasWaster();
        gasWaster.wasteGas{gas: 500000}(200000);
    }
}
   "#,
    );

    let deploy_contract = deploy_script.display().to_string() + ":DeployScript";

    let node_config = NodeConfig::test().with_eth_rpc_url(Some(rpc::next_http_archive_rpc_url()));
    let (_api, handle) = spawn(node_config).await;
    let dev = handle.dev_accounts().next().unwrap();
    cmd.set_current_dir(prj.root());

    cmd.args([
        "script",
        &deploy_contract,
        "--root",
        prj.root().to_str().unwrap(),
        "--fork-url",
        &handle.http_endpoint(),
        "-vvvvv",
        "--slow",
        "--broadcast",
    ]);
    if unlocked {
        cmd.args(["--unlocked", "--sender", &dev.to_string(), "--ignored-error-codes=2018"]);
    } else {
        cmd.args([
            "--private-key",
            "ac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        ]);
    }
    handle
}

fn latest_broadcast_path(root: &Path) -> PathBuf {
    foundry_common::fs::json_files(&root.join("broadcast"))
        .find(|path| {
            path.ends_with("run-latest.json") && !path.to_string_lossy().contains("dry-run")
        })
        .expect("no latest broadcast artifact")
}

// `vm.attachBlob` transactions are simulated with their blob hashes and broadcast with a blob fee.
#[forgetest]
async fn can_broadcast_attached_blob(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let sender = handle.dev_accounts().next().unwrap();

    prj.add_script(
        "AttachBlob.s.sol",
        r#"
interface Vm {
    function startBroadcast() external;
    function stopBroadcast() external;
    function attachBlob(bytes calldata blob) external;
}

contract BlobProbe {
    bytes32 public observed;

    event Observed(bytes32 hash);

    function record() external {
        bytes32 hash;
        assembly {
            hash := blobhash(0)
        }
        observed = hash;
        emit Observed(hash);
    }
}

contract AttachBlobScript {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function run() external {
        vm.startBroadcast();
        BlobProbe probe = new BlobProbe();
        vm.attachBlob(abi.encode("blob"));
        probe.record();
        vm.stopBroadcast();
    }
}
"#,
    );

    cmd.args([
        "script",
        "AttachBlobScript",
        "--rpc-url",
        &handle.http_endpoint(),
        "--private-key",
        "ac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--broadcast",
        "-vvvv",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
...
Simulated On-chain Traces:
...
    ├─ emit Observed(hash: 0x0185c370ea4989f6959ae08350fe8f02bc3d6f43a8001b641fa89d4200649a2c)
...
ONCHAIN EXECUTION COMPLETE & SUCCESSFUL.
...
"#]]);

    let observed =
        handle.http_provider().get_storage_at(sender.create(0), U256::ZERO).await.unwrap();
    assert_eq!(
        B256::from(observed),
        b256!("0x0185c370ea4989f6959ae08350fe8f02bc3d6f43a8001b641fa89d4200649a2c")
    );
}

// Script gas limits must be simulated under a chain hardfork that is ahead of `evm_version`, since
// Amsterdam (EIP-8037) charges far more gas per deployed code byte than Osaka.
#[forgetest_init]
async fn script_broadcast_simulates_chain_hardfork_ahead_of_evm_version(prj: _, cmd: _) {
    write_large_runtime_deploy_script(&prj, 10_000);
    let (_api, handle) =
        spawn(NodeConfig::test().with_hardfork(Some(EthereumHardfork::Amsterdam.into()))).await;

    cmd.args([
        "script",
        "DeployLarge",
        "--rpc-url",
        &handle.http_endpoint(),
        "--private-key",
        "ac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--broadcast",
        "--non-interactive",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
...
ONCHAIN EXECUTION COMPLETE & SUCCESSFUL.
...
"#]]);
}

// Under EIP-8037 a transaction gets at most 2^24 regular gas, the EIP-7825 cap, whatever its gas
// limit, so a deployment that needs more fails in the simulation instead of on chain. `Burner`
// reverts unless it gets more.
#[forgetest_init]
async fn script_simulation_keeps_regular_gas_cap(prj: _, cmd: _) {
    prj.add_script(
        "DeployBurner.s.sol",
        r#"
import "forge-std/Script.sol";

contract Burner {
    constructor() {
        require(gasleft() > 1 << 24);
    }
}

contract DeployBurner is Script {
    function run() external {
        vm.broadcast();
        new Burner();
    }
}
"#,
    );
    let (_api, handle) =
        spawn(NodeConfig::test().with_hardfork(Some(EthereumHardfork::Amsterdam.into()))).await;

    cmd.args([
        "script",
        "DeployBurner",
        "--rpc-url",
        &handle.http_endpoint(),
        "--private-key",
        "ac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--broadcast",
        "--non-interactive",
    ])
    .assert_failure()
    .stderr_eq(str![[r#"
...
Error: Simulated execution failed.

"#]]);
    let sender = handle.dev_accounts().next().unwrap();
    assert_eq!(handle.http_provider().get_transaction_count(sender).await.unwrap(), 0);
}

// A broadcast lists the contracts it created, named by their `vm.label`, and records the labels in
// the run file.
#[forgetest_init]
async fn broadcast_lists_deployed_contracts_with_labels(prj: _, cmd: _) {
    let script = prj.add_source(
        "DeployPools.s.sol",
        r#"
import "forge-std/Script.sol";

contract Pool {}
contract Router {}

contract DeployPools is Script {
    function run() external {
        vm.startBroadcast();
        Pool usdc = new Pool();
        Pool weth = new Pool();
        new Router();
        vm.stopBroadcast();
        vm.label(address(usdc), "UsdcPool");
        vm.label(address(weth), "WethPool");
    }
}"#,
    );
    cmd.set_current_dir(prj.root());
    let summary = str![[r#"

Deployed contracts (chain 31337):
  UsdcPool  Pool    0x5FbDB2315678afecb367f032d93F642f64180aa3
  WethPool  Pool    0xe7f1725E7734CE288F8367e1Bb143E90bb3F0512
  -         Router  0x9fE46736679d2D9a65F0992F2272dE9f3c7fa6e0

"#]];
    let target = format!("{}:DeployPools", script.display());
    for skip_simulation in [false, true] {
        let (_api, handle) = spawn(NodeConfig::test()).await;
        let rpc = handle.http_endpoint();
        let args = [
            "script",
            &target,
            "--root",
            prj.root().to_str().unwrap(),
            "--rpc-url",
            &rpc,
            "--broadcast",
            "--private-key",
            "ac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        ];
        cmd.forge_fuse().args(args);
        if skip_simulation {
            cmd.arg("--skip-simulation");
        }
        cmd.assert_success().stderr_eq(summary.clone());

        let mut run: Value = foundry_common::fs::read_json_file(
            &prj.root().join("broadcast/DeployPools.s.sol/31337/run-latest.json"),
        )
        .unwrap();
        // Snapshot the label keys themselves so an absent label cannot pass as null or "-".
        let transactions = run["transactions"].as_array_mut().unwrap();
        for transaction in &mut *transactions {
            transaction
                .as_object_mut()
                .unwrap()
                .retain(|key, _| matches!(key.as_str(), "contractName" | "label"));
        }
        assert_data_eq!(
            serde_json::to_string(transactions).unwrap().is_json(),
            str![[r#"
[
  { "contractName": "Pool", "label": "UsdcPool" },
  { "contractName": "Pool", "label": "WethPool" },
  { "contractName": "Router" }
]
"#]]
            .is_json(),
        );

        cmd.forge_fuse().args(args).arg("--resume").assert_success().stderr_eq(summary.clone());
        for flag in ["--json", "--quiet"] {
            cmd.forge_fuse()
                .args(args)
                .args(["--resume", flag])
                .assert_success()
                .stderr_eq(str![""]);
        }
    }

    // Labels tell apart the two `Pool` deployments of the latest run.
    prj.add_test(
        "DeploymentByLabel.t.sol",
        r#"
import "forge-std/Test.sol";

interface LabelVm {
    function _expectCheatcodeRevert(bytes calldata revertData) external;
    function getDeployment(string calldata contractName, uint64 chainId) external view returns (address);
    function getDeploymentByLabel(string calldata label) external view returns (address);
    function getDeploymentByLabel(string calldata label, uint64 chainId) external view returns (address);
}

contract DeploymentByLabelTest is Test {
    LabelVm constant labels = LabelVm(address(vm));

    function test_getDeploymentByLabel() public {
        assertEq(labels.getDeploymentByLabel("UsdcPool"), 0x5FbDB2315678afecb367f032d93F642f64180aa3);
        assertEq(labels.getDeploymentByLabel("WethPool", 31337), 0xe7f1725E7734CE288F8367e1Bb143E90bb3F0512);
        assertEq(labels.getDeployment("Pool", 31337), 0xe7f1725E7734CE288F8367e1Bb143E90bb3F0512);
        labels._expectCheatcodeRevert(
            bytes('no deployment labeled "Pool" on chain 31337; use getDeployment for contract names')
        );
        labels.getDeploymentByLabel("Pool");
    }
}
"#,
    );
    cmd.forge_fuse().args(["test", "--mc", "DeploymentByLabelTest"]).assert_success();
}

// One key deploys to the same address on two chains, and each chain's run records the label set
// on that chain, even through another URL for it. Addresses without a label on their chain keep
// the script's last label, including configured ones.
#[forgetest_init]
async fn multichain_fork_broadcast_records_labels_per_chain(prj: _, cmd: _) {
    prj.add_script(
        "DeployPerChain.s.sol",
        r#"
import "forge-std/Script.sol";

contract Pool {}

contract DeployPerChain is Script {
    uint256 constant KEY = 0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80;

    function run() external {
        // Set before any fork is active, so it applies to every chain.
        address shared = vm.computeCreateAddress(vm.addr(KEY), 1);
        vm.label(shared, "Shared");

        vm.createSelectFork(vm.envString("CHAIN_A"));
        vm.startBroadcast(KEY);
        Pool onA = new Pool();
        require(address(new Pool()) == shared);
        new Pool();
        vm.stopBroadcast();
        // A simulated chain ID does not move the label off the RPC's chain.
        vm.label(address(onA), "Initial");
        vm.chainId(12345);
        vm.label(address(onA), "OnA");

        vm.createSelectFork(vm.envString("CHAIN_B"));
        vm.startBroadcast(KEY);
        Pool onB = new Pool();
        require(address(new Pool()) == shared);
        vm.stopBroadcast();
        vm.createSelectFork(vm.envString("CHAIN_B_ALIAS"));
        vm.label(address(onB), "OnB");
        require(address(onA) == address(onB));
    }
}
"#,
    );
    prj.update_config(|config| {
        config
            .tracing
            .labels
            .insert(address!("0x9fE46736679d2D9a65F0992F2272dE9f3c7fa6e0"), "Configured".into());
    });
    let (_api_a, chain_a) = spawn(NodeConfig::test().with_chain_id(Some(1001u64))).await;
    let (_api_b, chain_b) = spawn(NodeConfig::test().with_chain_id(Some(1002u64))).await;
    cmd.env("CHAIN_A", chain_a.http_endpoint());
    cmd.env("CHAIN_B", chain_b.http_endpoint());
    cmd.env("CHAIN_B_ALIAS", chain_b.http_endpoint().replace("127.0.0.1", "localhost"));
    cmd.args(["script", "DeployPerChain", "--broadcast"]).assert_success();

    let run: Value = foundry_common::fs::read_json_file(
        &prj.root().join("broadcast/multi/DeployPerChain.s.sol-latest/run.json"),
    )
    .unwrap();
    let labels = run["deployments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|deployment| {
            let labels = deployment["transactions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tx| tx["label"].clone())
                .collect::<Vec<_>>();
            (deployment["chain"].clone(), labels)
        })
        .collect::<Vec<_>>();
    assert_data_eq!(
        serde_json::to_string(&labels).unwrap().is_json(),
        str![[r#"
[
  [1001, ["OnA", "Shared", "Configured"]],
  [1002, ["OnB", "Shared"]]
]
"#]]
        .is_json(),
    );
}

// A local proxy cannot grant forked code cheatcode access, and a rejected call must not interrupt
// the script's intended broadcast.
#[forgetest]
async fn fork_script_rejects_delegated_cheatcodes_before_broadcast(prj: _, cmd: _) {
    prj.add_script(
        "AccessBoundary.s.sol",
        r#"
interface Vm {
    function startBroadcast() external;
    function stopBroadcast() external;
}

contract UnintendedDeployment {
    uint256 public value = 99;
}

contract RemoteBroadcaster {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function broadcastDeployment() external {
        vm.startBroadcast();
        new UnintendedDeployment();
        vm.stopBroadcast();
    }
}

contract LocalProxy {
    function probe(address target) external returns (bool, bytes memory) {
        return target.delegatecall(abi.encodeCall(RemoteBroadcaster.broadcastDeployment, ()));
    }
}

contract IntendedDeployment {
    uint256 public value = 42;
}

contract AccessBoundaryScript {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
    address constant TARGET = address(0x1234);

    function run() external {
        LocalProxy proxy = new LocalProxy();
        (bool success, bytes memory output) = proxy.probe(TARGET);
        require(!success, "delegated code unexpectedly authorized");
        bytes memory expected = abi.encodeWithSignature(
            "CheatcodeError(string)",
            "cheatcodes are not enabled for 0x0000000000000000000000000000000000001234; see `vm.allowCheatcodes(address)`"
        );
        require(keccak256(output) == keccak256(expected), "unexpected authorization error");

        vm.startBroadcast();
        new IntendedDeployment();
        vm.stopBroadcast();
    }
}
"#,
    );

    let output = cmd
        .args(["inspect", "script/AccessBoundary.s.sol:RemoteBroadcaster", "deployedBytecode"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let code = output.trim().parse::<Bytes>().unwrap();

    let (api, handle) = spawn(NodeConfig::test()).await;
    api.anvil_set_code(address!("0000000000000000000000000000000000001234"), code).await.unwrap();
    let sender = handle.dev_accounts().next().unwrap();
    cmd.forge_fuse().args([
        "script",
        "AccessBoundaryScript",
        "--rpc-url",
        &handle.http_endpoint(),
        "--sender",
        &sender.to_string(),
        "--unlocked",
    ]);
    cmd.assert_success().stdout_eq(str![[r#"
...
Script ran successfully.
...
"#]]);

    let sequence = latest_dry_run_sequence(prj.root());
    assert_eq!(sequence.transactions.len(), 1);
    assert!(sequence.receipts.is_empty());
}

/// `forge script` broadcasts as a 2-of-3 Tempo configurable account whose owners are among the
/// wallets: it deploys a contract and calls it, each transaction signed with a `0x05` signature
/// and estimated exactly.
#[forgetest_init]
async fn tempo_t14_script_broadcasts_as_configurable_account(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    let script = prj.add_script(
        "CaDeploy.s.sol",
        r#"
import {Script} from "forge-std/Script.sol";
import {Counter} from "../src/Counter.sol";

contract CaDeployScript is Script {
    function run() external {
        vm.startBroadcast();
        Counter counter = new Counter();
        counter.increment();
        vm.stopBroadcast();
    }
}
"#,
    );
    let (api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T14.into()))).await;
    let rpc = handle.http_endpoint();
    let provider = handle.http_provider();
    let (account, config, keys) = crate::utils::tempo_two_of_three_account();
    api.anvil_deal_tip20(
        account,
        foundry_common::tempo::ALPHA_USD_ADDRESS,
        U256::from(1_000_000_000_000u64),
    )
    .await
    .unwrap();
    let account_arg = account.to_string();
    let fee_token = foundry_common::tempo::ALPHA_USD_ADDRESS.to_string();
    let common = [
        "--rpc-url",
        rpc.as_str(),
        "--sender",
        &account_arg,
        "--broadcast",
        "--network",
        "tempo",
        "--tempo.fee-token",
        &fee_token,
        "--tempo.config",
        &config,
        // The estimate itself must match the gas used.
        "--gas-estimate-multiplier",
        "100",
    ];

    cmd.forge_fuse().arg("script").arg(&script).args(common).args([
        "--private-keys",
        &keys[2],
        "--private-keys",
        &keys[0],
    ]);
    cmd.assert_success();
    assert_eq!(provider.get_transaction_count(account).await.unwrap(), 2);

    let sequence: Value =
        foundry_common::fs::read_json_file(&latest_broadcast_path(prj.root())).unwrap();
    let receipts = sequence["receipts"].as_array().unwrap();
    assert_eq!(receipts.len(), 2);
    let deployed = sequence["transactions"][0]["contractAddress"].as_str().unwrap();
    let deployed = deployed.parse::<Address>().unwrap();
    for receipt in receipts {
        assert_eq!(receipt["status"], "0x1", "{receipt}");
        assert_eq!(receipt["from"].as_str().unwrap().parse::<Address>().unwrap(), account);
        let hash = receipt["transactionHash"].as_str().unwrap().parse::<B256>().unwrap();
        let raw = provider
            .raw_request::<_, Bytes>("eth_getRawTransactionByHash".into(), (hash,))
            .await
            .unwrap();
        let TempoTxEnvelope::AA(signed) = TempoTxEnvelope::decode_2718_exact(&raw).unwrap() else {
            panic!("expected a Tempo transaction");
        };
        let signature = signed.signature().as_configurable_account().expect("a 0x05 signature");
        assert_eq!(signature.signatures().len(), 2);
        let gas_used =
            u64::from_str_radix(receipt["gasUsed"].as_str().unwrap().trim_start_matches("0x"), 16)
                .unwrap();
        assert_eq!(signed.tx().gas_limit, gas_used);
    }
    // `Counter.number()` is one after the increment.
    let number = provider
        .raw_request::<_, Bytes>(
            "eth_call".into(),
            (serde_json::json!({ "to": deployed, "data": "0x8381f58a" }),),
        )
        .await
        .unwrap();
    assert_eq!(U256::from_be_slice(&number), U256::from(1));

    // `--tempo.configurable-account` makes the account the sender of a bare
    // `vm.startBroadcast()`, also when a single owner key would otherwise be the sender, and
    // conflicts with another `--sender`.
    let owner = format!("private-key://{}", keys[0]);
    let explicit = [
        "--rpc-url",
        rpc.as_str(),
        "--broadcast",
        "--network",
        "tempo",
        "--tempo.fee-token",
        &fee_token,
        "--tempo.config",
        &config,
        "--tempo.configurable-account",
        &account_arg,
        "--private-key",
        &keys[2],
        "--tempo.owner",
        &owner,
    ];
    let high = keys[2].parse::<PrivateKeySigner>().unwrap().address();
    let high_arg = high.to_string();
    cmd.forge_fuse().arg("script").arg(&script).args(explicit).args(["--sender", &high_arg]);
    cmd.assert_failure().stderr_eq(format!(
        "...\nError: --sender {high} conflicts with --tempo.configurable-account {account}\n"
    ));
    cmd.forge_fuse().arg("script").arg(&script).args(explicit);
    cmd.assert_success();
    assert_eq!(provider.get_transaction_count(account).await.unwrap(), 4);
    assert_eq!(provider.get_transaction_count(high).await.unwrap(), 0);
}

/// `--resume` publishes the saved transactions of a configurable account sender with its owner
/// keys, without running the script again: here a second run would fail in `setUp`.
#[forgetest_init]
async fn tempo_t14_script_resumes_configurable_account_without_rerun(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    let script = prj.add_script(
        "CaResume.s.sol",
        r#"
import {Script} from "forge-std/Script.sol";
import {Counter} from "../src/Counter.sol";

contract CaResumeScript is Script {
    function setUp() public {
        require(vm.envOr("CA_RESUME_GO", false), "the script ran again");
    }

    function run() external {
        vm.startBroadcast();
        new Counter();
        vm.stopBroadcast();
    }
}
"#,
    );
    let (api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T14.into()))).await;
    let rpc = handle.http_endpoint();
    let provider = handle.http_provider();
    let (account, config, keys) = crate::utils::tempo_two_of_three_account();
    let fee_token = foundry_common::tempo::ALPHA_USD_ADDRESS;
    api.anvil_deal_tip20(account, fee_token, U256::from(1_000_000_000_000u64)).await.unwrap();
    let (account_arg, fee_token) = (account.to_string(), fee_token.to_string());
    // One owner is a wallet and the other a `--tempo.owner`, both of which broadcast signs with.
    let owner = format!("private-key://{}", keys[1]);
    let common = [
        "--rpc-url",
        rpc.as_str(),
        "--sender",
        &account_arg,
        "--network",
        "tempo",
        "--tempo.fee-token",
        &fee_token,
        "--tempo.config",
        &config,
        "--private-keys",
        &keys[0],
        "--tempo.owner",
        &owner,
    ];

    // Simulate only, which saves the transactions for `--resume`.
    cmd.forge_fuse().arg("script").arg(&script).args(common);
    cmd.env("CA_RESUME_GO", "true");
    cmd.assert_success();
    assert_eq!(provider.get_transaction_count(account).await.unwrap(), 0);

    cmd.forge_fuse().arg("script").arg(&script).args(common).arg("--resume");
    cmd.assert_success().stderr_eq(str![[r#"
Paying gas in AlphaUSD (0x20C0000000000000000000000000000000000001)

Deployed contracts (chain 31337):
  Counter  0xaE5D79A5D89Cd34393D7c27e598D89C2E3662769

"#]]);
    assert_eq!(provider.get_transaction_count(account).await.unwrap(), 1);
}

/// An owner that resumes the saved transactions of a configurable account with its own key, as a
/// `--tempo.owner` or a wallet, approves them with it, instead of signing each digest and passing
/// it with `--tempo.owner-signature`.
#[forgetest_init]
async fn tempo_t14_script_resume_approves_with_local_owner_keys(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    let script = prj.add_script(
        "CaLocalOwner.s.sol",
        r#"
import {Script} from "forge-std/Script.sol";
import {Counter} from "../src/Counter.sol";

contract CaLocalOwnerScript is Script {
    function run() external {
        vm.startBroadcast();
        new Counter();
        vm.stopBroadcast();
    }
}
"#,
    );
    let (api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T14.into()))).await;
    let rpc = handle.http_endpoint();
    let provider = handle.http_provider();
    let (account, config, keys) = crate::utils::tempo_two_of_three_account();
    let fee_token = foundry_common::tempo::ALPHA_USD_ADDRESS;
    api.anvil_deal_tip20(account, fee_token, U256::from(1_000_000_000_000u64)).await.unwrap();
    let (account_arg, fee_token) = (account.to_string(), fee_token.to_string());
    let owner = format!("private-key://{}", keys[1]);
    for (nonce, local_owner) in
        [["--tempo.owner", owner.as_str()], ["--private-key", &keys[1]]].into_iter().enumerate()
    {
        // One local owner does not reach the threshold, so the transaction is saved.
        cmd.forge_fuse().arg("script").arg(&script).args([
            "--rpc-url",
            rpc.as_str(),
            "--sender",
            &account_arg,
            "--broadcast",
            "--network",
            "tempo",
            "--tempo.fee-token",
            &fee_token,
            "--tempo.config",
            &config,
            "--private-key",
            &keys[0],
        ]);
        cmd.assert_success();
        assert_eq!(provider.get_transaction_count(account).await.unwrap(), nonce as u64);

        // The second owner resumes on its own machine with its key.
        cmd.forge_fuse().arg("script").arg(&script).args([
            "--rpc-url",
            rpc.as_str(),
            "--resume",
            "--network",
            "tempo",
        ]);
        cmd.args(local_owner).assert_success();
        assert_eq!(provider.get_transaction_count(account).await.unwrap(), nonce as u64 + 1);
    }

    // Signatures that complete the approvals are applied before the local owner keys, which are
    // not opened then: here `--tempo.owner` names an unset environment variable.
    cmd.forge_fuse().arg("script").arg(&script).args([
        "--rpc-url",
        rpc.as_str(),
        "--sender",
        &account_arg,
        "--broadcast",
        "--network",
        "tempo",
        "--tempo.fee-token",
        &fee_token,
        "--tempo.config",
        &config,
        "--private-key",
        &keys[0],
    ]);
    cmd.assert_success();
    let sequence: Value =
        foundry_common::fs::read_json_file(&latest_broadcast_path(prj.root())).unwrap();
    let digest = sequence["awaiting_owners"][0]["digest"].as_str().unwrap().to_string();
    let approval = cmd
        .cast_fuse()
        .args(["wallet", "sign", "--no-hash", &digest, "--private-key", &keys[1]])
        .assert_success()
        .get_output()
        .stdout_lossy()
        .trim()
        .to_string();
    cmd.forge_fuse().arg("script").arg(&script).args([
        "--rpc-url",
        rpc.as_str(),
        "--resume",
        "--network",
        "tempo",
        "--tempo.owner-signature",
        &approval,
        "--tempo.owner",
        "env://CA_UNSET_OWNER_KEY",
    ]);
    cmd.assert_success();
    assert_eq!(provider.get_transaction_count(account).await.unwrap(), 3);
}

/// `--resume` runs the script again when the owner keys that the wallet options provide do not
/// reach a configurable account's threshold, so that the script can provide the others, here with
/// `vm.rememberKey`.
#[forgetest_init]
async fn tempo_t14_script_resume_reruns_for_remembered_owner(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    let script = prj.add_script(
        "CaRemember.s.sol",
        r#"
import {Script} from "forge-std/Script.sol";
import {Counter} from "../src/Counter.sol";

contract CaRememberScript is Script {
    function run() external {
        vm.rememberKey(vm.envUint("CA_OWNER_KEY"));
        vm.startBroadcast();
        new Counter();
        vm.stopBroadcast();
    }
}
"#,
    );
    let (api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T14.into()))).await;
    let rpc = handle.http_endpoint();
    let provider = handle.http_provider();
    let (account, config, keys) = crate::utils::tempo_two_of_three_account();
    let fee_token = foundry_common::tempo::ALPHA_USD_ADDRESS;
    api.anvil_deal_tip20(account, fee_token, U256::from(1_000_000_000_000u64)).await.unwrap();
    let (account_arg, fee_token) = (account.to_string(), fee_token.to_string());
    let common = [
        "--rpc-url",
        rpc.as_str(),
        "--sender",
        &account_arg,
        "--network",
        "tempo",
        "--tempo.fee-token",
        &fee_token,
        "--tempo.config",
        &config,
        "--private-key",
        &keys[0],
    ];

    cmd.forge_fuse().arg("script").arg(&script).args(common);
    cmd.env("CA_OWNER_KEY", &keys[1]);
    cmd.assert_success();
    cmd.forge_fuse().arg("script").arg(&script).args(common).arg("--resume");
    cmd.env("CA_OWNER_KEY", &keys[1]);
    cmd.assert_success();
    assert_eq!(provider.get_transaction_count(account).await.unwrap(), 1);
}

/// On T14, `forge script` with a keystore that `cast wallet new` linked to a configurable account
/// broadcasts from the account while `vm.sign` signs with the key, and `--sender` with the key
/// broadcasts from the key.
#[forgetest_init]
async fn tempo_t14_script_broadcasts_from_linked_keystore(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    let script = prj.add_script(
        "LinkedDeploy.s.sol",
        r#"
import {Script} from "forge-std/Script.sol";
import {Counter} from "../src/Counter.sol";

contract LinkedDeployScript is Script {
    function run() external {
        // The keystore's key still signs messages for the script.
        bytes32 digest = keccak256("linked");
        (uint8 v, bytes32 r, bytes32 s) = vm.sign(digest);
        require(ecrecover(digest, v, r, s) == 0xeC554aeAFE75601AaAb43Bd4621A22284dB566C2);
        vm.startBroadcast();
        new Counter();
        vm.stopBroadcast();
    }
}
"#,
    );
    let (api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T14.into()))).await;
    let rpc = handle.http_endpoint();
    let provider = handle.http_provider();
    let (keystore, account, owner) = crate::utils::tempo_linked_keystore(prj.root());
    let fee_token = foundry_common::tempo::ALPHA_USD_ADDRESS;
    for address in [account, owner] {
        api.anvil_deal_tip20(address, fee_token, U256::from(1_000_000_000_000u64)).await.unwrap();
    }
    let owner_arg = owner.to_string();
    for (extra, sender) in [(&[][..], account), (&["--sender", owner_arg.as_str()][..], owner)] {
        cmd.forge_fuse().arg("script").arg(&script).args(["--rpc-url", &rpc, "--broadcast"]);
        cmd.args(["--network", "tempo", "--tempo.fee-token", &fee_token.to_string()]);
        cmd.args(["--keystore", keystore.to_str().unwrap(), "--password", "keystorepassword"]);
        cmd.args(extra).assert_success();
        let block = provider.get_block_number().await.unwrap();
        let receipt = provider.get_block_receipts(block.into()).await.unwrap().unwrap();
        let receipt = receipt.last().unwrap();
        assert!(receipt.status());
        assert_eq!(receipt.from(), sender);
    }
}

/// A script that broadcasts from an upgraded EOA signs with its owners, also when the EOA's
/// retired root key is among the wallets or is the account's only owner.
#[forgetest_init]
async fn tempo_t14_script_broadcasts_from_upgraded_eoa(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    let script = prj.add_script(
        "UpgradedDeploy.s.sol",
        r#"
import {Script} from "forge-std/Script.sol";
import {Counter} from "../src/Counter.sol";

contract UpgradedDeployScript is Script {
    function run() external {
        vm.startBroadcast();
        new Counter();
        vm.stopBroadcast();
    }
}
"#,
    );
    let (_api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T14.into()))).await;
    let rpc = handle.http_endpoint();
    let provider = handle.http_provider();
    let root = handle.dev_wallets().nth(3).unwrap();
    let root_key = hex::encode_prefixed(root.to_bytes());
    let (_, _, keys) = crate::utils::tempo_two_of_three_account();
    let owner = keys[0].parse::<alloy_signer_local::PrivateKeySigner>().unwrap().address();
    let fee_token = foundry_common::tempo::ALPHA_USD_ADDRESS.to_string();
    let upgrade = prj.add_script(
        "Upgrade.s.sol",
        r#"
import {Script} from "forge-std/Script.sol";

interface IConfigurableAccount {
    struct ConfigurableAccountOwner {
        address owner;
        uint8 weight;
    }

    function upgradeAccount(uint8 threshold, ConfigurableAccountOwner[] calldata owners) external;
}

contract UpgradeScript is Script {
    function run() external {
        IConfigurableAccount.ConfigurableAccountOwner[] memory owners =
            new IConfigurableAccount.ConfigurableAccountOwner[](1);
        owners[0] = IConfigurableAccount.ConfigurableAccountOwner(vm.envAddress("OWNER"), 1);
        vm.startBroadcast();
        (bool ok,) = address(0xAACC000000000000000000000000000000000000).call(
            abi.encodeCall(IConfigurableAccount.upgradeAccount, (1, owners))
        );
        require(ok, "upgrade failed");
        vm.stopBroadcast();
    }
}
"#,
    );
    // `cast wallet upgrade` makes the EOA's own key its only owner by default.
    let self_owned = handle.dev_wallets().nth(4).unwrap();
    let self_owned_key = hex::encode_prefixed(self_owned.to_bytes());
    for (key, owner) in [(&root_key, owner), (&self_owned_key, self_owned.address())] {
        cmd.forge_fuse().arg("script").arg(&upgrade).args(["--rpc-url", &rpc, "--broadcast"]);
        cmd.args(["--network", "tempo", "--tempo.fee-token", &fee_token]);
        cmd.args(["--private-key", key, "--skip-simulation"]);
        cmd.env("OWNER", owner.to_string());
        cmd.assert_success();
    }

    // The owner key is a wallet, then a `--tempo.owner`, then the self-owned EOA's own key.
    let root_sender = root.address().to_string();
    let owner_arg = format!("private-key://{}", keys[0]);
    for (sender, wallets) in [
        (
            root.address(),
            vec!["--sender", &root_sender, "--private-keys", &root_key, "--private-keys", &keys[0]],
        ),
        (
            root.address(),
            vec![
                "--sender",
                &root_sender,
                "--private-keys",
                &root_key,
                "--tempo.owner",
                &owner_arg,
            ],
        ),
        (self_owned.address(), vec!["--private-key", &self_owned_key]),
    ] {
        cmd.forge_fuse().arg("script").arg(&script).args(["--rpc-url", &rpc, "--broadcast"]);
        cmd.args(["--network", "tempo", "--tempo.fee-token", &fee_token]);
        cmd.args(wallets).assert_success();
        let block = provider.get_block_number().await.unwrap();
        let receipts = provider.get_block_receipts(block.into()).await.unwrap().unwrap();
        let receipt = receipts.last().unwrap();
        assert!(receipt.status());
        assert_eq!(receipt.from(), sender);
        let raw = provider
            .raw_request::<_, Bytes>(
                "eth_getRawTransactionByHash".into(),
                (receipt.transaction_hash(),),
            )
            .await
            .unwrap();
        let TempoTxEnvelope::AA(signed) = TempoTxEnvelope::decode_2718_exact(&raw).unwrap() else {
            panic!("expected a Tempo transaction");
        };
        assert!(signed.signature().as_configurable_account().is_some());
    }

    // An owner key of the upgraded EOA cannot also send on its own in the same script.
    let conflict = prj.add_script(
        "UpgradedConflict.s.sol",
        r#"
import {Script} from "forge-std/Script.sol";
import {Counter} from "../src/Counter.sol";

contract UpgradedConflictScript is Script {
    function run() external {
        vm.broadcast(vm.envAddress("OWNER"));
        new Counter();
        vm.broadcast(vm.envAddress("ROOT"));
        new Counter();
    }
}
"#,
    );
    cmd.forge_fuse().arg("script").arg(&conflict).args(["--rpc-url", &rpc, "--broadcast"]);
    cmd.args(["--network", "tempo", "--tempo.fee-token", &fee_token, "--skip-simulation"]);
    cmd.args(["--private-keys", &root_key, "--private-keys", &keys[0]]);
    cmd.env("OWNER", owner.to_string());
    cmd.env("ROOT", &root_sender);
    cmd.assert_failure().stderr_eq(str![[r#"
Error: 0xeD5970f07eea5A9E7b359D3c5d3F82b34a8F1E15 signs both as a sender and as an owner of a Tempo configurable account in this script, which is not supported; broadcast them in separate scripts

"#]]);

    // `--resume` with only the retired root key loaded runs the script again to collect the
    // owner key it remembers.
    let resume_script = prj.add_script(
        "UpgradedResume.s.sol",
        r#"
import {Script} from "forge-std/Script.sol";
import {Counter} from "../src/Counter.sol";

contract UpgradedResumeScript is Script {
    function run() external {
        vm.rememberKey(vm.envUint("OWNER_KEY"));
        vm.startBroadcast();
        new Counter();
        vm.stopBroadcast();
    }
}
"#,
    );
    let nonce = provider.get_transaction_count(root.address()).await.unwrap();
    for resume in [false, true] {
        cmd.forge_fuse().arg("script").arg(&resume_script).args(["--rpc-url", &rpc]);
        cmd.args(["--network", "tempo", "--tempo.fee-token", &fee_token]);
        cmd.args(["--sender", &root.address().to_string(), "--private-keys", &root_key]);
        if resume {
            cmd.arg("--resume");
        }
        cmd.env("OWNER_KEY", &keys[0]);
        cmd.assert_success();
    }
    assert_eq!(provider.get_transaction_count(root.address()).await.unwrap(), nonce + 1);
}

/// `forge script` with one local owner of a 2-of-3 Tempo configurable account saves the account's
/// transactions with their digests instead of sending them. An owner on another machine signs the
/// digests with `cast wallet sign --no-hash`, and `--resume` sends the transactions in order once
/// each is approved, with the gas limits fixed before signing. Invalid and missing approvals fail
/// before anything is sent, and valid ones are kept across runs.
#[forgetest_init]
async fn tempo_t14_script_resumes_configurable_account_with_offline_owners(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    let script = prj.add_script(
        "CaOffline.s.sol",
        r#"
import {Script} from "forge-std/Script.sol";
import {Counter} from "../src/Counter.sol";

contract CaOfflineScript is Script {
    function run() external {
        vm.startBroadcast();
        Counter counter = new Counter();
        counter.setNumber(41);
        counter.increment();
        vm.stopBroadcast();
    }
}
"#,
    );
    let (api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T14.into()))).await;
    let rpc = handle.http_endpoint();
    let provider = handle.http_provider();
    let (account, config, keys) = crate::utils::tempo_two_of_three_account();
    api.anvil_deal_tip20(
        account,
        foundry_common::tempo::ALPHA_USD_ADDRESS,
        U256::from(1_000_000_000_000u64),
    )
    .await
    .unwrap();
    let account_arg = account.to_string();
    let fee_token = foundry_common::tempo::ALPHA_USD_ADDRESS.to_string();
    let [local_owner, offline_owner, other_owner] = [&keys[0], &keys[1], &keys[2]]
        .map(|key| key.parse::<PrivateKeySigner>().unwrap().address());
    let stranger_key = format!("0x{}", "64".repeat(32));
    let stranger_owner = format!("private-key://{stranger_key}");
    let broadcast = [
        "--rpc-url",
        rpc.as_str(),
        "--sender",
        &account_arg,
        "--broadcast",
        "--network",
        "tempo",
        "--tempo.fee-token",
        &fee_token,
        "--tempo.config",
        &config,
        "--private-key",
        &keys[0],
        "--tempo.owner",
        &stranger_owner,
    ];

    // One local owner does not reach the threshold, so nothing is sent, and the key that is not an
    // owner approves nothing.
    cmd.forge_fuse().arg("script").arg(&script).args(broadcast);
    let stdout = cmd.assert_success().get_output().stdout_lossy();
    assert_eq!(provider.get_transaction_count(account).await.unwrap(), 0);

    let sequence: Value =
        foundry_common::fs::read_json_file(&latest_broadcast_path(prj.root())).unwrap();
    let saved = sequence["awaiting_owners"].as_array().unwrap();
    assert_eq!(saved.len(), 3, "{sequence}");
    let mut digests = Vec::new();
    let mut unsigned_txs = Vec::new();
    for (index, entry) in saved.iter().enumerate() {
        assert_eq!(entry["index"], index);
        assert_eq!(entry["account"].as_str().unwrap().parse::<Address>().unwrap(), account);
        assert_eq!(entry["approvals"].as_array().unwrap().len(), 1, "{entry}");
        // The nonces are fixed in order.
        let unsigned = hex::decode(entry["unsignedTx"].as_str().unwrap()).unwrap();
        let tx =
            foundry_common::tempo::configurable_account::decode_unsigned_tx(&unsigned).unwrap();
        assert_eq!(tx.nonce, index as u64);
        unsigned_txs.push(tx);
        digests.push(entry["digest"].as_str().unwrap().to_string());
    }

    // The transactions awaiting approvals, each with its digest and the owners that approved it,
    // the owners missing from any of them, and how to approve and send them.
    let one = format!("approved by {local_owner} (weight 1 of 2)");
    let two = format!("approved by {local_owner}, {offline_owner} (weight 2 of 2)");
    let awaiting = |approved: [&str; 3], missing: [Address; 2]| {
        let transactions = (0..3)
            .map(|i| {
                format!(
                    "  transaction {i} (nonce {i}, gas limit [..]): digest {}, {}",
                    digests[i], approved[i]
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "==========================\n\nTransactions of the Tempo configurable account \
             {account} on chain 31337 await approvals from its owners, with threshold \
             2:\n{transactions}\n\nOwners of {account} that have not approved every transaction: \
             {} (weight 1), {} (weight 1)\n\nEach owner signs every digest without hashing it \
             again, with `cast wallet sign --no-hash <DIGEST>` and their wallet options \
             (`--p256 --private-key <KEY>` for a raw P-256 owner, `--key-type <TYPE> --private-key \
             <KEY>` for a post-quantum owner), or with a passkey: a WebAuthn assertion whose \
             challenge is the digest, saved as JSON with the credential's public key. Then send \
             the transactions by running the same command with `--resume` instead of \
             `--broadcast`, adding `--tempo.owner-signature <SIGNATURE>` for each approval. An \
             owner can also resume with their own key, given with `--tempo.owner`, \
             `--private-key` or a keystore, which approves the transactions directly. Approvals \
             are kept once given, so they can be collected over several runs.\n",
            missing[0], missing[1]
        )
    };
    let expected = awaiting([one.as_str(), &one, &one], [offline_owner, other_owner]);
    // The report follows the gas estimates, which also end with a separator, and precedes the
    // paths of the saved transactions.
    let report = expected.strip_prefix("==========================\n\n").unwrap();
    assert_data_eq!(stdout, format!("...\n{report}...\n"));

    // The offline owner signs each digest on its own machine.
    let sign = |cmd: &mut TestCommand, digest: &str, key: &str| {
        cmd.cast_fuse()
            .args(["wallet", "sign", "--no-hash", digest, "--private-key", key])
            .assert_success()
            .get_output()
            .stdout_lossy()
            .trim()
            .to_string()
    };
    let approvals =
        digests.iter().map(|digest| sign(&mut cmd, digest, &keys[1])).collect::<Vec<_>>();
    let resume = |cmd: &mut TestCommand, signatures: &[&str]| {
        cmd.forge_fuse().arg("script").arg(&script).args([
            "--rpc-url",
            rpc.as_str(),
            "--resume",
            "--network",
            "tempo",
        ]);
        for signature in signatures {
            cmd.args(["--tempo.owner-signature", signature]);
        }
    };

    // A signature by a key that is not an owner approves nothing, but the owner's approval given
    // with it is kept.
    let stranger = sign(&mut cmd, &digests[0], &stranger_key);
    resume(&mut cmd, &[&approvals[0], &stranger]);
    cmd.assert_failure().stderr_eq(format!(
        "...\nError: --tempo.owner-signature 2 is not an owner's approval of any transaction \
         awaiting owner approvals: it must sign one of their digests with an owner key\n{}",
        awaiting([two.as_str(), &one, &one], [other_owner, offline_owner])
    ));
    assert_eq!(provider.get_transaction_count(account).await.unwrap(), 0);

    // Two of the three transactions are approved: nothing is sent, but the approvals are kept.
    resume(&mut cmd, &[&approvals[0], &approvals[1]]);
    cmd.assert_failure().stderr_eq(format!(
        "...\nError: transactions await more owner approvals, so nothing was sent\n{}",
        awaiting([two.as_str(), &two, &one], [other_owner, offline_owner])
    ));
    assert_eq!(provider.get_transaction_count(account).await.unwrap(), 0);

    // A new broadcast does not replace the approvals collected so far.
    cmd.forge_fuse().arg("script").arg(&script).args(broadcast);
    cmd.assert_failure().stderr_eq(str![[r#"
...
Error: the previous broadcast `[..]` has unfinished operations; finish it with `[..]`, or pass `--start-fresh` to archive it and broadcast anew

"#]]);
    let sequence: Value =
        foundry_common::fs::read_json_file(&latest_broadcast_path(prj.root())).unwrap();
    let counts = sequence["awaiting_owners"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["approvals"].as_array().unwrap().len())
        .collect::<Vec<_>>();
    assert_eq!(counts, [2, 2, 1]);

    // The last approval completes them, and the transactions are sent in order.
    resume(&mut cmd, &[&approvals[2]]);
    cmd.assert_success();
    assert_eq!(provider.get_transaction_count(account).await.unwrap(), 3);

    let sequence: Value =
        foundry_common::fs::read_json_file(&latest_broadcast_path(prj.root())).unwrap();
    let receipts = sequence["receipts"].as_array().unwrap();
    assert_eq!(receipts.len(), 3);
    for (receipt, unsigned) in receipts.iter().zip(unsigned_txs) {
        assert_eq!(receipt["status"], "0x1", "{receipt}");
        assert_eq!(receipt["from"].as_str().unwrap().parse::<Address>().unwrap(), account);
        let hash = receipt["transactionHash"].as_str().unwrap().parse::<B256>().unwrap();
        let raw = provider
            .raw_request::<_, Bytes>("eth_getRawTransactionByHash".into(), (hash,))
            .await
            .unwrap();
        let TempoTxEnvelope::AA(signed) = TempoTxEnvelope::decode_2718_exact(&raw).unwrap() else {
            panic!("expected a Tempo transaction");
        };
        // The owners approved exactly the transaction that was sent.
        assert_eq!(*signed.tx(), unsigned);
        let signature = signed.signature().as_configurable_account().expect("a 0x05 signature");
        assert_eq!(signature.signatures().len(), 2);
    }
}

/// Transactions that owners on other machines approved are only sent in order: once one of them
/// reverts, `--resume` refuses to send the ones after it, as for any other script transaction.
#[forgetest_init]
async fn tempo_t14_script_offline_owner_approvals_stop_at_revert(prj: _, cmd: _) {
    let script = prj.add_script(
        "CaPing.s.sol",
        r#"
import {Script} from "forge-std/Script.sol";

contract CaPingScript is Script {
    function run() external {
        vm.startBroadcast();
        (bool ok,) = address(0xC0FFEE).call("");
        (ok,) = address(0xC0FFEE).call("");
        vm.stopBroadcast();
    }
}
"#,
    );
    let (api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T14.into()))).await;
    let rpc = handle.http_endpoint();
    let provider = handle.http_provider();
    let target = address!("0x0000000000000000000000000000000000C0FFEE");
    // `STOP`, so that every call succeeds.
    api.anvil_set_code(target, bytes!("00")).await.unwrap();
    let (account, config, keys) = crate::utils::tempo_two_of_three_account();
    api.anvil_deal_tip20(
        account,
        foundry_common::tempo::ALPHA_USD_ADDRESS,
        U256::from(1_000_000_000_000u64),
    )
    .await
    .unwrap();
    let fee_token = foundry_common::tempo::ALPHA_USD_ADDRESS.to_string();
    cmd.forge_fuse().arg("script").arg(&script).args([
        "--rpc-url",
        rpc.as_str(),
        "--sender",
        &account.to_string(),
        "--broadcast",
        "--network",
        "tempo",
        "--tempo.fee-token",
        &fee_token,
        "--tempo.config",
        &config,
        "--private-key",
        &keys[0],
    ]);
    cmd.assert_success();
    let sequence: Value =
        foundry_common::fs::read_json_file(&latest_broadcast_path(prj.root())).unwrap();
    let approvals = sequence["awaiting_owners"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            cmd.cast_fuse()
                .args(["wallet", "sign", "--no-hash", entry["digest"].as_str().unwrap()])
                .args(["--private-key", &keys[1]])
                .assert_success()
                .get_output()
                .stdout_lossy()
                .trim()
                .to_string()
        })
        .collect::<Vec<_>>();
    assert_eq!(approvals.len(), 2);

    // The first transaction now reverts.
    api.anvil_set_code(target, bytes!("5f5ffd")).await.unwrap();
    let resume = |cmd: &mut TestCommand| {
        cmd.forge_fuse().arg("script").arg(&script).args([
            "--rpc-url",
            rpc.as_str(),
            "--resume",
            "--network",
            "tempo",
        ]);
    };
    resume(&mut cmd);
    for approval in &approvals {
        cmd.args(["--tempo.owner-signature", approval]);
    }
    cmd.assert_failure();
    assert_eq!(provider.get_transaction_count(account).await.unwrap(), 1);

    resume(&mut cmd);
    cmd.assert_failure().stderr_eq(str![[r#"
...
Error: [..]reverted, so the script would not have sent the operations after it; resume will not send them. Pass `--broadcast --start-fresh` to archive this broadcast and run the script again

"#]]);
    assert_eq!(provider.get_transaction_count(account).await.unwrap(), 1);
}

/// `--broadcast` refuses to save a configurable account's transactions for owners on other
/// machines with the expiring nonce key, whose deadline would pass before they approve. `--resume`
/// checks again transactions that an earlier resume signed but did not send: here a missing
/// wallet stops the first resume, and the later ones fail before sending anything once the
/// transaction's deadline passes and once the account spends its nonce.
#[forgetest_init]
async fn tempo_t14_script_offline_owner_approvals_revalidated_on_resume(prj: _, cmd: _) {
    let script = prj.add_script(
        "CaThenEoa.s.sol",
        r#"
import {Script} from "forge-std/Script.sol";

contract CaThenEoaScript is Script {
    function run() external {
        vm.startBroadcast();
        (bool ok,) = address(0xC0FFEE).call("");
        vm.stopBroadcast();
        vm.startBroadcast(vm.envAddress("CA_EOA"));
        (ok,) = address(0xC0FFEE).call("");
        vm.stopBroadcast();
    }
}
"#,
    );
    let (api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T14.into()))).await;
    let rpc = handle.http_endpoint();
    let provider = handle.http_provider();
    let target = address!("0x0000000000000000000000000000000000C0FFEE");
    api.anvil_set_code(target, bytes!("00")).await.unwrap();
    let (account, config, keys) = crate::utils::tempo_two_of_three_account();
    let eoa_key = format!("0x{}", "65".repeat(32));
    let eoa = eoa_key.parse::<PrivateKeySigner>().unwrap().address();
    for funded in [account, eoa] {
        api.anvil_deal_tip20(
            funded,
            foundry_common::tempo::ALPHA_USD_ADDRESS,
            U256::from(1_000_000_000_000u64),
        )
        .await
        .unwrap();
    }
    let fee_token = foundry_common::tempo::ALPHA_USD_ADDRESS.to_string();
    let account_arg = account.to_string();
    let broadcast = [
        "--rpc-url",
        rpc.as_str(),
        "--sender",
        &account_arg,
        "--broadcast",
        "--network",
        "tempo",
        "--tempo.fee-token",
        &fee_token,
        "--tempo.config",
        &config,
        "--private-keys",
        &keys[0],
        "--private-keys",
        &eoa_key,
    ];

    let expiring_key = format!("{:#x}", U256::MAX);
    for expiring in [
        &["--tempo.expires", "300"][..],
        &["--tempo.nonce-key", &expiring_key, "--tempo.valid-before", "4102444800"],
    ] {
        cmd.forge_fuse().arg("script").arg(&script).args(broadcast).args(expiring);
        cmd.env("CA_EOA", eoa.to_string());
        cmd.assert_failure().stderr_eq(str![[r#"
...
Error: the owners of a Tempo configurable account sender approve its transactions on other machines, so they cannot be sponsored with --tempo.sponsor or use the expiring nonce key (--tempo.expiring-nonce, --tempo.expires or --tempo.nonce-key 0xffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff), whose validity window is too short for them

"#]]);
    }
    assert_eq!(provider.get_transaction_count(account).await.unwrap(), 0);

    // A deadline of another nonce key is kept, and checked when resuming.
    let latest = provider.get_block_by_number("latest".parse().unwrap()).await.unwrap().unwrap();
    let valid_before = latest.header.timestamp + 3600;
    cmd.forge_fuse().arg("script").arg(&script).args(broadcast);
    cmd.args(["--tempo.valid-before", &valid_before.to_string()]);
    cmd.env("CA_EOA", eoa.to_string());
    cmd.assert_success();
    let sequence: Value =
        foundry_common::fs::read_json_file(&latest_broadcast_path(prj.root())).unwrap();
    let digest = sequence["awaiting_owners"][0]["digest"].as_str().unwrap().to_string();
    let approval = cmd
        .cast_fuse()
        .args(["wallet", "sign", "--no-hash", &digest, "--private-key", &keys[1]])
        .assert_success()
        .get_output()
        .stdout_lossy()
        .trim()
        .to_string();

    // The approvals complete the account's transaction, but the EOA has no wallet. Repeating
    // the same command fails the same way, with the approvals kept.
    let first_resume = [
        "--rpc-url",
        rpc.as_str(),
        "--resume",
        "--network",
        "tempo",
        "--tempo.owner-signature",
        &approval,
    ];
    for _ in 0..2 {
        cmd.forge_fuse().arg("script").arg(&script).args(first_resume);
        cmd.env("CA_EOA", eoa.to_string());
        cmd.assert_failure().stderr_eq(format!(
            "Error: No associated wallet for addresses: [{}]. Unlocked wallets: []\n",
            eoa.to_string().to_lowercase()
        ));
    }
    assert_eq!(provider.get_transaction_count(account).await.unwrap(), 0);

    // Once the deadline passes, the same `--resume` with the local owner saves the transaction
    // again for the owners, with a new digest, and sends nothing.
    api.evm_increase_time(U256::from(7200)).await.unwrap();
    api.mine_one().await.unwrap();
    let resume = [
        "--rpc-url",
        rpc.as_str(),
        "--resume",
        "--network",
        "tempo",
        "--private-keys",
        &eoa_key,
        "--private-keys",
        &keys[0],
        "--tempo.config",
        &config,
    ];
    cmd.forge_fuse().arg("script").arg(&script).args(resume);
    cmd.env("CA_EOA", eoa.to_string());
    let output = cmd.assert_success().get_output().clone();
    let sequence: Value =
        foundry_common::fs::read_json_file(&latest_broadcast_path(prj.root())).unwrap();
    let saved = sequence["awaiting_owners"].as_array().unwrap();
    assert_eq!(saved.len(), 1, "{sequence}");
    let new_digest = saved[0]["digest"].as_str().unwrap();
    assert_ne!(new_digest, digest);
    foundry_test_utils::snapbox::assert_data_eq!(
        output.stderr_lossy(),
        format!(
            "Warning: its deadline {valid_before} passed after transaction 0 was saved for the \
             owners of {account}, so their approvals are void; the unsent transactions are saved \
             again for the owners to approve, with new digests, when --resume is given the local \
             owner keys and Tempo options of the original --broadcast\n"
        )
    );
    let local_owner = keys[0].parse::<PrivateKeySigner>().unwrap().address();
    assert_data_eq!(
        output.stdout_lossy(),
        format!(
            "...\n  transaction 0 (nonce 0, gas limit [..]): digest {new_digest}, approved by \
             {local_owner} (weight 1 of 2)\n...\n"
        )
    );
    assert_eq!(provider.get_transaction_count(account).await.unwrap(), 0);
    assert_eq!(provider.get_transaction_count(eoa).await.unwrap(), 0);

    // The account spends the saved nonce elsewhere, so the transaction cannot be sent with its
    // planned nonce, and the saved approvals are kept for the record.
    cmd.cast_fuse()
        .args(["send", &target.to_string(), "--from", &account_arg, "--rpc-url", rpc.as_str()])
        .args(["--private-key", &keys[0], "--tempo.fee-token", &fee_token])
        .args(["--tempo.owner", &format!("private-key://{}", keys[2]), "--tempo.config", &config])
        .assert_success();
    assert_eq!(provider.get_transaction_count(account).await.unwrap(), 1);

    cmd.forge_fuse().arg("script").arg(&script).args(resume);
    cmd.env("CA_EOA", eoa.to_string());
    cmd.assert_failure().stderr_eq(format!(
        "Error: {account} sent nonce 0 after transaction 0 was saved for its owners, so their \
         approvals are void, and the remaining transactions cannot be sent with the nonces the \
         script planned; broadcast the script anew with --start-fresh\n"
    ));
    let sequence: Value =
        foundry_common::fs::read_json_file(&latest_broadcast_path(prj.root())).unwrap();
    assert_eq!(sequence["awaiting_owners"][0]["digest"], new_digest);
    assert_eq!(provider.get_transaction_count(account).await.unwrap(), 1);
    assert_eq!(provider.get_transaction_count(eoa).await.unwrap(), 0);
}

/// When only the configurable account's transactions remain and their approvals are void,
/// `--resume` with the local owner key saves them again approved by it. A deadline that has
/// already passed is refused before anything is saved.
#[forgetest_init]
async fn tempo_t14_script_offline_owner_approvals_saved_again_when_void(prj: _, cmd: _) {
    let script = prj.add_script(
        "CaOnly.s.sol",
        r#"
import {Script} from "forge-std/Script.sol";

contract CaOnlyScript is Script {
    function run() external {
        vm.startBroadcast();
        (bool ok,) = address(0xC0FFEE).call("");
        (ok,) = address(0xC0FFEE).call("");
        vm.stopBroadcast();
    }
}
"#,
    );
    let (api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T14.into()))).await;
    let rpc = handle.http_endpoint();
    let provider = handle.http_provider();
    api.anvil_set_code(address!("0x0000000000000000000000000000000000C0FFEE"), bytes!("00"))
        .await
        .unwrap();
    let (account, config, keys) = crate::utils::tempo_two_of_three_account();
    api.anvil_deal_tip20(
        account,
        foundry_common::tempo::ALPHA_USD_ADDRESS,
        U256::from(1_000_000_000_000u64),
    )
    .await
    .unwrap();
    let local_owner = keys[0].parse::<PrivateKeySigner>().unwrap().address();
    let latest = provider.get_block_by_number("latest".parse().unwrap()).await.unwrap().unwrap();
    let valid_before = (latest.header.timestamp + 3600).to_string();
    let owner_options = [
        "--rpc-url",
        rpc.as_str(),
        "--network",
        "tempo",
        "--tempo.fee-token",
        "0x20C0000000000000000000000000000000000001",
        "--tempo.config",
        &config,
        "--private-key",
        &keys[0],
    ];
    cmd.forge_fuse().arg("script").arg(&script).args(owner_options);
    cmd.args(["--sender", &account.to_string(), "--broadcast", "--tempo.valid-before"]);
    cmd.arg(&valid_before).assert_success();
    let digests = |prj: &TestProject| {
        let sequence: Value =
            foundry_common::fs::read_json_file(&latest_broadcast_path(prj.root())).unwrap();
        sequence["awaiting_owners"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["digest"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    let before = digests(&prj);
    assert_eq!(before.len(), 2);

    // An RPC that fails to read the configuration does not void the approvals.
    let failing = rpc::spawn_rpc_proxy_internal_error_after(rpc.clone(), "eth_call", 0).await;
    cmd.forge_fuse().arg("script").arg(&script).args(["--rpc-url", &failing, "--network"]);
    cmd.args(["tempo", "--resume"]).assert_failure();
    assert_eq!(digests(&prj), before);

    api.evm_increase_time(U256::from(7200)).await.unwrap();
    api.mine_one().await.unwrap();

    // The same `--resume` saves them again, approved by the local owner.
    cmd.forge_fuse().arg("script").arg(&script).args(owner_options).arg("--resume");
    let output = cmd.assert_success().get_output().clone();
    foundry_test_utils::snapbox::assert_data_eq!(
        output.stderr_lossy(),
        format!(
            "Warning: its deadline {valid_before} passed after transaction 0 was saved for the \
             owners of {account}, so their approvals are void; the unsent transactions are saved \
             again for the owners to approve, with new digests, when --resume is given the local \
             owner keys and Tempo options of the original --broadcast\n"
        )
    );
    let after = digests(&prj);
    assert_eq!(after.len(), 2);
    assert!(after.iter().all(|digest| !before.contains(digest)), "{after:?}");
    assert_data_eq!(
        output.stdout_lossy(),
        format!(
            "...\n  transaction 0 (nonce 0, gas limit [..]): digest {}, approved by {local_owner} \
             (weight 1 of 2)\n  transaction 1 (nonce 1, gas limit [..]): digest {}, approved by \
             {local_owner} (weight 1 of 2)\n...\n",
            after[0], after[1]
        )
    );

    // A deadline that has passed is refused before anything is saved.
    cmd.forge_fuse().arg("script").arg(&script).args(owner_options);
    cmd.args(["--sender", &account.to_string(), "--broadcast", "--start-fresh"]);
    cmd.args(["--tempo.valid-before", &valid_before]);
    cmd.assert_failure().stderr_eq(format!(
        "...\nError: transaction 0 would be saved for owners to approve with the deadline \
         {valid_before}, which has passed\n"
    ));
    assert_eq!(provider.get_transaction_count(account).await.unwrap(), 0);
}

/// The gas limits that owners on other machines approve are the least that succeed after the
/// transactions before them: a call that keeps back gas for deeply nested calls needs more gas to
/// start with than it uses, the transactions together may exceed one block's gas limit, and there
/// may be more of them than the blocks a node simulates.
#[forgetest_init]
async fn tempo_t14_script_offline_owner_gas_limits(prj: _, cmd: _) {
    prj.add_source(
        "Deep.sol",
        r#"
contract Deep {
    mapping(uint256 => uint256) public slots;

    function recurse(uint256 depth) external {
        if (depth == 0) {
            for (uint256 i; i < 20; i++) slots[i] = 1;
            return;
        }
        this.recurse(depth - 1);
    }
}
"#,
    );
    let script = prj.add_script(
        "CaGas.s.sol",
        r#"
import {Script} from "forge-std/Script.sol";
import {Deep} from "../src/Deep.sol";

contract CaGasScript is Script {
    function run() external {
        uint256 calls = vm.envUint("CA_CALLS");
        vm.startBroadcast();
        if (calls == 0) {
            new Deep().recurse(100);
        } else {
            for (uint256 i; i < calls; i++) {
                (bool ok,) = address(0xC0FFEE).call("");
                ok;
            }
        }
        vm.stopBroadcast();
    }
}
"#,
    );
    for (calls, block_gas_limit, sent) in [(16, Some(1_000_000), 16), (0, None, 2)] {
        let (api, handle) = spawn(
            NodeConfig::test_tempo()
                .with_hardfork(Some(TempoHardfork::T14.into()))
                .with_gas_limit(block_gas_limit),
        )
        .await;
        let rpc = handle.http_endpoint();
        let provider = handle.http_provider();
        api.anvil_set_code(address!("0x0000000000000000000000000000000000C0FFEE"), bytes!("00"))
            .await
            .unwrap();
        let (account, config, keys) = crate::utils::tempo_two_of_three_account();
        api.anvil_deal_tip20(
            account,
            foundry_common::tempo::ALPHA_USD_ADDRESS,
            U256::from(1_000_000_000_000u64),
        )
        .await
        .unwrap();
        let fee_token = foundry_common::tempo::ALPHA_USD_ADDRESS.to_string();
        cmd.forge_fuse().arg("script").arg(&script).args([
            "--rpc-url",
            rpc.as_str(),
            "--sender",
            &account.to_string(),
            "--broadcast",
            "--start-fresh",
            "--network",
            "tempo",
            "--tempo.fee-token",
            &fee_token,
            "--tempo.config",
            &config,
            "--private-key",
            &keys[0],
        ]);
        cmd.env("CA_CALLS", calls.to_string());
        cmd.assert_success();
        let sequence: Value =
            foundry_common::fs::read_json_file(&latest_broadcast_path(prj.root())).unwrap();
        let approvals = sequence["awaiting_owners"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| {
                cmd.cast_fuse()
                    .args(["wallet", "sign", "--no-hash", entry["digest"].as_str().unwrap()])
                    .args(["--private-key", &keys[1]])
                    .assert_success()
                    .get_output()
                    .stdout_lossy()
                    .trim()
                    .to_string()
            })
            .collect::<Vec<_>>();
        assert_eq!(approvals.len() as u64, sent);
        cmd.forge_fuse().arg("script").arg(&script).args([
            "--rpc-url",
            rpc.as_str(),
            "--resume",
            "--network",
            "tempo",
        ]);
        cmd.env("CA_CALLS", calls.to_string());
        for approval in &approvals {
            cmd.args(["--tempo.owner-signature", approval]);
        }
        cmd.assert_success();
        assert_eq!(provider.get_transaction_count(account).await.unwrap(), sent);
        let sequence: Value =
            foundry_common::fs::read_json_file(&latest_broadcast_path(prj.root())).unwrap();
        let receipts = sequence["receipts"].as_array().unwrap();
        assert_eq!(receipts.len() as u64, sent);
        assert!(receipts.iter().all(|receipt| receipt["status"] == "0x1"), "{sequence}");
    }

    // More operations than a node simulates blocks are saved when they fit in one block.
    let (api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T14.into()))).await;
    api.anvil_set_code(address!("0x0000000000000000000000000000000000C0FFEE"), bytes!("00"))
        .await
        .unwrap();
    let (account, config, keys) = crate::utils::tempo_two_of_three_account();
    api.anvil_deal_tip20(
        account,
        foundry_common::tempo::ALPHA_USD_ADDRESS,
        U256::from(1_000_000_000_000u64),
    )
    .await
    .unwrap();
    cmd.forge_fuse().arg("script").arg(&script).args([
        "--rpc-url",
        handle.http_endpoint().as_str(),
        "--sender",
        &account.to_string(),
        "--broadcast",
        "--start-fresh",
        "--network",
        "tempo",
        "--tempo.fee-token",
        &foundry_common::tempo::ALPHA_USD_ADDRESS.to_string(),
        "--tempo.config",
        &config,
        "--private-key",
        &keys[0],
    ]);
    cmd.env("CA_CALLS", "257");
    cmd.assert_success();
    let sequence: Value =
        foundry_common::fs::read_json_file(&latest_broadcast_path(prj.root())).unwrap();
    assert_eq!(sequence["awaiting_owners"].as_array().unwrap().len(), 257);
}

/// `--broadcast` checks the transactions saved for owners on other machines, simulated in order
/// after the operations before them, before it sends anything: an EOA transaction before them is
/// not sent when one of them would fail, when they fit neither in one block nor in as many blocks
/// as a node simulates,
/// when the RPC caps the gas of the simulation, when one of them changes the account's
/// configuration before another, or when they would use a nonce key. On `--resume`, it also
/// refuses an account that already sent the nonce planned for its first one.
#[forgetest_init]
async fn tempo_t14_script_offline_owner_export_checked_before_sending(prj: _, cmd: _) {
    let script = prj.add_script(
        "CaChecks.s.sol",
        r#"
import {Script} from "forge-std/Script.sol";

contract CaChecksScript is Script {
    function run() external {
        uint256 calls = vm.envUint("CA_CALLS");
        vm.startBroadcast(vm.envAddress("CA_EOA"));
        (bool ok,) = address(0xC0FFEE).call("");
        vm.stopBroadcast();
        vm.startBroadcast();
        (ok,) = vm.envAddress("CA_TARGET").call(vm.envBytes("CA_DATA"));
        for (uint256 i; i < calls; i++) {
            (ok,) = address(0xC0FFEE).call("");
        }
        vm.stopBroadcast();
    }
}
"#,
    );
    let (api, handle) =
        // A block gas limit that 257 calls do not fit in.
        spawn(
            NodeConfig::test_tempo()
                .with_hardfork(Some(TempoHardfork::T14.into()))
                .with_gas_limit(Some(1_000_000)),
        )
        .await;
    let upstream = handle.http_endpoint();
    let provider = handle.http_provider();
    let target = address!("0x0000000000000000000000000000000000C0FFEE");
    api.anvil_set_code(target, bytes!("00")).await.unwrap();
    // `PUSH0 PUSH0 REVERT`.
    let reverting = address!("0x0000000000000000000000000000000000000BAD");
    api.anvil_set_code(reverting, bytes!("5f5ffd")).await.unwrap();
    let (account, config, keys) = crate::utils::tempo_two_of_three_account();
    let eoa_key = format!("0x{}", "65".repeat(32));
    let eoa = eoa_key.parse::<PrivateKeySigner>().unwrap().address();
    for funded in [account, eoa] {
        api.anvil_deal_tip20(
            funded,
            foundry_common::tempo::ALPHA_USD_ADDRESS,
            U256::from(1_000_000_000_000u64),
        )
        .await
        .unwrap();
    }

    // Answers `eth_simulateV1` as reth does over its `--rpc.gascap`.
    let capped = rpc::spawn_rpc_proxy_method_error(
        upstream.clone(),
        "eth_simulateV1",
        -38026,
        "Client adjustable limit reached",
    )
    .await;

    // Complete calldata, since `forge script` decodes the arguments of known precompile calls.
    let update_config = [
        &keccak256(
            "updateConfig((bytes32,uint64,uint8,(address,uint8)[]),uint8,(address,uint8)[])",
        )[..4],
        &DynSolValue::Tuple(vec![
            DynSolValue::Tuple(vec![
                DynSolValue::FixedBytes(B256::ZERO, 32),
                DynSolValue::Uint(U256::ZERO, 64),
                DynSolValue::Uint(U256::from(1), 8),
                DynSolValue::Array(vec![]),
            ]),
            DynSolValue::Uint(U256::from(1), 8),
            DynSolValue::Array(vec![]),
        ])
        .abi_encode_params(),
    ]
    .concat();
    let fee_token = foundry_common::tempo::ALPHA_USD_ADDRESS.to_string();
    let account_arg = account.to_string();
    let cases = [
        (
            upstream.as_str(),
            reverting,
            vec![],
            0,
            vec![],
            "transaction 1 fails when simulated after the transactions before it, so no more \
             transactions are sent or saved for owners to approve: execution reverted"
                .to_string(),
        ),
        (
            upstream.as_str(),
            target,
            vec![],
            255,
            vec![],
            "cannot simulate the transactions in order to fix the gas limits of the ones \
             awaiting owner approvals, so no more transactions are sent: the 257 transactions do \
             not fit in one simulated block, and a node simulates at most 256 blocks; split the \
             script so that at most 256 operations run up to the last transaction of a \
             configurable account with offline owners; server returned an error response: error \
             code -38013: err: intrinsic gas too low"
                .to_string(),
        ),
        (
            capped.as_str(),
            target,
            vec![],
            1,
            vec![],
            "cannot simulate the transactions in order to fix the gas limits of the ones \
             awaiting owner approvals, so no more transactions are sent: eth_simulateV1 failed \
             with -38026 (Client adjustable limit reached): the transactions use more gas or \
             blocks than the RPC allows in one request; the node may cap the gas of a whole \
             simulation request, such as reth's --rpc.gascap (50,000,000 by default), or its \
             number of simulated blocks; raise them or use an RPC without these limits"
                .to_string(),
        ),
        (
            upstream.as_str(),
            address!("0xAACC000000000000000000000000000000000000"),
            update_config,
            1,
            vec![],
            format!(
                "transaction 1 changes the configuration of {account}, whose owners approve on \
                 other machines, before its other transactions: their approvals would be void \
                 once it is sent, so it must be the account's last transaction in the script"
            ),
        ),
        (
            upstream.as_str(),
            target,
            vec![],
            0,
            vec!["--tempo.nonce-key", "5"],
            "the owners of a Tempo configurable account sender approve its transactions on \
             other machines, so its transactions use the protocol nonce, not --tempo.nonce-key \
             0x5"
            .to_string(),
        ),
    ];
    for (rpc, call_target, data, calls, args, error) in cases {
        cmd.forge_fuse().arg("script").arg(&script).args([
            "--rpc-url",
            rpc,
            "--sender",
            &account_arg,
            "--broadcast",
            "--skip-simulation",
            "--network",
            "tempo",
            "--tempo.fee-token",
            &fee_token,
            "--tempo.config",
            &config,
            "--private-keys",
            &keys[0],
            "--private-keys",
            &eoa_key,
        ]);
        cmd.args(args);
        cmd.env("CA_EOA", eoa.to_string());
        cmd.env("CA_TARGET", call_target.to_string());
        cmd.env("CA_DATA", hex::encode_prefixed(&data));
        cmd.env("CA_CALLS", calls.to_string());
        cmd.assert_failure().stderr_eq(format!("...\nError: {error}\n"));
        assert_eq!(provider.get_transaction_count(eoa).await.unwrap(), 0, "{error}");
        assert_eq!(provider.get_transaction_count(account).await.unwrap(), 0, "{error}");
        std::fs::remove_dir_all(prj.root().join("broadcast")).ok();
    }

    // A `--broadcast` that the RPC stops before it sends anything is resumed after the account
    // sent the nonce planned for its transaction elsewhere: the EOA transaction is not sent.
    let (flaky, rejecting) =
        rpc::spawn_rpc_proxy_rejecting_method_when_enabled(upstream.clone(), "eth_simulateV1")
            .await;
    rejecting.store(true, Ordering::SeqCst);
    let runs = [
        (
            "--broadcast",
            "cannot simulate the transactions in order to fix the gas limits of the ones awaiting \
             owner approvals, so no more transactions are sent: [..]\n..."
                .to_string(),
        ),
        (
            "--resume",
            format!(
                "transaction 1 of {account} was planned with nonce 0, but the account already \
                 sent nonce 0, as its next nonce is 1; broadcast the script anew with \
                 --start-fresh"
            ),
        ),
    ];
    for (mode, error) in runs {
        cmd.forge_fuse().arg("script").arg(&script).args([
            "--rpc-url",
            flaky.as_str(),
            "--sender",
            &account_arg,
            mode,
            "--skip-simulation",
            "--network",
            "tempo",
            "--tempo.fee-token",
            &fee_token,
            "--tempo.config",
            &config,
            "--private-keys",
            &keys[0],
            "--private-keys",
            &eoa_key,
        ]);
        cmd.env("CA_EOA", eoa.to_string());
        cmd.env("CA_TARGET", target.to_string());
        cmd.env("CA_DATA", "0x");
        cmd.env("CA_CALLS", "0");
        cmd.assert_failure().stderr_eq(format!("...\nError: {error}\n"));
        assert_eq!(provider.get_transaction_count(eoa).await.unwrap(), 0, "{error}");

        if mode == "--broadcast" {
            rejecting.store(false, Ordering::SeqCst);
            cmd.cast_fuse()
                .args(["send", &target.to_string(), "--from", &account_arg, "--rpc-url"])
                .args([upstream.as_str(), "--private-key", &keys[0], "--tempo.fee-token"])
                .args([fee_token.as_str(), "--tempo.config", &config, "--tempo.owner"])
                .arg(format!("private-key://{}", keys[2]))
                .assert_success();
        }
    }
    assert_eq!(provider.get_transaction_count(account).await.unwrap(), 1);
}

#[cfg(feature = "monad")]
#[forgetest]
async fn monad_script_estimates_calldata_floor_fork(prj: _, cmd: _) {
    let (api, handle) = spawn(NodeConfig::test_monad()).await;
    let provider = handle.http_provider();
    let sender = handle.dev_wallets().next().unwrap().address();
    let target = Address::with_last_byte(0x42);
    api.anvil_set_code(target, bytes!("00")).await.unwrap();
    prj.add_script(
        "MonadCalldata.s.sol",
        r#"
interface Vm {
    function startBroadcast() external;
    function stopBroadcast() external;
}

contract MonadCalldataScript {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function run() external {
        bytes memory data = new bytes(5000);
        for (uint256 i; i < data.length; ++i) data[i] = 0x01;
        // Return empty runtime code; the trailing data only contributes to intrinsic gas.
        data[0] = 0x5f;
        data[1] = 0x5f;
        data[2] = 0xf3;
        vm.startBroadcast();
        (bool ok,) = address(0x42).call(data);
        require(ok, "call failed");
        address deployed;
        assembly { deployed := create(0, add(data, 32), mload(data)) }
        require(deployed != address(0), "create failed");
        vm.stopBroadcast();
    }
}
"#,
    );
    cmd.args([
        "script",
        "MonadCalldataScript",
        "--network",
        "monad",
        "--rpc-url",
        &handle.http_endpoint(),
        "--sender",
        &sender.to_string(),
        "--unlocked",
        "--broadcast",
        "--offline",
    ])
    .assert_success()
    .stdout_eq(str![[r#"
...
ONCHAIN EXECUTION COMPLETE & SUCCESSFUL.
...
"#]]);

    assert_eq!(provider.get_transaction_count(sender).await.unwrap(), 2);
    let mut receipts = 0;
    for number in 1..=provider.get_block_number().await.unwrap() {
        let block = provider.get_block_by_number(number.into()).full().await.unwrap().unwrap();
        for transaction in block.transactions.as_transactions().unwrap() {
            let receipt =
                provider.get_transaction_receipt(transaction.tx_hash()).await.unwrap().unwrap();
            assert!(receipt.status());
            assert_eq!(receipt.gas_used(), transaction.gas_limit());
            // The 221,000 calldata floor exceeds both executions' intrinsic-plus-opcode cost.
            assert!(transaction.gas_limit() >= 221_000);
            assert!(transaction.gas_limit() < 400_000);
            receipts += 1;
        }
    }
    assert_eq!(receipts, 2);
}

// Raw trace data in JSON output applies the same cheatcode redaction as decoded traces.
#[forgetest]
fn script_json_redacts_raw_cheatcode_secrets(prj: _, cmd: _) {
    prj.add_script(
        "Deploy.s.sol",
        r#"
interface Vm {
    function envUint(string calldata name) external view returns (uint256);
    function startBroadcast(uint256 privateKey) external;
    function stopBroadcast() external;
}

contract C {}

contract Deploy {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function run() external {
        uint256 pk = vm.envUint("PRIVATE_KEY");
        vm.startBroadcast(pk);
        new C();
        vm.stopBroadcast();
    }
}
   "#,
    );

    cmd.env("PRIVATE_KEY", "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80");
    let output: Value = serde_json::from_slice(
        &cmd.args(["script", "script/Deploy.s.sol", "--tc", "Deploy", "--json"])
            .assert_success()
            .get_output()
            .stdout,
    )
    .unwrap();
    let execution =
        output["traces"].as_array().unwrap().iter().find(|trace| trace[0] == "Execution").unwrap();
    let vm_calls = execution[1]["arena"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| &node["trace"])
        .filter(|trace| trace["decoded"]["label"] == "VM")
        .map(|trace| {
            serde_json::json!({
                "call": trace["decoded"]["call_data"],
                "return": trace["decoded"]["return_data"],
                "data": trace["data"],
                "output": trace["output"],
            })
        })
        .collect::<Vec<_>>();
    assert_data_eq!(
        serde_json::to_string(&vm_calls).unwrap().is_json(),
        str![[r#"
[
  {
    "call": { "signature": "envUint(string)", "args": ["\"PRIVATE_KEY\""] },
    "return": "<env var value>",
    "data": "0xc1978d1f0000000000000000000000000000000000000000000000000000000000000020000000000000000000000000000000000000000000000000000000000000000b505249564154455f4b4559000000000000000000000000000000000000000000",
    "output": "0x"
  },
  {
    "call": { "signature": "startBroadcast(uint256)", "args": ["<pk>"] },
    "return": null,
    "data": "0xce817d47",
    "output": "0x"
  },
  {
    "call": { "signature": "stopBroadcast()", "args": [] },
    "return": null,
    "data": "0x76eadd36",
    "output": "0x"
  }
]
"#]]
        .is_json(),
    );
}

// `--skip-simulation` keeps `--json` stdout to JSON lines.
#[forgetest]
async fn script_json_skip_simulation_fork(prj: _, cmd: _) {
    prj.add_script(
        "Foo",
        r#"
interface Vm {
    function startBroadcast() external;
}

contract SimpleScript {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function run() external {
        vm.startBroadcast();
        (bool success, ) = address(0).call("");
        (bool sent,) = address(0xBEEF).call{gas: 21_000, value: 1 wei}("");
        (bool sentWithData,) = address(0xBEEF).call{gas: 21_000, value: 1 wei}(hex"01");
        require(success && sent && sentWithData);
    }
}
   "#,
    );
    let (_api, handle) = spawn(NodeConfig::test()).await;

    // Both transfers succeed locally. Only the one without calldata fits in 21,000 gas.
    cmd.args([
        "script",
        "SimpleScript",
        "--fork-url",
        &handle.http_endpoint(),
        "--sender",
        "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266",
        "--hardfork",
        "prague",
        "--json",
    ])
    .assert_failure()
    .stdout_eq(
        str![[r#"
{"success":true,"...":"{...}"}
{"success":false,"errors":[{"code":"script.error","message":"[..]transaction validation error: call [GAS_COST] exceeds the [GAS_LIMIT]","...":"{...}"}],"...":"{...}"}

"#]]
        .is_jsonlines(),
    );

    cmd.arg("--skip-simulation").assert_success().stdout_eq(
        str![[r#"
{"success":true,"broadcastable_transactions":[{"value":"0x0","...":"{...}"},{"gas":"0x5208","value":"0x1","input":"0x","...":"{...}"},{"gas":"0x5208","value":"0x1","input":"0x01","...":"{...}"}],"...":"{...}"}
{"status":"success","transactions":"[..]/broadcast/Foo.sol/31337/dry-run/run-latest.json","sensitive":"[..]/cache/Foo.sol/31337/dry-run/run-latest.json"}

"#]]
        .is_jsonlines(),
    );
}

const JSON_FAILURE_SCRIPT: &str = r#"
interface Vm {
    function createSelectFork(string calldata url) external returns (uint256);
    function envString(string calldata name) external view returns (string memory);
    function getRawBlockHeader(uint256 blockNumber) external view returns (bytes memory);
    function rpc(string calldata method, string calldata params) external returns (bytes memory);
    function startBroadcast(uint256 privateKey) external;
    function stopBroadcast() external;
    function transact(bytes32 txHash) external;
}

abstract contract Base {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));
}

contract Reverts is Base {
    function run() external pure {
        revert("insufficient balance");
    }
}

contract Succeeds is Base {
    function run() external {}
}

contract RevertsInConstructor is Base {
    error BadConfig(uint256 code);

    constructor() {
        revert BadConfig(7);
    }

    function run() external {}
}

contract Halts is Base {
    function run() external pure {
        assembly { invalid() }
    }
}

contract CatchesForkFailure is Base {
    function run() external {
        try vm.createSelectFork(vm.envString("FORK_URL")) {} catch {
            revert("gave up");
        }
    }
}

contract CreatesFork is Base {
    function run() external {
        vm.createSelectFork(vm.envString("FORK_URL"));
    }
}

contract TransactsUnknown is Base {
    function run() external {
        vm.transact(bytes32(uint256(1)));
    }
}

contract ReadsMissingHeader is Base {
    function run() external view {
        vm.getRawBlockHeader(999999);
    }
}

contract ReadsForkStorage is Base {
    function run() external view returns (bytes memory out) {
        (, out) = address(0xc0De1).staticcall("");
    }
}

contract CallsRpc is Base {
    function run() external {
        vm.rpc("eth_blockNumber", "[]");
    }
}

contract RethrowsFirstRpcFailure is Base {
    function run() external {
        bytes memory first;
        try vm.rpc("eth_blockNumber", "[]") {} catch (bytes memory err) {
            first = err;
        }
        try vm.createSelectFork(vm.envString("FORK_URL")) {} catch {}
        assembly { revert(add(first, 32), mload(first)) }
    }
}

contract Broadcasts is Base {
    function run() external {
        vm.startBroadcast(0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80);
        payable(address(0xdead)).transfer(1);
    }
}

contract BroadcastsTwice is Base {
    function run() external {
        vm.startBroadcast(0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80);
        payable(address(0xdead)).transfer(1);
        payable(address(0xbeef)).transfer(1);
    }
}

contract BroadcastsThroughTwoUrls is Base {
    function run() external {
        vm.createSelectFork(vm.envString("FIRST_URL"));
        vm.startBroadcast(0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80);
        payable(address(0xdead)).transfer(1);
        vm.stopBroadcast();
        vm.createSelectFork(vm.envString("SECOND_URL"));
        vm.startBroadcast(0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d);
        payable(address(0xbeef)).transfer(1);
    }
}
"#;

#[forgetest]
fn missing_explicit_dotenv_json(cmd: _) {
    cmd.env("FOUNDRY_ENV_FILE", ".env.missing");
    cmd.args(["script", "Deploy", "--json"])
        .assert_json_stdout_with_status(
            false,
            str![[r#"
{
  "schema_version": 1,
  "success": false,
  "data": null,
  "errors": [{"level": "error", "code": "config.error", "message": "Failed to load FOUNDRY_ENV_FILE .env.missing: [..]"}],
  "warnings": []
}
"#]],
        )
        .stderr_eq(str![[r#"
Error: Failed to load FOUNDRY_ENV_FILE .env.missing: [..]

"#]]);
}

// With `--json`, a failure ends stdout with an envelope whose code tells reverts and config
// failures apart, while stderr is unchanged.
#[forgetest]
async fn script_json_failure_codes(prj: _, cmd: _) {
    prj.add_script("Failures.s.sol", JSON_FAILURE_SCRIPT);

    cmd.args(["script", "Reverts", "--json"]).assert_failure().stdout_eq(
        str![[r#"
{"success":false,"...":"{...}"}
{"schema_version":1,"success":false,"data":null,"errors":[{"level":"error","code":"script.revert","message":"script failed: insufficient balance","details":{"data":"0x08c379a000000000000000000000000000000000000000000000000000000000000000200000000000000000000000000000000000000000000000000000000000000014696e73756666696369656e742062616c616e6365000000000000000000000000","reason":"insufficient balance"}}],"warnings":[]}

"#]]
        .is_jsonlines(),
    );

    cmd.forge_fuse().args(["script", "Halts", "--json"]).assert_failure().stdout_eq(
        str![[r#"
{"success":false,"...":"{...}"}
{"schema_version":1,"success":false,"data":null,"errors":[{"level":"error","code":"script.error","message":"script failed: EvmError: InvalidFEOpcode"}],"warnings":[]}

"#]]
        .is_jsonlines(),
    );

    // A constructor revert is decoded with the script's ABI.
    cmd.forge_fuse().args(["script", "RevertsInConstructor", "--json"]).assert_failure().stdout_eq(
        str![[r#"
{"schema_version":1,"success":false,"data":null,"errors":[{"level":"error","code":"script.revert","message":"Failed to deploy script:\nexecution reverted: custom error 0x0dad7c22: 0000000000000000000000000000000000000000000000000000000000000007 ([GAS])","details":{"data":"0x0dad7c220000000000000000000000000000000000000000000000000000000000000007","reason":"BadConfig(7)"}}],"warnings":[]}

"#]]
        .is_jsonlines(),
    );

    // Setting up the compiler fails.
    cmd.forge_fuse()
        .args(["script", "Succeeds", "--use", "0.8.999", "--offline", "--json"])
        .assert_failure()
        .stdout_eq(
            str![[r#"
{"schema_version":1,"success":false,"data":null,"errors":[{"level":"error","code":"compiler.error","message":"can't install missing solc 0.8.999 in offline mode"}],"warnings":[]}

"#]]
            .is_jsonlines(),
        );

    // `cast wallet session` fails before it runs the inner `forge script`, so the outer one
    // reports the failure.
    prj.ensure_foundry_bin("cast");
    cmd.forge_fuse()
        .args(["script", "Succeeds", "--broadcast", "--session", "--json"])
        .assert_failure()
        .stdout_eq(
            str![[r#"
{"schema_version":1,"success":false,"data":null,"errors":[{"level":"error","code":"script.error","message":"forge script wallet session exited with code 1"}],"warnings":[]}

"#]]
            .is_jsonlines(),
        );

    fs::write(
        prj.root().join("foundry.toml"),
        "[profile.default]\neth_rpc_url = \"mainnet\"\n[rpc_endpoints]\nmainnet = \"https://x/${MISSING_RPC_KEY}\"\n",
    )
    .unwrap();
    cmd.forge_fuse()
        .args(["script", "Succeeds", "--json"])
        .assert_failure()
        .stdout_eq(
            str![[r#"
{"schema_version":1,"success":false,"data":null,"errors":[{"level":"error","code":"config.error","message":"environment variable `MISSING_RPC_KEY` not found; environment variable not found"}],"warnings":[]}

"#]]
            .is_jsonlines(),
        )
        .stderr_eq(str![[r#"
Error: environment variable `MISSING_RPC_KEY` not found

Context:
- environment variable not found

"#]]);
    cmd.forge_fuse()
        .args(["script", "Succeeds", "--broadcast", "--session", "--json"])
        .assert_failure()
        .stdout_eq(
            str![[r#"
{"schema_version":1,"success":false,"data":null,"errors":[{"level":"error","code":"config.error","message":"environment variable `MISSING_RPC_KEY` not found; environment variable not found"}],"warnings":[]}

"#]]
            .is_jsonlines(),
        );
}

// With `--json`, an RPC failure is coded `rpc.error` when the endpoint answered with an error and
// `rpc.transport` when it did not answer, including inside cheatcodes and when broadcasting.
#[forgetest]
async fn script_json_rpc_failure_codes_fork(prj: _, cmd: _) {
    prj.add_script("Failures.s.sol", JSON_FAILURE_SCRIPT);
    let (api, handle) = spawn(NodeConfig::test()).await;
    let anvil = handle.http_endpoint();

    // A port that refuses connections.
    let closed = "http://127.0.0.1:1";
    // An endpoint that answers `method` with a JSON-RPC error and forwards the rest to anvil.
    let failing = async |method, message| {
        rpc::spawn_rpc_proxy_method_error(anvil.clone(), method, -32000, message).await
    };
    // The fork cheatcode in `CatchesForkFailure` connects to `FORK_URL`.
    let mut script = |target: &str, args: &[&str]| {
        cmd.forge_fuse().args(["script", target, "--json"]).args(args);
        cmd.env("FORK_URL", closed);
        cmd.assert_failure()
    };

    script("Succeeds", &["--fork-url", closed]).stdout_eq(
        str![[r#"
{"schema_version":1,"success":false,"data":null,"errors":[{"level":"error","code":"rpc.transport","message":"{...}","details":{}}],"warnings":[]}

"#]]
        .is_jsonlines(),
    );

    script("CreatesFork", &[]).stdout_eq(
        str![[r#"
{"success":false,"...":"{...}"}
{"schema_version":1,"success":false,"data":null,"errors":[{"level":"error","code":"rpc.transport","message":"{...}","details":{"data":"{...}","reason":"{...}"}}],"warnings":[]}

"#]]
        .is_jsonlines(),
    );

    // The endpoint has no block at the fork's start yet.
    script("Succeeds", &["--fork-url", &anvil, "--fork-block-number", "999999", "--skip-simulation"])
        .stdout_eq(
            str![[r#"
{"schema_version":1,"success":false,"data":null,"errors":[{"level":"error","code":"rpc.error","message":"{...}","details":{}}],"warnings":[]}

"#]]
            .is_jsonlines(),
        );

    // The endpoint answers that it has no such transaction.
    script("TransactsUnknown", &["--fork-url", &anvil]).stdout_eq(
        str![[r#"
{"success":false,"...":"{...}"}
{"schema_version":1,"success":false,"data":null,"errors":[{"level":"error","code":"rpc.error","message":"{...}","details":{"data":"{...}","reason":"{...}"}}],"warnings":[]}

"#]]
        .is_jsonlines(),
    );

    // The endpoint answers that it has no such block header.
    script("ReadsMissingHeader", &["--fork-url", &anvil]).stdout_eq(
        str![[r#"
{"success":false,"...":"{...}"}
{"schema_version":1,"success":false,"data":null,"errors":[{"level":"error","code":"rpc.error","message":"script failed: vm.getRawBlockHeader: block 999999 not found","details":{"data":"{...}","reason":"vm.getRawBlockHeader: block 999999 not found"}}],"warnings":[]}

"#]]
        .is_jsonlines(),
    );

    // Execution reads storage the endpoint fails to return. The retry layer retries this error and
    // then wraps it, so the code comes from the innermost error.
    api.anvil_set_code(
        address!("0x00000000000000000000000000000000000c0de1"),
        bytes!("60005460005260206000f3"),
    )
    .await
    .unwrap();
    let storage_error = failing("eth_getStorageAt", "header not found").await;
    script("ReadsForkStorage", &["--fork-url", &storage_error]).stdout_eq(
        str![[r#"
{"schema_version":1,"success":false,"data":null,"errors":[{"level":"error","code":"rpc.error","message":"{...}","details":{"code":-32000}}],"warnings":[]}

"#]]
        .is_jsonlines(),
    );

    let block_number_error = failing("eth_blockNumber", "rejected").await;
    script("CallsRpc", &["--fork-url", &block_number_error]).stdout_eq(
        str![[r#"
{"success":false,"...":"{...}"}
{"schema_version":1,"success":false,"data":null,"errors":[{"level":"error","code":"rpc.error","message":"{...}","details":{"code":-32000,"data":"{...}","reason":"{...}"}}],"warnings":[]}

"#]]
        .is_jsonlines(),
    );

    // A script that catches an RPC failure and rethrows it after another one reports the first.
    script("RethrowsFirstRpcFailure", &["--fork-url", &block_number_error]).stdout_eq(
        str![[r#"
{"success":false,"...":"{...}"}
{"schema_version":1,"success":false,"data":null,"errors":[{"level":"error","code":"rpc.error","message":"{...}","details":{"code":-32000,"data":"{...}","reason":"{...}"}}],"warnings":[]}

"#]]
        .is_jsonlines(),
    );

    let send_error = failing("eth_sendRawTransaction", "rejected").await;
    script("Broadcasts", &["--fork-url", &send_error, "--broadcast"]).stdout_eq(
        str![[r#"
{"success":true,"...":"{...}"}
{"chain":31337,"...":"{...}"}
{"status":"success","transactions":"[..]/broadcast/Failures.s.sol/31337/run-latest.json","sensitive":"[..]/cache/Failures.s.sol/31337/run-latest.json"}
{"schema_version":1,"success":false,"data":null,"errors":[{"level":"error","code":"rpc.error","message":"Failed to send transaction; server returned an error response: error code -32000: rejected","details":{"code":-32000}}],"warnings":[]}

"#]]
        .is_jsonlines(),
    );

    // The endpoint fails to return the receipt of a transaction it still knows.
    let receipt_error = failing("eth_getTransactionReceipt", "receipt unavailable").await;
    script("Broadcasts", &["--fork-url", &receipt_error, "--broadcast", "--start-fresh"])
        .stdout_eq(
            str![[r#"
{"success":true,"...":"{...}"}
{"chain":31337,"...":"{...}"}
{"status":"success","transactions":"[..]/broadcast/Failures.s.sol/31337/run-latest.json","sensitive":"[..]/cache/Failures.s.sol/31337/run-latest.json"}
{"schema_version":1,"success":false,"data":null,"errors":[{"level":"error","code":"rpc.error","message":"{...}","details":{"code":-32000}}],"warnings":[]}

"#]]
            .is_jsonlines(),
        );

    // The endpoint answers with receipts that do not parse.
    let malformed =
        spawn_rpc_proxy_mapping_method(anvil.clone(), "eth_getTransactionReceipt", |_, receipt| {
            if receipt.is_null() { receipt } else { "not a receipt".into() }
        })
        .await;
    script("BroadcastsTwice", &["--fork-url", &malformed, "--broadcast", "--start-fresh"])
        .stdout_eq(
            str![[r#"
{"success":true,"...":"{...}"}
{"chain":31337,"...":"{...}"}
{"status":"success","transactions":"[..]/broadcast/Failures.s.sol/31337/run-latest.json","sensitive":"[..]/cache/Failures.s.sol/31337/run-latest.json"}
{"schema_version":1,"success":false,"data":null,"errors":[{"level":"error","code":"rpc.error","message":"{...}","details":{}}],"warnings":[]}

"#]]
            .is_jsonlines(),
        );

    // One transaction reverted on chain and the other's receipt failed. Sending the transactions
    // again would not help, so the failure is not coded as an RPC failure.
    let reverted = Arc::new(std::sync::Mutex::new(None::<Value>));
    let mixed = spawn_rpc_proxy_mapping_method(
        anvil.clone(),
        "eth_getTransactionReceipt",
        move |params, mut receipt| {
            if receipt.is_null() {
                return receipt;
            }
            let mut reverted = reverted.lock().unwrap();
            if *reverted.get_or_insert_with(|| params[0].clone()) == params[0] {
                receipt["status"] = "0x0".into();
                receipt
            } else {
                "not a receipt".into()
            }
        },
    )
    .await;
    script("BroadcastsTwice", &["--fork-url", &mixed, "--broadcast", "--start-fresh"]).stdout_eq(
        str![[r#"
{"success":true,"...":"{...}"}
{"chain":31337,"...":"{...}"}
{"chain":"anvil-hardhat","status":"failed","...":"{...}"}
{"status":"success","transactions":"[..]/broadcast/Failures.s.sol/31337/run-latest.json","sensitive":"[..]/cache/Failures.s.sol/31337/run-latest.json"}
{"schema_version":1,"success":false,"data":null,"errors":[{"level":"error","code":"script.error","message":"{...}"}],"warnings":[]}

"#]]
        .is_jsonlines(),
    );

    // A script that catches the failure and reverts on its own reports its revert.
    script("CatchesForkFailure", &[]).stdout_eq(
        str![[r#"
{"success":false,"...":"{...}"}
{"schema_version":1,"success":false,"data":null,"errors":[{"level":"error","code":"script.revert","message":"script failed: gave up","details":{"data":"0x08c379a0000000000000000000000000000000000000000000000000000000000000002000000000000000000000000000000000000000000000000000000000000000076761766520757000000000000000000000000000000000000000000000000000","reason":"gave up"}}],"warnings":[]}

"#]]
        .is_jsonlines(),
    );
}

// `--no-compile` runs a script from cached artifacts, and fails instead of compiling when a source
// changed.
#[forgetest]
fn script_no_compile(prj: _, cmd: _) {
    let script = prj.add_source("Foo", "contract Demo { function run() external {} }");
    cmd.arg("build").assert_success();
    cmd.forge_fuse().arg("script").arg(&script).arg("--no-compile").assert_success().stdout_eq(
        str![[r#"
No files changed, compilation skipped
Script ran successfully.
...
"#]],
    );

    // Decoding internal calls does not request outputs the cache lacks, which would compile.
    cmd.forge_fuse()
        .arg("script")
        .arg(&script)
        .args(["--no-compile", "--decode-internal", "-vvvv"])
        .assert_success()
        .stdout_eq(str![[r#"
No files changed, compilation skipped
Traces:
...
Script ran successfully.
...
"#]]);

    prj.add_source("Foo", "contract Demo { function run() external pure {} }");
    cmd.forge_fuse()
        .arg("script")
        .arg(&script)
        .arg("--no-compile")
        .assert_failure()
        .stdout_eq(str![[""]])
        .stderr_eq(str![[r#"
Error: compilation disabled by --no-compile; sources need compiling:
src/Foo.sol

"#]]);
    cmd.forge_fuse()
        .arg("script")
        .arg(&script)
        .args(["--no-compile", "--json"])
        .assert_failure()
        .stdout_eq(str![[r#"
{"schema_version":1,"success":false,"data":null,"errors":[{"level":"error","code":"compiler.stale","message":"compilation disabled by --no-compile; sources need compiling:\nsrc/Foo.sol","details":{"files":["src/Foo.sol"]}}],"warnings":[]}

"#]].is_jsonlines());

    // The cache is untouched, so a normal run compiles the change.
    cmd.forge_fuse().arg("script").arg(&script).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
...
"#]]);

    // `--debug` needs storage layouts the build lacks, and reports them stale without touching
    // the cache, so a later cached run still works.
    let script = prj.add_script("Bar.s.sol", "contract Bar { function run() external {} }");
    cmd.forge_fuse().arg("build").assert_success();
    let cache = fs::read(prj.cache()).unwrap();
    cmd.forge_fuse()
        .arg("script")
        .arg(&script)
        .args(["--no-compile", "--debug", "--dump", "dump.json"])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: compilation disabled by --no-compile; sources need compiling:
...
"#]]);
    assert_eq!(fs::read(prj.cache()).unwrap(), cache);
    cmd.forge_fuse().arg("script").arg(&script).arg("--no-compile").assert_success();

    prj.update_config(|config| config.decode_external_storage = true);
    cmd.forge_fuse().arg("script").arg(&script).arg("--no-compile").assert_failure().stderr_eq(
        str![[r#"
Error: `--no-compile` cannot be used with `decode_external_storage`

"#]],
    );
}

// `--args-json` encodes structs, struct arrays, and big integers against `--sig`.
#[forgetest]
fn can_execute_script_with_args_json(prj: _, cmd: _) {
    prj.add_source(
        "Foo",
        r#"
contract ArgsJson {
    struct Leg { address to; uint256 amount; }
    struct Plan { string name; Leg main; Leg[] extra; }

    function run(Plan memory plan, uint256 big, uint256 small, address owner)
        external
        pure
        returns (Plan memory, uint256, uint256, address)
    {
        return (plan, big, small, owner);
    }
}
"#,
    );
    let args = prj.root().join("args.json");
    fs::write(
        &args,
        r#"[
  {
    "name": "plan",
    "note": null,
    "main": { "to": "0x0000000000000000000000000000000000000001", "amount": 1 },
    "extra": [{ "to": "0x0000000000000000000000000000000000000002", "amount": "2" }]
  },
  115792089237316195423570985008687907853269984665640564039457584007913129639935,
  "42",
  "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266"
]"#,
    )
    .unwrap();
    cmd.args(["script", "ArgsJson", "--args-json", args.to_str().unwrap()])
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Script ran successfully.
[GAS]

== Return ==
0: struct ArgsJson.Plan Plan({ name: "plan", main: Leg({ to: 0x0000000000000000000000000000000000000001, amount: 1 }), extra: [Leg({ to: 0x0000000000000000000000000000000000000002, amount: 2 })] })
1: uint256 115792089237316195423570985008687907853269984665640564039457584007913129639935 [1.157e77]
2: uint256 42
3: address 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266

"#]]);

    fs::write(
        &args,
        r#"[{ "name": "plan", "extra": [] }, 1, 2, "0x0000000000000000000000000000000000000001"]"#,
    )
    .unwrap();
    cmd.assert_failure().stderr_eq(str![[r#"
Error: argument `plan` (string,(address,uint256),(address,uint256)[]): field "main" not found in JSON object

"#]]);

    // `null` must not be encoded as the string "null".
    fs::write(
        &args,
        r#"[{ "name": null, "main": { "to": "0x0000000000000000000000000000000000000001", "amount": 1 }, "extra": [] }, 1, 2, "0x0000000000000000000000000000000000000001"]"#,
    )
    .unwrap();
    cmd.assert_failure().stderr_eq(str![[r#"
Error: argument `plan` (string,(address,uint256),(address,uint256)[]): JSON null is not supported

"#]]);
}

// A relink for a new library deployer reruns the script with the arguments read before the
// first run, even if the script rewrites its `--args-json` file.
#[forgetest]
fn args_json_survives_deployer_relink(prj: _, cmd: _) {
    prj.add_source(
        "Foo",
        r#"
interface Vm {
    function writeFile(string calldata path, string calldata data) external;
    function startBroadcast(address signer) external;
}

library Lib {
    function id(uint256 value) external pure returns (uint256) { return value; }
}

contract Dummy {}

contract Relink {
    Vm constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    function run(uint256 value) external returns (uint256) {
        vm.writeFile("args.json", "[2]");
        vm.startBroadcast(address(0xBEEF));
        new Dummy();
        return Lib.id(value);
    }
}
"#,
    );
    prj.update_config(|config| {
        config.fs_permissions = foundry_config::FsPermissions::new(vec![
            foundry_config::fs_permissions::PathPermission::read_write("./"),
        ]);
    });
    fs::write(prj.root().join("args.json"), "[1]").unwrap();
    cmd.args(["script", "Relink", "--args-json", "args.json"]).assert_success().stdout_eq(str![[
        r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Script ran successfully.
[GAS]

== Return ==
0: uint256 1

If you wish to simulate on-chain transactions pass a RPC URL.

"#
    ]]);
}

// Tests that the default-sender script contract receives `initial_balance` during construction.
#[forgetest]
fn script_default_sender_initial_balance(prj: _, cmd: _) {
    let script = prj.add_source(
        "Foo",
        r#"
contract Demo {
    constructor() {
        require(address(this).balance == 0xFFFFFFFFFFFFFFFFFFFFFFFF, "wrong balance");
    }

    function run() external {}
}
"#,
    );

    cmd.arg("script").arg(script).assert_success().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Script ran successfully.
[GAS]

"#]]);
}

// A pool may reject a transaction until an earlier one of the same batch is mined, such as reth's
// in-flight limit for an EIP-7702 delegated sender, so such a rejection is retried.
#[forgetest]
async fn script_retries_rejection_behind_pending_transaction_fork(prj: _, cmd: _) {
    prj.add_script("Failures.s.sol", JSON_FAILURE_SCRIPT);
    let (api, handle) =
        spawn(NodeConfig::test().with_blocktime(Some(Duration::from_secs(1)))).await;
    let (proxy, rejections) =
        rpc::spawn_rpc_proxy_one_pooled_transaction(handle.http_endpoint()).await;

    cmd.args(["script", "BroadcastsTwice", "--fork-url", &proxy, "--broadcast"]).assert_success();
    let sender = address!("0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266");
    assert_eq!(api.transaction_count(sender, None).await.unwrap(), U256::from(2));
    assert!(rejections.load(Ordering::Relaxed) > 0);
}

// Each transaction sent with `--slow` is the first of its batch. A rejection after an earlier one
// was mined may still depend on it, such as from a pool or backend that has not dropped it yet, so
// it is retried.
#[forgetest]
async fn script_retries_rejection_after_mined_transaction_fork(prj: _, cmd: _) {
    prj.add_script("Failures.s.sol", JSON_FAILURE_SCRIPT);
    let (api, handle) = spawn(NodeConfig::test()).await;
    let proxy = rpc::spawn_rpc_proxy_method_error_once(
        handle.http_endpoint(),
        "eth_sendRawTransaction",
        1,
        -32000,
        "in-flight transaction limit reached for delegated accounts",
    )
    .await;

    cmd.args(["script", "BroadcastsTwice", "--fork-url", &proxy, "--broadcast", "--slow"])
        .assert_success();
    let sender = address!("0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266");
    assert_eq!(api.transaction_count(sender, None).await.unwrap(), U256::from(2));
}

// A script that broadcasts through two endpoints of one chain sends a sequence per endpoint. The
// second sequence's first transaction is sent after the first sequence's, so its rejection is
// retried.
#[forgetest]
async fn script_retries_rejection_in_later_sequence_on_chain_fork(prj: _, cmd: _) {
    prj.add_script("Failures.s.sol", JSON_FAILURE_SCRIPT);
    let (api, handle) = spawn(NodeConfig::test()).await;
    let second = rpc::spawn_rpc_proxy_method_error_once(
        handle.http_endpoint(),
        "eth_sendRawTransaction",
        0,
        -32000,
        "in-flight transaction limit reached for delegated accounts",
    )
    .await;

    cmd.env("FIRST_URL", handle.http_endpoint());
    cmd.env("SECOND_URL", &second);
    cmd.args(["script", "BroadcastsThroughTwoUrls", "--broadcast"]).assert_success();
    let sender = address!("0x70997970C51812dc3A010C7d01b50e0d17dc79C8");
    assert_eq!(api.transaction_count(sender, None).await.unwrap(), U256::from(1));
}

// Decoding internal calls collects the contract sources that a plain script run skips.
#[forgetest]
fn script_decode_internal(prj: _, cmd: _) {
    let script = prj.add_script(
        "Internal.s.sol",
        r#"
contract InternalScript {
    uint256 public value;

    function run() external {
        set(1);
    }

    function set(uint256 newValue) internal {
        value = newValue;
    }
}
"#,
    );

    cmd.arg("script").arg(&script).args(["--decode-internal", "-vvvv"]).assert_success().stdout_eq(
        str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Traces:
  [22285] InternalScript::run()
    ├─ [22132] InternalScript::set(uint256)(1)
    │   └─ ← 
    └─ ← [Stop]


Script ran successfully.
[GAS]

"#]],
    );
}
