use crate::utils::http_provider;
use alloy_consensus::{SignableTransaction, transaction::TxEip7702};
use alloy_eips::eip7702::SignedAuthorization;
use alloy_network::{ReceiptResponse, TransactionBuilder, TxSignerSync, eip2718::Encodable2718};
use alloy_primitives::{Address, U256, address, bytes};
use alloy_provider::{
    PendingTransactionConfig, Provider,
    ext::{TraceApi, TxPoolApi},
    utils::Eip1559Estimation,
};
use alloy_rpc_types::{Authorization, Log, TransactionRequest};
use alloy_serde::WithOtherFields;
use alloy_signer::{Signature, SignerSync};
use alloy_signer_local::PrivateKeySigner;
use anvil::{NodeConfig, spawn};
use foundry_common::provider::RetryProvider;
use foundry_evm_hardforks::EthereumHardfork;
use std::sync::Arc;

const DEAD: Address = address!("0x000000000000000000000000000000000000dEaD");
const LOG_DATA: alloy_primitives::Bytes = bytes!("11112222");

fn prague() -> NodeConfig {
    NodeConfig::test().with_hardfork(Some(EthereumHardfork::Prague.into()))
}

fn sign_authorization(
    authority: &PrivateKeySigner,
    address: Address,
    nonce: u64,
) -> SignedAuthorization {
    let authorization = Authorization { chain_id: U256::from(31337u64), address, nonce };
    let signature = authority.sign_hash_sync(&authorization.signature_hash()).unwrap();
    authorization.into_signed(signature)
}

async fn deploy_logger(
    provider: &RetryProvider,
    from: Address,
) -> (Authorization, Eip1559Estimation) {
    // deploy simple contract forwarding calldata to LOG0
    // PUSH7(CALLDATASIZE PUSH0 PUSH0 CALLDATACOPY CALLDATASIZE PUSH0 LOG0) PUSH0 MSTORE PUSH1(7)
    // PUSH1(25) RETURN
    let logger_bytecode = bytes!("66365f5f37365fa05f5260076019f3");

    let eip1559_est = provider.estimate_eip1559_fees().await.unwrap();

    let tx = TransactionRequest::default()
        .with_from(from)
        .into_create()
        .with_nonce(0)
        .with_max_fee_per_gas(eip1559_est.max_fee_per_gas)
        .with_max_priority_fee_per_gas(eip1559_est.max_priority_fee_per_gas)
        .with_input(logger_bytecode);

    let receipt = provider
        .send_transaction(WithOtherFields::new(tx))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();

    assert!(receipt.status());

    let contract = receipt.contract_address.unwrap();
    let authorization = Authorization {
        chain_id: U256::from(31337u64),
        address: contract,
        nonce: provider.get_transaction_count(from).await.unwrap(),
    };
    (authorization, eip1559_est)
}

/// Builds a transaction to the delegating EOA `from` whose calldata the logger emits.
fn logger_call(
    from: Address,
    authorization: SignedAuthorization,
    fees: Eip1559Estimation,
) -> TxEip7702 {
    TxEip7702 {
        max_fee_per_gas: fees.max_fee_per_gas,
        max_priority_fee_per_gas: fees.max_priority_fee_per_gas,
        gas_limit: 100000,
        chain_id: 31337,
        to: from,
        input: LOG_DATA,
        authorization_list: vec![authorization],
        ..Default::default()
    }
}

/// Asserts that the log was emitted by the EOA that signed the authorization.
fn assert_logged_by(logs: &[Log], from: Address) {
    let log = &logs[0];
    assert_eq!(log.address(), from);
    assert_eq!(log.topics().len(), 0);
    assert_eq!(log.data().data, LOG_DATA);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_send_eip7702_tx() {
    let (_api, handle) = spawn(prague()).await;
    let provider = http_provider(&handle.http_endpoint());
    let wallets = handle.dev_wallets().collect::<Vec<_>>();

    let from = wallets[0].address();
    let (authorization, eip1559_est) = deploy_logger(&provider, from).await;
    let signature = wallets[0].sign_hash_sync(&authorization.signature_hash()).unwrap();
    let mut tx = logger_call(from, authorization.into_signed(signature), eip1559_est);
    let signature = wallets[1].sign_transaction_sync(&mut tx).unwrap();

    let receipt = provider
        .send_raw_transaction(&tx.into_signed(signature).encoded_2718())
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert_logged_by(receipt.inner.inner.logs(), from);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_send_eip7702_request() {
    let (api, handle) = spawn(prague()).await;
    let provider = http_provider(&handle.http_endpoint());
    let wallets = handle.dev_wallets().collect::<Vec<_>>();

    let from = wallets[0].address();
    let (authorization, eip1559_est) = deploy_logger(&provider, from).await;
    let signature = wallets[0].sign_hash_sync(&authorization.signature_hash()).unwrap();
    let tx = logger_call(from, authorization.into_signed(signature), eip1559_est);

    let sender = wallets[1].address();
    let request = TransactionRequest::from_transaction(tx).with_from(sender);

    api.anvil_impersonate_account(sender).await.unwrap();
    let txhash = api.send_transaction(WithOtherFields::new(request)).await.unwrap();

    let txhash = provider
        .watch_pending_transaction(PendingTransactionConfig::new(txhash))
        .await
        .unwrap()
        .await
        .unwrap();

    let receipt = provider.get_transaction_receipt(txhash).await.unwrap().unwrap();
    assert_logged_by(receipt.inner.inner.logs(), from);
}

#[tokio::test(flavor = "multi_thread")]
async fn eip7702_authorization_bypass() {
    let (api, handle) = spawn(prague()).await;
    let provider = http_provider(&handle.http_endpoint());
    let wallets = handle.dev_wallets().collect::<Vec<_>>();

    let from = wallets[0].address();
    let (authorization, eip1559_est) = deploy_logger(&provider, from).await;
    let fake_auth_sig = Signature::new(U256::ZERO, U256::ZERO, true);
    api.anvil_impersonate_signature(fake_auth_sig.as_bytes().into(), from).await.unwrap();
    let mut tx = logger_call(from, authorization.into_signed(fake_auth_sig), eip1559_est);
    let signature = wallets[1].sign_transaction_sync(&mut tx).unwrap();

    let receipt = provider
        .send_raw_transaction(&tx.into_signed(signature).encoded_2718())
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert_logged_by(receipt.inner.inner.logs(), from);
}

// EIP-7702 refunds part of the 25000 charged per authorization only when the authority already
// exists, so authorizing a fresh account costs the full amount.
#[tokio::test(flavor = "multi_thread")]
async fn eip7702_refunds_only_existing_authorities() {
    let (_api, handle) = spawn(prague()).await;
    let provider = http_provider(&handle.http_endpoint());
    let wallets = handle.dev_wallets().collect::<Vec<_>>();

    // 21000 base, 64 for the four calldata bytes and 25000 for the authorization. An existing
    // authority is refunded 12500, capped at a fifth of the gas used.
    for (authority, gas_used) in
        [(PrivateKeySigner::random(), 46_064), (wallets[1].clone(), 46_064 - 46_064 / 5)]
    {
        let nonce = provider.get_transaction_count(authority.address()).await.unwrap();
        let tx = TransactionRequest {
            authorization_list: Some(vec![sign_authorization(&authority, DEAD, nonce)]),
            ..Default::default()
        }
        .with_from(wallets[0].address())
        .with_to(address!("0x0000000000000000000000000000000000001234"))
        .with_input(bytes!("12345678"));

        // Simulations refund only existing authorities, as mining does.
        let tx = WithOtherFields::new(tx);
        let access_list = provider.create_access_list(&tx).await.unwrap();
        assert_eq!(access_list.gas_used, U256::from(gas_used), "authority {}", authority.address());

        let receipt = provider.send_transaction(tx).await.unwrap().get_receipt().await.unwrap();
        assert!(receipt.status());
        assert_eq!(receipt.gas_used(), gas_used, "authority {}", authority.address());
    }
}

// EIP-8037 charges new-account state gas for an authority that does not exist yet, so estimates
// and replays must charge it as mining does.
// <https://github.com/foundry-rs/foundry/issues/18126>
#[tokio::test(flavor = "multi_thread")]
async fn eip7702_charges_state_gas_for_fresh_authorities() {
    let node_config = NodeConfig::test().with_hardfork(Some(EthereumHardfork::Amsterdam.into()));
    let (_api, handle) = spawn(node_config).await;
    let provider = http_provider(&handle.http_endpoint());
    let wallets = handle.dev_wallets().collect::<Vec<_>>();
    let authorize = |authority: &PrivateKeySigner| {
        WithOtherFields::new(
            TransactionRequest {
                authorization_list: Some(vec![sign_authorization(authority, DEAD, 0)]),
                ..Default::default()
            }
            .with_from(wallets[0].address())
            .with_to(address!("0x0000000000000000000000000000000000001234")),
        )
    };

    let existing = authorize(&wallets[1]);
    let existing_gas = provider.estimate_gas(existing.clone()).await.unwrap();
    let fresh = authorize(&PrivateKeySigner::random());
    let fresh_gas = provider.estimate_gas(fresh.clone()).await.unwrap();
    // A fresh authority also pays 183600 state gas to create its account.
    assert_eq!(fresh_gas, existing_gas + 183_600);

    for (tx, gas) in [(existing, existing_gas), (fresh, fresh_gas)] {
        let receipt = provider
            .send_transaction(tx.with_gas_limit(gas))
            .await
            .unwrap()
            .get_receipt()
            .await
            .unwrap();
        assert!(receipt.status());
        assert_eq!(receipt.gas_used(), gas);
    }

    // Without the state gas the transaction fails, and its replay must not delegate the authority.
    let authority = PrivateKeySigner::random();
    let receipt = provider
        .send_transaction(authorize(&authority).with_gas_limit(existing_gas))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert!(!receipt.status());
    let replay =
        provider.trace_replay_transaction(receipt.transaction_hash).state_diff().await.unwrap();
    let state_diff = replay.state_diff.unwrap();
    assert!(state_diff.contains_key(&wallets[0].address()));
    assert!(!state_diff.contains_key(&authority.address()));
}

// `eth_createAccessList` omits EIP-7702 authorities the transaction warms anyway, like geth.
#[tokio::test(flavor = "multi_thread")]
async fn eip7702_access_list_excludes_authorities() {
    let (api, handle) = spawn(prague()).await;
    let provider = http_provider(&handle.http_endpoint());
    let wallets = handle.dev_wallets().collect::<Vec<_>>();
    let authority = PrivateKeySigner::random();
    // Reads the `BALANCE` of the address in its calldata.
    let balance_of = address!("0x0000000000000000000000000000000000001234");
    api.anvil_set_code(balance_of, bytes!("6000353150")).await.unwrap();

    let tx = TransactionRequest {
        authorization_list: Some(vec![sign_authorization(&authority, balance_of, 0)]),
        ..Default::default()
    }
    .with_from(wallets[0].address())
    .with_to(balance_of)
    .with_input(authority.address().into_word().to_vec());
    let access_list =
        provider.create_access_list(&WithOtherFields::new(tx)).await.unwrap().access_list;
    assert!(access_list.0.is_empty(), "{access_list:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn eip7702_authorizations_promote_queued_transactions() {
    let (api, handle) = spawn(prague().with_no_mining(true)).await;
    let provider = http_provider(&handle.http_endpoint());
    let wallets = handle.dev_wallets().collect::<Vec<_>>();
    let authority = wallets[0].address();
    let recipient = wallets[2].address();
    let mut hashes = Vec::new();
    for nonce in 1..=2 {
        let tx =
            TransactionRequest::default().with_from(authority).with_to(recipient).with_nonce(nonce);
        hashes.push(*provider.send_transaction(WithOtherFields::new(tx)).await.unwrap().tx_hash());
    }

    // Another account sends authorizations that use nonces 0 and 1.
    let authorization_list =
        (0..2).map(|nonce| sign_authorization(&wallets[0], DEAD, nonce)).collect();
    let tx =
        TransactionRequest { authorization_list: Some(authorization_list), ..Default::default() }
            .with_from(wallets[1].address())
            .with_to(recipient);
    let _ = provider.send_transaction(WithOtherFields::new(tx)).await.unwrap();

    // Nonce 1 becomes stale and nonce 2 becomes ready.
    api.mine_one().await.unwrap();
    assert_eq!(provider.get_transaction_count(authority).await.unwrap(), 2);
    let status = provider.txpool_status().await.unwrap();
    assert_eq!((status.pending, status.queued), (1, 0));

    api.mine_one().await.unwrap();
    assert!(provider.get_transaction_by_hash(hashes[0]).await.unwrap().is_none());
    assert!(provider.get_transaction_receipt(hashes[1]).await.unwrap().unwrap().status());
}

// A transaction whose gas limit does not cover its authorizations is rejected when sent, like one
// below its calldata gas, instead of being dropped when the block runs it.
#[tokio::test(flavor = "multi_thread")]
async fn rejects_gas_limit_below_authorization_gas() {
    let (_api, handle) = spawn(prague()).await;
    let provider = http_provider(&handle.http_endpoint());
    let authorization = sign_authorization(
        &PrivateKeySigner::random(),
        address!("0x000000000000000000000000000000000000e3e3"),
        0,
    );
    let tx =
        TransactionRequest { authorization_list: Some(vec![authorization]), ..Default::default() }
            .with_from(handle.dev_accounts().next().unwrap())
            .with_to(address!("0x00000000000000000000000000000000000e1e1e"));

    // 21000 for the transaction and 25000 for its authorization.
    let err = provider
        .send_transaction(WithOtherFields::new(tx.clone().with_gas_limit(45_999)))
        .await
        .unwrap_err();
    let err = err.as_error_resp().unwrap();
    assert_eq!(err.code, -32000);
    assert_eq!(err.message, "intrinsic gas too low");
    assert_eq!(provider.get_block_number().await.unwrap(), 0);

    let receipt = provider
        .send_transaction(WithOtherFields::new(tx.with_gas_limit(46_000)))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert!(receipt.status());
}

// A transaction with an empty authorization list is invalid, so it is rejected when sent instead
// of being dropped when the block runs it.
#[tokio::test(flavor = "multi_thread")]
async fn rejects_empty_authorization_list() {
    let (_api, handle) = spawn(prague()).await;
    let provider = http_provider(&handle.http_endpoint());
    let wallet = handle.dev_wallets().next().unwrap();
    let fees = provider.estimate_eip1559_fees().await.unwrap();
    let mut tx = TxEip7702 {
        max_fee_per_gas: fees.max_fee_per_gas,
        max_priority_fee_per_gas: fees.max_priority_fee_per_gas,
        gas_limit: 100_000,
        chain_id: 31337,
        to: address!("0x00000000000000000000000000000000000e1e1e"),
        ..Default::default()
    };
    let signature = wallet.sign_transaction_sync(&mut tx).unwrap();

    let err =
        provider.send_raw_transaction(&tx.into_signed(signature).encoded_2718()).await.unwrap_err();
    let err = err.as_error_resp().unwrap();
    assert_eq!(err.code, -32003);
    assert_eq!(err.message, "EIP-7702 authorization list is empty");
}

// A transaction with an authorization by its own sender raises the nonce by two. Mining commits the
// block before the pool drops the transaction, which must not leave a stale pending nonce.
#[tokio::test(flavor = "multi_thread")]
async fn pending_nonce_includes_mined_self_authorization() {
    let (api, handle) = spawn(prague().with_no_mining(true)).await;
    let provider = http_provider(&handle.http_endpoint());
    let wallet = handle.dev_wallets().next().unwrap();
    let from = wallet.address();
    let tx = TransactionRequest {
        authorization_list: Some(vec![sign_authorization(&wallet, DEAD, 1)]),
        ..Default::default()
    }
    .with_from(from)
    .with_to(from);
    let hash = *provider.send_transaction(WithOtherFields::new(tx)).await.unwrap().tx_hash();
    let tx = provider.get_transaction_by_hash(hash).await.unwrap().unwrap();

    // Mine the transaction without removing it from the pool.
    api.backend.mine_block(vec![Arc::new(tx.try_into().unwrap())]).await.unwrap();
    assert_eq!(provider.txpool_status().await.unwrap().pending, 1);

    assert_eq!(provider.get_transaction_count(from).await.unwrap(), 2);
    assert_eq!(provider.get_transaction_count(from).pending().await.unwrap(), 2);
}
