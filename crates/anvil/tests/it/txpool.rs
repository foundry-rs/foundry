//! txpool related tests

use alloy_consensus::Transaction;
use alloy_network::{AnyRpcTransaction, ReceiptResponse, TransactionBuilder, TransactionResponse};
use alloy_primitives::{TxHash, U256};
use alloy_provider::{Provider, ext::TxPoolApi};
use alloy_rpc_types::TransactionRequest;
use alloy_serde::WithOtherFields;
use anvil::{NodeConfig, eth::pool::transactions::TransactionOrder, spawn};
use std::time::Duration;
use tokio::time::sleep;

#[tokio::test(flavor = "multi_thread")]
async fn geth_txpool() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    api.anvil_set_auto_mine(false).await.unwrap();

    let account = provider.get_accounts().await.unwrap().remove(0);
    let value = U256::from(42);
    let gas_price = 221435145689u128;

    let tx = TransactionRequest::default()
        .with_to(account)
        .with_from(account)
        .with_value(value)
        .with_gas_price(gas_price);
    let tx = WithOtherFields::new(tx);

    // send a few transactions
    for _ in 0..10 {
        let _ = provider.send_transaction(tx.clone()).await.unwrap();
    }

    // we gave a 20s block time, should be plenty for us to get the txpool's content
    let status = provider.txpool_status().await.unwrap();
    assert_eq!(status.pending, 10);
    assert_eq!(status.queued, 0);

    let inspect = provider.txpool_inspect().await.unwrap();
    assert!(inspect.queued.is_empty());
    let summary = inspect.pending.get(&account).unwrap();
    for i in 0..10 {
        let tx_summary = summary.get(&i.to_string()).unwrap();
        assert_eq!(tx_summary.gas_price, gas_price);
        assert_eq!(tx_summary.value, value);
        assert_eq!(tx_summary.gas, 21000);
        assert_eq!(tx_summary.to.unwrap(), account);
    }

    let content = provider.txpool_content().await.unwrap();
    assert!(content.queued.is_empty());
    let content = content.pending.get(&account).unwrap();

    for nonce in 0..10 {
        assert!(content.contains_key(&nonce.to_string()));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn geth_txpool_separates_queued_transactions() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    api.anvil_set_auto_mine(false).await.unwrap();

    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let account = accounts[0].address();
    let recipient = accounts[1].address();
    let gas_price = 221435145689u128;

    let pending_value = U256::from(42);
    let pending_tx = TransactionRequest::default()
        .with_to(recipient)
        .with_from(account)
        .with_value(pending_value)
        .with_gas_price(gas_price)
        .with_nonce(0);
    let pending_tx = WithOtherFields::new(pending_tx);

    let queued_value = U256::from(84);
    let queued_tx = TransactionRequest::default()
        .with_to(recipient)
        .with_from(account)
        .with_value(queued_value)
        .with_gas_price(gas_price)
        .with_nonce(2);
    let queued_tx = WithOtherFields::new(queued_tx);

    let _ = provider.send_transaction(pending_tx).await.unwrap();
    let _ = provider.send_transaction(queued_tx).await.unwrap();

    let status = provider.txpool_status().await.unwrap();
    assert_eq!(status.pending, 1);
    assert_eq!(status.queued, 1);

    let inspect = provider.txpool_inspect().await.unwrap();
    let pending = inspect.pending.get(&account).unwrap();
    assert_eq!(pending.len(), 1);
    assert!(!pending.contains_key("2"));
    let pending_summary = pending.get("0").unwrap();
    assert_eq!(pending_summary.gas_price, gas_price);
    assert_eq!(pending_summary.value, pending_value);
    assert_eq!(pending_summary.gas, 21000);
    assert_eq!(pending_summary.to.unwrap(), recipient);

    let queued = inspect.queued.get(&account).unwrap();
    assert_eq!(queued.len(), 1);
    assert!(!queued.contains_key("0"));
    let queued_summary = queued.get("2").unwrap();
    assert_eq!(queued_summary.gas_price, gas_price);
    assert_eq!(queued_summary.value, queued_value);
    assert_eq!(queued_summary.gas, 21000);
    assert_eq!(queued_summary.to.unwrap(), recipient);

    let content = provider.txpool_content().await.unwrap();
    let pending = content.pending.get(&account).unwrap();
    assert_eq!(pending.len(), 1);
    assert!(pending.contains_key("0"));
    assert!(!pending.contains_key("2"));

    let queued = content.queued.get(&account).unwrap();
    assert_eq!(queued.len(), 1);
    assert!(queued.contains_key("2"));
    assert!(!queued.contains_key("0"));
}

#[tokio::test(flavor = "multi_thread")]
async fn mines_successor_after_nonce_fast_forward() {
    for (stale_gas_limit, successor_gas_limit) in
        [(21_000, 21_000), (30_000, 21_000), (30_000, 30_000)]
    {
        let (api, handle) = spawn(NodeConfig::test().with_no_mining(true)).await;
        let provider = handle.http_provider();
        let accounts = handle.dev_wallets().collect::<Vec<_>>();
        let sender = accounts[0].address();
        let recipient = accounts[1].address();
        let initial_balance = provider.get_balance(recipient).await.unwrap();
        let mut hashes = Vec::new();

        for nonce in 0..=1 {
            let tx = TransactionRequest::default()
                .with_to(recipient)
                .with_from(sender)
                .with_value(U256::from(nonce + 1))
                .with_nonce(nonce)
                .with_gas_limit(if nonce == 0 { stale_gas_limit } else { successor_gas_limit });
            let pending = provider.send_transaction(WithOtherFields::new(tx)).await.unwrap();
            hashes.push(*pending.tx_hash());
        }

        api.anvil_set_nonce(sender, U256::ONE).await.unwrap();
        if stale_gas_limit > 21_000 {
            api.evm_set_block_gas_limit(U256::from(21_000)).unwrap();
        }
        api.mine_one().await.unwrap();

        assert!(provider.get_transaction_receipt(hashes[0]).await.unwrap().is_none());
        if successor_gas_limit > 21_000 {
            assert!(provider.get_transaction_receipt(hashes[1]).await.unwrap().is_none());
            let status = provider.txpool_status().await.unwrap();
            assert_eq!((status.pending, status.queued), (1, 0));
            api.evm_set_block_gas_limit(U256::from(successor_gas_limit)).unwrap();
            api.mine_one().await.unwrap();
        }
        let receipt = provider.get_transaction_receipt(hashes[1]).await.unwrap().unwrap();
        assert!(receipt.status());
        assert_eq!(provider.get_balance(recipient).await.unwrap(), initial_balance + U256::from(2));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn set_nonce_promotes_queued_successor() {
    let (api, handle) = spawn(NodeConfig::test().with_no_mining(true)).await;
    let provider = handle.http_provider();
    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let sender = accounts[0].address();
    let recipient = accounts[1].address();
    let mut hashes = Vec::new();
    for nonce in 1..=2 {
        let tx =
            TransactionRequest::default().with_from(sender).with_to(recipient).with_nonce(nonce);
        hashes.push(*provider.send_transaction(WithOtherFields::new(tx)).await.unwrap().tx_hash());
    }
    let status = provider.txpool_status().await.unwrap();
    assert_eq!((status.pending, status.queued), (0, 2));

    // Nonce 1 becomes stale and nonce 2 becomes ready.
    api.anvil_set_nonce(sender, U256::from(2)).await.unwrap();
    let status = provider.txpool_status().await.unwrap();
    assert_eq!((status.pending, status.queued), (1, 0));

    api.mine_one().await.unwrap();
    assert!(provider.get_transaction_by_hash(hashes[0]).await.unwrap().is_none());
    assert!(provider.get_transaction_receipt(hashes[1]).await.unwrap().unwrap().status());
}

#[tokio::test(flavor = "multi_thread")]
async fn mines_queued_after_nonce_fills_gap() {
    let (api, handle) = spawn(NodeConfig::test().with_no_mining(true)).await;
    let provider = handle.http_provider();
    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let sender = accounts[0].address();

    let tx = TransactionRequest::default()
        .with_to(accounts[1].address())
        .with_from(sender)
        .with_nonce(5)
        .with_gas_limit(21_000);
    let hash = *provider.send_transaction(WithOtherFields::new(tx)).await.unwrap().tx_hash();
    let status = provider.txpool_status().await.unwrap();
    assert_eq!((status.pending, status.queued), (0, 1));

    // Rewinding the nonce after filling the gap queues the transaction again.
    api.anvil_set_nonce(sender, U256::from(5)).await.unwrap();
    api.anvil_set_nonce(sender, U256::ZERO).await.unwrap();
    api.mine_one().await.unwrap();
    assert!(provider.get_transaction_receipt(hash).await.unwrap().is_none());
    let status = provider.txpool_status().await.unwrap();
    assert_eq!((status.pending, status.queued), (0, 1));

    api.anvil_set_nonce(sender, U256::from(5)).await.unwrap();
    api.mine_one().await.unwrap();

    let receipt = provider.get_transaction_receipt(hash).await.unwrap().unwrap();
    assert!(receipt.status());
    let status = provider.txpool_status().await.unwrap();
    assert_eq!((status.pending, status.queued), (0, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn set_nonce_keeps_fifo_order_of_ready_transactions() {
    let config =
        NodeConfig::test().with_no_mining(true).with_transaction_order(TransactionOrder::Fifo);
    let (api, handle) = spawn(config).await;
    let provider = handle.http_provider();
    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let (a, b) = (accounts[0].address(), accounts[1].address());
    api.evm_set_block_gas_limit(U256::from(21_000)).unwrap();

    let mut hashes = Vec::new();
    for (from, nonce) in [(a, 0), (a, 1), (b, 0)] {
        let tx = TransactionRequest::default()
            .with_to(accounts[2].address())
            .with_from(from)
            .with_nonce(nonce)
            .with_gas_limit(21_000);
        hashes.push(*provider.send_transaction(WithOtherFields::new(tx)).await.unwrap().tx_hash());
    }
    api.mine_one().await.unwrap();
    assert!(provider.get_transaction_receipt(hashes[0]).await.unwrap().is_some());

    // Setting the current nonce keeps the sender's ready transaction ahead of later arrivals.
    api.anvil_set_nonce(a, U256::ONE).await.unwrap();
    api.mine_one().await.unwrap();

    assert!(provider.get_transaction_receipt(hashes[1]).await.unwrap().is_some());
    assert!(provider.get_transaction_receipt(hashes[2]).await.unwrap().is_none());
}

// Fast-forwarding past queued transactions releases them so they are pruned as stale instead of
// running after a later rewind.
#[tokio::test(flavor = "multi_thread")]
async fn set_nonce_fast_forward_prunes_skipped_queued_tx() {
    let (api, handle) = spawn(NodeConfig::test().with_no_mining(true)).await;
    let provider = handle.http_provider();
    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let sender = accounts[0].address();
    api.anvil_set_nonce(sender, U256::ONE).await.unwrap();

    let mut hashes = Vec::new();
    for nonce in 1..=2 {
        let tx = TransactionRequest::default()
            .with_to(accounts[1].address())
            .with_from(sender)
            .with_nonce(nonce)
            .with_gas_limit(21_000);
        hashes.push(*provider.send_transaction(WithOtherFields::new(tx)).await.unwrap().tx_hash());
    }
    api.anvil_set_nonce(sender, U256::ZERO).await.unwrap();
    api.anvil_set_nonce(sender, U256::from(2)).await.unwrap();
    api.mine_one().await.unwrap();

    assert!(provider.get_transaction_receipt(hashes[1]).await.unwrap().is_some());
    let status = provider.txpool_status().await.unwrap();
    assert_eq!((status.pending, status.queued), (0, 0));

    api.anvil_set_nonce(sender, U256::ONE).await.unwrap();
    api.mine_one().await.unwrap();
    assert!(provider.get_transaction_receipt(hashes[0]).await.unwrap().is_none());
}

// A stale nonce 0 transaction provides the same pool marker as a deposit, but must not stand in
// for the predecessor of a rewound transaction.
#[tokio::test(flavor = "multi_thread")]
async fn set_nonce_rewind_ignores_stale_nonce_zero_tx() {
    let (api, handle) = spawn(NodeConfig::test().with_no_mining(true)).await;
    let provider = handle.http_provider();
    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let sender = accounts[0].address();
    let transfer = |nonce| {
        WithOtherFields::new(
            TransactionRequest::default()
                .with_to(accounts[1].address())
                .with_from(sender)
                .with_nonce(nonce)
                .with_gas_limit(21_000),
        )
    };

    provider.send_transaction(transfer(0)).await.unwrap().tx_hash();
    api.anvil_set_nonce(sender, U256::from(3)).await.unwrap();
    let hash = *provider.send_transaction(transfer(3)).await.unwrap().tx_hash();
    api.anvil_set_nonce(sender, U256::from(2)).await.unwrap();
    api.mine_one().await.unwrap();
    provider.send_transaction(transfer(2)).await.unwrap().tx_hash();
    api.mine_one().await.unwrap();

    let receipt = provider.get_transaction_receipt(hash).await.unwrap().unwrap();
    assert!(receipt.status());
}

#[tokio::test(flavor = "multi_thread")]
async fn can_debug_clear_txpool() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    api.anvil_set_auto_mine(false).await.unwrap();

    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let account = accounts[0].address();
    let recipient = accounts[1].address();
    let gas_price = 221435145689u128;

    let pending_tx = TransactionRequest::default()
        .with_to(recipient)
        .with_from(account)
        .with_value(U256::from(42))
        .with_gas_price(gas_price)
        .with_nonce(0);
    let queued_tx = TransactionRequest::default()
        .with_to(recipient)
        .with_from(account)
        .with_value(U256::from(84))
        .with_gas_price(gas_price)
        .with_nonce(2);

    let _ = provider.send_transaction(WithOtherFields::new(pending_tx)).await.unwrap();
    let _ = provider.send_transaction(WithOtherFields::new(queued_tx)).await.unwrap();

    let status = provider.txpool_status().await.unwrap();
    assert_eq!(status.pending, 1);
    assert_eq!(status.queued, 1);

    let _: () = provider.client().request("debug_clearTxpool", ()).await.unwrap();

    let status = provider.txpool_status().await.unwrap();
    assert_eq!(status.pending, 0);
    assert_eq!(status.queued, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn geth_txpool_content_from_filters_sender() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    api.anvil_set_auto_mine(false).await.unwrap();

    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let sender = accounts[0].address();
    let other_sender = accounts[1].address();
    let recipient = accounts[2].address();
    let empty_sender = accounts[3].address();
    let gas_price = 221435145689u128;

    let sender_pending_tx = TransactionRequest::default()
        .with_to(recipient)
        .with_from(sender)
        .with_value(U256::from(42))
        .with_gas_price(gas_price)
        .with_nonce(0);
    let sender_pending_tx = WithOtherFields::new(sender_pending_tx);

    let sender_queued_tx = TransactionRequest::default()
        .with_to(recipient)
        .with_from(sender)
        .with_value(U256::from(84))
        .with_gas_price(gas_price)
        .with_nonce(2);
    let sender_queued_tx = WithOtherFields::new(sender_queued_tx);

    let other_pending_tx = TransactionRequest::default()
        .with_to(recipient)
        .with_from(other_sender)
        .with_value(U256::from(126))
        .with_gas_price(gas_price)
        .with_nonce(0);
    let other_pending_tx = WithOtherFields::new(other_pending_tx);

    let _ = provider.send_transaction(sender_pending_tx).await.unwrap();
    let _ = provider.send_transaction(sender_queued_tx).await.unwrap();
    let _ = provider.send_transaction(other_pending_tx).await.unwrap();

    let status = provider.txpool_status().await.unwrap();
    assert_eq!(status.pending, 2);
    assert_eq!(status.queued, 1);

    let content = provider.txpool_content_from(sender).await.unwrap();
    assert_eq!(content.pending.len(), 1);
    assert_eq!(content.queued.len(), 1);

    let pending = content.pending.get("0").unwrap();
    assert_eq!(pending.from(), sender);
    assert!(!content.pending.contains_key("2"));

    let queued = content.queued.get("2").unwrap();
    assert_eq!(queued.from(), sender);
    assert!(!content.queued.contains_key("0"));

    let other_content = provider.txpool_content_from(other_sender).await.unwrap();
    assert_eq!(other_content.pending.len(), 1);
    assert_eq!(other_content.pending.get("0").unwrap().from(), other_sender);
    assert!(other_content.queued.is_empty());

    let empty_content = provider.txpool_content_from(empty_sender).await.unwrap();
    assert!(empty_content.pending.is_empty());
    assert!(empty_content.queued.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn can_filter_full_pending_transactions() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    api.anvil_set_auto_mine(false).await.unwrap();

    let account = provider.get_accounts().await.unwrap().remove(0);
    let value = U256::from(42);
    let tx = TransactionRequest::default().with_to(account).with_from(account).with_value(value);
    let tx = WithOtherFields::new(tx);

    let hash_filter: String =
        provider.client().request("eth_newPendingTransactionFilter", (false,)).await.unwrap();
    let full_filter: String =
        provider.client().request("eth_newPendingTransactionFilter", (true,)).await.unwrap();

    let pending = provider.send_transaction(tx).await.unwrap();
    let tx_hash = *pending.tx_hash();

    let mut hash_changes = Vec::new();
    for _ in 0..100 {
        let changes: Vec<TxHash> = provider
            .client()
            .request("eth_getFilterChanges", (hash_filter.clone(),))
            .await
            .unwrap();
        if !changes.is_empty() {
            hash_changes = changes;
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }

    let mut full_changes = Vec::new();
    for _ in 0..100 {
        let changes: Vec<AnyRpcTransaction> = provider
            .client()
            .request("eth_getFilterChanges", (full_filter.clone(),))
            .await
            .unwrap();
        if !changes.is_empty() {
            full_changes = changes;
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }

    assert_eq!(hash_changes, vec![tx_hash]);
    assert_eq!(full_changes.len(), 1);

    let full_tx = &full_changes[0];
    assert_eq!(full_tx.inner.tx_hash(), tx_hash);
    assert_eq!(full_tx.inner.value(), value);
}

// Cf. https://github.com/foundry-rs/foundry/issues/11239
#[tokio::test(flavor = "multi_thread")]
async fn accepts_spend_after_funding_when_pool_checks_disabled() {
    // Spawn with pool balance checks disabled
    let (api, handle) = spawn(NodeConfig::test().with_disable_pool_balance_checks(true)).await;
    let provider = handle.http_provider();

    // Work with pending pool (no automine)
    api.anvil_set_auto_mine(false).await.unwrap();

    // Funder is a dev account controlled by the node
    let funder = provider.get_accounts().await.unwrap().remove(0);

    // Recipient/spender is a random address with zero balance that we'll impersonate
    let spender = alloy_primitives::Address::random();
    api.anvil_set_balance(spender, U256::ZERO).await.unwrap();
    api.anvil_impersonate_account(spender).await.unwrap();

    // Ensure tx1 (funding) has higher gas price so it's mined before tx2 within the same block
    let gas_price_fund = 2_000_000_000_000u128; // 2_000 gwei
    let gas_price_spend = 1_000_000_000u128; // 1 gwei

    let fund_value = U256::from(1_000_000_000_000_000_000u128); // 1 ether

    // tx1: fund spender from funder
    let tx1 = TransactionRequest::default()
        .with_from(funder)
        .with_to(spender)
        .with_value(fund_value)
        .with_gas_price(gas_price_fund);
    let tx1 = WithOtherFields::new(tx1);

    // tx2: spender attempts to send value greater than their pre-funding balance (0),
    // which would normally be rejected by pool balance checks, but should be accepted when disabled
    let spend_value = fund_value - U256::from(21_000u64) * U256::from(gas_price_spend);
    let tx2 = TransactionRequest::default()
        .with_from(spender)
        .with_to(funder)
        .with_value(spend_value)
        .with_gas_limit(21_000)
        .with_gas_price(gas_price_spend);
    let tx2 = WithOtherFields::new(tx2);

    // Publish both transactions (funding first, then spend-before-funding-is-mined)
    let sent1 = provider.send_transaction(tx1).await.unwrap();
    let sent2 = provider.send_transaction(tx2).await.unwrap();

    // Both should be accepted into the pool (pending)
    let status = provider.txpool_status().await.unwrap();
    assert_eq!(status.pending, 2);
    assert_eq!(status.queued, 0);

    // Mine a block and ensure both succeed
    api.evm_mine(None).await.unwrap();

    let receipt1 = sent1.get_receipt().await.unwrap();
    let receipt2 = sent2.get_receipt().await.unwrap();
    assert!(receipt1.status());
    assert!(receipt2.status());
}

/// Queued replacements must remove the previous transaction.
#[tokio::test(flavor = "multi_thread")]
async fn queued_tx_replacement_removes_old_tx() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    _api.anvil_set_auto_mine(false).await.unwrap();

    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let account = accounts[0].address();
    let recipient = accounts[1].address();
    let gas_price_base = 221435145689u128;

    // Nonce 5 remains queued until nonces 0 through 4 arrive.
    let make_tx = |gas_price: u128| {
        WithOtherFields::new(
            TransactionRequest::default()
                .with_to(recipient)
                .with_from(account)
                .with_value(U256::ONE)
                .with_gas_price(gas_price)
                .with_nonce(5),
        )
    };

    let first = provider.send_transaction(make_tx(gas_price_base)).await.unwrap();
    let first_hash = *first.tx_hash();
    let status = provider.txpool_status().await.unwrap();
    assert_eq!(status.queued, 1, "first tx should be queued");

    let second = provider.send_transaction(make_tx(gas_price_base * 2)).await.unwrap();
    let second_hash = *second.tx_hash();

    let status = provider.txpool_status().await.unwrap();
    assert_eq!(status.queued, 1, "replacement must remove the old queued tx, not stack it");
    assert!(provider.get_transaction_by_hash(first_hash).await.unwrap().is_none());
    assert!(provider.get_transaction_by_hash(second_hash).await.unwrap().is_some());

    // A second replacement checks that marker cleanup preserves replacement tracking.
    let third = provider.send_transaction(make_tx(gas_price_base * 3)).await.unwrap();
    let third_hash = *third.tx_hash();
    let status = provider.txpool_status().await.unwrap();
    assert_eq!(status.queued, 1);
    assert!(provider.get_transaction_by_hash(second_hash).await.unwrap().is_none());
    assert!(provider.get_transaction_by_hash(third_hash).await.unwrap().is_some());

    // Underpriced replacements must still be rejected.
    let underpriced_err =
        provider.send_transaction(make_tx(gas_price_base * 2 + 1)).await.unwrap_err();
    let msg = format!("{underpriced_err:?}").to_lowercase();
    assert!(msg.contains("underpriced"), "expected underpriced rejection, got: {msg}");

    let status = provider.txpool_status().await.unwrap();
    assert_eq!(status.queued, 1);
    assert!(provider.get_transaction_by_hash(third_hash).await.unwrap().is_some());

    // Fill the nonce gap to check marker cleanup also preserves promotion and mining.
    for nonce in 0..5u64 {
        let filler = WithOtherFields::new(
            TransactionRequest::default()
                .with_to(recipient)
                .with_from(account)
                .with_value(U256::ONE)
                .with_gas_price(gas_price_base)
                .with_nonce(nonce),
        );
        let _ = provider.send_transaction(filler).await.unwrap();
    }
    _api.evm_mine(None).await.unwrap();
    _api.evm_mine(None).await.unwrap();

    let receipt = provider.get_transaction_receipt(third_hash).await.unwrap();
    assert!(
        receipt.is_some_and(|r| r.status()),
        "the surviving replacement tx must mine successfully once its nonce gap is filled"
    );
}

/// Dropping a transaction must also search the queued pool.
#[tokio::test(flavor = "multi_thread")]
async fn anvil_drop_transaction_removes_queued_tx() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    api.anvil_set_auto_mine(false).await.unwrap();

    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let account = accounts[0].address();
    let recipient = accounts[1].address();

    let tx = WithOtherFields::new(
        TransactionRequest::default()
            .with_to(recipient)
            .with_from(account)
            .with_value(U256::ONE)
            .with_gas_price(221435145689u128)
            .with_nonce(5),
    );
    let sent = provider.send_transaction(tx).await.unwrap();
    let hash = *sent.tx_hash();

    let status = provider.txpool_status().await.unwrap();
    assert_eq!(status.queued, 1);

    let dropped = api.anvil_drop_transaction(hash).await.unwrap();
    assert_eq!(dropped, Some(hash), "anvil_dropTransaction should report the queued tx as dropped");

    let status = provider.txpool_status().await.unwrap();
    assert_eq!(status.queued, 0, "the queued tx must actually be removed from the pool");
    assert!(provider.get_transaction_by_hash(hash).await.unwrap().is_none());
}

/// Dropping a transaction must also remove transactions that depend on its nonce.
#[tokio::test(flavor = "multi_thread")]
async fn anvil_drop_transaction_removes_nonce_dependents() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    api.anvil_set_auto_mine(false).await.unwrap();

    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let account = accounts[0].address();
    let recipient = accounts[1].address();
    let transaction = |nonce| {
        WithOtherFields::new(
            TransactionRequest::default()
                .with_to(recipient)
                .with_from(account)
                .with_value(U256::ONE)
                .with_nonce(nonce),
        )
    };

    let first = provider.send_transaction(transaction(0)).await.unwrap();
    let first_hash = *first.tx_hash();
    let dependent = provider.send_transaction(transaction(1)).await.unwrap();
    let dependent_hash = *dependent.tx_hash();
    let transitive_dependent = provider.send_transaction(transaction(2)).await.unwrap();
    let transitive_dependent_hash = *transitive_dependent.tx_hash();

    let status = provider.txpool_status().await.unwrap();
    assert_eq!(status.pending, 3);

    let dropped = api.anvil_drop_transaction(first_hash).await.unwrap();
    assert_eq!(dropped, Some(first_hash));

    let status = provider.txpool_status().await.unwrap();
    assert_eq!(status.pending, 0);
    assert!(provider.get_transaction_by_hash(dependent_hash).await.unwrap().is_none());
    assert!(provider.get_transaction_by_hash(transitive_dependent_hash).await.unwrap().is_none());
}

/// Dropping a queued transaction must also remove its queued nonce dependents.
#[tokio::test(flavor = "multi_thread")]
async fn anvil_drop_transaction_removes_queued_nonce_dependents() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    api.anvil_set_auto_mine(false).await.unwrap();

    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let account = accounts[0].address();
    let recipient = accounts[1].address();
    let transaction = |nonce| {
        WithOtherFields::new(
            TransactionRequest::default()
                .with_to(recipient)
                .with_from(account)
                .with_value(U256::ONE)
                .with_nonce(nonce),
        )
    };

    let first_hash = *provider.send_transaction(transaction(5)).await.unwrap().tx_hash();
    let dependent_hash = *provider.send_transaction(transaction(6)).await.unwrap().tx_hash();
    let transitive_hash = *provider.send_transaction(transaction(7)).await.unwrap().tx_hash();

    let status = provider.txpool_status().await.unwrap();
    assert_eq!(status.queued, 3);

    assert_eq!(api.anvil_drop_transaction(first_hash).await.unwrap(), Some(first_hash));

    let status = provider.txpool_status().await.unwrap();
    assert_eq!(status.queued, 0);
    assert!(provider.get_transaction_by_hash(dependent_hash).await.unwrap().is_none());
    assert!(provider.get_transaction_by_hash(transitive_hash).await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn evm_revert_restores_transaction_pool() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    api.anvil_set_auto_mine(false).await.unwrap();

    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let sender = accounts[0].address();
    let recipient = accounts[1].address();
    let transaction = |nonce| {
        WithOtherFields::new(
            TransactionRequest::default()
                .with_to(recipient)
                .with_from(sender)
                .with_value(U256::ONE)
                .with_nonce(nonce),
        )
    };

    let pending_hash = *provider.send_transaction(transaction(0)).await.unwrap().tx_hash();
    let queued_hash = *provider.send_transaction(transaction(2)).await.unwrap().tx_hash();
    let snapshot = api.evm_snapshot().await.unwrap();
    let later_hash = *provider.send_transaction(transaction(1)).await.unwrap().tx_hash();
    let later_snapshot = api.evm_snapshot().await.unwrap();

    api.mine_one().await.unwrap();
    assert_eq!(provider.txpool_status().await.unwrap().pending, 0);

    assert!(api.evm_revert(snapshot).await.unwrap());
    assert!(!api.evm_revert(later_snapshot).await.unwrap());

    let status = provider.txpool_status().await.unwrap();
    assert_eq!(status.pending, 1);
    assert_eq!(status.queued, 1);
    assert!(provider.get_transaction_by_hash(pending_hash).await.unwrap().is_some());
    assert!(provider.get_transaction_by_hash(queued_hash).await.unwrap().is_some());
    assert!(provider.get_transaction_by_hash(later_hash).await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn evm_revert_wakes_autominer_for_restored_transactions() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    api.anvil_set_auto_mine(false).await.unwrap();

    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let hash = *provider
        .send_transaction(WithOtherFields::new(
            TransactionRequest::default()
                .with_from(accounts[0].address())
                .with_to(accounts[1].address())
                .with_value(U256::ONE),
        ))
        .await
        .unwrap()
        .tx_hash();
    let snapshot = api.evm_snapshot().await.unwrap();
    api.mine_one().await.unwrap();

    api.anvil_set_auto_mine(true).await.unwrap();
    assert!(api.evm_revert(snapshot).await.unwrap());

    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if provider.get_transaction_receipt(hash).await.unwrap().is_some() {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}
