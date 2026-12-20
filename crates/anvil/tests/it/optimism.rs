//! Tests for OP chain support.

use crate::utils::{http_provider, http_provider_with_signer};
use alloy_consensus::{
    EMPTY_ROOT_HASH, Eip658Value, Header, Receipt, SidecarBuilder, SimpleCoder,
    proofs::calculate_receipt_root,
};
use alloy_eips::{calc_next_block_base_fee, eip1559::BaseFeeParams, eip2718::Encodable2718};
use alloy_genesis::{Genesis, GenesisAccount};
use alloy_network::{
    EthereumWallet, NetworkTransactionBuilder, ReceiptResponse, TransactionBuilder,
    TransactionBuilder4844,
};
use alloy_primitives::{Address, B256, Bloom, Bytes, TxHash, TxKind, U256, address, b256, bytes};
use alloy_provider::{Provider, ext::TraceApi};
use alloy_rpc_types::{
    BlockId, BlockNumberOrTag, TransactionRequest, anvil::Forking, trace::parity::Action,
};
use alloy_serde::{OtherFields, WithOtherFields};
use anvil::{
    NodeConfig,
    eth::{fees::INITIAL_BASE_FEE, pool::transactions::TransactionOrder},
    spawn,
};
use axum::{Json, Router, routing::post};
use foundry_common::provider::redact_url;
use foundry_evm_hardforks::OpHardfork;
use foundry_evm_networks::NetworkConfigs;
use foundry_primitives::FoundryReceiptEnvelope;
use op_alloy_consensus::{
    L2_TO_L1_MESSAGE_PASSER_ADDRESS, OpDepositReceipt, OpDepositReceiptWithBloom, TxDeposit,
};
use op_alloy_rpc_types::OpTransactionFields;
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[cfg(feature = "base")]
use foundry_evm_hardforks::BaseUpgrade;

#[tokio::test(flavor = "multi_thread")]
async fn inferred_optimism_forks_require_op_stack_source_resets() {
    let (_optimism_api, optimism_handle) = spawn(NodeConfig::test().with_optimism()).await;
    let (ethereum_api, _) = spawn(NodeConfig::test()).await;

    ethereum_api
        .anvil_reset(Some(Forking {
            json_rpc_url: Some(optimism_handle.http_endpoint()),
            block_number: Some(0),
        }))
        .await
        .unwrap();
    let node_info = ethereum_api.anvil_node_info().await.unwrap();
    assert_eq!(node_info.network.as_deref(), Some("ethereum"));
    assert_eq!(node_info.fork_config.fork_url, Some(redact_url(&optimism_handle.http_endpoint())));

    let (optimism_api, _) = spawn(
        NodeConfig::test()
            .with_no_storage_caching(true)
            .with_eth_rpc_url(Some(optimism_handle.http_endpoint()))
            .with_fork_block_number(Some(0u64)),
    )
    .await;
    let (_ethereum_origin_api, ethereum_origin) = spawn(NodeConfig::test()).await;
    let original_node_info = optimism_api.anvil_node_info().await.unwrap();
    let error = optimism_api
        .anvil_reset(Some(Forking {
            json_rpc_url: Some(ethereum_origin.http_endpoint()),
            block_number: Some(0),
        }))
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "cannot reset Anvil across network families (optimism -> ethereum); start a new instance with matching network configuration"
    );
    let node_info = optimism_api.anvil_node_info().await.unwrap();
    assert_eq!(node_info.network.as_deref(), Some("optimism"));
    assert_eq!(node_info.fork_config.fork_url, Some(redact_url(&optimism_handle.http_endpoint())));
    assert_eq!(
        node_info.fork_config.fork_block_number,
        original_node_info.fork_config.fork_block_number
    );
    optimism_api.mine_one().await.unwrap();
}

#[cfg(feature = "base")]
#[tokio::test(flavor = "multi_thread")]
async fn inferred_optimism_fork_reset_to_base_preserves_execution_hardfork() {
    let timestamp = 1_710_374_401u64;
    let (_, optimism_origin) = spawn(
        NodeConfig::test()
            .with_optimism()
            .with_hardfork(Some(OpHardfork::Ecotone.into()))
            .with_genesis_timestamp(Some(timestamp)),
    )
    .await;
    let (api, _) = spawn(
        NodeConfig::test()
            .with_eth_rpc_url(Some(optimism_origin.http_endpoint()))
            .with_fork_block_number(Some(0u64)),
    )
    .await;
    assert!(api.backend.is_optimism());
    assert_eq!(api.backend.hardfork(), OpHardfork::Ecotone.into());

    let (_, base_origin) = spawn(
        NodeConfig::test_base()
            .with_hardfork(Some(BaseUpgrade::Ecotone.into()))
            .with_genesis_timestamp(Some(timestamp)),
    )
    .await;
    api.anvil_reset(Some(Forking {
        json_rpc_url: Some(base_origin.http_endpoint()),
        block_number: Some(0),
    }))
    .await
    .unwrap();

    assert!(api.backend.is_optimism());
    assert_eq!(api.backend.hardfork(), OpHardfork::Ecotone.into());
    api.mine_one().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn test_deposits_not_supported_if_optimism_disabled() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let accounts: Vec<_> = handle.dev_wallets().collect();
    let from = accounts[0].address();
    let to = accounts[1].address();

    let tx = TransactionRequest::default()
        .with_from(from)
        .with_to(to)
        .with_value(U256::from(1234))
        .with_gas_limit(21000);

    let op_fields = OpTransactionFields {
        source_hash: Some(B256::ZERO),
        mint: Some(0),
        is_system_tx: Some(true),
        deposit_receipt_version: None,
    };

    let other = serde_json::to_value(op_fields).unwrap().try_into().unwrap();

    let tx = WithOtherFields { inner: tx, other };

    let err = provider.send_transaction(tx).await.unwrap_err();
    let s = err.to_string();
    assert!(s.contains("op-stack deposit tx received but is not supported"), "{s:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_send_value_deposit_transaction() {
    // enable the Optimism flag
    let (api, handle) =
        spawn(NodeConfig::test().with_networks(NetworkConfigs::with_optimism())).await;

    let accounts: Vec<_> = handle.dev_wallets().collect();
    let signer: EthereumWallet = accounts[0].clone().into();
    let from = accounts[0].address();
    let to = accounts[1].address();

    let provider = http_provider_with_signer(&handle.http_endpoint(), signer);

    let send_value = U256::from(1234);
    let before_balance_to = provider.get_balance(to).await.unwrap();

    let op_fields = OpTransactionFields {
        source_hash: Some(B256::ZERO),
        mint: Some(0),
        is_system_tx: Some(true),
        deposit_receipt_version: None,
    };

    let other = serde_json::to_value(op_fields).unwrap().try_into().unwrap();
    let tx = TransactionRequest::default()
        .with_from(from)
        .with_to(to)
        .with_value(send_value)
        .with_gas_limit(21000);
    let tx: WithOtherFields<TransactionRequest> = WithOtherFields { inner: tx, other };

    let pending = provider.send_transaction(tx).await.unwrap().register().await.unwrap();

    // mine block
    api.evm_mine(None).await.unwrap();

    let receipt =
        provider.get_transaction_receipt(pending.tx_hash().to_owned()).await.unwrap().unwrap();
    assert_eq!(receipt.from, from);
    assert_eq!(receipt.to, Some(to));

    // the recipient should have received the value
    let after_balance_to = provider.get_balance(to).await.unwrap();
    assert_eq!(after_balance_to, before_balance_to + send_value);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_fields_do_not_override_op_deposit_classification() {
    let (_api, handle) =
        spawn(NodeConfig::test().with_networks(NetworkConfigs::with_optimism())).await;
    let provider = handle.http_provider();
    let accounts: Vec<_> = handle.dev_wallets().collect();

    let op_fields = OpTransactionFields {
        source_hash: Some(B256::ZERO),
        mint: Some(0),
        is_system_tx: Some(true),
        deposit_receipt_version: None,
    };
    let mut other = OtherFields::try_from(serde_json::to_value(op_fields).unwrap()).unwrap();
    other.insert("calls".to_string(), json!([]));
    let tx = WithOtherFields {
        inner: TransactionRequest::default()
            .with_from(accounts[0].address())
            .with_to(accounts[1].address())
            .with_gas_limit(21_000),
        other,
    };

    provider.call(tx).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn test_call_does_not_charge_operator_fee() {
    let (api, handle) = spawn(
        NodeConfig::test()
            .with_networks(NetworkConfigs::with_optimism())
            .with_hardfork(Some(OpHardfork::Isthmus.into())),
    )
    .await;
    let provider = handle.http_provider();
    let caller = Address::random();
    let target = Address::random();
    let l1_block = address!("0x4200000000000000000000000000000000000015");
    let mut operator_fee_params = [0u8; 32];
    operator_fee_params[24..].copy_from_slice(&1_351_351_351_351u64.to_be_bytes());

    api.anvil_set_storage_at(l1_block, U256::from(8), B256::from(operator_fee_params))
        .await
        .unwrap();
    api.anvil_set_code(target, Bytes::from_static(&[0x00])).await.unwrap();

    let request = WithOtherFields::new(
        TransactionRequest::default().with_from(caller).with_to(target).with_gas_limit(21_000),
    );
    provider.call(request.clone()).await.unwrap();
    provider.call(WithOtherFields::new(request.inner.clone().with_gas_price(0))).await.unwrap();

    let priced_request = WithOtherFields::new(request.inner.with_gas_price(1_000_000_000));
    let err = provider.call(priced_request).await.unwrap_err();
    assert!(err.to_string().contains("Insufficient funds for gas * price + value"), "{err}");

    let value_request = WithOtherFields::new(
        TransactionRequest::default()
            .with_from(caller)
            .with_to(target)
            .with_gas_limit(21_000)
            .with_value(U256::ONE),
    );
    let err = provider.call(value_request).await.unwrap_err();
    assert!(err.to_string().contains("Insufficient funds for gas * price + value"), "{err}");

    for validation in [false, true] {
        let err = provider
            .raw_request::<_, Value>(
                "eth_simulateV1".into(),
                (json!({
                    "blockStateCalls": [{
                        "calls": [{
                            "from": caller,
                            "to": target,
                            "gas": "0x5208",
                            "maxFeePerGas": "0x3b9aca00",
                            "maxPriorityFeePerGas": "0x0"
                        }]
                    }],
                    "validation": validation,
                }),),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Insufficient funds for gas * price + value"), "{err}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_simulated_op_deposit_receipt_root_includes_canyon_fields() {
    let (_api, handle) = spawn(
        NodeConfig::test()
            .with_networks(NetworkConfigs::with_optimism())
            .with_hardfork(Some(OpHardfork::Canyon.into())),
    )
    .await;
    let provider = handle.http_provider();
    let accounts: Vec<_> = handle.dev_wallets().collect();
    let response = provider
        .raw_request::<_, Value>(
            "eth_simulateV1".into(),
            (json!({
                "blockStateCalls": [{
                    "calls": [{
                        "from": accounts[0].address(),
                        "to": accounts[1].address(),
                        "gas": "0x5208",
                        "sourceHash": B256::ZERO,
                        "mint": "0x0",
                        "isSystemTx": false,
                        "calls": [],
                    }]
                }],
                "returnFullTransactions": true,
            }),),
        )
        .await
        .unwrap();

    assert_eq!(response[0]["transactions"][0]["type"], "0x7e");
    let gas_used = u64::from_str_radix(
        response[0]["calls"][0]["gasUsed"].as_str().unwrap().trim_start_matches("0x"),
        16,
    )
    .unwrap();
    let receipt =
        Receipt { status: Eip658Value::Eip658(true), cumulative_gas_used: gas_used, logs: vec![] }
            .with_bloom();
    let receipt = FoundryReceiptEnvelope::Deposit(OpDepositReceiptWithBloom {
        receipt: OpDepositReceipt {
            inner: receipt.receipt,
            deposit_nonce: Some(0),
            deposit_receipt_version: Some(1),
        },
        logs_bloom: receipt.logs_bloom,
    });
    assert_eq!(response[0]["receiptsRoot"], json!(calculate_receipt_root(&[receipt])));
}

/// Mines a deposit from a sender whose nonce is already `2` and returns its receipt as JSON.
async fn mine_deposit_receipt_after_two_transfers(config: NodeConfig) -> Value {
    let (api, handle) = spawn(config).await;

    let accounts: Vec<_> = handle.dev_wallets().collect();
    let from = accounts[0].address();
    let to = accounts[1].address();
    // Unsigned requests go through `eth_sendTransaction`, which is where deposits are built.
    let provider = http_provider(&handle.http_endpoint());

    // Move the sender past nonce zero so pre- and post-execution nonces differ.
    for _ in 0..2 {
        let tx = TransactionRequest::default().with_from(from).with_to(to).with_value(U256::ONE);
        provider
            .send_transaction(WithOtherFields::new(tx))
            .await
            .unwrap()
            .get_receipt()
            .await
            .unwrap();
    }
    assert_eq!(provider.get_transaction_count(from).await.unwrap(), 2);

    let other: OtherFields =
        json!({ "sourceHash": B256::ZERO, "mint": "0x0", "isSystemTx": false }).try_into().unwrap();
    let tx = TransactionRequest::default()
        .with_from(from)
        .with_to(to)
        .with_value(U256::ONE)
        .with_gas_limit(21000);
    let pending = provider
        .send_transaction(WithOtherFields { inner: tx, other })
        .await
        .unwrap()
        .register()
        .await
        .unwrap();
    api.evm_mine(None).await.unwrap();
    assert_eq!(provider.get_transaction_count(from).await.unwrap(), 3);

    provider
        .raw_request::<_, Value>("eth_getTransactionReceipt".into(), (pending.tx_hash(),))
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn test_mined_deposit_receipt_uses_pre_execution_nonce() {
    let receipt = mine_deposit_receipt_after_two_transfers(
        NodeConfig::test().with_networks(NetworkConfigs::with_optimism()),
    )
    .await;

    assert_eq!(receipt["type"], json!("0x7E"));
    assert_eq!(receipt["depositNonce"], json!("0x2"));
    assert_eq!(receipt["depositReceiptVersion"], json!("0x1"));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_mined_deposit_receipt_omits_metadata_before_regolith() {
    let receipt = mine_deposit_receipt_after_two_transfers(
        NodeConfig::test()
            .with_networks(NetworkConfigs::with_optimism())
            .with_hardfork(Some(OpHardfork::Bedrock.into())),
    )
    .await;

    assert_eq!(receipt["type"], json!("0x7E"));
    assert_eq!(receipt["depositNonce"], Value::Null);
    assert_eq!(receipt["depositReceiptVersion"], Value::Null);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_send_value_raw_deposit_transaction() {
    // enable the Optimism flag
    let (api, handle) =
        spawn(NodeConfig::test().with_networks(NetworkConfigs::with_optimism())).await;

    let accounts: Vec<_> = handle.dev_wallets().collect();
    let signer: EthereumWallet = accounts[0].clone().into();
    let from = accounts[0].address();
    let to = accounts[1].address();

    let provider = http_provider_with_signer(&handle.http_endpoint(), signer.clone());

    let send_value = U256::from(1234);
    let before_balance_to = provider.get_balance(to).await.unwrap();

    let tx = TransactionRequest::default()
        .with_chain_id(31337)
        .with_nonce(0)
        .with_from(from)
        .with_to(to)
        .with_value(send_value)
        .with_gas_limit(21_000)
        .with_max_fee_per_gas(20_000_000_000)
        .with_max_priority_fee_per_gas(1_000_000_000);

    let op_fields = OpTransactionFields {
        source_hash: Some(B256::ZERO),
        mint: Some(0),
        is_system_tx: Some(true),
        deposit_receipt_version: None,
    };
    let other = serde_json::to_value(op_fields).unwrap().try_into().unwrap();
    let tx = WithOtherFields { inner: tx, other };
    let tx_envelope: alloy_network::AnyTxEnvelope = tx.build(&signer).await.unwrap();
    let mut tx_buffer = Vec::with_capacity(tx_envelope.encode_2718_len());
    tx_envelope.encode_2718(&mut tx_buffer);
    let tx_encoded = tx_buffer.as_slice();

    let pending =
        provider.send_raw_transaction(tx_encoded).await.unwrap().register().await.unwrap();

    // mine block
    api.evm_mine(None).await.unwrap();

    let receipt =
        provider.get_transaction_receipt(pending.tx_hash().to_owned()).await.unwrap().unwrap();
    assert_eq!(receipt.from, from);
    assert_eq!(receipt.to, Some(to));

    // the recipient should have received the value
    let after_balance_to = provider.get_balance(to).await.unwrap();
    assert_eq!(after_balance_to, before_balance_to + send_value);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_deposit_transaction_hash_matches_sepolia() {
    // enable the Optimism flag
    let (_api, handle) =
        spawn(NodeConfig::test().with_networks(NetworkConfigs::with_optimism())).await;

    let accounts: Vec<_> = handle.dev_wallets().collect();
    let signer: EthereumWallet = accounts[0].clone().into();
    // https://sepolia-optimism.etherscan.io/tx/0xbf8b5f08c43e4b860715cd64fc0849bbce0d0ea20a76b269e7bc8886d112fca7
    let tx_hash: TxHash =
        b256!("0xbf8b5f08c43e4b860715cd64fc0849bbce0d0ea20a76b269e7bc8886d112fca7");

    // https://sepolia-optimism.etherscan.io/getRawTx?tx=0xbf8b5f08c43e4b860715cd64fc0849bbce0d0ea20a76b269e7bc8886d112fca7
    let raw_deposit_tx = alloy_primitives::hex::decode(
        "7ef861a0dfd7ae78bf3c414cfaa77f13c0205c82eb9365e217b2daa3448c3156b69b27ac94778f2146f48179643473b82931c4cd7b8f153efd94778f2146f48179643473b82931c4cd7b8f153efd872386f26fc10000872386f26fc10000830186a08080",
    )
    .unwrap();

    let provider = http_provider_with_signer(&handle.http_endpoint(), signer.clone());

    let receipt = provider
        .send_raw_transaction(raw_deposit_tx.as_slice())
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();

    assert_eq!(receipt.transaction_hash, tx_hash);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_deposit_tx_checks_sufficient_funds_after_applying_deposited_value() {
    // enable the Optimism flag
    let (_api, handle) =
        spawn(NodeConfig::test().with_networks(NetworkConfigs::with_optimism())).await;

    let provider = http_provider(&handle.http_endpoint());

    let sender = Address::random();
    let recipient = Address::random();
    let send_value = 1_000_000_000_u128;

    let sender_prev_balance = provider.get_balance(sender).await.unwrap();
    assert_eq!(sender_prev_balance, U256::ZERO);

    let recipient_prev_balance = provider.get_balance(recipient).await.unwrap();
    assert_eq!(recipient_prev_balance, U256::ZERO);

    let deposit_tx = TxDeposit {
        source_hash: B256::ZERO,
        from: sender,
        to: TxKind::Call(recipient),
        mint: send_value,
        value: U256::from(send_value),
        gas_limit: 21_000,
        is_system_transaction: false,
        input: Vec::new().into(),
    };

    let mut tx_buffer = Vec::new();
    deposit_tx.encode_2718(&mut tx_buffer);

    provider.send_raw_transaction(&tx_buffer).await.unwrap().get_receipt().await.unwrap();

    let sender_new_balance = provider.get_balance(sender).await.unwrap();
    // sender should've sent the entire deposited value to recipient
    assert_eq!(sender_new_balance, U256::ZERO);

    let recipient_new_balance = provider.get_balance(recipient).await.unwrap();
    // recipient should've received the entire deposited value
    assert_eq!(recipient_new_balance, U256::from(send_value));
}

#[test]
fn preserves_op_fields_in_convert_to_anvil_receipt() {
    let receipt_json = json!({
        "status": "0x1",
        "cumulativeGasUsed": "0x74e483",
        "logs": [],
        "logsBloom": Bloom::default(),
        "type": "0x2",
        "transactionHash": "0x91181b0dca3b29aa136eeb2f536be5ce7b0aebc949be1c44b5509093c516097d",
        "transactionIndex": "0x10",
        "blockHash": "0x54bafb12e8cea9bb355fbf03a4ac49e42a2a1a80fa6cf4364b342e2de6432b5d",
        "blockNumber": "0x7b1ab93",
        "gasUsed": "0xc222",
        "effectiveGasPrice": "0x18961",
        "from": "0x2d815240a61731c75fa01b2793e1d3ed09f289d0",
        "to":   "0x4200000000000000000000000000000000000000",
        "contractAddress": Value::Null,
        "l1BaseFeeScalar":     "0x146b",
        "l1BlobBaseFee":       "0x6a83078",
        "l1BlobBaseFeeScalar": "0xf79c5",
        "l1Fee":               "0x51a9af7fd3",
        "l1GasPrice":          "0x972fe4acc",
        "l1GasUsed":           "0x640",
    });

    let receipt: alloy_network::AnyTransactionReceipt =
        serde_json::from_value(receipt_json).expect("valid receipt json");

    let converted =
        foundry_primitives::FoundryTxReceipt::try_from(receipt).expect("conversion should succeed");
    let converted_json = serde_json::to_value(&converted).expect("serialize to json");

    for (key, expected) in [
        ("l1Fee", "0x51a9af7fd3"),
        ("l1GasPrice", "0x972fe4acc"),
        ("l1GasUsed", "0x640"),
        ("l1BaseFeeScalar", "0x146b"),
        ("l1BlobBaseFee", "0x6a83078"),
        ("l1BlobBaseFeeScalar", "0xf79c5"),
    ] {
        let got = converted_json.get(key).and_then(Value::as_str);
        assert_eq!(got, Some(expected), "field `{key}` mismatch");
    }
}

const GAS_TRANSFER: u64 = 21_000;

async fn spawn_rpc_proxy_with_extra_data(endpoint: String, extra_data: &'static str) -> String {
    let client = reqwest::Client::new();
    let router = Router::new().route(
        "/",
        post(move |Json(request): Json<Value>| {
            let client = client.clone();
            let endpoint = endpoint.clone();
            async move {
                let mut response = client
                    .post(endpoint)
                    .json(&request)
                    .send()
                    .await
                    .unwrap()
                    .json::<Value>()
                    .await
                    .unwrap();
                if matches!(
                    request.get("method").and_then(Value::as_str),
                    Some("eth_getBlockByHash" | "eth_getBlockByNumber")
                ) && let Some(block) = response.get_mut("result").and_then(Value::as_object_mut)
                {
                    block.insert("extraData".to_string(), Value::String(extra_data.to_string()));
                }
                Json(response)
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{address}")
}

#[tokio::test(flavor = "multi_thread")]
async fn jovian_mining_and_simulation_use_da_footprint() {
    const DA_FOOTPRINT_SCALAR: u16 = 400;
    const EXPECTED_DA_FOOTPRINT: u64 = 100 * DA_FOOTPRINT_SCALAR as u64;
    const JOVIAN_EXTRA_DATA: &str = "0x01000000fa000000020000000000000000";
    const TRANSACTION_COUNT: usize = 30;
    const OVERFLOW_TRANSACTION_COUNT: usize = 26;

    let (origin_api, origin) = spawn(
        NodeConfig::test()
            .with_chain_id(Some(8453u64))
            .with_networks(NetworkConfigs::with_optimism())
            .with_hardfork(Some(OpHardfork::Jovian.into()))
            .with_gas_limit(Some(30_000_000)),
    )
    .await;
    let l1_block = address!("0x4200000000000000000000000000000000000015");
    let mut scalar_slot = [0u8; 32];
    scalar_slot[18..20].copy_from_slice(&DA_FOOTPRINT_SCALAR.to_be_bytes());
    origin_api
        .anvil_set_storage_at(l1_block, U256::from(8), B256::from(scalar_slot))
        .await
        .unwrap();

    let fork_url = spawn_rpc_proxy_with_extra_data(origin.http_endpoint(), JOVIAN_EXTRA_DATA).await;
    let (api, handle) = spawn(
        NodeConfig::test()
            .with_no_storage_caching(true)
            .with_eth_rpc_url(Some(fork_url))
            .with_fork_block_number(Some(0u64))
            .with_hardfork(Some(OpHardfork::Jovian.into())),
    )
    .await;
    let wallet = handle.dev_wallets().next().unwrap();
    let to = Address::random();
    let provider = http_provider_with_signer(&handle.http_endpoint(), wallet.clone().into());

    let simulated = provider
        .raw_request::<_, Value>(
            "eth_simulateV1".into(),
            (json!({
                "blockStateCalls": [{
                    "calls": [{
                        "from": wallet.address(),
                        "to": to,
                        "gas": "0x5208",
                    }]
                }]
            }),),
        )
        .await
        .unwrap();
    assert_eq!(simulated[0]["blobGasUsed"], json!(format!("0x{EXPECTED_DA_FOOTPRINT:x}")));
    assert_eq!(simulated[0]["excessBlobGas"], "0x0");

    let calls = (0..TRANSACTION_COUNT)
        .map(|_| json!({ "from": wallet.address(), "to": to, "gas": "0x5208" }))
        .collect::<Vec<_>>();
    let simulated = provider
        .raw_request::<_, Value>(
            "eth_simulateV1".into(),
            (json!({ "blockStateCalls": [{ "calls": calls }] }),),
        )
        .await
        .unwrap();
    assert_eq!(
        simulated[0]["blobGasUsed"],
        json!(format!("0x{:x}", TRANSACTION_COUNT as u64 * EXPECTED_DA_FOOTPRINT))
    );

    let calls = (0..OVERFLOW_TRANSACTION_COUNT)
        .map(|_| json!({ "from": wallet.address(), "to": to, "gas": "0x5208" }))
        .collect::<Vec<_>>();
    let overflow: Result<Value, _> = provider
        .raw_request(
            "eth_simulateV1".into(),
            (json!({
                "blockStateCalls": [{
                    "blockOverrides": { "gasLimit": "0xf4240" },
                    "calls": calls,
                }]
            }),),
        )
        .await;
    let error = overflow.unwrap_err();
    assert!(
        error.as_error_resp().unwrap().message.starts_with("blob gas usage exceeds the limit of ")
    );

    api.anvil_set_auto_mine(false).await.unwrap();
    let mut pending = Vec::new();
    for _ in 0..TRANSACTION_COUNT {
        pending.push(
            provider
                .send_transaction(WithOtherFields::new(
                    TransactionRequest::default().with_to(to).with_value(U256::ONE),
                ))
                .await
                .unwrap(),
        );
    }
    api.mine_one().await.unwrap();
    pending.remove(0).get_receipt().await.unwrap();
    let transaction_block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    assert_eq!(transaction_block.transactions.len(), TRANSACTION_COUNT);
    assert_eq!(
        transaction_block.header.blob_gas_used,
        Some(TRANSACTION_COUNT as u64 * EXPECTED_DA_FOOTPRINT)
    );
    assert_eq!(transaction_block.header.excess_blob_gas, Some(0));

    api.mine_one().await.unwrap();
    let next_block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    assert_eq!(
        next_block.header.base_fee_per_gas,
        Some(calc_next_block_base_fee(
            transaction_block.header.blob_gas_used.unwrap(),
            transaction_block.header.gas_limit,
            transaction_block.header.base_fee_per_gas.unwrap(),
            BaseFeeParams::new(250, 2),
        )),
        "Jovian should price the next block from its DA footprint",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn fork_transaction_replay_uses_jovian_da_footprint() {
    const DA_FOOTPRINT_SCALAR: u16 = 400;
    const EXPECTED_DA_FOOTPRINT: u64 = 100 * DA_FOOTPRINT_SCALAR as u64;
    const JOVIAN_ACTIVATION_TIMESTAMP: u64 = 1_764_691_201;

    for (hardfork, timestamp, expected) in [
        (OpHardfork::Isthmus, JOVIAN_ACTIVATION_TIMESTAMP - 2, 0),
        (OpHardfork::Jovian, JOVIAN_ACTIVATION_TIMESTAMP, EXPECTED_DA_FOOTPRINT),
    ] {
        let (origin_api, origin) = spawn(
            NodeConfig::test()
                .with_chain_id(Some(8453u64))
                .with_networks(NetworkConfigs::with_optimism())
                .with_hardfork(Some(hardfork.into()))
                .with_genesis_timestamp(Some(timestamp)),
        )
        .await;
        let l1_block = address!("0x4200000000000000000000000000000000000015");
        let mut scalar_slot = [0u8; 32];
        scalar_slot[18..20].copy_from_slice(&DA_FOOTPRINT_SCALAR.to_be_bytes());
        origin_api
            .anvil_set_storage_at(l1_block, U256::from(8), B256::from(scalar_slot))
            .await
            .unwrap();

        let wallet = origin.dev_wallets().next().unwrap();
        let provider = http_provider_with_signer(&origin.http_endpoint(), wallet.into());
        origin_api.evm_set_next_block_timestamp(timestamp).unwrap();
        let receipt = provider
            .send_transaction(WithOtherFields::new(
                TransactionRequest::default().with_to(Address::random()).with_value(U256::ONE),
            ))
            .await
            .unwrap()
            .get_receipt()
            .await
            .unwrap();

        let (fork_api, _) = spawn(
            NodeConfig::test()
                .with_eth_rpc_url(Some(origin.http_endpoint()))
                .with_fork_transaction_hash(Some(receipt.transaction_hash))
                .with_hardfork(Some(hardfork.into()))
                .with_no_mining(true),
        )
        .await;
        let replayed = fork_api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();

        assert_eq!(replayed.header.blob_gas_used, Some(expected), "hardfork: {hardfork:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn local_jovian_blocks_include_dynamic_fee_parameters() {
    const DA_FOOTPRINT_SCALAR: u16 = 6_000;

    let (api, handle) = spawn(
        NodeConfig::test()
            .with_networks(NetworkConfigs::with_optimism())
            .with_hardfork(Some(OpHardfork::Jovian.into()))
            .with_gas_limit(Some(1_000_000)),
    )
    .await;
    let l1_block = address!("0x4200000000000000000000000000000000000015");
    let mut scalar_slot = [0u8; 32];
    scalar_slot[18..20].copy_from_slice(&DA_FOOTPRINT_SCALAR.to_be_bytes());
    let wallet = handle.dev_wallets().next().unwrap();
    let provider = http_provider_with_signer(&handle.http_endpoint(), wallet.clone().into());
    let transaction = WithOtherFields::new(
        TransactionRequest::default().with_to(Address::random()).with_value(U256::ONE),
    );

    api.anvil_set_storage_at(l1_block, U256::from(8), B256::from(scalar_slot)).await.unwrap();
    provider.send_transaction(transaction.clone()).await.unwrap().get_receipt().await.unwrap();
    let transaction_block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    api.mine_one().await.unwrap();
    let next_block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    assert!(next_block.header.base_fee_per_gas > transaction_block.header.base_fee_per_gas);

    api.anvil_reset(None).await.unwrap();
    api.anvil_set_storage_at(l1_block, U256::from(8), B256::from(scalar_slot)).await.unwrap();
    let provider = http_provider_with_signer(&handle.http_endpoint(), wallet.into());
    provider.send_transaction(transaction).await.unwrap().get_receipt().await.unwrap();
    let transaction_block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    api.mine_one().await.unwrap();

    let block = handle.http_provider().get_block(BlockId::latest()).await.unwrap().unwrap();
    assert_eq!(block.header.extra_data.len(), 17);
    assert_eq!(block.header.extra_data[0], 1);
    assert!(block.header.base_fee_per_gas > transaction_block.header.base_fee_per_gas);
    assert_eq!(block.header.base_fee_per_gas, next_block.header.base_fee_per_gas);
}

/// Test that Optimism uses Canyon base fee params instead of Ethereum params.
///
/// Optimism Canyon uses different EIP-1559 parameters:
/// - elasticity_multiplier: 6 (vs Ethereum's 2)
/// - base_fee_max_change_denominator: 250 (vs Ethereum's 8)
///
/// This means with a full block:
/// - Ethereum: base_fee increases by base_fee * 1 / 8 = 12.5%
/// - Optimism: base_fee increases by base_fee * 5 / 250 = 2%
#[tokio::test(flavor = "multi_thread")]
async fn test_optimism_base_fee_params() {
    // Spawn an Optimism node with a gas limit equal to one transfer (full block scenario)
    let (_api, handle) = spawn(
        NodeConfig::test()
            .with_networks(NetworkConfigs::with_optimism())
            .with_base_fee(Some(INITIAL_BASE_FEE))
            .with_gas_limit(Some(GAS_TRANSFER)),
    )
    .await;

    let wallet = handle.dev_wallets().next().unwrap();
    let signer: EthereumWallet = wallet.clone().into();

    let provider = http_provider_with_signer(&handle.http_endpoint(), signer);

    let tx = TransactionRequest::default().to(Address::random()).with_value(U256::from(1337));
    let tx = WithOtherFields::new(tx);

    // Send first transaction to fill the block
    provider.send_transaction(tx.clone()).await.unwrap().get_receipt().await.unwrap();

    let base_fee = provider
        .get_block(BlockId::latest())
        .await
        .unwrap()
        .unwrap()
        .header
        .base_fee_per_gas
        .unwrap();

    // Send second transaction to fill the next block
    provider.send_transaction(tx.clone()).await.unwrap().get_receipt().await.unwrap();

    let next_base_fee = provider
        .get_block(BlockId::latest())
        .await
        .unwrap()
        .unwrap()
        .header
        .base_fee_per_gas
        .unwrap();

    assert!(next_base_fee > base_fee, "base fee should increase with full block");

    // Optimism Canyon formula: base_fee * (elasticity - 1) / denominator = base_fee * 5 / 250
    // = INITIAL_BASE_FEE * 5 / 250 = 1_000_000_000 * 5 / 250 = 20_000_000
    //
    // Note: Ethereum would be INITIAL_BASE_FEE + 125_000_000 (12.5% increase)
    let expected_op_increase = INITIAL_BASE_FEE * 5 / 250; // 2% increase = 20_000_000
    assert_eq!(
        next_base_fee,
        INITIAL_BASE_FEE + expected_op_increase,
        "Optimism should use Canyon base fee params (2% max increase), not Ethereum's (12.5%)"
    );

    // Explicitly verify it's NOT using Ethereum params (which would give 12.5% increase)
    let ethereum_increase = INITIAL_BASE_FEE / 8; // 125_000_000
    assert_ne!(
        next_base_fee,
        INITIAL_BASE_FEE + ethereum_increase,
        "Should not be using Ethereum base fee params"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn inferred_optimism_fork_uses_optimism_base_fee_params() {
    let (_origin_api, origin_handle) = spawn(
        NodeConfig::test()
            .with_networks(NetworkConfigs::with_optimism())
            .with_base_fee(Some(INITIAL_BASE_FEE))
            .with_gas_limit(Some(GAS_TRANSFER)),
    )
    .await;
    let origin_wallet = origin_handle.dev_wallets().next().unwrap();
    let origin_provider =
        http_provider_with_signer(&origin_handle.http_endpoint(), origin_wallet.into());
    let tx = TransactionRequest::default().to(Address::random()).with_value(U256::ONE);
    origin_provider
        .send_transaction(WithOtherFields::new(tx))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();

    let (fork_api, fork_handle) = spawn(
        NodeConfig::test()
            .with_no_storage_caching(true)
            .with_eth_rpc_url(Some(origin_handle.http_endpoint()))
            .with_fork_block_number(Some(1u64)),
    )
    .await;
    assert_eq!(fork_api.anvil_node_info().await.unwrap().network.as_deref(), Some("optimism"));

    let fork_wallet = fork_handle.dev_wallets().next().unwrap();
    let fork_provider = http_provider_with_signer(&fork_handle.http_endpoint(), fork_wallet.into());
    let tx = TransactionRequest::default().to(Address::random()).with_value(U256::ONE);
    fork_provider
        .send_transaction(WithOtherFields::new(tx))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();

    let block = fork_provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    assert_eq!(block.header.base_fee_per_gas, Some(INITIAL_BASE_FEE + INITIAL_BASE_FEE * 5 / 250));
}

// Mined traces omit nested calls to OP's own precompiles, such as P256VERIFY at 0x100 from Fjord,
// which Ethereum's precompiles at the mapped spec do not include.
#[tokio::test(flavor = "multi_thread")]
async fn test_trace_transaction_omits_nested_op_precompile_calls() {
    let (api, handle) = spawn(NodeConfig::test().with_optimism()).await;
    let provider = handle.http_provider();
    let from = handle.dev_wallets().next().unwrap().address();

    // Zero-value STATICCALL to 0x100, then a zero-value CALL to 0xbeef.
    let caller = Address::repeat_byte(0x42);
    let code = bytes!("60006000600060006101005afa506000600060006000600061beef5af15000");
    api.anvil_set_code(caller, code).await.unwrap();

    let tx = TransactionRequest::default().from(from).to(caller);
    let receipt = provider
        .send_transaction(WithOtherFields::new(tx))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    let hash = receipt.transaction_hash;

    let traces = provider.trace_transaction(hash).await.unwrap();
    let traces = traces.into_iter().map(|trace| trace.trace).collect::<Vec<_>>();
    let targets = traces
        .iter()
        .map(|trace| match &trace.action {
            Action::Call(call) => call.to,
            action => panic!("expected a call, got {action:?}"),
        })
        .collect::<Vec<_>>();
    assert_eq!(targets, [caller, Address::left_padding_from(&[0xbe, 0xef])]);

    let replay = provider.trace_replay_transaction(hash).trace().await.unwrap();
    assert_eq!(replay.trace, traces);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_rejects_blob_transaction() {
    let mut networks = vec![NetworkConfigs::with_optimism()];
    #[cfg(feature = "base")]
    networks.push(NetworkConfigs::with_base());
    for networks in networks {
        let (_api, handle) = spawn(NodeConfig::test().with_networks(networks)).await;
        let wallet = handle.dev_wallets().next().unwrap();
        let from = wallet.address();
        let provider = http_provider_with_signer(&handle.http_endpoint(), wallet.into());
        let gas_price = provider.get_gas_price().await.unwrap();

        let sidecar = SidecarBuilder::<SimpleCoder>::from_slice(b"blob").build().unwrap();
        let tx = TransactionRequest::default()
            .with_from(from)
            .with_to(from)
            .with_nonce(0)
            .with_gas_limit(21_000)
            .with_max_fee_per_gas(gas_price * 2)
            .with_max_priority_fee_per_gas(1)
            .with_max_fee_per_blob_gas(1)
            .with_blob_sidecar_4844(sidecar);
        let error = provider.send_transaction(WithOtherFields::new(tx)).await.unwrap_err();
        assert_eq!(
            serde_json::to_value(error.as_error_resp().unwrap()).unwrap(),
            json!({
                "code": -32003,
                "message": "EIP-4844 blob transactions are not supported on OP Stack chains",
                "data": null,
            }),
        );
    }
}

// Deposits do not use the account nonce, so setting the sender's nonce keeps them in the pool.
#[tokio::test(flavor = "multi_thread")]
async fn test_set_nonce_keeps_pooled_deposit() {
    let (api, handle) = spawn(NodeConfig::test().with_optimism().with_no_mining(true)).await;
    let accounts: Vec<_> = handle.dev_wallets().collect();
    let from = accounts[0].address();
    let provider = http_provider(&handle.http_endpoint());
    api.anvil_set_nonce(from, U256::ONE).await.unwrap();

    let deposit = deposit_request(from, accounts[1].address());
    let hash = *provider.send_transaction(deposit).await.unwrap().tx_hash();
    api.anvil_set_nonce(from, U256::ONE).await.unwrap();
    api.mine_one().await.unwrap();

    let receipt = provider.get_transaction_receipt(hash).await.unwrap().unwrap();
    assert!(receipt.status());
}

// A transaction promoted by a nonce update runs after a deposit that provides its predecessor
// nonce once the nonce is rewound.
#[tokio::test(flavor = "multi_thread")]
async fn test_set_nonce_rewind_links_promoted_tx_to_deposit() {
    let (api, handle) = spawn(NodeConfig::test().with_optimism().with_no_mining(true)).await;
    let accounts: Vec<_> = handle.dev_wallets().collect();
    let (from, to) = (accounts[0].address(), accounts[1].address());
    let provider = http_provider(&handle.http_endpoint());
    let transfer =
        *provider.send_transaction(transfer_request(from, to, 1)).await.unwrap().tx_hash();
    api.anvil_set_nonce(from, U256::ONE).await.unwrap();

    let deposit = *provider.send_transaction(deposit_request(from, to)).await.unwrap().tx_hash();
    api.anvil_set_nonce(from, U256::ZERO).await.unwrap();
    api.mine_one().await.unwrap();

    let deposit = provider.get_transaction_receipt(deposit).await.unwrap().unwrap();
    let transfer = provider.get_transaction_receipt(transfer).await.unwrap().unwrap();
    assert!(deposit.status() && transfer.status());
    assert!(deposit.transaction_index < transfer.transaction_index);
}

// A deposit advances the account nonce, so it fills the gap that a rewind reopened.
#[tokio::test(flavor = "multi_thread")]
async fn test_set_nonce_rewind_links_ready_tx_to_deposit_above_nonce_zero() {
    let (api, handle) = spawn(NodeConfig::test().with_optimism().with_no_mining(true)).await;
    let accounts: Vec<_> = handle.dev_wallets().collect();
    let (from, to) = (accounts[0].address(), accounts[1].address());
    let provider = http_provider(&handle.http_endpoint());
    api.anvil_set_nonce(from, U256::from(2)).await.unwrap();

    let deposit = *provider.send_transaction(deposit_request(from, to)).await.unwrap().tx_hash();
    let transfer = transfer_request(from, to, 2);
    let transfer = *provider.send_transaction(transfer).await.unwrap().tx_hash();
    api.anvil_set_nonce(from, U256::ONE).await.unwrap();
    api.mine_one().await.unwrap();

    let deposit = provider.get_transaction_receipt(deposit).await.unwrap().unwrap();
    let transfer = provider.get_transaction_receipt(transfer).await.unwrap().unwrap();
    assert!(deposit.status() && transfer.status());
    assert!(deposit.transaction_index < transfer.transaction_index);
}

// A transaction that a nonce update made stale is dropped without the deposit it waits for.
#[tokio::test(flavor = "multi_thread")]
async fn test_set_nonce_drops_stale_tx_but_keeps_its_deposit() {
    let (api, handle) = spawn(NodeConfig::test().with_optimism().with_no_mining(true)).await;
    let accounts: Vec<_> = handle.dev_wallets().collect();
    let (from, to) = (accounts[0].address(), accounts[1].address());
    let provider = http_provider(&handle.http_endpoint());
    api.anvil_set_nonce(from, U256::from(2)).await.unwrap();

    let deposit = *provider.send_transaction(deposit_request(from, to)).await.unwrap().tx_hash();
    let transfer = transfer_request(from, to, 2);
    let transfer = *provider.send_transaction(transfer).await.unwrap().tx_hash();
    api.anvil_set_nonce(from, U256::ONE).await.unwrap();
    api.anvil_set_nonce(from, U256::from(3)).await.unwrap();
    api.mine_one().await.unwrap();

    let deposit = provider.get_transaction_receipt(deposit).await.unwrap().unwrap();
    assert!(deposit.status());
    assert!(provider.get_transaction_receipt(transfer).await.unwrap().is_none());
}

// Linking a ready transaction to a deposit keeps its arrival order.
#[tokio::test(flavor = "multi_thread")]
async fn test_set_nonce_deposit_link_keeps_fifo_order() {
    let config = NodeConfig::test()
        .with_optimism()
        .with_no_mining(true)
        .with_transaction_order(TransactionOrder::Fifo);
    let (api, handle) = spawn(config).await;
    let accounts: Vec<_> = handle.dev_wallets().collect();
    let (a, b, to) = (accounts[0].address(), accounts[1].address(), accounts[2].address());
    let provider = http_provider(&handle.http_endpoint());
    api.anvil_set_nonce(a, U256::ONE).await.unwrap();

    let mut hashes = Vec::new();
    for tx in [deposit_request(a, to), transfer_request(a, to, 1), transfer_request(b, to, 0)] {
        hashes.push(*provider.send_transaction(tx).await.unwrap().tx_hash());
    }
    api.anvil_set_nonce(a, U256::ZERO).await.unwrap();
    api.evm_set_block_gas_limit(U256::from(42_000)).unwrap();
    api.mine_one().await.unwrap();

    assert!(provider.get_transaction_receipt(hashes[0]).await.unwrap().is_some());
    assert!(provider.get_transaction_receipt(hashes[1]).await.unwrap().is_some());
    assert!(provider.get_transaction_receipt(hashes[2]).await.unwrap().is_none());
}

// A link to a deposit holds only for the nonce it was made at, so lowering the nonce again
// queues the transaction until its predecessor arrives.
#[tokio::test(flavor = "multi_thread")]
async fn test_set_nonce_second_rewind_unlinks_deposit() {
    let (api, handle) = spawn(NodeConfig::test().with_optimism().with_no_mining(true)).await;
    let accounts: Vec<_> = handle.dev_wallets().collect();
    let (from, to) = (accounts[0].address(), accounts[1].address());
    let provider = http_provider(&handle.http_endpoint());
    api.anvil_set_nonce(from, U256::from(6)).await.unwrap();

    let transfer =
        *provider.send_transaction(transfer_request(from, to, 6)).await.unwrap().tx_hash();
    provider.send_transaction(deposit_request(from, to)).await.unwrap().tx_hash();
    api.anvil_set_nonce(from, U256::from(5)).await.unwrap();
    api.anvil_set_nonce(from, U256::from(4)).await.unwrap();
    api.mine_one().await.unwrap();
    assert!(provider.get_transaction_receipt(transfer).await.unwrap().is_none());

    provider.send_transaction(transfer_request(from, to, 5)).await.unwrap().tx_hash();
    api.mine_one().await.unwrap();
    let receipt = provider.get_transaction_receipt(transfer).await.unwrap().unwrap();
    assert!(receipt.status());
}

fn transfer_request(from: Address, to: Address, nonce: u64) -> WithOtherFields<TransactionRequest> {
    WithOtherFields::new(
        TransactionRequest::default()
            .with_from(from)
            .with_to(to)
            .with_value(U256::ONE)
            .with_nonce(nonce)
            .with_gas_limit(21000),
    )
}

fn deposit_request(from: Address, to: Address) -> WithOtherFields<TransactionRequest> {
    let other: OtherFields =
        json!({ "sourceHash": B256::ZERO, "mint": "0x0", "isSystemTx": false }).try_into().unwrap();
    let inner = TransactionRequest::default()
        .with_from(from)
        .with_to(to)
        .with_value(U256::ONE)
        .with_gas_limit(21000);
    WithOtherFields { inner, other }
}

// From Isthmus, the header's `withdrawalsRoot` is the storage root of the `L2ToL1MessagePasser`.
#[tokio::test(flavor = "multi_thread")]
async fn test_isthmus_withdrawals_root_is_message_passer_storage_root() {
    let mut configs = vec![
        (NodeConfig::test().with_optimism().with_hardfork(Some(OpHardfork::Isthmus.into())), true),
        (NodeConfig::test().with_optimism().with_hardfork(Some(OpHardfork::Jovian.into())), true),
        (
            NodeConfig::test().with_optimism().with_hardfork(Some(OpHardfork::Holocene.into())),
            false,
        ),
        (NodeConfig::test(), false),
    ];
    #[cfg(feature = "base")]
    configs.extend([
        (NodeConfig::test_base().with_hardfork(Some(BaseUpgrade::Isthmus.into())), true),
        (NodeConfig::test_base(), true),
        (NodeConfig::test_base().with_hardfork(Some(BaseUpgrade::Holocene.into())), false),
    ]);
    for (config, commits_storage) in configs {
        let (api, handle) = spawn(config).await;
        let provider = handle.http_provider();
        let mut senders = handle.dev_wallets().map(|wallet| wallet.address());
        // Records the caller like a sent message: `sstore(caller(), 1)`.
        api.anvil_set_code(L2_TO_L1_MESSAGE_PASSER_ADDRESS, bytes!("6001335500")).await.unwrap();
        let send = |from| {
            let tx = TransactionRequest::default()
                .with_from(from)
                .with_to(L2_TO_L1_MESSAGE_PASSER_ADDRESS);
            provider.send_transaction(WithOtherFields::new(tx))
        };

        send(senders.next().unwrap()).await.unwrap().get_receipt().await.unwrap();
        let mined_root =
            provider.get_proof(L2_TO_L1_MESSAGE_PASSER_ADDRESS, vec![]).await.unwrap().storage_hash;
        assert_ne!(mined_root, EMPTY_ROOT_HASH);
        let mined = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
        let expected = if commits_storage { mined_root } else { EMPTY_ROOT_HASH };
        assert_eq!(mined.header.withdrawals_root, Some(expected));
        // The block hash commits to the root.
        assert_eq!(
            mined.header.hash,
            Header::try_from(mined.header.inner.clone()).unwrap().hash_slow()
        );

        // A pending block records the slot its queued transaction writes.
        api.anvil_set_auto_mine(false).await.unwrap();
        let queued = send(senders.next().unwrap()).await.unwrap();
        let pending = provider.get_block(BlockId::pending()).await.unwrap().unwrap();
        api.evm_mine(None).await.unwrap();
        queued.get_receipt().await.unwrap();
        let pending_root =
            provider.get_proof(L2_TO_L1_MESSAGE_PASSER_ADDRESS, vec![]).await.unwrap().storage_hash;
        assert_ne!(pending_root, mined_root);
        let expected = if commits_storage { pending_root } else { EMPTY_ROOT_HASH };
        assert_eq!(pending.header.withdrawals_root, Some(expected));
        let mined = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
        assert_eq!(mined.header.withdrawals_root, Some(expected));
    }
}

// From Isthmus, the genesis `withdrawalsRoot` is the storage root of the `L2ToL1MessagePasser` in
// the `genesis.json` alloc.
#[tokio::test(flavor = "multi_thread")]
async fn test_isthmus_genesis_withdrawals_root_is_message_passer_storage_root() {
    let storage = BTreeMap::from([(B256::with_last_byte(1), B256::with_last_byte(2))]);
    let alloc = BTreeMap::from([(
        L2_TO_L1_MESSAGE_PASSER_ADDRESS,
        GenesisAccount::default().with_storage(Some(storage)),
    )]);
    let minimal = Genesis { gas_limit: 30_000_000, alloc, ..Default::default() };
    let mut shanghai = minimal.clone();
    shanghai.config.london_block = Some(0);
    shanghai.config.shanghai_time = Some(0);
    // A genesis without Shanghai has no `withdrawalsRoot` field.
    for (genesis, hardfork, commits_storage) in [
        (&shanghai, OpHardfork::Isthmus, Some(true)),
        (&shanghai, OpHardfork::Holocene, Some(false)),
        (&minimal, OpHardfork::Isthmus, None),
    ] {
        let config = NodeConfig::test()
            .with_optimism()
            .with_hardfork(Some(hardfork.into()))
            .with_genesis(Some(genesis.clone()));
        let (_api, handle) = spawn(config).await;
        let provider = handle.http_provider();

        let storage_root =
            provider.get_proof(L2_TO_L1_MESSAGE_PASSER_ADDRESS, vec![]).await.unwrap().storage_hash;
        assert_ne!(storage_root, EMPTY_ROOT_HASH);
        let block = provider.get_block(BlockId::number(0)).await.unwrap().unwrap();
        let expected = commits_storage
            .map(|commits_storage| if commits_storage { storage_root } else { EMPTY_ROOT_HASH });
        assert_eq!(block.header.withdrawals_root, expected);
        assert_eq!(
            block.header.hash,
            Header::try_from(block.header.inner.clone()).unwrap().hash_slow()
        );
    }
}
