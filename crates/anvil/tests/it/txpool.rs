//! txpool related tests

use alloy_consensus::Transaction;
use alloy_network::{AnyRpcTransaction, ReceiptResponse, TransactionBuilder, TransactionResponse};
use alloy_primitives::{Address, TxHash, U256};
use alloy_provider::{Provider, ext::TxPoolApi};
use alloy_rpc_types::{TransactionRequest, txpool::TxpoolStatus};
use alloy_serde::WithOtherFields;
use anvil::{NodeConfig, eth::pool::transactions::TransactionOrder, spawn};
use foundry_common::provider::RetryProvider;
use std::time::Duration;
use tokio::time::sleep;

const GAS_PRICE: u128 = 221435145689;

fn transfer(from: Address, to: Address, nonce: u64) -> WithOtherFields<TransactionRequest> {
    WithOtherFields::new(
        TransactionRequest::default().with_from(from).with_to(to).with_nonce(nonce),
    )
}

async fn send(provider: &RetryProvider, tx: WithOtherFields<TransactionRequest>) -> TxHash {
    *provider.send_transaction(tx).await.unwrap().tx_hash()
}

/// Sends a pending nonce 0 transfer of 42 wei and a queued nonce 2 transfer of 84 wei.
async fn send_pending_and_queued(provider: &RetryProvider, from: Address, to: Address) {
    send(provider, transfer(from, to, 0).with_value(U256::from(42)).with_gas_price(GAS_PRICE))
        .await;
    send(provider, transfer(from, to, 2).with_value(U256::from(84)).with_gas_price(GAS_PRICE))
        .await;
}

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
    send_pending_and_queued(&provider, account, recipient).await;

    let status = provider.txpool_status().await.unwrap();
    assert_eq!(status.pending, 1);
    assert_eq!(status.queued, 1);

    let inspect = provider.txpool_inspect().await.unwrap();
    for (kind, summaries, nonce, value) in
        [("pending", &inspect.pending, "0", 42), ("queued", &inspect.queued, "2", 84)]
    {
        let summaries = summaries.get(&account).unwrap();
        assert_eq!(summaries.len(), 1, "{kind}");
        let summary = summaries.get(nonce).unwrap();
        assert_eq!(summary.gas_price, GAS_PRICE, "{kind}");
        assert_eq!(summary.value, U256::from(value), "{kind}");
        assert_eq!(summary.gas, 21000, "{kind}");
        assert_eq!(summary.to.unwrap(), recipient, "{kind}");
    }

    let content = provider.txpool_content().await.unwrap();
    for (kind, txs, nonce) in [("pending", &content.pending, "0"), ("queued", &content.queued, "2")]
    {
        let txs = txs.get(&account).unwrap();
        assert_eq!(txs.len(), 1, "{kind}");
        assert!(txs.contains_key(nonce), "{kind}");
    }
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
            let tx = transfer(sender, recipient, nonce)
                .with_value(U256::from(nonce + 1))
                .with_gas_limit(if nonce == 0 { stale_gas_limit } else { successor_gas_limit });
            hashes.push(send(&provider, tx).await);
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
        hashes.push(send(&provider, transfer(sender, recipient, nonce)).await);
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

    let hash =
        send(&provider, transfer(sender, accounts[1].address(), 5).with_gas_limit(21_000)).await;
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
        let tx = transfer(from, accounts[2].address(), nonce).with_gas_limit(21_000);
        hashes.push(send(&provider, tx).await);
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
        let tx = transfer(sender, accounts[1].address(), nonce).with_gas_limit(21_000);
        hashes.push(send(&provider, tx).await);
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
    let tx = |nonce| transfer(sender, accounts[1].address(), nonce).with_gas_limit(21_000);

    send(&provider, tx(0)).await;
    api.anvil_set_nonce(sender, U256::from(3)).await.unwrap();
    let hash = send(&provider, tx(3)).await;
    api.anvil_set_nonce(sender, U256::from(2)).await.unwrap();
    api.mine_one().await.unwrap();
    send(&provider, tx(2)).await;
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
    send_pending_and_queued(&provider, accounts[0].address(), accounts[1].address()).await;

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

    send_pending_and_queued(&provider, sender, recipient).await;
    let other_pending_tx =
        transfer(other_sender, recipient, 0).with_value(U256::from(126)).with_gas_price(GAS_PRICE);
    send(&provider, other_pending_tx).await;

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
    let gas_price_base = GAS_PRICE;

    // Nonce 5 remains queued until nonces 0 through 4 arrive.
    let make_tx = |gas_price: u128| {
        transfer(account, recipient, 5).with_value(U256::ONE).with_gas_price(gas_price)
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
        let filler = transfer(account, recipient, nonce)
            .with_value(U256::ONE)
            .with_gas_price(gas_price_base);
        send(&provider, filler).await;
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
    let tx = transfer(accounts[0].address(), accounts[1].address(), 5)
        .with_value(U256::ONE)
        .with_gas_price(GAS_PRICE);
    let hash = send(&provider, tx).await;

    let status = provider.txpool_status().await.unwrap();
    assert_eq!(status.queued, 1);

    let dropped = api.anvil_drop_transaction(hash).await.unwrap();
    assert_eq!(dropped, Some(hash), "anvil_dropTransaction should report the queued tx as dropped");

    let status = provider.txpool_status().await.unwrap();
    assert_eq!(status.queued, 0, "the queued tx must actually be removed from the pool");
    assert!(provider.get_transaction_by_hash(hash).await.unwrap().is_none());
}

/// Dropping a pending or queued transaction must also remove the transactions that depend on its
/// nonce.
#[tokio::test(flavor = "multi_thread")]
async fn anvil_drop_transaction_removes_nonce_dependents() {
    for (case, first_nonce) in [("pending", 0), ("queued", 5)] {
        let (api, handle) = spawn(NodeConfig::test()).await;
        let provider = handle.http_provider();

        api.anvil_set_auto_mine(false).await.unwrap();

        let accounts = handle.dev_wallets().collect::<Vec<_>>();
        let mut hashes = Vec::new();
        for nonce in first_nonce..first_nonce + 3 {
            let tx =
                transfer(accounts[0].address(), accounts[1].address(), nonce).with_value(U256::ONE);
            hashes.push(send(&provider, tx).await);
        }

        let status = provider.txpool_status().await.unwrap();
        let in_pool = |status: &TxpoolStatus| {
            if first_nonce == 0 { status.pending } else { status.queued }
        };
        assert_eq!(in_pool(&status), 3, "{case}");

        assert_eq!(api.anvil_drop_transaction(hashes[0]).await.unwrap(), Some(hashes[0]), "{case}");

        let status = provider.txpool_status().await.unwrap();
        assert_eq!(in_pool(&status), 0, "{case}");
        for hash in &hashes[1..] {
            assert!(provider.get_transaction_by_hash(*hash).await.unwrap().is_none(), "{case}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn evm_revert_restores_transaction_pool() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    api.anvil_set_auto_mine(false).await.unwrap();

    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let transaction =
        |nonce| transfer(accounts[0].address(), accounts[1].address(), nonce).with_value(U256::ONE);

    let pending_hash = send(&provider, transaction(0)).await;
    let queued_hash = send(&provider, transaction(2)).await;
    let snapshot = api.evm_snapshot().await.unwrap();
    let later_hash = send(&provider, transaction(1)).await;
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
