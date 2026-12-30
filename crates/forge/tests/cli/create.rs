//! Contains various tests for checking the `forge create` subcommand

use crate::{
    constants::*,
    utils::{generate_large_runtime_contract, tempo_linked_keystore, tempo_two_of_three_account},
};
use alloy_consensus::Transaction;
use alloy_network::ReceiptResponse;
use alloy_primitives::{U256, hex};
use alloy_provider::Provider;
use alloy_signer_local::PrivateKeySigner;
use anvil::{NodeConfig, spawn};
use foundry_common::tempo::{
    ALPHA_USD_ADDRESS, PATH_USD_ADDRESS, lane_nonce,
    pq::{PqKeyType, PqSigningKey},
};
use foundry_compilers::artifacts::{BytecodeHash, remappings::Remapping};
use foundry_evm::hardfork::TempoHardfork;
use foundry_test_utils::{
    assert_data_eq, forgetest, rpc::spawn_rpc_proxy_mapping_method, snapbox::IntoData, str,
    util::OutputExt,
};
use serde_json::Value;
use std::{
    fs,
    str::FromStr,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
use tempo_alloy::chainspec::constants::gas::TEMPO_T7_BASE_FEE_CAP;

#[forgetest]
fn create_rejects_unsupported_remote_sponsor(cmd: _) {
    cmd.args([
        "create",
        "src/Counter.sol:Counter",
        "--sponsor-url",
        "https://sponsor.tempo.xyz/tp_test",
    ])
    .assert_failure()
    .stderr_eq(str![[r#"
Error: --sponsor-url is not supported by forge create; use --tempo.sponsor with --tempo.sponsor-signer or --tempo.sponsor-sig

"#]]);
}

// tests that we can deploy the template contract
#[forgetest_init]
async fn can_create_template_contract(prj: _, cmd: _) {
    prj.initialize_default_contracts();

    let (_api, handle) = spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();
    let wallet = handle.dev_wallets().next().unwrap();
    let pk = hex::encode(wallet.credential().to_bytes());

    // explicitly byte code hash for consistent checks
    prj.update_config(|c| c.bytecode_hash = BytecodeHash::None);

    // Dry-run without the `--broadcast` flag
    cmd.forge_fuse().args([
        "create",
        format!("./src/{TEMPLATE_CONTRACT}.sol:{TEMPLATE_CONTRACT}").as_str(),
        "--rpc-url",
        rpc.as_str(),
        "--private-key",
        pk.as_str(),
    ]);

    // Dry-run
    cmd.assert().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Contract: Counter
Transaction: {
  "from": "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266",
  "to": null,
  "maxFeePerGas": "0x77359401",
  "maxPriorityFeePerGas": "0x1",
  "gas": "0x241e7",
  "input": "[..]",
  "nonce": "0x0",
  "chainId": "0x7a69"
}
ABI: [
  {
    "type": "function",
    "name": "increment",
    "inputs": [],
    "outputs": [],
    "stateMutability": "nonpayable"
  },
  {
    "type": "function",
    "name": "number",
    "inputs": [],
    "outputs": [
      {
        "name": "",
        "type": "uint256",
        "internalType": "uint256"
      }
    ],
    "stateMutability": "view"
  },
  {
    "type": "function",
    "name": "setNumber",
    "inputs": [
      {
        "name": "newNumber",
        "type": "uint256",
        "internalType": "uint256"
      }
    ],
    "outputs": [],
    "stateMutability": "nonpayable"
  }
]


"#]]);

    // Dry-run with `--json` flag
    cmd.arg("--json").assert().stdout_eq(
        str![[r#"
{
  "contract": "Counter",
  "transaction": {
    "from": "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266",
    "to": null,
    "maxFeePerGas": "0x77359401",
    "maxPriorityFeePerGas": "0x1",
    "gas": "0x241e7",
    "input": "[..]",
    "nonce": "0x0",
    "chainId": "0x7a69"
  },
  "abi": [
    {
      "type": "function",
      "name": "increment",
      "inputs": [],
      "outputs": [],
      "stateMutability": "nonpayable"
    },
    {
      "type": "function",
      "name": "number",
      "inputs": [],
      "outputs": [
        {
          "name": "",
          "type": "uint256",
          "internalType": "uint256"
        }
      ],
      "stateMutability": "view"
    },
    {
      "type": "function",
      "name": "setNumber",
      "inputs": [
        {
          "name": "newNumber",
          "type": "uint256",
          "internalType": "uint256"
        }
      ],
      "outputs": [],
      "stateMutability": "nonpayable"
    }
  ]
}

"#]]
        .is_json(),
    );

    cmd.forge_fuse().args([
        "create",
        format!("./src/{TEMPLATE_CONTRACT}.sol:{TEMPLATE_CONTRACT}").as_str(),
        "--rpc-url",
        rpc.as_str(),
        "--private-key",
        pk.as_str(),
        "--broadcast",
    ]);

    cmd.assert().stdout_eq(str![[r#"
No files changed, compilation skipped
Deployer: 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266
Deployed to: 0x5FbDB2315678afecb367f032d93F642f64180aa3
[TX_HASH]

"#]]);
}

// The deployment is only mined on the next interval tick.
#[forgetest_init]
async fn can_create_with_interval_mining(prj: _, cmd: _) {
    prj.initialize_default_contracts();

    let (_api, handle) =
        spawn(NodeConfig::test().with_blocktime(Some(Duration::from_secs(1)))).await;
    let rpc = handle.http_endpoint();
    let wallet = handle.dev_wallets().next().unwrap();
    let pk = hex::encode(wallet.credential().to_bytes());

    cmd.forge_fuse()
        .args([
            "create",
            format!("./src/{TEMPLATE_CONTRACT}.sol:{TEMPLATE_CONTRACT}").as_str(),
            "--rpc-url",
            rpc.as_str(),
            "--private-key",
            pk.as_str(),
            "--broadcast",
        ])
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Deployer: 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266
Deployed to: 0x5FbDB2315678afecb367f032d93F642f64180aa3
[TX_HASH]

"#]]);
}

// A load-balanced RPC can see the deployment mined before the node serving receipts has it.
// <https://github.com/foundry-rs/foundry/issues/18229>
#[forgetest_init]
async fn can_create_with_lagging_receipts(prj: _, cmd: _) {
    prj.initialize_default_contracts();

    let (_api, handle) = spawn(NodeConfig::test()).await;
    let receipt_requests = AtomicUsize::new(0);
    let rpc = spawn_rpc_proxy_mapping_method(
        handle.http_endpoint(),
        "eth_getTransactionReceipt",
        move |_, receipt| {
            if receipt_requests.fetch_add(1, Ordering::SeqCst) < 6 { Value::Null } else { receipt }
        },
    )
    .await;
    let wallet = handle.dev_wallets().next().unwrap();
    let pk = hex::encode(wallet.credential().to_bytes());

    cmd.forge_fuse()
        .args([
            "create",
            format!("./src/{TEMPLATE_CONTRACT}.sol:{TEMPLATE_CONTRACT}").as_str(),
            "--rpc-url",
            rpc.as_str(),
            "--private-key",
            pk.as_str(),
            "--broadcast",
        ])
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Deployer: 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266
Deployed to: 0x5FbDB2315678afecb367f032d93F642f64180aa3
[TX_HASH]

"#]]);
}

#[forgetest_init]
async fn create_rejects_from_signer_mismatch(prj: _, cmd: _) {
    prj.initialize_default_contracts();

    let (api, handle) = spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();
    let mut wallets = handle.dev_wallets();
    let from = wallets.next().unwrap();
    let from_pk = hex::encode(from.credential().to_bytes());
    let signer = wallets.next().unwrap();
    let signer_pk = hex::encode(signer.credential().to_bytes());
    let from = from.address().to_string();
    let contract = format!("./src/{TEMPLATE_CONTRACT}.sol:{TEMPLATE_CONTRACT}");
    let args = ["create", contract.as_str(), "--rpc-url", rpc.as_str(), "--broadcast"];

    // A signer that does not match `--from` is rejected before anything is sent.
    cmd.forge_fuse()
        .args(args)
        .args(["--from", &from, "--private-key", &signer_pk])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: the sender specified via `--from`/`ETH_FROM` (0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266) does not match the signer address (0x70997970C51812dc3A010C7d01b50e0d17dc79C8)

"#]]);
    assert!(api.transaction_count(signer.address(), None).await.unwrap().is_zero());

    // A signer that matches `--from` deploys as usual.
    cmd.forge_fuse()
        .args(args)
        .args(["--from", &from, "--private-key", &from_pk])
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Deployer: 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266
Deployed to: 0x5FbDB2315678afecb367f032d93F642f64180aa3
[TX_HASH]

"#]]);

    // Unlocked deployments are sent from `--from` and ignore the resolved signer.
    cmd.forge_fuse()
        .args(args)
        .args(["--unlocked", "--from", &from, "--private-key", &signer_pk])
        .assert_success()
        .stdout_eq(str![[r#"
No files changed, compilation skipped
Deployer: 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266
Deployed to: 0xe7f1725E7734CE288F8367e1Bb143E90bb3F0512
[TX_HASH]

"#]]);
    assert!(api.transaction_count(signer.address(), None).await.unwrap().is_zero());
}

#[forgetest_init]
async fn create_rejects_invalid_eip1559_fees_before_access_list(prj: _, cmd: _) {
    prj.initialize_default_contracts();

    let (_api, handle) = spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();
    let wallet = handle.dev_wallets().next().unwrap();
    let pk = hex::encode(wallet.credential().to_bytes());

    let stderr = cmd
        .forge_fuse()
        .args([
            "create",
            format!("./src/{TEMPLATE_CONTRACT}.sol:{TEMPLATE_CONTRACT}").as_str(),
            "--rpc-url",
            rpc.as_str(),
            "--private-key",
            pk.as_str(),
            "--access-list",
            "--gas-price",
            "1",
            "--priority-gas-price",
            "2",
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();

    assert!(
        stderr.contains("Error: max priority fee per gas (2) cannot exceed max fee per gas (1)"),
        "{stderr}"
    );
}

#[forgetest_init]
async fn create_resolves_tempo_expires_before_broadcast(prj: _, cmd: _) {
    prj.initialize_default_contracts();

    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let wallet = handle.dev_wallets().next().unwrap();
    let pk = hex::encode(wallet.credential().to_bytes());

    // explicitly byte code hash for consistent checks
    prj.update_config(|c| c.bytecode_hash = BytecodeHash::None);

    let assert = cmd
        .forge_fuse()
        .args([
            "create",
            format!("./src/{TEMPLATE_CONTRACT}.sol:{TEMPLATE_CONTRACT}").as_str(),
            "--rpc-url",
            rpc.as_str(),
            "--private-key",
            pk.as_str(),
            "--broadcast",
            "--tempo.expires",
            "30",
        ])
        .assert_success();
    let output = assert.get_output();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        stderr.contains("Transaction expires at unix timestamp "),
        "expected create to print resolved tempo expiry, got:\n{stderr}",
    );
    assert!(stdout.contains("Deployed to:"), "{stdout}");
}

// Tempo deployments pay no tip unless asked to, and `maxFeePerGas`, which Tempo reserves from the
// fee token up front, stops at the base-fee cap plus the tip that is sent.
#[forgetest_init]
async fn create_pays_no_tempo_tip_by_default(prj: _, cmd: _) {
    prj.initialize_default_contracts();

    let (api, handle) = spawn(NodeConfig::test_tempo().with_chain_id(Some(42431u64))).await;
    let provider = handle.http_provider();
    let rpc = handle.http_endpoint();
    let pk = hex::encode(handle.dev_wallets().next().unwrap().credential().to_bytes());
    let cap = u128::from(TEMPO_T7_BASE_FEE_CAP);

    // The genesis header carries the fixed T1 base fee; later blocks follow TIP-1067 and their
    // base fees stay above half the cap for a few blocks, so the base-fee buffer is the cap.
    api.evm_mine(None).await.unwrap();
    for (args, tip) in [(&[][..], 0), (&["--priority-gas-price", "5"][..], 5)] {
        let output = cmd
            .forge_fuse()
            .args(["create", &format!("./src/{TEMPLATE_CONTRACT}.sol:{TEMPLATE_CONTRACT}")])
            .args(["--rpc-url", &rpc, "--private-key", &pk, "--broadcast", "--json"])
            .args(args)
            .assert_success()
            .get_output()
            .stdout_lossy();
        let output: Value = serde_json::from_str(output.trim()).unwrap();
        let hash = output["transactionHash"].as_str().unwrap().parse().unwrap();
        let tx = provider.get_transaction_by_hash(hash).await.unwrap().unwrap();
        assert_eq!((tx.max_fee_per_gas(), tx.max_priority_fee_per_gas()), (cap + tip, Some(tip)));
    }
}

// A deployment on a Tempo 2D nonce lane takes the lane's nonce, not the protocol nonce.
#[forgetest_init]
async fn create_uses_tempo_lane_nonce(prj: _, cmd: _) {
    prj.initialize_default_contracts();

    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let rpc = handle.http_endpoint();
    let sender = handle.dev_accounts().next().unwrap();
    let pk = hex::encode(handle.dev_wallets().next().unwrap().credential().to_bytes());

    // The first deployment moves the protocol nonce ahead of lane 3's.
    for args in [&[][..], &["--tempo.nonce-key", "3"][..]] {
        cmd.forge_fuse()
            .args(["create", &format!("./src/{TEMPLATE_CONTRACT}.sol:{TEMPLATE_CONTRACT}")])
            .args(["--rpc-url", &rpc, "--private-key", &pk, "--broadcast", "--timeout", "10"])
            .args(args)
            .assert_success();
    }

    assert_eq!(lane_nonce(&provider, sender, U256::from(3)).await.unwrap(), 1);
}

#[forgetest_init]
async fn create_broadcasts_with_local_tempo_sponsor(prj: _, cmd: _) {
    prj.initialize_default_contracts();

    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();
    let wallets = handle.dev_wallets().take(2).collect::<Vec<_>>();
    let sender_key = hex::encode(wallets[0].credential().to_bytes());
    let sponsor_key =
        format!("private-key://{}", hex::encode_prefixed(wallets[1].credential().to_bytes()));
    let sponsor = format!("{:?}", wallets[1].address());

    prj.update_config(|config| config.bytecode_hash = BytecodeHash::None);

    let assert = cmd
        .forge_fuse()
        .args([
            "create",
            format!("./src/{TEMPLATE_CONTRACT}.sol:{TEMPLATE_CONTRACT}").as_str(),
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
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stdout.contains("Deployed to:"), "{stdout}");
    assert!(stderr.to_ascii_lowercase().contains(&format!("tempo sponsor: {sponsor}")), "{stderr}");
}

#[forgetest_init]
async fn create_rejects_tempo_access_key_before_broadcast(prj: _, cmd: _) {
    prj.initialize_default_contracts();

    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let rpc = handle.http_endpoint();

    prj.update_config(|config| config.bytecode_hash = BytecodeHash::None);
    let stderr = cmd
        .forge_fuse()
        .args([
            "create",
            format!("./src/{TEMPLATE_CONTRACT}.sol:{TEMPLATE_CONTRACT}").as_str(),
            "--rpc-url",
            &rpc,
            "--tempo.access-key",
            "0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d",
            "--tempo.root-account",
            "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266",
            "--broadcast",
        ])
        .assert_failure()
        .get_output()
        .stderr_lossy();

    assert!(stderr.contains("Tempo access-key transactions cannot use CREATE"), "{stderr}");
}

// Tempo rejects keychain transactions whose first call is a CREATE, so neither a configurable
// access key nor a session, which signs with an access key, can deploy.
#[forgetest]
async fn create_rejects_configurable_access_key(cmd: _) {
    cmd.args(["create", "src/Counter.sol:Counter", "--rpc-url", "http://127.0.0.1:1"])
        .args(["--tempo.configurable-access-key", "0x1111111111111111111111111111111111111111"])
        .args(["--from", "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266", "--broadcast"])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: --tempo.configurable-access-key cannot deploy: Tempo access keys cannot sign CREATE

"#]]);

    cmd.forge_fuse()
        .args(["create", "src/Counter.sol:Counter", "--rpc-url", "http://127.0.0.1:1"])
        .args(["--tempo.session", &format!("0x{}", "11".repeat(32)), "--broadcast"])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: --tempo.session/TEMPO_SESSION_ID cannot deploy: Tempo access keys cannot sign CREATE

"#]]);
}

// `--curl` would print the configurable account lookup instead of deploying from the account.
#[forgetest]
async fn create_rejects_configurable_account_with_curl(cmd: _) {
    cmd.args(["create", "src/Counter.sol:Counter", "--rpc-url", "http://127.0.0.1:1"])
        .args(["--chain", "42431", "--curl", "--broadcast"])
        .args([
            "--private-key",
            "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        ])
        .args(["--tempo.configurable-account", "0x1111111111111111111111111111111111111111"])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: Tempo configurable accounts cannot be combined with --curl

"#]]);
}

// tests that we can deploy the template contract
#[forgetest_init]
async fn can_create_using_unlocked(prj: _, cmd: _) {
    prj.initialize_default_contracts();

    let (_api, handle) = spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();
    let dev = handle.dev_accounts().next().unwrap();

    // explicitly byte code hash for consistent checks
    prj.update_config(|c| c.bytecode_hash = BytecodeHash::None);

    // A matching Tempo Accounts entry must not change an ordinary Ethereum deployment into a
    // Tempo transaction.
    let tempo_home = tempfile::tempdir().unwrap();
    let wallet_dir = tempo_home.path().join("wallet");
    fs::create_dir_all(&wallet_dir).unwrap();
    let store = serde_json::json!({
        "tempo-cli.store": {
            "state": {
                "activeAccount": 0,
                "chainId": 31337,
                "accounts": [{"address": format!("{dev:?}")}],
                "accessKeys": [{
                    "access": format!("{dev:?}"),
                    "address": "0x70997970C51812dc3A010C7d01b50e0d17dc79C8",
                    "chainId": 31337,
                    "keyType": "secp256k1",
                    "privateKey": "0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d",
                }],
            },
        },
    });
    fs::write(wallet_dir.join("store.json"), serde_json::to_vec(&store).unwrap()).unwrap();

    cmd.forge_fuse();
    cmd.env("TEMPO_HOME", tempo_home.path());
    cmd.args([
        "create",
        format!("./src/{TEMPLATE_CONTRACT}.sol:{TEMPLATE_CONTRACT}").as_str(),
        "--rpc-url",
        rpc.as_str(),
        "--from",
        format!("{dev:?}").as_str(),
        "--unlocked",
        "--broadcast",
    ]);

    cmd.assert().stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Deployer: 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266
Deployed to: 0x5FbDB2315678afecb367f032d93F642f64180aa3
[TX_HASH]

"#]]);

    cmd.assert().stdout_eq(str![[r#"
No files changed, compilation skipped
Deployer: 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266
Deployed to: 0xe7f1725E7734CE288F8367e1Bb143E90bb3F0512
[TX_HASH]

"#]]);
}

// tests that we can deploy with constructor args
#[forgetest_init]
async fn can_create_with_constructor_args(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();
    let wallet = handle.dev_wallets().next().unwrap();
    let pk = hex::encode(wallet.credential().to_bytes());

    // explicitly byte code hash for consistent checks
    prj.update_config(|c| c.bytecode_hash = BytecodeHash::None);

    prj.add_source(
        "ConstructorContract",
        r#"
contract ConstructorContract {
    string public name;

    constructor(string memory _name) {
        name = _name;
    }
}
"#,
    );

    cmd.forge_fuse()
        .args([
            "create",
            "./src/ConstructorContract.sol:ConstructorContract",
            "--rpc-url",
            rpc.as_str(),
            "--private-key",
            pk.as_str(),
            "--broadcast",
            "--constructor-args",
            "My Constructor",
        ])
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Deployer: 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266
Deployed to: 0x5FbDB2315678afecb367f032d93F642f64180aa3
[TX_HASH]

"#]]);

    prj.add_source(
        "TupleArrayConstructorContract",
        r#"
struct Point {
    uint256 x;
    uint256 y;
}

contract TupleArrayConstructorContract {
    constructor(Point[] memory _points) {}
}
"#,
    );

    cmd.forge_fuse()
        .args([
            "create",
            "./src/TupleArrayConstructorContract.sol:TupleArrayConstructorContract",
            "--rpc-url",
            rpc.as_str(),
            "--private-key",
            pk.as_str(),
            "--broadcast",
            "--constructor-args",
            "[(1,2), (2,3), (3,4)]",
        ])
        .assert()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Deployer: 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266
Deployed to: 0xe7f1725E7734CE288F8367e1Bb143E90bb3F0512
[TX_HASH]

"#]]);
}

// <https://github.com/foundry-rs/foundry/issues/6332>
#[forgetest_init]
async fn can_create_and_call(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();
    let wallet = handle.dev_wallets().next().unwrap();
    let pk = hex::encode(wallet.credential().to_bytes());

    // explicitly byte code hash for consistent checks
    prj.update_config(|c| c.bytecode_hash = BytecodeHash::None);

    prj.add_source(
        "UniswapV2Swap",
        r#"
contract UniswapV2Swap {

    function pairInfo() public view returns (uint reserveA, uint reserveB, uint totalSupply) {
       (reserveA, reserveB, totalSupply) = (0,0,0);
    }

}
"#,
    );

    cmd.forge_fuse()
        .args([
            "create",
            "./src/UniswapV2Swap.sol:UniswapV2Swap",
            "--rpc-url",
            rpc.as_str(),
            "--private-key",
            pk.as_str(),
            "--broadcast",
        ])
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful with warnings:
Warning (2018): Function state mutability can be restricted to pure
 [FILE]:6:5:
  |
6 |     function pairInfo() public view returns (uint reserveA, uint reserveB, uint totalSupply) {
  |     ^ (Relevant source part starts here and spans across multiple lines).

Deployer: 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266
Deployed to: 0x5FbDB2315678afecb367f032d93F642f64180aa3
[TX_HASH]

"#]]);
}

// <https://github.com/foundry-rs/foundry/issues/10156>
#[forgetest]
async fn should_err_if_no_bytecode(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();

    prj.add_source(
        "AbstractCounter.sol",
        r#"
abstract contract AbstractCounter {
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

    cmd.args([
        "create",
        "./src/AbstractCounter.sol:AbstractCounter",
        "--rpc-url",
        rpc.as_str(),
        "--private-key",
        "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        "--broadcast",
    ])
    .assert_failure()
    .stderr_eq(str![[r#"
Error: no bytecode found in bin object for AbstractCounter

"#]]);
}

// Tests that `forge create` fails when the deployment transaction reverts
// <https://github.com/foundry-rs/foundry/issues/13954>
#[forgetest]
async fn flaky_should_fail_on_reverted_deployment(prj: _, cmd: _) {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let rpc = handle.http_endpoint();
    let wallet = handle.dev_wallets().next().unwrap();
    let pk = hex::encode(wallet.credential().to_bytes());

    prj.add_source(
        "RevertingContract.sol",
        r#"
contract RevertingContract {
    constructor() {
        revert("deployment failed");
    }
}
    "#,
    );

    // Use --gas-limit to bypass eth_estimateGas, which would reject the tx early.
    // This simulates chains that mine reverted txs (e.g. when gas is manually specified).
    cmd.args([
        "create",
        "./src/RevertingContract.sol:RevertingContract",
        "--rpc-url",
        rpc.as_str(),
        "--private-key",
        pk.as_str(),
        "--broadcast",
        "--gas-limit",
        "1000000",
    ])
    .assert_failure()
    .stderr_eq(str![[r#"
Error: deployment transaction failed (receipt status 0): [..]

"#]]);
}

/// `forge create --tempo.pq-key` deploys from a post-quantum key's own address. An access key of
/// another account cannot deploy.
#[forgetest_init]
async fn create_from_tempo_post_quantum_key(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    prj.update_config(|config| config.bytecode_hash = BytecodeHash::None);

    let (api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T15.into()))).await;
    let rpc = handle.http_endpoint();
    let provider = handle.http_provider();
    let contract = format!("./src/{TEMPLATE_CONTRACT}.sol:{TEMPLATE_CONTRACT}");
    let fee_token = ALPHA_USD_ADDRESS.to_string();
    let root = handle.dev_accounts().next().unwrap();

    for key_type in [PqKeyType::MlDsa65, PqKeyType::SlhDsa128s] {
        let key = PqSigningKey::random(key_type);
        let address = key.address();
        api.anvil_deal_tip20(address, ALPHA_USD_ADDRESS, U256::from(1_000_000_000_000u64))
            .await
            .unwrap();
        let uri = format!("{key_type}://{}", key.private_key());
        let args = [
            "create",
            contract.as_str(),
            "--broadcast",
            "--rpc-url",
            &rpc,
            "--tempo.fee-token",
            &fee_token,
            "--tempo.pq-key",
            &uri,
        ];

        let stdout = cmd.forge_fuse().args(args).assert_success().get_output().stdout_lossy();
        let block = provider.get_block_number().await.unwrap();
        let receipt = provider.get_block_receipts(block.into()).await.unwrap().unwrap();
        let receipt = receipt.last().unwrap();
        assert!(receipt.status());
        assert_eq!(receipt.from(), address);
        let deployed = receipt.contract_address().expect("a deployment");
        assert_data_eq!(
            stdout,
            format!("...\nDeployer: {address}\nDeployed to: {deployed}\nTransaction hash: [..]\n")
        );
        assert!(!provider.get_code_at(deployed).await.unwrap().is_empty());

        cmd.forge_fuse().args(args).args(["--from", &root.to_string()]).assert_failure().stderr_eq(
            format!(
                "Error: {address} cannot deploy as an access key of {root}: Tempo access keys \
                 cannot sign CREATE\n"
            ),
        );
        cmd.forge_fuse()
            .args(args)
            .args(["--from", &root.to_string(), "--unlocked"])
            .assert_failure()
            .stderr_eq("Error: --tempo.pq-key cannot be combined with --unlocked or --browser\n");
    }
}

/// `forge create` deploys from a 2-of-3 Tempo configurable account, signed by two local owners:
/// the first deployment registers the account with `--tempo.config`, and a later one detects it
/// from the chain. The estimate models both approvals, and one owner alone fails clearly. A
/// keystore that `cast wallet new` linked to a configurable account deploys from the account.
#[forgetest_init]
async fn create_from_tempo_configurable_account(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    prj.update_config(|config| config.bytecode_hash = BytecodeHash::None);

    let (api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T14.into()))).await;
    let rpc = handle.http_endpoint();
    let provider = handle.http_provider();
    let (account, config, keys) = tempo_two_of_three_account();
    api.anvil_deal_tip20(account, ALPHA_USD_ADDRESS, U256::from(1_000_000_000_000u64))
        .await
        .unwrap();
    let contract = format!("./src/{TEMPLATE_CONTRACT}.sol:{TEMPLATE_CONTRACT}");
    let (account_arg, fee_token) = (account.to_string(), ALPHA_USD_ADDRESS.to_string());
    let owner = |key: &str| format!("private-key://{key}");

    let mut deploy = |args: &[&str]| {
        cmd.forge_fuse()
            .args(["create", &contract, "--broadcast", "--rpc-url", &rpc])
            .args(["--from", &account_arg, "--tempo.fee-token", &fee_token])
            .args(args);
        cmd.assert_success().get_output().stdout_lossy()
    };
    for args in [
        vec![
            "--private-key",
            &keys[0],
            "--tempo.owner",
            &owner(&keys[2]),
            "--tempo.config",
            &config,
        ],
        vec!["--private-key", &keys[1], "--tempo.owner", &owner(&keys[0])],
    ] {
        let stdout = deploy(&args);
        let block = provider.get_block_number().await.unwrap();
        let receipt = provider.get_block_receipts(block.into()).await.unwrap().unwrap();
        let receipt = receipt.last().unwrap();
        assert!(receipt.status());
        assert_eq!(receipt.from(), account);
        let deployed = receipt.contract_address().expect("a deployment");
        assert_data_eq!(
            stdout,
            format!("...\nDeployer: {account}\nDeployed to: {deployed}\nTransaction hash: [..]\n")
        );
        assert!(!provider.get_code_at(deployed).await.unwrap().is_empty());
        let tx = provider.get_transaction_by_hash(receipt.transaction_hash()).await.unwrap();
        assert_eq!(tx.unwrap().gas_limit(), receipt.gas_used());
    }

    cmd.forge_fuse().args(["create", &contract, "--broadcast", "--rpc-url", &rpc]).args([
        "--from",
        &account_arg,
        "--tempo.fee-token",
        &fee_token,
        "--private-key",
        &keys[0],
    ]);
    let [low, mid, high] = [&keys[0], &keys[1], &keys[2]]
        .map(|key| PrivateKeySigner::from_str(key).unwrap().address());
    cmd.assert_failure().stderr_eq(format!(
        "Error: {account} is a Tempo configurable account that needs owner weight 2, but the local \
         owner keys {low} reach weight 1. Its owners are {low} (weight 1), {mid} (weight 1), \
         {high} (weight 1). forge create needs the owner keys locally: pass the other owners with \
         --tempo.owner, or keep them in the Tempo Accounts store.\n"
    ));

    // With a keystore that `cast wallet new` linked to a configurable account, `forge create`
    // deploys from the account, and `--eoa` deploys from the key. The local chain ID does not
    // identify Tempo, so without a `--tempo.*` option the node is asked. A configured Tempo network
    // does not turn that off, while another one does, and an Ethereum node deploys from the key.
    let (keystore, account, owner) = tempo_linked_keystore(prj.root());
    for address in [account, owner] {
        for token in [ALPHA_USD_ADDRESS, PATH_USD_ADDRESS] {
            api.anvil_deal_tip20(address, token, U256::from(1_000_000_000_000u64)).await.unwrap();
        }
    }
    let (eth_api, eth) = spawn(NodeConfig::test()).await;
    eth_api.anvil_set_balance(owner, U256::from(10).pow(U256::from(18))).await.unwrap();
    let fee_token = ["--tempo.fee-token", fee_token.as_str()];
    for (node, network, extra, deployer) in [
        (&handle, None, &fee_token[..], account),
        (&handle, None, &[&fee_token[..], &["--eoa"]].concat(), owner),
        (&handle, None, &[], account),
        (&handle, None, &["--eoa"], owner),
        (&handle, Some("tempo"), &[], account),
        (&handle, Some("ethereum"), &[], owner),
        (&eth, None, &[], owner),
    ] {
        let provider = node.http_provider();
        cmd.forge_fuse();
        if let Some(network) = network {
            cmd.env("FOUNDRY_NETWORK", network);
        }
        cmd.args(["create", &contract, "--broadcast", "--rpc-url", &node.http_endpoint()])
            .args(["--keystore", keystore.to_str().unwrap(), "--password", "keystorepassword"])
            .args(extra);
        let stdout = cmd.assert_success().get_output().stdout_lossy();
        let block = provider.get_block_number().await.unwrap();
        let receipt = provider.get_block_receipts(block.into()).await.unwrap().unwrap();
        let receipt = receipt.last().unwrap();
        assert_eq!(receipt.from(), deployer);
        let deployed = receipt.contract_address().expect("a deployment");
        assert_data_eq!(
            stdout,
            format!("...\nDeployer: {deployer}\nDeployed to: {deployed}\nTransaction hash: [..]\n")
        );
    }
}

#[forgetest]
async fn create_json_warns_about_absolute_metadata_paths(prj: _, cmd: _) {
    prj.add_source("Root.sol", "contract Root {}\n");
    let external = tempfile::tempdir().unwrap();
    prj.update_config(|config| {
        config.remappings.push(
            Remapping {
                context: None,
                name: "unused/".into(),
                path: external.path().display().to_string(),
            }
            .into(),
        );
    });
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let wallet = handle.dev_wallets().next().unwrap();
    let pk = hex::encode(wallet.credential().to_bytes());
    cmd.args(["create", "src/Root.sol:Root", "--json", "--rpc-url"])
        .arg(handle.http_endpoint())
        .args(["--private-key", &pk])
        .assert_json_stdout_with_status(true, str![[r#"
{
  "contract": "Root",
  "transaction": {
    "from": "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266",
    "to": null,
    "maxFeePerGas": "0x77359401",
    "maxPriorityFeePerGas": "0x1",
    "gas": "[..]",
    "input": "[..]",
    "nonce": "0x0",
    "chainId": "0x7a69"
  },
  "abi": []
}
"#]])
        .stderr_eq(str![[r#"
Warning: Solidity metadata contains absolute filesystem paths that may reveal information about your local system when published. Review the metadata before sharing or verifying these artifacts.

"#]]);
}

// Foundry knows no hardfork schedule for a local Tempo chain, so the 30M transaction cap that keeps
// a gas estimate margin sendable comes from the node. Anvil lifts the cap by default, so the test
// checks the gas limit sent rather than a rejection.
#[forgetest]
async fn create_caps_gas_margin_on_unscheduled_tempo_chain(prj: _, cmd: _) {
    prj.add_source("LargeRuntime.sol", &generate_large_runtime_contract(24_000));
    let (_api, handle) = spawn(NodeConfig::test_tempo().with_gas_limit(Some(500_000_000))).await;
    let wallet = handle.dev_wallets().next().unwrap();
    let pk = hex::encode(wallet.credential().to_bytes());
    cmd.args(["create", "src/LargeRuntime.sol:LargeRuntime", "--json", "--rpc-url"])
        .arg(handle.http_endpoint())
        .args(["--private-key", &pk, "--gas-estimate-multiplier", "130"]);
    let output: Value = serde_json::from_str(&cmd.assert_success().get_output().stdout_lossy())
        .expect("forge create prints the transaction as JSON");
    assert_eq!(output["transaction"]["gas"], "0x1c9c380");
}

// A chain ID of 31337 does not identify Tempo, so only the configured `network` selects the Tempo
// path, which explains an unfunded deployer's fee-token balance like `cast send`.
#[forgetest_init]
async fn create_uses_configured_tempo_network_on_local_chain(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let pk = hex::encode_prefixed(PrivateKeySigner::random().credential().to_bytes());
    let create = |cmd: &mut foundry_test_utils::TestCommand| {
        cmd.forge_fuse()
            .args(["create", &format!("./src/{TEMPLATE_CONTRACT}.sol:{TEMPLATE_CONTRACT}")])
            .args(["--rpc-url", &handle.http_endpoint(), "--private-key", &pk, "--broadcast"])
            .assert_failure()
    };

    prj.update_config(|config| {
        config.networks = foundry_evm_networks::NetworkVariant::Tempo.into()
    });
    create(&mut cmd).stderr_eq(str![[r#"
Error: Failed to estimate gas: the Tempo fee payer [..] holds 0 PathUSD (0x20C0000000000000000000000000000000000000) and 0 OUSD (0x20c0000000000000000000006a37DA5C996874BE), not enough for the transaction fee. Fund it, or pass --tempo.fee-token with a USD TIP-20 it holds; on a testnet, `cast rpc tempo_fundAddress [..]` mints test fee tokens

Context:
- [..]gas required exceeds allowance[..]

"#]]);

    // Without a configured network the deployment stays on the Ethereum path.
    prj.update_config(|config| config.networks = Default::default());
    create(&mut cmd).stderr_eq(str![[r#"
Error: server returned an error response: error code -32003: Out of gas: gas required exceeds allowance: 0

"#]]);

    // An explicit non-Tempo network rejects Tempo options before a funded deployer sends anything.
    prj.update_config(|config| {
        config.networks = foundry_evm_networks::NetworkVariant::Ethereum.into();
    });
    let funded = handle.dev_wallets().next().unwrap();
    cmd.forge_fuse()
        .args(["create", &format!("./src/{TEMPLATE_CONTRACT}.sol:{TEMPLATE_CONTRACT}")])
        .args(["--rpc-url", &handle.http_endpoint(), "--broadcast", "--private-key"])
        .arg(hex::encode_prefixed(funded.credential().to_bytes()))
        .args(["--tempo.fee-token", &ALPHA_USD_ADDRESS.to_string()])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: Tempo transaction options conflict with configured network `ethereum`

"#]]);
    let nonce = handle.http_provider().get_transaction_count(funded.address()).await.unwrap();
    assert_eq!(nonce, 0);
}

// A `chain_id` in foundry.toml configures tests, not deployments: only `--chain` overrides the
// chain ID that `forge create` reads from the RPC and signs for.
#[forgetest_init]
async fn create_signs_for_rpc_chain_despite_configured_chain_id(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    prj.update_config(|config| config.chain = Some(1u64.into()));
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let pk = hex::encode(handle.dev_wallets().next().unwrap().credential().to_bytes());
    let output = cmd
        .args(["create", &format!("./src/{TEMPLATE_CONTRACT}.sol:{TEMPLATE_CONTRACT}")])
        .args(["--rpc-url", &handle.http_endpoint(), "--private-key", &pk, "--broadcast", "--json"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let output: Value = serde_json::from_str(output.trim()).unwrap();
    let hash = output["transactionHash"].as_str().unwrap().parse().unwrap();
    let tx = handle.http_provider().get_transaction_by_hash(hash).await.unwrap().unwrap();
    assert_eq!(tx.chain_id(), Some(31337));
}

// Only a Tempo node serves the fee manager, so a configured Tempo network on another node fails
// before signing instead of after broadcasting.
#[forgetest_init]
async fn create_rejects_configured_tempo_network_on_non_tempo_rpc(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    prj.update_config(|config| {
        config.networks = foundry_evm_networks::NetworkVariant::Tempo.into()
    });
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let wallet = handle.dev_wallets().next().unwrap();
    cmd.args(["create", &format!("./src/{TEMPLATE_CONTRACT}.sol:{TEMPLATE_CONTRACT}")])
        .args(["--rpc-url", &handle.http_endpoint(), "--broadcast", "--private-key"])
        .arg(hex::encode(wallet.credential().to_bytes()))
        .assert_failure()
        .stderr_eq(str![[r#"
Error: configured network `tempo`, but the RPC (chain 31337) is not a Tempo node; drop `network` or point at a Tempo RPC

Context:
- Error #0: failed to decode Tempo fee token lookup
- Error #1: ABI decoding failed: buffer overrun while deserializing

"#]]);
    let nonce = handle.http_provider().get_transaction_count(wallet.address()).await.unwrap();
    assert_eq!(nonce, 0);
}

// The node signs an unlocked deployment, so the Tempo Accounts store must not supply an access key,
// even one for another chain, when a configured Tempo network keeps `--from`.
#[forgetest_init]
async fn create_unlocked_ignores_tempo_accounts_on_configured_tempo(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    prj.update_config(|config| {
        config.networks = foundry_evm_networks::NetworkVariant::Tempo.into()
    });
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let dev = handle.dev_accounts().next().unwrap();
    let tempo_home = tempfile::tempdir().unwrap();
    let wallet_dir = tempo_home.path().join("wallet");
    fs::create_dir_all(&wallet_dir).unwrap();
    let store = serde_json::json!({
        "tempo-cli.store": {
            "state": {
                "activeAccount": 0,
                "chainId": 4217,
                "accounts": [{"address": format!("{dev:?}")}],
                "accessKeys": [{
                    "access": format!("{dev:?}"),
                    "address": "0x70997970C51812dc3A010C7d01b50e0d17dc79C8",
                    "chainId": 4217,
                    "keyType": "secp256k1",
                    "privateKey": "0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d",
                }],
            },
        },
    });
    fs::write(wallet_dir.join("store.json"), serde_json::to_vec(&store).unwrap()).unwrap();
    cmd.env("TEMPO_HOME", tempo_home.path());
    let output = cmd
        .args(["create", &format!("./src/{TEMPLATE_CONTRACT}.sol:{TEMPLATE_CONTRACT}")])
        .args(["--rpc-url", &handle.http_endpoint(), "--from", &format!("{dev:?}")])
        .args(["--unlocked", "--broadcast", "--json"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let output: Value = serde_json::from_str(output.trim()).unwrap();
    assert_eq!(
        output["deployer"].as_str().unwrap().parse::<alloy_primitives::Address>().unwrap(),
        dev
    );
}

// An explicit Tempo access key requires Tempo like any other Tempo option, so it conflicts with an
// explicit non-Tempo network before anything is signed.
#[forgetest_init]
async fn create_rejects_tempo_access_key_on_configured_ethereum(prj: _, cmd: _) {
    prj.initialize_default_contracts();
    prj.update_config(|config| {
        config.networks = foundry_evm_networks::NetworkVariant::Ethereum.into();
    });
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let root = handle.dev_accounts().next().unwrap();
    cmd.args(["create", &format!("./src/{TEMPLATE_CONTRACT}.sol:{TEMPLATE_CONTRACT}")])
        .args(["--rpc-url", &handle.http_endpoint(), "--broadcast", "--tempo.access-key"])
        .arg("0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d")
        .args(["--tempo.root-account", &format!("{root:?}")])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: Tempo transaction options conflict with configured network `ethereum`

"#]]);
    let nonce = handle.http_provider().get_transaction_count(root).await.unwrap();
    assert_eq!(nonce, 0);
}
