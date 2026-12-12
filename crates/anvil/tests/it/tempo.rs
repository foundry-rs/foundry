//! Tests for Tempo-specific features in Anvil.
//!
//! This module tests Tempo's payment-native protocol features including:
//! - TIP20 fee tokens (PathUSD, AlphaUSD, BetaUSD, ThetaUSD)
//! - Tempo precompiles initialization (sentinel bytecode)
//! - Native value transfer rejection
//! - Basic transaction behavior in Tempo mode

use crate::abi::COUNTER_INIT_CODE;
use alloy_consensus::{
    BlockHeader, Eip658Value, Receipt, Sealable, TxEip1559, Typed2718,
    proofs::{calculate_receipt_root, calculate_transaction_root},
    transaction::{SignableTransaction, SignerRecoverable, TxHashRef},
};
use alloy_eips::eip2718::{Decodable2718, Encodable2718};
use alloy_genesis::{Genesis, GenesisAccount};
use alloy_network::{Network, ReceiptResponse, TransactionBuilder, TransactionResponse};
use alloy_primitives::{
    Address, B256, Bytes, Signature, TxKind, U256, address, aliases::U96, b256, bytes, hex,
    keccak256,
};
use alloy_provider::{
    PendingTransactionBuilder, Provider,
    ext::{DebugApi, TraceApi, TxPoolApi},
};
use alloy_rlp::{Decodable, Encodable, Header, PayloadView};
use alloy_rpc_types::{
    Authorization, BlockId, BlockNumberOrTag, EIP1186AccountProofResponse, TransactionRequest,
    anvil::Forking,
    simulate::SimulatedBlock,
    trace::{
        geth::{
            CallConfig, CallFrame, CallLogFrame, GethDebugTracingOptions, GethTrace, TraceResult,
        },
        parity::Action,
    },
};
use alloy_serde::WithOtherFields;
use alloy_signer::Signer;
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::{SolCall, SolError, SolEvent, SolValue, sol};
use alloy_trie::{Nibbles, TrieAccount, proof::verify_proof};
use anvil::{
    NodeConfig,
    eth::{EthApi, pool::transactions::TransactionOrder},
    spawn, try_spawn,
};
use anvil_core::{
    eth::block::Block,
    types::{ReorgOptions, TempoCreateTokenRequest},
};
use axum::{Json, Router, routing::post};
use commonware_codec::{DecodeExt, Encode, ReadExt, varint::UInt};
use commonware_cryptography::bls12381::primitives::{
    group::{G1, G2},
    ops,
    variant::MinSig,
};
use foundry_common::{
    FoundryTransactionBuilder,
    provider::{RetryProvider, redact_url},
    tempo::{PaymentLaneClassification, configurable_account::abi_owners},
};
use foundry_evm_core::tempo::{
    ALPHA_USD_ADDRESS, BETA_USD_ADDRESS, ITIP20ChannelReserve, PATH_USD_ADDRESS,
    TEMPO_PRECOMPILE_ADDRESSES, THETA_USD_ADDRESS, active_tempo_precompile_addresses,
    tempo_genesis_contracts,
};
use foundry_evm_networks::NetworkConfigs;
use foundry_primitives::{
    FoundryNetwork, FoundryReceiptEnvelope, FoundryTxEnvelope, TempoTransactionRequest,
};
use foundry_test_utils::rpc::{
    spawn_rpc_proxy_canned_method, spawn_rpc_proxy_failing_method_when_enabled,
    spawn_rpc_proxy_mapping_method, spawn_rpc_proxy_method_not_found_before,
    spawn_rpc_proxy_rejecting_method_after,
};
use futures::{StreamExt, future};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    num::NonZeroU64,
    sync::{Arc, atomic::Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tempo_alloy::{TempoNetwork, primitives::TempoTxEnvelope, rpc::TempoHeaderResponse};
use tempo_contracts::{
    CREATEX_ADDRESS,
    precompiles::{
        IConfigurableAccount, configurable_account::IConfigurableAccountShim,
        tip20::MAX_PAYMENT_TRAILING_BYTES,
    },
};
use tempo_dkg_onchain_artifacts::OnchainDkgOutcome;
use tempo_hardfork::{
    TempoHardfork,
    constants::{
        OUSD_ADDRESS,
        gas::{TEMPO_T1_BASE_FEE, TEMPO_T7_BASE_FEE_CAP, TEMPO_T7_BASE_FEE_FLOOR},
    },
};
use tempo_precompiles::{
    ACCOUNT_KEYCHAIN_ADDRESS, ADDRESS_REGISTRY_ADDRESS, CONFIGURABLE_ACCOUNT_ADDRESS,
    DEFAULT_FEE_TOKEN, NONCE_PRECOMPILE_ADDRESS, RECEIVE_POLICY_GUARD_ADDRESS,
    STABLECOIN_DEX_ADDRESS, TIP_FEE_MANAGER_ADDRESS, TIP20_CHANNEL_RESERVE_ADDRESS,
    TIP20_FACTORY_ADDRESS, TIP403_REGISTRY_ADDRESS,
    account_keychain::{
        KeyRestrictions, SignatureType as KeychainSignatureType, TokenLimit as KeychainTokenLimit,
        authorizeKeyCall,
    },
    current_committee::{CURRENT_COMMITTEE_ADDRESS, ICurrentCommittee},
    nonce::NonceManager,
    receive_policy_guard::{IReceivePolicyGuard, InboundKind},
    tip_fee_manager::{IFeeManager, TipFeeManager},
    tip20::TIP20Token,
    tip403_registry::{ALLOW_ALL_POLICY_ID, ITIP403Registry, REJECT_ALL_POLICY_ID},
};
use tempo_primitives::{
    AASigned, TempoHeader, TempoSignature, TempoTransaction,
    account::encode_config_commitment,
    transaction::{
        CONFIGURABLE_ACCOUNT_UPGRADE_DOMAIN, Call, ConfigurableAccountConfig,
        ConfigurableAccountOwner, ConfigurableAccountSignature, FEE_PAYER_SIGNATURE_MARKER,
        KeyAuthorization, KeychainSignature, PrimitiveSignature, SignatureType,
        TEMPO_GAS_PRICE_SCALING_FACTOR, TokenLimit, calc_gas_balance_spending,
        configurable_account_digest,
    },
};
use tokio::sync::Notify;

#[cfg(feature = "cli")]
use crate::utils::http_provider;
#[cfg(feature = "cli")]
use anvil::eth::backend::tempo_consensus::TempoConsensus;
#[cfg(feature = "cli")]
use foundry_test_utils::assert_data_eq;
#[cfg(feature = "cli")]
use std::{
    net::TcpListener,
    path::PathBuf,
    process::{Child, Command, Stdio},
};

const PATH_USD: Address = PATH_USD_ADDRESS;
const ALPHA_USD: Address = ALPHA_USD_ADDRESS;
const BETA_USD: Address = BETA_USD_ADDRESS;
const THETA_USD: Address = THETA_USD_ADDRESS;
const TEMPO_ADMIN: Address = address!("0x5615dEB798BB3E4dFa0139dFa1b3D433Cc23b72f");
const DEX_MIN_ORDER_AMOUNT: u128 = 100_000_000;

/// Gas limit for TIP20 transfer calls, including T1+ transaction accounting.
const TIP20_TRANSFER_GAS: u64 = 1_000_000;
const T5_PRECOMPILE_GAS: u64 = 10_000_000;

fn tempo_transfer(recipient: Address, amount: U256) -> Call {
    Call {
        to: TxKind::Call(PATH_USD),
        value: U256::ZERO,
        input: IERC20::transferCall { to: recipient, amount }.abi_encode().into(),
    }
}

fn tempo_call_request(from: Address, calls: impl IntoIterator<Item = Call>) -> serde_json::Value {
    serde_json::json!({
        "from": from,
        "type": "0x76",
        "gas": "0x1e8480",
        "calls": calls.into_iter().collect::<Vec<_>>(),
    })
}

async fn sponsored_tempo_request(
    from: Address,
    chain_id: u64,
    gas_price: u128,
    gas_limit: u64,
    calls: Vec<Call>,
) -> serde_json::Value {
    let transaction = TempoTransaction {
        chain_id,
        fee_token: Some(ALPHA_USD),
        max_priority_fee_per_gas: gas_price / 10,
        max_fee_per_gas: gas_price * 2,
        gas_limit,
        calls,
        access_list: Default::default(),
        nonce_key: U256::ZERO,
        nonce: 0,
        fee_payer_signature: Some(Signature::new(U256::ZERO, U256::ZERO, false)),
        valid_before: None,
        valid_after: None,
        key_authorization: None,
        tempo_authorization_list: vec![],
    };
    let fee_payer_hash = transaction.fee_payer_signature_hash(from);
    let fee_payer_signature = dev_key(1).sign_hash(&fee_payer_hash).await.unwrap();

    serde_json::json!({
        "from": from,
        "type": "0x76",
        "chainId": transaction.chain_id,
        "nonceKey": transaction.nonce_key,
        "nonce": transaction.nonce,
        "gas": transaction.gas_limit,
        "maxFeePerGas": transaction.max_fee_per_gas,
        "maxPriorityFeePerGas": transaction.max_priority_fee_per_gas,
        "feeToken": transaction.fee_token,
        "feePayerSignature": fee_payer_signature,
        "calls": transaction.calls,
    })
}

fn assert_tempo_header_fields(header: &TempoHeaderResponse) {
    let inner: &TempoHeader = header.as_ref();
    assert_eq!(header.timestamp_millis, inner.timestamp_millis());
    // From T1, Tempo's general lane is fixed below the block gas limit.
    assert_eq!(inner.general_gas_limit, 30_000_000);
    assert_eq!(inner.shared_gas_limit, 0);
    assert!(inner.timestamp_millis_part < 1000);
}

#[cfg(feature = "cli")]
struct ChildGuard(Child);

#[cfg(feature = "cli")]
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(feature = "cli")]
fn anvil_binary() -> PathBuf {
    if let Some(path) = std::env::var_os("CARGO_BIN_EXE_anvil") {
        return PathBuf::from(path);
    }

    foundry_test_utils::cargo_profile_dir().join("anvil")
}

#[tokio::test(flavor = "multi_thread")]
async fn can_get_tempo_header_by_number() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    api.mine_one().await.unwrap();

    let provider = handle.http_provider();
    for number in ["0x1", "pending"] {
        let header: Option<TempoHeaderResponse> =
            provider.client().request("eth_getHeaderByNumber", (number,)).await.unwrap();
        assert_tempo_header_fields(&header.unwrap());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_new_heads_subscription_returns_full_header() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = alloy_provider::ProviderBuilder::new_with_network::<TempoNetwork>()
        .connect(&handle.ws_endpoint())
        .await
        .unwrap();
    let subscription = provider.subscribe_blocks().await.unwrap();
    let mut blocks = subscription.into_stream();

    api.mine_one().await.unwrap();
    let header = blocks.next().await.unwrap();
    assert_tempo_header_fields(&header);

    let stored_header = api.backend.get_block(header.number()).unwrap().header;
    assert_eq!(stored_header.as_tempo().unwrap(), header.as_ref());
    assert_eq!(header.hash, header.as_ref().hash_slow());
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_rpc_block_hashes_match_canonical_headers() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    api.mine_one().await.unwrap();
    api.mine_one().await.unwrap();

    let provider = handle.http_provider();
    let mut parent_hash = None;
    for number in 0..=2 {
        let header: TempoHeaderResponse = provider
            .client()
            .request("eth_getHeaderByNumber", (format!("0x{number:x}"),))
            .await
            .unwrap();
        let stored_header = api.backend.get_block(number).unwrap().header;
        assert_eq!(stored_header.as_tempo().unwrap(), header.as_ref());
        let canonical_hash = header.as_ref().hash_slow();
        assert_eq!(stored_header.hash_slow(), canonical_hash);

        assert_eq!(header.hash, canonical_hash, "block {number} RPC hash");
        if let Some(parent_hash) = parent_hash {
            assert_eq!(header.parent_hash(), parent_hash, "block {number} parent hash");
        }

        let header_by_hash: Option<TempoHeaderResponse> =
            provider.client().request("eth_getHeaderByHash", (canonical_hash,)).await.unwrap();
        assert_eq!(header_by_hash.unwrap().as_ref(), header.as_ref());
        parent_hash = Some(canonical_hash);
    }

    let pending: TempoHeaderResponse =
        provider.client().request("eth_getHeaderByNumber", ("pending",)).await.unwrap();
    assert_eq!(pending.hash, pending.as_ref().hash_slow(), "pending RPC hash");
    assert_eq!(pending.parent_hash(), parent_hash.unwrap(), "pending parent hash");
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_rpc_projects_legacy_ethereum_headers() {
    let (source_api, _source_handle) = spawn(NodeConfig::test()).await;
    source_api.mine_one().await.unwrap();
    let state = source_api.serialized_state(false).await.unwrap();

    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    api.anvil_load_state(Bytes::from(serde_json::to_vec(&state).unwrap())).await.unwrap();

    let stored_header = api.backend.get_block(1).unwrap().header;
    assert!(stored_header.as_tempo().is_none());
    let legacy_hash = stored_header.hash_slow();

    let provider = handle.http_provider();
    let header: TempoHeaderResponse =
        provider.client().request("eth_getHeaderByNumber", ("0x1",)).await.unwrap();
    assert_tempo_header_fields(&header);
    assert_eq!(header.hash, legacy_hash);
    assert_ne!(header.as_ref().hash_slow(), legacy_hash);

    api.mine_one().await.unwrap();
    let child: TempoHeaderResponse =
        provider.client().request("eth_getHeaderByNumber", ("0x2",)).await.unwrap();
    assert_eq!(child.parent_hash(), legacy_hash);
    assert_eq!(child.hash, child.as_ref().hash_slow());
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_raw_header_and_block_use_tempo_rlp() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    api.mine_one().await.unwrap();

    let provider = handle.http_provider();
    let header: TempoHeaderResponse =
        provider.client().request("eth_getHeaderByNumber", ("0x1",)).await.unwrap();

    let raw_header: Bytes = provider
        .client()
        .request("debug_getRawHeader", (BlockId::hash(header.hash),))
        .await
        .unwrap();
    let decoded_header = TempoHeader::decode(&mut raw_header.as_ref()).unwrap();
    assert_eq!(&decoded_header, header.as_ref());
    assert_eq!(decoded_header.hash_slow(), header.hash);

    let raw_block: Bytes = provider
        .client()
        .request("debug_getRawBlock", (BlockId::hash(header.hash),))
        .await
        .unwrap();
    let decoded_block: Block = Block::decode(&mut raw_block.as_ref()).unwrap();
    assert_eq!(decoded_block.header.as_tempo().unwrap(), header.as_ref());
    assert_eq!(decoded_block.header.hash_slow(), header.hash);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_fork_detects_hardfork_from_fork_timestamp() {
    let fork_timestamp = TempoHardfork::T3.mainnet_activation_timestamp().unwrap();
    let (_source_api, source_handle) = spawn(
        NodeConfig::test()
            .with_chain_id(Some(4217u64))
            .with_genesis_timestamp(Some(fork_timestamp)),
    )
    .await;

    let (api, handle) =
        spawn(NodeConfig::test_tempo().with_eth_rpc_url(Some(source_handle.http_endpoint()))).await;

    let node_info = api.anvil_node_info().await.unwrap();
    assert_eq!(node_info.hard_fork, "T3");

    api.mine_one().await.unwrap();
    let latest_block = handle
        .http_provider()
        .get_block_by_number(BlockNumberOrTag::Latest)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(latest_block.header.beneficiary, TIP_FEE_MANAGER_ADDRESS);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_reset_to_fork_uses_fee_manager_beneficiary() {
    let (_source_api, source_handle) = spawn(NodeConfig::test()).await;

    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    api.anvil_reset(Some(Forking {
        json_rpc_url: Some(source_handle.http_endpoint()),
        block_number: None,
    }))
    .await
    .unwrap();

    api.mine_one().await.unwrap();
    let latest_block = handle
        .http_provider()
        .get_block_by_number(BlockNumberOrTag::Latest)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(latest_block.header.beneficiary, TIP_FEE_MANAGER_ADDRESS);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_fork_reset_to_memory_restores_genesis_beneficiary() {
    let (_source_api, source_handle) = spawn(NodeConfig::test()).await;
    let (api, handle) =
        spawn(NodeConfig::test_tempo().with_eth_rpc_url(Some(source_handle.http_endpoint()))).await;
    let provider = handle.http_provider();

    api.mine_one().await.unwrap();
    let fork_block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    assert_eq!(fork_block.header.beneficiary, TIP_FEE_MANAGER_ADDRESS);

    api.anvil_reset(None).await.unwrap();

    let genesis = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    assert_eq!(genesis.header.beneficiary, Address::ZERO);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_reset_to_fork_preserves_explicit_coinbase() {
    let (_source_api, source_handle) = spawn(NodeConfig::test()).await;
    let custom_coinbase = Address::repeat_byte(0x11);

    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    api.anvil_set_coinbase(custom_coinbase).await.unwrap();
    api.anvil_reset(Some(Forking {
        json_rpc_url: Some(source_handle.http_endpoint()),
        block_number: None,
    }))
    .await
    .unwrap();

    api.mine_one().await.unwrap();
    let latest_block = handle
        .http_provider()
        .get_block_by_number(BlockNumberOrTag::Latest)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(latest_block.header.beneficiary, custom_coinbase);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_fork_with_default_genesis_uses_fee_manager_beneficiary() {
    let (_source_api, source_handle) = spawn(NodeConfig::test()).await;

    let (api, handle) = spawn(
        NodeConfig::test_tempo()
            .with_eth_rpc_url(Some(source_handle.http_endpoint()))
            .with_genesis(Some(Genesis::default())),
    )
    .await;

    api.mine_one().await.unwrap();
    let latest_block = handle
        .http_provider()
        .get_block_by_number(BlockNumberOrTag::Latest)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(latest_block.header.beneficiary, TIP_FEE_MANAGER_ADDRESS);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_fork_with_loaded_zero_beneficiary_state_uses_fee_manager_beneficiary() {
    let (source_api, source_handle) = spawn(NodeConfig::test()).await;
    let mut state = source_api.serialized_state(false).await.unwrap();
    state.block.as_mut().unwrap().beneficiary = Address::ZERO;

    let (api, handle) = spawn(
        NodeConfig::test_tempo()
            .with_eth_rpc_url(Some(source_handle.http_endpoint()))
            .with_init_state(Some(state)),
    )
    .await;

    api.mine_one().await.unwrap();
    let latest_block = handle
        .http_provider()
        .get_block_by_number(BlockNumberOrTag::Latest)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(latest_block.header.beneficiary, TIP_FEE_MANAGER_ADDRESS);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_fork_runtime_load_state_uses_fee_manager_beneficiary() {
    let (source_api, source_handle) = spawn(NodeConfig::test()).await;
    let mut state = source_api.serialized_state(false).await.unwrap();
    state.block.as_mut().unwrap().beneficiary = Address::ZERO;

    let (api, handle) =
        spawn(NodeConfig::test_tempo().with_eth_rpc_url(Some(source_handle.http_endpoint()))).await;

    api.anvil_load_state(Bytes::from(serde_json::to_vec(&state).unwrap())).await.unwrap();

    api.mine_one().await.unwrap();
    let latest_block = handle
        .http_provider()
        .get_block_by_number(BlockNumberOrTag::Latest)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(latest_block.header.beneficiary, TIP_FEE_MANAGER_ADDRESS);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_fork_forwards_request_extensions() {
    let (source_api, source_handle) = spawn(NodeConfig::test_tempo()).await;
    source_api.mine_one().await.unwrap();
    let source_provider = source_handle.http_provider();
    let from = source_handle.dev_accounts().next().unwrap();
    let recipient = Address::random();
    let balance = IERC20::new(PATH_USD, &source_provider).balanceOf(from).call().await.unwrap();
    let calls = [tempo_transfer(recipient, balance), tempo_transfer(recipient, U256::ONE)];
    let request = tempo_call_request(from, calls.clone());

    let (_fork_api, fork_handle) = spawn(
        NodeConfig::test_tempo()
            .with_eth_rpc_url(Some(source_handle.http_endpoint()))
            .with_fork_block_number(Some(1u64)),
    )
    .await;
    let provider = fork_handle.http_provider();

    for method in ["eth_call", "eth_estimateGas"] {
        let error = provider
            .raw_request::<_, serde_json::Value>(
                method.into(),
                serde_json::json!([request.clone(), "0x0"]),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("revert"), "unexpected {method} error: {error}");
    }

    let access_list = provider
        .raw_request::<_, serde_json::Value>(
            "eth_createAccessList".into(),
            serde_json::json!([request.clone(), "0x0"]),
        )
        .await
        .unwrap();
    assert!(access_list["error"].as_str().is_some_and(|error| error.contains("revert")));

    let payload = serde_json::json!({
        "blockStateCalls": [{"calls": [request]}],
        "returnFullTransactions": true,
    });
    let simulated = provider
        .raw_request::<_, serde_json::Value>(
            "eth_simulateV1".into(),
            serde_json::json!([payload, "0x0"]),
        )
        .await
        .unwrap();
    assert_eq!(simulated[0]["calls"][0]["status"], "0x0");
    assert_eq!(simulated[0]["transactions"][0]["calls"], serde_json::to_value(calls).unwrap());
}

/// Forks must use real remote balances while preserving local balance edits and snapshots.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_fork_ignores_rpc_placeholder_balances() {
    let (source, source_handle) =
        spawn(NodeConfig::test_tempo().with_chain_id(Some(123456u64))).await;
    let contract = Address::repeat_byte(0x42);
    // Return SELFBALANCE, making the imported balance observable in EVM execution.
    source.anvil_set_code(contract, alloy_primitives::bytes!("4760005260206000f3")).await.unwrap();
    source.anvil_set_balance(contract, U256::from(42)).await.unwrap();
    source.mine_one().await.unwrap();
    let (proxy, balance_requests) = spawn_rpc_proxy_canned_method(
        source_handle.http_endpoint(),
        "eth_getBalance",
        serde_json::json!("0xffff"),
    )
    .await;
    let (api, handle) = spawn(
        NodeConfig::test()
            .with_eth_rpc_url(Some(proxy.clone()))
            .with_fork_block_number(Some(1u64))
            .with_chain_id(Some(31337u64))
            .with_no_storage_caching(true),
    )
    .await;
    let provider = handle.http_provider();
    assert_eq!(
        provider.get_account_info(contract).number(0).await.unwrap().balance,
        U256::from(42),
    );
    for reset in [false, true] {
        if reset {
            api.anvil_reset(Some(Forking {
                json_rpc_url: Some(proxy.clone()),
                block_number: Some(1),
            }))
            .await
            .unwrap();
        }
        let snapshot = api.evm_snapshot().await.unwrap();
        let local_code = alloy_primitives::bytes!("6001");
        api.anvil_set_balance(contract, U256::from(99)).await.unwrap();
        api.anvil_set_nonce(contract, U256::from(7)).await.unwrap();
        api.anvil_set_code(contract, local_code.clone()).await.unwrap();
        let account = provider.get_account_info(contract).await.unwrap();
        assert_eq!(account.balance, U256::from(99));
        assert_eq!(account.nonce, 7);
        assert_eq!(account.code, local_code);
        assert!(api.evm_revert(snapshot).await.unwrap());

        api.mine_one().await.unwrap();
        let request = TransactionRequest::default().to(contract);
        assert_eq!(
            U256::from_be_slice(&provider.call(request.into()).await.unwrap()),
            U256::from(42),
        );
    }
    assert_eq!(balance_requests.load(Ordering::Relaxed), 0);

    // A downstream fork must receive the historical balance, not this node's current state.
    api.mine_one().await.unwrap();
    let historical_block = provider.get_block_number().await.unwrap() - 1;
    api.anvil_set_balance(contract, U256::from(99)).await.unwrap();
    api.mine_one().await.unwrap();
    let (_downstream_api, downstream_handle) = spawn(
        NodeConfig::test()
            .with_eth_rpc_url(Some(handle.http_endpoint()))
            .with_fork_block_number(Some(historical_block))
            .with_no_storage_caching(true),
    )
    .await;
    let balance = downstream_handle
        .http_provider()
        .call(TransactionRequest::default().to(contract).into())
        .await
        .unwrap();
    assert_eq!(U256::from_be_slice(&balance), U256::from(42));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_fork_executes_request_extensions_locally() {
    let (source_api, source_handle) = spawn(NodeConfig::test_tempo()).await;
    source_api.mine_one().await.unwrap();
    let source_provider = source_handle.http_provider();
    let from = source_handle.dev_accounts().next().unwrap();
    let recipient = Address::random();
    let balance = IERC20::new(PATH_USD, &source_provider).balanceOf(from).call().await.unwrap();
    let calls = [tempo_transfer(recipient, balance), tempo_transfer(recipient, U256::ONE)];
    let request = tempo_call_request(from, calls.clone());

    let (fork_api, fork_handle) = spawn(
        NodeConfig::test_tempo()
            .with_eth_rpc_url(Some(source_handle.http_endpoint()))
            .with_fork_block_number(Some(1u64)),
    )
    .await;
    let provider = fork_handle.http_provider();

    fork_api.anvil_deal_tip20(from, PATH_USD, balance + U256::ONE).await.unwrap();
    fork_api.mine_one().await.unwrap();
    assert_eq!(
        IERC20::new(PATH_USD, &source_provider).balanceOf(from).call().await.unwrap(),
        balance
    );
    assert_eq!(
        IERC20::new(PATH_USD, &provider).balanceOf(from).call().await.unwrap(),
        balance + U256::ONE
    );

    for method in ["eth_call", "eth_estimateGas"] {
        provider
            .raw_request::<_, serde_json::Value>(
                method.into(),
                serde_json::json!([request.clone(), "latest"]),
            )
            .await
            .unwrap_or_else(|error| panic!("unexpected {method} error: {error}"));
    }

    let access_list = provider
        .raw_request::<_, serde_json::Value>(
            "eth_createAccessList".into(),
            serde_json::json!([request.clone(), "latest"]),
        )
        .await
        .unwrap();
    assert!(access_list["error"].is_null(), "unexpected access list error: {access_list}");

    let payload = serde_json::json!({
        "blockStateCalls": [{"calls": [request]}],
        "returnFullTransactions": true,
    });
    provider
        .raw_request::<_, serde_json::Value>(
            "eth_simulateV1".into(),
            serde_json::json!([payload, "latest"]),
        )
        .await
        .unwrap();
}

/// Dev accounts on a Tempo fork are topped up in the fee token they pay with, as if minted, even
/// when the forked chain drained them.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_fork_funds_dev_account_fee_tokens() {
    let (source_api, source_handle) = spawn(NodeConfig::test_tempo()).await;
    let mut accounts = source_handle.dev_accounts();
    // Prefers AlphaUSD.
    let from = accounts.next().unwrap();
    source_api.anvil_deal_tip20(from, ALPHA_USD, U256::ZERO).await.unwrap();
    // Prefers OUSD, which it lacks.
    let prefers_ousd = accounts.nth(2).unwrap();
    source_api.anvil_deal_tip20(prefers_ousd, OUSD_ADDRESS, U256::ZERO).await.unwrap();
    // Has no preference and holds OUSD, so it pays with OUSD rather than PathUSD.
    let no_preference = accounts.next().unwrap();
    for (account, token) in [(prefers_ousd, OUSD_ADDRESS), (no_preference, Address::ZERO)] {
        let slot = TipFeeManager::new().user_tokens[account].slot();
        source_api
            .anvil_set_storage_at(TIP_FEE_MANAGER_ADDRESS, slot, token.into_word())
            .await
            .unwrap();
    }
    source_api.anvil_deal_tip20(no_preference, PATH_USD, U256::ZERO).await.unwrap();
    source_api.anvil_deal_tip20(no_preference, OUSD_ADDRESS, U256::from(1000)).await.unwrap();
    // The genesis alloc makes this account prefer ThetaUSD, which it lacks.
    let prefers_theta_by_alloc = accounts.next().unwrap();
    source_api.anvil_deal_tip20(prefers_theta_by_alloc, THETA_USD, U256::ZERO).await.unwrap();
    // The genesis alloc sets this account's PathUSD balance explicitly.
    let allocated = accounts.next().unwrap();
    source_api.mine_one().await.unwrap();

    let source = source_handle.http_provider();
    let ousd_supply = IERC20::new(OUSD_ADDRESS, &source).totalSupply().call().await.unwrap();
    let mut genesis = Genesis::default();
    for (address, slot, value) in [
        (
            TIP_FEE_MANAGER_ADDRESS,
            TipFeeManager::new().user_tokens[prefers_theta_by_alloc].slot(),
            THETA_USD.into_word(),
        ),
        (
            PATH_USD,
            TIP20Token::from_address_unchecked(PATH_USD).balances[allocated].slot(),
            B256::with_last_byte(7),
        ),
    ] {
        let code = source.get_code_at(address).await.unwrap();
        genesis.alloc.insert(
            address,
            GenesisAccount::default()
                .with_code(Some(code))
                .with_nonce(Some(1))
                .with_storage(Some([(slot.into(), value)].into())),
        );
    }
    let (fork_api, fork_handle) = spawn(
        NodeConfig::test_tempo()
            .with_genesis(Some(genesis))
            .with_eth_rpc_url(Some(source_handle.http_endpoint()))
            .with_fork_block_number(Some(1u64)),
    )
    .await;
    let provider = fork_handle.http_provider();
    let balance = async |token, account| {
        IERC20::new(token, &provider).balanceOf(account).call().await.unwrap()
    };
    let funded = U256::from(u64::MAX);
    for reset in [false, true] {
        // Resetting to the fork funds the accounts again.
        if reset {
            fork_api
                .anvil_reset(Some(Forking {
                    json_rpc_url: Some(source_handle.http_endpoint()),
                    block_number: Some(1),
                }))
                .await
                .unwrap();
        }
        assert_eq!(balance(ALPHA_USD, from).await, funded);
        assert_eq!(balance(OUSD_ADDRESS, prefers_ousd).await, funded);
        assert_eq!(balance(OUSD_ADDRESS, no_preference).await, funded);
        assert_eq!(balance(PATH_USD, no_preference).await, U256::ZERO);
        assert_eq!(balance(THETA_USD, prefers_theta_by_alloc).await, funded);
        assert_eq!(balance(PATH_USD, allocated).await, U256::from(7));
        assert_eq!(
            IERC20::new(OUSD_ADDRESS, &provider).totalSupply().call().await.unwrap(),
            ousd_supply + funded * U256::from(2) - U256::from(1000),
        );
        let tx = TransactionRequest::default().from(from).to(Address::random());
        let receipt =
            provider.send_transaction(tx.into()).await.unwrap().get_receipt().await.unwrap();
        assert!(receipt.status());
    }
}

/// Funding dev accounts on a Tempo fork keeps the supply cap headroom of the forked token, so
/// mints still succeed.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_fork_funding_keeps_supply_cap_headroom() {
    let (source_api, source_handle) = spawn(NodeConfig::test_tempo()).await;
    // Drained on the source, so the fork tops it up in AlphaUSD.
    let from = source_handle.dev_accounts().next().unwrap();
    source_api.anvil_deal_tip20(from, ALPHA_USD, U256::ZERO).await.unwrap();
    let source = source_handle.http_provider();
    let supply = IERC20::new(ALPHA_USD, &source).totalSupply().call().await.unwrap();
    let headroom = U256::from(2_000_000);
    let cap_slot = TIP20Token::from_address_unchecked(ALPHA_USD).supply_cap.slot();
    source_api.anvil_set_storage_at(ALPHA_USD, cap_slot, (supply + headroom).into()).await.unwrap();
    source_api.mine_one().await.unwrap();

    let (fork_api, fork_handle) = spawn(
        NodeConfig::test_tempo()
            .with_eth_rpc_url(Some(source_handle.http_endpoint()))
            .with_fork_block_number(Some(1u64)),
    )
    .await;
    let provider = fork_handle.http_provider();
    let token = IERC20::new(ALPHA_USD, &provider);
    let fork_headroom = async || {
        let cap = provider.get_storage_at(ALPHA_USD, cap_slot).await.unwrap();
        cap - token.totalSupply().call().await.unwrap()
    };
    assert_eq!(token.balanceOf(from).call().await.unwrap(), U256::from(u64::MAX));
    assert_eq!(fork_headroom().await, headroom);

    let mint = ITIP20T5Rpc::mintCall { to: Address::random(), amount: U256::from(1_000_000) };
    let request =
        TransactionRequest::default().from(TEMPO_ADMIN).to(ALPHA_USD).with_input(mint.abi_encode());
    provider.call(WithOtherFields::new(request)).await.unwrap();
    fork_api.anvil_set_fee_amm_liquidity(PATH_USD, ALPHA_USD, U256::from(1_000_000)).await.unwrap();
}

/// Fork funding keeps pre-T8 reward accounting consistent, so an account opted into rewards can
/// still pay fees.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_fork_funds_reward_opted_in_account() {
    let config = NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T6.into()));
    let (source_api, source_handle) = spawn(config.clone()).await;
    let source = source_handle.http_provider();
    // Opts into AlphaUSD rewards at a zero balance, then prefers AlphaUSD.
    let account = source_handle.dev_accounts().nth(4).unwrap();
    source_api.anvil_deal_tip20(account, ALPHA_USD, U256::ZERO).await.unwrap();
    let alpha = tempo_precompiles::tip20::ITIP20::new(ALPHA_USD, &source);
    let opt_in = alpha.setRewardRecipient(account).from(account);
    assert!(opt_in.send().await.unwrap().get_receipt().await.unwrap().status());
    let slot = TipFeeManager::new().user_tokens[account].slot();
    source_api
        .anvil_set_storage_at(TIP_FEE_MANAGER_ADDRESS, slot, ALPHA_USD.into_word())
        .await
        .unwrap();
    source_api.mine_one().await.unwrap();

    let (_fork_api, fork_handle) = spawn(
        config
            .with_eth_rpc_url(Some(source_handle.http_endpoint()))
            .with_fork_block_number(Some(source.get_block_number().await.unwrap())),
    )
    .await;
    let provider = fork_handle.http_provider();
    let tx = TransactionRequest::default().from(account).to(Address::random());
    let receipt = provider.send_transaction(tx.into()).await.unwrap().get_receipt().await.unwrap();
    assert!(receipt.status());
}

/// A transaction-hash fork replays its block prefix before funding dev accounts, so historical
/// results are preserved.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_fork_transaction_hash_replays_before_funding() {
    let (source_api, source_handle) = spawn(NodeConfig::test_tempo()).await;
    let source = source_handle.http_provider();
    // Pays with PathUSD and holds enough for fees but not for the transfer.
    let account = source_handle.dev_accounts().nth(4).unwrap();
    source_api.anvil_deal_tip20(account, PATH_USD, U256::from(10u64.pow(9))).await.unwrap();
    let recipient = Address::random();
    let path_usd = IERC20::new(PATH_USD, &source);
    let transfer = path_usd.transfer(recipient, U256::from(10u64.pow(12))).from(account);
    let receipt = transfer.gas(5_000_000).send().await.unwrap().get_receipt().await.unwrap();
    assert!(!receipt.status());

    let (_fork_api, fork_handle) = spawn(
        NodeConfig::test_tempo()
            .with_eth_rpc_url(Some(source_handle.http_endpoint()))
            .with_fork_transaction_hash(Some(receipt.transaction_hash)),
    )
    .await;
    let provider = fork_handle.http_provider();
    let replayed =
        provider.get_transaction_receipt(receipt.transaction_hash).await.unwrap().unwrap();
    assert!(!replayed.status());
    let path_usd = IERC20::new(PATH_USD, &provider);
    assert_eq!(path_usd.balanceOf(recipient).call().await.unwrap(), U256::ZERO);
    assert_eq!(path_usd.balanceOf(account).call().await.unwrap(), U256::from(u64::MAX));
}

sol! {
    #[sol(rpc)]
    interface IFeeManagerRpc {
        function userTokens(address user) external view returns (address);
        function validatorTokens(address validator) external view returns (address);
        function collectedFees(address validator, address token) external view returns (uint256);

        struct Pool {
            uint128 reserveUserToken;
            uint128 reserveValidatorToken;
        }

        function getPool(address userToken, address validatorToken) external view returns (Pool memory);
        function getPoolId(address userToken, address validatorToken) external pure returns (bytes32);
        function totalSupply(bytes32 poolId) external view returns (uint256);
        function mint(address userToken, address validatorToken, uint256 amountValidatorToken, address to) external returns (uint256 liquidity);
    }
}

sol! {
    #[sol(rpc)]
    interface IERC20 {
        function name() external view returns (string memory);
        function symbol() external view returns (string memory);
        function decimals() external view returns (uint8);
        function totalSupply() external view returns (uint256);
        function balanceOf(address account) external view returns (uint256);
        function transfer(address to, uint256 amount) external returns (bool);
        function allowance(address owner, address spender) external view returns (uint256);
        function approve(address spender, uint256 amount) external returns (bool);
        function transferFrom(address from, address to, uint256 amount) external returns (bool);
    }
}

sol! {
    #[sol(rpc)]
    interface IAddressRegistryRpc {
        function isImplicitlyApproved(address precompile) external view returns (bool);
    }
}

sol! {
    #[sol(rpc)]
    interface IAccountKeychainT5Rpc {
        function burnKeyAuthorizationWitness(bytes32 witness) external;
        function isKeyAuthorizationWitnessBurned(address account, bytes32 witness) external view returns (bool);
    }
}

sol! {
    #[sol(rpc)]
    interface IStablecoinDexT5Rpc {
        struct Order {
            uint128 orderId;
            address maker;
            bytes32 bookKey;
            bool isBid;
            int16 tick;
            uint128 amount;
            uint128 remaining;
            uint128 prev;
            uint128 next;
            bool isFlip;
            int16 flipTick;
        }

        function place(address token, uint128 amount, bool isBid, int16 tick) external returns (uint128 orderId);
        function placeFlip(address token, uint128 amount, bool isBid, int16 tick, int16 flipTick) external returns (uint128 orderId);
        function swapExactAmountIn(address tokenIn, address tokenOut, uint128 amountIn, uint128 minAmountOut) external returns (uint128 amountOut);
        function getOrder(uint128 orderId) external view returns (Order memory);

        event OrderFlipped(uint128 indexed orderId, address indexed maker, address indexed token, uint128 amount, bool isBid, int16 tick, int16 flipTick);
    }
}

sol! {
    #[sol(rpc)]
    interface ITIP20T5Rpc {
        function balanceOf(address account) external view returns (uint256);
        function transfer(address to, uint256 amount) external returns (bool);
        function mint(address to, uint256 amount) external;
        function grantRole(bytes32 role, address account) external;
        function ISSUER_ROLE() external view returns (bytes32);
        function logoURI() external view returns (string memory);
        function setLogoURI(string memory logoURI) external;
    }
}

sol! {
    #[sol(rpc)]
    #[allow(clippy::too_many_arguments)]
    interface ITIP20FactoryT5Rpc {
        function createToken(
            string memory name,
            string memory symbol,
            string memory currency,
            address quoteToken,
            address admin,
            bytes32 salt,
            string memory logoURI
        ) external returns (address);
        function getTokenAddress(address sender, bytes32 salt) external pure returns (address);
    }
}

sol! {
    #[sol(rpc)]
    #[allow(clippy::too_many_arguments)]
    interface ITIP20ChannelReserveT5Rpc {
        struct ChannelDescriptor {
            address payer;
            address payee;
            address operator;
            address token;
            bytes32 salt;
            address authorizedSigner;
            bytes32 expiringNonceHash;
        }

        struct ChannelState {
            uint96 settled;
            uint96 deposit;
            uint32 closeRequestedAt;
        }

        function open(
            address payee,
            address operator,
            address token,
            uint96 deposit,
            bytes32 salt,
            address authorizedSigner
        ) external returns (bytes32 channelId);
        function computeChannelId(
            address payer,
            address payee,
            address operator,
            address token,
            bytes32 salt,
            address authorizedSigner,
            bytes32 expiringNonceHash
        ) external pure returns (bytes32);
        function getChannelState(bytes32 channelId) external view returns (ChannelState memory);
        function getVoucherDigest(bytes32 channelId, uint96 cumulativeAmount) external view returns (bytes32);
        function domainSeparator() external view returns (bytes32);

        event ChannelOpened(
            bytes32 indexed channelId,
            address indexed payer,
            address indexed payee,
            address operator,
            address token,
            address authorizedSigner,
            bytes32 salt,
            bytes32 expiringNonceHash,
            uint96 deposit
        );
    }
}

// ============================================================================
// Tempo Genesis: Precompile Initialization
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_precompiles_have_code() {
    let (api, _handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T5.into()))).await;

    assert!(
        TEMPO_PRECOMPILE_ADDRESSES.contains(&TIP20_CHANNEL_RESERVE_ADDRESS),
        "T5 channel reserve should be tracked as a Tempo precompile"
    );

    // Tempo precompiles should have sentinel bytecode (0xef)
    for addr in active_tempo_precompile_addresses(tempo_hardfork::TempoHardfork::T5) {
        let code = api.get_code(addr, None).await.unwrap();
        assert!(!code.is_empty(), "Precompile {addr} should have code");
    }

    // The genesis TIP20 tokens should also have code
    for addr in [PATH_USD_ADDRESS, ALPHA_USD_ADDRESS, BETA_USD_ADDRESS, THETA_USD_ADDRESS] {
        let code = api.get_code(addr, None).await.unwrap();
        assert!(!code.is_empty(), "Token {addr} should have code deployed");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_anvil_deal_tip20() {
    let (_api, handle) = spawn(NodeConfig::test_tempo().with_no_mining(true)).await;
    let provider = handle.http_provider();
    let recipient = Address::random();
    let token = IERC20::new(ALPHA_USD, &provider);
    let supply_before = token.totalSupply().call().await.unwrap();

    provider
        .raw_request::<_, ()>("anvil_dealTIP20".into(), (recipient, ALPHA_USD, U256::from(100)))
        .await
        .unwrap();
    assert_eq!(token.balanceOf(recipient).call().await.unwrap(), U256::from(100));
    assert_eq!(token.totalSupply().call().await.unwrap(), supply_before);

    provider
        .raw_request::<_, ()>("anvil_dealTIP20".into(), (recipient, ALPHA_USD, U256::from(40)))
        .await
        .unwrap();
    assert_eq!(token.balanceOf(recipient).call().await.unwrap(), U256::from(40));
    assert_eq!(token.totalSupply().call().await.unwrap(), supply_before);
    assert_eq!(provider.txpool_status().await.unwrap().pending, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_anvil_deal_erc20_supports_tip20() {
    let (_api, handle) = spawn(NodeConfig::test_tempo().with_no_mining(true)).await;
    let provider = handle.http_provider();
    let recipient = Address::random();
    let token = IERC20::new(ALPHA_USD, &provider);
    let supply_before = token.totalSupply().call().await.unwrap();

    provider
        .raw_request::<_, ()>("anvil_dealERC20".into(), (recipient, ALPHA_USD, U256::from(100)))
        .await
        .unwrap();
    assert_eq!(token.balanceOf(recipient).call().await.unwrap(), U256::from(100));
    assert_eq!(token.totalSupply().call().await.unwrap(), supply_before);

    provider
        .raw_request::<_, ()>("anvil_dealERC20".into(), (recipient, ALPHA_USD, U256::from(40)))
        .await
        .unwrap();
    assert_eq!(token.balanceOf(recipient).call().await.unwrap(), U256::from(40));
    assert_eq!(token.totalSupply().call().await.unwrap(), supply_before);
    assert_eq!(provider.txpool_status().await.unwrap().pending, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_anvil_set_erc20_allowance_supports_tip20() {
    let (_api, handle) = spawn(NodeConfig::test_tempo().with_no_mining(true)).await;
    let provider = handle.http_provider();
    let (owner, spender) = (Address::random(), Address::random());
    let token = IERC20::new(ALPHA_USD, &provider);

    for amount in [1234, 56] {
        provider
            .raw_request::<_, ()>(
                "anvil_setERC20Allowance".into(),
                (owner, spender, ALPHA_USD, U256::from(amount)),
            )
            .await
            .unwrap();
        assert_eq!(token.allowance(owner, spender).call().await.unwrap(), U256::from(amount));
    }
    assert_eq!(provider.txpool_status().await.unwrap().pending, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_anvil_deal_tip20_rejects_invalid_token() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let token = Address::random();
    let result: std::result::Result<(), _> =
        provider.raw_request("anvil_dealTIP20".into(), (Address::random(), token, U256::ONE)).await;

    assert_eq!(
        result.unwrap_err().to_string(),
        format!(
            "server returned an error response: error code -32603: failed to process AnyRequest: address {token} is not a deployed TIP-20 token"
        )
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_anvil_deal_tip20_rejects_non_tempo_node() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let result: std::result::Result<(), _> = provider
        .raw_request("anvil_dealTIP20".into(), (Address::random(), ALPHA_USD, U256::ONE))
        .await;

    assert_eq!(
        result.unwrap_err().to_string(),
        "server returned an error response: error code -32603: Not implemented"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_pre_t5_channel_reserve_has_no_sentinel_code() {
    let (api, _handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T4.into()))).await;

    let code = api.get_code(TIP20_CHANNEL_RESERVE_ADDRESS, None).await.unwrap();
    assert!(code.is_empty(), "pre-T5 channel reserve address should not have sentinel code");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_config_reports_channel_reserve_precompile() {
    let (api, _handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T5.into()))).await;

    let config = api.config().unwrap();

    assert_eq!(
        config.current.precompiles.get("TIP20ChannelReserve"),
        Some(&TIP20_CHANNEL_RESERVE_ADDRESS)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_config_filters_hardfork_gated_precompiles() {
    let (api_t4, _handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T4.into()))).await;
    let config_t4 = api_t4.config().unwrap();
    assert!(!config_t4.current.precompiles.contains_key("TIP20ChannelReserve"));
    assert!(!config_t4.current.precompiles.contains_key("ReceivePolicyGuard"));

    let (api_t5, _handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T5.into()))).await;
    let config_t5 = api_t5.config().unwrap();
    assert_eq!(
        config_t5.current.precompiles.get("TIP20ChannelReserve"),
        Some(&TIP20_CHANNEL_RESERVE_ADDRESS)
    );
    assert!(!config_t5.current.precompiles.contains_key("ReceivePolicyGuard"));

    let (api_t6, _handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T6.into()))).await;
    let config_t6 = api_t6.config().unwrap();
    assert_eq!(
        config_t6.current.precompiles.get("ReceivePolicyGuard"),
        Some(&RECEIVE_POLICY_GUARD_ADDRESS)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_t8_current_committee_activation_and_empty_genesis() {
    let (api_t7, handle_t7) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T7.into()))).await;
    assert!(api_t7.get_code(CURRENT_COMMITTEE_ADDRESS, None).await.unwrap().is_empty());
    assert!(!api_t7.config().unwrap().current.precompiles.contains_key("CurrentCommittee"));
    let committee_t7 = ICurrentCommittee::new(CURRENT_COMMITTEE_ADDRESS, handle_t7.http_provider());
    assert!(committee_t7.getCommitteeMembers().call().await.is_err());

    let (api_t8, handle_t8) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T8.into()))).await;
    assert!(!api_t8.get_code(CURRENT_COMMITTEE_ADDRESS, None).await.unwrap().is_empty());
    assert_eq!(
        api_t8.config().unwrap().current.precompiles.get("CurrentCommittee"),
        Some(&CURRENT_COMMITTEE_ADDRESS)
    );

    let provider = handle_t8.http_provider();
    let committee = ICurrentCommittee::new(CURRENT_COMMITTEE_ADDRESS, &provider);
    let members = committee.getCommitteeMembers().call().await.unwrap();
    assert_eq!(members.epoch, 0);
    assert!(members.publicKeys.is_empty());

    let caller = handle_t8.dev_accounts().next().unwrap();
    let err = committee
        .setCommitteeMembers(1, vec![B256::repeat_byte(0x11)])
        .from(caller)
        .call()
        .await
        .unwrap_err();
    let unauthorized =
        alloy_primitives::hex::encode_prefixed(ICurrentCommittee::Unauthorized::SELECTOR);
    assert!(err.to_string().contains(&unauthorized), "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_t6_receive_policy_blocks_and_claims_transfer() {
    let (_api_t5, handle_t5) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T5.into()))).await;
    let provider_t5 = handle_t5.http_provider();
    let registry_t5 = ITIP403Registry::new(TIP403_REGISTRY_ADDRESS, &provider_t5);
    let guard_t5 = IReceivePolicyGuard::new(RECEIVE_POLICY_GUARD_ADDRESS, &provider_t5);

    assert!(
        registry_t5.receivePolicy(Address::ZERO).call().await.is_err(),
        "receive-policy selectors should be unavailable before T6"
    );
    assert!(
        guard_t5.balanceOf(Bytes::default()).call().await.is_err(),
        "ReceivePolicyGuard should be unavailable before T6"
    );

    let (api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T6.into()))).await;
    let provider = handle.http_provider();
    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let sender = accounts[0];
    let receiver = accounts[1];
    let recovery = accounts[2];
    let claim_target = accounts[3];
    let amount = U256::from(123_456u64);

    let code = api.get_code(RECEIVE_POLICY_GUARD_ADDRESS, None).await.unwrap();
    assert!(!code.is_empty(), "ReceivePolicyGuard should have sentinel code at T6");

    let registry = ITIP403Registry::new(TIP403_REGISTRY_ADDRESS, &provider);
    let set_policy_tx = TransactionRequest::default()
        .from(receiver)
        .to(TIP403_REGISTRY_ADDRESS)
        .with_input(
            registry
                .setReceivePolicy(REJECT_ALL_POLICY_ID, ALLOW_ALL_POLICY_ID, recovery)
                .calldata()
                .clone(),
        )
        .with_gas_limit(T5_PRECOMPILE_GAS);
    let receipt = provider
        .send_transaction(WithOtherFields::new(set_policy_tx))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert!(receipt.status(), "setReceivePolicy should succeed at T6");

    let validation =
        registry.validateReceivePolicy(PATH_USD, sender, receiver).call().await.unwrap();
    assert!(!validation.authorized, "REJECT_ALL sender policy should hold the transfer");
    assert_eq!(validation.blockedReason, ITIP403Registry::BlockedReason::RECEIVE_POLICY);

    let token = ITIP20T5Rpc::new(PATH_USD, &provider);
    let receiver_balance_before = token.balanceOf(receiver).call().await.unwrap();
    let guard_balance_before = token.balanceOf(RECEIVE_POLICY_GUARD_ADDRESS).call().await.unwrap();
    let claim_target_balance_before = token.balanceOf(claim_target).call().await.unwrap();

    let transfer_tx = TransactionRequest::default()
        .from(sender)
        .to(PATH_USD)
        .with_input(token.transfer(receiver, amount).calldata().clone())
        .with_gas_limit(T5_PRECOMPILE_GAS);
    let transfer_receipt = provider
        .send_transaction(WithOtherFields::new(transfer_tx))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert!(transfer_receipt.status(), "blocked transfers should still succeed");

    let blocked = transfer_receipt
        .inner
        .logs()
        .iter()
        .find_map(|log| IReceivePolicyGuard::TransferBlocked::decode_log(&log.inner).ok())
        .expect("blocked transfer should emit TransferBlocked");
    let decoded = IReceivePolicyGuard::ClaimReceiptV1::abi_decode(&blocked.receipt).unwrap();

    assert_eq!(blocked.token, PATH_USD);
    assert_eq!(blocked.receiver, receiver);
    assert_eq!(blocked.amount, amount);
    assert_eq!(blocked.receiptVersion, 1);
    assert_eq!(decoded.version, 1);
    assert_eq!(decoded.token, PATH_USD);
    assert_eq!(decoded.recoveryAuthority, recovery);
    assert_eq!(decoded.originator, sender);
    assert_eq!(decoded.recipient, receiver);
    assert_eq!(decoded.blockedNonce, blocked.blockedNonce);
    assert_eq!(decoded.blockedReason, ITIP403Registry::BlockedReason::RECEIVE_POLICY as u8);
    assert_eq!(decoded.kind, InboundKind::TRANSFER);
    assert_eq!(decoded.memo, B256::ZERO);

    let guard = IReceivePolicyGuard::new(RECEIVE_POLICY_GUARD_ADDRESS, &provider);
    assert_eq!(guard.balanceOf(blocked.receipt.clone()).call().await.unwrap(), amount);
    assert_eq!(token.balanceOf(receiver).call().await.unwrap(), receiver_balance_before);
    assert_eq!(
        token.balanceOf(RECEIVE_POLICY_GUARD_ADDRESS).call().await.unwrap(),
        guard_balance_before + amount
    );

    let claim_tx = TransactionRequest::default()
        .from(recovery)
        .to(RECEIVE_POLICY_GUARD_ADDRESS)
        .with_input(guard.claim(claim_target, blocked.receipt.clone()).calldata().clone())
        .with_gas_limit(T5_PRECOMPILE_GAS);
    let claim_receipt = provider
        .send_transaction(WithOtherFields::new(claim_tx))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert!(claim_receipt.status(), "recovery authority should be able to claim held funds");

    let claimed = claim_receipt
        .inner
        .logs()
        .iter()
        .find_map(|log| IReceivePolicyGuard::ReceiptClaimed::decode_log(&log.inner).ok())
        .expect("claim should emit ReceiptClaimed");
    assert_eq!(claimed.token, PATH_USD);
    assert_eq!(claimed.receiver, receiver);
    assert_eq!(claimed.blockedNonce, decoded.blockedNonce);
    assert_eq!(claimed.caller, recovery);
    assert_eq!(claimed.to, claim_target);
    assert_eq!(claimed.amount, amount);

    assert_eq!(guard.balanceOf(blocked.receipt.clone()).call().await.unwrap(), U256::ZERO);
    assert_eq!(
        token.balanceOf(claim_target).call().await.unwrap(),
        claim_target_balance_before + amount
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_channel_reserve_compute_channel_id_call() {
    let (_api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T5.into()))).await;
    let provider = handle.http_provider();
    let reserve = ITIP20ChannelReserve::new(TIP20_CHANNEL_RESERVE_ADDRESS, &provider);

    let payer = address!("0x0000000000000000000000000000000000000101");
    let payee = address!("0x0000000000000000000000000000000000000202");
    let operator = address!("0x0000000000000000000000000000000000000303");
    let salt = B256::with_last_byte(0x42);
    let authorized_signer = address!("0x0000000000000000000000000000000000000404");
    let expiring_nonce_hash = B256::with_last_byte(0x99);

    let channel_id = reserve
        .computeChannelId(
            payer,
            payee,
            operator,
            PATH_USD,
            salt,
            authorized_signer,
            expiring_nonce_hash,
        )
        .call()
        .await
        .unwrap();
    let expected = keccak256(
        (
            payer,
            payee,
            operator,
            PATH_USD,
            salt,
            authorized_signer,
            expiring_nonce_hash,
            TIP20_CHANNEL_RESERVE_ADDRESS,
            U256::from(provider.get_chain_id().await.unwrap()),
        )
            .abi_encode(),
    );

    assert_eq!(channel_id, expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_call_uses_rpc_simulation_channel_context() {
    let (_api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T5.into()))).await;
    let provider = handle.http_provider();
    let accounts: Vec<_> = handle.dev_accounts().collect();
    let payer = accounts[0];
    let payee = accounts[1];
    let reserve = ITIP20ChannelReserve::new(TIP20_CHANNEL_RESERVE_ADDRESS, &provider);
    let salt = B256::repeat_byte(0x42);
    let deposit = U96::from(1_000_000);
    let open = reserve.open(payee, Address::ZERO, PATH_USD, deposit, salt, Address::ZERO);

    let output = provider
        .raw_request::<_, Bytes>(
            "eth_call".into(),
            (serde_json::json!({
                "from": payer,
                "type": "0x76",
                "gas": "0x989680",
                "calls": [{
                    "to": TIP20_CHANNEL_RESERVE_ADDRESS,
                    "value": "0x0",
                    "input": open.calldata(),
                }],
            }),),
        )
        .await
        .unwrap();
    let channel_id = B256::abi_decode(&output).unwrap();
    let expected = reserve
        .computeChannelId(
            payer,
            payee,
            Address::ZERO,
            PATH_USD,
            salt,
            Address::ZERO,
            B256::new(*b"TEMPO_RPC_SIMULATION_MPP_CONTEXT"),
        )
        .call()
        .await
        .unwrap();

    assert_eq!(channel_id, expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_t5_implicit_approvals_are_hardfork_gated() {
    let (_api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T4.into()))).await;
    let provider = handle.http_provider();
    let registry = IAddressRegistryRpc::new(ADDRESS_REGISTRY_ADDRESS, &provider);

    let pre_t5_result = registry.isImplicitlyApproved(TIP20_CHANNEL_RESERVE_ADDRESS).call().await;
    assert!(pre_t5_result.is_err(), "T5 implicit-approval selector should be unavailable at T4");

    let (api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T5.into()))).await;
    let provider = handle.http_provider();
    let registry = IAddressRegistryRpc::new(ADDRESS_REGISTRY_ADDRESS, &provider);

    let code = api.get_code(TIP20_CHANNEL_RESERVE_ADDRESS, None).await.unwrap();
    assert!(!code.is_empty(), "T5 channel reserve precompile should be registered");

    for approved in [TIP_FEE_MANAGER_ADDRESS, STABLECOIN_DEX_ADDRESS, TIP20_CHANNEL_RESERVE_ADDRESS]
    {
        assert!(
            registry.isImplicitlyApproved(approved).call().await.unwrap(),
            "{approved} should be implicitly approved at T5"
        );
    }

    let random_address = Address::random();
    assert!(
        !registry.isImplicitlyApproved(random_address).call().await.unwrap(),
        "arbitrary addresses should not be implicitly approved"
    );
}

#[cfg(feature = "cli")]
#[tokio::test(flavor = "multi_thread")]
async fn test_anvil_cli_tempo_t5_hardfork_precompile_smoke() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let port_arg = port.to_string();

    let mut child = ChildGuard(
        Command::new(anvil_binary())
            .args([
                "--network",
                "tempo",
                "--hardfork",
                "tempo:T5",
                "--host",
                "127.0.0.1",
                "--port",
                &port_arg,
                "-q",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn anvil --hardfork tempo:T5"),
    );

    let endpoint = format!("http://127.0.0.1:{port}");
    let provider = http_provider(&endpoint);
    let mut ready = false;
    for _ in 0..100 {
        if provider.get_chain_id().await.is_ok() {
            ready = true;
            break;
        }
        if let Some(status) = child.0.try_wait().unwrap() {
            panic!("anvil exited before serving RPC: {status}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(ready, "anvil --hardfork tempo:T5 should start serving RPC");

    let registry = IAddressRegistryRpc::new(ADDRESS_REGISTRY_ADDRESS, &provider);
    assert!(registry.isImplicitlyApproved(TIP20_CHANNEL_RESERVE_ADDRESS).call().await.unwrap());

    let reserve = ITIP20ChannelReserveT5Rpc::new(TIP20_CHANNEL_RESERVE_ADDRESS, &provider);
    assert_ne!(reserve.domainSeparator().call().await.unwrap(), B256::ZERO);
}

#[cfg(feature = "cli")]
#[tokio::test(flavor = "multi_thread")]
async fn test_anvil_cli_tempo_t6_hardfork_receive_policy_guard_smoke() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let port_arg = port.to_string();

    let mut child = ChildGuard(
        Command::new(anvil_binary())
            .args([
                "--network",
                "tempo",
                "--hardfork",
                "tempo:T6",
                "--host",
                "127.0.0.1",
                "--port",
                &port_arg,
                "-q",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn anvil --hardfork tempo:T6"),
    );

    let endpoint = format!("http://127.0.0.1:{port}");
    let provider = http_provider(&endpoint);
    let mut ready = false;
    for _ in 0..100 {
        if provider.get_chain_id().await.is_ok() {
            ready = true;
            break;
        }
        if let Some(status) = child.0.try_wait().unwrap() {
            panic!("anvil exited before serving RPC: {status}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(ready, "anvil --hardfork tempo:T6 should start serving RPC");

    let receipt = IReceivePolicyGuard::ClaimReceiptV1::new(
        PATH_USD,
        Address::with_last_byte(2),
        Address::with_last_byte(3),
        Address::with_last_byte(4),
        1,
        1,
        ITIP403Registry::BlockedReason::RECEIVE_POLICY as u8,
        InboundKind::TRANSFER,
        B256::ZERO,
    )
    .abi_encode()
    .into();
    let guard = IReceivePolicyGuard::new(RECEIVE_POLICY_GUARD_ADDRESS, &provider);
    assert_eq!(guard.balanceOf(receipt).call().await.unwrap(), U256::ZERO);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_t5_tip20_logo_uri_validation_and_update() {
    let (api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T5.into()))).await;
    let provider = handle.http_provider();
    api.anvil_set_balance(TEMPO_ADMIN, U256::MAX).await.unwrap();
    api.anvil_impersonate_account(TEMPO_ADMIN).await.unwrap();

    let token = ITIP20T5Rpc::new(PATH_USD, &provider);
    assert_eq!(token.logoURI().call().await.unwrap(), "");

    let logo_uri = "https://example.com/pathusd.png".to_string();
    let tx = TransactionRequest::default()
        .from(TEMPO_ADMIN)
        .to(PATH_USD)
        .with_input(token.setLogoURI(logo_uri.clone()).calldata().clone())
        .with_gas_limit(T5_PRECOMPILE_GAS);

    let receipt = provider
        .send_transaction(WithOtherFields::new(tx))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert!(receipt.status(), "setLogoURI should succeed for a valid URI");
    assert_eq!(token.logoURI().call().await.unwrap(), logo_uri);

    let logo_event_topic = alloy_primitives::keccak256(b"LogoURIUpdated(address,string)");
    assert!(
        receipt
            .inner
            .logs()
            .iter()
            .any(|log| log.address() == PATH_USD && log.topics()[0] == logo_event_topic),
        "setLogoURI should emit LogoURIUpdated"
    );

    let invalid_tx = TransactionRequest::default()
        .from(TEMPO_ADMIN)
        .to(PATH_USD)
        .with_input(
            token.setLogoURI("ftp://example.com/pathusd.png".to_string()).calldata().clone(),
        )
        .with_gas_limit(T5_PRECOMPILE_GAS);
    assert!(
        provider.call(WithOtherFields::new(invalid_tx)).await.is_err(),
        "unsupported logoURI schemes should revert"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_t5_stablecoin_dex_allows_same_tick_flip_order() {
    let (_api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T4.into()))).await;
    let provider = handle.http_provider();
    let sender = handle.dev_accounts().next().unwrap();
    let dex = IStablecoinDexT5Rpc::new(STABLECOIN_DEX_ADDRESS, &provider);

    let tick = 100i16;
    let t4_call = dex.placeFlip(ALPHA_USD, DEX_MIN_ORDER_AMOUNT, true, tick, tick);
    let t4_tx = TransactionRequest::default()
        .from(sender)
        .to(STABLECOIN_DEX_ADDRESS)
        .with_input(t4_call.calldata().clone())
        .with_gas_limit(T5_PRECOMPILE_GAS);
    assert!(
        provider.call(WithOtherFields::new(t4_tx)).await.is_err(),
        "same-tick flip orders should be rejected before T5"
    );

    let (_api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T5.into()))).await;
    let provider = handle.http_provider();
    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let sender = accounts[0];
    let taker = accounts[1];
    let dex = IStablecoinDexT5Rpc::new(STABLECOIN_DEX_ADDRESS, &provider);

    let t5_call = dex.placeFlip(ALPHA_USD, DEX_MIN_ORDER_AMOUNT, true, tick, tick);
    let t5_tx = TransactionRequest::default()
        .from(sender)
        .to(STABLECOIN_DEX_ADDRESS)
        .with_input(t5_call.calldata().clone())
        .with_gas_limit(T5_PRECOMPILE_GAS);
    provider
        .call(WithOtherFields::new(t5_tx.clone()))
        .await
        .expect("same-tick flip order should be callable at T5");

    let receipt = provider
        .send_transaction(WithOtherFields::new(t5_tx))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert!(receipt.status(), "same-tick flip order should execute at T5 without approval");

    let order = dex.getOrder(1).call().await.unwrap();
    assert_eq!(order.orderId, 1);
    assert_eq!(order.maker, sender);
    assert!(order.isBid);
    assert!(order.isFlip);
    assert_eq!(order.tick, tick);
    assert_eq!(order.flipTick, tick);
    assert_eq!(order.remaining, DEX_MIN_ORDER_AMOUNT);

    let fill_call = dex.swapExactAmountIn(ALPHA_USD, PATH_USD, DEX_MIN_ORDER_AMOUNT, 0);
    let fill_tx = TransactionRequest::default()
        .from(taker)
        .to(STABLECOIN_DEX_ADDRESS)
        .with_input(fill_call.calldata().clone())
        .with_gas_limit(T5_PRECOMPILE_GAS);
    let receipt = provider
        .send_transaction(WithOtherFields::new(fill_tx))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert!(receipt.status(), "opposite-side order should fill and flip the T5 order");

    let order_flipped_topic = alloy_primitives::keccak256(
        b"OrderFlipped(uint128,address,address,uint128,bool,int16,int16)",
    );
    let flipped_log = receipt
        .inner
        .logs()
        .iter()
        .find(|log| {
            log.address() == STABLECOIN_DEX_ADDRESS && log.topics()[0] == order_flipped_topic
        })
        .expect("fill should emit OrderFlipped");
    assert_eq!(
        flipped_log.topics()[1],
        B256::with_last_byte(1),
        "OrderFlipped should preserve the original order ID"
    );

    let flipped_order = dex.getOrder(1).call().await.unwrap();
    assert_eq!(flipped_order.orderId, 1);
    assert_eq!(flipped_order.maker, sender);
    assert!(!flipped_order.isBid, "filled bid flip order should become an ask");
    assert!(flipped_order.isFlip);
    assert_eq!(flipped_order.tick, tick);
    assert_eq!(flipped_order.flipTick, tick);
    assert_eq!(flipped_order.remaining, DEX_MIN_ORDER_AMOUNT);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_t5_key_authorization_witness_burn_flow() {
    let (_api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T4.into()))).await;
    let provider = handle.http_provider();
    let account = handle.dev_accounts().next().unwrap();
    let keychain = IAccountKeychainT5Rpc::new(ACCOUNT_KEYCHAIN_ADDRESS, &provider);
    let witness = B256::repeat_byte(0x53);

    let pre_t5_result = keychain.isKeyAuthorizationWitnessBurned(account, witness).call().await;
    assert!(pre_t5_result.is_err(), "witness check selector should be unavailable at T4");

    let (_api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T5.into()))).await;
    let provider = handle.http_provider();
    let account = handle.dev_accounts().next().unwrap();
    let keychain = IAccountKeychainT5Rpc::new(ACCOUNT_KEYCHAIN_ADDRESS, &provider);

    let chain_id = provider.get_chain_id().await.unwrap();
    let signer = dev_key(0);
    assert_eq!(signer.address(), account);
    let access_key = PrivateKeySigner::random();
    let unsigned_without_witness =
        KeyAuthorization::unrestricted(chain_id, SignatureType::Secp256k1, access_key.address());
    let authorization = unsigned_without_witness.clone().with_witness(witness);
    assert_eq!(authorization.witness(), Some(witness));
    assert_ne!(
        authorization.signature_hash(),
        unsigned_without_witness.signature_hash(),
        "witness must be part of the key authorization signing digest"
    );
    assert_ne!(authorization.signature_hash(), B256::ZERO);
    assert!(!keychain.isKeyAuthorizationWitnessBurned(account, witness).call().await.unwrap());

    let calldata = keychain.burnKeyAuthorizationWitness(witness).calldata().clone();
    let base_fee = provider.get_gas_price().await.unwrap();
    let key_auth_signature = signer.sign_hash(&authorization.signature_hash()).await.unwrap();
    let signed_key_auth =
        authorization.into_signed(PrimitiveSignature::Secp256k1(key_auth_signature));
    let tempo_tx = TempoTransaction {
        chain_id,
        fee_token: Some(ALPHA_USD),
        max_priority_fee_per_gas: base_fee / 10,
        max_fee_per_gas: base_fee * 2,
        gas_limit: T5_PRECOMPILE_GAS,
        calls: vec![Call {
            to: TxKind::Call(ACCOUNT_KEYCHAIN_ADDRESS),
            value: U256::ZERO,
            input: calldata,
        }],
        access_list: Default::default(),
        nonce_key: U256::ZERO,
        nonce: 0,
        fee_payer_signature: None,
        valid_before: None,
        valid_after: None,
        key_authorization: Some(signed_key_auth),
        tempo_authorization_list: vec![],
    };

    let sig_hash = tempo_tx.signature_hash();
    let signature = signer.sign_hash(&sig_hash).await.unwrap();
    let envelope = TempoTxEnvelope::AA(tempo_tx.into_signed(signature.into()));

    let mut encoded = Vec::new();
    envelope.encode_2718(&mut encoded);

    let receipt =
        provider.send_raw_transaction(&encoded).await.unwrap().get_receipt().await.unwrap();
    assert!(receipt.status(), "burnKeyAuthorizationWitness should succeed at T5");

    assert!(keychain.isKeyAuthorizationWitnessBurned(account, witness).call().await.unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_t5_tip20_channel_reserve_basic_views() {
    let (api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T5.into()))).await;
    let provider = handle.http_provider();
    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let payer = accounts[0];
    let payee = accounts[1];
    let reserve = ITIP20ChannelReserveT5Rpc::new(TIP20_CHANNEL_RESERVE_ADDRESS, &provider);

    let code = api.get_code(TIP20_CHANNEL_RESERVE_ADDRESS, None).await.unwrap();
    assert!(!code.is_empty(), "channel reserve should have sentinel code");

    let salt = B256::repeat_byte(0x34);
    let expiring_nonce_hash = B256::repeat_byte(0x35);
    let channel_id = reserve
        .computeChannelId(payer, payee, Address::ZERO, PATH_USD, salt, payer, expiring_nonce_hash)
        .call()
        .await
        .unwrap();

    let state = reserve.getChannelState(channel_id).call().await.unwrap();
    assert_eq!(state.settled, 0);
    assert_eq!(state.deposit, 0);
    assert_eq!(state.closeRequestedAt, 0);
    assert_ne!(reserve.domainSeparator().call().await.unwrap(), B256::ZERO);
    assert_ne!(
        reserve.getVoucherDigest(channel_id, U96::from(1)).call().await.unwrap(),
        B256::ZERO
    );

    let token = ITIP20T5Rpc::new(PATH_USD, &provider);
    let payer_balance_before = token.balanceOf(payer).call().await.unwrap();
    let reserve_balance_before =
        token.balanceOf(TIP20_CHANNEL_RESERVE_ADDRESS).call().await.unwrap();
    let deposit_amount = U256::from(1_000_000u64);
    let open_call = reserve.open(
        payee,
        Address::ZERO,
        PATH_USD,
        U96::from(1_000_000u64),
        B256::repeat_byte(0x36),
        Address::ZERO,
    );

    let block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    let chain_id = provider.get_chain_id().await.unwrap();
    let base_fee = provider.get_gas_price().await.unwrap();
    let signer = dev_key(0);
    assert_eq!(signer.address(), payer);
    let tempo_tx = TempoTransaction {
        chain_id,
        fee_token: Some(ALPHA_USD),
        max_priority_fee_per_gas: base_fee / 10,
        max_fee_per_gas: base_fee * 2,
        gas_limit: T5_PRECOMPILE_GAS,
        calls: vec![Call {
            to: TxKind::Call(TIP20_CHANNEL_RESERVE_ADDRESS),
            value: U256::ZERO,
            input: open_call.calldata().clone(),
        }],
        access_list: Default::default(),
        nonce_key: U256::MAX,
        nonce: 0,
        fee_payer_signature: None,
        valid_before: NonZeroU64::new(block.header.timestamp + 25),
        valid_after: None,
        key_authorization: None,
        tempo_authorization_list: vec![],
    };

    let sig_hash = tempo_tx.signature_hash();
    let signature = signer.sign_hash(&sig_hash).await.unwrap();
    let envelope = TempoTxEnvelope::AA(tempo_tx.into_signed(signature.into()));

    let mut encoded = Vec::new();
    envelope.encode_2718(&mut encoded);
    let receipt =
        provider.send_raw_transaction(&encoded).await.unwrap().get_receipt().await.unwrap();
    assert!(receipt.status(), "channel reserve open should succeed at T5");

    let channel_opened_topic = alloy_primitives::keccak256(
        b"ChannelOpened(bytes32,address,address,address,address,address,bytes32,bytes32,uint96)",
    );
    let opened_log = receipt
        .inner
        .logs()
        .iter()
        .find(|log| {
            log.address() == TIP20_CHANNEL_RESERVE_ADDRESS
                && log.topics()[0] == channel_opened_topic
        })
        .expect("open should emit ChannelOpened");
    let opened_channel_id = opened_log.topics()[1];
    let opened_state = reserve.getChannelState(opened_channel_id).call().await.unwrap();
    assert_eq!(opened_state.settled, 0);
    assert_eq!(opened_state.deposit, U96::from(1_000_000u64));
    assert_eq!(opened_state.closeRequestedAt, 0);

    let payer_balance_after = token.balanceOf(payer).call().await.unwrap();
    let reserve_balance_after =
        token.balanceOf(TIP20_CHANNEL_RESERVE_ADDRESS).call().await.unwrap();
    assert_eq!(payer_balance_before - payer_balance_after, deposit_amount);
    assert_eq!(reserve_balance_after - reserve_balance_before, deposit_amount);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_t5_fee_amm_two_hop_route_for_local_fees() {
    let (api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T5.into()))).await;
    let provider = handle.http_provider();
    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let sender = accounts[0];
    let validator = accounts[3];
    let recipient = accounts[1];

    api.anvil_set_coinbase(validator).await.unwrap();
    api.anvil_set_validator_fee_token(validator, BETA_USD).await.unwrap();

    let factory = ITIP20FactoryT5Rpc::new(TIP20_FACTORY_ADDRESS, &provider);
    let salt = B256::repeat_byte(0xa5);
    let fee_token = factory.getTokenAddress(sender, salt).call().await.unwrap();

    let create_tx = TransactionRequest::default()
        .from(sender)
        .to(TIP20_FACTORY_ADDRESS)
        .with_input(
            factory
                .createToken(
                    "RouteUSD".to_string(),
                    "RouteUSD".to_string(),
                    "USD".to_string(),
                    PATH_USD,
                    sender,
                    salt,
                    "https://example.com/routeusd.png".to_string(),
                )
                .calldata()
                .clone(),
        )
        .with_gas_limit(T5_PRECOMPILE_GAS);
    provider
        .call(WithOtherFields::new(create_tx.clone()))
        .await
        .expect("T5 factory createToken with logoURI should be callable");
    let receipt = provider
        .send_transaction(WithOtherFields::new(create_tx))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert!(receipt.status(), "T5 factory createToken with logoURI should succeed");

    let token = ITIP20T5Rpc::new(fee_token, &provider);
    let issuer_role = token.ISSUER_ROLE().call().await.unwrap();
    let grant_issuer_tx = TransactionRequest::default()
        .from(sender)
        .to(fee_token)
        .with_input(token.grantRole(issuer_role, sender).calldata().clone())
        .with_gas_limit(T5_PRECOMPILE_GAS);
    let receipt = provider
        .send_transaction(WithOtherFields::new(grant_issuer_tx))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert!(receipt.status(), "token admin should be able to grant ISSUER_ROLE");

    let mint_tx = TransactionRequest::default()
        .from(sender)
        .to(fee_token)
        .with_input(token.mint(sender, U256::from(u64::MAX)).calldata().clone())
        .with_gas_limit(T5_PRECOMPILE_GAS);
    let receipt = provider
        .send_transaction(WithOtherFields::new(mint_tx))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert!(receipt.status(), "new TIP-20 fee token mint should succeed");

    let fee_manager = IFeeManagerRpc::new(TIP_FEE_MANAGER_ADDRESS, &provider);
    let direct_pool_before = fee_manager.getPool(fee_token, BETA_USD).call().await.unwrap();
    assert_eq!(direct_pool_before.reserveUserToken, 0);
    assert_eq!(direct_pool_before.reserveValidatorToken, 0);

    let liquidity_amount = U256::from(100_000_000_000_000_000u64);
    for (user_token, validator_token) in [(fee_token, PATH_USD), (PATH_USD, BETA_USD)] {
        let mint_liquidity_tx = TransactionRequest::default()
            .from(sender)
            .to(TIP_FEE_MANAGER_ADDRESS)
            .with_input(
                fee_manager
                    .mint(user_token, validator_token, liquidity_amount, sender)
                    .calldata()
                    .clone(),
            )
            .with_gas_limit(T5_PRECOMPILE_GAS);
        let receipt = provider
            .send_transaction(WithOtherFields::new(mint_liquidity_tx))
            .await
            .unwrap()
            .get_receipt()
            .await
            .unwrap();
        assert!(receipt.status(), "FeeAMM liquidity mint should succeed");
    }
    api.anvil_set_fee_token(sender, fee_token).await.unwrap();

    let first_hop_pool_before = fee_manager.getPool(fee_token, PATH_USD).call().await.unwrap();
    let second_hop_pool_before = fee_manager.getPool(PATH_USD, BETA_USD).call().await.unwrap();
    let collected_before = fee_manager.collectedFees(validator, BETA_USD).call().await.unwrap();
    let transfer_tx = TransactionRequest::default()
        .from(sender)
        .to(fee_token)
        .with_input(token.transfer(recipient, U256::from(1000)).calldata().clone())
        .with_gas_limit(T5_PRECOMPILE_GAS);

    let receipt = provider
        .send_transaction(WithOtherFields::new(transfer_tx))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert!(receipt.status(), "local fee payment should route through the T5 two-hop FeeAMM path");

    let collected_after = fee_manager.collectedFees(validator, BETA_USD).call().await.unwrap();
    assert!(
        collected_after > collected_before,
        "validator should receive BETA fees through feeToken -> PATH -> BETA"
    );

    let direct_pool_after = fee_manager.getPool(fee_token, BETA_USD).call().await.unwrap();
    assert_eq!(direct_pool_after.reserveUserToken, 0);
    assert_eq!(direct_pool_after.reserveValidatorToken, 0);

    let first_hop_pool_after = fee_manager.getPool(fee_token, PATH_USD).call().await.unwrap();
    assert!(
        first_hop_pool_after.reserveUserToken > first_hop_pool_before.reserveUserToken,
        "feeToken -> PATH pool should collect fee token input"
    );
    assert!(
        first_hop_pool_after.reserveValidatorToken < first_hop_pool_before.reserveValidatorToken,
        "feeToken -> PATH pool should spend PATH output"
    );

    let second_hop_pool_after = fee_manager.getPool(PATH_USD, BETA_USD).call().await.unwrap();
    assert!(
        second_hop_pool_after.reserveUserToken > second_hop_pool_before.reserveUserToken,
        "PATH -> BETA pool should collect PATH input"
    );
    assert!(
        second_hop_pool_after.reserveValidatorToken < second_hop_pool_before.reserveValidatorToken,
        "PATH -> BETA pool should spend BETA output"
    );
}

// ============================================================================
// Tempo Genesis: Fee Token Metadata
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_tip20_token_metadata() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let tokens = [
        (PATH_USD, "PathUSD", "PathUSD"),
        (ALPHA_USD, "AlphaUSD", "AlphaUSD"),
        (BETA_USD, "BetaUSD", "BetaUSD"),
        (THETA_USD, "ThetaUSD", "ThetaUSD"),
    ];

    for (addr, expected_name, expected_symbol) in tokens {
        let token = IERC20::new(addr, &provider);
        let name = token.name().call().await.unwrap();
        let symbol = token.symbol().call().await.unwrap();
        let decimals = token.decimals().call().await.unwrap();

        assert_eq!(name, expected_name, "Token at {addr} name mismatch");
        assert_eq!(symbol, expected_symbol, "Token at {addr} symbol mismatch");
        assert_eq!(decimals, 6, "All TIP20 tokens should use 6 decimals");
    }
}

// ============================================================================
// Tempo Genesis: Fee Token Balances
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_fee_token_balances_minted_to_dev_accounts() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let dev_accounts: Vec<Address> = handle.dev_accounts().collect();
    assert!(!dev_accounts.is_empty());

    for account in dev_accounts.iter().take(3) {
        for token_addr in [PATH_USD, ALPHA_USD, BETA_USD, THETA_USD] {
            let token = IERC20::new(token_addr, &provider);
            let balance = token.balanceOf(*account).call().await.unwrap();
            assert!(
                balance > U256::ZERO,
                "Account {account} should have {token_addr} balance, got 0"
            );
        }
    }
}

// ============================================================================
// Tempo Genesis: Dev Account Balance
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_dev_accounts_have_balance() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let genesis_balance = handle.genesis_balance();

    for account in handle.dev_accounts() {
        let balance = provider.get_balance(account).await.unwrap();
        assert_eq!(balance, genesis_balance, "Dev account {account} should have genesis balance");
    }
}

// ============================================================================
// TIP20 Token Operations: Transfer
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_tip20_transfer() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let sender = accounts[0];
    let recipient = accounts[1];

    let token = IERC20::new(PATH_USD, &provider);

    let sender_balance_before = token.balanceOf(sender).call().await.unwrap();
    let recipient_balance_before = token.balanceOf(recipient).call().await.unwrap();

    let transfer_amount = U256::from(1_000_000);
    let transfer_call = token.transfer(recipient, transfer_amount);
    let calldata: Bytes = transfer_call.calldata().clone();

    let tx = TransactionRequest::default()
        .from(sender)
        .to(PATH_USD)
        .with_input(calldata)
        .with_gas_limit(TIP20_TRANSFER_GAS);

    let tx = WithOtherFields::new(tx);
    let receipt = provider.send_transaction(tx).await.unwrap().get_receipt().await.unwrap();
    assert!(receipt.status());

    let sender_balance_after = token.balanceOf(sender).call().await.unwrap();
    let recipient_balance_after = token.balanceOf(recipient).call().await.unwrap();

    assert_eq!(
        sender_balance_before - transfer_amount,
        sender_balance_after,
        "Sender balance should decrease by transfer amount"
    );
    assert_eq!(
        recipient_balance_before + transfer_amount,
        recipient_balance_after,
        "Recipient balance should increase by transfer amount"
    );
}

/// Every transaction on Tempo pays gas in a fee token, so a sender holding fee tokens but no
/// native balance, which is what every forked mainnet sender looks like, must get its EIP-1559
/// transaction pooled and mined.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_eip1559_sender_without_native_balance_pays_gas_in_fee_token() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let signer = PrivateKeySigner::random();
    let sender = signer.address();
    let recipient = Address::random();
    assert!(provider.get_balance(sender).await.unwrap().is_zero());

    let chain_id = provider.get_chain_id().await.unwrap();
    let gas_price = provider.get_gas_price().await.unwrap();
    let amount = U256::from(1_000_000);
    let tx = TxEip1559 {
        chain_id,
        nonce: 0,
        gas_limit: TIP20_TRANSFER_GAS,
        max_fee_per_gas: gas_price * 2,
        max_priority_fee_per_gas: gas_price / 10,
        to: TxKind::Call(PATH_USD),
        input: IERC20::transferCall { to: recipient, amount }.abi_encode().into(),
        ..Default::default()
    };
    let signature = signer.sign_hash(&tx.signature_hash()).await.unwrap();
    let raw = FoundryTxEnvelope::Eip1559(tx.into_signed(signature)).encoded_2718();

    // Without fee tokens the pool reports the fee token shortfall, not missing native funds.
    let err = provider.send_raw_transaction(&raw).await.unwrap_err();
    assert!(err.to_string().contains("insufficient fee token balance"), "unexpected error: {err}");

    api.anvil_deal_tip20(sender, PATH_USD, U256::from(10_000_000)).await.unwrap();
    let receipt = provider.send_raw_transaction(&raw).await.unwrap().get_receipt().await.unwrap();
    assert!(receipt.status());
    assert_eq!(IERC20::new(PATH_USD, &provider).balanceOf(recipient).call().await.unwrap(), amount);
}

/// Standard envelopes use the same Tempo fee and precompile semantics during replay and mining.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_standard_envelope_replay() {
    for legacy in [true, false] {
        let (api, handle) = spawn(NodeConfig::test_tempo()).await;
        let provider = handle.http_provider();
        let sender = handle.dev_accounts().next().unwrap();
        let recipient = Address::random();
        api.anvil_set_balance(sender, U256::ZERO).await.unwrap();
        api.mine_one().await.unwrap();

        let amount = U256::from(1_000_000);
        let block = provider.get_block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
        // Raw tracing uses the current block fee, while eth_gasPrice estimates the next block.
        let gas_price = provider
            .get_gas_price()
            .await
            .unwrap()
            .max(u128::from(block.header.base_fee_per_gas.unwrap()));
        let request = TransactionRequest::default()
            .from(sender)
            .to(PATH_USD)
            .with_input(IERC20::transferCall { to: recipient, amount }.abi_encode())
            .with_gas_limit(TIP20_TRANSFER_GAS);
        let request = if legacy {
            request.with_gas_price(gas_price)
        } else {
            request.max_fee_per_gas(gas_price * 2).max_priority_fee_per_gas(gas_price / 10)
        };
        let signed = api.sign_transaction(WithOtherFields::new(request)).await.unwrap();
        let raw = signed.parse::<Bytes>().unwrap();
        let envelope = FoundryTxEnvelope::decode_2718(&mut raw.as_ref()).unwrap();
        assert_eq!(envelope.ty(), if legacy { 0 } else { 2 });

        let raw_trace = provider.trace_raw_transaction(&raw).trace().await.unwrap();
        assert_eq!(raw_trace.output.as_ref(), true.abi_encode());
        assert!(raw_trace.trace.iter().all(|trace| trace.error.is_none()));

        let receipt =
            provider.send_raw_transaction(&raw).await.unwrap().get_receipt().await.unwrap();
        assert!(receipt.status());
        let replay =
            provider.trace_replay_transaction(receipt.transaction_hash).trace().await.unwrap();
        assert_eq!(replay.output, raw_trace.output);
        assert!(replay.trace.iter().all(|trace| trace.error.is_none()));

        let trace = provider
            .debug_trace_transaction(receipt.transaction_hash, GethDebugTracingOptions::default())
            .await
            .unwrap();
        let GethTrace::Default(frame) = trace else { panic!("expected default trace") };
        assert!(!frame.failed);
        assert_eq!(frame.gas, receipt.gas_used);
        assert_eq!(frame.return_value, raw_trace.output);

        let block_replay = provider
            .trace_replay_block_transactions(receipt.block_number.unwrap().into())
            .trace()
            .await
            .unwrap();
        assert_eq!(block_replay.len(), 1);
        assert_eq!(block_replay[0].transaction_hash, receipt.transaction_hash);
        assert_eq!(block_replay[0].full_trace.output, raw_trace.output);
        assert_eq!(
            IERC20::new(PATH_USD, &provider).balanceOf(recipient).call().await.unwrap(),
            amount
        );
        assert!(provider.get_balance(sender).await.unwrap().is_zero());
    }
}

/// Standard EIP-7702 replay honors the same local signature overrides as mining.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_eip7702_replay_signature_override() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let mut accounts = handle.dev_accounts();
    let authority = accounts.next().unwrap();
    let sender = accounts.next().unwrap();
    let implementation = Address::random();
    // Return a constant word so traces expose whether the delegation was applied.
    api.anvil_set_code(implementation, bytes!("0x602a5f5260205ff3")).await.unwrap();
    api.mine_one().await.unwrap();

    let signature = Signature::new(U256::ZERO, U256::ZERO, true);
    api.anvil_impersonate_signature(signature.as_bytes().into(), authority).await.unwrap();
    let authorization = Authorization {
        chain_id: U256::from(provider.get_chain_id().await.unwrap()),
        address: implementation,
        nonce: 0,
    }
    .into_signed(signature);
    let block = provider.get_block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    let gas_price = provider
        .get_gas_price()
        .await
        .unwrap()
        .max(u128::from(block.header.base_fee_per_gas.unwrap()));
    let request = TransactionRequest::default()
        .from(sender)
        .to(authority)
        .with_authorization_list(vec![authorization])
        .with_gas_limit(TIP20_TRANSFER_GAS)
        .max_fee_per_gas(gas_price * 2)
        .max_priority_fee_per_gas(gas_price / 10);
    let signed = api.sign_transaction(WithOtherFields::new(request)).await.unwrap();
    let raw = signed.parse::<Bytes>().unwrap();
    let envelope = FoundryTxEnvelope::decode_2718(&mut raw.as_ref()).unwrap();
    assert_eq!(envelope.ty(), 4);

    let raw_trace = provider.trace_raw_transaction(&raw).trace().await.unwrap();
    assert_eq!(raw_trace.output.as_ref(), U256::from(42).abi_encode());
    assert!(raw_trace.trace.iter().all(|trace| trace.error.is_none()));

    let receipt = provider.send_raw_transaction(&raw).await.unwrap().get_receipt().await.unwrap();
    assert!(receipt.status());
    let replay = provider.trace_replay_transaction(receipt.transaction_hash).trace().await.unwrap();
    assert_eq!(replay.output, raw_trace.output);
    assert!(replay.trace.iter().all(|trace| trace.error.is_none()));

    let trace = provider
        .debug_trace_transaction(receipt.transaction_hash, GethDebugTracingOptions::default())
        .await
        .unwrap();
    let GethTrace::Default(frame) = trace else { panic!("expected default trace") };
    assert!(!frame.failed);
    assert_eq!(frame.gas, receipt.gas_used);
    assert_eq!(frame.return_value, raw_trace.output);

    let block_replay = provider
        .trace_replay_block_transactions(receipt.block_number.unwrap().into())
        .trace()
        .await
        .unwrap();
    assert_eq!(block_replay.len(), 1);
    assert_eq!(block_replay[0].transaction_hash, receipt.transaction_hash);
    assert_eq!(block_replay[0].full_trace.output, raw_trace.output);
}

/// The pool admits a Tempo transaction only once the fee payer can cover the maximum fee,
/// rounded up to a whole fee token unit like the execution precharge: one unit short is rejected,
/// the exact amount is admitted and mined. Calls and simulations report the shortfall as missing
/// funds, while an estimate, like a Tempo node's, is capped by the gas the balance pays for.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_pool_requires_max_fee_rounded_up_in_fee_token() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let signer = PrivateKeySigner::random();
    let sender = signer.address();
    let chain_id = provider.get_chain_id().await.unwrap();
    let gas_price = provider.get_gas_price().await.unwrap();

    // An odd gas limit keeps the fee from being a whole number of fee token units; a fresh
    // account's first transaction also pays Tempo's new account cost.
    let gas_limit = 1_000_001;
    let max_fee_per_gas = gas_price * 2;
    let required = calc_gas_balance_spending(gas_limit, max_fee_per_gas);
    assert_ne!(
        required * TEMPO_GAS_PRICE_SCALING_FACTOR,
        U256::from(gas_limit) * U256::from(max_fee_per_gas),
        "the fee must round up for the boundary to matter"
    );

    let to = Address::random();
    let tx = TxEip1559 {
        chain_id,
        nonce: 0,
        gas_limit,
        max_fee_per_gas,
        max_priority_fee_per_gas: gas_price / 10,
        to: TxKind::Call(to),
        ..Default::default()
    };
    let signature = signer.sign_hash(&tx.signature_hash()).await.unwrap();
    let raw = FoundryTxEnvelope::Eip1559(tx.into_signed(signature)).encoded_2718();

    api.anvil_deal_tip20(sender, PATH_USD, required - U256::ONE).await.unwrap();
    let err = provider.send_raw_transaction(&raw).await.unwrap_err();
    let err = err.as_error_resp().unwrap();
    assert_eq!(err.code, -32003);
    assert_eq!(
        err.message,
        format!("insufficient fee token balance: have {}, need {required}", required - U256::ONE)
    );

    // Only pool admission names the fee token balance; calls and simulations report the
    // shortfall as missing funds.
    let mut request = WithOtherFields::new(
        TransactionRequest::default()
            .with_from(sender)
            .with_to(to)
            .with_gas_limit(gas_limit)
            .with_max_fee_per_gas(max_fee_per_gas)
            .with_max_priority_fee_per_gas(gas_price / 10),
    );
    request.other.insert("feeToken".into(), serde_json::to_value(PATH_USD).unwrap());
    let err = provider.call(request.clone()).await.unwrap_err();
    let err = err.as_error_resp().unwrap();
    assert_eq!(err.code, -32003);
    assert_eq!(err.message, "Insufficient funds for gas * price + value");
    assert!(provider.estimate_gas(request.clone()).await.unwrap() < gas_limit);
    let err = provider
        .raw_request::<_, serde_json::Value>(
            "eth_simulateV1".into(),
            (
                serde_json::json!({ "blockStateCalls": [{ "calls": [request] }], "validation": true }),
                "latest",
            ),
        )
        .await
        .unwrap_err();
    let err = err.as_error_resp().unwrap();
    assert_eq!(err.code, -38014);
    assert_eq!(err.message, "err: Insufficient funds for gas * price + value");

    api.anvil_deal_tip20(sender, PATH_USD, required).await.unwrap();
    let receipt = provider.send_raw_transaction(&raw).await.unwrap().get_receipt().await.unwrap();
    assert!(receipt.status());
}

/// Signs `tx` with `signer` and returns its raw EIP-2718 encoding.
async fn sign_eip1559(signer: &PrivateKeySigner, tx: TxEip1559) -> Vec<u8> {
    let signature = signer.sign_hash(&tx.signature_hash()).await.unwrap();
    FoundryTxEnvelope::Eip1559(tx.into_signed(signature)).encoded_2718()
}

/// The pool resolves the fee token like execution does: a sender holding only AlphaUSD that
/// transfers AlphaUSD pays its fee in AlphaUSD, without any pathUSD or stored preference.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_pool_infers_fee_token_from_tip20_call() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let signer = PrivateKeySigner::random();
    let sender = signer.address();
    let recipient = Address::random();
    let chain_id = provider.get_chain_id().await.unwrap();
    let gas_price = provider.get_gas_price().await.unwrap();
    let amount = U256::from(1_000_000);
    api.anvil_deal_tip20(sender, ALPHA_USD, U256::from(10_000_000)).await.unwrap();

    let tx = TxEip1559 {
        chain_id,
        nonce: 0,
        gas_limit: TIP20_TRANSFER_GAS,
        max_fee_per_gas: gas_price * 2,
        max_priority_fee_per_gas: gas_price / 10,
        to: TxKind::Call(ALPHA_USD),
        input: IERC20::transferCall { to: recipient, amount }.abi_encode().into(),
        ..Default::default()
    };
    let raw = sign_eip1559(&signer, tx).await;
    let receipt = provider.send_raw_transaction(&raw).await.unwrap().get_receipt().await.unwrap();
    assert!(receipt.status());

    let alpha = IERC20::new(ALPHA_USD, &provider);
    assert_eq!(alpha.balanceOf(recipient).call().await.unwrap(), amount);
    assert!(
        alpha.balanceOf(sender).call().await.unwrap() < U256::from(10_000_000) - amount,
        "the fee was not paid in AlphaUSD"
    );
    assert_eq!(
        IERC20::new(PATH_USD, &provider).balanceOf(sender).call().await.unwrap(),
        U256::ZERO
    );
}

/// A transaction that sets the sender's fee token preference pays its own fee in the token it
/// sets, so the pool must resolve that token immediately instead of the stored preference.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_pool_uses_fee_token_set_by_the_transaction() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let signer = PrivateKeySigner::random();
    let sender = signer.address();
    let chain_id = provider.get_chain_id().await.unwrap();
    let gas_price = provider.get_gas_price().await.unwrap();
    api.anvil_deal_tip20(sender, ALPHA_USD, U256::from(10_000_000)).await.unwrap();

    let tx = TxEip1559 {
        chain_id,
        nonce: 0,
        gas_limit: TIP20_TRANSFER_GAS,
        max_fee_per_gas: gas_price * 2,
        max_priority_fee_per_gas: gas_price / 10,
        to: TxKind::Call(TIP_FEE_MANAGER_ADDRESS),
        input: IFeeManager::setUserTokenCall { token: ALPHA_USD }.abi_encode().into(),
        ..Default::default()
    };
    let raw = sign_eip1559(&signer, tx).await;
    let receipt = provider.send_raw_transaction(&raw).await.unwrap().get_receipt().await.unwrap();
    assert!(receipt.status());

    let fee_manager = IFeeManagerRpc::new(TIP_FEE_MANAGER_ADDRESS, &provider);
    assert_eq!(fee_manager.userTokens(sender).call().await.unwrap(), ALPHA_USD);
    assert!(
        IERC20::new(ALPHA_USD, &provider).balanceOf(sender).call().await.unwrap()
            < U256::from(10_000_000),
        "the fee was not paid in AlphaUSD"
    );
}

/// With pool balance checks disabled, a sender may spend fee tokens it only receives from an
/// earlier transaction in the same block, mirroring the Ethereum test in `txpool`.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_accepts_spend_after_funding_when_pool_checks_disabled() {
    let (api, handle) =
        spawn(NodeConfig::test_tempo().with_disable_pool_balance_checks(true)).await;
    let provider = handle.http_provider();
    api.anvil_set_auto_mine(false).await.unwrap();

    let funder = provider.get_accounts().await.unwrap().remove(0);
    let spender = Address::random();
    api.anvil_impersonate_account(spender).await.unwrap();
    let token = IERC20::new(PATH_USD, &provider);
    let gas_price = provider.get_gas_price().await.unwrap();

    // The funding transaction pays more, so it is mined first within the block.
    let funding = U256::from(5_000_000);
    let fund = TransactionRequest::default()
        .with_from(funder)
        .with_to(PATH_USD)
        .with_input(token.transfer(spender, funding).calldata().clone())
        .with_gas_limit(TIP20_TRANSFER_GAS)
        .with_gas_price(gas_price * 10);
    let fund_hash = *provider.send_transaction(WithOtherFields::new(fund)).await.unwrap().tx_hash();

    // Without fee tokens the spender would be rejected while balance checks are enabled.
    let spend = TransactionRequest::default()
        .with_from(spender)
        .with_to(PATH_USD)
        .with_input(token.transfer(funder, U256::from(1_000_000)).calldata().clone())
        .with_gas_limit(TIP20_TRANSFER_GAS)
        .with_gas_price(gas_price);
    let spend_hash =
        *provider.send_transaction(WithOtherFields::new(spend)).await.unwrap().tx_hash();

    let status = provider.txpool_status().await.unwrap();
    assert_eq!((status.pending, status.queued), (2, 0));

    api.mine_one().await.unwrap();
    let block = provider.get_block(BlockId::number(1)).full().await.unwrap().unwrap();
    assert_eq!(block.transactions.hashes().collect::<Vec<_>>(), vec![fund_hash, spend_hash]);
    for hash in [fund_hash, spend_hash] {
        let receipt = provider.get_transaction_receipt(hash).await.unwrap().unwrap();
        assert!(receipt.status(), "{hash} failed");
    }
}

// ============================================================================
// TIP20 Token Operations: Approve and TransferFrom
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_tip20_approve_and_transfer_from() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let owner = accounts[0];
    let spender = accounts[1];
    let recipient = accounts[2];

    let token = IERC20::new(BETA_USD, &provider);

    // Owner approves spender
    let approve_amount = U256::from(5_000_000);
    let approve_call = token.approve(spender, approve_amount);
    let calldata: Bytes = approve_call.calldata().clone();

    let tx = TransactionRequest::default()
        .from(owner)
        .to(BETA_USD)
        .with_input(calldata)
        .with_gas_limit(TIP20_TRANSFER_GAS);

    let tx = WithOtherFields::new(tx);
    provider.send_transaction(tx).await.unwrap().get_receipt().await.unwrap();

    let allowance = token.allowance(owner, spender).call().await.unwrap();
    assert_eq!(allowance, approve_amount);

    // Spender transfers from owner to recipient
    let transfer_amount = U256::from(2_000_000);
    let transfer_from_call = token.transferFrom(owner, recipient, transfer_amount);
    let calldata: Bytes = transfer_from_call.calldata().clone();

    let recipient_balance_before = token.balanceOf(recipient).call().await.unwrap();

    let tx = TransactionRequest::default()
        .from(spender)
        .to(BETA_USD)
        .with_input(calldata)
        .with_gas_limit(TIP20_TRANSFER_GAS);

    let tx = WithOtherFields::new(tx);
    let receipt = provider.send_transaction(tx).await.unwrap().get_receipt().await.unwrap();
    assert!(receipt.status());

    let recipient_balance_after = token.balanceOf(recipient).call().await.unwrap();
    assert_eq!(recipient_balance_before + transfer_amount, recipient_balance_after);

    let allowance_after = token.allowance(owner, spender).call().await.unwrap();
    assert_eq!(allowance_after, approve_amount - transfer_amount);
}

// ============================================================================
// TIP20 Token Operations: Total Supply
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_tip20_total_supply() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let token = IERC20::new(PATH_USD, &provider);
    let total_supply = token.totalSupply().call().await.unwrap();

    assert!(total_supply > U256::ZERO, "Total supply should be non-zero");
}

// ============================================================================
// TIP20 Token Operations: Transfer Between Different Fee Tokens
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_transfer_between_different_fee_tokens() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let sender = accounts[0];
    let recipient = accounts[1];

    for token_addr in [PATH_USD, ALPHA_USD, BETA_USD, THETA_USD] {
        let token = IERC20::new(token_addr, &provider);
        let balance_before = token.balanceOf(recipient).call().await.unwrap();

        let transfer_amount = U256::from(100_000);
        let transfer_call = token.transfer(recipient, transfer_amount);
        let calldata: Bytes = transfer_call.calldata().clone();

        let tx = TransactionRequest::default()
            .from(sender)
            .to(token_addr)
            .with_input(calldata)
            .with_gas_limit(TIP20_TRANSFER_GAS);

        let tx = WithOtherFields::new(tx);
        let receipt = provider.send_transaction(tx).await.unwrap().get_receipt().await.unwrap();
        assert!(receipt.status(), "Transfer for {token_addr} failed");

        let balance_after = token.balanceOf(recipient).call().await.unwrap();
        assert_eq!(balance_after, balance_before + transfer_amount);
    }
}

// ============================================================================
// TIP20 Token Operations: All Fee Tokens Have Correct Metadata
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_all_fee_tokens_have_correct_metadata() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let tokens = [
        (PATH_USD, "PathUSD"),
        (ALPHA_USD, "AlphaUSD"),
        (BETA_USD, "BetaUSD"),
        (THETA_USD, "ThetaUSD"),
    ];

    for (addr, expected_name) in tokens {
        let token = IERC20::new(addr, &provider);
        let name = token.name().call().await.unwrap();
        let decimals = token.decimals().call().await.unwrap();

        assert_eq!(name, expected_name, "Token at {addr} should be named {expected_name}");
        assert_eq!(decimals, 6, "All TIP20 tokens use 6 decimals");
    }
}

// ============================================================================
// TIP20 Token Operations: Transfer Emits Event
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_transfer_emits_event() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let from = accounts[0];
    let to = accounts[1];

    let token = IERC20::new(ALPHA_USD, &provider);
    let transfer_amount = U256::from(1_000_000);
    let transfer_call = token.transfer(to, transfer_amount);
    let calldata: Bytes = transfer_call.calldata().clone();

    let tx = TransactionRequest::default()
        .from(from)
        .to(ALPHA_USD)
        .with_input(calldata)
        .with_gas_limit(TIP20_TRANSFER_GAS);

    let tx = WithOtherFields::new(tx);
    let receipt = provider.send_transaction(tx).await.unwrap().get_receipt().await.unwrap();

    assert!(!receipt.inner.logs().is_empty(), "Transfer should emit event");

    let log = &receipt.inner.logs()[0];
    assert_eq!(log.address(), ALPHA_USD);

    let transfer_topic =
        alloy_primitives::keccak256("Transfer(address,address,uint256)".as_bytes());
    assert_eq!(log.topics()[0], transfer_topic);
}

// ============================================================================
// Tempo Transactions: Native Value Transfer Rejected
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_native_value_transfer_rejected() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let from = accounts[0];
    let to = accounts[1];

    let tx = TransactionRequest::default()
        .from(from)
        .to(to)
        .value(U256::from(1_000_000_000_000_000_000u64)); // 1 ETH

    let tx = WithOtherFields::new(tx);
    let result = provider.send_transaction(tx).await;
    assert!(result.is_err(), "Native ETH transfers should be rejected in Tempo mode");

    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("native value transfer not allowed"),
        "Expected 'native value transfer not allowed' error, got: {err}"
    );
}

// ============================================================================
// Tempo Transactions: Zero-Value EIP-1559 Tx Succeeds
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_zero_value_tx_succeeds() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let sender = accounts[0];
    let recipient = accounts[1];

    // TIP20 transfer (value=0, only calldata)
    let token = IERC20::new(PATH_USD, &provider);
    let transfer_call = token.transfer(recipient, U256::from(1_000_000));
    let calldata: Bytes = transfer_call.calldata().clone();

    let tx = TransactionRequest::default()
        .from(sender)
        .to(PATH_USD)
        .with_input(calldata)
        .with_gas_limit(TIP20_TRANSFER_GAS);

    let tx = WithOtherFields::new(tx);
    let receipt = provider.send_transaction(tx).await.unwrap().get_receipt().await.unwrap();
    assert!(receipt.status());
}

// ============================================================================
// Tempo Transactions: Contract Deployment
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_contract_deployment() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let sender = accounts[0];

    // Minimal contract: PUSH1 0x00 PUSH1 0x00 RETURN (returns empty)
    let bytecode = Bytes::from(vec![0x60, 0x00, 0x60, 0x00, 0xf3]);

    let tx =
        TransactionRequest::default().from(sender).with_input(bytecode).with_gas_limit(1_000_000);

    let tx = WithOtherFields::new(tx);
    let receipt = provider.send_transaction(tx).await.unwrap().get_receipt().await.unwrap();
    assert!(receipt.status());
    assert!(receipt.contract_address.is_some(), "Should have deployed a contract");
}

// ============================================================================
// Tempo Transactions: Nonce Increments
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_nonce_increments() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let from = accounts[0];
    let to = accounts[1];

    let nonce_before = provider.get_transaction_count(from).await.unwrap();
    assert_eq!(nonce_before, 0);

    // Send a TIP20 transfer
    let token = IERC20::new(ALPHA_USD, &provider);
    let transfer_call = token.transfer(to, U256::from(1000));
    let calldata: Bytes = transfer_call.calldata().clone();

    let tx = TransactionRequest::default()
        .from(from)
        .to(ALPHA_USD)
        .with_input(calldata)
        .with_gas_limit(TIP20_TRANSFER_GAS);

    let tx = WithOtherFields::new(tx);
    provider.send_transaction(tx).await.unwrap().get_receipt().await.unwrap();

    let nonce_after = provider.get_transaction_count(from).await.unwrap();
    assert_eq!(nonce_after, 1);
}

// ============================================================================
// Tempo AA Transaction Tests (Type 0x76)
// ============================================================================

/// Helper to get the private key for a dev account.
fn dev_key(index: u32) -> PrivateKeySigner {
    let mnemonic = "test test test test test test test test test test test junk";
    alloy_signer_local::MnemonicBuilder::<alloy_signer_local::coins_bip39::English>::default()
        .phrase(mnemonic)
        .index(index)
        .expect("valid mnemonic")
        .build()
        .expect("valid key")
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_aa_transaction_basic() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let recipient = accounts[1];
    let signer = dev_key(0);

    let token = IERC20::new(PATH_USD, &provider);
    let recipient_balance_before = token.balanceOf(recipient).call().await.unwrap();

    let transfer_amount = U256::from(100_000);
    let transfer_call = token.transfer(recipient, transfer_amount);
    let calldata: Bytes = transfer_call.calldata().clone();

    let chain_id = provider.get_chain_id().await.unwrap();
    let base_fee = provider.get_gas_price().await.unwrap();

    let tempo_tx = TempoTransaction {
        chain_id,
        fee_token: Some(ALPHA_USD),
        max_priority_fee_per_gas: base_fee / 10,
        max_fee_per_gas: base_fee * 2,
        gas_limit: TIP20_TRANSFER_GAS,
        calls: vec![Call { to: TxKind::Call(PATH_USD), value: U256::ZERO, input: calldata }],
        access_list: Default::default(),
        nonce_key: U256::ZERO,
        nonce: 0,
        fee_payer_signature: None,
        valid_before: None,
        valid_after: None,
        key_authorization: None,
        tempo_authorization_list: vec![],
    };

    let sig_hash = tempo_tx.signature_hash();
    let signature = signer.sign_hash(&sig_hash).await.unwrap();
    let envelope = TempoTxEnvelope::AA(tempo_tx.into_signed(signature.into()));

    let mut encoded = Vec::new();
    envelope.encode_2718(&mut encoded);
    let tx_hash = provider.send_raw_transaction(&encoded).await.unwrap();
    let receipt = tx_hash.get_receipt().await.unwrap();

    assert!(receipt.status(), "Tempo AA transaction should succeed");

    let recipient_balance_after = token.balanceOf(recipient).call().await.unwrap();
    assert_eq!(
        recipient_balance_after,
        recipient_balance_before + transfer_amount,
        "Recipient should receive transfer amount"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_send_transaction_preserves_calls() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();
    let calls = [
        Call {
            to: TxKind::Call(Address::random()),
            value: U256::ZERO,
            input: Bytes::from_static(&[0xde, 0xad]),
        },
        Call {
            to: TxKind::Call(Address::random()),
            value: U256::ZERO,
            input: Bytes::from_static(&[0xbe, 0xef]),
        },
    ];

    let hash = provider
        .raw_request::<_, B256>(
            "eth_sendTransaction".into(),
            (serde_json::json!({
                "from": from,
                "type": "0x76",
                "calls": calls,
            }),),
        )
        .await
        .unwrap();

    let transaction = provider
        .raw_request::<_, serde_json::Value>("eth_getTransactionByHash".into(), (hash,))
        .await
        .unwrap();
    assert_eq!(transaction["type"], "0x76");
    assert_eq!(transaction["calls"], serde_json::to_value(calls).unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_send_transaction_preserves_signed_identity() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let accounts = handle.dev_accounts().collect::<Vec<_>>();
    let from = accounts[0];
    let fee_payer = accounts[1];
    let calls = vec![
        Call {
            to: TxKind::Call(Address::random()),
            value: U256::ZERO,
            input: Bytes::from_static(&[0xde, 0xad]),
        },
        Call {
            to: TxKind::Call(Address::random()),
            value: U256::ZERO,
            input: Bytes::from_static(&[0xbe, 0xef]),
        },
    ];
    let nonce_key = U256::from(7);
    let gas_price = provider.get_gas_price().await.unwrap();
    let mut expected_tx = TempoTransaction {
        chain_id: provider.get_chain_id().await.unwrap(),
        fee_token: Some(ALPHA_USD),
        max_priority_fee_per_gas: gas_price / 10,
        max_fee_per_gas: gas_price * 2,
        gas_limit: 1_000_000,
        calls: calls.clone(),
        access_list: Default::default(),
        nonce_key,
        nonce: 0,
        fee_payer_signature: Some(Signature::new(U256::ZERO, U256::ZERO, false)),
        valid_before: None,
        valid_after: None,
        key_authorization: None,
        tempo_authorization_list: vec![],
    };
    let fee_payer_signature =
        dev_key(1).sign_hash(&expected_tx.fee_payer_signature_hash(from)).await.unwrap();
    expected_tx.fee_payer_signature = Some(fee_payer_signature);
    let sender_signature = dev_key(0).sign_hash(&expected_tx.signature_hash()).await.unwrap();
    let expected_signature = TempoSignature::from(sender_signature);

    let hash = provider
        .raw_request::<_, B256>(
            "eth_sendTransaction".into(),
            (serde_json::json!({
                "from": from,
                "type": "0x76",
                "chainId": expected_tx.chain_id,
                "feeToken": expected_tx.fee_token,
                "maxPriorityFeePerGas": expected_tx.max_priority_fee_per_gas,
                "maxFeePerGas": expected_tx.max_fee_per_gas,
                "gas": expected_tx.gas_limit,
                "calls": expected_tx.calls,
                "nonceKey": expected_tx.nonce_key,
                "nonce": expected_tx.nonce,
                "feePayerSignature": fee_payer_signature,
            }),),
        )
        .await
        .unwrap();

    let transaction = provider
        .raw_request::<_, serde_json::Value>("eth_getTransactionByHash".into(), (hash,))
        .await
        .unwrap();
    let transaction = serde_json::from_value::<AASigned>(transaction).unwrap();
    let recomputed_hash =
        *transaction.tx().clone().into_signed(transaction.signature().clone()).hash();

    assert_eq!(*transaction.hash(), hash);
    assert_eq!(recomputed_hash, hash);
    assert_eq!(transaction.tx().calls, calls);
    assert_eq!(transaction.tx().nonce_key, nonce_key);
    assert_eq!(transaction.tx().nonce, 0);
    assert_eq!(transaction.signature(), &expected_signature);
    assert_eq!(transaction.recover_signer().unwrap(), from);
    assert_eq!(transaction.tx().fee_payer_signature, Some(fee_payer_signature));
    assert_eq!(transaction.tx().recover_fee_payer(from).unwrap(), fee_payer);
}

/// Builds a sender-signed Tempo AA PathUSD transfer that requests sponsorship through the fee
/// payer signature marker.
async fn sponsorship_requested_transfer(
    chain_id: u64,
    gas_price: u128,
    sender_index: u32,
    recipient: Address,
    amount: U256,
    fee_token: Option<Address>,
    nonce: u64,
) -> AASigned {
    let tempo_tx = TempoTransaction {
        chain_id,
        fee_token,
        max_priority_fee_per_gas: gas_price / 10,
        max_fee_per_gas: gas_price * 2,
        gas_limit: TIP20_TRANSFER_GAS,
        calls: vec![tempo_transfer(recipient, amount)],
        access_list: Default::default(),
        nonce_key: U256::ZERO,
        nonce,
        fee_payer_signature: Some(FEE_PAYER_SIGNATURE_MARKER),
        valid_before: None,
        valid_after: None,
        key_authorization: None,
        tempo_authorization_list: vec![],
    };
    let signature = dev_key(sender_index).sign_hash(&tempo_tx.signature_hash()).await.unwrap();
    tempo_tx.into_signed(signature.into())
}

/// Encodes a Tempo AA transaction the way fee payer service clients submit it: the fee payer
/// signature field carries the `0x00` placeholder and the fee token is omitted.
fn fee_payer_service_encoded(tx: &AASigned) -> Bytes {
    let mut buf = Vec::new();
    tx.encode_for_fee_payer_service(&mut buf);
    buf.into()
}

/// Encodes a Tempo AA transaction in ox's fee payer format, as viem's relay transport submits
/// sponsorship requests: the `0x78` type byte with the sender address in the fee payer signature
/// field and the fee token omitted.
fn fee_payer_format_encoded(tx: &AASigned, sender: Address) -> Bytes {
    let service_encoded = fee_payer_service_encoded(tx);
    let mut encoded_fields = &service_encoded[1..];
    let PayloadView::List(fields) = Header::decode_raw(&mut encoded_fields).unwrap() else {
        panic!("expected an RLP list");
    };
    let mut payload = Vec::new();
    for (index, field) in fields.into_iter().enumerate() {
        if index == 11 {
            sender.encode(&mut payload);
        } else {
            payload.extend_from_slice(field);
        }
    }
    let mut raw = vec![0x78];
    Header { list: true, payload_length: payload.len() }.encode(&mut raw);
    raw.extend_from_slice(&payload);
    raw.into()
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_sponsors_fee_payer_format_requests() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let sender = handle.dev_accounts().next().unwrap();
    let sponsor = handle.dev_accounts().last().unwrap();
    let chain_id = provider.get_chain_id().await.unwrap();
    let gas_price = provider.get_gas_price().await.unwrap();

    // Sign-only relay mode: the node returns the sponsored transaction for the client to send.
    let unsigned = sponsorship_requested_transfer(
        chain_id,
        gas_price,
        0,
        Address::random(),
        U256::ONE,
        None,
        0,
    )
    .await;
    let signed_raw = provider
        .raw_request::<_, Bytes>(
            "eth_signRawTransaction".into(),
            (fee_payer_format_encoded(&unsigned, sender),),
        )
        .await
        .unwrap();
    let TempoTxEnvelope::AA(signed) =
        TempoTxEnvelope::decode_2718(&mut signed_raw.as_ref()).unwrap()
    else {
        panic!("expected a Tempo AA transaction");
    };
    assert_eq!(signed.signature(), unsigned.signature(), "sender signature must be preserved");
    assert_eq!(signed.tx().recover_fee_payer(sender).unwrap(), sponsor);
    let receipt =
        provider.send_raw_transaction(&signed_raw).await.unwrap().get_receipt().await.unwrap();
    assert!(receipt.status(), "sponsored transaction should succeed");

    // Sign-and-broadcast relay mode: the node sponsors the request on submission.
    let unsigned = sponsorship_requested_transfer(
        chain_id,
        gas_price,
        0,
        Address::random(),
        U256::ONE,
        None,
        1,
    )
    .await;
    let receipt = provider
        .raw_request::<_, serde_json::Value>(
            "eth_sendRawTransactionSync".into(),
            (fee_payer_format_encoded(&unsigned, sender),),
        )
        .await
        .unwrap();
    assert_eq!(receipt["status"], "0x1", "unexpected receipt: {receipt}");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_sign_raw_transaction_sponsors_transaction() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let sender = accounts[0];
    let sponsor = *accounts.last().unwrap();
    let recipient = Address::random();
    let amount = U256::from(100_000);

    let chain_id = provider.get_chain_id().await.unwrap();
    let gas_price = provider.get_gas_price().await.unwrap();
    let unsigned =
        sponsorship_requested_transfer(chain_id, gas_price, 0, recipient, amount, None, 0).await;

    let service_encoded = fee_payer_service_encoded(&unsigned);
    let trailing = [service_encoded.as_ref(), &[0xff]].concat();
    let err = api.sign_raw_transaction(trailing.into()).await.unwrap_err();
    assert!(matches!(err, anvil::eth::error::BlockchainError::FailedToDecodeSignedTransaction));

    let signed_raw = provider
        .raw_request::<_, Bytes>("eth_signRawTransaction".into(), (service_encoded,))
        .await
        .unwrap();

    let TempoTxEnvelope::AA(signed) =
        TempoTxEnvelope::decode_2718(&mut signed_raw.as_ref()).unwrap()
    else {
        panic!("expected a Tempo AA transaction");
    };
    assert_eq!(signed.signature(), unsigned.signature(), "sender signature must be preserved");
    assert_eq!(signed.tx().calls, unsigned.tx().calls);
    assert_eq!(signed.tx().fee_token, Some(PATH_USD), "sponsor pays with its stored fee token");
    assert_eq!(signed.recover_signer().unwrap(), sender);
    assert_eq!(signed.tx().recover_fee_payer(sender).unwrap(), sponsor);

    // The returned transaction is fully signed and broadcasts through the regular path.
    let token = IERC20::new(PATH_USD, &provider);
    let sender_before = token.balanceOf(sender).call().await.unwrap();
    let sponsor_before = token.balanceOf(sponsor).call().await.unwrap();

    let receipt =
        provider.send_raw_transaction(&signed_raw).await.unwrap().get_receipt().await.unwrap();
    assert!(receipt.status(), "sponsored transaction should succeed");

    assert_eq!(token.balanceOf(recipient).call().await.unwrap(), amount);
    assert_eq!(
        token.balanceOf(sender).call().await.unwrap(),
        sender_before - amount,
        "sender must only pay the transfer amount"
    );
    assert!(
        token.balanceOf(sponsor).call().await.unwrap() < sponsor_before,
        "sponsor must pay the transaction fee"
    );
}

/// A sponsor without a fee token preference pays with the protocol's fallback: from T13 the first
/// of PathUSD and OUSD that covers the fee, before T13 always PathUSD.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_sponsor_without_preference_uses_fallback_fee_tokens() {
    for (hardfork, expected) in [(TempoHardfork::T12, PATH_USD), (TempoHardfork::T13, OUSD_ADDRESS)]
    {
        let (api, handle) =
            spawn(NodeConfig::test_tempo().with_hardfork(Some(hardfork.into()))).await;
        let provider = handle.http_provider();
        let sponsor = handle.dev_accounts().last().unwrap();
        let slot = TipFeeManager::new().user_tokens[sponsor].slot();
        api.anvil_set_storage_at(TIP_FEE_MANAGER_ADDRESS, slot, B256::ZERO).await.unwrap();
        // PathUSD comes first but cannot cover the fee.
        api.anvil_deal_tip20(sponsor, PATH_USD, U256::ONE).await.unwrap();
        let ousd_funded = U256::from(u64::MAX);
        api.anvil_deal_tip20(sponsor, OUSD_ADDRESS, ousd_funded).await.unwrap();
        api.anvil_set_fee_amm_liquidity(OUSD_ADDRESS, PATH_USD, U256::from(10u64.pow(10)))
            .await
            .unwrap();

        let chain_id = provider.get_chain_id().await.unwrap();
        let gas_price = provider.get_gas_price().await.unwrap();
        let unsigned = sponsorship_requested_transfer(
            chain_id,
            gas_price,
            0,
            Address::random(),
            U256::ONE,
            None,
            0,
        )
        .await;
        let signed_raw = provider
            .raw_request::<_, Bytes>(
                "eth_signRawTransaction".into(),
                (fee_payer_service_encoded(&unsigned),),
            )
            .await
            .unwrap();
        let TempoTxEnvelope::AA(signed) =
            TempoTxEnvelope::decode_2718(&mut signed_raw.as_ref()).unwrap()
        else {
            panic!("expected a Tempo AA transaction");
        };
        assert_eq!(signed.tx().fee_token, Some(expected), "{hardfork:?}");

        if expected == OUSD_ADDRESS {
            let receipt = provider
                .send_raw_transaction(&signed_raw)
                .await
                .unwrap()
                .get_receipt()
                .await
                .unwrap();
            assert!(receipt.status(), "sponsored transaction should succeed");
            let ousd = IERC20::new(OUSD_ADDRESS, &provider);
            assert!(ousd.balanceOf(sponsor).call().await.unwrap() < ousd_funded);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_send_raw_transaction_auto_sponsors_placeholder() {
    let sponsor = dev_key(1).address();
    let (_api, handle) = spawn(NodeConfig::test_tempo().with_tempo_fee_payer(Some(sponsor))).await;
    let provider = handle.http_provider();
    let sender = handle.dev_accounts().next().unwrap();
    let recipient = Address::random();
    let amount = U256::from(50_000);

    let chain_id = provider.get_chain_id().await.unwrap();
    let gas_price = provider.get_gas_price().await.unwrap();

    let token = IERC20::new(PATH_USD, &provider);
    let sender_before = token.balanceOf(sender).call().await.unwrap();
    let sponsor_token = IERC20::new(BETA_USD, &provider);
    let sponsor_before = sponsor_token.balanceOf(sponsor).call().await.unwrap();

    // Sign-and-relay mode: the placeholder-marked raw transaction is sponsored on submission.
    let unsigned =
        sponsorship_requested_transfer(chain_id, gas_price, 0, recipient, amount, None, 0).await;
    let receipt = provider
        .raw_request::<_, serde_json::Value>(
            "eth_sendRawTransactionSync".into(),
            (fee_payer_service_encoded(&unsigned),),
        )
        .await
        .unwrap();
    assert_eq!(receipt["status"], "0x1", "unexpected receipt: {receipt}");

    let hash: B256 = serde_json::from_value(receipt["transactionHash"].clone()).unwrap();
    let transaction = provider
        .raw_request::<_, serde_json::Value>("eth_getTransactionByHash".into(), (hash,))
        .await
        .unwrap();
    let transaction = serde_json::from_value::<AASigned>(transaction).unwrap();
    assert_eq!(transaction.recover_signer().unwrap(), sender);
    assert_eq!(transaction.tx().recover_fee_payer(sender).unwrap(), sponsor);
    // The configured sponsor (dev account 1) pays with its stored fee token, BetaUSD.
    assert_eq!(transaction.tx().fee_token, Some(BETA_USD));

    // The same works for a placeholder signature in the standard encoding.
    let unsigned =
        sponsorship_requested_transfer(chain_id, gas_price, 0, recipient, amount, None, 1).await;
    let receipt = provider
        .send_raw_transaction(&TempoTxEnvelope::AA(unsigned).encoded_2718())
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert!(receipt.status(), "sponsored transaction should succeed");

    assert_eq!(token.balanceOf(recipient).call().await.unwrap(), amount * U256::from(2));
    assert_eq!(
        token.balanceOf(sender).call().await.unwrap(),
        sender_before - amount * U256::from(2),
        "sender must only pay the transfer amounts"
    );
    assert!(
        sponsor_token.balanceOf(sponsor).call().await.unwrap() < sponsor_before,
        "sponsor must pay the transaction fees"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_sign_raw_transaction_preserves_fee_token() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let sender = handle.dev_accounts().next().unwrap();

    let chain_id = provider.get_chain_id().await.unwrap();
    let gas_price = provider.get_gas_price().await.unwrap();
    // The standard encoding keeps the sender's fee token choice, which the sponsor must honor.
    let unsigned = sponsorship_requested_transfer(
        chain_id,
        gas_price,
        0,
        Address::random(),
        U256::ONE,
        Some(ALPHA_USD),
        0,
    )
    .await;

    let signed_raw = provider
        .raw_request::<_, Bytes>(
            "eth_signRawTransaction".into(),
            (Bytes::from(TempoTxEnvelope::AA(unsigned).encoded_2718()),),
        )
        .await
        .unwrap();

    let TempoTxEnvelope::AA(signed) =
        TempoTxEnvelope::decode_2718(&mut signed_raw.as_ref()).unwrap()
    else {
        panic!("expected a Tempo AA transaction");
    };
    assert_eq!(signed.tx().fee_token, Some(ALPHA_USD));
    assert_eq!(
        signed.tx().recover_fee_payer(sender).unwrap(),
        dev_key(9).address(),
        "default sponsor is the last dev account"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_sign_raw_transaction_rejects_invalid_requests() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let chain_id = provider.get_chain_id().await.unwrap();
    let gas_price = provider.get_gas_price().await.unwrap();
    let recipient = Address::random();

    // The sponsor must not equal the transaction sender (the default sponsor is account 9).
    let from_sponsor =
        sponsorship_requested_transfer(chain_id, gas_price, 9, recipient, U256::ONE, None, 0).await;
    let err = provider
        .raw_request::<_, Bytes>(
            "eth_signRawTransaction".into(),
            (fee_payer_service_encoded(&from_sponsor),),
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("must not equal the transaction sender"),
        "unexpected error: {err}"
    );

    // Transactions that already carry a real fee payer signature are rejected.
    let mut sponsored =
        sponsorship_requested_transfer(chain_id, gas_price, 0, recipient, U256::ONE, None, 0).await;
    let (mut tx, signature, _) = sponsored.into_parts();
    let sender = dev_key(0).address();
    tx.fee_payer_signature =
        Some(dev_key(2).sign_hash(&tx.fee_payer_signature_hash(sender)).await.unwrap());
    sponsored = tx.into_signed(signature);
    let err = provider
        .raw_request::<_, Bytes>(
            "eth_signRawTransaction".into(),
            (Bytes::from(TempoTxEnvelope::AA(sponsored).encoded_2718()),),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("already fee-payer signed"), "unexpected error: {err}");

    // Transactions signed without the sponsorship placeholder are rejected: the sender signature
    // commits to whether a fee payer is present, so sponsoring them would invalidate it.
    let unsponsored =
        sponsorship_requested_transfer(chain_id, gas_price, 0, recipient, U256::ONE, None, 0).await;
    let (mut tx, signature, _) = unsponsored.into_parts();
    tx.fee_payer_signature = None;
    let unsponsored = tx.into_signed(signature);
    let err = provider
        .raw_request::<_, Bytes>(
            "eth_signRawTransaction".into(),
            (Bytes::from(TempoTxEnvelope::AA(unsponsored).encoded_2718()),),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("does not request sponsorship"), "unexpected error: {err}");

    // Non-Tempo transactions cannot be fee-payer signed.
    let eip1559 = TxEip1559 {
        chain_id,
        nonce: 0,
        gas_limit: 21_000,
        max_fee_per_gas: gas_price * 2,
        max_priority_fee_per_gas: gas_price / 10,
        to: TxKind::Call(recipient),
        ..Default::default()
    };
    let signature = dev_key(0).sign_hash(&eip1559.signature_hash()).await.unwrap();
    let raw = FoundryTxEnvelope::Eip1559(eip1559.into_signed(signature)).encoded_2718();
    let err = provider
        .raw_request::<_, Bytes>("eth_signRawTransaction".into(), (Bytes::from(raw),))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("only Tempo (0x76) transactions"), "unexpected error: {err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_sign_raw_transaction_unsupported_without_tempo() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let err = provider
        .raw_request::<_, Bytes>("eth_signRawTransaction".into(), (Bytes::from_static(&[0x76]),))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Not implemented"), "unexpected error: {err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_call_executes_all_calls() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();
    let recipient = Address::random();
    let token = IERC20::new(PATH_USD, &provider);
    let balance = token.balanceOf(from).call().await.unwrap();

    provider
        .raw_request::<_, Bytes>(
            "eth_call".into(),
            (tempo_call_request(from, [tempo_transfer(recipient, U256::ONE)]),),
        )
        .await
        .unwrap();

    let err = provider
        .raw_request::<_, Bytes>(
            "eth_call".into(),
            (tempo_call_request(
                from,
                [tempo_transfer(recipient, balance), tempo_transfer(recipient, U256::ONE)],
            ),),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("revert"), "unexpected error: {err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_fields_do_not_change_ethereum_call_classification() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();

    provider
        .raw_request::<_, Bytes>(
            "eth_call".into(),
            (serde_json::json!({
                "from": from,
                "to": Address::random(),
                "calls": [],
            }),),
        )
        .await
        .unwrap();

    let error = provider
        .raw_request::<_, Bytes>(
            "eth_call".into(),
            (serde_json::json!({
                "from": from,
                "to": Address::random(),
                "type": "0x76",
            }),),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("tempo transaction received"), "unexpected error: {error}");

    let request = serde_json::json!({
        "from": from,
        "type": "0x76",
        "gas": "0x1e8480",
        "calls": [{
            "to": Address::random(),
            "value": "0x0",
            "input": "0x",
        }],
    });
    for (method, params) in [
        ("eth_signTransaction", serde_json::json!([request.clone()])),
        ("eth_fillTransaction", serde_json::json!([request])),
    ] {
        let error =
            provider.raw_request::<_, serde_json::Value>(method.into(), params).await.unwrap_err();
        assert!(
            error.to_string().contains("tempo transaction received"),
            "unexpected {method} error: {error}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_fill_preserves_serialized_non_aa_transaction_type() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();
    let request = TempoTransactionRequest {
        inner: TransactionRequest::default()
            .from(from)
            .to(Address::random())
            .with_gas_limit(21_000)
            .with_max_fee_per_gas(1_000_000_000)
            .with_max_priority_fee_per_gas(1_000_000),
        ..Default::default()
    };
    let request = serde_json::to_value(request).unwrap();
    assert!(request["feeToken"].is_null());
    assert_eq!(request["calls"], serde_json::json!([]));

    let filled = provider
        .raw_request::<_, serde_json::Value>("eth_fillTransaction".into(), (request,))
        .await
        .unwrap();

    assert_eq!(filled["tx"]["type"], "0x2");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_rpc_rejects_malformed_extension_fields() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();
    let malformed_fields = [
        (
            "calls",
            serde_json::json!("not-an-array"),
            r#"invalid type: string "not-an-array", expected a sequence"#,
        ),
        (
            "nonceKey",
            serde_json::json!("not-a-quantity"),
            r#"invalid value: string "not-a-quantity", expected a 32 byte hex string"#,
        ),
        (
            "validBefore",
            serde_json::json!("not-a-quantity"),
            r#"invalid value: string "not-a-quantity", expected a 8 byte hex string"#,
        ),
        (
            "validAfter",
            serde_json::json!(-1),
            "invalid type: integer `-1`, expected a 8 byte hex string",
        ),
        (
            "feePayerSignature",
            serde_json::json!("not-a-signature"),
            r#"invalid type: string "not-a-signature", expected struct HumanReadableRepr"#,
        ),
    ];

    for (field, value, expected) in malformed_fields {
        let mut request = serde_json::json!({
            "from": from,
            "type": "0x76",
            "gas": "0x1e8480",
            "calls": [{"to": Address::random(), "value": "0x0", "input": "0x"}],
        });
        request[field] = value;
        let error =
            provider.raw_request::<_, Bytes>("eth_call".into(), (request,)).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "server returned an error response: error code -32602: Invalid transaction request: {expected}"
            ),
            "{field}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_call_many_executes_calls() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();
    let recipient = Address::random();
    let token = IERC20::new(PATH_USD, &provider);
    let balance = token.balanceOf(from).call().await.unwrap();
    let request = tempo_call_request(
        from,
        [tempo_transfer(recipient, balance), tempo_transfer(recipient, U256::ONE)],
    );

    let response = provider
        .raw_request::<_, serde_json::Value>(
            "eth_callMany".into(),
            (serde_json::json!([{"transactions": [request]}]),),
        )
        .await
        .unwrap();

    assert!(response[0][0]["error"].as_str().is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_call_many_distinguishes_expiring_nonce_transactions() {
    for hardfork in [TempoHardfork::T1, TempoHardfork::T1B] {
        let (_api, handle) = spawn(
            NodeConfig::test_tempo()
                .with_hardfork(Some(hardfork.into()))
                .with_genesis_timestamp(Some(1u64)),
        )
        .await;
        let provider = handle.http_provider();
        let from = handle.dev_accounts().next().unwrap();
        let request = |target| {
            serde_json::json!({
                "from": from,
                "type": "0x76",
                "nonceKey": U256::MAX,
                "gas": "0x1e8480",
                "validBefore": 25,
                "calls": [{"to": target, "value": "0x0", "input": "0x"}],
            })
        };

        let response = provider
            .raw_request::<_, serde_json::Value>(
                "eth_callMany".into(),
                (serde_json::json!([{
                    "transactions": [request(Address::random()), request(Address::random())],
                }]),),
            )
            .await
            .unwrap();

        assert!(response[0][0]["error"].is_null(), "{hardfork:?}: {response}");
        assert!(response[0][1]["error"].is_null(), "{hardfork:?}: {response}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_trace_call_many_executes_calls() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();
    let recipient = Address::random();
    let token = IERC20::new(PATH_USD, &provider);
    let balance = token.balanceOf(from).call().await.unwrap();
    let request = tempo_call_request(
        from,
        [tempo_transfer(recipient, balance), tempo_transfer(recipient, U256::ONE)],
    );

    let response = provider
        .raw_request::<_, serde_json::Value>(
            "trace_callMany".into(),
            (serde_json::json!([[request, ["trace"]]]), "latest"),
        )
        .await
        .unwrap();

    assert!(
        response[0]["trace"]
            .as_array()
            .is_some_and(|traces| traces.iter().any(|trace| !trace["error"].is_null()))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_trace_call_many_distinguishes_expiring_nonce_transactions() {
    for hardfork in [TempoHardfork::T1, TempoHardfork::T1B] {
        let (_api, handle) = spawn(
            NodeConfig::test_tempo()
                .with_hardfork(Some(hardfork.into()))
                .with_genesis_timestamp(Some(1u64)),
        )
        .await;
        let provider = handle.http_provider();
        let from = handle.dev_accounts().next().unwrap();
        let request = |target| {
            serde_json::json!({
                "from": from,
                "type": "0x76",
                "nonceKey": U256::MAX,
                "gas": "0x1e8480",
                "validBefore": 25,
                "calls": [{"to": target, "value": "0x0", "input": "0x"}],
            })
        };

        let response = provider
            .raw_request::<_, serde_json::Value>(
                "trace_callMany".into(),
                (
                    serde_json::json!([
                        [request(Address::random()), ["trace"]],
                        [request(Address::random()), ["trace"]],
                    ]),
                    "latest",
                ),
            )
            .await
            .unwrap();

        let results = response.as_array().unwrap();
        assert_eq!(results.len(), 2, "{hardfork:?}: {response}");
        for result in results {
            let traces = result["trace"].as_array().unwrap();
            assert!(!traces.is_empty(), "{hardfork:?}: {response}");
            assert!(
                traces.iter().all(|trace| trace["error"].is_null()),
                "{hardfork:?}: {response}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_call_supports_top_level_create() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();

    let output = provider
        .raw_request::<_, Bytes>(
            "eth_call".into(),
            (serde_json::json!({
                "from": from,
                "type": "0x76",
                "gas": "0xf4240",
                "data": "0x602a5f526001601ff3",
            }),),
        )
        .await
        .unwrap();

    assert_eq!(output, Bytes::from_static(&[0x2a]));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_simulate_executes_and_returns_the_same_batch() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();
    let recipient = Address::random();
    let calls = [tempo_transfer(recipient, U256::ONE), tempo_transfer(recipient, U256::from(2))];
    let payload = serde_json::json!({
        "blockStateCalls": [{
            "calls": [tempo_call_request(from, calls.clone())],
        }],
        "returnFullTransactions": true,
    });

    let response = provider
        .raw_request::<_, serde_json::Value>("eth_simulateV1".into(), (payload,))
        .await
        .unwrap();
    assert_eq!(response[0]["calls"][0]["status"], "0x1");
    assert_eq!(response[0]["calls"][0]["logs"].as_array().unwrap().len(), 2);
    assert_eq!(response[0]["transactions"][0]["type"], "0x76");
    assert_eq!(response[0]["transactions"][0]["calls"], serde_json::to_value(calls).unwrap());

    let transaction: AASigned =
        serde_json::from_value(response[0]["transactions"][0].clone()).unwrap();
    let transaction_hash = *transaction.hash();
    assert_eq!(response[0]["transactions"][0]["hash"], serde_json::json!(transaction_hash));
    assert!(
        response[0]["calls"][0]["logs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|log| { log["transactionHash"] == serde_json::json!(transaction_hash) })
    );

    let transactions_root = calculate_transaction_root(&[FoundryTxEnvelope::Tempo(transaction)]);
    assert_eq!(response[0]["transactionsRoot"], serde_json::json!(transactions_root));

    let cumulative_gas_used = u64::from_str_radix(
        response[0]["calls"][0]["gasUsed"].as_str().unwrap().trim_start_matches("0x"),
        16,
    )
    .unwrap();
    let logs = serde_json::from_value::<Vec<alloy_rpc_types::Log>>(
        response[0]["calls"][0]["logs"].clone(),
    )
    .unwrap()
    .into_iter()
    .map(|log| log.inner)
    .collect();
    let receipt = FoundryReceiptEnvelope::Tempo(
        Receipt { status: Eip658Value::Eip658(true), cumulative_gas_used, logs }.with_bloom(),
    );
    assert_eq!(response[0]["receiptsRoot"], serde_json::json!(calculate_receipt_root(&[receipt])));
}

/// `tempo_simulateV1` adds the metadata of each deployed TIP-20 token a simulation calls, pays fees
/// with, or moves through a contract, like a Tempo node.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_simulate_v1_reports_token_metadata() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let mut accounts = handle.dev_accounts();
    let (from, ousd_payer) = (accounts.next().unwrap(), accounts.next().unwrap());
    api.anvil_deal_tip20(ousd_payer, OUSD_ADDRESS, U256::from(10u64.pow(12))).await.unwrap();
    // Forwards its calldata to PathUSD and reverts if that call fails.
    let forwarder = Address::random();
    let forwarder_code = [
        &bytes!("365f5f375f5f365f5f73")[..],
        PATH_USD.as_slice(),
        &bytes!("5af115602557005b5f5ffd"),
    ]
    .concat();
    let balance_of = IERC20::balanceOfCall { account: from }.abi_encode();
    let transfer = IERC20::transferCall { to: Address::random(), amount: U256::ZERO }.abi_encode();
    let undeployed_tip20 = address!("0x20C000000000000000000000ffffffffffffffff");
    let payload = serde_json::json!({
        "blockStateCalls": [{
            "stateOverrides": { (forwarder.to_string()): { "code": Bytes::from(forwarder_code) } },
            "calls": [
                { "from": from, "to": THETA_USD, "input": Bytes::from(balance_of.clone()) },
                tempo_call_request(from, [Call {
                    to: TxKind::Call(BETA_USD),
                    value: U256::ZERO,
                    input: balance_of.into(),
                }]),
                { "from": ousd_payer, "to": Address::random(), "feeToken": OUSD_ADDRESS },
                // The PathUSD transfer is only visible through its `Transfer` log.
                { "from": from, "to": forwarder, "input": Bytes::from(transfer) },
                { "from": from, "to": undeployed_tip20 },
            ],
        }],
    });

    let response = provider
        .raw_request::<_, serde_json::Value>("tempo_simulateV1".into(), (payload,))
        .await
        .unwrap();

    // Tempo clients decode the blocks with Tempo's header.
    let blocks = serde_json::from_value::<
        Vec<SimulatedBlock<<TempoNetwork as Network>::BlockResponse>>,
    >(response["blocks"].clone())
    .unwrap();
    let parent = provider
        .raw_request::<_, <TempoNetwork as Network>::BlockResponse>(
            "eth_getBlockByNumber".into(),
            ("latest", false),
        )
        .await
        .unwrap()
        .header;
    let header = &blocks[0].inner.header;
    assert_eq!(header.parent_hash(), parent.hash);
    assert_eq!(header.hash, header.inner.inner.hash_slow());
    assert_eq!(header.inner.general_gas_limit, parent.inner.general_gas_limit);
    assert_eq!(header.inner.shared_gas_limit, parent.inner.shared_gas_limit);
    assert_eq!(header.timestamp_millis, header.inner.timestamp_millis());
    let calls = response["blocks"][0]["calls"].as_array().unwrap();
    assert!(calls[..4].iter().all(|call| call["status"] == "0x1"), "{calls:#?}");
    assert_eq!(calls[3]["logs"][0]["address"], serde_json::json!(PATH_USD));
    let metadata = serde_json::from_value::<BTreeMap<Address, serde_json::Value>>(
        response["tokenMetadata"].clone(),
    )
    .unwrap();
    let usd = |name: &str, symbol: &str| serde_json::json!({ "name": name, "symbol": symbol, "currency": "USD" });
    assert_eq!(
        metadata,
        BTreeMap::from([
            (PATH_USD, usd("PathUSD", "PathUSD")),
            (BETA_USD, usd("BetaUSD", "BetaUSD")),
            (THETA_USD, usd("ThetaUSD", "ThetaUSD")),
            (OUSD_ADDRESS, usd("OpenUSD", "OUSD")),
        ])
    );
}

/// `tempo_simulateV1` reads token metadata at the simulation's base block, so a token created
/// after that block or only by a state override has none, like on a Tempo node.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_simulate_v1_reads_metadata_at_base_block() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let from = handle.dev_accounts().next().unwrap();
    api.mine_one().await.unwrap();
    create_test_usd(&api, from).await;
    // Code deployed by an override does not count: metadata comes from the base state.
    let payload = serde_json::json!({
        "blockStateCalls": [{
            "stateOverrides": { (TEST_USD.to_string()): { "code": "0x00" } },
            "calls": [{ "from": from, "to": TEST_USD }],
        }],
    });

    let metadata = |block: BlockId| {
        let provider = handle.http_provider();
        let payload = payload.clone();
        async move {
            provider
                .raw_request::<_, serde_json::Value>("tempo_simulateV1".into(), (payload, block))
                .await
                .unwrap()["tokenMetadata"]
                .clone()
        }
    };

    assert_eq!(metadata(BlockId::number(0)).await, serde_json::json!({}));
    assert_eq!(metadata(BlockId::latest()).await, test_usd_metadata());
}

/// A fork simulating a block that predates it forwards `tempo_simulateV1`, so the upstream
/// resolves metadata at that block.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_simulate_v1_fork_forwards_pre_fork_blocks() {
    let (source_api, source_handle) = spawn(NodeConfig::test_tempo()).await;
    let from = source_handle.dev_accounts().next().unwrap();
    source_api.mine_one().await.unwrap();
    create_test_usd(&source_api, from).await;
    source_api.mine_one().await.unwrap();
    let (_api, handle) =
        spawn(NodeConfig::test_tempo().with_eth_rpc_url(Some(source_handle.http_endpoint()))).await;
    let payload =
        serde_json::json!({ "blockStateCalls": [{ "calls": [{ "from": from, "to": TEST_USD }] }] });

    let simulate = |block: BlockId| {
        let provider = handle.http_provider();
        let payload = payload.clone();
        async move {
            provider
                .raw_request::<_, serde_json::Value>("tempo_simulateV1".into(), (payload, block))
                .await
                .unwrap()
        }
    };

    let before_token = simulate(BlockId::number(0)).await;
    assert_eq!(before_token["tokenMetadata"], serde_json::json!({}));
    assert_eq!(before_token["blocks"][0]["number"], "0x1");
    serde_json::from_value::<Vec<SimulatedBlock<<TempoNetwork as Network>::BlockResponse>>>(
        before_token["blocks"].clone(),
    )
    .unwrap();
    assert_eq!(simulate(BlockId::number(1)).await["tokenMetadata"], test_usd_metadata());
    assert_eq!(simulate(BlockId::latest()).await["tokenMetadata"], test_usd_metadata());
}

/// A TIP-20 token outside Tempo's genesis, created by [`create_test_usd`].
const TEST_USD: Address = address!("0x20c000000000000000000000c0ffeec0ffeec0ff");

async fn create_test_usd(api: &EthApi<FoundryNetwork>, admin: Address) {
    api.anvil_tempo_create_token(TempoCreateTokenRequest {
        address: TEST_USD,
        name: "Test USD".into(),
        symbol: "TUSD".into(),
        currency: "USD".into(),
        quote_token: PATH_USD,
        admin,
        mint: vec![],
    })
    .await
    .unwrap();
}

fn test_usd_metadata() -> serde_json::Value {
    serde_json::json!({
        (format!("{TEST_USD:#x}")): { "name": "Test USD", "symbol": "TUSD", "currency": "USD" },
    })
}

/// `tempo_simulateV1` is unavailable outside Tempo mode.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_simulate_v1_rejects_non_tempo() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let payload = serde_json::json!({ "blockStateCalls": [{ "calls": [{}] }] });

    let error = handle
        .http_provider()
        .raw_request::<_, serde_json::Value>("tempo_simulateV1".into(), (payload,))
        .await
        .unwrap_err();

    assert_eq!(
        serde_json::to_value(error.as_error_resp().unwrap()).unwrap(),
        serde_json::json!({ "code": -32603, "message": "Not implemented", "data": null }),
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_simulate_reverted_batch_discards_logs() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();
    let recipient = Address::random();
    let balance = IERC20::new(PATH_USD, &provider).balanceOf(from).call().await.unwrap();
    let reverted = tempo_call_request(
        from,
        [tempo_transfer(recipient, balance), tempo_transfer(recipient, U256::ONE)],
    );
    let succeeds = tempo_call_request(from, [tempo_transfer(recipient, U256::ONE)]);
    let payload = serde_json::json!({
        "blockStateCalls": [{"calls": [reverted, succeeds]}],
    });

    let response = provider
        .raw_request::<_, serde_json::Value>("eth_simulateV1".into(), (payload.clone(),))
        .await
        .unwrap();
    assert_eq!(response[0]["calls"][0]["status"], "0x0");
    assert_eq!(response[0]["calls"][0]["logs"], serde_json::json!([]));
    assert_eq!(response[0]["calls"][1]["status"], "0x1");
    assert_eq!(response[0]["calls"][1]["logs"][0]["logIndex"], "0x0");

    // A reverted call that pays fees keeps its fee transfer log, as its receipt does.
    let mut payload = payload;
    let max_fee = U256::from(provider.get_gas_price().await.unwrap() * 2);
    for call in payload["blockStateCalls"][0]["calls"].as_array_mut().unwrap() {
        call["maxFeePerGas"] = serde_json::json!(max_fee);
    }
    payload["validation"] = serde_json::json!(true);
    let response = provider
        .raw_request::<_, serde_json::Value>("eth_simulateV1".into(), (payload,))
        .await
        .unwrap();
    let calls = response[0]["calls"].as_array().unwrap();
    assert_eq!(calls[0]["status"], "0x0");
    assert_eq!(calls[1]["status"], "0x1");
    let logs = calls
        .iter()
        .flat_map(|call| call["logs"].as_array().unwrap())
        .map(|log| (log["transactionIndex"].clone(), log["logIndex"].clone()))
        .collect::<Vec<_>>();
    assert_eq!(
        logs,
        [
            (serde_json::json!("0x0"), serde_json::json!("0x0")),
            (serde_json::json!("0x1"), serde_json::json!("0x1")),
            (serde_json::json!("0x1"), serde_json::json!("0x2")),
        ]
    );
    assert_eq!(
        calls[0]["logs"][0]["topics"][2],
        serde_json::json!(TIP_FEE_MANAGER_ADDRESS.into_word())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_simulate_uses_default_response_signature_for_key_type_hints() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();

    for key_type in ["p256", "webAuthn"] {
        let payload = serde_json::json!({
            "blockStateCalls": [{
                "calls": [{
                    "from": from,
                    "type": "0x76",
                    "gas": "0x1e8480",
                    "keyType": key_type,
                    "calls": [{"to": Address::random(), "value": "0x0", "input": "0x"}],
                }],
            }],
            "returnFullTransactions": true,
        });
        let response = provider
            .raw_request::<_, serde_json::Value>("eth_simulateV1".into(), (payload,))
            .await
            .unwrap();
        let transaction: AASigned =
            serde_json::from_value(response[0]["transactions"][0].clone()).unwrap();
        assert_eq!(transaction.signature(), &TempoSignature::default());
        assert_eq!(
            response[0]["transactionsRoot"],
            serde_json::json!(calculate_transaction_root(&[FoundryTxEnvelope::Tempo(transaction)]))
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_simulate_preserves_sponsor_when_capping_execution_gas() {
    let (_api, handle) = spawn(NodeConfig::test_tempo().with_gas_limit(Some(100_000_000))).await;
    let provider = handle.http_provider();
    let accounts: Vec<_> = handle.dev_accounts().collect();
    let gas_limit = 50_000_000;
    let sponsored = sponsored_tempo_request(
        accounts[0],
        provider.get_chain_id().await.unwrap(),
        provider.get_gas_price().await.unwrap(),
        gas_limit,
        vec![Call { to: TxKind::Call(Address::random()), value: U256::ZERO, input: Bytes::new() }],
    )
    .await;
    let payload = serde_json::json!({
        "blockStateCalls": [{
            "calls": [
                tempo_call_request(accounts[2], [tempo_transfer(Address::random(), U256::ONE)]),
                sponsored,
            ],
        }],
        "returnFullTransactions": true,
    });

    let response = provider
        .raw_request::<_, serde_json::Value>("eth_simulateV1".into(), (payload,))
        .await
        .unwrap();
    assert_eq!(response[0]["calls"][1]["status"], "0x1");
    let transaction: AASigned =
        serde_json::from_value(response[0]["transactions"][1].clone()).unwrap();

    assert_eq!(transaction.tx().gas_limit, gas_limit);
    assert_eq!(transaction.tx().recover_fee_payer(accounts[0]).unwrap(), accounts[1]);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_simulate_distinguishes_expiring_nonce_transactions() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();
    let recipient = Address::random();
    let valid_before =
        provider.get_block(BlockId::latest()).await.unwrap().unwrap().header.timestamp + 25;
    let request = |amount| {
        serde_json::json!({
            "from": from,
            "type": "0x76",
            "nonceKey": U256::MAX,
            "gas": "0x1e8480",
            "validBefore": valid_before,
            "calls": [tempo_transfer(recipient, U256::from(amount))],
        })
    };
    let payload = serde_json::json!({
        "blockStateCalls": [{"calls": [request(1), request(2)]}],
        "returnFullTransactions": true,
    });

    let response = provider
        .raw_request::<_, serde_json::Value>("eth_simulateV1".into(), (payload,))
        .await
        .unwrap();
    assert_eq!(response[0]["calls"][0]["status"], "0x1");
    assert_eq!(response[0]["calls"][1]["status"], "0x1");
    assert_ne!(response[0]["transactions"][0]["hash"], response[0]["transactions"][1]["hash"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_simulate_rejects_expiring_nonce_replay_with_different_fee_payer_signature() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();
    let target = Address::random();
    let chain_id = provider.get_chain_id().await.unwrap();
    let gas_price = provider.get_gas_price().await.unwrap();
    let valid_before =
        provider.get_block(BlockId::latest()).await.unwrap().unwrap().header.timestamp + 25;
    let calls = vec![Call { to: TxKind::Call(target), value: U256::ZERO, input: Bytes::new() }];
    let tempo_tx = TempoTransaction {
        chain_id,
        fee_token: Some(ALPHA_USD),
        max_priority_fee_per_gas: gas_price / 10,
        max_fee_per_gas: gas_price * 2,
        gas_limit: 2_000_000,
        calls: calls.clone(),
        access_list: Default::default(),
        nonce_key: U256::MAX,
        nonce: 0,
        fee_payer_signature: Some(Signature::new(U256::ZERO, U256::ZERO, false)),
        valid_before: NonZeroU64::new(valid_before),
        valid_after: None,
        key_authorization: None,
        tempo_authorization_list: vec![],
    };
    let fee_payer_hash = tempo_tx.fee_payer_signature_hash(from);
    let first_signature = dev_key(1).sign_hash(&fee_payer_hash).await.unwrap();
    let second_signature = dev_key(2).sign_hash(&fee_payer_hash).await.unwrap();
    let request = |fee_payer_signature| {
        serde_json::json!({
            "from": from,
            "type": "0x76",
            "chainId": chain_id,
            "nonceKey": U256::MAX,
            "nonce": "0x0",
            "gas": "0x1e8480",
            "maxFeePerGas": tempo_tx.max_fee_per_gas,
            "maxPriorityFeePerGas": tempo_tx.max_priority_fee_per_gas,
            "feeToken": ALPHA_USD,
            "validBefore": valid_before,
            "feePayerSignature": fee_payer_signature,
            "calls": calls,
        })
    };
    let payload = serde_json::json!({
        "blockStateCalls": [{
            "calls": [request(first_signature), request(second_signature)],
        }],
    });

    let error = provider
        .raw_request::<_, serde_json::Value>("eth_simulateV1".into(), (payload,))
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("expiring nonce transaction already included"),
        "unexpected error: {error}"
    );
}

mod configurable_account;

// ============================================================================
// T14 Configurable Accounts (TIP-1107, TIP-1111, TIP-1113)
// ============================================================================

/// Gas limit for configurable account transactions, which pay for the owner quorum and, on the
/// account's first transaction, for its registration.
const CONFIGURABLE_ACCOUNT_GAS: u64 = 5_000_000;

// Reference values from viem's Tempo configurable account code: `accounts/Config.ts` derives and
// commits configurations with `AccountConfig` from `ox/tempo` 0.14.63, the version viem 2.57.17
// pins. The fixture's owners are the secp256k1 keys `0x11..11` and `0x22..22`, each with weight
// one, its salt is `0x5a..5a`, and its threshold is two.
const VIEM_CA_ACCOUNT: Address = address!("0xca35691e6caba70cc9ac71a436d97c20f8313455");
const VIEM_CA_COMMITMENT_V0: B256 =
    b256!("0xe8dcac29bbf08814f137469ec65486e7ba3a64802fd8e6459f5d976eaa7d59f3");
/// The account extension that stores `VIEM_CA_COMMITMENT_V0`: a format tag, then the commitment.
const VIEM_CA_EXTENSION: Bytes =
    bytes!("00e8dcac29bbf08814f137469ec65486e7ba3a64802fd8e6459f5d976eaa7d59f3");
/// The commitment after `updateConfig` to threshold one over the keys `0x22..22` and `0x44..44`.
const VIEM_CA_COMMITMENT_V1: B256 =
    b256!("0x842aa9620d9c6703c9f0090711eaaf70008fcd2c28ecb9bbfa94c2571717718f");
/// The salt and commitment that `upgradeAccount` installs for the account of key `0x33..33`, with
/// threshold one over key `0x44..44`.
const VIEM_UPGRADE_SALT: B256 =
    b256!("0x6de5292500c3e47833fb0914f267172191775513b5aa2dee58955506b04a2477");
const VIEM_UPGRADE_COMMITMENT: B256 =
    b256!("0x0961dc1a91395cf4c3be7f43e94cf5b8e27cc94e883f7c7e1dc97e80ea957a8f");
/// The digests owners approve for the inner digest `0xab..ab` at configuration versions zero and
/// one of the fixture account.
const VIEM_CA_DIGEST_V0: B256 =
    b256!("0xcccee0fa20dc7b2b4f237eb9b602bd1c10380fc32337eeba222f270f5d821421");
const VIEM_CA_DIGEST_V1: B256 =
    b256!("0xaf6de5ac7d9ac8ff9f0d0c120a21bc6d3faf5707937c31ba8fafc6afde3ecc36");
/// The `0x05` signature in which both fixture owners approve the inner digest `0xab..ab`.
const VIEM_CA_SIGNATURE_V0: Bytes = bytes!(
    "05f8f194ca35691e6caba70cc9ac71a436d97c20f8313455f852a05a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a8002eed6941563915e194d8cfba1943570603f7606a311550801d69419e7e376e7c213b7e7e7e46cc70a5dd086daff2a01f886b8412643a5fc2750436644b331c3015fbc04c92cd32e71a8721b18f095559bb2f4f931a303884e089bb4b647afe7ab6f33b0964ae15ca3d2825ddb72e4afb26c63c51bb84185964d7a066d5facab3dc86e3ea724a77c3f6d1c93f283af7e2c459b19c0c55c4d119639dbef67a5c6685e2226ed69fe4ec953cc0f36ac35f543d7153efe04101c"
);

/// A configurable account and the owner keys these tests hold for it.
struct TestConfigurableAccount {
    address: Address,
    config: ConfigurableAccountConfig,
    keys: Vec<PrivateKeySigner>,
}

impl TestConfigurableAccount {
    /// The fixture account that the viem reference values describe.
    fn fixture() -> Self {
        let keys = vec![seeded_key(0x11), seeded_key(0x22)];
        let config = configurable_account_config(B256::repeat_byte(0x5a), 0, 2, &keys);
        Self { address: config.derive_account().unwrap(), config, keys }
    }

    /// The configuration that the primitive account `root` installs with `upgradeAccount`.
    fn upgraded(root: Address, keys: Vec<PrivateKeySigner>) -> Self {
        let salt = keccak256([CONFIGURABLE_ACCOUNT_UPGRADE_DOMAIN, root.as_slice()].concat());
        let config = configurable_account_config(salt, 1, 1, &keys);
        Self { address: root, config, keys }
    }

    /// The `upgradeAccount` call that commits this configuration for its address.
    fn upgrade_call(&self) -> Call {
        configurable_account_call(IConfigurableAccount::upgradeAccountCall {
            threshold: self.config.threshold,
            owners: abi_owners(&self.config),
        })
    }

    /// The `updateConfig` call that replaces the owners with `keys` at threshold one, and the
    /// account as it stands after that call, holding only `signers` of the new owners.
    fn update(&self, keys: &[PrivateKeySigner], signers: Vec<PrivateKeySigner>) -> (Call, Self) {
        let config =
            configurable_account_config(self.config.salt, self.config.version + 1, 1, keys);
        let call = configurable_account_call(IConfigurableAccount::updateConfigCall {
            current: IConfigurableAccount::ConfigurableAccountConfig {
                salt: self.config.salt,
                version: self.config.version,
                threshold: self.config.threshold,
                owners: abi_owners(&self.config),
            },
            threshold: config.threshold,
            owners: abi_owners(&config),
        });
        (call, Self { address: self.address, config, keys: signers })
    }

    /// Returns the approvals of every owner whose key this account holds over `inner`, signed
    /// for the current configuration version.
    async fn approve(&self, inner: B256) -> ConfigurableAccountSignature {
        let digest = configurable_account_digest(inner, self.address, self.config.version);
        let mut signatures = Vec::new();
        for owner in &self.config.owners {
            if let Some(key) = self.keys.iter().find(|key| key.address() == owner.owner) {
                signatures
                    .push(PrimitiveSignature::Secp256k1(key.sign_hash(&digest).await.unwrap()));
            }
        }
        ConfigurableAccountSignature::try_new(self.address, self.config.clone(), signatures)
            .unwrap()
    }

    async fn sign(&self, tx: &TempoTransaction) -> TempoSignature {
        TempoSignature::ConfigurableAccount(self.approve(tx.signature_hash()).await)
    }
}

fn seeded_key(byte: u8) -> PrivateKeySigner {
    PrivateKeySigner::from_bytes(&B256::repeat_byte(byte)).unwrap()
}

/// A configuration in which each key in `keys` is an owner of weight one.
fn configurable_account_config(
    salt: B256,
    version: u64,
    threshold: u8,
    keys: &[PrivateKeySigner],
) -> ConfigurableAccountConfig {
    let mut owners = keys
        .iter()
        .map(|key| ConfigurableAccountOwner { owner: key.address(), weight: 1 })
        .collect::<Vec<_>>();
    owners.sort_by_key(|owner| owner.owner);
    ConfigurableAccountConfig { salt, version, threshold, owners }
}

/// A no-op call for the Tempo transactions in these tests.
const fn noop() -> Call {
    Call { to: TxKind::Call(Address::repeat_byte(0x73)), value: U256::ZERO, input: Bytes::new() }
}

/// Funds `account` with AlphaUSD for its fees.
async fn deal(provider: &RetryProvider, account: Address) {
    provider
        .raw_request::<_, ()>(
            "anvil_dealTIP20".into(),
            (account, ALPHA_USD, U256::from(1_000_000_000_000u64)),
        )
        .await
        .unwrap();
}

fn configurable_account_call(call: impl SolCall) -> Call {
    Call {
        to: TxKind::Call(CONFIGURABLE_ACCOUNT_ADDRESS),
        value: U256::ZERO,
        input: call.abi_encode().into(),
    }
}

/// A protocol-lane Tempo transaction with `nonce` that pays its fees in AlphaUSD.
async fn configurable_account_tx(
    provider: &RetryProvider,
    nonce: u64,
    calls: Vec<Call>,
) -> TempoTransaction {
    let base_fee = provider.get_gas_price().await.unwrap();
    TempoTransaction {
        chain_id: provider.get_chain_id().await.unwrap(),
        fee_token: Some(ALPHA_USD),
        max_priority_fee_per_gas: base_fee / 10,
        max_fee_per_gas: base_fee * 2,
        gas_limit: CONFIGURABLE_ACCOUNT_GAS,
        calls,
        access_list: Default::default(),
        nonce_key: U256::ZERO,
        nonce,
        fee_payer_signature: None,
        valid_before: None,
        valid_after: None,
        key_authorization: None,
        tempo_authorization_list: vec![],
    }
}

/// Sends `tx` signed with `signature` and returns its receipt, or the error the RPC rejected it
/// with.
async fn send_signed_tempo_tx(
    provider: &RetryProvider,
    tx: TempoTransaction,
    signature: TempoSignature,
) -> Result<alloy_network::AnyTransactionReceipt, String> {
    let encoded = TempoTxEnvelope::AA(tx.into_signed(signature)).encoded_2718();
    let pending = provider.send_raw_transaction(&encoded).await.map_err(|err| err.to_string())?;
    Ok(pending.get_receipt().await.unwrap())
}

async fn config_commitment(provider: &RetryProvider, account: Address) -> B256 {
    IConfigurableAccount::new(CONFIGURABLE_ACCOUNT_ADDRESS, provider)
        .getConfigCommitment(account)
        .call()
        .await
        .unwrap()
}

/// Returns the revert data of a Tempo `eth_call` of `call` from `from`.
async fn tempo_call_revert_data(provider: &RetryProvider, from: Address, call: Call) -> Bytes {
    let error = provider
        .raw_request::<_, Bytes>("eth_call".into(), (tempo_call_request(from, [call]),))
        .await
        .unwrap_err();
    error
        .as_error_resp()
        .and_then(|payload| payload.as_revert_data())
        .unwrap_or_else(|| panic!("expected a revert with data, got {error}"))
}

/// Foundry's configurable account derivation, commitments, approval digests and `0x05` encoding
/// match viem's.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_configurable_account_matches_viem_reference() {
    let account = TestConfigurableAccount::fixture();
    assert_eq!(account.address, VIEM_CA_ACCOUNT);
    assert_eq!(account.config.commitment().unwrap(), VIEM_CA_COMMITMENT_V0);
    assert_eq!(encode_config_commitment(VIEM_CA_COMMITMENT_V0), VIEM_CA_EXTENSION);

    let inner = B256::repeat_byte(0xab);
    assert_eq!(configurable_account_digest(inner, account.address, 0), VIEM_CA_DIGEST_V0);
    assert_eq!(configurable_account_digest(inner, account.address, 1), VIEM_CA_DIGEST_V1);
    let signature = TempoSignature::ConfigurableAccount(account.approve(inner).await);
    assert_eq!(signature.to_bytes(), VIEM_CA_SIGNATURE_V0);

    let (_, updated) = account.update(&[seeded_key(0x22), seeded_key(0x44)], vec![]);
    assert_eq!(updated.config.commitment().unwrap(), VIEM_CA_COMMITMENT_V1);

    let upgraded =
        TestConfigurableAccount::upgraded(seeded_key(0x33).address(), vec![seeded_key(0x44)]);
    assert_eq!(upgraded.config.salt, VIEM_UPGRADE_SALT);
    assert_eq!(upgraded.config.commitment().unwrap(), VIEM_UPGRADE_COMMITMENT);
}

/// A derived configurable account registers on its first `0x05` transaction and rotates its
/// owners with `updateConfig`, and a single-key account migrates in place with `upgradeAccount`.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_t14_configurable_account_lifecycle() {
    let (_api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T14.into()))).await;
    let provider = handle.http_provider();

    // Derivation needs no state: the account is unregistered and has no code until its first
    // transaction.
    let config = TestConfigurableAccount::fixture().config;
    let registry = IConfigurableAccount::new(CONFIGURABLE_ACCOUNT_ADDRESS, &provider);
    assert_eq!(
        registry
            .deriveAccount(config.salt, config.threshold, abi_owners(&config))
            .call()
            .await
            .unwrap(),
        VIEM_CA_ACCOUNT
    );
    assert_eq!(config_commitment(&provider, VIEM_CA_ACCOUNT).await, B256::ZERO);
    assert!(provider.get_code_at(VIEM_CA_ACCOUNT).await.unwrap().is_empty());

    // The first transaction carries the version-zero quorum and registers the account.
    let account = register_fixture_account(&provider).await;
    assert_eq!(provider.get_transaction_count(account.address).await.unwrap(), 1);

    // Registration installs the account shim, which answers ERC-1271 for the current owners.
    assert_eq!(provider.get_code_at(account.address).await.unwrap(), bytes!("ef"));
    let hash = B256::repeat_byte(0x5a);
    let is_valid_signature = IConfigurableAccountShim::isValidSignatureCall {
        hash,
        signature: TempoSignature::ConfigurableAccount(account.approve(hash).await).to_bytes(),
    };
    let magic = provider
        .call(
            WithOtherFields::new(TransactionRequest::default())
                .with_to(account.address)
                .with_input(is_valid_signature.abi_encode()),
        )
        .await
        .unwrap();
    assert_eq!(magic[..4], IConfigurableAccountShim::isValidSignatureCall::SELECTOR);

    // The version-zero quorum rotates to threshold one over keys `0x22..22` and `0x44..44`.
    let (update, rotated) =
        account.update(&[seeded_key(0x22), seeded_key(0x44)], vec![seeded_key(0x44)]);
    let tx = configurable_account_tx(&provider, 1, vec![update]).await;
    let signature = account.sign(&tx).await;
    let receipt = send_signed_tempo_tx(&provider, tx, signature).await.unwrap();
    assert!(receipt.status(), "updateConfig should succeed: {receipt:?}");
    assert_eq!(config_commitment(&provider, account.address).await, VIEM_CA_COMMITMENT_V1);
    let updated = receipt
        .inner
        .logs()
        .iter()
        .find_map(|log| {
            IConfigurableAccount::ConfigurableAccountConfigUpdated::decode_log(&log.inner).ok()
        })
        .expect("updateConfig should emit ConfigurableAccountConfigUpdated");
    assert_eq!(updated.address, CONFIGURABLE_ACCOUNT_ADDRESS);
    assert_eq!(updated.account, account.address);
    assert_eq!(updated.version, 1);
    assert_eq!(updated.threshold, 1);
    assert_eq!(updated.owners, abi_owners(&rotated.config));

    // The retired version-zero quorum no longer authorizes, and key `0x44..44` alone now does.
    let tx = configurable_account_tx(&provider, 2, vec![noop()]).await;
    let signature = account.sign(&tx).await;
    let error = send_signed_tempo_tx(&provider, tx.clone(), signature).await.unwrap_err();
    assert!(
        error.ends_with(&format!(
            "account configuration commitment mismatch: expected {VIEM_CA_COMMITMENT_V1}, actual \
             {VIEM_CA_COMMITMENT_V0}"
        )),
        "unexpected error: {error}"
    );
    let signature = rotated.sign(&tx).await;
    let receipt = send_signed_tempo_tx(&provider, tx, signature).await.unwrap();
    assert!(receipt.status(), "the rotated owner should authorize: {receipt:?}");

    // A single-key account migrates in place, keeping its address.
    let root = seeded_key(0x33);
    let upgraded = TestConfigurableAccount::upgraded(root.address(), vec![seeded_key(0x44)]);
    deal(&provider, root.address()).await;
    let tx = configurable_account_tx(&provider, 0, vec![upgraded.upgrade_call()]).await;
    let signature = root.sign_hash(&tx.signature_hash()).await.unwrap();
    let receipt = send_signed_tempo_tx(&provider, tx, signature.into()).await.unwrap();
    assert!(receipt.status(), "upgradeAccount should succeed: {receipt:?}");
    assert_eq!(config_commitment(&provider, root.address()).await, VIEM_UPGRADE_COMMITMENT);
    let event = receipt
        .inner
        .logs()
        .iter()
        .find_map(|log| IConfigurableAccount::AccountUpgraded::decode_log(&log.inner).ok())
        .expect("upgradeAccount should emit AccountUpgraded");
    assert_eq!(event.account, root.address());
    assert_eq!(event.commitment, VIEM_UPGRADE_COMMITMENT);
    assert_eq!(event.salt, VIEM_UPGRADE_SALT);

    // The root key is retired (TIP-1113), and the new owner signs for the same address.
    let tx = configurable_account_tx(&provider, 1, vec![noop()]).await;
    let signature = root.sign_hash(&tx.signature_hash()).await.unwrap();
    let error = send_signed_tempo_tx(&provider, tx.clone(), signature.into()).await.unwrap_err();
    assert!(
        error.ends_with(&format!(
            "root key of {} is retired and cannot act as the transaction sender",
            root.address()
        )),
        "unexpected error: {error}"
    );
    let signature = upgraded.sign(&tx).await;
    let receipt = send_signed_tempo_tx(&provider, tx, signature).await.unwrap();
    assert!(receipt.status(), "the upgraded account's owner should authorize: {receipt:?}");
    assert_eq!(receipt.from, root.address());
}

/// Registers the fixture configurable account on a T14 node with its first `0x05` transaction, and
/// asserts that the node reports its configuration commitment in the account extension.
async fn register_fixture_account(provider: &RetryProvider) -> TestConfigurableAccount {
    let account = TestConfigurableAccount::fixture();
    deal(provider, account.address).await;
    let tx = configurable_account_tx(provider, 0, vec![noop()]).await;
    let signature = account.sign(&tx).await;
    let receipt = send_signed_tempo_tx(provider, tx, signature).await.unwrap();
    assert!(receipt.status(), "registration should succeed: {receipt:?}");
    assert_eq!(receipt.from, account.address);
    assert_eq!(config_commitment(provider, account.address).await, VIEM_CA_COMMITMENT_V0);
    for method in ["eth_getAccount", "eth_getAccountInfo"] {
        assert_eq!(account_extension(provider, method, account.address).await, VIEM_CA_EXTENSION);
    }
    account
}

/// Returns the `extension` that `method` reports for `account`.
async fn account_extension(provider: &RetryProvider, method: &str, account: Address) -> Bytes {
    let info = provider
        .raw_request::<_, serde_json::Value>(method.to_string().into(), (account, "latest"))
        .await
        .unwrap();
    serde_json::from_value(info["extension"].clone()).unwrap_or_default()
}

/// Asserts that `provider`'s node holds the registered fixture `account` with its configuration
/// commitment, which the account extension stores, and that the account updates its configuration
/// and authorizes later `0x05` transactions with it.
async fn assert_registered_account_continues(
    provider: &RetryProvider,
    account: &TestConfigurableAccount,
) {
    assert_eq!(config_commitment(provider, account.address).await, VIEM_CA_COMMITMENT_V0);
    assert_eq!(
        account_extension(provider, "eth_getAccountInfo", account.address).await,
        VIEM_CA_EXTENSION
    );

    let (update, rotated) =
        account.update(&[seeded_key(0x22), seeded_key(0x44)], vec![seeded_key(0x44)]);
    let tx = configurable_account_tx(provider, 1, vec![update]).await;
    let signature = account.sign(&tx).await;
    let receipt = send_signed_tempo_tx(provider, tx, signature).await.unwrap();
    assert!(receipt.status(), "updateConfig should succeed: {receipt:?}");
    assert_eq!(config_commitment(provider, account.address).await, VIEM_CA_COMMITMENT_V1);

    let tx = configurable_account_tx(provider, 2, vec![noop()]).await;
    let signature = rotated.sign(&tx).await;
    let receipt = send_signed_tempo_tx(provider, tx, signature).await.unwrap();
    assert!(receipt.status(), "the rotated owner should authorize: {receipt:?}");
}

/// A fork of a T14 node reads the account extension, so a configurable account registered before
/// the fork block keeps its configuration commitment on the fork.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_t14_configurable_account_fork_keeps_config_commitment() {
    let t14 = || NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T14.into()));
    let (_source_api, source_handle) = spawn(t14()).await;
    let account = register_fixture_account(&source_handle.http_provider()).await;

    let (_api, handle) = spawn(t14().with_eth_rpc_url(Some(source_handle.http_endpoint()))).await;
    assert_registered_account_continues(&handle.http_provider(), &account).await;
}

/// State dumps keep the account extension, so a configurable account keeps its configuration
/// commitment after `anvil_dumpState` and `anvil_loadState`, at the latest block as well as in
/// preserved historical states.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_t14_configurable_account_dump_load_keeps_config_commitment() {
    let t14 = || NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T14.into()));
    let (source_api, source_handle) = spawn(t14()).await;
    let account = register_fixture_account(&source_handle.http_provider()).await;
    let registered = source_api.block_number().unwrap().to::<u64>();
    source_api.mine_one().await.unwrap();
    let state = source_api.anvil_dump_state(Some(true)).await.unwrap();

    let (api, handle) = spawn(t14()).await;
    assert!(api.anvil_load_state(state).await.unwrap());
    let provider = handle.http_provider();
    let commitment = IConfigurableAccount::new(CONFIGURABLE_ACCOUNT_ADDRESS, &provider)
        .getConfigCommitment(account.address)
        .block(BlockId::number(registered))
        .call()
        .await
        .unwrap();
    assert_eq!(commitment, VIEM_CA_COMMITMENT_V0);
    assert_registered_account_continues(&provider, &account).await;
}

/// From T14 a channel's voucher signer must not be a retired root key: `open` and a nonzero
/// `topUp` revert with `RootKeyRetired` for a configurable account and for an upgraded account,
/// while a zero `topUp` stays allowed.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_t14_channel_reserve_rejects_retired_voucher_signers() {
    let (_api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T14.into()))).await;
    let provider = handle.http_provider();
    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let (payer, payee) = (accounts[0], accounts[1]);
    let reserve = ITIP20ChannelReserve::new(TIP20_CHANNEL_RESERVE_ADDRESS, &provider);
    let account = TestConfigurableAccount::fixture();
    let root = seeded_key(0x33);
    let upgraded = TestConfigurableAccount::upgraded(root.address(), vec![seeded_key(0x44)]);
    let open = |signer: Address, salt: u8| Call {
        to: TxKind::Call(TIP20_CHANNEL_RESERVE_ADDRESS),
        value: U256::ZERO,
        input: reserve
            .open(payee, Address::ZERO, PATH_USD, U96::from(1_000), B256::repeat_byte(salt), signer)
            .calldata()
            .clone(),
    };

    // Before they retire, both signers can be named on new channels.
    let block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    let mut tx = configurable_account_tx(
        &provider,
        0,
        vec![open(account.address, 0x01), open(root.address(), 0x02)],
    )
    .await;
    tx.nonce_key = U256::MAX;
    tx.valid_before = NonZeroU64::new(block.header.timestamp + 25);
    let signature = dev_key(0).sign_hash(&tx.signature_hash()).await.unwrap();
    let receipt = send_signed_tempo_tx(&provider, tx, signature.into()).await.unwrap();
    assert!(receipt.status(), "opening channels should succeed: {receipt:?}");
    let descriptors = receipt
        .inner
        .logs()
        .iter()
        .filter_map(|log| ITIP20ChannelReserve::ChannelOpened::decode_log(&log.inner).ok())
        .map(|opened| ITIP20ChannelReserve::ChannelDescriptor {
            payer: opened.payer,
            payee: opened.payee,
            operator: opened.operator,
            token: opened.token,
            salt: opened.salt,
            authorizedSigner: opened.authorizedSigner,
            expiringNonceHash: opened.expiringNonceHash,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        descriptors.iter().map(|descriptor| descriptor.authorizedSigner).collect::<Vec<_>>(),
        [account.address, root.address()]
    );

    // Register the configurable account and upgrade the single-key account.
    register_fixture_account(&provider).await;
    deal(&provider, root.address()).await;
    let tx = configurable_account_tx(&provider, 0, vec![upgraded.upgrade_call()]).await;
    let signature = root.sign_hash(&tx.signature_hash()).await.unwrap();
    assert!(send_signed_tempo_tx(&provider, tx, signature.into()).await.unwrap().status());

    for (descriptor, signer) in descriptors.iter().zip([account.address, root.address()]) {
        let retired =
            Bytes::from(ITIP20ChannelReserve::RootKeyRetired { account: signer }.abi_encode());
        assert_eq!(tempo_call_revert_data(&provider, payer, open(signer, 0x03)).await, retired);

        let top_up = |amount: u64| Call {
            to: TxKind::Call(TIP20_CHANNEL_RESERVE_ADDRESS),
            value: U256::ZERO,
            input: reserve.topUp(descriptor.clone(), U96::from(amount)).calldata().clone(),
        };
        assert_eq!(tempo_call_revert_data(&provider, payer, top_up(1)).await, retired);
        provider
            .raw_request::<_, Bytes>("eth_call".into(), (tempo_call_request(payer, [top_up(0)]),))
            .await
            .unwrap();
    }

    // A retired account that opens a channel without an authorized signer is its own voucher
    // signer.
    let retired =
        Bytes::from(ITIP20ChannelReserve::RootKeyRetired { account: account.address }.abi_encode());
    assert_eq!(
        tempo_call_revert_data(&provider, account.address, open(Address::ZERO, 0x04)).await,
        retired
    );

    // A mined top-up reverts too and leaves the deposit unchanged.
    let channel_id = reserve
        .computeChannelId(
            descriptors[0].payer,
            descriptors[0].payee,
            descriptors[0].operator,
            descriptors[0].token,
            descriptors[0].salt,
            descriptors[0].authorizedSigner,
            descriptors[0].expiringNonceHash,
        )
        .call()
        .await
        .unwrap();
    let nonce = provider.get_transaction_count(payer).await.unwrap();
    let tx = configurable_account_tx(
        &provider,
        nonce,
        vec![Call {
            to: TxKind::Call(TIP20_CHANNEL_RESERVE_ADDRESS),
            value: U256::ZERO,
            input: reserve.topUp(descriptors[0].clone(), U96::from(1)).calldata().clone(),
        }],
    )
    .await;
    let signature = dev_key(0).sign_hash(&tx.signature_hash()).await.unwrap();
    let receipt = send_signed_tempo_tx(&provider, tx, signature.into()).await.unwrap();
    assert!(!receipt.status(), "a top-up for a retired signer should revert: {receipt:?}");
    assert_eq!(reserve.getChannelState(channel_id).call().await.unwrap().deposit, U96::from(1_000));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_simulate_applies_state_and_block_overrides() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();
    let target = Address::random();
    let nonce_key = U256::from(9);
    let nonce_slot = NonceManager::new().nonces[from][nonce_key].slot();
    let timestamp =
        provider.get_block(BlockId::latest()).await.unwrap().unwrap().header.timestamp + 100;
    let payload = serde_json::json!({
        "blockStateCalls": [{
            "blockOverrides": {"time": format!("{timestamp:#x}")},
            "stateOverrides": {
                (target.to_string()): {"code": "0x4260005260206000f3"},
                (NONCE_PRECOMPILE_ADDRESS.to_string()): {
                    "stateDiff": {(format!("{nonce_slot:#066x}")): format!("{:#066x}", U256::from(7))}
                }
            },
            "calls": [{
                "from": from,
                "type": "0x76",
                "nonceKey": nonce_key,
                "gas": "0x1e8480",
                "calls": [{"to": target, "value": "0x0", "input": "0x"}],
            }],
        }],
        "returnFullTransactions": true,
    });

    let response = provider
        .raw_request::<_, serde_json::Value>("eth_simulateV1".into(), (payload,))
        .await
        .unwrap();
    assert_eq!(response[0]["transactions"][0]["nonce"], "0x7");
    assert_eq!(
        U256::from_be_slice(
            &response[0]["calls"][0]["returnData"].as_str().unwrap().parse::<Bytes>().unwrap()
        ),
        U256::from(timestamp)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_simulate_increments_protocol_nonce_for_call_batches() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();
    let request = tempo_call_request(
        from,
        [Call { to: TxKind::Call(Address::random()), value: U256::ZERO, input: Bytes::new() }],
    );
    let payload = serde_json::json!({
        "blockStateCalls": [{
            "calls": [request.clone(), request],
        }],
        "returnFullTransactions": true,
    });

    let response = provider
        .raw_request::<_, serde_json::Value>("eth_simulateV1".into(), (payload,))
        .await
        .unwrap();
    let first: AASigned = serde_json::from_value(response[0]["transactions"][0].clone()).unwrap();
    let second: AASigned = serde_json::from_value(response[0]["transactions"][1].clone()).unwrap();
    assert_eq!(first.tx().nonce, 0);
    assert_eq!(second.tx().nonce, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_simulate_rejects_max_protocol_nonce() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();
    let create = Call { to: TxKind::Create, value: U256::ZERO, input: Bytes::new() };

    // Nonce key zero spends the protocol nonce even for a creation, which Tempo would otherwise
    // run as a no-op. 2D nonce lanes do not spend it.
    for (nonce_key, rejected) in [(U256::ZERO, true), (U256::ONE, false)] {
        let mut request = tempo_call_request(from, [create.clone()]);
        request["nonceKey"] = serde_json::json!(nonce_key);
        let payload = serde_json::json!({
            "blockStateCalls": [{
                "stateOverrides": {(from.to_string()): {"nonce": "0xffffffffffffffff"}},
                "calls": [request],
            }],
            "validation": false,
        });
        let response =
            provider.raw_request::<_, serde_json::Value>("eth_simulateV1".into(), (payload,)).await;
        if rejected {
            let error = response.unwrap_err();
            let error = error.as_error_resp().unwrap();
            assert_eq!(error.code, -32603, "{nonce_key}");
            assert_eq!(
                error.message,
                format!("nonce has max value: address {from}, nonce: {}", u64::MAX),
                "{nonce_key}"
            );
        } else {
            response.unwrap();
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_simulate_resolves_omitted_lane_nonces() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();
    let existing_nonce_key = U256::ONE;
    let existing_nonce = 3;
    let slot = NonceManager::new().nonces[from][existing_nonce_key].slot();
    let valid_before =
        provider.get_block(BlockId::latest()).await.unwrap().unwrap().header.timestamp + 25;
    api.anvil_set_storage_at(
        NONCE_PRECOMPILE_ADDRESS,
        slot,
        B256::from(U256::from(existing_nonce)),
    )
    .await
    .unwrap();
    let omitted_nonce_request = serde_json::json!({
        "from": from,
        "type": "0x76",
        "nonceKey": existing_nonce_key,
        "gas": "0x1e8480",
        "calls": [{"to": Address::random(), "value": "0x0", "input": "0x"}],
    });
    let filled = provider
        .raw_request::<_, serde_json::Value>(
            "eth_fillTransaction".into(),
            (omitted_nonce_request.clone(),),
        )
        .await
        .unwrap();
    assert_eq!(filled["tx"]["nonce"], "0x3");
    provider
        .raw_request::<_, Bytes>("eth_signTransaction".into(), (omitted_nonce_request.clone(),))
        .await
        .unwrap();
    let payload = serde_json::json!({
        "blockStateCalls": [{
            "calls": [
                {
                    "from": from,
                    "type": "0x76",
                    "nonceKey": "0x1",
                    "gas": "0x1e8480",
                    "calls": [{"to": Address::random(), "value": "0x0", "input": "0x"}],
                },
                {
                    "from": from,
                    "type": "0x76",
                    "nonceKey": "0x2",
                    "gas": "0x1e8480",
                    "calls": [{"to": Address::random(), "value": "0x0", "input": "0x"}],
                },
                {
                    "from": from,
                    "type": "0x76",
                    "nonceKey": U256::MAX,
                    "gas": "0x1e8480",
                    "validBefore": valid_before,
                    "calls": [{"to": Address::random(), "value": "0x0", "input": "0x"}],
                }
            ],
        }],
        "returnFullTransactions": true,
    });

    let response = provider
        .raw_request::<_, serde_json::Value>("eth_simulateV1".into(), (payload,))
        .await
        .unwrap();
    assert_eq!(response[0]["transactions"][0]["nonce"], "0x3");
    assert_eq!(response[0]["transactions"][1]["nonce"], "0x0");
    assert_eq!(response[0]["transactions"][2]["nonce"], "0x0");

    let tx_hash = provider
        .raw_request::<_, B256>("eth_sendTransaction".into(), (omitted_nonce_request,))
        .await
        .unwrap();
    assert_ne!(tx_hash, B256::ZERO);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_estimate_and_access_list_execute_all_calls() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();
    let recipient = Address::random();
    let token = IERC20::new(PATH_USD, &provider);
    let balance = token.balanceOf(from).call().await.unwrap();
    let cheap_estimate = provider
        .raw_request::<_, U256>(
            "eth_estimateGas".into(),
            (serde_json::json!({
                "from": from,
                "type": "0x76",
                "nonce": "0x1",
                "gas": "0x1e8480",
                "calls": [{"to": Address::random(), "value": "0x0", "input": "0x"}],
            }),),
        )
        .await
        .unwrap();
    assert!(cheap_estimate < U256::from(53_000), "unexpected estimate: {cheap_estimate}");

    let failing = tempo_call_request(
        from,
        [tempo_transfer(recipient, balance), tempo_transfer(recipient, U256::ONE)],
    );
    let err = provider
        .raw_request::<_, U256>("eth_estimateGas".into(), (failing.clone(),))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("revert"), "unexpected error: {err}");

    let access_list = provider
        .raw_request::<_, serde_json::Value>("eth_createAccessList".into(), (failing,))
        .await
        .unwrap();
    assert!(access_list["error"].as_str().is_some_and(|error| error.contains("revert")));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_estimate_gas_preserves_fee_payer_recovery_across_probes() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let accounts: Vec<_> = handle.dev_accounts().collect();
    let token = IERC20::new(PATH_USD, &provider);
    let request = sponsored_tempo_request(
        accounts[0],
        provider.get_chain_id().await.unwrap(),
        provider.get_gas_price().await.unwrap(),
        2_000_000,
        vec![Call {
            to: TxKind::Call(PATH_USD),
            value: U256::ZERO,
            input: token.transfer(accounts[2], U256::ONE).calldata().clone(),
        }],
    )
    .await;

    let gas = provider.raw_request::<_, U256>("eth_estimateGas".into(), (request,)).await.unwrap();

    assert!(gas < U256::from(2_000_000));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_estimate_gas_with_key_authorization_limits() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let account = handle.dev_accounts().next().unwrap();
    let recipient = Address::random();
    let signer = dev_key(0);
    let access_key = PrivateKeySigner::random();
    let chain_id = provider.get_chain_id().await.unwrap();

    let authorization =
        KeyAuthorization::unrestricted(chain_id, SignatureType::Secp256k1, access_key.address())
            .with_limits(vec![TokenLimit { token: PATH_USD, limit: U256::ONE, period: 0 }]);
    let signature = signer.sign_hash(&authorization.signature_hash()).await.unwrap();
    let authorization = authorization.into_signed(PrimitiveSignature::Secp256k1(signature));
    let request = serde_json::json!({
        "from": account,
        "type": "0x76",
        "feeToken": PATH_USD,
        "keyId": access_key.address(),
        "keyAuthorization": authorization,
        "calls": [tempo_transfer(recipient, U256::ZERO)],
    });

    let gas = provider
        .raw_request::<_, U256>("eth_estimateGas".into(), (request.clone(),))
        .await
        .unwrap();
    assert!(gas > U256::from(21_000));

    let mut over_limit = request;
    over_limit["calls"] = serde_json::json!([tempo_transfer(recipient, U256::from(2))]);
    let err =
        provider.raw_request::<_, U256>("eth_estimateGas".into(), (over_limit,)).await.unwrap_err();
    assert!(err.to_string().contains("execution reverted"), "unexpected error: {err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_estimate_gas_with_provisioned_key() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let account = handle.dev_accounts().next().unwrap();
    let recipient = Address::random();
    let access_key = PrivateKeySigner::random();
    let spending_limit = U256::from(1_000_000);
    let authorize = authorizeKeyCall {
        keyId: access_key.address(),
        signatureType: KeychainSignatureType::Secp256k1,
        config: KeyRestrictions {
            expiry: u64::MAX,
            enforceLimits: true,
            limits: vec![KeychainTokenLimit { token: PATH_USD, amount: spending_limit, period: 0 }],
            allowAnyCalls: true,
            allowedCalls: vec![],
        },
    };
    let authorization_request = serde_json::json!({
        "from": account,
        "type": "0x76",
        "gas": T5_PRECOMPILE_GAS,
        "feeToken": PATH_USD,
        "calls": [{
            "to": ACCOUNT_KEYCHAIN_ADDRESS,
            "value": "0x0",
            "input": Bytes::from(authorize.abi_encode()),
        }],
    });
    let tx_hash = provider
        .raw_request::<_, B256>("eth_sendTransaction".into(), (authorization_request,))
        .await
        .unwrap();
    api.mine_one().await.unwrap();
    let receipt = provider.get_transaction_receipt(tx_hash).await.unwrap().unwrap();
    assert!(receipt.status());

    let chain_id = provider.get_chain_id().await.unwrap();
    let base_fee = provider.get_gas_price().await.unwrap();
    let nonce = provider.get_transaction_count(account).await.unwrap();
    let transfer_amount = U256::ONE;
    let transfer = tempo_transfer(recipient, transfer_amount);
    let request = serde_json::json!({
        "from": account,
        "type": "0x76",
        "chainId": chain_id,
        "feeToken": PATH_USD,
        "maxPriorityFeePerGas": base_fee / 10,
        "maxFeePerGas": base_fee * 2,
        "nonce": nonce,
        "keyId": access_key.address(),
        "calls": [transfer],
    });
    let gas = provider
        .raw_request::<_, U256>("eth_estimateGas".into(), (request.clone(),))
        .await
        .unwrap();
    let gas_limit = gas.to::<u64>();

    let token = IERC20::new(PATH_USD, &provider);
    let recipient_balance = token.balanceOf(recipient).call().await.unwrap();
    let tempo_tx = TempoTransaction {
        chain_id,
        fee_token: Some(PATH_USD),
        max_priority_fee_per_gas: base_fee / 10,
        max_fee_per_gas: base_fee * 2,
        gas_limit,
        calls: vec![transfer],
        access_list: Default::default(),
        nonce_key: U256::ZERO,
        nonce,
        fee_payer_signature: None,
        valid_before: None,
        valid_after: None,
        key_authorization: None,
        tempo_authorization_list: vec![],
    };
    let signing_hash = KeychainSignature::signing_hash(tempo_tx.signature_hash(), account);
    let signature = access_key.sign_hash(&signing_hash).await.unwrap();
    let tempo_signature = TempoSignature::Keychain(KeychainSignature::new(
        account,
        PrimitiveSignature::Secp256k1(signature),
    ));
    let envelope = TempoTxEnvelope::AA(tempo_tx.into_signed(tempo_signature));
    let mut encoded = Vec::new();
    envelope.encode_2718(&mut encoded);

    let receipt =
        provider.send_raw_transaction(&encoded).await.unwrap().get_receipt().await.unwrap();
    assert!(receipt.status(), "transaction should succeed with estimated gas: {gas_limit}");
    assert!(
        receipt.gas_used() <= gas_limit,
        "gas used ({}) should not exceed estimate ({gas_limit})",
        receipt.gas_used()
    );
    assert_eq!(
        token.balanceOf(recipient).call().await.unwrap(),
        recipient_balance + transfer_amount
    );

    let mut over_limit = request;
    over_limit["nonce"] = serde_json::json!(nonce + 1);
    over_limit["calls"] =
        serde_json::json!([tempo_transfer(recipient, spending_limit + U256::ONE)]);
    let err =
        provider.raw_request::<_, U256>("eth_estimateGas".into(), (over_limit,)).await.unwrap_err();
    assert!(err.to_string().contains("execution reverted"), "unexpected error: {err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_create_access_list_accepts_sponsored_request_on_second_execution() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();
    let target = Address::random();
    let request = sponsored_tempo_request(
        from,
        provider.get_chain_id().await.unwrap(),
        provider.get_gas_price().await.unwrap(),
        2_000_000,
        vec![Call { to: TxKind::Call(target), value: U256::ZERO, input: Bytes::new() }],
    )
    .await;
    let state_override = serde_json::json!({
        (target.to_string()): {
            "code": "0x60005460005260206000f3",
        },
    });

    let result = provider
        .raw_request::<_, serde_json::Value>(
            "eth_createAccessList".into(),
            (request, serde_json::Value::Null, state_override),
        )
        .await
        .unwrap();

    assert!(result["error"].is_null(), "unexpected execution error: {result}");
    assert!(!result["accessList"].as_array().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_trace_call_executes_all_calls() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();
    let recipient = Address::random();
    let token = IERC20::new(PATH_USD, &provider);
    let balance = token.balanceOf(from).call().await.unwrap();
    let request = tempo_call_request(
        from,
        [tempo_transfer(recipient, balance), tempo_transfer(recipient, U256::ONE)],
    );

    let debug_trace = provider
        .raw_request::<_, serde_json::Value>(
            "debug_traceCall".into(),
            (request.clone(), "latest", serde_json::json!({})),
        )
        .await
        .unwrap();
    assert_eq!(debug_trace["failed"], true);

    let parity_trace = provider
        .raw_request::<_, serde_json::Value>("trace_call".into(), (request, ["trace"], "latest"))
        .await
        .unwrap();
    assert!(
        parity_trace["trace"]
            .as_array()
            .is_some_and(|traces| { traces.iter().any(|trace| !trace["error"].is_null()) })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_aa_transaction_with_2d_nonce() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let recipient = accounts[1];
    let signer = dev_key(0);

    let token = IERC20::new(PATH_USD, &provider);
    let chain_id = provider.get_chain_id().await.unwrap();
    let base_fee = provider.get_gas_price().await.unwrap();

    // Send two transactions with different nonce keys (can be parallelized)
    let nonce_keys = [U256::ONE, U256::from(2)];

    for (i, nonce_key) in nonce_keys.iter().enumerate() {
        let transfer_amount = U256::from(50_000 * (i + 1) as u64);
        let transfer_call = token.transfer(recipient, transfer_amount);
        let calldata: Bytes = transfer_call.calldata().clone();

        let tempo_tx = TempoTransaction {
            chain_id,
            fee_token: Some(ALPHA_USD),
            max_priority_fee_per_gas: base_fee / 10,
            max_fee_per_gas: base_fee * 2,
            gas_limit: TIP20_TRANSFER_GAS,
            calls: vec![Call { to: TxKind::Call(PATH_USD), value: U256::ZERO, input: calldata }],
            access_list: Default::default(),
            nonce_key: *nonce_key,
            nonce: 0,
            fee_payer_signature: None,
            valid_before: None,
            valid_after: None,
            key_authorization: None,
            tempo_authorization_list: vec![],
        };

        let sig_hash = tempo_tx.signature_hash();
        let signature = signer.sign_hash(&sig_hash).await.unwrap();
        let envelope = TempoTxEnvelope::AA(tempo_tx.into_signed(signature.into()));

        let mut encoded = Vec::new();
        envelope.encode_2718(&mut encoded);
        let tx_hash = provider.send_raw_transaction(&encoded).await.unwrap();
        let receipt = tx_hash.get_receipt().await.unwrap();

        assert!(receipt.status(), "Tempo AA transaction with nonce_key {nonce_key} should succeed");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_nonzero_lane_pending_tx_does_not_advance_scalar_nonce() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    api.anvil_set_auto_mine(false).await.unwrap();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let recipient = accounts[1];
    let signer = dev_key(0);
    let from = signer.address();

    let pending_nonce =
        provider.get_transaction_count(from).block_id(BlockId::pending()).await.unwrap();
    assert_eq!(pending_nonce, 0);

    let token = IERC20::new(PATH_USD, &provider);
    let transfer_call = token.transfer(recipient, U256::from(50_000));
    let calldata: Bytes = transfer_call.calldata().clone();

    let chain_id = provider.get_chain_id().await.unwrap();
    let base_fee = provider.get_gas_price().await.unwrap();

    let tempo_tx = TempoTransaction {
        chain_id,
        fee_token: Some(ALPHA_USD),
        max_priority_fee_per_gas: base_fee / 10,
        max_fee_per_gas: base_fee * 2,
        gas_limit: TIP20_TRANSFER_GAS,
        calls: vec![Call { to: TxKind::Call(PATH_USD), value: U256::ZERO, input: calldata }],
        access_list: Default::default(),
        nonce_key: U256::from(42),
        nonce: 7,
        fee_payer_signature: None,
        valid_before: None,
        valid_after: None,
        key_authorization: None,
        tempo_authorization_list: vec![],
    };

    let sig_hash = tempo_tx.signature_hash();
    let signature = signer.sign_hash(&sig_hash).await.unwrap();
    let envelope = TempoTxEnvelope::AA(tempo_tx.into_signed(signature.into()));

    let mut encoded = Vec::new();
    envelope.encode_2718(&mut encoded);
    let _ = provider.send_raw_transaction(&encoded).await.unwrap();

    let pending_nonce =
        provider.get_transaction_count(from).block_id(BlockId::pending()).await.unwrap();
    assert_eq!(pending_nonce, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_txpool_orders_same_nonce_lane() {
    let (api, handle) = spawn(
        NodeConfig::test_tempo()
            .with_no_mining(true)
            .with_transaction_order(TransactionOrder::Fifo),
    )
    .await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let recipient = accounts[1];
    let signer = dev_key(0);
    let token = IERC20::new(PATH_USD, &provider);
    let initial_balance = token.balanceOf(recipient).call().await.unwrap();
    let chain_id = provider.get_chain_id().await.unwrap();
    let base_fee = provider.get_gas_price().await.unwrap();
    let current_time =
        provider.get_block(BlockId::latest()).await.unwrap().unwrap().header.timestamp;
    let valid_after = current_time + 5;
    let nonce_key = U256::from(42);
    let mut tx_hashes = Vec::new();

    for (nonce, amount) in [(1, 60_000), (0, 50_000)] {
        let calldata: Bytes = token.transfer(recipient, U256::from(amount)).calldata().clone();
        let tempo_tx = TempoTransaction {
            chain_id,
            fee_token: Some(ALPHA_USD),
            max_priority_fee_per_gas: base_fee / 10,
            max_fee_per_gas: base_fee * 2,
            gas_limit: TIP20_TRANSFER_GAS,
            calls: vec![Call { to: TxKind::Call(PATH_USD), value: U256::ZERO, input: calldata }],
            nonce_key,
            nonce,
            valid_after: if nonce == 0 { NonZeroU64::new(valid_after) } else { None },
            ..Default::default()
        };
        let signature = signer.sign_hash(&tempo_tx.signature_hash()).await.unwrap();
        let signed_tx = tempo_tx.into_signed(signature.into());
        let mut encoded = Vec::new();
        TempoTxEnvelope::AA(signed_tx).encode_2718(&mut encoded);
        let pending = provider.send_raw_transaction(&encoded).await.unwrap();
        tx_hashes.push(*pending.tx_hash());

        let status = provider.txpool_status().await.unwrap();
        if nonce == 1 {
            assert_eq!((status.pending, status.queued), (0, 1));
        } else {
            assert_eq!((status.pending, status.queued), (2, 0));
        }
    }

    api.mine_one().await.unwrap();

    for hash in &tx_hashes {
        assert!(provider.get_transaction_receipt(*hash).await.unwrap().is_none());
    }
    assert_eq!(token.balanceOf(recipient).call().await.unwrap(), initial_balance);
    let status = provider.txpool_status().await.unwrap();
    assert_eq!((status.pending, status.queued), (2, 0));

    api.evm_set_next_block_timestamp(valid_after + 1).unwrap();
    api.mine_one().await.unwrap();

    let later = provider.get_transaction_receipt(tx_hashes[0]).await.unwrap().unwrap();
    let predecessor = provider.get_transaction_receipt(tx_hashes[1]).await.unwrap().unwrap();
    assert!(later.status());
    assert!(predecessor.status());
    assert_eq!(predecessor.transaction_index(), Some(0));
    assert_eq!(later.transaction_index(), Some(1));
    assert_eq!(
        token.balanceOf(recipient).call().await.unwrap(),
        initial_balance + U256::from(110_000)
    );
    let status = provider.txpool_status().await.unwrap();
    assert_eq!((status.pending, status.queued), (0, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_txpool_mines_successor_after_lane_nonce_fast_forward() {
    let (api, handle) = spawn(NodeConfig::test_tempo().with_no_mining(true)).await;
    let provider = handle.http_provider();
    let sender = dev_key(0);
    let recipient = handle.dev_accounts().nth(1).unwrap();
    let token = IERC20::new(PATH_USD, &provider);
    let initial_balance = token.balanceOf(recipient).call().await.unwrap();
    let chain_id = provider.get_chain_id().await.unwrap();
    let base_fee = provider.get_gas_price().await.unwrap();
    let nonce_key = U256::from(42);
    let mut hashes = Vec::new();

    for nonce in 0..=1 {
        let calldata = token.transfer(recipient, U256::from(50_000)).calldata().clone();
        let tx = TempoTransaction {
            chain_id,
            fee_token: Some(ALPHA_USD),
            max_priority_fee_per_gas: base_fee / 10,
            max_fee_per_gas: base_fee * 2,
            gas_limit: TIP20_TRANSFER_GAS + u64::from(nonce == 0),
            calls: vec![Call { to: TxKind::Call(PATH_USD), value: U256::ZERO, input: calldata }],
            nonce_key,
            nonce,
            ..Default::default()
        };
        let signature = sender.sign_hash(&tx.signature_hash()).await.unwrap();
        let signed = tx.into_signed(signature.into());
        let mut encoded = Vec::new();
        TempoTxEnvelope::AA(signed).encode_2718(&mut encoded);
        hashes.push(*provider.send_raw_transaction(&encoded).await.unwrap().tx_hash());
    }

    let slot = NonceManager::new().nonces[sender.address()][nonce_key].slot();
    api.anvil_set_storage_at(NONCE_PRECOMPILE_ADDRESS, slot, B256::with_last_byte(1))
        .await
        .unwrap();
    api.evm_set_block_gas_limit(U256::from(TIP20_TRANSFER_GAS)).unwrap();
    api.mine_one().await.unwrap();

    assert!(provider.get_transaction_receipt(hashes[0]).await.unwrap().is_none());
    let receipt = provider.get_transaction_receipt(hashes[1]).await.unwrap().unwrap();
    assert!(receipt.status());
    assert_eq!(
        token.balanceOf(recipient).call().await.unwrap(),
        initial_balance + U256::from(50_000)
    );
    let status = provider.txpool_status().await.unwrap();
    assert_eq!((status.pending, status.queued), (0, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_txpool_keeps_nonzero_nonce_lanes_separate() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    api.anvil_set_auto_mine(false).await.unwrap();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let recipient = accounts[1];
    let signer = dev_key(0);
    let from = signer.address();

    let token = IERC20::new(PATH_USD, &provider);
    let transfer_call = token.transfer(recipient, U256::from(50_000));
    let calldata: Bytes = transfer_call.calldata().clone();

    let chain_id = provider.get_chain_id().await.unwrap();
    let base_fee = provider.get_gas_price().await.unwrap();
    let nonce_keys = [U256::from(100), U256::from(101)];

    for nonce_key in nonce_keys {
        let tempo_tx = TempoTransaction {
            chain_id,
            fee_token: Some(ALPHA_USD),
            max_priority_fee_per_gas: base_fee / 10,
            max_fee_per_gas: base_fee * 2,
            gas_limit: TIP20_TRANSFER_GAS,
            calls: vec![Call {
                to: TxKind::Call(PATH_USD),
                value: U256::ZERO,
                input: calldata.clone(),
            }],
            nonce_key,
            ..Default::default()
        };

        let sig_hash = tempo_tx.signature_hash();
        let signature = signer.sign_hash(&sig_hash).await.unwrap();
        let envelope = TempoTxEnvelope::AA(tempo_tx.into_signed(signature.into()));

        let mut encoded = Vec::new();
        envelope.encode_2718(&mut encoded);
        let _ = provider.send_raw_transaction(&encoded).await.unwrap();
    }

    let inspect = provider.txpool_inspect().await.unwrap();
    let pending = inspect.pending.get(&from).unwrap();
    assert_eq!(pending.len(), 2);
    assert!(pending.contains_key("100:0"));
    assert!(pending.contains_key("101:0"));

    let content = provider.txpool_content().await.unwrap();
    let pending = content.pending.get(&from).unwrap();
    assert_eq!(pending.len(), 2);
    assert!(pending.contains_key("100:0"));
    assert!(pending.contains_key("101:0"));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_aa_transaction_with_valid_before() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let recipient = accounts[1];
    let signer = dev_key(0);

    let token = IERC20::new(PATH_USD, &provider);
    let chain_id = provider.get_chain_id().await.unwrap();
    let base_fee = provider.get_gas_price().await.unwrap();

    let block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    let current_time = block.header.timestamp;
    let valid_before = current_time + 30;

    let transfer_call = token.transfer(recipient, U256::from(75_000));
    let calldata: Bytes = transfer_call.calldata().clone();

    let tempo_tx = TempoTransaction {
        chain_id,
        fee_token: Some(ALPHA_USD),
        max_priority_fee_per_gas: base_fee / 10,
        max_fee_per_gas: base_fee * 2,
        gas_limit: TIP20_TRANSFER_GAS,
        calls: vec![Call { to: TxKind::Call(PATH_USD), value: U256::ZERO, input: calldata }],
        access_list: Default::default(),
        nonce_key: U256::from(3),
        nonce: 0,
        fee_payer_signature: None,
        valid_before: NonZeroU64::new(valid_before),
        valid_after: None,
        key_authorization: None,
        tempo_authorization_list: vec![],
    };

    let sig_hash = tempo_tx.signature_hash();
    let signature = signer.sign_hash(&sig_hash).await.unwrap();
    let envelope = TempoTxEnvelope::AA(tempo_tx.into_signed(signature.into()));

    let mut encoded = Vec::new();
    envelope.encode_2718(&mut encoded);
    let tx_hash = provider.send_raw_transaction(&encoded).await.unwrap();
    let receipt = tx_hash.get_receipt().await.unwrap();

    assert!(receipt.status(), "Tempo AA transaction with valid_before should succeed");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_aa_transaction_with_valid_after() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let recipient = accounts[1];
    let signer = dev_key(0);

    let token = IERC20::new(PATH_USD, &provider);
    let chain_id = provider.get_chain_id().await.unwrap();
    let base_fee = provider.get_gas_price().await.unwrap();

    let block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    let current_time = block.header.timestamp;
    let valid_after = current_time;
    let valid_before = current_time + 30;

    let transfer_call = token.transfer(recipient, U256::from(60_000));
    let calldata: Bytes = transfer_call.calldata().clone();

    let tempo_tx = TempoTransaction {
        chain_id,
        fee_token: Some(ALPHA_USD),
        max_priority_fee_per_gas: base_fee / 10,
        max_fee_per_gas: base_fee * 2,
        gas_limit: TIP20_TRANSFER_GAS,
        calls: vec![Call { to: TxKind::Call(PATH_USD), value: U256::ZERO, input: calldata }],
        access_list: Default::default(),
        nonce_key: U256::from(4),
        nonce: 0,
        fee_payer_signature: None,
        valid_before: NonZeroU64::new(valid_before),
        valid_after: NonZeroU64::new(valid_after),
        key_authorization: None,
        tempo_authorization_list: vec![],
    };

    let sig_hash = tempo_tx.signature_hash();
    let signature = signer.sign_hash(&sig_hash).await.unwrap();
    let envelope = TempoTxEnvelope::AA(tempo_tx.into_signed(signature.into()));

    let mut encoded = Vec::new();
    envelope.encode_2718(&mut encoded);
    let tx_hash = provider.send_raw_transaction(&encoded).await.unwrap();
    let receipt = tx_hash.get_receipt().await.unwrap();

    assert!(
        receipt.status(),
        "Tempo AA transaction with valid_after (already valid) should succeed"
    );
}

// ============================================================================
// Tempo AA Transaction Error Cases
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_aa_expired_valid_before() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let recipient = accounts[1];
    let signer = dev_key(0);

    let token = IERC20::new(PATH_USD, &provider);
    let chain_id = provider.get_chain_id().await.unwrap();
    let base_fee = provider.get_gas_price().await.unwrap();

    let block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    let current_time = block.header.timestamp;
    // Pin the clock: the next block timestamp is otherwise `latest + 1`.
    api.evm_set_next_block_timestamp(current_time).unwrap();
    let valid_before = current_time.saturating_sub(10); // 10 seconds ago

    let transfer_call = token.transfer(recipient, U256::from(50_000));
    let calldata: Bytes = transfer_call.calldata().clone();

    let tempo_tx = TempoTransaction {
        chain_id,
        fee_token: Some(ALPHA_USD),
        max_priority_fee_per_gas: base_fee / 10,
        max_fee_per_gas: base_fee * 2,
        gas_limit: TIP20_TRANSFER_GAS,
        calls: vec![Call { to: TxKind::Call(PATH_USD), value: U256::ZERO, input: calldata }],
        access_list: Default::default(),
        nonce_key: U256::from(100),
        nonce: 0,
        fee_payer_signature: None,
        valid_before: NonZeroU64::new(valid_before),
        valid_after: None,
        key_authorization: None,
        tempo_authorization_list: vec![],
    };

    let sig_hash = tempo_tx.signature_hash();
    let signature = signer.sign_hash(&sig_hash).await.unwrap();
    let envelope = TempoTxEnvelope::AA(tempo_tx.into_signed(signature.into()));

    let mut encoded = Vec::new();
    envelope.encode_2718(&mut encoded);

    let result = provider.send_raw_transaction(&encoded).await;
    assert_eq!(
        result.unwrap_err().to_string(),
        format!(
            "server returned an error response: error code -32003: Tempo tx valid_before ({valid_before}) must be > current time + 3s ({})",
            current_time + 3
        )
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_aa_valid_after_future() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let recipient = accounts[1];
    let signer = dev_key(0);

    let token = IERC20::new(PATH_USD, &provider);
    let chain_id = provider.get_chain_id().await.unwrap();
    let base_fee = provider.get_gas_price().await.unwrap();

    let block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    let current_time = block.header.timestamp;
    let valid_after = current_time + 5;
    let valid_before = current_time + 60;
    let transfer_amount = U256::from(50_000);
    let recipient_balance_before = token.balanceOf(recipient).call().await.unwrap();

    let transfer_call = token.transfer(recipient, transfer_amount);
    let calldata: Bytes = transfer_call.calldata().clone();

    let tempo_tx = TempoTransaction {
        chain_id,
        fee_token: Some(ALPHA_USD),
        max_priority_fee_per_gas: base_fee / 10,
        max_fee_per_gas: base_fee * 2,
        gas_limit: TIP20_TRANSFER_GAS,
        calls: vec![Call { to: TxKind::Call(PATH_USD), value: U256::ZERO, input: calldata }],
        access_list: Default::default(),
        nonce_key: U256::from(101),
        nonce: 0,
        fee_payer_signature: None,
        valid_before: NonZeroU64::new(valid_before),
        valid_after: NonZeroU64::new(valid_after),
        key_authorization: None,
        tempo_authorization_list: vec![],
    };

    let sig_hash = tempo_tx.signature_hash();
    let signature = signer.sign_hash(&sig_hash).await.unwrap();
    let envelope = TempoTxEnvelope::AA(tempo_tx.into_signed(signature.into()));

    let mut encoded = Vec::new();
    envelope.encode_2718(&mut encoded);

    // Transaction enters pool but is not yet valid
    let pending = provider.send_raw_transaction(&encoded).await.unwrap();
    let tx_hash = *pending.tx_hash();

    api.mine_one().await.unwrap();
    let receipt = provider.get_transaction_receipt(tx_hash).await.unwrap();
    assert!(receipt.is_none(), "Transaction should not be mined before valid_after");
    let recipient_balance = token.balanceOf(recipient).call().await.unwrap();
    assert_eq!(recipient_balance, recipient_balance_before);

    // Advance time past valid_after
    api.evm_set_next_block_timestamp(valid_after + 1).unwrap();
    api.mine_one().await.unwrap();

    let receipt = pending.get_receipt().await.unwrap();
    assert!(receipt.status(), "Transaction should succeed after valid_after time");
    let recipient_balance = token.balanceOf(recipient).call().await.unwrap();
    assert_eq!(recipient_balance, recipient_balance_before + transfer_amount);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_aa_valid_after_pool_limit() {
    // Mirrors Tempo's `DEFAULT_AA_VALID_AFTER_MAX_SECS`.
    const MAX_VALID_AFTER_SECS: u64 = 120;

    let (api, handle) = spawn(NodeConfig::test_tempo().with_no_mining(true)).await;
    let provider = handle.http_provider();
    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let token = IERC20::new(PATH_USD, &provider);
    let chain_id = provider.get_chain_id().await.unwrap();
    let base_fee = provider.get_gas_price().await.unwrap();
    let block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    let pool_time = block.header.timestamp + 1;
    api.evm_set_next_block_timestamp(pool_time).unwrap();
    let calldata: Bytes = token.transfer(accounts[1], U256::ONE).calldata().clone();

    for (offset, accepted) in [(MAX_VALID_AFTER_SECS, true), (MAX_VALID_AFTER_SECS + 1, false)] {
        let tempo_tx = TempoTransaction {
            chain_id,
            fee_token: Some(ALPHA_USD),
            max_priority_fee_per_gas: base_fee / 10,
            max_fee_per_gas: base_fee * 2,
            gas_limit: TIP20_TRANSFER_GAS,
            calls: vec![Call {
                to: TxKind::Call(PATH_USD),
                value: U256::ZERO,
                input: calldata.clone(),
            }],
            access_list: Default::default(),
            nonce_key: U256::from(offset),
            nonce: 0,
            fee_payer_signature: None,
            valid_before: None,
            valid_after: NonZeroU64::new(pool_time + offset),
            key_authorization: None,
            tempo_authorization_list: vec![],
        };
        let signature = dev_key(0).sign_hash(&tempo_tx.signature_hash()).await.unwrap();
        let signed_tx = tempo_tx.into_signed(signature.into());
        let mut encoded = Vec::new();
        TempoTxEnvelope::AA(signed_tx).encode_2718(&mut encoded);

        let result = provider.send_raw_transaction(&encoded).await;
        assert_eq!(
            result.is_ok(),
            accepted,
            "unexpected pool admission with valid_after offset {offset}: {result:?}"
        );
    }
}

/// Transactions that can never be included leave the pool instead of blocking the sender's nonce:
/// a fee token without FeeAMM liquidity is rejected on submission, at the current nonce or ahead of
/// it, and a transaction whose `validBefore` passes while it waits is dropped when a block is
/// mined while its successor waits for a replacement.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_drops_transactions_that_cannot_be_included() {
    let (api, handle) = spawn(NodeConfig::test_tempo().with_no_mining(true)).await;
    let provider = handle.http_provider();
    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let token = IERC20::new(PATH_USD, &provider);
    let chain_id = provider.get_chain_id().await.unwrap();
    let base_fee = provider.get_gas_price().await.unwrap();
    let block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    let pool_time = block.header.timestamp + 1;
    api.evm_set_next_block_timestamp(pool_time).unwrap();
    let calldata: Bytes = token.transfer(accounts[1], U256::ONE).calldata().clone();
    let transfer = |fee_token, nonce_key, nonce, valid_before| TempoTransaction {
        chain_id,
        fee_token: Some(fee_token),
        max_priority_fee_per_gas: base_fee / 10,
        max_fee_per_gas: base_fee * 2,
        gas_limit: TIP20_TRANSFER_GAS,
        calls: vec![Call {
            to: TxKind::Call(PATH_USD),
            value: U256::ZERO,
            input: calldata.clone(),
        }],
        access_list: Default::default(),
        nonce_key: U256::from(nonce_key),
        nonce,
        fee_payer_signature: None,
        valid_before,
        valid_after: None,
        key_authorization: None,
        tempo_authorization_list: vec![],
    };
    let encode = async |tx: TempoTransaction, signer: &PrivateKeySigner| {
        let signature = signer.sign_hash(&tx.signature_hash()).await.unwrap();
        TempoTxEnvelope::AA(tx.into_signed(signature.into())).encoded_2718()
    };

    // A new USD token has no FeeAMM pool into the validator's fee token.
    let fee_token = address!("0x20c000000000000000000000c0ffeec0ffeec0ff");
    let request = serde_json::json!({
        "address": fee_token,
        "name": "TUSD",
        "symbol": "TUSD",
        "currency": "USD",
        "quoteToken": PATH_USD,
        "admin": accounts[0],
        "mint": [{ "to": accounts[0], "amount": U256::from(u64::MAX) }],
    });
    provider.raw_request::<_, Address>("anvil_tempoCreateToken".into(), (request,)).await.unwrap();
    // The current protocol nonce, a future protocol nonce, and a future nonce on a new lane.
    // The last case is signed by an access key nothing has authorized yet, which a transaction
    // filling the gap could still authorize.
    let access_key = PrivateKeySigner::random();
    for (nonce_key, nonce, keychain) in [(0, 0, false), (0, 1, false), (1, 1, false), (0, 1, true)]
    {
        let tx = transfer(fee_token, nonce_key, nonce, None);
        let raw = if keychain {
            let hash = KeychainSignature::signing_hash(tx.signature_hash(), accounts[0]);
            let signature = access_key.sign_hash(&hash).await.unwrap();
            let signature = TempoSignature::Keychain(KeychainSignature::new(
                accounts[0],
                PrimitiveSignature::Secp256k1(signature),
            ));
            TempoTxEnvelope::AA(tx.into_signed(signature)).encoded_2718()
        } else {
            encode(tx, &dev_key(0)).await
        };
        let err = provider.send_raw_transaction(&raw).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "server returned an error response: error code -32603: tempo transaction error: \
                 insufficient liquidity in FeeAMM pool to swap fee tokens for pair {fee_token} -> \
                 {PATH_USD} (required: 13300)"
            ),
            "nonce key {nonce_key}, nonce {nonce}, keychain {keychain}"
        );
    }

    // Nonce 0 on lane 1 expires; nonce 1 waits for a replacement instead of being dropped.
    let valid_before = pool_time + 10;
    let raw = encode(transfer(ALPHA_USD, 1, 0, NonZeroU64::new(valid_before)), &dev_key(0)).await;
    let expired = *provider.send_raw_transaction(&raw).await.unwrap().tx_hash();
    let raw = encode(transfer(ALPHA_USD, 1, 1, None), &dev_key(0)).await;
    let successor = *provider.send_raw_transaction(&raw).await.unwrap().tx_hash();
    api.evm_set_next_block_timestamp(valid_before).unwrap();
    api.mine_one().await.unwrap();
    let status = provider.txpool_status().await.unwrap();
    assert_eq!((status.pending, status.queued), (0, 1));
    assert!(provider.get_transaction_by_hash(expired).await.unwrap().is_none());
    assert!(provider.get_transaction_receipt(successor).await.unwrap().is_none());

    // The nonce is free again, and filling it releases the successor.
    let raw = encode(transfer(ALPHA_USD, 1, 0, None), &dev_key(0)).await;
    let replacement = *provider.send_raw_transaction(&raw).await.unwrap().tx_hash();
    api.mine_one().await.unwrap();
    let replacement = provider.get_transaction_receipt(replacement).await.unwrap().unwrap();
    let successor = provider.get_transaction_receipt(successor).await.unwrap().unwrap();
    assert!(replacement.status() && successor.status());
    assert_eq!(replacement.block_number, successor.block_number);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_aa_nonce_replay_same_key() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let recipient = accounts[1];
    let signer = dev_key(0);

    let token = IERC20::new(PATH_USD, &provider);
    let chain_id = provider.get_chain_id().await.unwrap();
    let base_fee = provider.get_gas_price().await.unwrap();

    let nonce_key = U256::from(200);

    // First transaction with nonce 0
    let transfer_call = token.transfer(recipient, U256::from(50_000));
    let calldata: Bytes = transfer_call.calldata().clone();

    let tempo_tx1 = TempoTransaction {
        chain_id,
        fee_token: Some(ALPHA_USD),
        max_priority_fee_per_gas: base_fee / 10,
        max_fee_per_gas: base_fee * 2,
        gas_limit: TIP20_TRANSFER_GAS,
        calls: vec![Call {
            to: TxKind::Call(PATH_USD),
            value: U256::ZERO,
            input: calldata.clone(),
        }],
        access_list: Default::default(),
        nonce_key,
        nonce: 0,
        fee_payer_signature: None,
        valid_before: None,
        valid_after: None,
        key_authorization: None,
        tempo_authorization_list: vec![],
    };

    let sig_hash = tempo_tx1.signature_hash();
    let signature = signer.sign_hash(&sig_hash).await.unwrap();
    let envelope = TempoTxEnvelope::AA(tempo_tx1.into_signed(signature.into()));

    let mut encoded = Vec::new();
    envelope.encode_2718(&mut encoded);

    let tx_hash = provider.send_raw_transaction(&encoded).await.unwrap();
    let receipt = tx_hash.get_receipt().await.unwrap();
    assert!(receipt.status(), "First transaction should succeed");

    // Second transaction with nonce=1 on the same key should succeed
    let transfer_call2 = token.transfer(recipient, U256::from(60_000));
    let calldata2: Bytes = transfer_call2.calldata().clone();

    let tempo_tx2 = TempoTransaction {
        chain_id,
        fee_token: Some(ALPHA_USD),
        max_priority_fee_per_gas: base_fee / 10,
        max_fee_per_gas: base_fee * 2,
        gas_limit: TIP20_TRANSFER_GAS,
        calls: vec![Call { to: TxKind::Call(PATH_USD), value: U256::ZERO, input: calldata2 }],
        access_list: Default::default(),
        nonce_key,
        nonce: 1,
        fee_payer_signature: None,
        valid_before: None,
        valid_after: None,
        key_authorization: None,
        tempo_authorization_list: vec![],
    };

    let sig_hash = tempo_tx2.signature_hash();
    let signature = signer.sign_hash(&sig_hash).await.unwrap();
    let envelope = TempoTxEnvelope::AA(tempo_tx2.into_signed(signature.into()));

    let mut encoded = Vec::new();
    envelope.encode_2718(&mut encoded);

    let tx_hash2 = provider.send_raw_transaction(&encoded).await.unwrap();
    let receipt2 = tx_hash2.get_receipt().await.unwrap();
    assert!(receipt2.status(), "Second transaction with nonce=1 should succeed");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_aa_parallel_nonces_different_keys() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let recipient = accounts[1];
    let signer = dev_key(0);

    let token = IERC20::new(PATH_USD, &provider);
    let chain_id = provider.get_chain_id().await.unwrap();
    let base_fee = provider.get_gas_price().await.unwrap();

    let recipient_balance_before = token.balanceOf(recipient).call().await.unwrap();

    // Send two transactions with the SAME nonce (0) but DIFFERENT nonce keys
    let mut tx_hashes = vec![];

    for nonce_key_val in [300u64, 301u64] {
        let transfer_call = token.transfer(recipient, U256::from(10_000));
        let calldata: Bytes = transfer_call.calldata().clone();

        let tempo_tx = TempoTransaction {
            chain_id,
            fee_token: Some(ALPHA_USD),
            max_priority_fee_per_gas: base_fee / 10,
            max_fee_per_gas: base_fee * 2,
            gas_limit: TIP20_TRANSFER_GAS,
            calls: vec![Call { to: TxKind::Call(PATH_USD), value: U256::ZERO, input: calldata }],
            access_list: Default::default(),
            nonce_key: U256::from(nonce_key_val),
            nonce: 0,
            fee_payer_signature: None,
            valid_before: None,
            valid_after: None,
            key_authorization: None,
            tempo_authorization_list: vec![],
        };

        let sig_hash = tempo_tx.signature_hash();
        let signature = signer.sign_hash(&sig_hash).await.unwrap();
        let envelope = TempoTxEnvelope::AA(tempo_tx.into_signed(signature.into()));

        let mut encoded = Vec::new();
        envelope.encode_2718(&mut encoded);

        let tx_hash = provider.send_raw_transaction(&encoded).await.unwrap();
        tx_hashes.push(tx_hash);
    }

    for tx_hash in tx_hashes {
        let receipt = tx_hash.get_receipt().await.unwrap();
        assert!(receipt.status(), "Parallel transactions with different nonce keys should succeed");
    }

    let recipient_balance_after = token.balanceOf(recipient).call().await.unwrap();
    assert_eq!(
        recipient_balance_after,
        recipient_balance_before + U256::from(20_000),
        "Recipient should receive both transfers"
    );
}

// ============================================================================
// Gas Estimation
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_gas_estimation() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();

    let token = IERC20::new(ALPHA_USD, &provider);
    let transfer_call = token.transfer(accounts[1], U256::from(1000));
    let calldata: Bytes = transfer_call.calldata().clone();

    let tx = TransactionRequest::default().from(accounts[0]).to(ALPHA_USD).with_input(calldata);

    let gas_estimate = provider.estimate_gas(tx.into()).await.unwrap();

    // TIP20 transfer should use more than 21000 gas
    assert!(gas_estimate > 21000, "TIP20 transfer should use more than 21000 gas");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_gas_estimation_for_contract_call() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();

    let token = IERC20::new(ALPHA_USD, &provider);
    let transfer_call = token.transfer(accounts[1], U256::from(1000));
    let calldata: Bytes = transfer_call.calldata().clone();

    let tx = TransactionRequest::default().from(accounts[0]).to(ALPHA_USD).with_input(calldata);

    let gas_estimate = provider.estimate_gas(tx.into()).await.unwrap();

    // Contract call should use more gas than simple transfer
    assert!(gas_estimate > 21000, "Contract call should use more than 21000 gas");
}

/// A plain priced request from an account that holds only fee tokens, like every real Tempo
/// account, is estimated against its fee token balance, and mines with the estimate.
#[tokio::test(flavor = "multi_thread")]
async fn test_gas_estimation_plain_request_pays_fee_token() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let signer = PrivateKeySigner::random();
    let sender = signer.address();
    api.anvil_deal_tip20(sender, PATH_USD, U256::from(100_000_000)).await.unwrap();

    let chain_id = provider.get_chain_id().await.unwrap();
    let max_fee_per_gas = provider.get_gas_price().await.unwrap() * 2;
    let max_priority_fee_per_gas = max_fee_per_gas / 20;
    let input: Bytes =
        IERC20::transferCall { to: Address::random(), amount: U256::from(1_000_000) }
            .abi_encode()
            .into();
    let request = TransactionRequest::default()
        .with_from(sender)
        .with_to(PATH_USD)
        .with_input(input.clone())
        .with_max_fee_per_gas(max_fee_per_gas)
        .with_max_priority_fee_per_gas(max_priority_fee_per_gas);
    let gas_limit = provider.estimate_gas(WithOtherFields::new(request)).await.unwrap();

    let tx = TxEip1559 {
        chain_id,
        nonce: 0,
        gas_limit,
        max_fee_per_gas,
        max_priority_fee_per_gas,
        to: TxKind::Call(PATH_USD),
        input,
        ..Default::default()
    };
    let signature = signer.sign_hash(&tx.signature_hash()).await.unwrap();
    let raw = FoundryTxEnvelope::Eip1559(tx.into_signed(signature)).encoded_2718();
    let receipt = provider.send_raw_transaction(&raw).await.unwrap().get_receipt().await.unwrap();
    assert!(receipt.status());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_gas_estimation_with_value_fails() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();

    // Gas estimation with native value should fail in Tempo mode
    let tx = TransactionRequest::default()
        .from(accounts[0])
        .to(accounts[1])
        .value(U256::from(1_000_000_000_000_000_000u64));

    let result = provider.estimate_gas(tx.into()).await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "server returned an error response: error code -32603: tempo transaction error: value transfer not allowed"
    );
}

/// An Ethereum-typed request without a nonce must be estimated at the sender's current nonce, not
/// as a first transaction, which Tempo charges the account-creation cost for.
#[tokio::test(flavor = "multi_thread")]
async fn test_gas_estimation_without_nonce_uses_sender_nonce() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let sender = accounts[0];

    let calldata = IERC20::approveCall { spender: accounts[1], amount: U256::ZERO }.abi_encode();
    let tx = TransactionRequest::default().from(sender).to(PATH_USD).with_input(calldata);

    provider
        .send_transaction(WithOtherFields::new(tx.clone().with_gas_limit(TIP20_TRANSFER_GAS)))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    let nonce = provider.get_transaction_count(sender).await.unwrap();
    assert_eq!(nonce, 1);

    let without_nonce = provider.estimate_gas(WithOtherFields::new(tx.clone())).await.unwrap();
    let with_nonce = provider.estimate_gas(WithOtherFields::new(tx.nonce(nonce))).await.unwrap();
    assert_eq!(without_nonce, with_nonce);

    // A maximum sender nonce must still be rejected, not priced as a first transaction.
    api.anvil_set_nonce(sender, U256::from(u64::MAX)).await.unwrap();
    let tx = TransactionRequest::default().from(sender).to(accounts[1]).gas_price(0);
    assert_eq!(
        provider.estimate_gas(WithOtherFields::new(tx.clone())).await.unwrap_err().to_string(),
        "server returned an error response: error code -32003: nonce has max value"
    );
    assert_eq!(
        provider
            .call(WithOtherFields::new(tx.clone().with_gas_limit(100_000)))
            .await
            .unwrap_err()
            .to_string(),
        "server returned an error response: error code -32003: nonce has max value"
    );

    // Explicit nonces remain usable when the call's nonce check is disabled.
    let tx = tx.nonce(1);
    assert_eq!(provider.estimate_gas(WithOtherFields::new(tx.clone())).await.unwrap(), 21_000);
    provider.call(WithOtherFields::new(tx.with_gas_limit(100_000))).await.unwrap();
}

// ============================================================================
// Gas Price & Base Fee
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_gas_price() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let gas_price = provider.get_gas_price().await.unwrap();

    assert!(gas_price > 0, "Gas price should be non-zero");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_base_fee() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    api.mine_one().await.unwrap();

    let block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();

    assert!(block.header.base_fee_per_gas.is_some());
}

// ============================================================================
// Fee Token Deduction
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_eip1559_fee_token_deduction() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let sender = accounts[0];
    let recipient = accounts[1];

    // Check fee token balance before (ALPHA_USD is the default fee token)
    let fee_token = IERC20::new(ALPHA_USD, &provider);
    let fee_balance_before = fee_token.balanceOf(sender).call().await.unwrap();

    // Transfer PATH_USD so balance change is only from gas fees, not the transfer itself
    let token = IERC20::new(PATH_USD, &provider);
    let transfer_call = token.transfer(recipient, U256::from(100_000));
    let calldata: Bytes = transfer_call.calldata().clone();

    let base_fee = provider.get_gas_price().await.unwrap();

    let tx = TransactionRequest::default()
        .from(sender)
        .to(PATH_USD)
        .with_input(calldata)
        .with_gas_limit(TIP20_TRANSFER_GAS)
        .max_fee_per_gas(base_fee * 2)
        .max_priority_fee_per_gas(base_fee / 10);

    let tx = WithOtherFields::new(tx);
    let receipt = provider.send_transaction(tx).await.unwrap().get_receipt().await.unwrap();

    assert!(receipt.status(), "Transaction should succeed");

    // Fee token balance should have decreased (gas fees paid in ALPHA_USD)
    let fee_balance_after = fee_token.balanceOf(sender).call().await.unwrap();
    assert!(
        fee_balance_after < fee_balance_before,
        "Fee token balance should decrease after paying gas (before: {fee_balance_before}, after: {fee_balance_after})"
    );
}

// ============================================================================
// Anvil Control: Set Balance
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_anvil_set_balance() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let random_address = Address::random();
    let new_balance = U256::from(1_000_000_000_000_000_000u64);

    let balance_before = provider.get_balance(random_address).await.unwrap();
    assert_eq!(balance_before, U256::ZERO);

    api.anvil_set_balance(random_address, new_balance).await.unwrap();

    let balance_after = provider.get_balance(random_address).await.unwrap();
    assert_eq!(balance_after, new_balance);
}

// ============================================================================
// Anvil Control: Set Code
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_anvil_set_code() {
    let (api, _handle) = spawn(NodeConfig::test_tempo()).await;

    let target = Address::random();

    let code_before = api.get_code(target, None).await.unwrap();
    assert!(code_before.is_empty());

    let bytecode = vec![0x60, 0x00, 0x60, 0x00, 0xf3]; // PUSH 0, PUSH 0, RETURN
    api.anvil_set_code(target, bytecode.clone().into()).await.unwrap();

    let code_after = api.get_code(target, None).await.unwrap();
    assert_eq!(code_after.as_ref(), bytecode.as_slice());
}

// ============================================================================
// Anvil Control: Auto Mine Toggle
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_auto_mine_toggle() {
    let (api, _handle) = spawn(NodeConfig::test_tempo()).await;

    assert!(api.anvil_get_auto_mine().unwrap());

    api.anvil_set_auto_mine(false).await.unwrap();
    assert!(!api.anvil_get_auto_mine().unwrap());

    api.anvil_set_auto_mine(true).await.unwrap();
    assert!(api.anvil_get_auto_mine().unwrap());
}

// ============================================================================
// Anvil Control: Manual Mining
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_manual_mining() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let block_before = provider.get_block_number().await.unwrap();

    api.mine_one().await.unwrap();

    let block_after = provider.get_block_number().await.unwrap();
    assert_eq!(block_after, block_before + 1);

    api.anvil_mine(Some(U256::from(5)), None).await.unwrap();

    let block_final = provider.get_block_number().await.unwrap();
    assert_eq!(block_final, block_after + 5);
}

// ============================================================================
// Anvil Control: Impersonate Account
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_impersonate_account() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let impersonated = handle.dev_accounts().next().unwrap();
    let recipient = handle.dev_accounts().nth(1).unwrap();

    api.anvil_impersonate_account(impersonated).await.unwrap();

    let token = IERC20::new(ALPHA_USD, &provider);
    let transfer_call = token.transfer(recipient, U256::from(1000));
    let calldata: Bytes = transfer_call.calldata().clone();

    let tx = TransactionRequest::default()
        .from(impersonated)
        .to(ALPHA_USD)
        .with_input(calldata)
        .with_gas_limit(TIP20_TRANSFER_GAS);

    let tx = WithOtherFields::new(tx);
    let receipt = provider.send_transaction(tx).await.unwrap().get_receipt().await.unwrap();

    assert!(receipt.status());

    api.anvil_stop_impersonating_account(impersonated).await.unwrap();
}

// ============================================================================
// Anvil Control: Snapshot and Revert
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_snapshot_and_revert() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let from = accounts[0];
    let to = accounts[1];

    let token = IERC20::new(ALPHA_USD, &provider);
    let balance_before = token.balanceOf(to).call().await.unwrap();
    let block_before = provider.get_block_number().await.unwrap();

    let snapshot_id = api.evm_snapshot().await.unwrap();

    let transfer_call = token.transfer(to, U256::from(1_000_000));
    let calldata: Bytes = transfer_call.calldata().clone();

    let tx = TransactionRequest::default()
        .from(from)
        .to(ALPHA_USD)
        .with_input(calldata)
        .with_gas_limit(TIP20_TRANSFER_GAS);

    let tx = WithOtherFields::new(tx);
    provider.send_transaction(tx).await.unwrap().get_receipt().await.unwrap();

    let balance_after_tx = token.balanceOf(to).call().await.unwrap();
    assert!(balance_after_tx > balance_before);

    api.evm_revert(snapshot_id).await.unwrap();

    let balance_reverted = token.balanceOf(to).call().await.unwrap();
    let block_reverted = provider.get_block_number().await.unwrap();

    assert_eq!(balance_reverted, balance_before);
    assert_eq!(block_reverted, block_before);
}

// ============================================================================
// Block & Chain: Tempo Mode Enabled
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_mode_enabled_by_default() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let block_number = provider.get_block_number().await.unwrap();
    assert_eq!(block_number, 0);
}

// ============================================================================
// Block & Chain: Fee Tokens Deployed
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_fee_tokens_deployed() {
    let (api, _handle) = spawn(NodeConfig::test_tempo()).await;

    for token in [PATH_USD, ALPHA_USD, BETA_USD, THETA_USD] {
        let code = api.get_code(token, None).await.unwrap();
        assert!(!code.is_empty(), "Token {token} should have code deployed");
    }
}

// ============================================================================
// Block & Chain: Block Has Timestamp
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_block_has_timestamp() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    api.mine_one().await.unwrap();

    let block = provider.get_block(1.into()).await.unwrap().unwrap();
    assert!(block.header.timestamp > 0, "Block should have a timestamp");
}

// ============================================================================
// Block & Chain: Block Timestamp Increases
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_block_timestamp_increases() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    api.mine_one().await.unwrap();
    let block1 = provider.get_block(1.into()).await.unwrap().unwrap();

    let future_timestamp = block1.header.timestamp + 100;
    api.evm_set_next_block_timestamp(future_timestamp).unwrap();

    api.mine_one().await.unwrap();
    let block2 = provider.get_block(2.into()).await.unwrap().unwrap();

    assert_eq!(block2.header.timestamp, future_timestamp);
    assert!(block2.header.timestamp > block1.header.timestamp);
}

// ============================================================================
// Block & Chain: Block Timestamps Are Monotonic
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_block_timestamps_are_monotonic() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    api.mine_one().await.unwrap();
    let block1 = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    let timestamp1 = block1.header.timestamp;

    let future_timestamp = timestamp1 + 10;
    api.evm_set_next_block_timestamp(future_timestamp).unwrap();

    api.mine_one().await.unwrap();
    let block2 = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    let timestamp2 = block2.header.timestamp;

    assert!(
        timestamp2 > timestamp1,
        "Block timestamps must be strictly increasing: {timestamp2} should be > {timestamp1}",
    );
    assert_eq!(timestamp2, future_timestamp, "Block timestamp should match the set value");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_block_burst_tracks_wall_clock() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    for _ in 0..10 {
        api.mine_one().await.unwrap();
    }

    // Blocks mined within the same second share its timestamp instead of each adding a second.
    let latest = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    assert!(latest.header.timestamp <= now + 1, "{} ran ahead of {now}", latest.header.timestamp);
}

/// Blocks that share a second still order by their millisecond timestamp, including the first
/// block of a fork, a replayed fork block, and the pending block.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_same_second_blocks_advance_millisecond_timestamp() {
    async fn timestamp(handle: &anvil::NodeHandle, block: BlockNumberOrTag) -> (u64, u64) {
        let block = handle
            .http_provider()
            .raw_request::<_, serde_json::Value>("eth_getBlockByNumber".into(), (block, false))
            .await
            .unwrap();
        let field = |key: &str| u64::from_str_radix(&block[key].as_str().unwrap()[2..], 16);
        (field("timestamp").unwrap(), field("timestampMillisPart").unwrap())
    }

    let (source_api, source) = spawn(NodeConfig::test_tempo()).await;
    let second = source.http_provider().get_block(BlockId::latest()).await.unwrap().unwrap();
    let second = second.header.timestamp + 10;
    for _ in 0..3 {
        source_api.evm_set_next_block_timestamp(second).unwrap();
        source_api.mine_one().await.unwrap();
    }
    let mut timestamps = Vec::new();
    for number in 1..=3 {
        timestamps.push(timestamp(&source, BlockNumberOrTag::Number(number)).await);
    }
    assert_eq!(timestamps, [(second, 0), (second, 1), (second, 2)]);
    source_api.evm_set_next_block_timestamp(second).unwrap();
    assert_eq!(timestamp(&source, BlockNumberOrTag::Pending).await, (second, 3));

    // The first local block continues after the fork block's millisecond timestamp.
    let (fork_api, fork) =
        spawn(NodeConfig::test_tempo().with_eth_rpc_url(Some(source.http_endpoint()))).await;
    fork_api.evm_set_next_block_timestamp(second).unwrap();
    fork_api.mine_one().await.unwrap();
    assert_eq!(timestamp(&fork, BlockNumberOrTag::Latest).await, (second, 3));

    // A replayed block keeps the source block's millisecond timestamp.
    source_api.evm_set_next_block_timestamp(second).unwrap();
    let tx = TransactionRequest::default()
        .from(source.dev_accounts().next().unwrap())
        .to(Address::random());
    let receipt = source
        .http_provider()
        .send_transaction(WithOtherFields::new(tx))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    let (_replay_api, replay) = spawn(
        NodeConfig::test_tempo()
            .with_eth_rpc_url(Some(source.http_endpoint()))
            .with_fork_transaction_hash(Some(receipt.transaction_hash)),
    )
    .await;
    assert_eq!(timestamp(&replay, BlockNumberOrTag::Number(4)).await, (second, 3));

    // Once the second is used up, the pending block and calls move to the next one, as mining does.
    for _ in 4..1000 {
        source_api.evm_set_next_block_timestamp(second).unwrap();
        source_api.mine_one().await.unwrap();
    }
    assert_eq!(timestamp(&source, BlockNumberOrTag::Latest).await, (second, 999));
    source_api.evm_set_next_block_timestamp(second).unwrap();
    assert_eq!(timestamp(&source, BlockNumberOrTag::Pending).await, (second + 1, 0));
    // Init code returning TIMESTAMP.
    let call = TransactionRequest::default().input(bytes!("4260005260206000f3").into());
    let pending_timestamp = source
        .http_provider()
        .call(WithOtherFields::new(call))
        .block(BlockId::pending())
        .await
        .unwrap();
    assert_eq!(U256::from_be_slice(&pending_timestamp), U256::from(second + 1));
    source_api.mine_one().await.unwrap();
    assert_eq!(timestamp(&source, BlockNumberOrTag::Latest).await, (second + 1, 0));
}

// ============================================================================
// Block & Chain: Block Gas Limit
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_block_gas_limit() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    api.mine_one().await.unwrap();

    let block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();

    assert!(block.header.gas_limit > 0);
}

// ============================================================================
// Block & Chain: Transaction Respects Gas Limit
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_transaction_respects_gas_limit() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();

    let token = IERC20::new(ALPHA_USD, &provider);
    let transfer_call = token.transfer(accounts[1], U256::from(1000));
    let calldata: Bytes = transfer_call.calldata().clone();

    let tx = TransactionRequest::default()
        .from(accounts[0])
        .to(ALPHA_USD)
        .with_input(calldata)
        .with_gas_limit(TIP20_TRANSFER_GAS);

    let tx = WithOtherFields::new(tx);
    let receipt = provider.send_transaction(tx).await.unwrap().get_receipt().await.unwrap();

    assert!(receipt.status());
    assert!(receipt.gas_used <= TIP20_TRANSFER_GAS);
}

// ============================================================================
// Block & Chain: Multiple Transactions in Block
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_multiple_transactions_in_block() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    api.anvil_set_auto_mine(false).await.unwrap();

    let accounts: Vec<Address> = handle.dev_accounts().collect();

    let token = IERC20::new(ALPHA_USD, &provider);

    let transfer1 = token.transfer(accounts[1], U256::from(1000));
    let calldata1: Bytes = transfer1.calldata().clone();
    let tx1 = TransactionRequest::default()
        .from(accounts[0])
        .to(ALPHA_USD)
        .with_input(calldata1)
        .with_gas_limit(TIP20_TRANSFER_GAS);

    let transfer2 = token.transfer(accounts[3], U256::from(2000));
    let calldata2: Bytes = transfer2.calldata().clone();
    let tx2 = TransactionRequest::default()
        .from(accounts[2])
        .to(ALPHA_USD)
        .with_input(calldata2)
        .with_gas_limit(TIP20_TRANSFER_GAS);

    let tx1 = WithOtherFields::new(tx1);
    let tx2 = WithOtherFields::new(tx2);

    let pending1 = provider.send_transaction(tx1).await.unwrap();
    let pending2 = provider.send_transaction(tx2).await.unwrap();

    api.mine_one().await.unwrap();

    let receipt1 = pending1.get_receipt().await.unwrap();
    let receipt2 = pending2.get_receipt().await.unwrap();

    assert_eq!(receipt1.block_number, receipt2.block_number);
}

// ============================================================================
// Block & Chain: Chain ID
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_chain_id() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let chain_id = provider.get_chain_id().await.unwrap();
    assert_eq!(chain_id, 31337);
}

// ============================================================================
// Block & Chain: Custom Chain ID
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_custom_chain_id() {
    let custom_chain_id = 42069u64;
    let (_api, handle) = spawn(NodeConfig::test_tempo().with_chain_id(Some(custom_chain_id))).await;
    let provider = handle.http_provider();

    let chain_id = provider.get_chain_id().await.unwrap();
    assert_eq!(chain_id, custom_chain_id);
}

// ============================================================================
// Tempo AA: Expiring Nonce Transaction
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_aa_transaction_expiring_nonce() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let recipient = accounts[1];
    let signer = dev_key(0);

    let token = IERC20::new(PATH_USD, &provider);
    let chain_id = provider.get_chain_id().await.unwrap();
    let base_fee = provider.get_gas_price().await.unwrap();

    let block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    let current_time = block.header.timestamp;
    let valid_before = current_time + 25;

    let transfer_call = token.transfer(recipient, U256::from(80_000));
    let calldata: Bytes = transfer_call.calldata().clone();

    let tempo_tx = TempoTransaction {
        chain_id,
        fee_token: Some(ALPHA_USD),
        max_priority_fee_per_gas: base_fee / 10,
        max_fee_per_gas: base_fee * 2,
        gas_limit: TIP20_TRANSFER_GAS,
        calls: vec![Call { to: TxKind::Call(PATH_USD), value: U256::ZERO, input: calldata }],
        access_list: Default::default(),
        nonce_key: U256::MAX,
        nonce: 0,
        fee_payer_signature: None,
        valid_before: NonZeroU64::new(valid_before),
        valid_after: None,
        key_authorization: None,
        tempo_authorization_list: vec![],
    };

    let sig_hash = tempo_tx.signature_hash();
    let signature = signer.sign_hash(&sig_hash).await.unwrap();
    let envelope = TempoTxEnvelope::AA(tempo_tx.into_signed(signature.into()));

    let mut encoded = Vec::new();
    envelope.encode_2718(&mut encoded);
    let tx_hash = provider.send_raw_transaction(&encoded).await.unwrap();
    let receipt = tx_hash.get_receipt().await.unwrap();

    assert!(receipt.status(), "Tempo AA transaction with expiring nonce should succeed");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_expiring_nonce_valid_before_pool_limits() {
    for (hardfork, max_expiry_secs, enforce_limit) in [
        (TempoHardfork::T0, 30, false),
        (TempoHardfork::T1, 30, true),
        (TempoHardfork::T10, 30, true),
        (TempoHardfork::T11, 300, true),
    ] {
        let (api, handle) = spawn(
            NodeConfig::test_tempo().with_hardfork(Some(hardfork.into())).with_no_mining(true),
        )
        .await;
        let provider = handle.http_provider();
        let accounts: Vec<Address> = handle.dev_accounts().collect();
        let token = IERC20::new(PATH_USD, &provider);
        let chain_id = provider.get_chain_id().await.unwrap();
        let base_fee = provider.get_gas_price().await.unwrap();
        let block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
        let pool_time = block.header.timestamp + 1;
        api.evm_set_next_block_timestamp(pool_time).unwrap();
        let calldata: Bytes = token.transfer(accounts[1], U256::ONE).calldata().clone();

        for (offset, accepted) in [(max_expiry_secs, true), (max_expiry_secs + 1, !enforce_limit)] {
            let tempo_tx = TempoTransaction {
                chain_id,
                fee_token: Some(ALPHA_USD),
                max_priority_fee_per_gas: base_fee / 10,
                max_fee_per_gas: base_fee * 2,
                gas_limit: TIP20_TRANSFER_GAS,
                calls: vec![Call {
                    to: TxKind::Call(PATH_USD),
                    value: U256::ZERO,
                    input: calldata.clone(),
                }],
                access_list: Default::default(),
                nonce_key: U256::MAX,
                nonce: 0,
                fee_payer_signature: None,
                valid_before: NonZeroU64::new(pool_time + offset),
                valid_after: None,
                key_authorization: None,
                tempo_authorization_list: vec![],
            };
            let signature = dev_key(0).sign_hash(&tempo_tx.signature_hash()).await.unwrap();
            let signed_tx = tempo_tx.into_signed(signature.into());
            let mut encoded = Vec::new();
            TempoTxEnvelope::AA(signed_tx).encode_2718(&mut encoded);

            let result = provider.send_raw_transaction(&encoded).await;
            assert_eq!(
                result.is_ok(),
                accepted,
                "unexpected pool admission at {hardfork} with valid_before offset {offset}: {result:?}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_estimate_gas_expiring_nonce_at_genesis() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let accounts: Vec<Address> = handle.dev_accounts().collect();

    let block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    assert_eq!(block.header.number, 0);

    let max_nonce_key = "0xffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
    let tx: WithOtherFields<TransactionRequest> = WithOtherFields {
        inner: TransactionRequest::default().from(accounts[0]).to(accounts[1]).with_nonce(0),
        other: [
            ("nonceKey".to_string(), serde_json::json!(max_nonce_key)),
            ("validBefore".to_string(), serde_json::json!(block.header.timestamp + 20)),
        ]
        .into_iter()
        .collect(),
    };

    // Before the first mined block, the expiry window must be checked against the genesis
    // timestamp rather than the EVM's default block timestamp.
    provider.estimate_gas(tx).block(BlockId::latest()).await.unwrap();
}

// ============================================================================
// Tempo AA: Expiring Nonce Replay
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_aa_expiring_nonce_replay() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let recipient = accounts[1];
    let signer = dev_key(0);

    let token = IERC20::new(PATH_USD, &provider);
    let chain_id = provider.get_chain_id().await.unwrap();
    let base_fee = provider.get_gas_price().await.unwrap();

    let block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    let current_time = block.header.timestamp;
    let valid_before = current_time + 25;

    let transfer_call = token.transfer(recipient, U256::from(50_000));
    let calldata: Bytes = transfer_call.calldata().clone();

    let tempo_tx = TempoTransaction {
        chain_id,
        fee_token: Some(ALPHA_USD),
        max_priority_fee_per_gas: base_fee / 10,
        max_fee_per_gas: base_fee * 2,
        gas_limit: TIP20_TRANSFER_GAS,
        calls: vec![Call { to: TxKind::Call(PATH_USD), value: U256::ZERO, input: calldata }],
        access_list: Default::default(),
        nonce_key: U256::MAX,
        nonce: 0,
        fee_payer_signature: None,
        valid_before: NonZeroU64::new(valid_before),
        valid_after: None,
        key_authorization: None,
        tempo_authorization_list: vec![],
    };

    let sig_hash = tempo_tx.signature_hash();
    let signature = signer.sign_hash(&sig_hash).await.unwrap();
    let envelope = TempoTxEnvelope::AA(tempo_tx.into_signed(signature.into()));

    let mut encoded = Vec::new();
    envelope.encode_2718(&mut encoded);

    let tx_hash = provider.send_raw_transaction(&encoded).await.unwrap();
    let first_tx_hash = *tx_hash.tx_hash();
    let receipt = tx_hash.get_receipt().await.unwrap();
    assert!(receipt.status(), "First expiring nonce transaction should succeed");

    // Replay the exact same transaction bytes
    let result = provider.send_raw_transaction(&encoded).await;

    if let Ok(pending) = result {
        let second_tx_hash = *pending.tx_hash();
        assert_eq!(
            first_tx_hash, second_tx_hash,
            "Replaying same transaction should return same tx hash (not execute again)"
        );
    }
}

// ============================================================================
// Tempo AA: Multiple Calls in Single Transaction
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_aa_transaction_multiple_calls() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let recipient1 = accounts[1];
    let recipient2 = accounts[2];
    let signer = dev_key(0);

    let token = IERC20::new(PATH_USD, &provider);
    let chain_id = provider.get_chain_id().await.unwrap();
    let base_fee = provider.get_gas_price().await.unwrap();

    let recipient1_balance_before = token.balanceOf(recipient1).call().await.unwrap();
    let recipient2_balance_before = token.balanceOf(recipient2).call().await.unwrap();

    let amount1 = U256::from(25_000);
    let amount2 = U256::from(35_000);

    let call1_data: Bytes = token.transfer(recipient1, amount1).calldata().clone();
    let call2_data: Bytes = token.transfer(recipient2, amount2).calldata().clone();

    let tempo_tx = TempoTransaction {
        chain_id,
        fee_token: Some(ALPHA_USD),
        max_priority_fee_per_gas: base_fee / 10,
        max_fee_per_gas: base_fee * 2,
        gas_limit: TIP20_TRANSFER_GAS * 2,
        calls: vec![
            Call { to: TxKind::Call(PATH_USD), value: U256::ZERO, input: call1_data },
            Call { to: TxKind::Call(PATH_USD), value: U256::ZERO, input: call2_data },
        ],
        access_list: Default::default(),
        nonce_key: U256::from(5),
        nonce: 0,
        fee_payer_signature: None,
        valid_before: None,
        valid_after: None,
        key_authorization: None,
        tempo_authorization_list: vec![],
    };

    let sig_hash = tempo_tx.signature_hash();
    let signature = signer.sign_hash(&sig_hash).await.unwrap();
    let envelope = TempoTxEnvelope::AA(tempo_tx.into_signed(signature.into()));

    let mut encoded = Vec::new();
    envelope.encode_2718(&mut encoded);
    let tx_hash = provider.send_raw_transaction(&encoded).await.unwrap();
    let receipt = tx_hash.get_receipt().await.unwrap();

    assert!(receipt.status(), "Tempo AA transaction with multiple calls should succeed");

    let recipient1_balance_after = token.balanceOf(recipient1).call().await.unwrap();
    let recipient2_balance_after = token.balanceOf(recipient2).call().await.unwrap();

    assert_eq!(recipient1_balance_after, recipient1_balance_before + amount1);
    assert_eq!(recipient2_balance_after, recipient2_balance_before + amount2);
}

// ============================================================================
// Tempo AA: Nonce Keys Are Isolated
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_aa_nonce_keys_are_isolated() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let recipient = accounts[1];
    let signer = dev_key(0);

    let token = IERC20::new(PATH_USD, &provider);
    let chain_id = provider.get_chain_id().await.unwrap();
    let base_fee = provider.get_gas_price().await.unwrap();

    let transfer_call = token.transfer(recipient, U256::from(10_000));
    let calldata: Bytes = transfer_call.calldata().clone();

    let tempo_tx1 = TempoTransaction {
        chain_id,
        fee_token: Some(ALPHA_USD),
        max_priority_fee_per_gas: base_fee / 10,
        max_fee_per_gas: base_fee * 2,
        gas_limit: TIP20_TRANSFER_GAS,
        calls: vec![Call {
            to: TxKind::Call(PATH_USD),
            value: U256::ZERO,
            input: calldata.clone(),
        }],
        access_list: Default::default(),
        nonce_key: U256::from(100),
        nonce: 0,
        fee_payer_signature: None,
        valid_before: None,
        valid_after: None,
        key_authorization: None,
        tempo_authorization_list: vec![],
    };

    let sig_hash = tempo_tx1.signature_hash();
    let signature = signer.sign_hash(&sig_hash).await.unwrap();
    let envelope = TempoTxEnvelope::AA(tempo_tx1.into_signed(signature.into()));

    let mut encoded = Vec::new();
    envelope.encode_2718(&mut encoded);

    let tx_hash = provider.send_raw_transaction(&encoded).await.unwrap();
    let receipt = tx_hash.get_receipt().await.unwrap();
    assert!(receipt.status(), "First tx with nonce_key=100 should succeed");

    let tempo_tx2 = TempoTransaction {
        chain_id,
        fee_token: Some(ALPHA_USD),
        max_priority_fee_per_gas: base_fee / 10,
        max_fee_per_gas: base_fee * 2,
        gas_limit: TIP20_TRANSFER_GAS,
        calls: vec![Call { to: TxKind::Call(PATH_USD), value: U256::ZERO, input: calldata }],
        access_list: Default::default(),
        nonce_key: U256::from(101),
        nonce: 0,
        fee_payer_signature: None,
        valid_before: None,
        valid_after: None,
        key_authorization: None,
        tempo_authorization_list: vec![],
    };

    let sig_hash = tempo_tx2.signature_hash();
    let signature = signer.sign_hash(&sig_hash).await.unwrap();
    let envelope = TempoTxEnvelope::AA(tempo_tx2.into_signed(signature.into()));

    let mut encoded = Vec::new();
    envelope.encode_2718(&mut encoded);

    let tx_hash2 = provider.send_raw_transaction(&encoded).await.unwrap();
    let receipt2 = tx_hash2.get_receipt().await.unwrap();
    assert!(
        receipt2.status(),
        "Tx with different nonce_key should succeed even with same nonce value"
    );
}

// ============================================================================
// Tempo AA: Explicit Fee Token Selection
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_aa_explicit_fee_token_selection() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let sender = accounts[0];
    let recipient = accounts[1];
    let signer = dev_key(0);

    let chain_id = provider.get_chain_id().await.unwrap();
    let base_fee = provider.get_gas_price().await.unwrap();

    let path_token = IERC20::new(PATH_USD, &provider);
    let alpha_token = IERC20::new(ALPHA_USD, &provider);
    let path_balance_before = path_token.balanceOf(sender).call().await.unwrap();
    let alpha_balance_before = alpha_token.balanceOf(sender).call().await.unwrap();

    let transfer_call = path_token.transfer(recipient, U256::from(10_000));
    let calldata: Bytes = transfer_call.calldata().clone();

    let tempo_tx = TempoTransaction {
        chain_id,
        fee_token: Some(PATH_USD),
        max_priority_fee_per_gas: base_fee / 10,
        max_fee_per_gas: base_fee * 2,
        gas_limit: TIP20_TRANSFER_GAS,
        calls: vec![Call { to: TxKind::Call(PATH_USD), value: U256::ZERO, input: calldata }],
        access_list: Default::default(),
        nonce_key: U256::from(400),
        nonce: 0,
        fee_payer_signature: None,
        valid_before: None,
        valid_after: None,
        key_authorization: None,
        tempo_authorization_list: vec![],
    };

    let sig_hash = tempo_tx.signature_hash();
    let signature = signer.sign_hash(&sig_hash).await.unwrap();
    let envelope = TempoTxEnvelope::AA(tempo_tx.into_signed(signature.into()));

    let mut encoded = Vec::new();
    envelope.encode_2718(&mut encoded);

    let tx_hash = provider.send_raw_transaction(&encoded).await.unwrap();
    let receipt = tx_hash.get_receipt().await.unwrap();
    assert!(receipt.status(), "Transaction with explicit fee token should succeed");

    let path_balance_after = path_token.balanceOf(sender).call().await.unwrap();
    let alpha_balance_after = alpha_token.balanceOf(sender).call().await.unwrap();

    assert!(
        path_balance_after < path_balance_before,
        "PATH_USD balance should decrease (transfer + fees)"
    );
    assert_eq!(
        alpha_balance_after, alpha_balance_before,
        "ALPHA_USD balance should not change when using PATH_USD for fees"
    );
}

// ============================================================================
// Tempo AA: Fee Token Swap (Different Tokens)
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_fee_token_swap_different_tokens() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let sender = accounts[0];
    let recipient = accounts[1];

    let alpha_token = IERC20::new(ALPHA_USD, &provider);
    let alice_alpha_before = alpha_token.balanceOf(sender).call().await.unwrap();

    let token = IERC20::new(PATH_USD, &provider);
    let transfer_call = token.transfer(recipient, U256::from(100_000));
    let calldata: Bytes = transfer_call.calldata().clone();

    let base_fee = provider.get_gas_price().await.unwrap();

    let tx = TransactionRequest::default()
        .from(sender)
        .to(PATH_USD)
        .with_input(calldata)
        .with_gas_limit(TIP20_TRANSFER_GAS)
        .max_fee_per_gas(base_fee * 2)
        .max_priority_fee_per_gas(base_fee / 10);

    let tx = WithOtherFields::new(tx);
    let receipt = provider.send_transaction(tx).await.unwrap().get_receipt().await.unwrap();

    assert!(receipt.status(), "Transaction should succeed");

    let alice_alpha_after = alpha_token.balanceOf(sender).call().await.unwrap();
    assert!(
        alice_alpha_after < alice_alpha_before,
        "Alice's AlphaUSD should decrease due to gas fees"
    );
}

// ============================================================================
// Tempo AA: Receipt Fields
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_aa_transaction_receipt_fields() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let sender = accounts[0];
    let recipient = accounts[1];
    let signer = dev_key(0);

    let token = IERC20::new(PATH_USD, &provider);
    let chain_id = provider.get_chain_id().await.unwrap();
    let base_fee = provider.get_gas_price().await.unwrap();

    let ordinary_call = token.transfer(recipient, U256::from(50_000));
    let ordinary_tx = TransactionRequest::default()
        .from(sender)
        .to(PATH_USD)
        .with_input(ordinary_call.calldata().clone())
        .with_gas_limit(TIP20_TRANSFER_GAS)
        .max_fee_per_gas(base_fee * 2)
        .max_priority_fee_per_gas(base_fee / 10);
    let ordinary_receipt = provider
        .send_transaction(WithOtherFields::new(ordinary_tx))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    let ordinary_receipt = serde_json::to_value(ordinary_receipt).unwrap();
    assert_eq!(ordinary_receipt["feePayer"], format!("{sender:#x}"));
    assert_eq!(ordinary_receipt["feeToken"], format!("{ALPHA_USD:#x}"));

    let transfer_call = token.transfer(recipient, U256::from(50_000));
    let calldata: Bytes = transfer_call.calldata().clone();

    let tempo_tx = TempoTransaction {
        chain_id,
        fee_token: Some(ALPHA_USD),
        max_priority_fee_per_gas: base_fee / 10,
        max_fee_per_gas: base_fee * 2,
        gas_limit: TIP20_TRANSFER_GAS,
        calls: vec![Call { to: TxKind::Call(PATH_USD), value: U256::ZERO, input: calldata }],
        access_list: Default::default(),
        nonce_key: U256::from(500),
        nonce: 0,
        fee_payer_signature: None,
        valid_before: None,
        valid_after: None,
        key_authorization: None,
        tempo_authorization_list: vec![],
    };

    let sig_hash = tempo_tx.signature_hash();
    let signature = signer.sign_hash(&sig_hash).await.unwrap();
    let envelope = TempoTxEnvelope::AA(tempo_tx.into_signed(signature.into()));

    let mut encoded = Vec::new();
    envelope.encode_2718(&mut encoded);

    let tx_hash = provider.send_raw_transaction(&encoded).await.unwrap();
    let receipt = tx_hash.get_receipt().await.unwrap();

    assert!(receipt.status(), "Transaction should succeed");
    assert!(receipt.gas_used > 0, "Gas used should be non-zero");
    assert!(!receipt.inner.logs().is_empty(), "Should have Transfer event logs");
    let receipt = serde_json::to_value(receipt).unwrap();
    assert_eq!(receipt["feePayer"], format!("{sender:#x}"));
    assert_eq!(receipt["feeToken"], format!("{ALPHA_USD:#x}"));
}

// ============================================================================
// Tempo AA: Get Transaction By Hash
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_aa_get_transaction_by_hash() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let sender = accounts[0];
    let recipient = accounts[1];
    let signer = dev_key(0);

    let token = IERC20::new(PATH_USD, &provider);
    let chain_id = provider.get_chain_id().await.unwrap();
    let base_fee = provider.get_gas_price().await.unwrap();

    let transfer_call = token.transfer(recipient, U256::from(50_000));
    let calldata: Bytes = transfer_call.calldata().clone();

    let tempo_tx = TempoTransaction {
        chain_id,
        fee_token: Some(ALPHA_USD),
        max_priority_fee_per_gas: base_fee / 10,
        max_fee_per_gas: base_fee * 2,
        gas_limit: TIP20_TRANSFER_GAS,
        calls: vec![Call { to: TxKind::Call(PATH_USD), value: U256::ZERO, input: calldata }],
        access_list: Default::default(),
        nonce_key: U256::from(501),
        nonce: 0,
        fee_payer_signature: None,
        valid_before: None,
        valid_after: None,
        key_authorization: None,
        tempo_authorization_list: vec![],
    };

    let sig_hash = tempo_tx.signature_hash();
    let signature = signer.sign_hash(&sig_hash).await.unwrap();
    let envelope = TempoTxEnvelope::AA(tempo_tx.into_signed(signature.into()));

    let mut encoded = Vec::new();
    envelope.encode_2718(&mut encoded);

    let pending = provider.send_raw_transaction(&encoded).await.unwrap();
    let tx_hash = *pending.tx_hash();
    pending.get_receipt().await.unwrap();

    let tx = api.transaction_by_hash(tx_hash).await.unwrap();
    assert!(tx.is_some(), "Transaction should be retrievable by hash");

    let tx = tx.unwrap();
    assert_eq!(tx.ty(), 0x76, "Transaction type should be 0x76 (Tempo)");
    assert_eq!(TransactionResponse::from(&tx), sender, "From address should match sender");
}

// ============================================================================
// Tempo AA: Raw Transaction Encoding
// ============================================================================

// A mined Tempo transaction is rebuilt as an untyped RPC transaction, which alloy refuses to
// EIP-2718 encode. `debug_getRawTransaction` must route it back through the Foundry envelope and
// return the original encoding.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_aa_raw_transaction() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let recipient = accounts[1];
    let signer = dev_key(0);

    let token = IERC20::new(PATH_USD, &provider);
    let chain_id = provider.get_chain_id().await.unwrap();
    let base_fee = provider.get_gas_price().await.unwrap();

    let transfer_call = token.transfer(recipient, U256::from(50_000));
    let calldata: Bytes = transfer_call.calldata().clone();

    let tempo_tx = TempoTransaction {
        chain_id,
        fee_token: Some(ALPHA_USD),
        max_priority_fee_per_gas: base_fee / 10,
        max_fee_per_gas: base_fee * 2,
        gas_limit: TIP20_TRANSFER_GAS,
        calls: vec![Call { to: TxKind::Call(PATH_USD), value: U256::ZERO, input: calldata }],
        access_list: Default::default(),
        nonce_key: U256::from(502),
        nonce: 0,
        fee_payer_signature: None,
        valid_before: None,
        valid_after: None,
        key_authorization: None,
        tempo_authorization_list: vec![],
    };

    let sig_hash = tempo_tx.signature_hash();
    let signature = signer.sign_hash(&sig_hash).await.unwrap();
    let envelope = TempoTxEnvelope::AA(tempo_tx.into_signed(signature.into()));

    let mut encoded = Vec::new();
    envelope.encode_2718(&mut encoded);

    let pending = provider.send_raw_transaction(&encoded).await.unwrap();
    let tx_hash = *pending.tx_hash();

    // Pending, straight from the pool.
    let pending_raw = api.raw_transaction(tx_hash).await.unwrap().unwrap();
    assert_eq!(pending_raw.as_ref(), encoded.as_slice());

    pending.get_receipt().await.unwrap();

    // Mined, rebuilt from block storage.
    let mined_raw = api.raw_transaction(tx_hash).await.unwrap().unwrap();
    assert_eq!(mined_raw, pending_raw);
}

// ============================================================================
// Tempo AA: Wrong Chain ID Rejected
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_aa_wrong_chain_id_rejected() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let recipient = accounts[1];
    let signer = dev_key(0);

    let token = IERC20::new(PATH_USD, &provider);
    let correct_chain_id = provider.get_chain_id().await.unwrap();
    let wrong_chain_id = correct_chain_id + 1;
    let base_fee = provider.get_gas_price().await.unwrap();

    let transfer_call = token.transfer(recipient, U256::from(10_000));
    let calldata: Bytes = transfer_call.calldata().clone();

    let tempo_tx = TempoTransaction {
        chain_id: wrong_chain_id,
        fee_token: Some(ALPHA_USD),
        max_priority_fee_per_gas: base_fee / 10,
        max_fee_per_gas: base_fee * 2,
        gas_limit: TIP20_TRANSFER_GAS,
        calls: vec![Call { to: TxKind::Call(PATH_USD), value: U256::ZERO, input: calldata }],
        access_list: Default::default(),
        nonce_key: U256::ONE,
        nonce: 0,
        fee_payer_signature: None,
        valid_before: None,
        valid_after: None,
        key_authorization: None,
        tempo_authorization_list: vec![],
    };

    let sig_hash = tempo_tx.signature_hash();
    let signature = signer.sign_hash(&sig_hash).await.unwrap();
    let envelope = TempoTxEnvelope::AA(tempo_tx.into_signed(signature.into()));

    let mut encoded = Vec::new();
    envelope.encode_2718(&mut encoded);

    let result = provider.send_raw_transaction(&encoded).await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "server returned an error response: error code -32003: invalid chain id for signer"
    );
}

// ============================================================================
// Tempo AA: Gas Too Low Rejected
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_aa_gas_too_low_rejected() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let recipient = accounts[1];
    let signer = dev_key(0);

    let token = IERC20::new(PATH_USD, &provider);
    let chain_id = provider.get_chain_id().await.unwrap();
    let base_fee = provider.get_gas_price().await.unwrap();

    let transfer_call = token.transfer(recipient, U256::from(10_000));
    let calldata: Bytes = transfer_call.calldata().clone();

    let tempo_tx = TempoTransaction {
        chain_id,
        fee_token: Some(ALPHA_USD),
        max_priority_fee_per_gas: base_fee / 10,
        max_fee_per_gas: base_fee * 2,
        gas_limit: 1000,
        calls: vec![Call { to: TxKind::Call(PATH_USD), value: U256::ZERO, input: calldata }],
        access_list: Default::default(),
        nonce_key: U256::from(2),
        nonce: 0,
        fee_payer_signature: None,
        valid_before: None,
        valid_after: None,
        key_authorization: None,
        tempo_authorization_list: vec![],
    };

    let sig_hash = tempo_tx.signature_hash();
    let signature = signer.sign_hash(&sig_hash).await.unwrap();
    let envelope = TempoTxEnvelope::AA(tempo_tx.into_signed(signature.into()));

    let mut encoded = Vec::new();
    envelope.encode_2718(&mut encoded);

    let result = provider.send_raw_transaction(&encoded).await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "server returned an error response: error code -32000: intrinsic gas too low"
    );
}

// ============================================================================
// Tempo AA: Value In Call Rejected
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_aa_value_in_call_rejected() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let recipient = accounts[1];
    let signer = dev_key(0);

    let chain_id = provider.get_chain_id().await.unwrap();
    let base_fee = provider.get_gas_price().await.unwrap();

    let tempo_tx = TempoTransaction {
        chain_id,
        fee_token: Some(ALPHA_USD),
        max_priority_fee_per_gas: base_fee / 10,
        max_fee_per_gas: base_fee * 2,
        gas_limit: TIP20_TRANSFER_GAS,
        calls: vec![Call {
            to: TxKind::Call(recipient),
            value: U256::from(1_000_000),
            input: Bytes::new(),
        }],
        access_list: Default::default(),
        nonce_key: U256::from(3),
        nonce: 0,
        fee_payer_signature: None,
        valid_before: None,
        valid_after: None,
        key_authorization: None,
        tempo_authorization_list: vec![],
    };

    let sig_hash = tempo_tx.signature_hash();
    let signature = signer.sign_hash(&sig_hash).await.unwrap();
    let envelope = TempoTxEnvelope::AA(tempo_tx.into_signed(signature.into()));

    let mut encoded = Vec::new();
    envelope.encode_2718(&mut encoded);

    let result = provider.send_raw_transaction(&encoded).await;
    assert_eq!(
        result.unwrap_err().to_string(),
        "server returned an error response: error code -32003: native value transfer not allowed in Tempo mode"
    );
}

// ============================================================================
// Gas Estimation: Tempo AA Transaction
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_gas_estimation_tempo_aa_transaction() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let recipient = accounts[1];

    let token = IERC20::new(PATH_USD, &provider);
    let transfer_call = token.transfer(recipient, U256::from(1000));
    let calldata: Bytes = transfer_call.calldata().clone();

    let tx: WithOtherFields<TransactionRequest> = WithOtherFields {
        inner: TransactionRequest::default().from(accounts[0]).to(PATH_USD).with_input(calldata),
        other: [("feeToken".to_string(), serde_json::json!(PATH_USD.to_string()))]
            .into_iter()
            .collect(),
    };

    let gas_estimate = provider.estimate_gas(tx).await.unwrap();

    assert!(
        gas_estimate > 21000,
        "Tempo AA gas estimate should be greater than 21000, got: {gas_estimate}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_browser_webauthn_gas_estimation() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = alloy_provider::ProviderBuilder::new_with_network::<TempoNetwork>()
        .connect_http(handle.http_endpoint().parse().unwrap());
    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let request = tempo_alloy::rpc::TempoTransactionRequest {
        inner: TransactionRequest::default().from(accounts[0]),
        fee_token: Some(PATH_USD),
        nonce_key: Some(U256::ZERO),
        calls: vec![Call { to: TxKind::Call(accounts[1]), value: U256::ZERO, input: Bytes::new() }],
        ..Default::default()
    };

    let secp256k1_estimate = provider.estimate_gas(request.clone()).await.unwrap();
    let webauthn_estimate =
        provider.estimate_gas(request.browser_wallet_gas_estimation_request()).await.unwrap();

    assert!(
        webauthn_estimate > secp256k1_estimate + 7_000,
        "WebAuthn estimate should cover its variable signature data: \
         secp256k1={secp256k1_estimate}, webauthn={webauthn_estimate}"
    );
}

// From T14 a sponsored estimate adds the fee payer access, so the search must reserve it from the
// block gas limit when the request sets no gas limit.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_t14_sponsored_estimate_stays_within_block_gas_limit() {
    let t14 = || NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T14.into()));
    let request = |from| tempo_alloy::rpc::TempoTransactionRequest {
        inner: TransactionRequest::default().from(from),
        fee_token: Some(PATH_USD),
        nonce_key: Some(U256::ZERO),
        calls: vec![noop()],
        ..Default::default()
    };
    let estimate = async |gas_limit: Option<u64>, sponsored: bool| {
        let (_api, handle) = spawn(t14().with_gas_limit(gas_limit)).await;
        let provider = alloy_provider::ProviderBuilder::new_with_network::<TempoNetwork>()
            .connect_http(handle.http_endpoint().parse().unwrap());
        let mut request = request(handle.dev_accounts().next().unwrap());
        if sponsored {
            request.fee_payer_signature = Some(FEE_PAYER_SIGNATURE_MARKER);
        }
        provider.estimate_gas(request).await
    };

    let unsponsored = estimate(None, false).await.unwrap();
    let sponsored = estimate(None, true).await.unwrap();
    assert_eq!(sponsored, unsponsored + 2_600);
    // Enough block gas for the sponsored transaction.
    assert_eq!(estimate(Some(sponsored), true).await.unwrap(), sponsored);
    // Enough block gas only for the unsponsored transaction.
    assert!(estimate(Some(unsponsored), true).await.is_err());
}

// A sponsored transaction pays no fee from the sender, so the sender's fee token balance stays
// cold until its calls read it. A priced estimate must not warm it by charging the sender, and is
// capped by what the fee payer's balance pays for, like a Tempo node.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_sponsored_fee_token_transfer_succeeds_with_its_estimate() {
    let (_api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T14.into()))).await;
    let provider = handle.http_provider();
    let accounts = handle.dev_accounts().collect::<Vec<_>>();
    let (from, recipient) = (accounts[0], accounts[2]);
    let gas_price = provider.get_gas_price().await.unwrap();
    let mut tx = TempoTransaction {
        chain_id: provider.get_chain_id().await.unwrap(),
        fee_token: Some(PATH_USD),
        max_priority_fee_per_gas: gas_price / 10,
        max_fee_per_gas: gas_price * 2,
        calls: vec![tempo_transfer(recipient, U256::from(1000))],
        nonce: provider.get_transaction_count(from).await.unwrap(),
        ..Default::default()
    };
    let request = |tx: &TempoTransaction, fee_payer_signature: Signature| {
        serde_json::json!({
            "from": from,
            "type": "0x76",
            "chainId": tx.chain_id,
            "feeToken": tx.fee_token,
            "maxPriorityFeePerGas": tx.max_priority_fee_per_gas,
            "maxFeePerGas": tx.max_fee_per_gas,
            "gas": tx.gas_limit,
            "calls": tx.calls,
            "nonceKey": tx.nonce_key,
            "nonce": tx.nonce,
            "feePayerSignature": fee_payer_signature,
        })
    };

    let mut estimate_request = request(&tx, FEE_PAYER_SIGNATURE_MARKER);
    estimate_request.as_object_mut().unwrap().remove("gas");
    tx.gas_limit = provider
        .raw_request::<_, U256>("eth_estimateGas".into(), (estimate_request.clone(),))
        .await
        .unwrap()
        .to();
    tx.fee_payer_signature = Some(FEE_PAYER_SIGNATURE_MARKER);
    let fee_payer_signature =
        dev_key(1).sign_hash(&tx.fee_payer_signature_hash(from)).await.unwrap();
    let hash = provider
        .raw_request::<_, B256>("eth_sendTransaction".into(), (request(&tx, fee_payer_signature),))
        .await
        .unwrap();
    let receipt = PendingTransactionBuilder::new(provider.root().clone(), hash)
        .with_timeout(Some(Duration::from_secs(10)))
        .get_receipt()
        .await
        .unwrap();
    assert!(receipt.status(), "sponsored transfer ran out of its estimated {} gas", tx.gas_limit);

    // The estimate is capped by the fee payer's fee token balance, here the sender's since the
    // marker leaves the fee payer unknown.
    let unfunded = Address::random();
    estimate_request["from"] = serde_json::json!(unfunded);
    estimate_request["nonce"] = serde_json::json!(0);
    let err = provider
        .raw_request::<_, U256>("eth_estimateGas".into(), (estimate_request,))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("gas required exceeds allowance: 0"), "{err}");
}

// ============================================================================
// Gas Estimation: Tempo AA with 2D Nonce
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_gas_estimation_tempo_aa_with_2d_nonce() {
    let config = NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T0.into()));
    let (_api, handle) = spawn(config).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let recipient = accounts[1];

    let token = IERC20::new(PATH_USD, &provider);
    let transfer_call = token.transfer(recipient, U256::from(1000));
    let calldata: Bytes = transfer_call.calldata().clone();

    // Baseline: plain AA tx (no 2D nonce)
    let baseline_tx: WithOtherFields<TransactionRequest> = WithOtherFields {
        inner: TransactionRequest::default()
            .from(accounts[0])
            .to(PATH_USD)
            .with_input(calldata.clone()),
        other: [("feeToken".to_string(), serde_json::json!(PATH_USD.to_string()))]
            .into_iter()
            .collect(),
    };
    let baseline_gas = provider.estimate_gas(baseline_tx).await.unwrap();

    // 2D nonce tx with nonce=0 (new nonce key)
    let tx: WithOtherFields<TransactionRequest> = WithOtherFields {
        inner: TransactionRequest::default()
            .from(accounts[0])
            .to(PATH_USD)
            .with_input(calldata)
            .with_nonce(0),
        other: [
            ("feeToken".to_string(), serde_json::json!(PATH_USD.to_string())),
            ("nonceKey".to_string(), serde_json::json!("0x64")),
        ]
        .into_iter()
        .collect(),
    };

    let gas_estimate = provider.estimate_gas(tx).await.unwrap();

    // New 2D nonce key (nonce=0) charges COLD_SLOAD + SSTORE_SET = 22100 gas
    let nonce_key_delta = gas_estimate - baseline_gas;
    assert!(
        nonce_key_delta >= 22_100,
        "2D nonce should add >= 22100 gas, got delta: {nonce_key_delta} \
         (baseline: {baseline_gas}, 2d_nonce: {gas_estimate})"
    );
}

// ============================================================================
// Gas Estimation: Tempo AA with Expiring Nonce
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_gas_estimation_tempo_aa_expiring_nonce() {
    let config = NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T0.into()));
    let (_api, handle) = spawn(config).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let recipient = accounts[1];

    let token = IERC20::new(PATH_USD, &provider);
    let transfer_call = token.transfer(recipient, U256::from(1000));
    let calldata: Bytes = transfer_call.calldata().clone();

    // Baseline: plain AA tx (no expiring nonce)
    let baseline_tx: WithOtherFields<TransactionRequest> = WithOtherFields {
        inner: TransactionRequest::default()
            .from(accounts[0])
            .to(PATH_USD)
            .with_input(calldata.clone()),
        other: [("feeToken".to_string(), serde_json::json!(PATH_USD.to_string()))]
            .into_iter()
            .collect(),
    };
    let baseline_gas = provider.estimate_gas(baseline_tx).await.unwrap();

    let max_nonce_key = "0xffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";

    let tx: WithOtherFields<TransactionRequest> = WithOtherFields {
        inner: TransactionRequest::default()
            .from(accounts[0])
            .to(PATH_USD)
            .with_input(calldata)
            .with_nonce(0),
        other: [
            ("feeToken".to_string(), serde_json::json!(PATH_USD.to_string())),
            ("nonceKey".to_string(), serde_json::json!(max_nonce_key)),
        ]
        .into_iter()
        .collect(),
    };

    let gas_estimate = provider.estimate_gas(tx).await.unwrap();

    // At T0, expiring nonces are treated as 2D nonces (22100 gas).
    // At T1+, this charges EXPIRING_NONCE_GAS = 13000 instead.
    let expiring_delta = gas_estimate - baseline_gas;
    assert!(
        expiring_delta >= 22_100,
        "Expiring nonce should add >= 22100 gas at T0, got delta: {expiring_delta} \
         (baseline: {baseline_gas}, expiring: {gas_estimate})"
    );
}

// ============================================================================
// Gas Estimation: T1 Hardfork Nonce Gas Costs
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_gas_estimation_t1_nonce_costs() {
    let (_api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T1.into()))).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let recipient = accounts[1];

    let token = IERC20::new(PATH_USD, &provider);
    let transfer_call = token.transfer(recipient, U256::from(1000));
    let calldata: Bytes = transfer_call.calldata().clone();

    // Baseline: plain AA tx (no nonce key)
    let baseline_tx: WithOtherFields<TransactionRequest> = WithOtherFields {
        inner: TransactionRequest::default()
            .from(accounts[0])
            .to(PATH_USD)
            .with_input(calldata.clone()),
        other: [("feeToken".to_string(), serde_json::json!(PATH_USD.to_string()))]
            .into_iter()
            .collect(),
    };
    let baseline_gas = provider.estimate_gas(baseline_tx).await.unwrap();

    // TIP-1000: nonce=0 pays 250k for account creation
    assert!(
        baseline_gas > 250_000,
        "T1 baseline should include 250k (TIP-1000), got: {baseline_gas}"
    );

    // Existing 2D nonce key (nonce=1) charges 5,000 gas
    let nonce_2d_tx: WithOtherFields<TransactionRequest> = WithOtherFields {
        inner: TransactionRequest::default()
            .from(accounts[0])
            .to(PATH_USD)
            .with_input(calldata.clone())
            .with_nonce(1),
        other: [
            ("feeToken".to_string(), serde_json::json!(PATH_USD.to_string())),
            ("nonceKey".to_string(), serde_json::json!("0x64")),
        ]
        .into_iter()
        .collect(),
    };
    let nonce_2d_gas = provider.estimate_gas(nonce_2d_tx).await.unwrap();

    let baseline_nonce1_tx: WithOtherFields<TransactionRequest> = WithOtherFields {
        inner: TransactionRequest::default()
            .from(accounts[0])
            .to(PATH_USD)
            .with_input(calldata.clone())
            .with_nonce(1),
        other: [("feeToken".to_string(), serde_json::json!(PATH_USD.to_string()))]
            .into_iter()
            .collect(),
    };
    let baseline_nonce1_gas = provider.estimate_gas(baseline_nonce1_tx).await.unwrap();
    let nonce_2d_delta = nonce_2d_gas - baseline_nonce1_gas;

    assert!(
        nonce_2d_delta >= 5_000,
        "T1: existing 2D nonce key should add >= 5000 gas, got: {nonce_2d_delta}"
    );

    // TIP-1000: nonce=0 should cost 250k more than nonce=1
    let tip1000_delta = baseline_gas - baseline_nonce1_gas;
    assert!(
        tip1000_delta >= 250_000,
        "T1: TIP-1000 delta should be >= 250000, got: {tip1000_delta}"
    );

    // Expiring nonce (nonce_key=MAX) at T1 should charge ~13K for ring buffer ops
    // (2*COLD_SLOAD + WARM_SLOAD + 3*WARM_SSTORE_RESET), NOT 22K like at T0.
    let max_nonce_key = "0xffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
    let block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    let valid_before = block.header.timestamp + 25;

    let expiring_tx: WithOtherFields<TransactionRequest> = WithOtherFields {
        inner: TransactionRequest::default()
            .from(accounts[0])
            .to(PATH_USD)
            .with_input(calldata.clone())
            .with_nonce(0),
        other: [
            ("feeToken".to_string(), serde_json::json!(PATH_USD.to_string())),
            ("nonceKey".to_string(), serde_json::json!(max_nonce_key)),
            ("validBefore".to_string(), serde_json::json!(valid_before)),
        ]
        .into_iter()
        .collect(),
    };
    let expiring_gas = provider.estimate_gas(expiring_tx).await.unwrap();

    // Compare against baseline_nonce1 (nonce=1, no nonce key) since both the baseline (nonce=0)
    // and expiring tx (nonce=0) include the 250k account creation cost.
    let expiring_delta = expiring_gas - baseline_nonce1_gas;
    assert!(
        expiring_delta >= 13_000,
        "T1: expiring nonce should add at least ~13K gas for ring buffer ops, got delta: {expiring_delta}"
    );
}

// ============================================================================
// Gas Estimation: 2D Nonce Estimate Sufficient for Real Transaction
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_gas_estimation_2d_nonce_converges() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let recipient = accounts[1];
    let signer = dev_key(0);

    let token = IERC20::new(PATH_USD, &provider);
    let transfer_call = token.transfer(recipient, U256::from(1000));
    let calldata: Bytes = transfer_call.calldata().clone();

    // Estimate gas with 2D nonce
    let nonce_key = U256::from(0x64);
    let tx: WithOtherFields<TransactionRequest> = WithOtherFields {
        inner: TransactionRequest::default()
            .from(accounts[0])
            .to(PATH_USD)
            .with_input(calldata.clone())
            .with_nonce(0),
        other: [
            ("feeToken".to_string(), serde_json::json!(PATH_USD.to_string())),
            ("nonceKey".to_string(), serde_json::json!(format!("{nonce_key:#x}"))),
        ]
        .into_iter()
        .collect(),
    };

    let gas_estimate = provider.estimate_gas(tx).await.unwrap();

    // Send the actual transaction with the estimated gas to verify it's sufficient
    let chain_id = provider.get_chain_id().await.unwrap();
    let base_fee = provider.get_gas_price().await.unwrap();

    let tempo_tx = TempoTransaction {
        chain_id,
        fee_token: Some(PATH_USD),
        max_priority_fee_per_gas: base_fee / 10,
        max_fee_per_gas: base_fee * 2,
        gas_limit: gas_estimate,
        calls: vec![Call { to: TxKind::Call(PATH_USD), value: U256::ZERO, input: calldata }],
        access_list: Default::default(),
        nonce_key,
        nonce: 0,
        fee_payer_signature: None,
        valid_before: None,
        valid_after: None,
        key_authorization: None,
        tempo_authorization_list: vec![],
    };

    let sig_hash = tempo_tx.signature_hash();
    let signature = signer.sign_hash(&sig_hash).await.unwrap();
    let envelope = TempoTxEnvelope::AA(tempo_tx.into_signed(signature.into()));

    let mut encoded = Vec::new();
    envelope.encode_2718(&mut encoded);

    let tx_hash = provider.send_raw_transaction(&encoded).await.unwrap();
    let receipt = tx_hash.get_receipt().await.unwrap();
    assert!(
        receipt.status(),
        "2D nonce transaction should succeed with estimated gas: {gas_estimate}"
    );
    assert!(
        receipt.gas_used() <= gas_estimate,
        "Gas used ({}) should be <= estimate ({}) for 2D nonce tx",
        receipt.gas_used(),
        gas_estimate
    );
}

// ============================================================================
// Gas Estimation: Converges for Tempo Intrinsic Gas
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_gas_estimation_converges_for_tempo_intrinsic_gas() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let recipient = accounts[1];

    let token = IERC20::new(PATH_USD, &provider);
    let transfer_call = token.transfer(recipient, U256::from(1000));
    let calldata: Bytes = transfer_call.calldata().clone();

    let tx: WithOtherFields<TransactionRequest> = WithOtherFields {
        inner: TransactionRequest::default()
            .from(accounts[0])
            .to(PATH_USD)
            .with_input(calldata.clone()),
        other: [("feeToken".to_string(), serde_json::json!(PATH_USD.to_string()))]
            .into_iter()
            .collect(),
    };

    let gas_estimate = provider.estimate_gas(tx).await.unwrap();

    // Send the actual transaction with the estimated gas to verify convergence
    let signer = dev_key(0);
    let chain_id = provider.get_chain_id().await.unwrap();
    let base_fee = provider.get_gas_price().await.unwrap();

    let tempo_tx = TempoTransaction {
        chain_id,
        fee_token: Some(PATH_USD),
        max_priority_fee_per_gas: base_fee / 10,
        max_fee_per_gas: base_fee * 2,
        gas_limit: gas_estimate,
        calls: vec![Call { to: TxKind::Call(PATH_USD), value: U256::ZERO, input: calldata }],
        access_list: Default::default(),
        nonce_key: U256::ZERO,
        nonce: 0,
        fee_payer_signature: None,
        valid_before: None,
        valid_after: None,
        key_authorization: None,
        tempo_authorization_list: vec![],
    };

    let sig_hash = tempo_tx.signature_hash();
    let signature = signer.sign_hash(&sig_hash).await.unwrap();
    let envelope = TempoTxEnvelope::AA(tempo_tx.into_signed(signature.into()));

    let mut encoded = Vec::new();
    envelope.encode_2718(&mut encoded);

    let tx_hash = provider.send_raw_transaction(&encoded).await.unwrap();
    let receipt = tx_hash.get_receipt().await.unwrap();
    assert!(receipt.status(), "Transaction should succeed with estimated gas: {gas_estimate}");

    assert!(
        receipt.gas_used() <= gas_estimate,
        "Gas used ({}) should be <= estimate ({})",
        receipt.gas_used(),
        gas_estimate
    );
}

// ============================================================================
// EIP-1559 Transaction
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_eip1559_transaction() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let sender = accounts[0];
    let recipient = accounts[1];

    let token = IERC20::new(PATH_USD, &provider);
    let recipient_balance_before = token.balanceOf(recipient).call().await.unwrap();

    let transfer_amount = U256::from(500_000);
    let transfer_call = token.transfer(recipient, transfer_amount);
    let calldata: Bytes = transfer_call.calldata().clone();

    let base_fee = provider.get_gas_price().await.unwrap();

    let tx = TransactionRequest::default()
        .from(sender)
        .to(PATH_USD)
        .with_input(calldata)
        .with_gas_limit(TIP20_TRANSFER_GAS)
        .max_fee_per_gas(base_fee * 2)
        .max_priority_fee_per_gas(base_fee / 10);

    let tx = WithOtherFields::new(tx);
    let receipt = provider.send_transaction(tx).await.unwrap().get_receipt().await.unwrap();

    assert!(receipt.status(), "EIP-1559 transaction should succeed");

    let recipient_balance_after = token.balanceOf(recipient).call().await.unwrap();
    assert_eq!(
        recipient_balance_after,
        recipient_balance_before + transfer_amount,
        "Recipient should receive transfer amount"
    );
}

// ============================================================================
// Legacy Transaction
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn test_legacy_transaction() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let accounts: Vec<Address> = handle.dev_accounts().collect();
    let sender = accounts[0];
    let recipient = accounts[1];

    let token = IERC20::new(PATH_USD, &provider);
    let recipient_balance_before = token.balanceOf(recipient).call().await.unwrap();

    let transfer_amount = U256::from(250_000);
    let transfer_call = token.transfer(recipient, transfer_amount);
    let calldata: Bytes = transfer_call.calldata().clone();

    let gas_price = provider.get_gas_price().await.unwrap();

    let tx = TransactionRequest::default()
        .from(sender)
        .to(PATH_USD)
        .with_input(calldata)
        .with_gas_limit(TIP20_TRANSFER_GAS)
        .with_gas_price(gas_price);

    let tx = WithOtherFields::new(tx);
    let receipt = provider.send_transaction(tx).await.unwrap().get_receipt().await.unwrap();

    assert!(receipt.status(), "Legacy transaction should succeed");

    let recipient_balance_after = token.balanceOf(recipient).call().await.unwrap();
    assert_eq!(
        recipient_balance_after,
        recipient_balance_before + transfer_amount,
        "Recipient should receive transfer amount"
    );
}

// ============================================================================
// TipFeeManager RPC Methods
// ============================================================================

/// `anvil_setFeeToken` sets the fee token for a user address, readable via `userTokens`.
#[tokio::test(flavor = "multi_thread")]
async fn test_anvil_set_fee_token() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let user = Address::random();
    let fee_manager = IFeeManagerRpc::new(TIP_FEE_MANAGER_ADDRESS, &provider);

    // Before: user has no token set (returns zero address)
    let token_before = fee_manager.userTokens(user).call().await.unwrap();
    assert_eq!(token_before, Address::ZERO, "User should have no fee token initially");

    // Set user fee token to ALPHA_USD
    api.anvil_set_fee_token(user, ALPHA_USD).await.unwrap();

    // After: userTokens returns the configured token
    let token_after = fee_manager.userTokens(user).call().await.unwrap();
    assert_eq!(token_after, ALPHA_USD, "User fee token should be set to ALPHA_USD");
}

/// `anvil_setFeeToken` returns an error when Tempo mode is not active.
#[tokio::test(flavor = "multi_thread")]
async fn test_anvil_set_fee_token_non_tempo_fails() {
    let (api, _handle) = spawn(NodeConfig::test()).await;

    let result = api.anvil_set_fee_token(Address::random(), ALPHA_USD).await;
    assert_eq!(result.unwrap_err().to_string(), "Rpc Endpoint not implemented");
}

/// `anvil_setValidatorFeeToken` sets the fee token for a validator, readable via `validatorTokens`.
#[tokio::test(flavor = "multi_thread")]
async fn test_anvil_set_validator_fee_token() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let validator = Address::random();
    let fee_manager = IFeeManagerRpc::new(TIP_FEE_MANAGER_ADDRESS, &provider);

    // Before: validator has no token set (returns zero address)
    let token_before = fee_manager.validatorTokens(validator).call().await.unwrap();
    assert_eq!(token_before, DEFAULT_FEE_TOKEN, "Validator should have no fee token initially");

    // Set validator fee token to BETA_USD
    api.anvil_set_validator_fee_token(validator, BETA_USD).await.unwrap();

    // After: validatorTokens returns the configured token
    let token_after = fee_manager.validatorTokens(validator).call().await.unwrap();
    assert_eq!(token_after, BETA_USD, "Validator fee token should be set to BETA_USD");
}

/// `anvil_setValidatorFeeToken` returns an error when Tempo mode is not active.
#[tokio::test(flavor = "multi_thread")]
async fn test_anvil_set_validator_fee_token_non_tempo_fails() {
    let (api, _handle) = spawn(NodeConfig::test()).await;

    let result = api.anvil_set_validator_fee_token(Address::random(), BETA_USD).await;
    assert_eq!(result.unwrap_err().to_string(), "Rpc Endpoint not implemented");
}

/// `anvil_setFeeAmmLiquidity` mints AMM liquidity for a token pair,
/// verifiable via `getPool` (non-zero reserves) and `totalSupply` (non-zero LP supply).
#[tokio::test(flavor = "multi_thread")]
async fn test_anvil_set_fee_amm_liquidity() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();

    let fee_manager = IFeeManagerRpc::new(TIP_FEE_MANAGER_ADDRESS, &provider);

    // Genesis pre-seeds all pairs between fee tokens; record current state before adding more
    let pool_before = fee_manager.getPool(PATH_USD, ALPHA_USD).call().await.unwrap();
    let pool_id = fee_manager.getPoolId(PATH_USD, ALPHA_USD).call().await.unwrap();
    let lp_supply_before = fee_manager.totalSupply(pool_id).call().await.unwrap();

    let amount = U256::from(1_000_000u64);
    api.anvil_set_fee_amm_liquidity(PATH_USD, ALPHA_USD, amount).await.unwrap();

    // After minting: reserves and LP supply should have increased
    let pool_after = fee_manager.getPool(PATH_USD, ALPHA_USD).call().await.unwrap();
    let lp_supply_after = fee_manager.totalSupply(pool_id).call().await.unwrap();

    assert!(
        pool_after.reserveValidatorToken > pool_before.reserveValidatorToken,
        "Validator token reserve should increase after minting liquidity"
    );
    assert!(
        lp_supply_after > lp_supply_before,
        "LP token total supply should increase after minting liquidity"
    );
}

/// `anvil_setFeeAmmLiquidity` returns an error when Tempo mode is not active.
#[tokio::test(flavor = "multi_thread")]
async fn test_anvil_set_fee_amm_liquidity_non_tempo_fails() {
    let (api, _handle) = spawn(NodeConfig::test()).await;

    let result =
        api.anvil_set_fee_amm_liquidity(PATH_USD, ALPHA_USD, U256::from(1_000_000u64)).await;
    assert_eq!(result.unwrap_err().to_string(), "Rpc Endpoint not implemented");
}

/// Pre-T7 Tempo uses a fixed base fee, so mining empty blocks must not drift it (EIP-1559 would).
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_pre_t7_base_fee_stays_fixed() {
    let (api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T1.into()))).await;
    let provider = handle.http_provider();

    for _ in 0..5 {
        api.mine_one().await.unwrap();
    }

    let latest = provider.get_block(BlockId::latest()).await.unwrap().unwrap().header.number;
    for n in 0..=latest {
        let block = provider.get_block(BlockId::number(n)).await.unwrap().unwrap();
        assert_eq!(
            block.header.base_fee_per_gas,
            Some(TEMPO_T1_BASE_FEE),
            "pre-T7 block {n} base fee should stay fixed"
        );
    }
}

/// `anvil_reset` must restore the Tempo base fee, not fall back to Anvil's Ethereum default.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_base_fee_survives_reset() {
    let (api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T1.into()))).await;
    let provider = handle.http_provider();

    for _ in 0..3 {
        api.mine_one().await.unwrap();
    }

    api.anvil_reset(None).await.unwrap();
    api.mine_one().await.unwrap();

    let block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    assert_eq!(
        block.header.base_fee_per_gas,
        Some(TEMPO_T1_BASE_FEE),
        "base fee after reset should be the fixed Tempo value, not the Ethereum default"
    );
}

/// T7 Tempo uses the TIP-1067 dynamic controller: empty blocks lower the base fee within the clamp.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_t7_base_fee_is_dynamic() {
    let (api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T7.into()))).await;
    let provider = handle.http_provider();

    for _ in 0..8 {
        api.mine_one().await.unwrap();
    }

    // The genesis block keeps the 20B seed (matching Tempo's T7 genesis).
    let genesis = provider.get_block(BlockId::number(0)).await.unwrap().unwrap();
    assert_eq!(genesis.header.base_fee_per_gas, Some(TEMPO_T1_BASE_FEE));

    let latest = provider.get_block(BlockId::latest()).await.unwrap().unwrap().header.number;
    let mut fees = Vec::new();
    for n in 1..=latest {
        let block = provider.get_block(BlockId::number(n)).await.unwrap().unwrap();
        fees.push(block.header.base_fee_per_gas.unwrap());
    }

    // Block 1 already clamps the 20B seed down to the TIP-1067 cap; generic EIP-1559 would give
    // ~17.5B instead, so this pins the T7 path. Later empty blocks decay below the cap.
    assert_eq!(fees[0], TEMPO_T7_BASE_FEE_CAP, "block 1 clamps to the T7 cap: {fees:?}");
    assert!(fees[1] < TEMPO_T7_BASE_FEE_CAP, "empty blocks decay below the cap: {fees:?}");
    // Empty blocks never raise the base fee, and it stays within the TIP-1067 clamp.
    assert!(fees.windows(2).all(|w| w[1] <= w[0]), "base fee should not rise: {fees:?}");
    let last = *fees.last().unwrap();
    assert!(
        (TEMPO_T7_BASE_FEE_FLOOR..=TEMPO_T7_BASE_FEE_CAP).contains(&last),
        "base fee should be clamped to the TIP-1067 range: {fees:?}"
    );

    api.anvil_reset(None).await.unwrap();

    let genesis = provider.get_block(BlockId::number(0)).await.unwrap().unwrap();
    assert_eq!(genesis.header.base_fee_per_gas, Some(TEMPO_T1_BASE_FEE));
    assert_eq!(api.base_fee().unwrap(), Some(U256::from(TEMPO_T7_BASE_FEE_CAP)));
    api.mine_one().await.unwrap();
    let first = provider.get_block(BlockId::number(1)).await.unwrap().unwrap();
    assert_eq!(first.header.base_fee_per_gas, Some(TEMPO_T7_BASE_FEE_CAP));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_t7_reset_restores_explicit_base_fee() {
    let explicit_base_fee = TEMPO_T1_BASE_FEE + 1;
    let (api, handle) = spawn(
        NodeConfig::test_tempo()
            .with_hardfork(Some(TempoHardfork::T7.into()))
            .with_base_fee(Some(explicit_base_fee)),
    )
    .await;
    let provider = handle.http_provider();

    api.anvil_set_next_block_base_fee_per_gas(U256::from(TEMPO_T7_BASE_FEE_FLOOR)).await.unwrap();
    api.anvil_reset(None).await.unwrap();

    let genesis = provider.get_block(BlockId::number(0)).await.unwrap().unwrap();
    assert_eq!(genesis.header.base_fee_per_gas, Some(explicit_base_fee));
    assert_eq!(api.base_fee().unwrap(), Some(U256::from(TEMPO_T7_BASE_FEE_CAP)));
    api.mine_one().await.unwrap();
    let first = provider.get_block(BlockId::number(1)).await.unwrap().unwrap();
    assert_eq!(first.header.base_fee_per_gas, Some(TEMPO_T7_BASE_FEE_CAP));
}

/// Mined parity traces keep calls to `0x0100` before T1C, where Tempo has no P256 precompile.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_mined_traces_use_hardfork_precompiles() {
    let p256 = address!("0x0000000000000000000000000000000000000100");
    let target = address!("0x000000000000000000000000000000000000beef");
    for (hardfork, frames) in
        [(TempoHardfork::T1B, vec![p256, target]), (TempoHardfork::T1C, vec![target])]
    {
        let config = NodeConfig::test_tempo().with_hardfork(Some(hardfork.into()));
        let (api, handle) = spawn(config).await;
        let provider = handle.http_provider();
        let from = handle.dev_accounts().next().unwrap();

        // STATICCALL to 0x0100 with a P256-sized input, then a zero-value CALL to 0xbeef.
        let caller = Address::repeat_byte(0x42);
        let code = "0x6020600060a060006101005afa506000600060006000600061beef5af15000";
        api.anvil_set_code(caller, code.parse().unwrap()).await.unwrap();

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
        let targets = traces[1..]
            .iter()
            .map(|trace| match &trace.action {
                Action::Call(call) => call.to,
                action => panic!("expected a call, got {action:?}"),
            })
            .collect::<Vec<_>>();
        assert_eq!(targets, frames, "{hardfork:?}");

        let replay = provider.trace_replay_transaction(hash).trace().await.unwrap();
        assert_eq!(replay.trace, traces, "{hardfork:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_consensus_mined_certificate_matches_block_hash() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let identity = tempo_consensus_identity(&provider).await;
    let latest: serde_json::Value =
        provider.client().request("consensus_getLatest", ()).await.unwrap();
    assert_eq!(latest, serde_json::json!({ "finalized": null, "notarized": null }));
    assert_tempo_missing(&provider, serde_json::json!("latest"), "certifications").await;
    assert_tempo_missing(&provider, serde_json::json!({ "height": 0 }), "certificate").await;
    assert_tempo_missing(&provider, serde_json::json!({ "height": 1 }), "certificate").await;
    let uppercase = provider
        .client()
        .request::<_, TempoCertifiedBlock>("consensus_getFinalization", ("Latest",))
        .await
        .unwrap_err();
    assert_eq!(uppercase.as_error_resp().unwrap().code, -32602);

    api.mine_one().await.unwrap();
    let finalization = tempo_finalization(&provider, 1).await;
    let block = provider.get_block_by_number(1.into()).await.unwrap().unwrap();

    assert_eq!(finalization.digest, block.header.hash);
    assert_eq!((finalization.epoch, finalization.view), (0, 1));
    assert_eq!((identity.participants, identity.quorum, identity.epoch_length), (1, 1, 21_600));
    assert_eq!(identity.identity.len(), 96);
    assert_tempo_certificate(&identity, &finalization);

    let latest: TempoCertifiedBlock =
        provider.client().request("consensus_getFinalization", ("latest",)).await.unwrap();
    assert_eq!(latest, finalization);
    let state: serde_json::Value =
        provider.client().request("consensus_getLatest", ()).await.unwrap();
    assert_eq!(state.get("notarized"), Some(&serde_json::Value::Null));
    let state = serde_json::from_value::<TempoConsensusState>(state).unwrap();
    assert_eq!(state.finalized.as_ref(), Some(&finalization));
    assert!(state.notarized.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_consensus_nonempty_native_block_body() {
    let (api, handle) = spawn(NodeConfig::test_tempo().with_no_mining(true)).await;
    let provider = handle.http_provider();
    let ws = crate::utils::connect_pubsub(&handle.ws_endpoint()).await;
    let mut events = subscriptions::subscribe(&ws).await;
    let accounts = handle.dev_accounts().collect::<Vec<_>>();
    let ethereum_hash: B256 = provider
        .client()
        .request(
            "eth_sendTransaction",
            (TransactionRequest::default().from(accounts[0]).to(accounts[2]).gas_limit(1_000_000),),
        )
        .await
        .unwrap();
    let tempo_hash: B256 = provider
        .client()
        .request(
            "eth_sendTransaction",
            (tempo_call_request(accounts[1], [tempo_transfer(accounts[2], U256::ONE)]),),
        )
        .await
        .unwrap();
    api.mine_one().await.unwrap();

    let identity = tempo_consensus_identity(&provider).await;
    let finalization = tempo_finalization(&provider, 1).await;
    assert_tempo_certificate(&identity, &finalization);
    assert_eq!(subscriptions::next_event(&mut events).await.certified, finalization);
    let transactions = &finalization.block.body.transactions;
    let mut transactions =
        transactions.iter().map(|tx| (tx.ty(), *tx.tx_hash())).collect::<Vec<_>>();
    transactions.sort_unstable();
    assert_eq!(transactions, [(2, ethereum_hash), (0x76, tempo_hash)]);

    api.mine_one().await.unwrap();
    provider.client().request::<_, serde_json::Value>("anvil_rollback", (1,)).await.unwrap();
    let latest: TempoCertifiedBlock =
        provider.client().request("consensus_getFinalization", ("latest",)).await.unwrap();
    assert_eq!(latest, finalization);
    assert_tempo_missing(&provider, serde_json::json!({ "height": 2 }), "certificate").await;
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TempoConsensusIdentity {
    identity: Bytes,
    proposer: B256,
    from_epoch: u64,
    epoch_length: u64,
    participants: u32,
    quorum: u32,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct TempoCertifiedBlock {
    epoch: u64,
    view: u64,
    digest: B256,
    certificate: String,
    block: tempo_primitives::Block,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TempoConsensusState {
    finalized: Option<TempoCertifiedBlock>,
    notarized: Option<TempoCertifiedBlock>,
}

async fn tempo_consensus_identity(provider: &RetryProvider) -> TempoConsensusIdentity {
    provider.client().request("anvil_tempoConsensusIdentity", ()).await.unwrap()
}

async fn tempo_finalization(provider: &RetryProvider, height: u64) -> TempoCertifiedBlock {
    provider
        .client()
        .request("consensus_getFinalization", (serde_json::json!({ "height": height }),))
        .await
        .unwrap()
}

fn assert_tempo_certificate(identity: &TempoConsensusIdentity, certified: &TempoCertifiedBlock) {
    let bytes = hex::decode(&certified.certificate).unwrap();
    assert_eq!(certified.certificate, hex::encode(&bytes));
    let mut cursor = commonware_codec::Copying(bytes.as_slice());
    assert_eq!(UInt::<u64>::read(&mut cursor).unwrap().0, certified.epoch);
    assert_eq!(UInt::<u64>::read(&mut cursor).unwrap().0, certified.view);
    let round_length = bytes.len() - cursor.0.len();
    assert_eq!(UInt::<u64>::read(&mut cursor).unwrap().0, certified.view - 1);
    assert_eq!(&cursor.0[..32], certified.digest.as_slice());
    cursor.0 = &cursor.0[32..];
    let proposal_length = bytes.len() - cursor.0.len();
    let vote = G1::read(&mut cursor).unwrap();
    let seed = G1::read(&mut cursor).unwrap();
    assert!(cursor.0.is_empty());
    let public = G2::decode(commonware_codec::Copying(identity.identity.as_ref())).unwrap();
    ops::verify_message::<MinSig>(&public, b"TEMPO_FINALIZE", &bytes[..proposal_length], &vote)
        .unwrap();
    ops::verify_message::<MinSig>(&public, b"TEMPO_SEED", &bytes[..round_length], &seed).unwrap();
    assert_eq!(certified.digest, certified.block.header.hash_slow());
    assert_eq!(
        calculate_transaction_root(&certified.block.body.transactions),
        certified.block.header.inner.transactions_root,
    );
    assert_eq!(
        certified.block.body.calculate_ommers_root(),
        certified.block.header.inner.ommers_hash,
    );
    assert_eq!(
        certified.block.body.calculate_withdrawals_root(),
        certified.block.header.inner.withdrawals_root,
    );
    if let Some(context) = &certified.block.header.consensus_context {
        assert_eq!(B256::from(context.proposer), identity.proposer);
        assert_eq!((context.epoch, context.view), (certified.epoch, certified.view));
        assert_eq!(context.parent_view, certified.view - 1);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_consensus_latest_survives_body_pruning_and_snapshot() {
    let (api, handle) = spawn(
        NodeConfig::test_tempo().with_no_mining(true).with_transaction_block_keeper(Some(0usize)),
    )
    .await;
    let provider = handle.http_provider();
    let accounts = handle.dev_accounts().collect::<Vec<_>>();
    provider
        .client()
        .request::<_, B256>(
            "eth_sendTransaction",
            (TransactionRequest::default().from(accounts[0]).to(accounts[1]).gas_limit(1_000_000),),
        )
        .await
        .unwrap();
    api.mine_one().await.unwrap();
    let identity = tempo_consensus_identity(&provider).await;
    let latest: TempoCertifiedBlock =
        provider.client().request("consensus_getFinalization", ("latest",)).await.unwrap();
    assert_eq!(latest.block.body.transactions.len(), 1);
    assert_tempo_certificate(&identity, &latest);
    assert_tempo_missing(&provider, serde_json::json!({ "height": 1 }), "block").await;

    let snapshot: U256 = provider.client().request("evm_snapshot", ()).await.unwrap();
    api.mine_one().await.unwrap();
    assert!(provider.client().request::<_, bool>("evm_revert", (snapshot,)).await.unwrap());
    let state: TempoConsensusState =
        provider.client().request("consensus_getLatest", ()).await.unwrap();
    assert_eq!(state.finalized.as_ref(), Some(&latest));
    provider.client().request::<_, serde_json::Value>("anvil_rollback", (0,)).await.unwrap();
    let retained: TempoCertifiedBlock =
        provider.client().request("consensus_getFinalization", ("latest",)).await.unwrap();
    assert_eq!(retained, latest);

    // Rewinding to an older pruned body cannot recover its complete cached copy.
    api.mine_one().await.unwrap();
    provider.client().request::<_, serde_json::Value>("anvil_rollback", (1,)).await.unwrap();
    for (method, params) in [
        ("consensus_getFinalization", serde_json::json!(["latest"])),
        ("consensus_getLatest", serde_json::json!([])),
    ] {
        let error =
            provider.client().request::<_, serde_json::Value>(method, params).await.unwrap_err();
        assert_eq!(
            serde_json::to_value(error.as_error_resp().unwrap()).unwrap(),
            serde_json::json!({
                "code": 503,
                "message": "the consensus subservice was not available, but the request can be retried later",
                "data": "block",
            }),
        );
    }

    api.mine_one().await.unwrap();
    let latest: TempoCertifiedBlock =
        provider.client().request("consensus_getFinalization", ("latest",)).await.unwrap();
    assert_eq!(latest.block.header.number(), 2);
    assert_tempo_certificate(&identity, &latest);
    let state: TempoConsensusState =
        provider.client().request("consensus_getLatest", ()).await.unwrap();
    assert_eq!(state.finalized.as_ref(), Some(&latest));

    provider.client().request::<_, serde_json::Value>("anvil_rollback", (2,)).await.unwrap();
    let state: TempoConsensusState =
        provider.client().request("consensus_getLatest", ()).await.unwrap();
    assert!(state.finalized.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_consensus_fork_rollback_reorg_and_reset() {
    let config = NodeConfig::test_tempo()
        .with_no_mining(true)
        .with_tempo_epoch_length(NonZeroU64::new(4))
        .with_hardfork(Some(TempoHardfork::T7.into()));
    let (source_api, source) = spawn(config.clone()).await;
    let source_provider = source.http_provider();
    let sender = source.dev_accounts().next().unwrap();
    let request = TransactionRequest::default()
        .from(sender)
        .to(Address::repeat_byte(0x33))
        .gas_limit(1_000_000);
    source_api.mine_one().await.unwrap();
    set_tempo_head_round(&source_api, 8896, 8870).await;
    source_provider.client().request::<_, B256>("eth_sendTransaction", (&request,)).await.unwrap();
    source_api.mine_one().await.unwrap();
    let parent = source_provider.get_block(2.into()).full().await.unwrap().unwrap();
    assert_eq!(parent.transactions.len(), 1);
    source_api.anvil_mine(Some(U256::from(2)), None).await.unwrap();
    let (api, handle) = spawn(
        config
            .with_eth_rpc_url(Some(source.http_endpoint()))
            .with_fork_block_number(Some(2u64))
            .with_tempo_consensus_seed(Some(B256::repeat_byte(0x42))),
    )
    .await;
    let provider = handle.http_provider();
    let identity = tempo_consensus_identity(&provider).await;
    assert_ne!(identity, tempo_consensus_identity(&source_provider).await);
    let ws = crate::utils::connect_pubsub(&handle.ws_endpoint()).await;
    let mut events = subscriptions::subscribe(&ws).await;
    source_api.mine_one().await.unwrap();
    let source_root = tempo_finalization(&source_provider, 2).await;
    let latest: TempoCertifiedBlock =
        provider.client().request("consensus_getFinalization", ("latest",)).await.unwrap();
    assert_eq!(latest, source_root);
    let nonce = provider.get_transaction_count(sender).await.unwrap();
    assert_eq!(nonce, 1);
    let snapshot: U256 = provider.client().request("evm_snapshot", ()).await.unwrap();
    let transaction =
        provider.client().request::<_, B256>("eth_sendTransaction", (&request,)).await.unwrap();
    api.mine_one().await.unwrap();
    assert!(provider.get_transaction_receipt(transaction).await.unwrap().unwrap().status());
    assert_eq!(provider.get_transaction_count(sender).await.unwrap(), nonce + 1);
    let local = assert_tempo_fork_round(&provider, &identity, 3, (0, 8898, 8897)).await;
    assert_eq!(local.block.header.parent_hash(), parent.header.hash);
    assert_eq!(subscriptions::next_event(&mut events).await.certified, local);
    assert!(provider.client().request::<_, bool>("evm_revert", (snapshot,)).await.unwrap());
    assert_eq!(provider.get_transaction_count(sender).await.unwrap(), nonce);
    provider.client().request::<_, B256>("eth_sendTransaction", (&request,)).await.unwrap();
    api.mine_one().await.unwrap();
    let restored = assert_tempo_fork_round(&provider, &identity, 3, (0, 8898, 8897)).await;
    assert_eq!(subscriptions::next_event(&mut events).await.certified, restored);
    assert_eq!(provider.get_transaction_count(sender).await.unwrap(), nonce + 1);

    provider.client().request::<_, serde_json::Value>("anvil_rollback", (1,)).await.unwrap();
    assert_eq!(provider.get_block(BlockId::latest()).full().await.unwrap().unwrap(), parent);
    assert_eq!(provider.get_transaction_count(sender).await.unwrap(), nonce);
    assert_tempo_missing(&provider, serde_json::json!({ "height": 3 }), "certificate").await;
    let latest: TempoCertifiedBlock =
        provider.client().request("consensus_getFinalization", ("latest",)).await.unwrap();
    assert_eq!(latest, source_root);
    api.mine_one().await.unwrap();
    let remined = assert_tempo_fork_round(&provider, &identity, 3, (0, 8898, 8897)).await;
    assert_eq!(remined.block.header.parent_hash(), parent.header.hash);
    assert_eq!(subscriptions::next_event(&mut events).await.certified, remined);

    api.anvil_set_coinbase(Address::repeat_byte(0x44)).await.unwrap();
    api.anvil_reorg(ReorgOptions { depth: 1, tx_block_pairs: Vec::new() }).await.unwrap();
    let replacement = assert_tempo_fork_round(&provider, &identity, 3, (0, 8898, 8897)).await;
    assert_ne!(replacement.digest, remined.digest);
    assert_eq!(replacement.block.header.parent_hash(), parent.header.hash);
    assert_eq!(subscriptions::next_event(&mut events).await.certified, replacement);

    api.anvil_reset(Some(Forking {
        json_rpc_url: Some(source.http_endpoint()),
        block_number: Some(4),
    }))
    .await
    .unwrap();
    let reset_root = tempo_finalization(&source.http_provider(), 3).await;
    assert_eq!(tempo_finalization(&provider, 3).await, reset_root);
    assert_eq!(tempo_consensus_identity(&provider).await.from_epoch, 1);
    api.mine_one().await.unwrap();
    let finalized = assert_tempo_fork_round(&provider, &identity, 5, (1, 2, 1)).await;
    assert_eq!(subscriptions::next_event(&mut events).await.certified, finalized);
    provider.client().request::<_, serde_json::Value>("anvil_rollback", (1,)).await.unwrap();
    let parent = source_provider.get_block(4.into()).full().await.unwrap().unwrap();
    assert_eq!(provider.get_block(BlockId::latest()).full().await.unwrap().unwrap(), parent);
    assert_tempo_missing(&provider, serde_json::json!({ "height": 5 }), "certificate").await;
    let latest: TempoCertifiedBlock =
        provider.client().request("consensus_getFinalization", ("latest",)).await.unwrap();
    assert_eq!(latest, tempo_finalization(&source_provider, 4).await);
    api.mine_one().await.unwrap();
    let remined = assert_tempo_fork_round(&provider, &identity, 5, (1, 2, 1)).await;
    assert_eq!(remined.block.header.parent_hash(), parent.header.hash);
    assert_eq!(subscriptions::next_event(&mut events).await.certified, remined);

    api.anvil_reset(Some(Forking {
        json_rpc_url: Some(source.http_endpoint()),
        block_number: Some(2),
    }))
    .await
    .unwrap();
    api.mine_one().await.unwrap();
    let finalized = assert_tempo_fork_round(&provider, &identity, 3, (0, 8898, 8897)).await;
    assert_eq!(subscriptions::next_event(&mut events).await.certified, finalized);
    api.mine_one().await.unwrap();
    let finalized = assert_tempo_fork_round(&provider, &identity, 4, (1, 1, 0)).await;
    assert_eq!(subscriptions::next_event(&mut events).await.certified, finalized);
    api.anvil_reset(None).await.unwrap();
    api.mine_one().await.unwrap();
    let finalized = assert_tempo_fork_round(&provider, &identity, 1, (0, 1, 0)).await;
    assert_eq!(subscriptions::next_event(&mut events).await.certified, finalized);
    assert!(tokio::time::timeout(Duration::from_millis(100), events.recv_result()).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_consensus_fork_transaction_replay_keeps_skipped_views() {
    let config = NodeConfig::test_tempo()
        .with_no_mining(true)
        .with_hardfork(Some(TempoHardfork::T4.into()))
        .with_tempo_epoch_length(NonZeroU64::new(6));
    let (source_api, source) = spawn(config.clone()).await;
    source_api.mine_one().await.unwrap();
    let anchor = set_tempo_head_round(&source_api, 8896, 8870).await;

    let source_provider = source.http_provider();
    let sender = source.dev_accounts().next().unwrap();
    let mut hashes = Vec::new();
    for nonce in 0..2 {
        let transaction = TransactionRequest::default()
            .from(sender)
            .to(Address::repeat_byte(0x33))
            .nonce(nonce)
            .gas_limit(1_000_000);
        let hash = source_provider
            .client()
            .request::<_, B256>("eth_sendTransaction", (transaction,))
            .await
            .unwrap();
        hashes.push(hash);
    }
    source_api.mine_one().await.unwrap();
    for hash in &hashes {
        let receipt = source_provider.get_transaction_receipt(*hash).await.unwrap().unwrap();
        assert!(receipt.status());
        assert_eq!(receipt.block_number, Some(2));
    }

    for hardfork in [TempoHardfork::T3, TempoHardfork::T4] {
        let (api, handle) = spawn(
            config
                .clone()
                .with_hardfork(Some(hardfork.into()))
                .with_eth_rpc_url(Some(source.http_endpoint()))
                .with_fork_transaction_hash(Some(hashes[1])),
        )
        .await;
        let provider = handle.http_provider();
        assert_eq!(api.backend.tempo_hardfork(), hardfork);
        let prefix = api.backend.get_block(2).unwrap();
        let context = prefix.header.as_tempo().unwrap().consensus_context;
        assert_eq!(
            context.map(|context| (context.epoch, context.view, context.parent_view)),
            hardfork.is_t4().then_some((0, 8897, 8896)),
        );
        assert_eq!(prefix.header.parent_hash(), anchor.hash_slow());
        assert_eq!(prefix.body.transactions.iter().map(|tx| tx.hash()).collect::<Vec<_>>(), hashes);
        assert_eq!(provider.get_transaction_count(sender).await.unwrap(), 2);
        assert_tempo_missing(&provider, serde_json::json!({ "height": 2 }), "certificate").await;

        api.mine_one().await.unwrap();
        let identity = tempo_consensus_identity(&provider).await;
        let certified = tempo_finalization(&provider, 3).await;
        assert_eq!(certified.block.header.consensus_context.is_some(), hardfork.is_t4());
        assert_eq!(certified.block.header.parent_hash(), prefix.header.hash_slow());
        assert_tempo_certificate(&identity, &certified);
        assert_eq!((certified.epoch, certified.view), (0, 8898));
    }
}

async fn assert_tempo_fork_round(
    provider: &RetryProvider,
    identity: &TempoConsensusIdentity,
    height: u64,
    round: (u64, u64, u64),
) -> TempoCertifiedBlock {
    let certified = tempo_finalization(provider, height).await;
    let context = certified.block.header.consensus_context.unwrap();
    assert_eq!((context.epoch, context.view, context.parent_view), round);
    assert_tempo_certificate(identity, &certified);
    certified
}

async fn set_tempo_head_round(
    api: &EthApi<FoundryNetwork>,
    view: u64,
    parent_view: u64,
) -> TempoHeader {
    let mut state = api.serialized_state(false).await.unwrap();
    let height = state.best_block_number.unwrap();
    let block = state.blocks.iter_mut().find(|block| block.header.number() == height).unwrap();
    let mut anchor = block.header.as_tempo().unwrap().clone();
    let context = anchor.consensus_context.as_mut().unwrap();
    context.view = view;
    context.parent_view = parent_view;
    block.header = anchor.clone().into();
    api.anvil_load_state(serde_json::to_vec(&state).unwrap().into()).await.unwrap();
    anchor
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_fork_startup_rejects_invalid_root() {
    let config = NodeConfig::test_tempo().with_no_mining(true);
    let (source_api, source) = spawn(config.clone()).await;
    source_api.mine_one().await.unwrap();
    let url = spawn_rpc_proxy_mapping_method(source.http_endpoint(), "eth_getBlockByHash", {
        move |_, mut result| {
            // Block 1 never reaches 999 ms, so this always changes the header hash.
            result["timestampMillisPart"] = serde_json::json!("0x3e7");
            result
        }
    })
    .await;
    let error = try_spawn(config.with_eth_rpc_url(Some(url)).with_fork_block_number(Some(1u64)))
        .await
        .err()
        .expect("a fork root with an invalid native header hash must fail startup");
    assert_eq!(
        error.to_string(),
        "Internal error: \"Fork root header does not match its pinned hash\""
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_consensus_fork_rejects_missing_context_without_resetting_live_state() {
    let config =
        NodeConfig::test_tempo().with_no_mining(true).with_tempo_epoch_length(NonZeroU64::new(6));
    let (source_api, source) = spawn(config.clone()).await;
    source_api.anvil_mine(Some(U256::from(6)), None).await.unwrap();
    let root: serde_json::Value = source
        .http_provider()
        .client()
        .request("eth_getBlockByNumber", ("0x6", true))
        .await
        .unwrap();
    let (api, handle) = spawn(config.clone()).await;
    let provider = handle.http_provider();
    api.mine_one().await.unwrap();
    let before = serde_json::to_value(api.serialized_state(false).await.unwrap()).unwrap();
    let finalized = tempo_finalization(&provider, 1).await;
    let identity = tempo_consensus_identity(&provider).await;

    let mut native: TempoHeader = serde_json::from_value(root.clone()).unwrap();
    native.consensus_context = None;
    let mut response = root;
    response["consensusContext"] = serde_json::Value::Null;
    response["hash"] = serde_json::to_value(native.hash_slow()).unwrap();
    let (endpoint, _) = spawn_rpc_proxy_canned_method(
        source.http_endpoint(),
        "eth_getBlockByNumber",
        response.clone(),
    )
    .await;
    let (endpoint, _) =
        spawn_rpc_proxy_canned_method(endpoint, "eth_getBlockByHash", response).await;
    let error = try_spawn(
        config.clone().with_eth_rpc_url(Some(endpoint.clone())).with_fork_block_number(Some(6u64)),
    )
    .await
    .err()
    .expect("a non-genesis fork root without consensus context must fail startup");
    let expected = "Internal error: \"Tempo fork root is missing consensus context\"";
    assert_eq!(error.to_string(), expected);

    let error = api
        .anvil_reset(Some(Forking { json_rpc_url: Some(endpoint), block_number: Some(6) }))
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), expected);
    assert_eq!(serde_json::to_value(api.serialized_state(false).await.unwrap()).unwrap(), before);
    assert_eq!(tempo_finalization(&provider, 1).await, finalized);
    assert_eq!(tempo_consensus_identity(&provider).await, identity);
    api.mine_one().await.unwrap();
    assert_tempo_fork_round(&provider, &identity, 2, (0, 2, 1)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_consensus_fork_rejects_incompatible_epoch_length() {
    let config = NodeConfig::test_tempo().with_no_mining(true);
    let (source_api, source) =
        spawn(config.clone().with_tempo_epoch_length(NonZeroU64::new(6))).await;
    source_api.anvil_mine(Some(U256::from(6)), None).await.unwrap();
    let method = "anvil_tempoConsensusIdentity";
    let unsupported =
        spawn_rpc_proxy_method_not_found_before(source.http_endpoint(), method, usize::MAX).await;
    let (misreported, _) = spawn_rpc_proxy_canned_method(
        source.http_endpoint(),
        method,
        serde_json::json!({ "epochLength": 3 }),
    )
    .await;
    let rejected = spawn_rpc_proxy_rejecting_method_after(source.http_endpoint(), method, 0).await;
    for (endpoint, explicit, expected) in [
        (
            source.http_endpoint(),
            NonZeroU64::new(3),
            "Internal error: \"expected Tempo consensus anchor epoch 2, got 1 (epoch length 3 from --tempo.epoch-length); set --tempo.epoch-length to match the fork source\"",
        ),
        (
            misreported,
            None,
            "Internal error: \"expected Tempo consensus anchor epoch 2, got 1 (epoch length 3 from the fork source); set --tempo.epoch-length to match the fork source\"",
        ),
        (
            unsupported,
            None,
            "Internal error: \"expected Tempo consensus anchor epoch 0, got 1 (epoch length 21600 from the default); set --tempo.epoch-length to match the fork source\"",
        ),
        (rejected, None, "failed to read Tempo epoch length from anvil_tempoConsensusIdentity"),
    ] {
        let error = try_spawn(
            config
                .clone()
                .with_tempo_epoch_length(explicit)
                .with_eth_rpc_url(Some(endpoint))
                .with_fork_block_number(Some(6u64)),
        )
        .await
        .err()
        .expect("the fork anchor must match the effective epoch length");
        assert_eq!(error.to_string(), expected);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_consensus_fork_forwards_only_pinned_history() {
    let config = NodeConfig::test_tempo().with_no_mining(true);
    let (source_api, source) = spawn(config.clone()).await;
    let source_provider = source.http_provider();
    source_api.mine_one().await.unwrap();
    let accounts = source.dev_accounts().collect::<Vec<_>>();
    source_provider
        .client()
        .request::<_, B256>(
            "eth_sendTransaction",
            (TransactionRequest::default().from(accounts[0]).to(accounts[1]).gas_limit(1_000_000),),
        )
        .await
        .unwrap();
    source_api.mine_one().await.unwrap();
    let historical = tempo_finalization(&source_provider, 1).await;
    let root = tempo_finalization(&source_provider, 2).await;
    assert_eq!(root.block.body.transactions.len(), 1);
    let (api, handle) = spawn(
        config
            .clone()
            .with_eth_rpc_url(Some(source.http_endpoint()))
            .with_fork_block_number(Some(2u64))
            .with_tempo_consensus_seed(Some(B256::repeat_byte(0x42))),
    )
    .await;
    let provider = handle.http_provider();
    source_api.anvil_mine(Some(U256::from(2)), None).await.unwrap();
    assert_eq!(tempo_finalization(&provider, 1).await, historical);
    assert_eq!(tempo_finalization(&provider, 2).await, root);
    let latest: TempoCertifiedBlock =
        provider.client().request("consensus_getFinalization", ("latest",)).await.unwrap();
    assert_eq!(latest, root);
    let state: TempoConsensusState =
        provider.client().request("consensus_getLatest", ()).await.unwrap();
    assert_eq!(state.finalized, Some(root));
    assert!(state.notarized.is_none());
    assert_tempo_missing(&provider, serde_json::json!({ "height": 3 }), "certificate").await;

    api.mine_one().await.unwrap();
    let local = tempo_finalization(&provider, 3).await;
    assert_ne!(local.digest, tempo_finalization(&source_provider, 3).await.digest);
    assert_tempo_certificate(&tempo_consensus_identity(&provider).await, &local);
    let latest: TempoCertifiedBlock =
        provider.client().request("consensus_getFinalization", ("latest",)).await.unwrap();
    assert_eq!(latest, local);
    assert_eq!(tempo_finalization(&provider, 1).await, historical);

    let (replacement_api, replacement) =
        spawn(config.with_tempo_consensus_seed(Some(B256::repeat_byte(0x24)))).await;
    replacement_api.anvil_mine(Some(U256::from(4)), None).await.unwrap();
    let replacement_provider = replacement.http_provider();
    api.anvil_reset(Some(Forking {
        json_rpc_url: Some(replacement.http_endpoint()),
        block_number: Some(4),
    }))
    .await
    .unwrap();
    let replacement_third = tempo_finalization(&replacement_provider, 3).await;
    assert_ne!(replacement_third.digest, local.digest);
    assert_eq!(tempo_finalization(&provider, 3).await, replacement_third);
    let latest: TempoCertifiedBlock =
        provider.client().request("consensus_getFinalization", ("latest",)).await.unwrap();
    assert_eq!(latest, tempo_finalization(&replacement_provider, 4).await);

    api.anvil_reset(None).await.unwrap();
    assert_tempo_missing(&provider, serde_json::json!({ "height": 1 }), "certificate").await;
    let state: TempoConsensusState =
        provider.client().request("consensus_getLatest", ()).await.unwrap();
    assert!(state.finalized.is_none());
    assert!(state.notarized.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_consensus_fork_keeps_pruned_local_certificates_authoritative() {
    let config = NodeConfig::test_tempo().with_no_mining(true);
    let (source_api, source) = spawn(config.clone()).await;
    source_api.anvil_mine(Some(U256::from(3)), None).await.unwrap();
    let upstream: serde_json::Value = source
        .http_provider()
        .client()
        .request("consensus_getFinalization", (serde_json::json!({ "height": 3 }),))
        .await
        .unwrap();
    let (endpoint, calls) = spawn_rpc_proxy_canned_method(
        source.http_endpoint(),
        "consensus_getFinalization",
        upstream,
    )
    .await;
    let (api, handle) = spawn(
        config
            .with_eth_rpc_url(Some(endpoint))
            .with_fork_block_number(Some(2u64))
            .with_transaction_block_keeper(Some(0usize))
            .with_tempo_consensus_seed(Some(B256::repeat_byte(0x42))),
    )
    .await;
    let provider = handle.http_provider();
    let accounts = handle.dev_accounts().collect::<Vec<_>>();
    provider
        .client()
        .request::<_, B256>(
            "eth_sendTransaction",
            (TransactionRequest::default().from(accounts[0]).to(accounts[1]).gas_limit(1_000_000),),
        )
        .await
        .unwrap();
    api.mine_one().await.unwrap();
    assert_tempo_missing(&provider, serde_json::json!({ "height": 3 }), "block").await;
    let latest: TempoCertifiedBlock =
        provider.client().request("consensus_getFinalization", ("latest",)).await.unwrap();
    assert_eq!(latest.block.body.transactions.len(), 1);
    assert_tempo_certificate(&tempo_consensus_identity(&provider).await, &latest);
    assert_eq!(calls.load(Ordering::Relaxed), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_consensus_fork_rejects_invalid_upstream_blocks() {
    let config = NodeConfig::test_tempo().with_no_mining(true);
    let (source_api, source) = spawn(config.clone()).await;
    let accounts = source.dev_accounts().collect::<Vec<_>>();
    source
        .http_provider()
        .client()
        .request::<_, B256>(
            "eth_sendTransaction",
            (TransactionRequest::default().from(accounts[0]).to(accounts[1]).gas_limit(1_000_000),),
        )
        .await
        .unwrap();
    source_api.mine_one().await.unwrap();
    let upstream = source
        .http_provider()
        .client()
        .request::<_, anvil::eth::tempo_consensus::TempoCertifiedBlock>(
            "consensus_getFinalization",
            (serde_json::json!({ "height": 1 }),),
        )
        .await
        .unwrap();
    assert_eq!(upstream.block.body.transactions.len(), 1);

    for corruption in 0..6 {
        let mut certified = upstream.clone();
        match corruption {
            0 => certified.block.header.inner.number += 1,
            1 => certified.finalization.digest = B256::repeat_byte(0x44),
            2 => {
                certified.block.header.inner.extra_data = bytes!("1234");
                certified.finalization.digest = certified.block.header.hash_slow();
            }
            3 => certified.block.body.transactions.clear(),
            4 => certified.block.body.ommers.push(Default::default()),
            _ => certified.block.body.withdrawals = None,
        }
        let (endpoint, _) = spawn_rpc_proxy_canned_method(
            source.http_endpoint(),
            "consensus_getFinalization",
            serde_json::to_value(certified).unwrap(),
        )
        .await;
        let (_, handle) = spawn(
            config.clone().with_eth_rpc_url(Some(endpoint)).with_fork_block_number(Some(1u64)),
        )
        .await;
        assert_tempo_missing(
            &handle.http_provider(),
            serde_json::json!({ "height": 1 }),
            "upstream finalization does not match the pinned fork history",
        )
        .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_consensus_fork_preserves_upstream_errors() {
    let config = NodeConfig::test_tempo().with_no_mining(true);
    let (source_api, source) = spawn(config.clone()).await;
    source_api.mine_one().await.unwrap();
    for (code, message) in [
        (204, "the requested content was not available"),
        (503, "the consensus subservice was not available, but the request can be retried later"),
    ] {
        let expected = serde_json::json!({ "code": code, "message": message, "data": { "height": 1, "content": "certificate" } });
        let response_error = expected.clone();
        let (endpoint, proxy) = spawn_tempo_consensus_proxy(source.http_endpoint(), move |request| {
            let error = response_error.clone();
            async move {
                Some(serde_json::json!({ "jsonrpc": "2.0", "id": request["id"], "error": error }))
            }
        }).await;
        let (_, handle) = spawn(
            config.clone().with_eth_rpc_url(Some(endpoint)).with_fork_block_number(Some(1u64)),
        )
        .await;
        let provider = handle.http_provider();
        for (method, params) in [
            ("consensus_getFinalization", serde_json::json!([{ "height": 1 }])),
            ("consensus_getFinalization", serde_json::json!(["latest"])),
            ("consensus_getLatest", serde_json::json!([])),
        ] {
            let error = provider
                .client()
                .request::<_, serde_json::Value>(method, params)
                .await
                .unwrap_err();
            assert_eq!(serde_json::to_value(error.as_error_resp().unwrap()).unwrap(), expected);
        }
        proxy.abort();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_consensus_fork_reset_does_not_wait_for_upstream() {
    let config = NodeConfig::test_tempo().with_no_mining(true);
    let (source_api, source) = spawn(config.clone()).await;
    source_api.mine_one().await.unwrap();
    let root = tempo_finalization(&source.http_provider(), 1).await;
    for latest in [false, true] {
        let reached = Arc::new(Notify::new());
        let resume = Arc::new(Notify::new());
        let (endpoint, proxy) = spawn_tempo_consensus_proxy(source.http_endpoint(), {
            let reached = reached.clone();
            let resume = resume.clone();
            move |_| {
                let reached = reached.clone();
                let resume = resume.clone();
                async move {
                    reached.notify_one();
                    resume.notified().await;
                    None
                }
            }
        })
        .await;
        let (api, handle) = spawn(
            config.clone().with_eth_rpc_url(Some(endpoint)).with_fork_block_number(Some(1u64)),
        )
        .await;
        let provider = handle.http_provider();
        let pending_provider = provider.clone();
        let pending = tokio::spawn(async move {
            if latest {
                let state: TempoConsensusState =
                    pending_provider.client().request("consensus_getLatest", ()).await.unwrap();
                state.finalized.unwrap()
            } else {
                tempo_finalization(&pending_provider, 1).await
            }
        });
        tokio::time::timeout(Duration::from_secs(10), reached.notified()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), api.anvil_reset(None))
            .await
            .unwrap()
            .unwrap();
        let state: TempoConsensusState =
            provider.client().request("consensus_getLatest", ()).await.unwrap();
        assert!(state.finalized.is_none());
        resume.notify_one();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(10), pending).await.unwrap().unwrap(),
            root
        );
        assert_tempo_missing(&provider, serde_json::json!({ "height": 1 }), "certificate").await;
        proxy.abort();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_consensus_fork_rejects_conflicting_imported_history() {
    let config = NodeConfig::test_tempo().with_no_mining(true);
    let (source_api, source) = spawn(config.clone()).await;
    source_api.anvil_mine(Some(U256::from(3)), None).await.unwrap();
    let source_provider = source.http_provider();
    let historical = tempo_finalization(&source_provider, 1).await;
    let root = tempo_finalization(&source_provider, 2).await;
    let (_, handle) = spawn(
        config
            .clone()
            .with_eth_rpc_url(Some(source.http_endpoint()))
            .with_fork_block_number(Some(2u64)),
    )
    .await;
    let provider = handle.http_provider();

    // Importing matching history still permits upstream certificates for known canonical blocks.
    let saved: Bytes = source_provider.client().request("anvil_dumpState", ()).await.unwrap();
    assert!(provider.client().request::<_, bool>("anvil_loadState", (saved,)).await.unwrap());
    assert_eq!(provider.get_block_number().await.unwrap(), 3);
    assert_eq!(tempo_finalization(&provider, 1).await, historical);
    assert_eq!(tempo_finalization(&provider, 2).await, root);

    let (replacement_api, replacement) = spawn(config).await;
    replacement_api.anvil_set_coinbase(Address::repeat_byte(0x33)).await.unwrap();
    replacement_api.anvil_mine(Some(U256::from(3)), None).await.unwrap();
    let replacement_provider = replacement.http_provider();
    let saved: Bytes = replacement_provider.client().request("anvil_dumpState", ()).await.unwrap();
    assert!(provider.client().request::<_, bool>("anvil_loadState", (saved,)).await.unwrap());

    // A higher imported head can replace canonical history without changing the fork provider.
    for (height, original) in [(1, historical), (2, root)] {
        let imported = tempo_finalization(&replacement_provider, height).await;
        let canonical = provider.get_block_by_number(height.into()).await.unwrap().unwrap();
        assert_eq!(canonical.header.hash, imported.digest);
        assert_ne!(canonical.header.hash, original.digest);
    }
    for (method, params) in [
        ("consensus_getFinalization", serde_json::json!([{ "height": 1 }])),
        ("consensus_getFinalization", serde_json::json!([{ "height": 2 }])),
        ("consensus_getFinalization", serde_json::json!(["latest"])),
        ("consensus_getLatest", serde_json::json!([])),
    ] {
        let error =
            provider.client().request::<_, serde_json::Value>(method, params).await.unwrap_err();
        assert_eq!(
            serde_json::to_value(error.as_error_resp().unwrap()).unwrap(),
            serde_json::json!({
                "code": 503,
                "message": "the consensus subservice was not available, but the request can be retried later",
                "data": "upstream finalization does not match the pinned fork history",
            }),
        );
    }
}

async fn spawn_tempo_consensus_proxy<F, Fut>(
    endpoint: String,
    intercept: F,
) -> (String, tokio::task::JoinHandle<()>)
where
    F: Fn(serde_json::Value) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Option<serde_json::Value>> + Send,
{
    let client = reqwest::Client::new();
    let intercept = Arc::new(intercept);
    let router = Router::new().route(
        "/",
        post(move |Json(request): Json<serde_json::Value>| {
            let client = client.clone();
            let endpoint = endpoint.clone();
            let intercept = intercept.clone();
            async move {
                if request["method"] == "consensus_getFinalization"
                    && let Some(response) = intercept(request.clone()).await
                {
                    return Json(response);
                }
                Json(
                    client
                        .post(endpoint)
                        .json(&request)
                        .send()
                        .await
                        .unwrap()
                        .json::<serde_json::Value>()
                        .await
                        .unwrap(),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let proxy = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (format!("http://{address}"), proxy)
}

async fn assert_tempo_missing(provider: &RetryProvider, query: serde_json::Value, data: &str) {
    let error = provider
        .client()
        .request::<_, TempoCertifiedBlock>("consensus_getFinalization", (query,))
        .await
        .unwrap_err();
    assert_eq!(
        serde_json::to_value(error.as_error_resp().unwrap()).unwrap(),
        serde_json::json!({
            "code": 503,
            "message": "the consensus subservice was not available, but the request can be retried later",
            "data": data,
        }),
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_consensus_context_obeys_hardfork_boundary() {
    for hardfork in [TempoHardfork::T3, TempoHardfork::T4] {
        let (api, handle) = spawn(
            NodeConfig::test_tempo()
                .with_hardfork(Some(hardfork.into()))
                .with_tempo_epoch_length(NonZeroU64::new(3)),
        )
        .await;
        let provider = handle.http_provider();
        let identity = tempo_consensus_identity(&provider).await;
        for height in 1..=3 {
            api.mine_one().await.unwrap();
            let finalization = tempo_finalization(&provider, height).await;
            assert_eq!(finalization.block.header.consensus_context.is_some(), hardfork.is_t4());
            assert_tempo_certificate(&identity, &finalization);
            if height == 2 {
                let outcome = OnchainDkgOutcome::decode(commonware_codec::Copying(
                    finalization.block.header.extra_data().as_ref(),
                ))
                .unwrap();
                assert_eq!(outcome.epoch, 1);
                assert_eq!(
                    outcome.network_identity().encode().as_ref(),
                    identity.identity.as_ref()
                );
            } else {
                assert!(finalization.block.header.extra_data().is_empty());
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_consensus_rejects_ethereum_network() {
    let (_, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    for (method, params) in [
        ("consensus_getFinalization", serde_json::json!(["latest"])),
        ("consensus_getLatest", serde_json::json!([])),
        ("anvil_tempoConsensusIdentity", serde_json::json!([])),
        ("anvil_tempoRotateConsensusIdentity", serde_json::json!([])),
    ] {
        let error =
            provider.client().request::<_, serde_json::Value>(method, params).await.unwrap_err();
        assert_eq!(
            serde_json::to_value(error.as_error_resp().unwrap()).unwrap(),
            serde_json::json!({
                "code": -32602,
                "message": "Tempo consensus is only available on the Tempo network",
                "data": null,
            }),
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_consensus_rollback_reorg_and_reset_without_rotation() {
    assert_tempo_consensus_rollback_reorg_and_reset(false).await;
}

async fn assert_tempo_consensus_rollback_reorg_and_reset(rotate: bool) {
    let (api, handle) =
        spawn(NodeConfig::test_tempo().with_tempo_epoch_length(NonZeroU64::new(3))).await;
    let provider = handle.http_provider();
    let initial = tempo_consensus_identity(&provider).await;
    let rotated = if rotate { tempo_rotate_identity(&provider).await } else { initial.clone() };
    api.anvil_mine(Some(U256::from(7)), None).await.unwrap();
    let first = tempo_finalization(&provider, 1).await;
    provider.client().request::<_, serde_json::Value>("anvil_rollback", (6,)).await.unwrap();
    assert_eq!(tempo_finalization(&provider, 1).await, first);
    assert_tempo_missing(&provider, serde_json::json!({ "height": 7 }), "certificate").await;
    assert_eq!(tempo_consensus_identity(&provider).await, initial);
    api.anvil_mine(Some(U256::from(5)), None).await.unwrap();
    let original = tempo_finalization(&provider, 6).await;
    assert_tempo_certificate(&rotated, &original);

    api.anvil_set_coinbase(Address::repeat_byte(0x33)).await.unwrap();
    api.anvil_reorg(ReorgOptions { depth: 5, tx_block_pairs: Vec::new() }).await.unwrap();
    assert_eq!(tempo_finalization(&provider, 1).await, first);
    let replacement = tempo_finalization(&provider, 6).await;
    assert_ne!(replacement.digest, original.digest);
    let latest: TempoCertifiedBlock =
        provider.client().request("consensus_getFinalization", ("latest",)).await.unwrap();
    assert_eq!(latest, replacement);
    for (height, identity) in [(2, &initial), (5, &initial), (6, &rotated)] {
        let finalization = tempo_finalization(&provider, height).await;
        assert_tempo_certificate(identity, &finalization);
    }

    provider.client().request::<_, serde_json::Value>("anvil_reset", ()).await.unwrap();
    assert_tempo_missing(&provider, serde_json::json!("latest"), "certifications").await;
    assert_tempo_missing(&provider, serde_json::json!({ "height": 1 }), "certificate").await;
    assert_eq!(tempo_consensus_identity(&provider).await, initial);
    if rotate {
        assert_eq!(tempo_rotate_identity(&provider).await, rotated);
    }
    api.mine_one().await.unwrap();
    assert_tempo_certificate(&initial, &tempo_finalization(&provider, 1).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_consensus_imports_preserve_snapshots_and_unsigned_anchors() {
    let (api, handle) =
        spawn(NodeConfig::test_tempo().with_tempo_epoch_length(NonZeroU64::new(3))).await;
    let provider = handle.http_provider();
    let initial = tempo_consensus_identity(&provider).await;
    api.mine_one().await.unwrap();
    let saved: Bytes = provider.client().request("anvil_dumpState", ()).await.unwrap();
    api.anvil_mine(Some(U256::from(2)), None).await.unwrap();
    let current = tempo_finalization(&provider, 3).await;
    assert_tempo_certificate(&initial, &current);
    let old_snapshot: U256 = provider.client().request("evm_snapshot", ()).await.unwrap();
    let before = api.serialized_state(false).await.unwrap();
    let mut invalid = before.clone();
    invalid.best_block_number = Some(99);
    let invalid = Bytes::from(serde_json::to_vec(&invalid).unwrap());
    api.anvil_load_state(invalid).await.unwrap_err();

    let mut invalid = before.clone();
    let account = handle.dev_accounts().next().unwrap();
    invalid.accounts.get_mut(&account).unwrap().balance += U256::ONE;
    let head = invalid.blocks.iter_mut().find(|block| block.header.number() == 3).unwrap();
    let mut header = head.header.as_tempo().unwrap().clone();
    let context = header.consensus_context.as_mut().unwrap();
    context.parent_view = context.view;
    head.header = header.into();
    let error =
        api.anvil_load_state(serde_json::to_vec(&invalid).unwrap().into()).await.unwrap_err();
    assert_eq!(error.to_string(), "Internal error: \"invalid Tempo consensus context\"");
    let before = serde_json::to_value(before).unwrap();
    assert_eq!(serde_json::to_value(api.serialized_state(false).await.unwrap()).unwrap(), before);
    assert_eq!(provider.get_block_number().await.unwrap(), 3);
    assert_eq!(tempo_finalization(&provider, 3).await, current);
    assert_eq!(tempo_consensus_identity(&provider).await, initial);

    assert!(provider.client().request::<_, bool>("evm_revert", (old_snapshot,)).await.unwrap());
    assert_eq!(serde_json::to_value(api.serialized_state(false).await.unwrap()).unwrap(), before);
    let old_snapshot: U256 = provider.client().request("evm_snapshot", ()).await.unwrap();
    assert!(provider.client().request::<_, bool>("anvil_loadState", (saved,)).await.unwrap());
    assert_eq!(provider.get_block_number().await.unwrap(), 1);
    assert_tempo_missing(&provider, serde_json::json!("latest"), "certifications").await;
    assert_tempo_missing(&provider, serde_json::json!({ "height": 1 }), "certificate").await;
    assert_tempo_missing(&provider, serde_json::json!({ "height": 3 }), "certificate").await;
    assert_eq!(tempo_consensus_identity(&provider).await, initial);
    assert!(provider.client().request::<_, bool>("evm_revert", (old_snapshot,)).await.unwrap());
    assert_eq!(provider.get_block_number().await.unwrap(), 3);
    let latest: TempoConsensusState =
        provider.client().request("consensus_getLatest", ()).await.unwrap();
    assert!(latest.finalized.is_none());
    assert!(latest.notarized.is_none());
    assert_tempo_missing(&provider, serde_json::json!("latest"), "certifications").await;
    assert_tempo_missing(&provider, serde_json::json!({ "height": 3 }), "certificate").await;
    let snapshot: U256 = provider.client().request("evm_snapshot", ()).await.unwrap();
    api.mine_one().await.unwrap();
    assert_tempo_certificate(&initial, &tempo_finalization(&provider, 4).await);
    assert!(provider.client().request::<_, bool>("evm_revert", (snapshot,)).await.unwrap());
    assert_eq!(provider.get_block_number().await.unwrap(), 3);
    assert_tempo_missing(&provider, serde_json::json!("latest"), "certifications").await;
}

async fn tempo_rotate_identity(provider: &RetryProvider) -> TempoConsensusIdentity {
    provider.client().request("anvil_tempoRotateConsensusIdentity", ()).await.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_consensus_rotation_after_boundary_waits_for_full_dkg() {
    let (api, handle) =
        spawn(NodeConfig::test_tempo().with_tempo_epoch_length(NonZeroU64::new(3))).await;
    let provider = handle.http_provider();
    let initial = tempo_consensus_identity(&provider).await;
    api.anvil_mine(Some(U256::from(2)), None).await.unwrap();
    let published = tempo_finalization(&provider, 2).await;
    let ws = crate::utils::connect_pubsub(&handle.ws_endpoint()).await;
    let mut events = subscriptions::subscribe(&ws).await;
    let rotated = tempo_rotate_identity(&provider).await;
    assert_eq!(rotated.from_epoch, 3);
    assert_ne!(rotated.identity, initial.identity);
    assert_eq!(tempo_finalization(&provider, 2).await, published);
    for height in 3..=8 {
        api.mine_one().await.unwrap();
        let finalized = tempo_finalization(&provider, height).await;
        assert_tempo_certificate(&initial, &finalized);
        assert_eq!(tempo_consensus_identity(&provider).await, initial);
        assert_eq!(subscriptions::next_event(&mut events).await.certified, finalized);
    }
    let boundary = tempo_finalization(&provider, 5).await;
    let ceremony = OnchainDkgOutcome::decode(commonware_codec::Copying(
        boundary.block.header.extra_data().as_ref(),
    ))
    .unwrap();
    assert_eq!(ceremony.epoch, 2);
    assert!(ceremony.is_next_full_dkg);
    assert_eq!(ceremony.network_identity().encode().as_ref(), initial.identity.as_ref());
    assert_ne!(ceremony.next_players, *ceremony.output.players());
    let boundary = tempo_finalization(&provider, 8).await;
    let outcome = OnchainDkgOutcome::decode(commonware_codec::Copying(
        boundary.block.header.extra_data().as_ref(),
    ))
    .unwrap();
    assert_eq!(outcome.epoch, 3);
    assert!(!outcome.is_next_full_dkg);
    assert_eq!(outcome.network_identity().encode().as_ref(), rotated.identity.as_ref());
    assert_eq!(ceremony.next_players, *outcome.output.players());
    assert_eq!(outcome.next_players, *outcome.output.players());
    assert_eq!(tempo_consensus_identity(&provider).await, initial);
    api.mine_one().await.unwrap();
    let finalized = tempo_finalization(&provider, 9).await;
    assert_tempo_certificate(&rotated, &finalized);
    assert_eq!(subscriptions::next_event(&mut events).await.certified, finalized);
    assert_eq!(tempo_consensus_identity(&provider).await, rotated);
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_consensus_rotation_rollback_reorg_and_reset() {
    assert_tempo_consensus_rollback_reorg_and_reset(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_consensus_single_block_epochs_announce_before_rotation() {
    let (api, handle) =
        spawn(NodeConfig::test_tempo().with_tempo_epoch_length(Some(NonZeroU64::MIN))).await;
    let provider = handle.http_provider();
    let initial = tempo_consensus_identity(&provider).await;
    let rotated = tempo_rotate_identity(&provider).await;
    assert_eq!(rotated.from_epoch, 3);
    api.mine_one().await.unwrap();
    let boundary = tempo_finalization(&provider, 1).await;
    assert_eq!((boundary.epoch, boundary.view), (1, 1));
    assert_tempo_certificate(&initial, &boundary);
    let outcome = OnchainDkgOutcome::decode(commonware_codec::Copying(
        boundary.block.header.extra_data().as_ref(),
    ))
    .unwrap();
    assert_eq!(outcome.epoch, 2);
    assert!(outcome.is_next_full_dkg);
    assert_eq!(outcome.network_identity().encode().as_ref(), initial.identity.as_ref());
    assert_eq!(tempo_consensus_identity(&provider).await, initial);
    api.mine_one().await.unwrap();
    let boundary = tempo_finalization(&provider, 2).await;
    assert_tempo_certificate(&initial, &boundary);
    let outcome = OnchainDkgOutcome::decode(commonware_codec::Copying(
        boundary.block.header.extra_data().as_ref(),
    ))
    .unwrap();
    assert_eq!(outcome.epoch, 3);
    assert!(!outcome.is_next_full_dkg);
    assert_eq!(outcome.network_identity().encode().as_ref(), rotated.identity.as_ref());
    assert_eq!(tempo_consensus_identity(&provider).await, initial);
    api.mine_one().await.unwrap();
    let next_epoch = tempo_finalization(&provider, 3).await;
    assert_eq!((next_epoch.epoch, next_epoch.view), (3, 1));
    assert_tempo_certificate(&rotated, &next_epoch);
    assert_eq!(tempo_consensus_identity(&provider).await, rotated);
}

#[cfg(feature = "cli")]
#[tokio::test(flavor = "multi_thread")]
async fn tempo_consensus_cli_seed_and_epoch_length() {
    let temp = tempfile::tempdir().unwrap();
    let stdout = temp.path().join("stdout");
    let stderr = temp.path().join("stderr");
    let seed = B256::repeat_byte(0x42);
    let mut child = ChildGuard(
        Command::new(anvil_binary())
            .args([
                "--network",
                "tempo",
                "--tempo.epoch-length",
                "3",
                "--tempo.consensus-seed",
                &seed.to_string(),
                "--host",
                "127.0.0.1",
                "--port",
                "0",
                "--no-mining",
                "--color",
                "never",
            ])
            .env("RUST_LOG", "off")
            .stdin(Stdio::null())
            .stdout(std::fs::File::create(&stdout).unwrap())
            .stderr(std::fs::File::create(&stderr).unwrap())
            .spawn()
            .unwrap(),
    );
    let endpoint = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let output = std::fs::read_to_string(&stdout).unwrap();
            if let Some(address) =
                output.lines().find_map(|line| line.strip_prefix("Listening on "))
            {
                break format!("http://{address}");
            }
            if let Some(status) = child.0.try_wait().unwrap() {
                panic!("anvil exited with {status}: {}", std::fs::read_to_string(&stderr).unwrap());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("anvil should finish startup");
    let provider = http_provider(&endpoint);
    let identity = tempo_consensus_identity(&provider).await;
    let expected = TempoConsensus::new(seed, NonZeroU64::new(3).unwrap()).identity();
    assert_eq!(identity.identity, expected.identity);
    assert_eq!(identity.proposer, expected.proposer);
    assert_eq!(identity.epoch_length, 3);
    for (height, round) in [(1, (0, 1)), (2, (0, 2)), (3, (1, 1))] {
        provider.client().request::<_, serde_json::Value>("evm_mine", ()).await.unwrap();
        let block = tempo_finalization(&provider, height).await;
        assert_eq!((block.epoch, block.view), round);
        assert_tempo_certificate(&identity, &block);
    }
    let expected = format!(
        "\nTempo Consensus\n==================\nIdentity:       {}\nProposer:       {}\nEpoch length:   3\n",
        identity.identity, identity.proposer,
    );
    // RPC starts before startup output, so wait for the complete banner before comparing it.
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        while std::fs::metadata(&stderr).unwrap().len() < expected.len() as u64 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    drop(child);
    assert_data_eq!(std::fs::read_to_string(&stderr).unwrap(), expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_consensus_fork_state_root_verifies_storage_proofs() {
    let config = NodeConfig::test_tempo().with_no_mining(true);
    let (source_api, source) = spawn(config.clone()).await;
    source_api.mine_one().await.unwrap();
    let (api, handle) = spawn(tempo_fork_config(config, &source)).await;
    let provider = handle.http_provider();
    let sender = handle.dev_accounts().next().unwrap();
    let nonce = provider.get_transaction_count(sender).await.unwrap();
    let contract = sender.create(nonce);
    let transaction = TransactionRequest::default()
        .with_from(sender)
        .with_nonce(nonce)
        .with_deploy_code(COUNTER_INIT_CODE)
        .with_gas_limit(10_000_000);
    let hash: B256 =
        provider.client().request("eth_sendTransaction", (transaction,)).await.unwrap();
    api.mine_one().await.unwrap();
    let receipt = provider.get_transaction_receipt(hash).await.unwrap().unwrap();
    assert!(receipt.status(), "Counter deployment failed: {receipt:?}");
    assert_eq!(receipt.contract_address, Some(contract));

    let identity = tempo_consensus_identity(&provider).await;
    let certified = tempo_finalization(&provider, 2).await;
    assert_tempo_certificate(&identity, &certified);
    let root = certified.block.header.state_root();
    assert_ne!(root, B256::ZERO);
    let block = provider.get_block_by_number(2.into()).await.unwrap().unwrap();
    assert_eq!(root, block.header.state_root);
    let proof = provider
        .get_proof(contract, vec![B256::ZERO, B256::with_last_byte(1)])
        .number(2)
        .await
        .unwrap();
    assert_eq!(proof.storage_proof[0].value, U256::ONE);
    assert_eq!(proof.storage_proof[1].value, U256::ZERO);
    assert_tempo_state_proof(root, &proof);
}

fn assert_tempo_state_proof(root: B256, proof: &EIP1186AccountProofResponse) {
    let account = TrieAccount::new(proof.nonce, proof.balance, proof.storage_hash, proof.code_hash);
    verify_proof(
        root,
        Nibbles::unpack(keccak256(proof.address)),
        Some(alloy_rlp::encode(account)),
        &proof.account_proof,
    )
    .unwrap();
    for storage in &proof.storage_proof {
        verify_proof(
            proof.storage_hash,
            Nibbles::unpack(keccak256(storage.key.as_b256())),
            (!storage.value.is_zero()).then(|| alloy_rlp::encode(storage.value)),
            &storage.proof,
        )
        .unwrap();
    }
}

fn tempo_fork_config(config: NodeConfig, source: &anvil::NodeHandle) -> NodeConfig {
    config.with_eth_rpc_url(Some(source.http_endpoint())).with_fork_block_number(Some(1u64))
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_consensus_fork_state_root_survives_late_reads_and_writes() {
    let config = NodeConfig::test_tempo().with_no_mining(true);
    let (source_api, source) = spawn(config.clone()).await;
    let remote = Address::repeat_byte(0x51);
    source_api.anvil_set_balance(remote, U256::from(42)).await.unwrap();
    source_api.anvil_set_code(remote, bytes!("60005460005260206000f3")).await.unwrap();
    source_api.anvil_set_storage_at(remote, U256::ZERO, B256::with_last_byte(7)).await.unwrap();
    source_api.mine_one().await.unwrap();
    let (api, handle) =
        spawn(tempo_fork_config(config.with_no_storage_caching(true), &source)).await;
    let provider = handle.http_provider();
    let local = Address::repeat_byte(0x52);
    api.anvil_set_code(local, bytes!("00")).await.unwrap();
    api.anvil_set_storage_at(local, U256::ZERO, B256::with_last_byte(1)).await.unwrap();
    api.mine_one().await.unwrap();
    let certified = tempo_finalization(&provider, 2).await;
    let root = certified.block.header.state_root();
    let original = provider.get_proof(local, vec![B256::ZERO]).number(2).await.unwrap();
    assert_eq!(original.storage_proof[0].value, U256::ONE);
    assert_tempo_state_proof(root, &original);

    // The sealed partial trie excludes upstream accounts that were not cached at mining time.
    let absent = provider.get_proof(remote, vec![B256::ZERO]).number(2).await.unwrap();
    assert!(absent.balance.is_zero() && absent.nonce == 0);
    assert_eq!((absent.code_hash, absent.storage_hash), (B256::ZERO, B256::ZERO));
    assert_eq!(absent.storage_proof[0].value, U256::ZERO);
    verify_proof(root, Nibbles::unpack(keccak256(remote)), None, &absent.account_proof).unwrap();
    let snapshot: U256 = provider.client().request("evm_snapshot", ()).await.unwrap();

    assert_eq!(provider.get_balance(remote).await.unwrap(), U256::from(42));
    assert_eq!(provider.get_storage_at(remote, U256::ZERO).await.unwrap(), U256::from(7));
    let output = provider.call(TransactionRequest::default().to(remote).into()).await.unwrap();
    assert_eq!(U256::from_be_slice(&output), U256::from(7));
    assert_eq!(provider.get_proof(remote, vec![B256::ZERO]).number(2).await.unwrap(), absent);
    assert_eq!(provider.get_proof(local, vec![B256::ZERO]).number(2).await.unwrap(), original);

    // Edits belong to the next block, even while the certified height remains the live head.
    api.anvil_set_storage_at(local, U256::ZERO, B256::with_last_byte(2)).await.unwrap();
    assert_eq!(provider.get_proof(local, vec![B256::ZERO]).number(2).await.unwrap(), original);
    assert_eq!(provider.get_proof(local, vec![B256::ZERO]).await.unwrap(), original);
    assert_eq!(tempo_finalization(&provider, 2).await, certified);

    api.mine_one().await.unwrap();
    let next = tempo_finalization(&provider, 3).await;
    let updated = provider.get_proof(local, vec![B256::ZERO]).number(3).await.unwrap();
    assert_eq!(updated.storage_proof[0].value, U256::from(2));
    assert_tempo_state_proof(next.block.header.state_root(), &updated);
    assert_ne!(next.block.header.state_root(), root);
    assert_eq!(provider.get_proof(local, vec![B256::ZERO]).number(2).await.unwrap(), original);
    assert_eq!(provider.get_proof(remote, vec![B256::ZERO]).number(2).await.unwrap(), absent);
    assert_eq!(tempo_finalization(&provider, 2).await, certified);

    assert!(provider.client().request::<_, bool>("evm_revert", (snapshot,)).await.unwrap());
    assert_eq!(tempo_finalization(&provider, 2).await, certified);
    assert_eq!(provider.get_proof(local, vec![B256::ZERO]).number(2).await.unwrap(), original);
    api.anvil_reset(Some(Forking {
        json_rpc_url: Some(source.http_endpoint()),
        block_number: Some(1),
    }))
    .await
    .unwrap();
    api.anvil_set_code(local, bytes!("00")).await.unwrap();
    api.anvil_set_storage_at(local, U256::ZERO, B256::with_last_byte(9)).await.unwrap();
    api.mine_one().await.unwrap();
    let reset = tempo_finalization(&provider, 2).await;
    let proof = provider.get_proof(local, vec![B256::ZERO]).number(2).await.unwrap();
    assert_eq!(proof.storage_proof[0].value, U256::from(9));
    assert_tempo_state_proof(reset.block.header.state_root(), &proof);
    assert_ne!(reset.digest, certified.digest);
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_consensus_fork_state_root_respects_history_pruning() {
    let config = NodeConfig::test_tempo().with_no_mining(true);
    let (source_api, source) = spawn(config.clone()).await;
    source_api.mine_one().await.unwrap();

    for history in [Some(None), Some(Some(1))] {
        let (api, handle) =
            spawn(tempo_fork_config(config.clone().set_pruned_history(history), &source)).await;
        let provider = handle.http_provider();
        let local = Address::repeat_byte(0x53);
        api.anvil_set_code(local, bytes!("00")).await.unwrap();
        api.anvil_set_storage_at(local, U256::ZERO, B256::with_last_byte(1)).await.unwrap();
        api.mine_one().await.unwrap();
        let certified = tempo_finalization(&provider, 2).await;
        let original = provider.get_proof(local, vec![B256::ZERO]).number(2).await.unwrap();
        assert_tempo_state_proof(certified.block.header.state_root(), &original);

        api.anvil_set_storage_at(local, U256::ZERO, B256::with_last_byte(2)).await.unwrap();
        assert_eq!(provider.get_proof(local, vec![B256::ZERO]).await.unwrap(), original);
        api.anvil_mine(Some(U256::from(2)), None).await.unwrap();
        let latest = tempo_finalization(&provider, 4).await;
        let proof = provider.get_proof(local, vec![B256::ZERO]).await.unwrap();
        assert_eq!(proof.storage_proof[0].value, U256::from(2));
        assert_tempo_state_proof(latest.block.header.state_root(), &proof);
        assert_eq!(tempo_finalization(&provider, 2).await, certified);
        let error = provider.get_proof(local, vec![B256::ZERO]).number(2).await.unwrap_err();
        assert_eq!(
            serde_json::to_value(error.as_error_resp().unwrap()).unwrap(),
            serde_json::json!({ "code": -32603, "message": "Required data unavailable", "data": null }),
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_consensus_fork_state_root_survives_rollback() {
    let config = NodeConfig::test_tempo().with_no_mining(true);
    let (source_api, source) = spawn(config.clone()).await;
    source_api.mine_one().await.unwrap();
    let (api, handle) =
        spawn(tempo_fork_config(config.set_pruned_history(Some(Some(1))), &source)).await;
    let provider = handle.http_provider();
    let local = Address::repeat_byte(0x54);
    api.anvil_set_code(local, bytes!("00")).await.unwrap();
    api.anvil_set_storage_at(local, U256::ZERO, B256::with_last_byte(1)).await.unwrap();
    api.mine_one().await.unwrap();
    let certified = tempo_finalization(&provider, 2).await;
    let original = provider.get_proof(local, vec![B256::ZERO]).number(2).await.unwrap();
    assert_eq!(original.storage_proof[0].value, U256::ONE);
    assert_tempo_state_proof(certified.block.header.state_root(), &original);

    for value in [2, 3] {
        api.anvil_set_storage_at(local, U256::ZERO, B256::with_last_byte(value)).await.unwrap();
        api.mine_one().await.unwrap();
        api.anvil_rollback(Some(1)).await.unwrap();
        assert_eq!(provider.get_block_number().await.unwrap(), 2);
        assert_eq!(tempo_finalization(&provider, 2).await, certified);
        assert_eq!(provider.get_proof(local, vec![B256::ZERO]).await.unwrap(), original);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_consensus_dump_load_preserves_consensus() {
    assert_tempo_consensus_dump_load_preserves_consensus(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_consensus_fork_dump_load_preserves_consensus() {
    assert_tempo_consensus_dump_load_preserves_consensus(true).await;
}

async fn assert_tempo_consensus_dump_load_preserves_consensus(fork: bool) {
    let config =
        NodeConfig::test_tempo().with_no_mining(true).with_tempo_epoch_length(NonZeroU64::new(3));
    let source = if fork {
        let (api, handle) = spawn(config.clone()).await;
        api.mine_one().await.unwrap();
        Some(handle)
    } else {
        None
    };
    let config =
        if let Some(source) = &source { tempo_fork_config(config, source) } else { config };
    let (api, handle) = spawn(config).await;
    let provider = handle.http_provider();
    let account = Address::repeat_byte(0x55);
    api.anvil_set_code(account, bytes!("00")).await.unwrap();
    api.anvil_set_storage_at(account, U256::ZERO, B256::with_last_byte(7)).await.unwrap();
    api.mine_one().await.unwrap();
    let height = provider.get_block_number().await.unwrap();
    let original = tempo_finalization(&provider, height).await;
    let proof = provider.get_proof(account, vec![B256::ZERO]).number(height).await.unwrap();
    assert_eq!(proof.storage_proof[0].value, U256::from(7));
    assert_tempo_state_proof(original.block.header.state_root(), &proof);
    let initial = tempo_consensus_identity(&provider).await;
    let rotated = tempo_rotate_identity(&provider).await;
    assert_ne!(rotated.identity, initial.identity);

    for activated in [false, true] {
        if activated {
            let activation_height = rotated.from_epoch * rotated.epoch_length;
            api.anvil_mine(Some(U256::from(activation_height - height)), None).await.unwrap();
        }
        let identity = if activated { &rotated } else { &initial };
        let current_height = provider.get_block_number().await.unwrap();
        let current = tempo_finalization(&provider, current_height).await;
        assert_tempo_certificate(identity, &current);
        assert_eq!(tempo_consensus_identity(&provider).await, *identity);

        let saved: Bytes = provider.client().request("anvil_dumpState", ()).await.unwrap();
        assert!(provider.client().request::<_, bool>("anvil_loadState", (saved,)).await.unwrap());

        assert_eq!(provider.get_block_number().await.unwrap(), current_height);
        assert_eq!(tempo_finalization(&provider, height).await, original);
        assert_eq!(tempo_finalization(&provider, current_height).await, current);
        let latest: TempoConsensusState =
            provider.client().request("consensus_getLatest", ()).await.unwrap();
        assert_eq!(latest.finalized.as_ref(), Some(&current));
        assert!(latest.notarized.is_none());
        assert_eq!(tempo_consensus_identity(&provider).await, *identity);
        assert_eq!(
            provider.get_proof(account, vec![B256::ZERO]).number(height).await.unwrap(),
            proof
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_consensus_fork_infers_epoch_length_from_anvil() {
    let config = NodeConfig::test_tempo().with_no_mining(true);
    let (source_api, source) =
        spawn(config.clone().with_tempo_epoch_length(NonZeroU64::new(3))).await;
    source_api.anvil_mine(Some(U256::from(3)), None).await.unwrap();
    let (conflicting, _) = spawn_rpc_proxy_canned_method(
        source.http_endpoint(),
        "anvil_tempoConsensusIdentity",
        serde_json::json!({ "epochLength": 6 }),
    )
    .await;
    let error = try_spawn(
        config
            .clone()
            .with_fork_urls(vec![source.http_endpoint(), conflicting.clone()])
            .with_fork_block_number(Some(3u64)),
    )
    .await
    .err()
    .expect("mirrors must not report a different epoch length");
    assert_eq!(
        error.to_string(),
        format!(
            "fork fallback endpoint `{}` reports Tempo epoch length 6, expected 3",
            redact_url(&conflicting)
        )
    );

    let (api, handle) = spawn(
        config
            .clone()
            .with_eth_rpc_url(Some(source.http_endpoint()))
            .with_fork_block_number(Some(3u64)),
    )
    .await;
    let provider = handle.http_provider();
    let identity = tempo_consensus_identity(&provider).await;
    assert_eq!(identity.epoch_length, 3);
    api.mine_one().await.unwrap();
    let finalized = assert_tempo_fork_round(&provider, &identity, 4, (1, 2, 1)).await;

    // Consensus is already built, so a replacement endpoint cannot change its schedule.
    let error = api.anvil_set_rpc_url(conflicting.clone()).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "replacement fork endpoint reveals a different Tempo epoch length; use anvil_reset to rebuild consensus"
    );
    assert_eq!(tempo_consensus_identity(&provider).await, identity);
    assert_eq!(tempo_finalization(&provider, 4).await, finalized);
    api.anvil_set_rpc_url(source.http_endpoint()).await.unwrap();
    // Without local Tempo consensus, the source epoch length is irrelevant.
    let (ethereum_api, _) = spawn(
        NodeConfig::test()
            .with_networks(NetworkConfigs::with_ethereum())
            .with_eth_rpc_url(Some(source.http_endpoint()))
            .with_fork_block_number(Some(3u64)),
    )
    .await;
    ethereum_api.anvil_set_rpc_url(conflicting).await.unwrap();

    let (replacement_api, replacement) =
        spawn(config.with_tempo_epoch_length(NonZeroU64::new(6))).await;
    replacement_api.anvil_mine(Some(U256::from(6)), None).await.unwrap();
    api.anvil_reset(Some(Forking {
        json_rpc_url: Some(replacement.http_endpoint()),
        block_number: Some(6),
    }))
    .await
    .unwrap();
    let identity = tempo_consensus_identity(&provider).await;
    assert_eq!(identity.epoch_length, 6);
    api.mine_one().await.unwrap();
    assert_tempo_fork_round(&provider, &identity, 7, (1, 2, 1)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn tempo_consensus_fork_infers_epoch_length_from_chain_config() {
    let config = NodeConfig::test_tempo().with_no_mining(true);
    let (source_api, source) =
        spawn(config.clone().with_tempo_epoch_length(NonZeroU64::new(3))).await;
    source_api.anvil_mine(Some(U256::from(3)), None).await.unwrap();
    // Hide Anvil identity so the source is treated as a native Tempo node.
    let native =
        spawn_rpc_proxy_rejecting_method_after(source.http_endpoint(), "anvil_nodeInfo", 0).await;
    for (chain_config, explicit, expected) in [
        (serde_json::json!({ "chainId": 1, "epochLength": 3 }), None, Ok(3)),
        (serde_json::json!({ "epochLength": "0x3" }), None, Ok(3)),
        (
            serde_json::json!({ "epochLength": 0 }),
            None,
            Err(
                "invalid Tempo epoch configuration from debug_chainConfig; epochLength must be a nonzero u64",
            ),
        ),
        // An explicit epoch length skips the probe entirely.
        (serde_json::json!({ "epochLength": 0 }), NonZeroU64::new(3), Ok(3)),
    ] {
        let (endpoint, _) =
            spawn_rpc_proxy_canned_method(native.clone(), "debug_chainConfig", chain_config).await;
        let result = try_spawn(
            config
                .clone()
                .with_tempo_epoch_length(explicit)
                .with_eth_rpc_url(Some(endpoint))
                .with_fork_block_number(Some(3u64)),
        )
        .await;
        match expected {
            Ok(epoch_length) => {
                let (api, handle) = result.unwrap();
                let provider = handle.http_provider();
                let identity = tempo_consensus_identity(&provider).await;
                assert_eq!(identity.epoch_length, epoch_length);
                api.mine_one().await.unwrap();
                assert_tempo_fork_round(&provider, &identity, 4, (1, 2, 1)).await;
            }
            Err(expected) => assert_eq!(result.err().unwrap().to_string(), expected),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_genesis_contract_nonces() {
    let (api, handle) = spawn(
        NodeConfig::test_tempo()
            .with_hardfork(Some(TempoHardfork::T14.into()))
            .with_no_mining(true),
    )
    .await;
    let provider = handle.http_provider();

    for reset in [false, true] {
        if reset {
            api.anvil_set_nonce(CREATEX_ADDRESS, U256::from(7)).await.unwrap();
            api.anvil_set_nonce(PATH_USD, U256::from(7)).await.unwrap();
            api.anvil_reset(None).await.unwrap();
        }

        for (address, code) in tempo_genesis_contracts() {
            assert_eq!(provider.get_transaction_count(address).await.unwrap(), 1, "{address}");
            assert_eq!(provider.get_code_at(address).await.unwrap(), code, "{address}");
        }
        for address in active_tempo_precompile_addresses(TempoHardfork::T14).chain([
            PATH_USD,
            ALPHA_USD_ADDRESS,
            BETA_USD_ADDRESS,
            THETA_USD_ADDRESS,
            OUSD_ADDRESS,
        ]) {
            assert_eq!(provider.get_transaction_count(address).await.unwrap(), 1, "{address}");
        }

        // Independent of the shared table: CreateX derives CREATE addresses from its nonce.
        assert_eq!(provider.get_transaction_count(CREATEX_ADDRESS).await.unwrap(), 1);
    }
}

/// Call traces with logs keep the fee token transfers Tempo emits outside any call frame, both for
/// a transaction and for a block of several, which replays them together.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_call_tracer_with_logs() {
    let (api, handle) = spawn(NodeConfig::test_tempo().with_no_mining(true)).await;
    let provider = handle.http_provider();
    let sender = handle.dev_accounts().next().unwrap();
    let mut hashes = Vec::new();
    for _ in 0..2 {
        let transfer = IERC20::transferCall { to: Address::random(), amount: U256::from(1) };
        let request = TransactionRequest::default()
            .from(sender)
            .to(PATH_USD)
            .with_input(transfer.abi_encode());
        let pending = provider.send_transaction(WithOtherFields::new(request)).await.unwrap();
        hashes.push(*pending.tx_hash());
    }
    api.mine_one().await.unwrap();

    let options = GethDebugTracingOptions::call_tracer(CallConfig::default().with_log());
    let block_traces = provider
        .debug_trace_block_by_number(BlockNumberOrTag::Latest, options.clone())
        .await
        .unwrap();
    let tx_trace = provider.debug_trace_transaction(hashes[0], options).await.unwrap();
    assert_eq!(block_traces.len(), 2);
    for trace in block_traces.iter().map(TraceResult::success).chain([Some(&tx_trace)]) {
        let Some(GethTrace::CallTracer(frame)) = trace else { panic!("expected call trace") };
        // Call Transfer plus the fee Transfer Tempo emits after the root frame. The fee token can
        // differ from the call's token when the sender's preferred fee token is not pathUSD.
        assert_eq!(frame.logs.len(), 2, "{frame:?}");
        assert_eq!(frame.logs[0].address, Some(PATH_USD), "{frame:?}");
        assert_eq!(frame.logs[0].index, Some(0));
        assert_eq!(frame.logs[1].index, Some(1));
        assert!(frame.logs[1].address.is_some(), "{frame:?}");
    }
}

/// A call trace keeps every Tempo handler log on the root frame and numbers them like the receipt:
/// registration before the calls, the call's Transfer, then the fee Transfer.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_t14_call_tracer_log_index_matches_receipt() {
    fn logs(frame: &CallFrame) -> Vec<&CallLogFrame> {
        frame.logs.iter().chain(frame.calls.iter().flat_map(logs)).collect()
    }

    let (_api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T14.into()))).await;
    let provider = handle.http_provider();
    let account = TestConfigurableAccount::fixture();
    deal(&provider, account.address).await;

    let transfer = IERC20::transferCall { to: Address::random(), amount: U256::from(1) };
    let call = Call {
        to: TxKind::Call(ALPHA_USD),
        value: U256::ZERO,
        input: transfer.abi_encode().into(),
    };
    let tx = configurable_account_tx(&provider, 0, vec![call]).await;
    let signature = account.sign(&tx).await;
    let receipt = send_signed_tempo_tx(&provider, tx, signature).await.unwrap();
    assert!(receipt.status(), "registration should succeed: {receipt:?}");
    let receipt_logs = receipt.inner.logs();
    assert!(receipt_logs.len() >= 3, "expected registration, call, and fee logs: {receipt:?}");
    assert_eq!(receipt_logs[0].address(), CONFIGURABLE_ACCOUNT_ADDRESS);

    let options = GethDebugTracingOptions::call_tracer(CallConfig::default().with_log());
    let trace = provider.debug_trace_transaction(receipt.transaction_hash, options).await.unwrap();
    let GethTrace::CallTracer(frame) = trace else { panic!("expected call trace") };

    assert!(
        frame.logs.iter().any(|log| {
            log.index == Some(0) && log.address == Some(CONFIGURABLE_ACCOUNT_ADDRESS)
        }),
        "registration log should sit on the root frame: {frame:?}"
    );
    let fee = receipt_logs.last().unwrap();
    assert!(
        frame.logs.iter().any(|log| {
            log.index == Some((receipt_logs.len() - 1) as u64)
                && log.address == Some(fee.address())
        }),
        "fee log should sit on the root frame: {frame:?}"
    );

    let traced = logs(&frame);
    assert_eq!(traced.len(), receipt_logs.len());
    for log in traced {
        let logged = &receipt_logs[log.index.unwrap() as usize];
        assert_eq!(log.address, Some(logged.address()));
        assert_eq!(log.topics.as_deref(), Some(logged.topics()));
        assert_eq!(log.data.as_ref(), Some(&logged.data().data));
    }
}

/// A reverted Tempo transaction still keeps its fee settlement log on the callTracer root, matching
/// the receipt. The pinned inspector would otherwise drop root logs when the root is an error.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_call_tracer_keeps_fee_log_on_reverted_root() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    // Holds enough for fees but not for the transfer.
    let account = handle.dev_accounts().nth(4).unwrap();
    api.anvil_deal_tip20(account, PATH_USD, U256::from(10u64.pow(9))).await.unwrap();
    let recipient = Address::random();
    let path_usd = IERC20::new(PATH_USD, &provider);
    let transfer = path_usd.transfer(recipient, U256::from(10u64.pow(12))).from(account);
    let receipt = transfer.gas(5_000_000).send().await.unwrap().get_receipt().await.unwrap();
    assert!(!receipt.status(), "transfer should revert: {receipt:?}");
    let receipt_logs = receipt.inner.logs();
    assert!(!receipt_logs.is_empty(), "reverted Tempo tx still keeps its fee log: {receipt:?}");
    let fee = receipt_logs.last().unwrap();
    assert_eq!(
        fee.topics().get(2).copied(),
        Some(TIP_FEE_MANAGER_ADDRESS.into_word()),
        "expected fee settlement log: {receipt:?}"
    );

    let options = GethDebugTracingOptions::call_tracer(CallConfig::default().with_log());
    let trace = provider.debug_trace_transaction(receipt.transaction_hash, options).await.unwrap();
    let GethTrace::CallTracer(frame) = trace else { panic!("expected call trace") };
    assert!(
        frame.error.is_some(),
        "root frame should report the revert: {frame:?}"
    );
    assert!(
        frame.logs.iter().any(|log| {
            log.index == Some((receipt_logs.len() - 1) as u64)
                && log.address == Some(fee.address())
                && log.topics.as_deref() == Some(fee.topics())
                && log.data.as_ref() == Some(&fee.data().data)
        }),
        "fee log should survive on the reverted root frame: receipt={receipt:?} frame={frame:?}"
    );

    let top_only = GethDebugTracingOptions::call_tracer(
        CallConfig::default().with_log().only_top_call(),
    );
    let top_trace =
        provider.debug_trace_transaction(receipt.transaction_hash, top_only).await.unwrap();
    let GethTrace::CallTracer(top_frame) = top_trace else { panic!("expected call trace") };
    assert!(top_frame.calls.is_empty(), "onlyTopCall should drop child frames: {top_frame:?}");
    assert!(
        top_frame.logs.iter().any(|log| {
            log.index == Some((receipt_logs.len() - 1) as u64)
                && log.position == Some(0)
                && log.address == Some(fee.address())
        }),
        "onlyTopCall should normalize the restored fee log position to 0: {top_frame:?}"
    );
}

/// A two-call Tempo AA batch that reverts after the first call emits a log keeps only the fee
/// settlement log in the receipt. callTracer must omit the rolled-back child log.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_call_tracer_omits_rolled_back_batch_logs() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();
    let recipient = Address::random();
    let balance = IERC20::new(PATH_USD, &provider).balanceOf(from).call().await.unwrap();
    let gas_price = provider.get_gas_price().await.unwrap();
    let chain_id = provider.get_chain_id().await.unwrap();
    let tempo_tx = TempoTransaction {
        chain_id,
        fee_token: None,
        max_priority_fee_per_gas: gas_price / 10,
        max_fee_per_gas: gas_price * 2,
        gas_limit: TIP20_TRANSFER_GAS,
        calls: vec![
            tempo_transfer(recipient, balance),
            tempo_transfer(recipient, U256::ONE),
        ],
        access_list: Default::default(),
        nonce_key: U256::ZERO,
        nonce: 0,
        fee_payer_signature: None,
        valid_before: None,
        valid_after: None,
        key_authorization: None,
        tempo_authorization_list: vec![],
    };
    let signature = dev_key(0).sign_hash(&tempo_tx.signature_hash()).await.unwrap();
    let receipt = send_signed_tempo_tx(&provider, tempo_tx, signature.into()).await.unwrap();
    assert!(!receipt.status(), "second transfer should revert the batch: {receipt:?}");
    let receipt_logs = receipt.inner.logs();
    assert_eq!(
        receipt_logs.len(),
        1,
        "rolled-back child Transfer must not remain in the receipt: {receipt:?}"
    );
    assert_eq!(
        receipt_logs[0].topics().get(2).copied(),
        Some(TIP_FEE_MANAGER_ADDRESS.into_word()),
        "expected fee settlement log: {receipt:?}"
    );

    let options = GethDebugTracingOptions::call_tracer(CallConfig::default().with_log());
    let trace =
        provider.debug_trace_transaction(receipt.transaction_hash, options).await.unwrap();
    let GethTrace::CallTracer(frame) = trace else { panic!("expected call trace") };

    fn logs(frame: &CallFrame) -> Vec<&CallLogFrame> {
        frame.logs.iter().chain(frame.calls.iter().flat_map(logs)).collect()
    }
    let traced = logs(&frame);
    assert_eq!(traced.len(), 1, "callTracer must omit the rolled-back child log: {frame:?}");
    assert_eq!(traced[0].index, Some(0));
    assert_eq!(traced[0].address, Some(receipt_logs[0].address()));
    assert_eq!(traced[0].topics.as_deref(), Some(receipt_logs[0].topics()));
    assert_eq!(traced[0].data.as_ref(), Some(&receipt_logs[0].data().data));
}

/// When a rolled-back child Transfer matches the fee settlement payload exactly, callTracer must
/// still keep the committed log on the root only and drop the child copy.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_call_tracer_keeps_matching_fee_payload_on_root_only() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();
    let recipient = Address::random();
    let balance = IERC20::new(PATH_USD, &provider).balanceOf(from).call().await.unwrap();
    let gas_price = provider.get_gas_price().await.unwrap();
    let chain_id = provider.get_chain_id().await.unwrap();

    // Converge on a first-call amount equal to the fee this batch actually charges, so the
    // rolled-back child Transfer payload matches the fee settlement log exactly.
    let mut fee_amount = U256::from(1);
    let mut receipt = None;
    for nonce in 0..30u64 {
        let tempo_tx = TempoTransaction {
            chain_id,
            fee_token: None,
            max_priority_fee_per_gas: gas_price / 10,
            max_fee_per_gas: gas_price * 2,
            gas_limit: TIP20_TRANSFER_GAS,
            calls: vec![
                tempo_transfer(TIP_FEE_MANAGER_ADDRESS, fee_amount),
                tempo_transfer(recipient, balance),
            ],
            access_list: Default::default(),
            nonce_key: U256::ZERO,
            nonce,
            fee_payer_signature: None,
            valid_before: None,
            valid_after: None,
            key_authorization: None,
            tempo_authorization_list: vec![],
        };
        let signature = dev_key(0).sign_hash(&tempo_tx.signature_hash()).await.unwrap();
        let mined = send_signed_tempo_tx(&provider, tempo_tx, signature.into()).await.unwrap();
        assert!(!mined.status(), "second transfer should revert the batch: {mined:?}");
        let logs = mined.inner.logs();
        assert_eq!(logs.len(), 1, "receipt should keep only the fee log: {mined:?}");
        let charged = U256::from_be_slice(logs[0].data().data.as_ref());
        if charged == fee_amount {
            receipt = Some(mined);
            break;
        }
        fee_amount = charged;
    }
    let receipt = receipt.expect("fee amount should converge so payloads match");
    let receipt_logs = receipt.inner.logs();

    let options = GethDebugTracingOptions::call_tracer(CallConfig::default().with_log());
    let trace =
        provider.debug_trace_transaction(receipt.transaction_hash, options).await.unwrap();
    let GethTrace::CallTracer(frame) = trace else { panic!("expected call trace") };

    let root_logs = &frame.logs;
    let mut nested = Vec::new();
    fn collect_nested<'a>(frame: &'a CallFrame, out: &mut Vec<&'a CallLogFrame>) {
        for child in &frame.calls {
            out.extend(child.logs.iter());
            collect_nested(child, out);
        }
    }
    collect_nested(&frame, &mut nested);
    assert_eq!(root_logs.len(), 1, "committed fee log should sit on the root: {frame:?}");
    assert!(nested.is_empty(), "rolled-back matching child log must be dropped: {frame:?}");
    assert_eq!(root_logs[0].index, Some(0));
    assert_eq!(root_logs[0].address, Some(receipt_logs[0].address()));
    assert_eq!(root_logs[0].topics.as_deref(), Some(receipt_logs[0].topics()));
    assert_eq!(root_logs[0].data.as_ref(), Some(&receipt_logs[0].data().data));
}

mod subscriptions;

mod create_token;

// `tempo_forkSchedule` reports the forks the node runs as active from time 0, as Tempo's localnet
// genesis does.
#[tokio::test(flavor = "multi_thread")]
async fn tempo_fork_schedule_lists_active_forks() {
    let (_api, handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T5.into()))).await;
    let schedule = handle
        .http_provider()
        .raw_request::<_, tempo_alloy::rpc::ForkSchedule>("tempo_forkSchedule".into(), ())
        .await
        .unwrap();

    assert_eq!(schedule.active, "T5");
    let names = schedule.schedule.iter().map(|fork| fork.name.as_str()).collect::<Vec<_>>();
    assert_eq!(names, ["T0", "T1", "T1A", "T1B", "T1C", "T2", "T3", "T4", "T5"]);
    assert!(schedule.schedule.iter().all(|fork| fork.active && fork.activation_time == 0));
}

// On Moderato's chain, a fork is active exactly when its activation time is at or before the head,
// as Tempo clients check: a fork the node runs before Moderato does activates at the head, and one
// Moderato schedules after the head stays inactive at its activation time.
#[tokio::test(flavor = "multi_thread")]
async fn tempo_fork_schedule_matches_moderato_head() {
    let head = TempoHardfork::T13.moderato_activation_timestamp().unwrap() - 1;
    for (hardfork, active_t13) in [(TempoHardfork::T12, false), (TempoHardfork::T13, true)] {
        let (_api, handle) = spawn(
            NodeConfig::test_tempo()
                .with_chain_id(Some(alloy_chains::NamedChain::TempoModerato as u64))
                .with_genesis_timestamp(Some(head))
                .with_hardfork(Some(hardfork.into())),
        )
        .await;
        let schedule = handle
            .http_provider()
            .raw_request::<_, tempo_alloy::rpc::ForkSchedule>("tempo_forkSchedule".into(), ())
            .await
            .unwrap();

        assert_eq!(schedule.active, hardfork.to_string());
        let forks = schedule
            .schedule
            .iter()
            .map(|fork| (fork.name.as_str(), fork.activation_time, fork.active))
            .collect::<Vec<_>>();
        let t12 = TempoHardfork::T12.moderato_activation_timestamp().unwrap();
        let t14 = TempoHardfork::T14.moderato_activation_timestamp().unwrap();
        let t13 = if active_t13 { head } else { head + 1 };
        assert_eq!(
            forks[forks.len() - 3..],
            [("T12", t12, true), ("T13", t13, active_t13), ("T14", t14, false)],
            "{hardfork}"
        );
        assert!(forks.iter().all(|&(_, time, active)| active == (time <= head)), "{hardfork}");
    }
}

// `tempo_fundAddress` mints each faucet token like Moderato's faucet, without a transaction.
#[tokio::test(flavor = "multi_thread")]
async fn tempo_fund_address_mints_faucet_tokens() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let account = Address::repeat_byte(0xfa);
    let path_usd = tempo_precompiles::tip20::ITIP20::new(PATH_USD, &provider);
    let supply = path_usd.totalSupply().call().await.unwrap();

    let hashes =
        provider.raw_request::<_, Vec<B256>>("tempo_fundAddress".into(), (account,)).await.unwrap();

    assert!(hashes.is_empty());
    let amount = U256::from(1_000_000_000_000u64);
    for token in [PATH_USD, ALPHA_USD, BETA_USD, THETA_USD, OUSD_ADDRESS] {
        let token = tempo_precompiles::tip20::ITIP20::new(token, &provider);
        assert_eq!(token.balanceOf(account).call().await.unwrap(), amount);
    }
    assert_eq!(path_usd.totalSupply().call().await.unwrap(), supply + amount);
}

// A local Tempo node has Tempo's 500M block gas limit and its 30M cap per transaction, rather than
// EIP-7825's, so a transaction above the cap fails as it would on Tempo, and OUSD is deployed as on
// Tempo.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_genesis_matches_tempo_limits_and_tokens() {
    let (_api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let sender = handle.dev_accounts().next().unwrap();

    let block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    assert_eq!(block.header.gas_limit(), 500_000_000);

    let ousd = tempo_precompiles::tip20::ITIP20::new(OUSD_ADDRESS, &provider);
    assert_eq!(ousd.symbol().call().await.unwrap(), "OUSD");
    assert!(!ousd.balanceOf(sender).call().await.unwrap().is_zero());

    let tx = |gas_limit| {
        WithOtherFields::new(
            TransactionRequest::default()
                .from(sender)
                .to(Address::repeat_byte(0x42))
                .gas_limit(gas_limit),
        )
    };
    let receipt = provider.send_transaction(tx(30_000_000)).await.unwrap().get_receipt().await;
    assert!(receipt.unwrap().status());
    let err = provider.send_transaction(tx(30_000_001)).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "server returned an error response: error code -32000: intrinsic gas too high -- \
         tx.gas_limit > resolved tx gas limit cap"
    );
}

// Local blocks report the general and shared gas limits of the node's hardfork, as Tempo's
// consensus requires them: at T0 a tenth of the 500M block is shared and the general lane is half
// of the rest, from T1 the general lane is a fixed 30M, and from T4 nothing is shared. The header
// hash covers the values.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_blocks_report_hardfork_general_gas_limit() {
    for (hardfork, general_gas_limit, shared_gas_limit) in [
        (TempoHardfork::T0, 225_000_000u64, 50_000_000u64),
        (TempoHardfork::T1, 30_000_000, 50_000_000),
        (TempoHardfork::T4, 30_000_000, 0),
    ] {
        let (api, handle) =
            spawn(NodeConfig::test_tempo().with_hardfork(Some(hardfork.into()))).await;
        api.mine_one().await.unwrap();
        let provider = handle.http_provider();
        for number in ["0x0", "0x1"] {
            let block: serde_json::Value =
                provider.client().request("eth_getBlockByNumber", (number, false)).await.unwrap();
            assert_eq!(
                block["mainBlockGeneralGasLimit"],
                format!("{general_gas_limit:#x}"),
                "{hardfork} block {number}"
            );
            let header: TempoHeaderResponse =
                provider.client().request("eth_getHeaderByNumber", (number,)).await.unwrap();
            assert_eq!(header.as_ref().general_gas_limit, general_gas_limit);
            assert_eq!(header.as_ref().shared_gas_limit, shared_gas_limit);
            assert_eq!(header.hash, header.as_ref().hash_slow(), "{hardfork} block {number}");
        }
    }
}

// Gas estimation and the gas limit of a transaction sent without one stay within Tempo's 30M cap.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_gas_bounds_stay_within_tx_cap() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    let sender = handle.dev_accounts().next().unwrap();
    // Stores to a new slot in an endless loop, so no gas limit is enough.
    let endless = Address::repeat_byte(0x51);
    api.anvil_set_code(endless, bytes!("60005b600101808055600256")).await.unwrap();
    let reverts = Address::repeat_byte(0x52);
    api.anvil_set_code(reverts, bytes!("60006000fd")).await.unwrap();
    let call = |to| WithOtherFields::new(TransactionRequest::default().from(sender).to(to));

    let err = provider.estimate_gas(call(endless)).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "server returned an error response: error code -32003: Out of gas: gas required exceeds \
         allowance: 30000000"
    );

    let reverting_call = WithOtherFields::new(
        TransactionRequest::default().from(sender).to(reverts).input(bytes!("01").into()),
    );
    let receipt = provider.send_transaction(reverting_call).await.unwrap().get_receipt().await;
    let receipt = receipt.unwrap();
    assert!(!receipt.status());
}

// A fork serves the schedule before it mines a block, as forge reads it to pick the hardfork.
#[tokio::test(flavor = "multi_thread")]
async fn tempo_fork_schedule_on_unmined_fork() {
    let (_source_api, source_handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T5.into()))).await;
    let (_api, handle) =
        spawn(NodeConfig::test_tempo().with_eth_rpc_url(Some(source_handle.http_endpoint()))).await;
    let schedule = handle
        .http_provider()
        .raw_request::<_, tempo_alloy::rpc::ForkSchedule>("tempo_forkSchedule".into(), ())
        .await
        .unwrap();

    assert_eq!(schedule.active, "T5");
    assert!(schedule.schedule.iter().all(|fork| fork.active && fork.activation_time == 0));
}

// A fork applies the cap of the forked chain's hardfork: EIP-7825's before T1A.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_fork_applies_source_hardfork_tx_cap() {
    let (_source_api, source_handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T0.into()))).await;
    let (_api, handle) =
        spawn(NodeConfig::test_tempo().with_eth_rpc_url(Some(source_handle.http_endpoint()))).await;
    let provider = handle.http_provider();
    let sender = handle.dev_accounts().next().unwrap();
    let tx = WithOtherFields::new(
        TransactionRequest::default()
            .from(sender)
            .to(Address::repeat_byte(0x42))
            .gas_limit(20_000_000),
    );

    let err = provider.send_transaction(tx).await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "server returned an error response: error code -32000: intrinsic gas too high -- \
         tx.gas_limit > resolved tx gas limit cap"
    );
}

#[cfg(feature = "cli")]
mod epoch_warning;

mod set_code;

// A genesis that already has Tempo's tokens but predates OUSD, such as an `--init` genesis exported
// from an earlier node, still starts, without OUSD.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_init_genesis_without_ousd() {
    let (source_api, _source_handle) = spawn(NodeConfig::test_tempo()).await;
    let state = source_api.serialized_state(false).await.unwrap();
    let mut genesis = Genesis::default();
    // The dev accounts' keys are registered again at startup.
    for (&address, account) in state
        .accounts
        .iter()
        .filter(|(address, _)| ![OUSD_ADDRESS, ACCOUNT_KEYCHAIN_ADDRESS].contains(address))
    {
        genesis.alloc.insert(
            address,
            GenesisAccount::default()
                .with_code(Some(account.code.clone()))
                .with_nonce(Some(account.nonce))
                .with_storage(Some(
                    account.storage.iter().map(|(&slot, &value)| (slot, value)).collect(),
                )),
        );
    }

    let (_api, handle) = spawn(NodeConfig::test_tempo().with_genesis(Some(genesis))).await;
    let provider = handle.http_provider();
    assert!(provider.get_code_at(OUSD_ADDRESS).await.unwrap().is_empty());
    let sender = handle.dev_accounts().next().unwrap();
    let tx = TransactionRequest::default().from(sender).to(Address::random());
    let receipt = provider.send_transaction(tx.into()).await.unwrap().get_receipt().await.unwrap();
    assert!(receipt.status());
}

// A transaction sent without a gas limit is not estimated after transactions in other nonce lanes,
// which may be mined after it.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_send_transaction_estimates_gas_without_other_nonce_keys() {
    let (api, handle) = spawn(NodeConfig::test_tempo().with_no_mining(true)).await;
    let provider = handle.http_provider();
    let from = handle.dev_accounts().next().unwrap();
    let contract = Address::random();
    // Sets slot 0 to 1.
    api.anvil_set_code(contract, bytes!("600160005500")).await.unwrap();
    let slot = NonceManager::new().nonces[from][U256::from(2)].slot();
    api.anvil_set_storage_at(NONCE_PRECOMPILE_ADDRESS, slot, B256::with_last_byte(1))
        .await
        .unwrap();
    let max_fee = provider.get_gas_price().await.unwrap() * 10;
    let send = async |nonce_key: u64, nonce: u64, tip: u128, gas: Option<u64>| {
        let mut request = serde_json::json!({
            "from": from,
            "type": "0x76",
            "nonceKey": U256::from(nonce_key),
            "nonce": format!("{nonce:#x}"),
            "maxFeePerGas": format!("{max_fee:#x}"),
            "maxPriorityFeePerGas": format!("{tip:#x}"),
            "calls": [{"to": contract, "value": "0x0", "input": "0x"}],
        });
        if let Some(gas) = gas {
            request["gas"] = format!("{gas:#x}").into();
        }
        provider.raw_request::<_, B256>("eth_sendTransaction".into(), (request,)).await.unwrap()
    };

    let low = send(1, 0, 1, Some(1_000_000)).await;
    // Mined first because of its higher tip, so it writes the empty slot.
    let high = send(2, 1, 2, None).await;
    api.mine_one().await.unwrap();

    for hash in [high, low] {
        assert!(provider.get_transaction_receipt(hash).await.unwrap().unwrap().status());
    }
}

// A nonce filled by the node on a 2D nonce key continues after the pooled transactions on it.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_send_transaction_fills_2d_nonce_after_pooled_txs() {
    for no_mining in [true, false] {
        let (api, handle) = spawn(NodeConfig::test_tempo().with_no_mining(no_mining)).await;
        let provider = handle.http_provider();
        let from = handle.dev_accounts().next().unwrap();
        let request = serde_json::json!({
            "from": from,
            "type": "0x76",
            "nonceKey": U256::from(0x57),
            "calls": [{"to": Address::random(), "value": "0x0", "input": "0x"}],
        });
        let send = || provider.raw_request::<_, B256>("eth_sendTransaction".into(), (&request,));
        let hashes = future::try_join_all((0..3).map(|_| send())).await.unwrap();
        if no_mining {
            api.mine_one().await.unwrap();
        }

        let mut nonces = Vec::new();
        for hash in hashes {
            let receipt = PendingTransactionBuilder::new(provider.root().clone(), hash)
                .with_timeout(Some(Duration::from_secs(10)))
                .get_receipt()
                .await
                .unwrap();
            assert!(receipt.status());
            let tx = provider
                .raw_request::<_, serde_json::Value>("eth_getTransactionByHash".into(), (hash,))
                .await
                .unwrap();
            nonces.push(tx["nonce"].as_str().unwrap().to_string());
        }
        nonces.sort_unstable();
        assert_eq!(nonces, ["0x0", "0x1", "0x2"]);
    }
}

// `anvil_classifyTransaction` applies the T15 payment-lane rules on T15: a TIP-20 transfer may
// carry up to 32 bytes after its arguments, such as an attribution tag.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_classify_transaction_uses_t15_rules() {
    let mut input = IERC20::transferCall { to: Address::random(), amount: U256::ONE }.abi_encode();
    input.extend([0xab; MAX_PAYMENT_TRAILING_BYTES]);
    let tx = TxEip1559 { to: TxKind::Call(PATH_USD), input: input.into(), ..Default::default() };
    let signature = PrivateKeySigner::random().sign_hash(&tx.signature_hash()).await.unwrap();
    let raw = Bytes::from(FoundryTxEnvelope::Eip1559(tx.into_signed(signature)).encoded_2718());

    let (api, _handle) =
        spawn(NodeConfig::test_tempo().with_hardfork(Some(TempoHardfork::T15.into()))).await;
    assert_eq!(api.anvil_classify_transaction(raw).unwrap(), PaymentLaneClassification::payment());
}

/// A fork error that defers one transaction doesn't keep an expired transaction from another
/// sender in the pool, since running the deferred one can't reopen its validity window.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_fork_drops_expired_tx_after_deferred_fork_error() {
    let (_source_api, source_handle) = spawn(NodeConfig::test_tempo()).await;
    let source = source_handle.http_provider();
    let deployer = source_handle.dev_accounts().next().unwrap();
    let deploy = TransactionRequest::default()
        .with_from(deployer)
        .with_deploy_code(bytes!("6003600c60003960036000f3425400"))
        .with_gas_limit(10_000_000);
    let reader = source
        .send_transaction(WithOtherFields::new(deploy))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap()
        .contract_address
        .unwrap();

    let (fork_url, fail_storage) = spawn_rpc_proxy_failing_method_when_enabled(
        source_handle.http_endpoint(),
        "eth_getStorageAt",
    )
    .await;
    let (api, handle) = spawn(NodeConfig::test_tempo().with_eth_rpc_url(Some(fork_url))).await;
    let provider = handle.http_provider();
    api.anvil_set_auto_mine(false).await.unwrap();
    let accounts = provider.get_accounts().await.unwrap();
    let gas_price = provider.get_gas_price().await.unwrap();
    let valid_before =
        provider.get_block(BlockId::latest()).await.unwrap().unwrap().header.timestamp + 100;
    let send = |request| provider.raw_request::<_, B256>("eth_sendTransaction".into(), (request,));

    let expiring = send(serde_json::json!({
        "from": accounts[1],
        "type": "0x76",
        "gas": "0x1e8480",
        "maxFeePerGas": gas_price * 2,
        "maxPriorityFeePerGas": gas_price,
        "validBefore": valid_before,
        "calls": [tempo_transfer(Address::random(), U256::from(1))],
    }))
    .await
    .unwrap();
    // This transaction reads a storage slot named by the block timestamp, which fails upstream
    // while mining, and pays more, so it runs first.
    send(serde_json::json!({
        "from": accounts[0],
        "type": "0x76",
        "gas": "0x1e8480",
        "maxFeePerGas": gas_price * 20,
        "maxPriorityFeePerGas": gas_price * 10,
        "calls": [Call { to: TxKind::Call(reader), value: U256::ZERO, input: Bytes::new() }],
    }))
    .await
    .unwrap();

    fail_storage.store(true, Ordering::SeqCst);
    api.evm_set_next_block_timestamp(valid_before).unwrap();
    api.mine_one().await.unwrap();

    let status = provider.txpool_status().await.unwrap();
    assert_eq!((status.pending, status.queued), (1, 0));
    assert!(provider.get_transaction_by_hash(expiring).await.unwrap().is_none());
}

/// An expired transaction whose nonce is already used is stale, so its successor still runs.
#[tokio::test(flavor = "multi_thread")]
async fn test_tempo_expired_stale_tx_does_not_hold_back_successor() {
    let (api, handle) = spawn(NodeConfig::test_tempo()).await;
    let provider = handle.http_provider();
    api.anvil_set_auto_mine(false).await.unwrap();
    let from = handle.dev_accounts().next().unwrap();
    let valid_before =
        provider.get_block(BlockId::latest()).await.unwrap().unwrap().header.timestamp + 100;
    let send = |nonce: u64, valid_before: Option<u64>| {
        provider.raw_request::<_, B256>(
            "eth_sendTransaction".into(),
            (serde_json::json!({
                "from": from,
                "type": "0x76",
                "nonce": U256::from(nonce),
                "gas": "0x1e8480",
                "validBefore": valid_before,
                "calls": [tempo_transfer(Address::random(), U256::from(1))],
            }),),
        )
    };
    send(0, Some(valid_before)).await.unwrap();
    let successor = send(1, None).await.unwrap();

    api.anvil_set_nonce(from, U256::ONE).await.unwrap();
    api.evm_set_next_block_timestamp(valid_before).unwrap();
    api.mine_one().await.unwrap();

    let receipt = provider.get_transaction_receipt(successor).await.unwrap().unwrap();
    assert!(receipt.status());
}
