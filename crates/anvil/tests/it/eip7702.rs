use crate::utils::http_provider;
use alloy_consensus::{SignableTransaction, transaction::TxEip7702};
use alloy_network::{ReceiptResponse, TransactionBuilder, TxSignerSync};
use alloy_primitives::{U256, address, bytes};
use alloy_provider::{
    PendingTransactionConfig, Provider,
    ext::{TraceApi, TxPoolApi},
};
use alloy_rpc_types::{Authorization, TransactionRequest};
use alloy_serde::WithOtherFields;
use alloy_signer::{Signature, SignerSync};
use alloy_signer_local::PrivateKeySigner;
use anvil::{NodeConfig, spawn};
use foundry_evm_hardforks::EthereumHardfork;

#[tokio::test(flavor = "multi_thread")]
async fn can_send_eip7702_tx() {
    let node_config = NodeConfig::test().with_hardfork(Some(EthereumHardfork::Prague.into()));
    let (_api, handle) = spawn(node_config).await;
    let provider = http_provider(&handle.http_endpoint());

    let wallets = handle.dev_wallets().collect::<Vec<_>>();

    // deploy simple contract forwarding calldata to LOG0
    // PUSH7(CALLDATASIZE PUSH0 PUSH0 CALLDATACOPY CALLDATASIZE PUSH0 LOG0) PUSH0 MSTORE PUSH1(7)
    // PUSH1(25) RETURN
    let logger_bytecode = bytes!("66365f5f37365fa05f5260076019f3");

    let eip1559_est = provider.estimate_eip1559_fees().await.unwrap();

    let from = wallets[0].address();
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
    let signature = wallets[0].sign_hash_sync(&authorization.signature_hash()).unwrap();
    let authorization = authorization.into_signed(signature);

    let log_data = bytes!("11112222");
    let mut tx = TxEip7702 {
        max_fee_per_gas: eip1559_est.max_fee_per_gas,
        max_priority_fee_per_gas: eip1559_est.max_priority_fee_per_gas,
        gas_limit: 100000,
        chain_id: 31337,
        to: from,
        input: bytes!("11112222"),
        authorization_list: vec![authorization],
        ..Default::default()
    };
    let signature = wallets[1].sign_transaction_sync(&mut tx).unwrap();

    let tx = tx.into_signed(signature);
    let mut encoded = Vec::new();
    tx.eip2718_encode(&mut encoded);

    let receipt =
        provider.send_raw_transaction(&encoded).await.unwrap().get_receipt().await.unwrap();
    let log = &receipt.inner.inner.logs()[0];
    // assert that log was from EOA which signed authorization
    assert_eq!(log.address(), from);
    assert_eq!(log.topics().len(), 0);
    assert_eq!(log.data().data, log_data);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_send_eip7702_request() {
    let node_config = NodeConfig::test().with_hardfork(Some(EthereumHardfork::Prague.into()));
    let (api, handle) = spawn(node_config).await;
    let provider = http_provider(&handle.http_endpoint());

    let wallets = handle.dev_wallets().collect::<Vec<_>>();

    // deploy simple contract forwarding calldata to LOG0
    // PUSH7(CALLDATASIZE PUSH0 PUSH0 CALLDATACOPY CALLDATASIZE PUSH0 LOG0) PUSH0 MSTORE PUSH1(7)
    // PUSH1(25) RETURN
    let logger_bytecode = bytes!("66365f5f37365fa05f5260076019f3");

    let eip1559_est = provider.estimate_eip1559_fees().await.unwrap();

    let from = wallets[0].address();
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
    let signature = wallets[0].sign_hash_sync(&authorization.signature_hash()).unwrap();
    let authorization = authorization.into_signed(signature);

    let log_data = bytes!("11112222");
    let tx = TxEip7702 {
        max_fee_per_gas: eip1559_est.max_fee_per_gas,
        max_priority_fee_per_gas: eip1559_est.max_priority_fee_per_gas,
        gas_limit: 100000,
        chain_id: 31337,
        to: from,
        input: bytes!("11112222"),
        authorization_list: vec![authorization],
        ..Default::default()
    };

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
    let log = &receipt.inner.inner.logs()[0];
    // assert that log was from EOA which signed authorization
    assert_eq!(log.address(), from);
    assert_eq!(log.topics().len(), 0);
    assert_eq!(log.data().data, log_data);
}

#[tokio::test(flavor = "multi_thread")]
async fn eip7702_authorization_bypass() {
    let node_config = NodeConfig::test().with_hardfork(Some(EthereumHardfork::Prague.into()));
    let (api, handle) = spawn(node_config).await;
    let provider = http_provider(&handle.http_endpoint());

    let wallets = handle.dev_wallets().collect::<Vec<_>>();

    // deploy simple contract forwarding calldata to LOG0
    // PUSH7(CALLDATASIZE PUSH0 PUSH0 CALLDATACOPY CALLDATASIZE PUSH0 LOG0) PUSH0 MSTORE PUSH1(7)
    // PUSH1(25) RETURN
    let logger_bytecode = bytes!("66365f5f37365fa05f5260076019f3");

    let eip1559_est = provider.estimate_eip1559_fees().await.unwrap();

    let from = wallets[0].address();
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
    let fake_auth_sig = Signature::new(U256::ZERO, U256::ZERO, true);
    api.anvil_impersonate_signature(fake_auth_sig.as_bytes().into(), from).await.unwrap();
    let authorization = authorization.into_signed(fake_auth_sig);

    let log_data = bytes!("11112222");
    let mut tx = TxEip7702 {
        max_fee_per_gas: eip1559_est.max_fee_per_gas,
        max_priority_fee_per_gas: eip1559_est.max_priority_fee_per_gas,
        gas_limit: 100000,
        chain_id: 31337,
        to: from,
        input: bytes!("11112222"),
        authorization_list: vec![authorization],
        ..Default::default()
    };
    let signature = wallets[1].sign_transaction_sync(&mut tx).unwrap();

    let tx = tx.into_signed(signature);
    let mut encoded = Vec::new();
    tx.eip2718_encode(&mut encoded);

    let receipt =
        provider.send_raw_transaction(&encoded).await.unwrap().get_receipt().await.unwrap();
    let log = &receipt.inner.inner.logs()[0];
    // assert that log was from EOA which signed authorization
    assert_eq!(log.address(), from);
    assert_eq!(log.topics().len(), 0);
    assert_eq!(log.data().data, log_data);
}

// EIP-7702 refunds part of the 25000 charged per authorization only when the authority already
// exists, so authorizing a fresh account costs the full amount.
#[tokio::test(flavor = "multi_thread")]
async fn eip7702_refunds_only_existing_authorities() {
    let node_config = NodeConfig::test().with_hardfork(Some(EthereumHardfork::Prague.into()));
    let (_api, handle) = spawn(node_config).await;
    let provider = http_provider(&handle.http_endpoint());
    let wallets = handle.dev_wallets().collect::<Vec<_>>();

    // 21000 base, 64 for the four calldata bytes and 25000 for the authorization. An existing
    // authority is refunded 12500, capped at a fifth of the gas used.
    for (authority, gas_used) in
        [(PrivateKeySigner::random(), 46_064), (wallets[1].clone(), 46_064 - 46_064 / 5)]
    {
        let authorization = Authorization {
            chain_id: U256::from(31337u64),
            address: address!("0x000000000000000000000000000000000000dEaD"),
            nonce: provider.get_transaction_count(authority.address()).await.unwrap(),
        };
        let signature = authority.sign_hash_sync(&authorization.signature_hash()).unwrap();
        let tx = TransactionRequest {
            authorization_list: Some(vec![authorization.into_signed(signature)]),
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
        let authorization = Authorization {
            chain_id: U256::from(31337u64),
            address: address!("0x000000000000000000000000000000000000dEaD"),
            nonce: 0,
        };
        let signature = authority.sign_hash_sync(&authorization.signature_hash()).unwrap();
        WithOtherFields::new(
            TransactionRequest {
                authorization_list: Some(vec![authorization.into_signed(signature)]),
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
    let node_config = NodeConfig::test().with_hardfork(Some(EthereumHardfork::Prague.into()));
    let (api, handle) = spawn(node_config).await;
    let provider = http_provider(&handle.http_endpoint());
    let wallets = handle.dev_wallets().collect::<Vec<_>>();
    let authority = PrivateKeySigner::random();
    // Reads the `BALANCE` of the address in its calldata.
    let balance_of = address!("0x0000000000000000000000000000000000001234");
    api.anvil_set_code(balance_of, bytes!("6000353150")).await.unwrap();

    let authorization =
        Authorization { chain_id: U256::from(31337u64), address: balance_of, nonce: 0 };
    let signature = authority.sign_hash_sync(&authorization.signature_hash()).unwrap();
    let tx = TransactionRequest {
        authorization_list: Some(vec![authorization.into_signed(signature)]),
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
    let node_config = NodeConfig::test()
        .with_hardfork(Some(EthereumHardfork::Prague.into()))
        .with_no_mining(true);
    let (api, handle) = spawn(node_config).await;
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
    let authorization_list = (0..2)
        .map(|nonce| {
            let authorization = Authorization {
                chain_id: U256::from(31337u64),
                address: address!("0x000000000000000000000000000000000000dEaD"),
                nonce,
            };
            let signature = wallets[0].sign_hash_sync(&authorization.signature_hash()).unwrap();
            authorization.into_signed(signature)
        })
        .collect();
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
    let node_config = NodeConfig::test().with_hardfork(Some(EthereumHardfork::Prague.into()));
    let (_api, handle) = spawn(node_config).await;
    let provider = http_provider(&handle.http_endpoint());
    let authority = PrivateKeySigner::random();
    let authorization = Authorization {
        chain_id: U256::from(31337u64),
        address: address!("0x000000000000000000000000000000000000e3e3"),
        nonce: 0,
    };
    let signature = authority.sign_hash_sync(&authorization.signature_hash()).unwrap();
    let tx = TransactionRequest {
        authorization_list: Some(vec![authorization.into_signed(signature)]),
        ..Default::default()
    }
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
