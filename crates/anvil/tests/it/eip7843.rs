//! EIP-7843 `slotNumber` tests.

use alloy_consensus::Header;
use alloy_eips::eip7928::EMPTY_BLOCK_ACCESS_LIST_HASH;
use alloy_genesis::Genesis;
use alloy_network::{AnyHeader, TransactionBuilder};
use alloy_primitives::{B256, Bytes, U256, bytes};
use alloy_provider::Provider;
use alloy_rpc_types::{BlockId, TransactionRequest};
use alloy_serde::WithOtherFields;
use anvil::{NodeConfig, spawn};
use foundry_evm_hardforks::EthereumHardfork;
use serde_json::{Value, json};

/// Returns SLOTNUM as a 32-byte word: SLOTNUM PUSH0 MSTORE PUSH1 0x20 PUSH0 RETURN.
const SLOTNUM_PROBE: Bytes = bytes!("4b5f5260205ff3");

fn amsterdam_genesis_with_slot(slot: u64) -> Genesis {
    serde_json::from_value(json!({
        "config": {"chainId": 31337, "londonBlock": 0, "amsterdamTime": 0},
        "timestamp": "0x0",
        "gasLimit": "0x1c9c380",
        "difficulty": "0x0",
        "alloc": {},
        "slotNumber": format!("{slot:#x}")
    }))
    .unwrap()
}

fn assert_header_slot(hash: &B256, inner: &AnyHeader, slot: Option<u64>) {
    assert_eq!(inner.slot_number, slot);
    let consensus = inner.clone().try_into_header().unwrap();
    assert_eq!(consensus.slot_number, slot);
    assert_eq!(*hash, consensus.hash_slow());
}

/// `slotNumber` is part of the Amsterdam header hash and matches `SLOTNUM`.
#[tokio::test(flavor = "multi_thread")]
async fn amsterdam_mined_header_slot_number_matches_slotnum() {
    let (api, handle) =
        spawn(NodeConfig::test().with_hardfork(Some(EthereumHardfork::Amsterdam.into()))).await;
    let provider = handle.http_provider();

    let genesis = provider.get_block(BlockId::earliest()).await.unwrap().unwrap();
    assert_eq!(genesis.header.number, 0);
    assert_header_slot(&genesis.header.hash, &genesis.header.inner, Some(0));
    assert_eq!(genesis.header.block_access_list_hash, Some(EMPTY_BLOCK_ACCESS_LIST_HASH));

    let probe = WithOtherFields::new(TransactionRequest::default().with_input(SLOTNUM_PROBE));
    api.mine_one().await.unwrap();
    api.mine_one().await.unwrap();

    for number in 1..=2 {
        let block = provider.get_block(BlockId::number(number)).await.unwrap().unwrap();
        let output = provider.call(probe.clone()).block(BlockId::number(number)).await.unwrap();
        let slot = U256::from_be_slice(&output).to::<u64>();
        assert_header_slot(&block.header.hash, &block.header.inner, Some(slot));
    }

    let pending = provider.get_block(BlockId::pending()).await.unwrap().unwrap();
    let output = provider.call(probe).block(BlockId::pending()).await.unwrap();
    assert_header_slot(
        &pending.header.hash,
        &pending.header.inner,
        Some(U256::from_be_slice(&output).to::<u64>()),
    );
}

/// `genesis.json` `slotNumber` is the Amsterdam genesis slot, the first mined slot, and `SLOTNUM`.
#[tokio::test(flavor = "multi_thread")]
async fn amsterdam_genesis_slot_number_seeds_mined_header_and_slotnum() {
    let (api, handle) =
        spawn(NodeConfig::test().with_genesis(Some(amsterdam_genesis_with_slot(7)))).await;
    let provider = handle.http_provider();

    let genesis_block = provider.get_block(BlockId::earliest()).await.unwrap().unwrap();
    assert_header_slot(&genesis_block.header.hash, &genesis_block.header.inner, Some(7));

    let probe = WithOtherFields::new(TransactionRequest::default().with_input(SLOTNUM_PROBE));
    api.mine_one().await.unwrap();
    let block = provider.get_block(BlockId::number(1)).await.unwrap().unwrap();
    let output = provider.call(probe).block(BlockId::number(1)).await.unwrap();
    assert_eq!(U256::from_be_slice(&output).to::<u64>(), 7);
    assert_header_slot(&block.header.hash, &block.header.inner, Some(7));
}

/// A simulated Amsterdam block reports the slot `SLOTNUM` reads in it.
#[tokio::test(flavor = "multi_thread")]
async fn amsterdam_simulated_header_slot_number_matches_slotnum() {
    let (_api, handle) =
        spawn(NodeConfig::test().with_genesis(Some(amsterdam_genesis_with_slot(7)))).await;
    let probe = "0xc000000000000000000000000000000000000000";
    let blocks: Value = handle
        .http_provider()
        .raw_request(
            "eth_simulateV1".into(),
            json!([{
                "blockStateCalls": [{
                    "stateOverrides": {probe: {"code": SLOTNUM_PROBE}},
                    "calls": [{"to": probe}]
                }]
            }, "latest"]),
        )
        .await
        .unwrap();

    let block = &blocks[0];
    let header = serde_json::from_value::<Header>(block.clone()).unwrap();
    assert_eq!(block["hash"], json!(header.hash_slow()));
    assert_eq!(header.slot_number, Some(7));
    assert_eq!(block["calls"][0]["returnData"], format!("0x{:064x}", 7));
}

/// A state loaded without blocks keeps its checkpoint slot in the synthesized Amsterdam header.
#[tokio::test(flavor = "multi_thread")]
async fn amsterdam_load_state_without_blocks_keeps_slot_number() {
    let config = NodeConfig::test().with_hardfork(Some(EthereumHardfork::Amsterdam.into()));
    let (api, _handle) = spawn(config.clone()).await;
    api.mine_one().await.unwrap();
    let mut state = api.serialized_state(false).await.unwrap();
    state.blocks.clear();
    state.block.as_mut().unwrap().slot_num = 7;

    let (api, handle) = spawn(config).await;
    api.anvil_load_state(serde_json::to_vec(&state).unwrap().into()).await.unwrap();
    let provider = handle.http_provider();
    let block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    assert_eq!(block.header.number, 1);
    assert_eq!(block.header.block_access_list_hash, Some(EMPTY_BLOCK_ACCESS_LIST_HASH));
    assert_header_slot(&block.header.hash, &block.header.inner, Some(7));

    // The restored block env carries the slot into the next mined block.
    api.mine_one().await.unwrap();
    let block = provider.get_block(BlockId::number(2)).await.unwrap().unwrap();
    let probe = WithOtherFields::new(TransactionRequest::default().with_input(SLOTNUM_PROBE));
    let output = provider.call(probe).block(BlockId::number(2)).await.unwrap();
    assert_eq!(U256::from_be_slice(&output).to::<u64>(), 7);
    assert_header_slot(&block.header.hash, &block.header.inner, Some(7));
}
