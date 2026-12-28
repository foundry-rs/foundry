//! CLI tests for run commands.

use super::*;
use alloy_primitives::bytes;
use alloy_signer::SignerSync;
use anvil::eth::pool::transactions::TransactionOrder;
use foundry_common::HYPERLIQUID_SYSTEM_ADDRESS;
use foundry_compilers::artifacts::BytecodeHash;
use foundry_test_utils::rpc::{spawn_rpc_proxy_canned_method, spawn_rpc_proxy_mapping_method};

// <https://github.com/foundry-rs/foundry/issues/2705>
#[casttest]
fn run_succeeds(cmd: _) {
    let rpc = next_http_archive_rpc_url();
    cmd.args([
        "run",
        "-v",
        "0x2d951c5c95d374263ca99ad9c20c9797fc714330a8037429a3aa4c83d456f845",
        "--quick",
        "--rpc-url",
        rpc.as_str(),
    ])
    .assert_success()
    .stdout_eq(str![[r#"
...
Transaction successfully executed.
[GAS]

"#]]);
}

// Regression test: pre-Berlin tx (block 12243999) must use Istanbul gas costs.
// Without correct hardfork resolution, this tx OOGs under Prague/Berlin cold SLOAD costs.
#[casttest]
fn run_pre_berlin_tx_uses_correct_spec(cmd: _) {
    let rpc = next_http_archive_rpc_url();
    cmd.args([
        "run",
        "-v",
        "0xbb4dece05b8d41a2f79475f76daccf7abdd816f6813897cd02ef8509205ebecb",
        "--quick",
        "--rpc-url",
        rpc.as_str(),
    ])
    .assert_success()
    .stdout_eq(str![[r#"
...
Transaction successfully executed.
[GAS]

"#]]);
}

// Tests that `cast --disable-block-gas-limit` commands are working correctly for BSC
// <https://github.com/foundry-rs/foundry/pull/9996>
// Equivalent transaction on Binance Smart Chain Testnet:
// <https://testnet.bscscan.com/tx/0x0db4f279fc4d47dca1e6ace180f45f50c5bf12e2b968f210c217f57031e02744>
#[casttest]
#[expect(clippy::disallowed_macros, reason = "skips have to be visible in the test log")]
fn run_replays_transaction_over_block_gas_limit(cmd: _) {
    let bsc_testnet_rpc_url = next_rpc_endpoint(NamedChain::BinanceSmartChainTestnet);

    let latest_block_json: serde_json::Value = serde_json::from_str(
        &cmd.args(["block", "--rpc-url", bsc_testnet_rpc_url.as_str(), "--json"])
            .assert_success()
            .get_output()
            .stdout_lossy(),
    )
    .expect("Failed to parse latest block");

    let latest_excessive_gas_limit_tx =
        latest_block_json["transactions"].as_array().and_then(|txs| {
            txs.iter()
                .find(|tx| tx.get("gas").and_then(|gas| gas.as_str()) == Some("0x7fffffffffffffff"))
        });

    match latest_excessive_gas_limit_tx {
        Some(tx) => {
            let tx_hash =
                tx.get("hash").and_then(|h| h.as_str()).expect("Transaction missing hash");

            // The chain accepted this transaction even though its gas limit exceeds the block
            // gas limit, so replay must not re-apply the check.
            cmd.cast_fuse()
                .args(["run", "-v", tx_hash, "--quick", "--rpc-url", bsc_testnet_rpc_url.as_str()])
                .assert_success()
                .stdout_eq(str![[r#"
...
Transaction successfully executed.
[GAS]

"#]]);

            // `--disable-block-gas-limit` is now implied and must not change the outcome.
            cmd.cast_fuse()
                .args([
                    "run",
                    "-v",
                    tx_hash,
                    "--quick",
                    "--rpc-url",
                    bsc_testnet_rpc_url.as_str(),
                    "--disable-block-gas-limit",
                ])
                .assert_success()
                .stdout_eq(str![[r#"
...
Transaction successfully executed.
[GAS]

"#]]);
        }
        None => {
            eprintln!(
                "Skipping test: No transaction with gas = 0x7fffffffffffffff found in the latest block."
            );
        }
    }
}

// <https://github.com/foundry-rs/foundry/issues/10699>
#[forgetest]
async fn cast_run_uses_chain_rpc_endpoint(prj: _, cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test().with_chain_id(Some(1u64))).await;
    let endpoint = handle.http_endpoint();
    let provider = handle.http_provider();
    let sender = handle.dev_wallets().next().unwrap().address();
    let receipt = provider
        .send_transaction(
            TransactionRequest::default()
                .from(sender)
                .to(address!("000000000000000000000000000000000000dEaD"))
                .value(U256::ONE)
                .into(),
        )
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();

    fs::write(
        prj.root().join("foundry.toml"),
        r#"[rpc_endpoints]
mainnet = "${CAST_RUN_MAINNET_RPC_URL}"
"#,
    )
    .unwrap();

    cmd.cast_fuse();
    cmd.set_current_dir(prj.root());
    cmd.env("CAST_RUN_MAINNET_RPC_URL", endpoint);
    cmd.unset_env("ETH_RPC_URL");
    cmd.args(["run", &receipt.transaction_hash.to_string(), "--chain", "mainnet", "--quick"])
        .assert_success();
}

// Without BAL support, `cast run` replays the block even on a node that supports the debug API.
// The prestate tracer must be explicitly opted into via `--prestate-tracer`.
#[forgetest]
async fn cast_run_default_uses_block_replay(prj: _, cmd: _) {
    let (api, handle) = anvil::spawn(NodeConfig::test()).await;
    let endpoint = handle.http_endpoint();
    let tx_hash = deploy_counter_and_set_number(&prj, &mut cmd, &api, &endpoint).await;

    cmd.cast_fuse()
        .args(["run", format!("{tx_hash}").as_str(), "--rpc-url", &endpoint])
        .assert_success()
        .stdout_eq(str![[r#"
Traces:
  [..] 0x5FbDB2315678afecb367f032d93F642f64180aa3::setNumber(111)
    └─ ← [Stop]


Transaction successfully executed.
[GAS]

"#]])
        .stderr_eq(str![[r#"
...
Executing previous transactions from the block.
...

"#]]);
}

// tests cast can decode external libraries traces with project cached selectors
#[forgetest_init]
async fn flaky_decode_external_libraries_with_cached_selectors(prj: _, cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;

    prj.add_source(
        "ExternalLib",
        r#"
import "./CounterInExternalLib.sol";
library ExternalLib {
    function updateCounterInExternalLib(CounterInExternalLib.Info storage counterInfo, uint256 counter) public {
        counterInfo.counter = counter + 1;
    }
}
   "#,
    );
    prj.add_source(
        "CounterInExternalLib",
        r#"
import "./ExternalLib.sol";
contract CounterInExternalLib {
    struct Info {
        uint256 counter;
    }
    Info info;
    constructor() {
        ExternalLib.updateCounterInExternalLib(info, 100);
    }
}
   "#,
    );
    prj.add_script(
        "CounterInExternalLibScript",
        r#"
import "forge-std/Script.sol";
import {CounterInExternalLib} from "../src/CounterInExternalLib.sol";
contract CounterInExternalLibScript is Script {
    function run() public {
        vm.startBroadcast();
        new CounterInExternalLib();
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
        "CounterInExternalLibScript",
    ])
    .assert_success();

    // Automining may put the library and contract deployments in separate blocks.
    let broadcast: serde_json::Value = foundry_common::fs::read_json_file(
        &prj.root().join("broadcast/CounterInExternalLibScript.sol/31337/run-latest.json"),
    )
    .unwrap();
    let tx_hash = broadcast["transactions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tx| tx["contractName"] == "CounterInExternalLib")
        .expect("contract deployment transaction")["hash"]
        .as_str()
        .expect("contract deployment transaction hash");

    // Build and cache project selectors.
    cmd.forge_fuse().args(["build"]).assert_success();
    cmd.forge_fuse().args(["selectors", "cache"]).assert_success();
    // Assert cast with local artifacts can decode external lib signature.
    cmd.cast_fuse()
        .args(["run", tx_hash, "--rpc-url", &handle.http_endpoint()])
        .assert_success()
        .stdout_eq(str![[r#"
...
Traces:
  [..] → new <unknown>@0xe7f1725E7734CE288F8367e1Bb143E90bb3F0512
    ├─ [..] [..]::updateCounterInExternalLib(0, 100) [delegatecall]
    │   └─ ← [Stop]
    └─ ← [Return] [..] bytes of code


Transaction successfully executed.
[GAS]

"#]]);
}

// https://github.com/foundry-rs/foundry/issues/9541
#[forgetest]
async fn flaky_cast_run_impersonated_tx(cmd: _) {
    let (_api, handle) = anvil::spawn(
        NodeConfig::test()
            .with_auto_impersonate(true)
            .with_eth_rpc_url(Some("https://sepolia.base.org")),
    )
    .await;

    let http_endpoint = handle.http_endpoint();

    let provider = ProviderBuilder::new().connect_http(http_endpoint.parse().unwrap());

    // send impersonated tx
    let tx = TransactionRequest::default()
        .with_from(address!("0x041563c07028Fc89106788185763Fc73028e8511"))
        .with_to(address!("0xF38aA5909D89F5d98fCeA857e708F6a6033f6CF8"))
        .with_input(bytes!(
            "0x60fe47b1000000000000000000000000000000000000000000000000000000000000000c"
        ));

    let receipt = provider.send_transaction(tx).await.unwrap().get_receipt().await.unwrap();

    assert!(receipt.status());

    // run impersonated tx
    cmd.cast_fuse()
        .args(["run", &receipt.transaction_hash.to_string(), "--rpc-url", &http_endpoint])
        .assert_success();
}

// <https://github.com/foundry-rs/foundry/issues/10553>
// <https://basescan.org/tx/0x17b2de59ebd7dfd2452a3638a16737b6b65ae816c1c5571631dc0d80b63c41de>
#[casttest]
fn flaky_osaka_can_run_p256_precompile(cmd: _) {
    cmd.args([
    "run",
    "0x17b2de59ebd7dfd2452a3638a16737b6b65ae816c1c5571631dc0d80b63c41de",
    "--rpc-url",
    next_rpc_endpoint(NamedChain::Base).as_str(),
    "--quick",
    "--evm-version",
    "osaka",
])
.assert_success()
.stdout_eq(str![[r#"
Traces:
  [..] 0xc2FF493F28e894742b968A7DB5D3F21F0aD80C6c::execute(0x0000000000000000000000000000000000000000000000000000000000000020000000000000000000000000a12384c5e52fd646e7bc7f6b3b33a605651f566e000000000000000000000000000000000000000000000000000000000000020000000000000000000000000000000000000000000000000000000000000000170000000000000000000000000000000000000000000000000000000000000000000000000000000000000000833589fcd6edb6e08f4c7c32d4f71b54bda02913000000000000000000000000000000000000000000000000000000000000060f000000000000000000000000000000000000000000000000000000000000060f0000000000000000000000000000000000000000000000000000000000036cd000000000000000000000000000000000000000000000000000000000000003000000000000000000000000000000000000000000000000000000000000000320000000000000000000000000000000000000000000000000000000000000060f000000000000000000000000000000000000000000000000000000000000060f000000000000000000000000327a25ad5cfe5c4d4339c1a4267d4a83e8c93312000000000000000000000000000000000000000000000000000000000000034000000000000000000000000000000000000000000000000000000000000005a00000000000000000000000000b55b053230e4effb6609de652fca73fd1c2980400000000000000000000000000000000000000000000000000000000000000e00000000000000000000000000000000000000000000000000000000000000020000000000000000000000000000000000000000000000000000000000000000100000000000000000000000000000000000000000000000000000000000000200000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000600000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000221000000000000000000000000000000000000000000000000000000000000002000000000000000000000000000000000000000000000000000000000000000c000000000000000000000000000000000000000000000000000000000000001200000000000000000000000000000000000000000000000000000000000000001000000000000000000000000000000000000000000000000000000000000006cdd519280ec730727f07aa36550bde31a1d5f3097818f3425c2f083ed33a91f080fa2afac0071f6e1af9a0e9c09b851bf01e68bc8a1c1f89f686c48205762f92500000000000000000000000000000000000000000000000000000000000000244242424242424242424242424242424242424242424242424242424242424242010000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000827b226368616c6c656e6765223a224b51704d51446e7841757a726f68522d483878472d5a536b625249702d76515f5f5f4a714259357a655038222c2263726f73734f726967696e223a66616c73652c226f726967696e223a2268747470732f2f6974686163612e78797a222c2274797065223a22776562617574686e2e676574227d0000000000000000000000000000000000000000000000000000000000001bde17b8de18819c9eb86cefc3920ddb5d3d4254de276e3d6e18dd2b399f732b00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000)
    ├─ [2241] 0xA12384c5E52fD646E7BC7F6B3b33A605651F566E::fallback(00) [staticcall]
    │   └─ ← [Return] 0x0000000000000000000000000b55b053230e4effb6609de652fca73fd1c29804
    ├─ [9750] FiatTokenProxy::fallback(0xA12384c5E52fD646E7BC7F6B3b33A605651F566E) [staticcall]
    │   ├─ [2553] FiatTokenV2_2::balanceOf(0xA12384c5E52fD646E7BC7F6B3b33A605651F566E) [delegatecall]
    │   │   └─ ← [Return] 62393 [6.239e4]
    │   └─ ← [Return] 62393 [6.239e4]
    ├─ [..] 0xc2FF493F28e894742b968A7DB5D3F21F0aD80C6c::[..]()
    │   ├─ [..] 0xA12384c5E52fD646E7BC7F6B3b33A605651F566E::unwrapAndValidateSignature(0x290a4c4039f102eceba2147e1fcc46f994a46d1229faf43ffff26a058e7378ff, 0x000000000000000000000000000000000000000000000000000000000000002000000000000000000000000000000000000000000000000000000000000000c000000000000000000000000000000000000000000000000000000000000001200000000000000000000000000000000000000000000000000000000000000001000000000000000000000000000000000000000000000000000000000000006cdd519280ec730727f07aa36550bde31a1d5f3097818f3425c2f083ed33a91f080fa2afac0071f6e1af9a0e9c09b851bf01e68bc8a1c1f89f686c48205762f92500000000000000000000000000000000000000000000000000000000000000244242424242424242424242424242424242424242424242424242424242424242010000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000827b226368616c6c656e6765223a224b51704d51446e7841757a726f68522d483878472d5a536b625249702d76515f5f5f4a714259357a655038222c2263726f73734f726967696e223a66616c73652c226f726967696e223a2268747470732f2f6974686163612e78797a222c2274797065223a22776562617574686e2e676574227d0000000000000000000000000000000000000000000000000000000000001bde17b8de18819c9eb86cefc3920ddb5d3d4254de276e3d6e18dd2b399f732b00) [staticcall]
    │   │   ├─ [..] 0x0B55b053230E4EFFb6609de652fCa73Fd1C29804::unwrapAndValidateSignature(0x290a4c4039f102eceba2147e1fcc46f994a46d1229faf43ffff26a058e7378ff, 0x000000000000000000000000000000000000000000000000000000000000002000000000000000000000000000000000000000000000000000000000000000c000000000000000000000000000000000000000000000000000000000000001200000000000000000000000000000000000000000000000000000000000000001000000000000000000000000000000000000000000000000000000000000006cdd519280ec730727f07aa36550bde31a1d5f3097818f3425c2f083ed33a91f080fa2afac0071f6e1af9a0e9c09b851bf01e68bc8a1c1f89f686c48205762f92500000000000000000000000000000000000000000000000000000000000000244242424242424242424242424242424242424242424242424242424242424242010000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000827b226368616c6c656e6765223a224b51704d51446e7841757a726f68522d483878472d5a536b625249702d76515f5f5f4a714259357a655038222c2263726f73734f726967696e223a66616c73652c226f726967696e223a2268747470732f2f6974686163612e78797a222c2274797065223a22776562617574686e2e676574227d0000000000000000000000000000000000000000000000000000000000001bde17b8de18819c9eb86cefc3920ddb5d3d4254de276e3d6e18dd2b399f732b00) [delegatecall]
    │   │   │   ├─ [2369] 0xc2FF493F28e894742b968A7DB5D3F21F0aD80C6c::pauseFlag() [staticcall]
    │   │   │   │   └─ ← [Return] 0x0000000000000000000000000000000000000000000000000000000000000000
    │   │   │   ├─ [120] PRECOMPILES::sha256(0x7b226368616c6c656e6765223a224b51704d51446e7841757a726f68522d483878472d5a536b625249702d76515f5f5f4a714259357a655038222c2263726f73734f726967696e223a66616c73652c226f726967696e223a2268747470732f2f6974686163612e78797a222c2274797065223a22776562617574686e2e676574227d) [staticcall]
    │   │   │   │   └─ ← [Return] 0xc13089327d3c20c0ce35f2f058c423de29977e6950e406c095e366a8fabd463f
    │   │   │   ├─ [96] PRECOMPILES::sha256(0x424242424242424242424242424242424242424242424242424242424242424201000000c13089327d3c20c0ce35f2f058c423de29977e6950e406c095e366a8fabd463f) [staticcall]
    │   │   │   │   └─ ← [Return] 0xc544bd9a4ea526dda3a008f43c21b6f0be3031b1ff71832b9876915dc91deea0
    │   │   │   ├─ [..] PRECOMPILES::p256Verify(0xc544bd9a4ea526dda3a008f43c21b6f0be3031b1ff71832b9876915dc91deea0, 100105265279889746367868033207795503835004638867404470555471132548343465058056, 7072134396011491412722047857354424388694374548663828422239323654972225288485, 86541895207843662984465061939919839471417016180185784541173973900783506472007, 70542876722349398371292179791476581686494250953390952520841573290937254949513) [staticcall]
    │   │   │   │   └─ ← [Return] true
    │   │   │   └─ ← [Return] 0x00000000000000000000000000000000000000000000000000000000000000011bde17b8de18819c9eb86cefc3920ddb5d3d4254de276e3d6e18dd2b399f732b
    │   │   └─ ← [Return] 0x00000000000000000000000000000000000000000000000000000000000000011bde17b8de18819c9eb86cefc3920ddb5d3d4254de276e3d6e18dd2b399f732b
    │   ├─ [..] 0xA12384c5E52fD646E7BC7F6B3b33A605651F566E::checkAndIncrementNonce(23)
    │   │   ├─ [..] 0x0B55b053230E4EFFb6609de652fCa73Fd1C29804::checkAndIncrementNonce(23) [delegatecall]
    │   │   │   └─ ← [Stop]
    │   │   └─ ← [Return]
    │   ├─ [3250] FiatTokenProxy::fallback(0x327a25aD5Cfe5c4D4339C1A4267D4a83E8c93312) [staticcall]
    │   │   ├─ [2553] FiatTokenV2_2::balanceOf(0x327a25aD5Cfe5c4D4339C1A4267D4a83E8c93312) [delegatecall]
    │   │   │   └─ ← [Return] 38539 [3.853e4]
    │   │   └─ ← [Return] 38539 [3.853e4]
    │   ├─ [16411] 0xA12384c5E52fD646E7BC7F6B3b33A605651F566E::pay(1551, 0x1bde17b8de18819c9eb86cefc3920ddb5d3d4254de276e3d6e18dd2b399f732b, 0x290a4c4039f102eceba2147e1fcc46f994a46d1229faf43ffff26a058e7378ff, 0x0000000000000000000000000000000000000000000000000000000000000020000000000000000000000000a12384c5e52fd646e7bc7f6b3b33a605651f566e000000000000000000000000000000000000000000000000000000000000020000000000000000000000000000000000000000000000000000000000000000170000000000000000000000000000000000000000000000000000000000000000000000000000000000000000833589fcd6edb6e08f4c7c32d4f71b54bda02913000000000000000000000000000000000000000000000000000000000000060f000000000000000000000000000000000000000000000000000000000000060f0000000000000000000000000000000000000000000000000000000000036cd000000000000000000000000000000000000000000000000000000000000003000000000000000000000000000000000000000000000000000000000000000320000000000000000000000000000000000000000000000000000000000000060f000000000000000000000000000000000000000000000000000000000000060f000000000000000000000000327a25ad5cfe5c4d4339c1a4267d4a83e8c93312000000000000000000000000000000000000000000000000000000000000034000000000000000000000000000000000000000000000000000000000000005a00000000000000000000000000b55b053230e4effb6609de652fca73fd1c2980400000000000000000000000000000000000000000000000000000000000000e00000000000000000000000000000000000000000000000000000000000000020000000000000000000000000000000000000000000000000000000000000000100000000000000000000000000000000000000000000000000000000000000200000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000600000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000221000000000000000000000000000000000000000000000000000000000000002000000000000000000000000000000000000000000000000000000000000000c000000000000000000000000000000000000000000000000000000000000001200000000000000000000000000000000000000000000000000000000000000001000000000000000000000000000000000000000000000000000000000000006cdd519280ec730727f07aa36550bde31a1d5f3097818f3425c2f083ed33a91f080fa2afac0071f6e1af9a0e9c09b851bf01e68bc8a1c1f89f686c48205762f92500000000000000000000000000000000000000000000000000000000000000244242424242424242424242424242424242424242424242424242424242424242010000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000827b226368616c6c656e6765223a224b51704d51446e7841757a726f68522d483878472d5a536b625249702d76515f5f5f4a714259357a655038222c2263726f73734f726967696e223a66616c73652c226f726967696e223a2268747470732f2f6974686163612e78797a222c2274797065223a22776562617574686e2e676574227d0000000000000000000000000000000000000000000000000000000000001bde17b8de18819c9eb86cefc3920ddb5d3d4254de276e3d6e18dd2b399f732b000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000)
    │   │   ├─ [15711] 0x0B55b053230E4EFFb6609de652fCa73Fd1C29804::pay(1551, 0x1bde17b8de18819c9eb86cefc3920ddb5d3d4254de276e3d6e18dd2b399f732b, 0x290a4c4039f102eceba2147e1fcc46f994a46d1229faf43ffff26a058e7378ff, 0x0000000000000000000000000000000000000000000000000000000000000020000000000000000000000000a12384c5e52fd646e7bc7f6b3b33a605651f566e000000000000000000000000000000000000000000000000000000000000020000000000000000000000000000000000000000000000000000000000000000170000000000000000000000000000000000000000000000000000000000000000000000000000000000000000833589fcd6edb6e08f4c7c32d4f71b54bda02913000000000000000000000000000000000000000000000000000000000000060f000000000000000000000000000000000000000000000000000000000000060f0000000000000000000000000000000000000000000000000000000000036cd000000000000000000000000000000000000000000000000000000000000003000000000000000000000000000000000000000000000000000000000000000320000000000000000000000000000000000000000000000000000000000000060f000000000000000000000000000000000000000000000000000000000000060f000000000000000000000000327a25ad5cfe5c4d4339c1a4267d4a83e8c93312000000000000000000000000000000000000000000000000000000000000034000000000000000000000000000000000000000000000000000000000000005a00000000000000000000000000b55b053230e4effb6609de652fca73fd1c2980400000000000000000000000000000000000000000000000000000000000000e00000000000000000000000000000000000000000000000000000000000000020000000000000000000000000000000000000000000000000000000000000000100000000000000000000000000000000000000000000000000000000000000200000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000600000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000221000000000000000000000000000000000000000000000000000000000000002000000000000000000000000000000000000000000000000000000000000000c000000000000000000000000000000000000000000000000000000000000001200000000000000000000000000000000000000000000000000000000000000001000000000000000000000000000000000000000000000000000000000000006cdd519280ec730727f07aa36550bde31a1d5f3097818f3425c2f083ed33a91f080fa2afac0071f6e1af9a0e9c09b851bf01e68bc8a1c1f89f686c48205762f92500000000000000000000000000000000000000000000000000000000000000244242424242424242424242424242424242424242424242424242424242424242010000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000827b226368616c6c656e6765223a224b51704d51446e7841757a726f68522d483878472d5a536b625249702d76515f5f5f4a714259357a655038222c2263726f73734f726967696e223a66616c73652c226f726967696e223a2268747470732f2f6974686163612e78797a222c2274797065223a22776562617574686e2e676574227d0000000000000000000000000000000000000000000000000000000000001bde17b8de18819c9eb86cefc3920ddb5d3d4254de276e3d6e18dd2b399f732b000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000) [delegatecall]
    │   │   │   ├─ [12963] FiatTokenProxy::fallback(0x327a25aD5Cfe5c4D4339C1A4267D4a83E8c93312, 1551)
    │   │   │   │   ├─ [12263] FiatTokenV2_2::transfer(0x327a25aD5Cfe5c4D4339C1A4267D4a83E8c93312, 1551) [delegatecall]
    │   │   │   │   │   ├─ emit Transfer(from: 0xA12384c5E52fD646E7BC7F6B3b33A605651F566E, to: 0x327a25aD5Cfe5c4D4339C1A4267D4a83E8c93312, amount: 1551)
    │   │   │   │   │   └─ ← [Return] true
    │   │   │   │   └─ ← [Return] true
    │   │   │   └─ ← [Stop]
    │   │   └─ ← [Return]
    │   ├─ [1250] FiatTokenProxy::fallback(0x327a25aD5Cfe5c4D4339C1A4267D4a83E8c93312) [staticcall]
    │   │   ├─ [553] FiatTokenV2_2::balanceOf(0x327a25aD5Cfe5c4D4339C1A4267D4a83E8c93312) [delegatecall]
    │   │   │   └─ ← [Return] 40090 [4.009e4]
    │   │   └─ ← [Return] 40090 [4.009e4]
    │   ├─ [..] 0xc2FF493F28e894742b968A7DB5D3F21F0aD80C6c::[..]()
    │   │   ├─ [..] 0xA12384c5E52fD646E7BC7F6B3b33A605651F566E::execute(0x0100000000007821000100000000000000000000000000000000000000000000, 0x0000000000000000000000000000000000000000000000000000000000000040000000000000000000000000000000000000000000000000000000000000010000000000000000000000000000000000000000000000000000000000000000010000000000000000000000000000000000000000000000000000000000000020000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000060000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000201bde17b8de18819c9eb86cefc3920ddb5d3d4254de276e3d6e18dd2b399f732b)
    │   │   │   ├─ [..] 0x0B55b053230E4EFFb6609de652fCa73Fd1C29804::execute(0x0100000000007821000100000000000000000000000000000000000000000000, 0x0000000000000000000000000000000000000000000000000000000000000040000000000000000000000000000000000000000000000000000000000000010000000000000000000000000000000000000000000000000000000000000000010000000000000000000000000000000000000000000000000000000000000020000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000060000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000201bde17b8de18819c9eb86cefc3920ddb5d3d4254de276e3d6e18dd2b399f732b) [delegatecall]
    │   │   │   │   ├─ [435] 0xA12384c5E52fD646E7BC7F6B3b33A605651F566E::fallback()
    │   │   │   │   │   ├─ [55] 0x0B55b053230E4EFFb6609de652fCa73Fd1C29804::fallback() [delegatecall]
    │   │   │   │   │   │   └─ ← [Stop]
    │   │   │   │   │   └─ ← [Return]
    │   │   │   │   └─ ← [Stop]
    │   │   │   └─ ← [Return]
    │   │   └─ ← [Return] 0x0000000000000000000000000000000000000000000000000000000000000000
    │   └─ ← [Stop]
    ├─  emit topic 0: 0x31e2fdd22f7eeca688d70008a7bee8e41aa5640885c2bc592419ae8d09d889f1
    │        topic 1: 0x000000000000000000000000a12384c5e52fd646e7bc7f6b3b33a605651f566e
    │        topic 2: 0x0000000000000000000000000000000000000000000000000000000000000017
    │           data: 0x00000000000000000000000000000000000000000000000000000000000000010000000000000000000000000000000000000000000000000000000000000000
    └─ ← [Return] 0x0000000000000000000000000000000000000000000000000000000000000000


Transaction successfully executed.
[GAS]

"#]]);
}

// Test cast run Celo transfer with precompiles.
#[casttest]
fn flaky_run_celo_with_precompiles(cmd: _) {
    let rpc = next_rpc_endpoint(NamedChain::Celo);
    cmd.args([
        "run",
        "0xa652b9f41bb1a617ea6b2835b3316e79f0f21b8264e7bcd20e57c4092a70a0f6",
        "--quick",
        "--rpc-url",
        rpc.as_str(),
    ])
    .assert_success()
    .stdout_eq(str![[r#"
Traces:
  [17776] GoldTokenProxy::fallback(0xD2eB2d37d238Caeff39CFA36A013299C6DbAC56A, 138000000000000000 [1.38e17])
    ├─ [12370] 0xFeA1B35f1D5f2A58532a70e7A32e6F2D3Bc4F7B1::transfer(0xD2eB2d37d238Caeff39CFA36A013299C6DbAC56A, 138000000000000000 [1.38e17]) [delegatecall]
    │   ├─ [9000] CELO_TRANSFER_PRECOMPILE::00000000(00000000000000008106680ba7095cfd8f4351a8b7041da3060afb83000000000000000000000000d2eb2d37d238caeff39cfa36a013299c6dbac56a00000000000000000000000000000000000000000000000001ea4644d3010000)
    │   │   └─ ← [Return]
    │   ├─ emit Transfer(from: 0x8106680Ba7095CfD8F4351a8B7041da3060Afb83, to: 0xD2eB2d37d238Caeff39CFA36A013299C6DbAC56A, amount: 138000000000000000 [1.38e17])
    │   └─ ← [Return] true
    └─ ← [Return] true


Transaction successfully executed.
[GAS]

"#]]);
}

// Test that `cast run --evm-version` correctly updates gas parameters for historical blocks.
// Mainnet tx 0xb856d9...d05d9647 is a Homestead-era tx (block 1,625,693).
// EXP gas pricing differs between Homestead (10 gas/byte) and Spurious Dragon+ (50 gas/byte).
// Without the fix, `set_spec()` only updated the spec discriminant but not the gas_params table,
// so the executor would use stale (latest) gas pricing even when `--evm-version homestead` is set.
#[casttest]
fn run_evm_version_updates_gas_params(cmd: _) {
    let rpc = next_http_archive_rpc_url();
    let tx = "0xb856d9c8dffeaa317d89ed6abba861d007a708c54971da91233abcd2d05d9647";

    // Run with --evm-version homestead: gas must match on-chain gasUsed (166651).
    let homestead_output = cmd
        .args(["run", tx, "--quick", "--rpc-url", rpc.as_str(), "--evm-version", "homestead"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert!(
        homestead_output.contains("Gas used: 166651"),
        "expected Homestead gas (166651), got: {homestead_output}"
    );

    // Run with --evm-version spuriousDragon: higher gas due to EXP repricing (50 vs 10 gas/byte).
    let sd_output = cmd
        .cast_fuse()
        .args(["run", tx, "--quick", "--rpc-url", rpc.as_str(), "--evm-version", "spuriousDragon"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert!(
        sd_output.contains("Gas used: 177241"),
        "expected Spurious Dragon gas (177241), got: {sd_output}"
    );
}

// Anvil can use an Elastic chain ID while still executing EVM bytecode.
#[casttest]
async fn cast_run_replays_elastic_chain_id_on_anvil(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test().with_chain_id(Some(324u64))).await;
    let provider = handle.http_provider();
    let from = provider.get_accounts().await.unwrap()[0];
    let tx_hash = provider
        .send_transaction(TransactionRequest::default().with_from(from).with_to(from).into())
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap()
        .tx_hash()
        .to_string();

    cmd.args(["run", &tx_hash, "--rpc-url", &handle.http_endpoint()]).assert_success().stdout_eq(
        str![[r#"
...
Transaction successfully executed.
[GAS]

"#]],
    );
}

// Without Anvil metadata, retain the chain-ID-based rejection for Elastic chains.
#[casttest]
async fn cast_run_rejects_elastic_chains(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test().with_chain_id(Some(324u64))).await;
    let provider = handle.http_provider();
    let from = provider.get_accounts().await.unwrap()[0];
    let tx_hash = provider
        .send_transaction(TransactionRequest::default().with_from(from).with_to(from).into())
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap()
        .tx_hash()
        .to_string();
    let endpoint = spawn_rpc_proxy_method_not_found_before(
        handle.http_endpoint(),
        "anvil_nodeInfo",
        usize::MAX,
    )
    .await;

    cmd.args(["run", &tx_hash, "--rpc-url", &endpoint])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: zksync executes EraVM bytecode, which cannot be replayed locally; `--debug-trace-transaction` renders the node's own trace instead

"#]]);
}

// Without Anvil metadata the endpoint identity is discovered once and reused for the environment,
// the fork, and the executor.
#[casttest]
async fn cast_run_discovers_fork_endpoint_once(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let from = provider.get_accounts().await.unwrap()[0];
    let tx_hash = provider
        .send_transaction(TransactionRequest::default().with_from(from).with_to(from).into())
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap()
        .tx_hash()
        .to_string();
    let endpoint = spawn_rpc_proxy_method_not_found_before(
        handle.http_endpoint(),
        "anvil_nodeInfo",
        usize::MAX,
    )
    .await;
    let (endpoint, chain_ids) = spawn_rpc_proxy_recording_method(endpoint, "eth_chainId").await;
    let (endpoint, node_infos) = spawn_rpc_proxy_recording_method(endpoint, "anvil_nodeInfo").await;

    for args in [&[][..], &["--debug-trace-transaction"]] {
        chain_ids.lock().unwrap().clear();
        node_infos.lock().unwrap().clear();

        cmd.cast_fuse().args(["run", &tx_hash, "--rpc-url", &endpoint]).args(args).assert_success();

        assert_eq!(chain_ids.lock().unwrap().len(), 1, "{args:?}");
        assert_eq!(node_infos.lock().unwrap().len(), 1, "{args:?}");
    }
}

// Tracing replays exact chain history, so it ignores the number-based state opt-in.
#[casttest]
async fn cast_run_keeps_hash_addressed_state(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let from = provider.get_accounts().await.unwrap()[0];
    let tx_hash = provider
        .send_transaction(TransactionRequest::default().with_from(from).with_to(from).into())
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap()
        .transaction_hash()
        .to_string();
    let mut endpoint = handle.http_endpoint();
    for method in ["anvil_nodeInfo", "anvil_metadata"] {
        endpoint = spawn_rpc_proxy_method_not_found_before(endpoint, method, usize::MAX).await;
    }
    let mut recorded = Vec::new();
    for method in ["eth_getBalance", "eth_getTransactionCount", "eth_getCode", "eth_getStorageAt"] {
        let (next_endpoint, requests) = spawn_rpc_proxy_recording_method(endpoint, method).await;
        endpoint = next_endpoint;
        recorded.push(requests);
    }

    cmd.env("FOUNDRY_FORK_STATE_BY_NUMBER", "true");
    cmd.args(["run", &tx_hash, "--rpc-url", &endpoint]).assert_success();

    let mut reads = 0;
    for requests in recorded {
        let requests = requests.lock().unwrap();
        reads += requests.len();
        assert!(
            requests.iter().all(|params| params.as_array().unwrap().last().unwrap().is_object()),
            "{requests:?}"
        );
    }
    assert!(reads > 0);
}

// A replay that does not reproduce the transaction's receipt must say so. The `--evm-version`
// overrides stand in for rules the replay does not model: Shanghai predates the `MCOPY` the first
// transaction executes, and Cancun predates the EIP-7623 calldata floor that prices the second.
#[casttest]
async fn cast_run_warns_on_receipt_mismatch(cmd: _) {
    let (api, handle) = anvil::spawn(NodeConfig::test()).await;
    let endpoint = handle.http_endpoint();
    // MCOPY(0, 0, 0) STOP
    api.anvil_set_code(Address::with_last_byte(0xaa), bytes!("0x6000600060005e00")).await.unwrap();
    let provider = handle.http_provider();
    let from = provider.get_accounts().await.unwrap()[0];
    let mut tx_hashes = Vec::new();
    for (to, input) in [
        (Address::with_last_byte(0xaa), Bytes::new()),
        (Address::with_last_byte(0xcc), vec![1u8; 1000].into()),
    ] {
        let receipt = provider
            .send_transaction(
                TransactionRequest::default().with_from(from).with_to(to).with_input(input).into(),
            )
            .await
            .unwrap()
            .get_receipt()
            .await
            .unwrap();
        tx_hashes.push(receipt.transaction_hash().to_string());
    }
    let [mcopy_tx, floor_tx] = &tx_hashes[..] else { unreachable!() };

    for tx_hash in [mcopy_tx, floor_tx] {
        cmd.cast_fuse()
            .args(["run", tx_hash, "--rpc-url", &endpoint, "--evm-version", "prague"])
            .assert_success()
            .stderr_eq(str![[r#"
Executing previous transactions from the block.

"#]]);
    }

    cmd.cast_fuse()
        .args(["run", mcopy_tx, "--rpc-url", &endpoint, "--evm-version", "shanghai"])
        .assert_success()
        .stderr_eq(str![[r#"
Executing previous transactions from the block.
Error: Transaction failed.
Warning: the replay does not match the transaction's receipt: it succeeded on-chain but reverted in the replay. The chain may apply rules the replay does not model; `--debug-trace-transaction` shows the node's own trace if it exposes the `debug` namespace.

"#]]);

    cmd.cast_fuse()
        .args(["run", floor_tx, "--rpc-url", &endpoint, "--evm-version", "cancun"])
        .assert_success()
        .stderr_eq(str![[r#"
Executing previous transactions from the block.
Warning: the replay does not match the transaction's receipt: it used 61000 gas on-chain but 37000 in the replay. The chain may apply rules the replay does not model; `--debug-trace-transaction` shows the node's own trace if it exposes the `debug` namespace.

"#]]);
}

// A skipped system credit changes the target's prestate even when it opens the block, so the
// replay must warn about it regardless of its index.
#[casttest]
async fn cast_run_warns_on_skipped_system_transactions(cmd: _) {
    let (api, handle) =
        anvil::spawn(NodeConfig::test().with_transaction_order(TransactionOrder::Fifo)).await;
    let endpoint = handle.http_endpoint();
    let provider = handle.http_provider();
    let from = provider.get_accounts().await.unwrap()[0];
    let system = HYPERLIQUID_SYSTEM_ADDRESS;
    api.anvil_impersonate_account(system).await.unwrap();
    api.anvil_set_balance(system, U256::from(10u128.pow(18))).await.unwrap();
    api.anvil_set_auto_mine(false).await.unwrap();

    for senders in [&[system, from][..], &[from, system, from]] {
        let mut tx_hashes = Vec::new();
        for &sender in senders {
            let mut tx = TransactionRequest::default().with_from(sender).with_to(Address::ZERO);
            if sender == system {
                tx = tx.with_value(U256::from(1));
            }
            tx_hashes.push(*provider.send_transaction(tx.into()).await.unwrap().tx_hash());
        }
        api.mine_one().await.unwrap();
        let [.., system_tx, target] = tx_hashes[..] else { unreachable!() };
        let warning = format!(
            "Warning: the replay skips system transactions before the target, so their state changes are missing: [{system_tx}]; `--replay-system-txes` attempts local replay where supported; `--debug-trace-transaction` renders the node's own trace instead\n"
        );

        cmd.cast_fuse()
            .args(["run", &target.to_string(), "--rpc-url", &endpoint, "--no-bal"])
            .assert_success()
            .stderr_eq(format!("Executing previous transactions from the block.\n{warning}"));
        cmd.cast_fuse()
            .args([
                "run",
                &target.to_string(),
                "--rpc-url",
                &endpoint,
                "--no-bal",
                "--replay-system-txes",
            ])
            .assert_success()
            .stderr_eq("Executing previous transactions from the block.\n");

        // HyperEVM system transactions from other senders, such as token credits, are known by
        // their unsigned zero-price legacy envelope.
        let hyperevm = spawn_rpc_proxy_mapping_method(
            endpoint.clone(),
            "eth_getBlockByNumber",
            move |_, mut block| {
                if let Some(txs) = block["transactions"].as_array_mut() {
                    for tx in txs.iter_mut().filter(|tx| tx["hash"] == json!(system_tx)) {
                        let credit = tx.as_object_mut().unwrap();
                        for field in
                            ["maxFeePerGas", "maxPriorityFeePerGas", "accessList", "yParity"]
                        {
                            credit.remove(field);
                        }
                        let sender = json!("0x20000000000000000000000000000000000000c5");
                        credit.extend([
                            ("type".into(), json!("0x0")),
                            ("chainId".into(), json!("0x3e7")),
                            ("gasPrice".into(), json!("0x0")),
                            ("r".into(), json!("0x1")),
                            ("s".into(), sender.clone()),
                            ("v".into(), json!("0x7f2")),
                            ("from".into(), sender),
                        ]);
                    }
                }
                block
            },
        )
        .await;
        cmd.cast_fuse()
            .args(["run", &target.to_string(), "--rpc-url", &hyperevm, "--no-bal"])
            .assert_success()
            .stderr_eq(format!("Executing previous transactions from the block.\n{warning}"));

        // ArbOS internal transactions are skipped without a warning on any chain, since Orbit
        // chains are unknown to `alloy-chains`, and even with `--replay-system-txes`, since they
        // cannot be converted for replay.
        let endpoint = spawn_rpc_proxy_mapping_method(
            endpoint.clone(),
            "eth_getBlockByNumber",
            move |_, mut block| {
                if let Some(txs) = block["transactions"].as_array_mut() {
                    for tx in txs.iter_mut().filter(|tx| tx["hash"] == json!(system_tx)) {
                        tx["type"] = json!("0x6a");
                    }
                }
                block
            },
        )
        .await;
        for flags in [&[][..], &["--replay-system-txes"][..]] {
            cmd.cast_fuse()
                .args(["run", &target.to_string(), "--rpc-url", &endpoint, "--no-bal"])
                .args(flags)
                .assert_success()
                .stderr_eq("Executing previous transactions from the block.\n");
        }
    }

    // Anvil's impersonation placeholder signature is not a HyperEVM system transaction, so these
    // transfers replay as targets and as the prefix of a later transaction.
    let (api, handle) = anvil::spawn(
        NodeConfig::test()
            .with_chain_id(Some(999u64))
            .with_base_fee(Some(0))
            .with_gas_price(Some(0))
            .with_transaction_order(TransactionOrder::Fifo),
    )
    .await;
    let endpoint = handle.http_endpoint();
    let provider = handle.http_provider();
    // `0x…01` also matches the placeholder `s = 1`.
    let sender = Address::with_last_byte(1);
    api.anvil_impersonate_account(sender).await.unwrap();
    api.anvil_set_auto_mine(false).await.unwrap();
    let mut transfers = Vec::new();
    for _ in 0..2 {
        let tx = TransactionRequest::default().with_from(sender).with_to(Address::ZERO);
        transfers
            .push(*provider.send_transaction(tx.with_gas_price(0).into()).await.unwrap().tx_hash());
    }
    api.mine_one().await.unwrap();
    for transfer in transfers {
        cmd.cast_fuse()
            .args(["run", &transfer.to_string(), "--rpc-url", &endpoint, "--no-bal"])
            .assert_success()
            .stderr_eq("Executing previous transactions from the block.\n");
    }
}

// Forked state reports an account that does not exist as empty, but replay must not refund the
// EIP-7702 authorization of an authority that did not exist before the transaction.
#[casttest]
async fn cast_run_charges_fresh_eip7702_authority(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let from = provider.get_accounts().await.unwrap()[0];
    let authority = PrivateKeySigner::random();
    let authorization = Authorization {
        chain_id: U256::from(31337u64),
        address: address!("0x000000000000000000000000000000000000dEaD"),
        nonce: 0,
    };
    let signature = authority.sign_hash_sync(&authorization.signature_hash()).unwrap();
    let tx = TransactionRequest {
        authorization_list: Some(vec![authorization.into_signed(signature)]),
        ..Default::default()
    }
    .with_from(from)
    .with_to(address!("0x0000000000000000000000000000000000001234"))
    .with_input(hex!("12345678"));
    let receipt = provider.send_transaction(tx.into()).await.unwrap().get_receipt().await.unwrap();
    assert_eq!(receipt.gas_used(), 46_064);

    let output = cmd
        .args([
            "run",
            &receipt.tx_hash().to_string(),
            "--rpc-url",
            &handle.http_endpoint(),
            "--evm-version",
            "prague",
        ])
        .assert_success()
        .get_output()
        .stdout_lossy();
    assert!(output.contains("Gas used: 46064"), "{output}");
}

// Prints the ERC-8021 attribution codes appended to the transaction calldata.
#[casttest]
async fn cast_run_prints_erc8021_attribution(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let from = provider.get_accounts().await.unwrap()[0];
    // ERC-8021 schema 2 test vector with app, wallet and service codes.
    let tx = TransactionRequest::default().with_from(from).with_to(from).with_input(hex!(
        "a361616762617365617070617765707269767961738269666c617368626f747365746974616e00260280218021802180218021802180218021"
    ));
    let receipt = provider.send_transaction(tx.into()).await.unwrap().get_receipt().await.unwrap();

    cmd.args([
        "run",
        &receipt.transaction_hash().to_string(),
        "--rpc-url",
        &handle.http_endpoint(),
    ])
    .assert_success()
    .stdout_eq(str![[r#"
...
Transaction successfully executed.
[GAS]
ERC-8021 attribution: baseapp (app), privy (wallet), flashbots (service), titan (service)

"#]]);
}

// The transaction returned by the RPC must be the one that was requested.
#[casttest]
async fn cast_run_rejects_mismatched_transaction(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let from = provider.get_accounts().await.unwrap()[0];
    let mut tx_hashes = Vec::new();
    for to in [Address::with_last_byte(0xaa), Address::with_last_byte(0xbb)] {
        let receipt = provider
            .send_transaction(TransactionRequest::default().with_from(from).with_to(to).into())
            .await
            .unwrap()
            .get_receipt()
            .await
            .unwrap();
        tx_hashes.push(receipt.transaction_hash());
    }
    let [requested, returned] = tx_hashes[..] else { unreachable!() };
    let returned_tx = provider.get_transaction_by_hash(returned).await.unwrap().unwrap();
    let (endpoint, _) = spawn_rpc_proxy_canned_method(
        handle.http_endpoint(),
        "eth_getTransactionByHash",
        serde_json::to_value(returned_tx).unwrap(),
    )
    .await;

    for args in [&[][..], &["--debug-trace-transaction"]] {
        cmd.cast_fuse()
            .args(["run", &requested.to_string(), "--rpc-url", &endpoint])
            .args(args)
            .assert_failure()
            .stderr_eq(format!(
                "Error: RPC returned transaction {returned} for requested {requested}\n"
            ));
    }
}

// The receipt returned by the RPC must belong to the requested transaction, even when it comes
// from the same block.
#[casttest]
async fn cast_run_rejects_mismatched_receipt(cmd: _) {
    let (api, handle) = anvil::spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let from = provider.get_accounts().await.unwrap()[0];
    api.anvil_set_auto_mine(false).await.unwrap();
    let mut pending = Vec::new();
    for to in [Address::with_last_byte(0xaa), Address::with_last_byte(0xbb)] {
        pending.push(
            provider
                .send_transaction(TransactionRequest::default().with_from(from).with_to(to).into())
                .await
                .unwrap(),
        );
    }
    api.mine_one().await.unwrap();
    let requested = *pending[0].tx_hash();
    let returned = *pending[1].tx_hash();
    let returned_receipt = provider.get_transaction_receipt(returned).await.unwrap().unwrap();
    let (endpoint, _) = spawn_rpc_proxy_canned_method(
        handle.http_endpoint(),
        "eth_getTransactionReceipt",
        serde_json::to_value(returned_receipt).unwrap(),
    )
    .await;

    for args in [&[][..], &["--debug-trace-transaction"]] {
        cmd.cast_fuse()
            .args(["run", &requested.to_string(), "--rpc-url", &endpoint])
            .args(args)
            .assert_failure()
            .stderr_eq(format!(
                "Error: RPC returned the receipt of transaction {returned} for requested {requested}\n"
            ));
    }
}

// On Arbitrum, the replay gas limit of every earlier transaction in the block comes from its
// receipt, which must belong to that transaction.
#[casttest]
async fn cast_run_rejects_mismatched_nitro_receipt(cmd: _) {
    let (api, handle) = anvil::spawn(NodeConfig::test().with_chain_id(Some(42161u64))).await;
    let provider = handle.http_provider();
    let from = provider.get_accounts().await.unwrap()[0];
    api.anvil_set_auto_mine(false).await.unwrap();
    let mut tx_hashes = Vec::new();
    for to in [Address::with_last_byte(0xaa), Address::with_last_byte(0xbb)] {
        let tx = TransactionRequest::default().with_from(from).with_to(to);
        tx_hashes.push(*provider.send_transaction(tx.into()).await.unwrap().tx_hash());
    }
    api.mine_one().await.unwrap();
    let [earlier, target] = tx_hashes[..] else { unreachable!() };
    let target_receipt = provider.get_transaction_receipt(target).await.unwrap().unwrap();
    let target_receipt = serde_json::to_value(target_receipt).unwrap();
    let endpoint = spawn_rpc_proxy_mapping_method(
        handle.http_endpoint(),
        "eth_getTransactionReceipt",
        move |params, receipt| {
            let mut receipt =
                if params[0] == json!(earlier) { target_receipt.clone() } else { receipt };
            receipt["gasUsedForL1"] = json!("0x0");
            receipt
        },
    )
    .await;

    cmd.args(["run", &target.to_string(), "--rpc-url", &endpoint, "--no-bal"])
        .assert_failure()
        .stderr_eq(format!(
            "Error: RPC returned the receipt of transaction {target} for requested {earlier}\n"
        ));
}

// Opens a replayed transaction in soldb and checks a source stop with its variables.
#[forgetest]
async fn cast_run_debug_soldb(prj: _, cmd: _) {
    let (api, handle) = anvil::spawn(NodeConfig::test()).await;
    let endpoint = handle.http_endpoint();
    let tx_hash = deploy_counter_and_set_number(&prj, &mut cmd, &api, &endpoint).await;

    cmd.cast_fuse()
        .current_dir(prj.root())
        .args([
            "run",
            format!("{tx_hash}").as_str(),
            "--rpc-url",
            &endpoint,
            "--debug",
            "--with-local-artifacts",
        ])
        .stdin("break src/Counter.sol:8\ncontinue\nvars\nbacktrace\nquit\n")
        .assert_success()
        .stdout_eq(str![[r#"
[COMPILING_FILES] with [SOLC_VERSION]
[SOLC_VERSION] [ELAPSED]
Compiler run successful!
Loaded trace with 118 steps.
Sources loaded for: Counter (0x5fbdb2315678afecb367f032d93f642f64180aa3)
src/Counter.sol:4  (step 0/117, pc 0, PUSH1, gas 22492)
    4 | contract Counter {
Breakpoint #1 set at src/Counter.sol:8
Breakpoint #1 hit at step 108, src/Counter.sol:8
src/Counter.sol:8 in setNumber  (step 108/117, pc 136, DUP1, gas 22124)
    8 |         number = newNumber;
warning: local variables are inferred from the legacy source map and the stack layout of solc's legacy code generator, not from compiler-reported variable locations
uint256 newNumber = 111 [stack+2]
State:
uint256 number = <unknown: slot 0x0 has not been read or written yet> [slot 0x0]
#0  setNumber at src/Counter.sol:8  step 108, PC 136
#1  Counter at src/Counter.sol:4  step 23, PC 40
Exiting debugger.

"#]]);
}

const SAME_NAME_TOKEN_B: &str = r#"
library LibB {
    function thrice(uint256 value) public pure returns (uint256) {
        return value * 3;
    }
}

contract Token {
    uint256 public beta;

    constructor() {
        beta = LibB.thrice(1);
    }
}
"#;

// Adds two contracts named `Token`: a plain one in `src/a` and one that uses a public library in
// `src/b`.
fn add_same_name_tokens(prj: &foundry_test_utils::TestProject) {
    prj.add_source(
        "a/Token.sol",
        r#"
contract Token {
    uint256 public alpha;

    constructor() {
        alpha = 1;
    }
}
"#,
    );
    prj.add_source("b/Token.sol", SAME_NAME_TOKEN_B);
}

// Deploys `LibB` and the `src/b` token linked to it. Returns the token's JSON output.
fn create_linked_token(
    cmd: &mut foundry_test_utils::TestCommand,
    endpoint: &str,
) -> serde_json::Value {
    let library = forge_create(cmd, endpoint, &["src/b/Token.sol:LibB"]);
    let library = format!("src/b/Token.sol:LibB:{}", library["deployedTo"].as_str().unwrap());
    forge_create(cmd, endpoint, &["src/b/Token.sol:Token", "--libraries", &library])
}

// Runs `forge create` with `args` and returns its JSON output.
fn forge_create(
    cmd: &mut foundry_test_utils::TestCommand,
    endpoint: &str,
    args: &[&str],
) -> serde_json::Value {
    let output = cmd
        .forge_fuse()
        .args([
            "create",
            "--private-key",
            "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
            "--rpc-url",
            endpoint,
            "--broadcast",
            "--json",
        ])
        .args(args)
        .assert_success()
        .get_output()
        .stdout_lossy();
    serde_json::from_str(&output).unwrap()
}

// Local artifacts aren't linked, so the init code of a contract that uses a public library matches
// only when library addresses are skipped. Its source must still be found when another artifact
// has its name.
#[forgetest]
async fn cast_run_debug_soldb_same_name_linked_creation(prj: _, cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    let endpoint = handle.http_endpoint();
    add_same_name_tokens(&prj);
    let token = create_linked_token(&mut cmd, &endpoint);

    cast_run_debug(&mut cmd, &prj, &endpoint, &token, "break src/b/Token.sol:14\ncontinue\nquit\n")
        .assert_success()
        .stdout_eq(str![[r#"
...
Breakpoint #1 set at src/b/Token.sol:14
Breakpoint #1 hit at step [..], src/b/Token.sol:14
src/b/Token.sol:14 in constructor  (step [..])
   14 |         beta = LibB.thrice(1);
Exiting debugger.

"#]]);
}

// A comment changes the metadata hash, so the deployed init code of a linked contract no longer
// matches the local artifact. Its source must still be found when another artifact has its name.
#[forgetest]
async fn cast_run_debug_soldb_same_name_edited_metadata(prj: _, cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    let endpoint = handle.http_endpoint();
    add_same_name_tokens(&prj);
    let token = create_linked_token(&mut cmd, &endpoint);
    prj.add_source("b/Token.sol", &format!("{SAME_NAME_TOKEN_B}// A comment.\n"));

    cast_run_debug(&mut cmd, &prj, &endpoint, &token, "break src/b/Token.sol:14\ncontinue\nquit\n")
        .assert_success()
        .stdout_eq(str![[r#"
...
Breakpoint #1 set at src/b/Token.sol:14
Breakpoint #1 hit at step [..], src/b/Token.sol:14
src/b/Token.sol:14 in constructor  (step [..])
   14 |         beta = LibB.thrice(1);
Exiting debugger.

"#]]);
}

// Runs `cast send` from the first Anvil account. Returns the JSON receipt.
fn cast_send(
    cmd: &mut foundry_test_utils::TestCommand,
    endpoint: &str,
    args: &[&str],
) -> serde_json::Value {
    let output = cmd
        .cast_fuse()
        .args([
            "send",
            "--private-key",
            "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
            "--rpc-url",
            endpoint,
            "--json",
        ])
        .args(args)
        .assert_success()
        .get_output()
        .stdout_lossy();
    serde_json::from_str(&output).unwrap()
}

// Builds `cast run --debug --with-local-artifacts` for the transaction in `receipt`.
// `stdin` holds the debugger commands.
fn cast_run_debug<'a>(
    cmd: &'a mut foundry_test_utils::TestCommand,
    prj: &foundry_test_utils::TestProject,
    endpoint: &str,
    receipt: &serde_json::Value,
    stdin: &str,
) -> &'a mut foundry_test_utils::TestCommand {
    cmd.cast_fuse()
        .current_dir(prj.root())
        .args([
            "run",
            receipt["transactionHash"].as_str().unwrap(),
            "--rpc-url",
            endpoint,
            "--debug",
            "--with-local-artifacts",
        ])
        .stdin(stdin)
}

// A linked constructor returns another contract's runtime, so the constructor and the runtime
// must each show their own source.
#[forgetest]
async fn cast_run_debug_soldb_linked_creation_returns_other_runtime(prj: _, cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    let endpoint = handle.http_endpoint();
    prj.add_source(
        "Factory.sol",
        r#"
library LibA {
    function twice(uint256 value) public pure returns (uint256) {
        return value * 2;
    }
}

contract B {
    uint256 public value;

    function set(uint256 newValue) external {
        value = newValue;
    }
}

contract A {
    constructor() {
        uint256 doubled = LibA.twice(1);
        bytes memory runtime = type(B).runtimeCode;
        assembly {
            sstore(0, doubled)
            return(add(runtime, 32), mload(runtime))
        }
    }
}
"#,
    );

    let library = forge_create(&mut cmd, &endpoint, &["src/Factory.sol:LibA"]);
    let library = format!("src/Factory.sol:LibA:{}", library["deployedTo"].as_str().unwrap());
    let a = forge_create(&mut cmd, &endpoint, &["src/Factory.sol:A", "--libraries", &library]);
    let set =
        cast_send(&mut cmd, &endpoint, &[a["deployedTo"].as_str().unwrap(), "set(uint256)", "7"]);

    cast_run_debug(&mut cmd, &prj, &endpoint, &a, "break src/Factory.sol:20\ncontinue\nquit\n")
        .assert_success()
        .stdout_eq(str![[r#"
...
Breakpoint #1 set at src/Factory.sol:20
Breakpoint #1 hit at step [..], src/Factory.sol:20
src/Factory.sol:20 in constructor  (step [..])
   20 |         uint256 doubled = LibA.twice(1);
Exiting debugger.

"#]]);

    cast_run_debug(&mut cmd, &prj, &endpoint, &set, "break src/Factory.sol:14\ncontinue\nquit\n")
        .assert_success()
        .stdout_eq(str![[r#"
...
Breakpoint #1 set at src/Factory.sol:14
Breakpoint #1 hit at step [..], src/Factory.sol:14
src/Factory.sol:14 in set  (step [..])
   14 |         value = newValue;
Exiting debugger.

"#]]);
}

// Two `Token` contracts whose runtimes differ only in metadata, so after an edit the runtime
// matches both and only the init code shows which one was deployed.
#[forgetest]
async fn cast_run_debug_soldb_same_name_metadata_only_runtime(prj: _, cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    let endpoint = handle.http_endpoint();
    add_metadata_only_tokens(&prj);

    let b = forge_create(&mut cmd, &endpoint, &["src/b/Token.sol:Token"]);
    let set =
        cast_send(&mut cmd, &endpoint, &[b["deployedTo"].as_str().unwrap(), "set(uint256)", "7"]);
    prj.add_source("b/Token.sol", &format!("{}// A comment.\n", metadata_only_token(2)));

    cast_run_debug(&mut cmd, &prj, &endpoint, &b, "break src/b/Token.sol:8\ncontinue\nquit\n")
        .assert_success()
        .stdout_eq(str![[r#"
...
Breakpoint #1 set at src/b/Token.sol:8
Breakpoint #1 hit at step [..], src/b/Token.sol:8
src/b/Token.sol:8 in constructor  (step [..])
    8 |         value = 2;
Exiting debugger.

"#]]);

    // The runtime matches both contracts, so the call shows neither source.
    cast_run_debug(&mut cmd, &prj, &endpoint, &set, "break src/a/Token.sol:12\ncontinue\nquit\n")
        .assert_success()
        .stdout_eq(str![[r#"
...
No sources matched the executed contracts; stepping is by instruction.
...
"#]]);
}

// A transaction creates `src/b` Token and calls it after the source was edited. The runtime
// matches both `Token` contracts except for metadata, so the creator decides which one ran.
#[forgetest]
async fn cast_run_debug_soldb_same_name_metadata_only_runtime_created_in_tx(prj: _, cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    let endpoint = handle.http_endpoint();
    add_metadata_only_tokens(&prj);
    prj.add_source(
        "Deployer.sol",
        r#"
interface ISettable {
    function set(uint256 newValue) external;
}

contract Deployer {
    function deploy(bytes memory initCode) external returns (address token) {
        assembly {
            token := create(0, add(initCode, 32), mload(initCode))
        }
        ISettable(token).set(7);
    }
}
"#,
    );

    let init_code = cmd
        .forge_fuse()
        .args(["inspect", "src/b/Token.sol:Token", "bytecode"])
        .assert_success()
        .get_output()
        .stdout_lossy();
    let deployer = forge_create(&mut cmd, &endpoint, &["src/Deployer.sol:Deployer"]);
    let deploy = cast_send(
        &mut cmd,
        &endpoint,
        &[deployer["deployedTo"].as_str().unwrap(), "deploy(bytes)", init_code.trim()],
    );
    prj.add_source("b/Token.sol", &format!("{}// A comment.\n", metadata_only_token(2)));

    cast_run_debug(
        &mut cmd,
        &prj,
        &endpoint,
        &deploy,
        "break src/b/Token.sol:12\ncontinue\nquit\n",
    )
    .assert_success()
    .stdout_eq(str![[r#"
...
Breakpoint #1 set at src/b/Token.sol:12
Breakpoint #1 hit at step [..], src/b/Token.sol:12
src/b/Token.sol:12 in set  (step [..])
   12 |         value = newValue;
Exiting debugger.

"#]]);
}

// Without the metadata hash, both `Token` runtimes are identical. `src/b` Token is created in an
// earlier transaction, so the call can't tell which one ran and shows neither source.
#[forgetest]
async fn cast_run_debug_soldb_same_name_identical_runtime(prj: _, cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    let endpoint = handle.http_endpoint();
    prj.update_config(|config| config.bytecode_hash = BytecodeHash::None);
    add_metadata_only_tokens(&prj);

    let b = forge_create(&mut cmd, &endpoint, &["src/b/Token.sol:Token"]);
    let set =
        cast_send(&mut cmd, &endpoint, &[b["deployedTo"].as_str().unwrap(), "set(uint256)", "7"]);

    cast_run_debug(&mut cmd, &prj, &endpoint, &b, "break src/b/Token.sol:8\ncontinue\nquit\n")
        .assert_success()
        .stdout_eq(str![[r#"
...
Breakpoint #1 set at src/b/Token.sol:8
Breakpoint #1 hit at step [..], src/b/Token.sol:8
src/b/Token.sol:8 in constructor  (step [..])
    8 |         value = 2;
Exiting debugger.

"#]]);

    cast_run_debug(&mut cmd, &prj, &endpoint, &set, "break src/a/Token.sol:12\ncontinue\nquit\n")
        .assert_success()
        .stdout_eq(str![[r#"
...
No sources matched the executed contracts; stepping is by instruction.
...
"#]]);
}

// Same as above with a differently named contract. The trace identifier names the address after
// one of the identical runtimes, so the name can't settle the tie either.
#[forgetest]
async fn cast_run_debug_soldb_other_name_identical_runtime(prj: _, cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    let endpoint = handle.http_endpoint();
    prj.update_config(|config| config.bytecode_hash = BytecodeHash::None);
    add_metadata_only_tokens(&prj);
    prj.add_source(
        "Other.sol",
        &metadata_only_token(3).replace("contract Token", "contract Other"),
    );

    let other = forge_create(&mut cmd, &endpoint, &["src/Other.sol:Other"]);
    let set = cast_send(
        &mut cmd,
        &endpoint,
        &[other["deployedTo"].as_str().unwrap(), "set(uint256)", "7"],
    );

    cast_run_debug(&mut cmd, &prj, &endpoint, &set, "break src/a/Token.sol:12\ncontinue\nquit\n")
        .assert_success()
        .stdout_eq(str![[r#"
...
No sources matched the executed contracts; stepping is by instruction.
...
"#]]);
}

// Without the metadata hash, a constant that looks like an IPFS hash entry is the only
// metadata-like part of the code. After the constant was edited, the deployed code is another
// contract, so the edited source must not describe it.
#[forgetest]
async fn cast_run_debug_soldb_metadata_look_alike_constant(prj: _, cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    let endpoint = handle.http_endpoint();
    prj.update_config(|config| config.bytecode_hash = BytecodeHash::None);
    let token = |value: &str| {
        format!(
            r#"
contract Token {{
    uint256 public stored;

    constructor() {{
        stored = 0x64697066735819{value};
    }}
}}
"#
        )
    };
    prj.add_source("Token.sol", &token(&"11".repeat(25)));

    let deploy = forge_create(&mut cmd, &endpoint, &["src/Token.sol:Token"]);
    prj.add_source("Token.sol", &token(&"22".repeat(25)));

    cast_run_debug(&mut cmd, &prj, &endpoint, &deploy, "break src/Token.sol:8\ncontinue\nquit\n")
        .assert_success()
        .stdout_eq(str![[r#"
...
No sources matched the executed contracts; stepping is by instruction.
...
"#]]);
}

// `InCtor` embeds the creation code of `Inner`, with its metadata hash. Editing `Inner.sol` changes
// that hash, so the creation still matches `InCtor` only with the embedded metadata skipped.
#[forgetest]
async fn cast_run_debug_soldb_edited_embedded_contract(prj: _, cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    let endpoint = handle.http_endpoint();
    prj.add_source("Inner.sol", EMBEDDED_INNER);
    prj.add_source(
        "InCtor.sol",
        r#"
import {Inner} from "./Inner.sol";

contract InCtor {
    Inner public inner;

    constructor() {
        inner = new Inner();
    }
}
"#,
    );

    let deploy = forge_create(&mut cmd, &endpoint, &["src/InCtor.sol:InCtor"]);
    prj.add_source("Inner.sol", &format!("{EMBEDDED_INNER}// A comment.\n"));

    cast_run_debug(
        &mut cmd,
        &prj,
        &endpoint,
        &deploy,
        "break src/InCtor.sol:10\nbreak src/Inner.sol:8\ncontinue\ncontinue\nquit\n",
    )
    .assert_success()
    .stdout_eq(str![[r#"
...
Breakpoint #1 set at src/InCtor.sol:10
Breakpoint #2 set at src/Inner.sol:8
Breakpoint #1 hit at step [..], src/InCtor.sol:10
src/InCtor.sol:10 in constructor  (step [..])
   10 |         inner = new Inner();
...
Breakpoint #2 hit at step [..], src/Inner.sol:8
src/Inner.sol:8 in constructor  (step [..])
    8 |         x = 1;
...
"#]]);
}

// A contract that other contracts create with `new`.
const EMBEDDED_INNER: &str = r#"
contract Inner {
    uint256 public x;

    constructor() {
        x = 1;
    }
}
"#;

// Returns a `Token` whose constructor stores `value`. Tokens with different values share their
// runtime except for metadata.
fn metadata_only_token(value: u32) -> String {
    format!(
        r#"
contract Token {{
    uint256 public value;

    constructor() {{
        value = {value};
    }}

    function set(uint256 newValue) external {{
        value = newValue;
    }}
}}
"#
    )
}

// Adds `src/a/Token.sol` and `src/b/Token.sol`, two `Token` contracts that differ only in their
// constructors.
fn add_metadata_only_tokens(prj: &foundry_test_utils::TestProject) {
    prj.add_source("a/Token.sol", &metadata_only_token(1));
    prj.add_source("b/Token.sol", &metadata_only_token(2));
}

// A forked Anvil replays upstream transactions with the hardfork of the upstream chain: Cancun
// charges 21000 where EIP-2780 charges 15000.
#[casttest]
async fn cast_run_upstream_tx_through_amsterdam_fork(cmd: _) {
    for (hardfork, gas) in
        [(EthereumHardfork::Cancun, 21_000), (EthereumHardfork::Amsterdam, 15_000)]
    {
        let (upstream_api, upstream) =
            anvil::spawn(NodeConfig::test().with_hardfork(Some(hardfork.into()))).await;
        let mut accounts = upstream.dev_accounts();
        let tx = TransactionRequest::default()
            .with_from(accounts.next().unwrap())
            .with_to(accounts.next().unwrap());
        let receipt = upstream
            .http_provider()
            .send_transaction(tx.into())
            .await
            .unwrap()
            .get_receipt()
            .await
            .unwrap();
        assert_eq!(receipt.gas_used, gas);
        // Fork after the transaction's block, so that the fork serves it as upstream history.
        upstream_api.evm_mine(None).await.unwrap();

        let (_, fork) = anvil::spawn(
            NodeConfig::test()
                .with_hardfork(Some(EthereumHardfork::Amsterdam.into()))
                .with_eth_rpc_url(Some(upstream.http_endpoint())),
        )
        .await;
        cmd.cast_fuse()
            .args([
                "run",
                &receipt.transaction_hash.to_string(),
                "--rpc-url",
                &fork.http_endpoint(),
            ])
            .with_no_redact()
            .assert_success()
            .stdout_eq(format!("...\nTransaction successfully executed.\nGas used: {gas}\n"));
    }
}

// A Tempo hardfork must not replay an Ethereum transaction with Tempo's rules.
#[casttest]
async fn cast_run_hardfork_of_other_network(cmd: _) {
    let (_, handle) = anvil::spawn(NodeConfig::test()).await;
    let hash = B256::ZERO.to_string();
    cmd.args(["run", &hash, "--rpc-url", &handle.http_endpoint(), "--hardfork", "tempo:T8"])
        .assert_failure()
        .stderr_eq(str![[r#"
Error: hardfork `tempo:T8` conflicts with network config `ethereum`

"#]]);
}

// Mines a transaction to `0x..aa` with a gas limit of 26M, above the EIP-7825 cap, on an Anvil at
// `hardfork`, with `code` at the target. Returns the transaction hash and the Anvil handle.
async fn mine_above_tx_gas_limit_cap(
    hardfork: EthereumHardfork,
    code: Bytes,
) -> (String, anvil::NodeHandle) {
    let (api, handle) = anvil::spawn(NodeConfig::test().with_hardfork(Some(hardfork.into()))).await;
    let target = Address::with_last_byte(0xaa);
    api.anvil_set_code(target, code).await.unwrap();
    let tx = TransactionRequest::default()
        .with_from(handle.dev_accounts().next().unwrap())
        .with_to(target)
        .with_gas_limit(26_000_000);
    let receipt = handle
        .http_provider()
        .send_transaction(tx.into())
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert!(receipt.status());
    (receipt.transaction_hash.to_string(), handle)
}

// Under EIP-8037, a gas limit above the EIP-7825 cap is divided into regular gas and the state gas
// reservoir, so replays keep the cap to divide it like the chain.
#[casttest]
async fn cast_run_keeps_state_gas_reservoir(cmd: _) {
    // Reverts if the regular gas left is over 2^24, the EIP-7825 cap.
    let probe = bytes!("0x63010000005a11600b57005b5f5ffd");
    let (tx_hash, handle) = mine_above_tx_gas_limit_cap(EthereumHardfork::Amsterdam, probe).await;
    cmd.args(["run", &tx_hash, "--rpc-url", &handle.http_endpoint()])
        .assert_success()
        .stdout_eq(str![[r#"
Traces:
  [..] 0x00000000000000000000000000000000000000AA::fallback()
    └─ ← [Stop]


Transaction successfully executed.
[GAS]

"#]])
        .stderr_eq("");
}

// Before EIP-8037 the cap limits the gas limit, which replays lift unless `--enable-tx-gas-limit`
// or the config keeps it.
#[casttest]
async fn cast_run_enable_tx_gas_limit(prj: _, cmd: _) {
    let (tx_hash, handle) =
        mine_above_tx_gas_limit_cap(EthereumHardfork::Osaka, bytes!("0x00")).await;
    let endpoint = handle.http_endpoint();
    let mut run = |args: &[&str]| {
        cmd.cast_fuse()
            .current_dir(prj.root())
            .args(["run", &tx_hash, "--rpc-url", &endpoint])
            .args(args)
            .assert()
    };
    run(&[]).success().stdout_eq(str![[r#"
Traces:
  [0] 0x00000000000000000000000000000000000000AA::fallback()
    └─ ← [Stop]


Transaction successfully executed.
[GAS]

"#]]);

    // The flag and the config each enable the cap on their own.
    for (configured, args) in [(false, &["--enable-tx-gas-limit"][..]), (true, &[])] {
        prj.update_config(|config| config.enable_tx_gas_limit = configured);
        run(args).failure().stderr_eq(str![[r#"
Executing previous transactions from the block.
Error: EVM error

Context:
- transaction validation error: transaction [GAS_LIMIT] is greater than the cap (16777216)

"#]]);
    }
}

// Prefix transactions from system senders replay only with `--replay-system-txes`, which the
// target observes: here a HyperEVM-style system transfer funds the account it reads and stores.
#[casttest]
async fn cast_run_replays_system_txes(cmd: _) {
    let config = NodeConfig::test()
        .with_base_fee(Some(0))
        .with_gas_price(Some(0))
        .with_transaction_order(TransactionOrder::Fifo);
    let (api, handle) = anvil::spawn(config).await;
    let provider = handle.http_provider();
    let from = provider.get_accounts().await.unwrap()[0];
    let funded = address!("0x00000000000000000000000000000000000beef1");
    // SSTORE(0, BALANCE(CALLDATALOAD(4))) and return the balance.
    let probe = Address::with_last_byte(0xaa);
    api.anvil_set_code(probe, bytes!("0x600435318060005560005260206000f3")).await.unwrap();
    api.anvil_set_balance(HYPERLIQUID_SYSTEM_ADDRESS, U256::from(10u128.pow(20))).await.unwrap();
    api.anvil_impersonate_account(HYPERLIQUID_SYSTEM_ADDRESS).await.unwrap();
    api.anvil_set_auto_mine(false).await.unwrap();

    let system = provider
        .send_transaction(
            TransactionRequest::default()
                .with_from(HYPERLIQUID_SYSTEM_ADDRESS)
                .with_to(funded)
                .with_value(U256::from(10u128.pow(18)))
                .with_gas_price(0)
                .with_gas_limit(21_000)
                .into(),
        )
        .await
        .unwrap();
    let target = provider
        .send_transaction(
            TransactionRequest::default()
                .with_from(from)
                .with_to(probe)
                .with_input([[0u8; 4].as_slice(), funded.into_word().as_slice()].concat())
                .with_gas_price(0)
                .with_gas_limit(100_000)
                .into(),
        )
        .await
        .unwrap();
    api.mine_one().await.unwrap();
    let system_tx = *system.tx_hash();
    assert!(system.get_receipt().await.unwrap().status());
    let receipt = target.get_receipt().await.unwrap();
    assert_eq!(receipt.transaction_index, Some(1));
    assert_eq!(receipt.gas_used, 45_907);
    let tx_hash = receipt.transaction_hash.to_string();
    let endpoint = handle.http_endpoint();

    // Without the system transfer the balance is zero, so the store costs less.
    cmd.args(["run", &tx_hash, "--rpc-url", &endpoint])
        .with_no_redact()
        .assert_success()
        .stdout_eq("...\nTransaction successfully executed.\nGas used: 26007\n")
        .stderr_eq(format!(
            "Executing previous transactions from the block.\n\
             Warning: the replay skips system transactions before the target, so their state changes are missing: [{system_tx}]; `--replay-system-txes` attempts local replay where supported; `--debug-trace-transaction` renders the node's own trace instead\n\
             Warning: the replay does not match the transaction's receipt: it used 45907 gas on-chain but 26007 in the replay. The chain may apply rules the replay does not model; `--debug-trace-transaction` shows the node's own trace if it exposes the `debug` namespace.\n"
        ));
    cmd.cast_fuse()
        .args(["run", &tx_hash, "--rpc-url", &endpoint, "--replay-system-txes"])
        .with_no_redact()
        .assert_success()
        .stdout_eq("...\nTransaction successfully executed.\nGas used: 45907\n")
        .stderr_eq(str![[r#"
Executing previous transactions from the block.

"#]]);
}
