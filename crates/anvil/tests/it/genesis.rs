//! genesis.json tests

use crate::fork::{fork_config, fork_of};
use alloy_consensus::{BlobTransactionSidecar, SidecarBuilder, SimpleCoder};
use alloy_eips::eip4844::DATA_GAS_PER_BLOB;
use alloy_genesis::Genesis;
use alloy_network::{ReceiptResponse, TransactionBuilder, TransactionBuilder4844};
use alloy_primitives::{Address, U256, address, b256, bytes, keccak256};
use alloy_provider::Provider;
use alloy_rpc_types::{BlockNumberOrTag, TransactionRequest};
use alloy_serde::WithOtherFields;
use anvil::{NodeConfig, NodeHandle, spawn};
use foundry_evm_hardforks::EthereumHardfork;
use foundry_test_utils::rpc::spawn_rpc_proxy_rejecting_method_after;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::timeout;

const GENESIS: &str = r#"{
  "config": {
    "chainId": 19763,
    "homesteadBlock": 0,
    "eip150Block": 0,
    "eip155Block": 0,
    "eip158Block": 0,
    "byzantiumBlock": 0,
    "ethash": {}
  },
  "nonce": "0xdeadbeefdeadbeef",
  "timestamp": "0x0",
  "extraData": "0x0000000000000000000000000000000000000000000000000000000000000000",
  "gasLimit": "0x80000000",
  "difficulty": "0x20000",
  "mixHash": "0x0000000000000000000000000000000000000000000000000000000000000000",
  "coinbase": "0x0000000000000000000000000000000000000000",
  "alloc": {
    "71562b71999873db5b286df957af199ec94617f7": {
      "balance": "0xffffffffffffffffffffffffff"
    }
  },
  "number": 73,
  "gasUsed": "0x0",
  "parentHash": "0x0000000000000000000000000000000000000000000000000000000000000000"
}
"#;

const GENESIS_HEADER: &str = r#"{
  "config": {
    "chainId": 19763,
    "homesteadBlock": 0,
    "eip150Block": 0,
    "eip155Block": 0,
    "eip158Block": 0,
    "byzantiumBlock": 0,
    "constantinopleBlock": 0,
    "petersburgBlock": 0,
    "istanbulBlock": 0,
    "berlinBlock": 0,
    "londonBlock": 0,
    "terminalTotalDifficulty": 0,
    "mergeNetsplitBlock": 0,
    "ethash": {}
  },
  "nonce": "0x42",
  "timestamp": "0x123",
  "extraData": "0x1234",
  "gasLimit": "0x989680",
  "difficulty": "0x20000",
  "mixHash": "0x1111111111111111111111111111111111111111111111111111111111111111",
  "coinbase": "0x2222222222222222222222222222222222222222",
  "alloc": {
    "3333333333333333333333333333333333333333": {
      "balance": "0x1",
      "nonce": "0x2",
      "code": "0x6000"
    }
  },
  "baseFeePerGas": "0x7"
}
"#;

#[tokio::test(flavor = "multi_thread")]
async fn can_apply_genesis() {
    let genesis: Genesis = serde_json::from_str(GENESIS).unwrap();
    let (_api, handle) = spawn(NodeConfig::test().with_genesis(Some(genesis))).await;

    let provider = handle.http_provider();

    assert_eq!(provider.get_chain_id().await.unwrap(), 19763u64);

    let addr: Address = address!("71562b71999873db5b286df957af199ec94617f7");
    let balance = provider.get_balance(addr).await.unwrap();

    let expected: U256 = U256::from_str_radix("ffffffffffffffffffffffffff", 16).unwrap();
    assert_eq!(balance, expected);

    let block_number = provider.get_block_number().await.unwrap();
    assert_eq!(block_number, 73u64);
}

#[tokio::test(flavor = "multi_thread")]
async fn applies_genesis_header() {
    let genesis: Genesis = serde_json::from_str(GENESIS_HEADER).unwrap();
    let (api, handle) = spawn(NodeConfig::test().with_genesis(Some(genesis))).await;
    let provider = handle.http_provider();

    let block = provider.get_block_by_number(BlockNumberOrTag::Earliest).await.unwrap().unwrap();

    assert_eq!(
        block.header.hash,
        b256!("0x0a6ab47aa1672305a6d2fe01c7e4245b2e80ff8f20da2079c2a62a506410a46d")
    );
    assert_eq!(
        block.header.state_root,
        b256!("0x5b0bc9e85c26ad3ecafbea8de25cf99fca0f65c73572b24aacb5a781fb61815a")
    );

    // Later blocks keep the genesis gas limit.
    api.mine_one().await.unwrap();
    let block = provider.get_block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    assert_eq!(block.header.gas_limit, 10_000_000);
}

// The default genesis header commits to the state that Anvil applies at genesis, so a proof at the
// genesis block verifies against it. A memory reset builds the same genesis block.
#[tokio::test(flavor = "multi_thread")]
async fn genesis_header_commits_to_genesis_state() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let account = handle.dev_accounts().next().unwrap();
    let earliest = BlockNumberOrTag::Earliest;

    for reset in [false, true] {
        if reset {
            api.anvil_reset(None).await.unwrap();
        }
        let genesis = provider.get_block_by_number(earliest).await.unwrap().unwrap();
        let proof = provider.get_proof(account, vec![]).block_id(earliest.into()).await.unwrap();
        assert_eq!(keccak256(&proof.account_proof[0]), genesis.header.state_root);

        // The next block builds on the genesis hash, and `BLOCKHASH` returns it.
        // PUSH0 BLOCKHASH PUSH0 MSTORE PUSH1 0x20 PUSH0 RETURN.
        let blockhash = Address::random();
        api.anvil_set_code(blockhash, bytes!("5f405f5260205ff3")).await.unwrap();
        api.mine_one().await.unwrap();
        let block = provider.get_block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
        assert_eq!(block.header.parent_hash, genesis.header.hash);
        let call = WithOtherFields::new(TransactionRequest::default().to(blockhash));
        assert_eq!(provider.call(call).await.unwrap()[..], genesis.header.hash[..]);
    }
}

// <https://github.com/foundry-rs/foundry/issues/10059>
// <https://github.com/foundry-rs/foundry/issues/10238>
#[tokio::test(flavor = "multi_thread")]
async fn chain_id_precedence() {
    // Order: --chain-id > fork-chain-id > Genesis > default.

    let genesis: Genesis = serde_json::from_str(GENESIS).unwrap();
    let chain_id_of = async |config: NodeConfig| {
        let (_api, handle) = spawn(config).await;
        handle.http_provider().get_chain_id().await.unwrap()
    };

    let chain_id = chain_id_of(
        NodeConfig::test().with_genesis(Some(genesis.clone())).with_chain_id(Some(300u64)),
    )
    .await;
    assert_eq!(chain_id, 300u64, "--chain-id > Genesis");
    let chain_id = chain_id_of(fork_config().with_genesis(Some(genesis.clone()))).await;
    assert_eq!(chain_id, 1, "fork > Genesis");
    let chain_id = chain_id_of(fork_config().with_chain_id(Some(300u64))).await;
    assert_eq!(chain_id, 300u64, "--chain-id > fork");
    assert_eq!(chain_id_of(fork_config()).await, 1, "fork");
    let chain_id = chain_id_of(NodeConfig::test().with_genesis(Some(genesis))).await;
    assert_eq!(chain_id, 19763u64, "Genesis");
    assert_eq!(chain_id_of(NodeConfig::test()).await, 31337, "default");
}

#[tokio::test(flavor = "multi_thread")]
async fn follows_genesis_fork_schedule() {
    // PUSH0 as init code runs only once Shanghai is active.
    let push0 = || WithOtherFields::new(TransactionRequest::default().with_input(bytes!("5f")));

    // The schedule stops at Paris, so Shanghai features stay off in later blocks too.
    let genesis: Genesis = serde_json::from_str(GENESIS_HEADER).unwrap();
    let (api, handle) = spawn(NodeConfig::test().with_genesis(Some(genesis.clone()))).await;
    let provider = handle.http_provider();
    assert_eq!(api.anvil_node_info().await.unwrap().hard_fork, "Paris");
    assert_eq!(
        provider.call(push0()).await.unwrap_err().to_string(),
        "server returned an error response: error code -32003: EVM error NotActivated"
    );
    api.mine_one().await.unwrap();
    let block = provider.get_block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    assert!(block.header.base_fee_per_gas.is_some());
    assert!(block.header.withdrawals_root.is_none());
    assert!(block.header.requests_hash.is_none());

    // `--hardfork` still wins over the schedule.
    let (_api, handle) = spawn(
        NodeConfig::test()
            .with_genesis(Some(genesis.clone()))
            .with_hardfork(Some(EthereumHardfork::Shanghai.into())),
    )
    .await;
    handle.http_provider().call(push0()).await.unwrap();

    // Cancun from genesis prices blobs with the genesis blob schedule.
    let mut cancun = genesis;
    cancun.config.shanghai_time = Some(0);
    cancun.config.cancun_time = Some(0);
    let with_max_blobs = |max: u64| {
        let mut genesis = cancun.clone();
        genesis.config.blob_schedule.insert(
            "cancun".to_string(),
            serde_json::from_value(
                json!({"target": max / 2, "max": max, "baseFeeUpdateFraction": 3338477}),
            )
            .unwrap(),
        );
        NodeConfig::test().with_genesis(Some(genesis))
    };
    let (api, handle) = spawn(with_max_blobs(4)).await;
    let node_info = api.anvil_node_info().await.unwrap();
    assert_eq!(node_info.hard_fork, "Cancun");
    assert_eq!(node_info.other["blobParams"]["maxBlobCount"], 4);

    // Simulated blocks follow the schedule too, so five blobs exceed the max of four.
    assert_eq!(simulate_five_blobs(&handle, None).await, FIVE_BLOBS_OVER_LIMIT);

    // The custom schedule also wins over the public schedule of a known chain ID.
    let mut osaka = with_max_blobs(4).genesis.unwrap();
    osaka.config.chain_id = 1;
    osaka.config.prague_time = Some(0);
    osaka.config.osaka_time = Some(0);
    let params = osaka.config.blob_schedule.remove("cancun").unwrap();
    osaka.config.blob_schedule.insert("osaka".to_string(), params);
    let (_api, handle) = spawn(NodeConfig::test().with_genesis(Some(osaka))).await;
    // Shortly after mainnet's Osaka activation, where its public schedule allows more blobs.
    assert_eq!(simulate_five_blobs(&handle, Some(1_764_798_563)).await, FIVE_BLOBS_OVER_LIMIT);

    // Execution allows the schedule's per-transaction limit above Cancun's default of six, also
    // after a reset and in a fork of this node.
    let (api, handle) = spawn(with_max_blobs(8)).await;
    send_seven_blobs(&handle).await;
    api.anvil_reset(None).await.unwrap();
    send_seven_blobs(&handle).await;
    let (_api, fork) = spawn(fork_of(handle.http_endpoint())).await;
    send_seven_blobs(&fork).await;
    // Osaka fixes the per-transaction limit at six, whatever the endpoint reports.
    let (_api, fork) =
        spawn(fork_of(handle.http_endpoint()).with_hardfork(Some(EthereumHardfork::Osaka.into())))
            .await;
    let error = fork.http_provider().send_transaction(seven_blob_tx(&fork)).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "server returned an error response: error code -32003: too many blobs in one transaction, have: 7, max: 6"
    );

    // The schedule describes the local chain, so a fork of an unknown chain keeps the default.
    let (_origin_api, origin) = spawn(NodeConfig::test().with_chain_id(Some(19763u64))).await;
    let fork_url =
        spawn_rpc_proxy_rejecting_method_after(origin.http_endpoint(), "anvil_nodeInfo", 0).await;
    let (_api, handle) = spawn(
        NodeConfig::test()
            .with_genesis(Some(serde_json::from_str(GENESIS_HEADER).unwrap()))
            .with_eth_rpc_url(Some(fork_url)),
    )
    .await;
    handle.http_provider().call(push0()).await.unwrap();

    // A partial schedule that stops before London keeps the default hardfork.
    let genesis: Genesis = serde_json::from_str(GENESIS).unwrap();
    let (_api, handle) = spawn(NodeConfig::test().with_genesis(Some(genesis))).await;
    handle.http_provider().call(push0()).await.unwrap();
}

const FIVE_BLOBS_OVER_LIMIT: &str = "server returned an error response: error code -32602: blob gas usage exceeds the limit of 524288 gas per block.";

/// Simulates a block with five blobs, optionally at `time`, and returns its error.
async fn simulate_five_blobs(handle: &NodeHandle, time: Option<u64>) -> String {
    let from = handle.dev_wallets().next().unwrap().address();
    let blob_call = |count: usize| {
        json!({
            "from": from,
            "to": Address::ZERO,
            "maxFeePerBlobGas": "0x1",
            "blobVersionedHashes": vec![format!("0x01{}", "00".repeat(31)); count],
        })
    };
    let block_overrides = time.map(|time| json!({"time": format!("0x{time:x}")}));
    let payload = json!({
        "blockStateCalls": [{"blockOverrides": block_overrides, "calls": [blob_call(3), blob_call(2)]}]
    });
    handle
        .http_provider()
        .client()
        .request::<_, Value>("eth_simulateV1", (payload, "latest"))
        .await
        .unwrap_err()
        .to_string()
}

/// Returns a seven-blob transaction from the first dev account.
fn seven_blob_tx(handle: &NodeHandle) -> WithOtherFields<TransactionRequest> {
    let sidecar: BlobTransactionSidecar =
        SidecarBuilder::<SimpleCoder>::from_slice(&vec![1u8; 6 * DATA_GAS_PER_BLOB as usize])
            .build()
            .unwrap();
    assert_eq!(sidecar.blobs.len(), 7);
    WithOtherFields::new(
        TransactionRequest::default()
            .with_from(handle.dev_wallets().next().unwrap().address())
            .with_to(Address::ZERO)
            .with_max_fee_per_blob_gas(1_000_000_000)
            .with_blob_sidecar_4844(sidecar),
    )
}

/// Sends a seven-blob transaction and asserts it is mined.
async fn send_seven_blobs(handle: &NodeHandle) {
    let pending = handle.http_provider().send_transaction(seven_blob_tx(handle)).await.unwrap();
    let receipt = timeout(Duration::from_secs(10), pending.get_receipt()).await.unwrap().unwrap();
    assert!(receipt.status());
    assert_eq!(receipt.blob_gas_used, Some(7 * DATA_GAS_PER_BLOB));
}
