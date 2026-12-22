use crate::{
    abi::{Greeter, Multicall, SimpleStorage},
    utils::{connect_pubsub, http_provider_with_signer},
};
use alloy_consensus::{Header, SignableTransaction, Transaction, TxEip1559, TxEnvelope, TxLegacy};
use alloy_eips::{eip2718::Encodable2718, eip7825::MAX_TX_GAS_LIMIT_OSAKA as TX_GAS_LIMIT_CAP};
use alloy_network::{
    AnyRpcTransaction, EthereumWallet, Network, ReceiptResponse, TransactionBuilder,
    TransactionResponse, TxSignerSync, eip2718::Decodable2718,
};
use alloy_primitives::{
    Address, B256, Bytes, FixedBytes, TxHash, TxKind, U64, U256, address, b256, bytes, hex,
    map::B256HashSet,
};
use alloy_provider::{PendingTransactionBuilder, Provider, WsConnect};
use alloy_rlp::Decodable;
use alloy_rpc_types::{
    AccessList, AccessListItem, AccessListResult, BlockId, BlockNumberOrTag, BlockOverrides,
    BlockTransactions, TransactionRequest,
    state::{AccountOverride, EvmOverrides, StateOverride, StateOverridesBuilder},
};
use alloy_serde::WithOtherFields;
use alloy_signer::Signer;
use alloy_sol_types::SolValue;
use anvil::{NodeConfig, eth::pool::transactions::TransactionOrder, spawn};
use anvil_core::{
    eth::block::Block,
    types::{ReorgOptions, TransactionData},
};
use eyre::Ok;
use foundry_common::provider::RetryProvider;
use foundry_evm_hardforks::EthereumHardfork;
use foundry_primitives::FoundryReceiptEnvelope;
use futures::{FutureExt, StreamExt, future::join_all};
use std::time::{Duration, Instant};
use tokio::time::timeout;

#[tokio::test(flavor = "multi_thread")]
async fn can_transfer_eth() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let from = accounts[0].address();
    let to = accounts[1].address();

    let nonce = provider.get_transaction_count(from).await.unwrap();
    assert!(nonce == 0);

    let balance_before = provider.get_balance(to).await.unwrap();

    let amount = handle.genesis_balance().checked_div(U256::from(2u64)).unwrap();

    // craft the tx
    // specify the `from` field so that the client knows which account to use
    let tx = TransactionRequest::default().to(to).value(amount).from(from);
    let tx = WithOtherFields::new(tx);
    // broadcast it via the eth_sendTransaction API
    let tx = provider.send_transaction(tx).await.unwrap();

    let tx = tx.get_receipt().await.unwrap();

    assert_eq!(tx.block_number, Some(1));
    assert_eq!(tx.transaction_index, Some(0));

    let nonce = provider.get_transaction_count(from).await.unwrap();

    assert_eq!(nonce, 1);

    let to_balance = provider.get_balance(to).await.unwrap();

    assert_eq!(balance_before.saturating_add(amount), to_balance);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_get_pending_transactions() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    api.anvil_set_auto_mine(false).await.unwrap();

    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let sender = accounts[0].address();
    let other_sender = accounts[1].address();
    let recipient = accounts[2].address();

    let sender_tx =
        TransactionRequest::default().from(sender).to(recipient).value(U256::ONE).nonce(0);
    let sender_tx = provider.send_transaction(WithOtherFields::new(sender_tx)).await.unwrap();

    let queued_tx =
        TransactionRequest::default().from(sender).to(recipient).value(U256::from(2)).nonce(2);
    let queued_tx = provider.send_transaction(WithOtherFields::new(queued_tx)).await.unwrap();

    let other_tx = TransactionRequest::default()
        .from(other_sender)
        .to(recipient)
        .value(U256::from(3))
        .nonce(0);
    let other_tx = provider.send_transaction(WithOtherFields::new(other_tx)).await.unwrap();

    let pending: Vec<AnyRpcTransaction> =
        provider.client().request("eth_pendingTransactions", ()).await.unwrap();
    let hashes = pending.iter().map(|tx| B256::from(*tx.inner.tx_hash())).collect::<B256HashSet>();

    assert_eq!(pending.len(), 2);
    assert!(hashes.contains(sender_tx.tx_hash()));
    assert!(hashes.contains(other_tx.tx_hash()));
    assert!(!hashes.contains(queued_tx.tx_hash()));
    assert!(pending.iter().any(|tx| tx.from() == sender));
    assert!(pending.iter().any(|tx| tx.from() == other_sender));
}

#[tokio::test(flavor = "multi_thread")]
async fn pending_transactions_report_max_fee_as_gas_price() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    api.anvil_set_auto_mine(false).await.unwrap();

    let sender = handle.dev_accounts().next().unwrap();
    let max_fee = 100_000_000_000u128;
    let tip = 1_000_000_000u128;
    let tx = TransactionRequest::default()
        .from(sender)
        .to(Address::random())
        .value(U256::ONE)
        .max_fee_per_gas(max_fee)
        .max_priority_fee_per_gas(tip);
    let tx = provider.send_transaction(WithOtherFields::new(tx)).await.unwrap();
    let hash = *tx.tx_hash();

    let by_hash = provider.get_transaction_by_hash(hash).await.unwrap().unwrap();
    let by_sender_nonce =
        provider.get_transaction_by_sender_nonce(sender, 0).await.unwrap().unwrap();
    let pending: Vec<AnyRpcTransaction> =
        provider.client().request("eth_pendingTransactions", ()).await.unwrap();
    for tx in [&by_hash, &by_sender_nonce, &pending[0]] {
        assert_eq!(tx.effective_gas_price, Some(max_fee));
    }

    api.mine_one().await.unwrap();
    let mined = provider.get_transaction_by_hash(hash).await.unwrap().unwrap();
    let block = provider.get_block(mined.block_number.unwrap().into()).await.unwrap().unwrap();
    let base_fee = block.header.base_fee_per_gas.unwrap() as u128;
    assert_eq!(mined.effective_gas_price, Some(base_fee + tip));
}

#[tokio::test(flavor = "multi_thread")]
async fn can_order_transactions() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    // disable automine
    api.anvil_set_auto_mine(false).await.unwrap();

    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let from = accounts[0].address();
    let to = accounts[1].address();

    let amount = handle.genesis_balance().checked_div(U256::from(2u64)).unwrap();

    let gas_price = provider.get_gas_price().await.unwrap();

    // craft the tx with lower price
    let mut tx = TransactionRequest::default().to(to).from(from).value(amount);

    tx.set_gas_price(gas_price);
    let tx = WithOtherFields::new(tx);
    let tx_lower = provider.send_transaction(tx).await.unwrap();

    // craft the tx with higher price
    let mut tx = TransactionRequest::default().to(from).from(to).value(amount);

    tx.set_gas_price(gas_price + 1);
    let tx = WithOtherFields::new(tx);
    let tx_higher = provider.send_transaction(tx).await.unwrap();

    // manually mine the block with the transactions
    api.mine_one().await.unwrap();

    let higher_price = tx_higher.get_receipt().await.unwrap().transaction_hash;
    let lower_price = tx_lower.get_receipt().await.unwrap().transaction_hash;

    // get the block, await receipts
    let block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();

    assert_eq!(block.transactions, BlockTransactions::Hashes(vec![higher_price, lower_price]))
}

// Fee ordering must rank EIP-1559 transactions by the effective miner tip, not the fee cap.
#[tokio::test(flavor = "multi_thread")]
async fn can_order_transactions_by_effective_tip() {
    let gwei = 1_000_000_000u128;
    let (api, handle) = spawn(NodeConfig::test().with_base_fee(Some(gwei as u64))).await;
    let provider = handle.http_provider();
    api.anvil_set_auto_mine(false).await.unwrap();

    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let send = async |from: Address, max_fee: u128, tip: u128| {
        let tx = TransactionRequest::default()
            .from(from)
            .to(accounts[2].address())
            .max_fee_per_gas(max_fee)
            .max_priority_fee_per_gas(tip);
        provider.send_transaction(WithOtherFields::new(tx)).await.unwrap()
    };

    // Sent first with the higher fee cap, but pays the miner only 1 gwei.
    let high_cap = send(accounts[0].address(), 100 * gwei, gwei).await;
    // Sent second with the lower fee cap, but pays the miner 2 gwei.
    let high_tip = send(accounts[1].address(), 3 * gwei, 2 * gwei).await;

    api.mine_one().await.unwrap();

    let high_tip = high_tip.get_receipt().await.unwrap().transaction_hash;
    let high_cap = high_cap.get_receipt().await.unwrap().transaction_hash;
    let block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
    assert_eq!(block.transactions, BlockTransactions::Hashes(vec![high_tip, high_cap]));
}

// Tips must be compared at the base fee of the block being mined, not the base fee at admission.
#[tokio::test(flavor = "multi_thread")]
async fn can_order_transactions_by_tip_at_mining_base_fee() {
    let gwei = 1_000_000_000u128;
    for base_fee in [100 * gwei, 87_500_000_000] {
        let (api, handle) = spawn(NodeConfig::test()).await;
        let provider = handle.http_provider();
        api.anvil_set_auto_mine(false).await.unwrap();

        let accounts = handle.dev_wallets().collect::<Vec<_>>();
        let send = async |from: Address, nonce: u64, max_fee: u128, tip: u128| {
            let tx = TransactionRequest::default()
                .from(from)
                .to(accounts[2].address())
                .nonce(nonce)
                .max_fee_per_gas(max_fee)
                .max_priority_fee_per_gas(tip);
            provider.send_transaction(WithOtherFields::new(tx)).await.unwrap()
        };

        // Admit both contenders at 100 gwei, with the first queued behind a nonce gap.
        api.anvil_set_next_block_base_fee_per_gas(U256::from(100 * gwei)).await.unwrap();
        let queued = send(accounts[0].address(), 1, 110 * gwei, 30 * gwei).await;
        let independent = send(accounts[1].address(), 0, 150 * gwei, 15 * gwei).await;
        let predecessor = send(accounts[0].address(), 0, 200 * gwei, 100 * gwei).await;

        api.anvil_set_next_block_base_fee_per_gas(U256::from(base_fee)).await.unwrap();
        api.mine_one().await.unwrap();

        let predecessor = predecessor.get_receipt().await.unwrap().transaction_hash;
        let queued = queued.get_receipt().await.unwrap().transaction_hash;
        let independent = independent.get_receipt().await.unwrap().transaction_hash;
        // At 100 gwei, tips are 10 and 15 gwei; at 87.5 gwei, they are 22.5 and 15 gwei.
        // The high-base case rejects always-zero ranking; the low-base case rejects stale ranking.
        let expected = if base_fee == 100 * gwei {
            vec![predecessor, independent, queued]
        } else {
            vec![predecessor, queued, independent]
        };
        let block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
        assert_eq!(block.transactions, BlockTransactions::Hashes(expected), "base fee {base_fee}");
    }
}

// A transaction whose fee cap is below the block's base fee waits for a lower base fee, like its
// sender's later transactions.
#[tokio::test(flavor = "multi_thread")]
async fn keeps_transactions_with_fee_cap_below_base_fee() {
    let gwei = 1_000_000_000u128;
    // Auto mining selects one transaction at a time, in arrival order.
    let config = || {
        NodeConfig::test()
            .with_max_transactions(Some(1))
            .with_transaction_order(TransactionOrder::Fifo)
    };
    // The second config skips pool validation, so execution rejects the fee cap.
    for config in [config(), config().with_disable_pool_balance_checks(true)] {
        let (api, handle) = spawn(config).await;
        let provider = handle.http_provider();
        api.anvil_set_mining_paused(true).await.unwrap();

        let accounts = handle.dev_wallets().collect::<Vec<_>>();
        let send = async |from: Address, nonce: u64, max_fee: u128| {
            let tx = TransactionRequest::default()
                .from(from)
                .to(accounts[2].address())
                .nonce(nonce)
                .max_fee_per_gas(max_fee)
                .max_priority_fee_per_gas(gwei);
            *provider.send_transaction(WithOtherFields::new(tx)).await.unwrap().tx_hash()
        };
        let low = send(accounts[0].address(), 0, 2 * gwei).await;
        let successor = send(accounts[0].address(), 1, 100 * gwei).await;
        let other = send(accounts[1].address(), 0, 100 * gwei).await;

        api.anvil_set_next_block_base_fee_per_gas(U256::from(40 * gwei)).await.unwrap();
        api.mine_one().await.unwrap();
        let block = provider.get_block(BlockId::latest()).await.unwrap().unwrap();
        assert_eq!(block.transactions, BlockTransactions::Hashes(vec![other]));
        let status = api.txpool_status().await.unwrap();
        assert_eq!((status.pending, status.queued), (2, 0));

        // Auto mining skips the waiting transactions, without extra blocks for them.
        let number = provider.get_block_number().await.unwrap();
        api.anvil_set_mining_paused(false).await.unwrap();
        let next = send(accounts[1].address(), 1, 100 * gwei).await;
        let receipt = PendingTransactionBuilder::new(provider.root().clone(), next).get_receipt();
        let receipt = timeout(Duration::from_secs(5), receipt).await.unwrap().unwrap();
        assert_eq!(receipt.block_number, Some(number + 1));
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(provider.get_block_number().await.unwrap(), number + 1);
        let status = api.txpool_status().await.unwrap();
        assert_eq!((status.pending, status.queued), (2, 0));

        // Lowering the base fee mines them, one per block.
        api.anvil_set_next_block_base_fee_per_gas(U256::from(gwei)).await.unwrap();
        for (offset, hash) in [(2, low), (3, successor)] {
            let receipt =
                PendingTransactionBuilder::new(provider.root().clone(), hash).get_receipt();
            let receipt = timeout(Duration::from_secs(5), receipt).await.unwrap().unwrap();
            assert_eq!(receipt.block_number, Some(number + offset));
        }
    }
}

// A waiting transaction that `anvil_setNonce` made stale no longer holds back its successor.
#[tokio::test(flavor = "multi_thread")]
async fn set_nonce_releases_successor_of_waiting_transaction() {
    let gwei = 1_000_000_000u128;
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    api.anvil_set_mining_paused(true).await.unwrap();

    let from = handle.dev_wallets().next().unwrap().address();
    let send = async |nonce: u64, max_fee: u128| {
        let tx = TransactionRequest::default()
            .from(from)
            .to(Address::random())
            .nonce(nonce)
            .max_fee_per_gas(max_fee)
            .max_priority_fee_per_gas(gwei);
        *provider.send_transaction(WithOtherFields::new(tx)).await.unwrap().tx_hash()
    };
    send(0, 2 * gwei).await;
    let successor = send(1, 100 * gwei).await;

    api.anvil_set_next_block_base_fee_per_gas(U256::from(40 * gwei)).await.unwrap();
    api.anvil_set_nonce(from, U256::from(1)).await.unwrap();
    api.anvil_set_mining_paused(false).await.unwrap();

    let receipt = PendingTransactionBuilder::new(provider.root().clone(), successor).get_receipt();
    timeout(Duration::from_secs(5), receipt).await.unwrap().unwrap();
}

// A waiting transaction that `anvil_loadState` made stale no longer holds back its successor.
#[tokio::test(flavor = "multi_thread")]
async fn load_state_releases_successor_of_waiting_transaction() {
    let gwei = 1_000_000_000u128;
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let from = handle.dev_wallets().next().unwrap().address();
    api.anvil_set_nonce(from, U256::from(1)).await.unwrap();
    let state = api.anvil_dump_state(None).await.unwrap();
    api.anvil_set_nonce(from, U256::ZERO).await.unwrap();

    api.anvil_set_mining_paused(true).await.unwrap();
    let send = async |nonce: u64, max_fee: u128| {
        let tx = TransactionRequest::default()
            .from(from)
            .to(Address::random())
            .nonce(nonce)
            .max_fee_per_gas(max_fee)
            .max_priority_fee_per_gas(gwei);
        *provider.send_transaction(WithOtherFields::new(tx)).await.unwrap().tx_hash()
    };
    send(0, 2 * gwei).await;
    let successor = send(1, 100 * gwei).await;
    // Nonce 0 can't pay the base fee, so it waits and holds nonce 1 back.
    api.anvil_set_next_block_base_fee_per_gas(U256::from(40 * gwei)).await.unwrap();
    api.anvil_set_mining_paused(false).await.unwrap();

    api.anvil_load_state(state).await.unwrap();

    let receipt = PendingTransactionBuilder::new(provider.root().clone(), successor).get_receipt();
    timeout(Duration::from_secs(5), receipt).await.unwrap().unwrap();
}

// A waiting transaction that `anvil_reorg` made stale no longer holds back its successor.
#[tokio::test(flavor = "multi_thread")]
async fn reorg_releases_successor_of_waiting_transaction() {
    let gwei = 1_000_000_000u128;
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let from = handle.dev_wallets().next().unwrap().address();
    api.mine_one().await.unwrap();
    api.anvil_set_mining_paused(true).await.unwrap();

    let send = async |nonce: u64, max_fee: u128| {
        let tx = TransactionRequest::default()
            .from(from)
            .to(Address::random())
            .nonce(nonce)
            .max_fee_per_gas(max_fee)
            .max_priority_fee_per_gas(gwei);
        *provider.send_transaction(WithOtherFields::new(tx)).await.unwrap().tx_hash()
    };
    send(0, 2 * gwei).await;
    let successor = send(1, 100 * gwei).await;

    // The replacement block spends nonce 0, so the pooled nonce 0 can never be mined.
    let replay = TransactionRequest::default().from(from).to(Address::random());
    let tx_block_pairs = vec![(TransactionData::JSON(WithOtherFields::new(replay)), 0)];
    api.anvil_reorg(ReorgOptions { depth: 1, tx_block_pairs }).await.unwrap();
    api.anvil_set_next_block_base_fee_per_gas(U256::from(40 * gwei)).await.unwrap();
    api.anvil_set_mining_paused(false).await.unwrap();

    let receipt = PendingTransactionBuilder::new(provider.root().clone(), successor).get_receipt();
    timeout(Duration::from_secs(5), receipt).await.unwrap().unwrap();
}

// A rollback that undoes a later nonce change drops a pooled transaction it made stale, so the
// stale transaction no longer holds back its sender's next one.
#[tokio::test(flavor = "multi_thread")]
async fn rollback_releases_successor_of_waiting_transaction() {
    let gwei = 1_000_000_000u128;
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let from = handle.dev_wallets().next().unwrap().address();
    let tx = TransactionRequest::default().from(from).to(Address::random());
    provider.send_transaction(WithOtherFields::new(tx)).await.unwrap().get_receipt().await.unwrap();
    api.mine_one().await.unwrap();
    api.anvil_set_nonce(from, U256::ZERO).await.unwrap();
    api.anvil_set_mining_paused(true).await.unwrap();

    let send = async |nonce: u64, max_fee: u128| {
        let tx = TransactionRequest::default()
            .from(from)
            .to(Address::random())
            .nonce(nonce)
            .max_fee_per_gas(max_fee)
            .max_priority_fee_per_gas(gwei);
        *provider.send_transaction(WithOtherFields::new(tx)).await.unwrap().tx_hash()
    };
    send(0, 2 * gwei).await;
    let successor = send(1, 100 * gwei).await;

    // Rolling back to block 1 restores nonce 1, so the pooled nonce 0 can never be mined.
    api.anvil_rollback(Some(1)).await.unwrap();
    api.anvil_set_next_block_base_fee_per_gas(U256::from(40 * gwei)).await.unwrap();
    api.anvil_set_mining_paused(false).await.unwrap();

    let receipt = PendingTransactionBuilder::new(provider.root().clone(), successor).get_receipt();
    timeout(Duration::from_secs(5), receipt).await.unwrap().unwrap();
}

// An empty block that lowers the base fee mines the transactions it made affordable.
#[tokio::test(flavor = "multi_thread")]
async fn empty_block_lowering_base_fee_mines_waiting_transaction() {
    let gwei = 1_000_000_000u128;
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    api.anvil_set_mining_paused(true).await.unwrap();

    let tx = TransactionRequest::default()
        .from(handle.dev_wallets().next().unwrap().address())
        .to(Address::random())
        .max_fee_per_gas(36 * gwei)
        .max_priority_fee_per_gas(gwei);
    let hash = *provider.send_transaction(WithOtherFields::new(tx)).await.unwrap().tx_hash();
    api.anvil_set_next_block_base_fee_per_gas(U256::from(40 * gwei)).await.unwrap();
    api.anvil_set_mining_paused(false).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(provider.get_transaction_receipt(hash).await.unwrap().is_none());

    // The empty block lowers the next base fee to 35 gwei.
    api.mine_one().await.unwrap();

    let receipt = PendingTransactionBuilder::new(provider.root().clone(), hash).get_receipt();
    timeout(Duration::from_secs(5), receipt).await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn can_respect_nonces() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let from = accounts[0].address();
    let to = accounts[1].address();

    let nonce = provider.get_transaction_count(from).await.unwrap();
    let amount = handle.genesis_balance().checked_div(U256::from(3u64)).unwrap();

    let tx = TransactionRequest::default().to(to).value(amount).from(from).nonce(nonce + 1);

    let tx = WithOtherFields::new(tx);

    // send the transaction with higher nonce than on chain
    let higher_pending_tx = provider.send_transaction(tx).await.unwrap();

    // ensure the listener for ready transactions times out
    let mut listener = api.new_ready_transactions();
    let res = timeout(Duration::from_millis(1500), listener.next()).await;
    res.unwrap_err();

    let tx = TransactionRequest::default().to(to).value(amount).from(from).nonce(nonce);

    let tx = WithOtherFields::new(tx);
    // send with the actual nonce which is mined immediately
    let tx = provider.send_transaction(tx).await.unwrap();

    let tx = tx.get_receipt().await.unwrap();
    // this will unblock the currently pending tx
    let higher_tx = higher_pending_tx.get_receipt().await.unwrap(); // Awaits endlessly here due to alloy/#389

    let block = provider.get_block(1.into()).await.unwrap().unwrap();
    assert_eq!(2, block.transactions.len());
    assert_eq!(
        BlockTransactions::Hashes(vec![tx.transaction_hash, higher_tx.transaction_hash]),
        block.transactions
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn can_replace_transaction() {
    let (api, handle) = spawn(NodeConfig::test()).await;

    // disable auto mining
    api.anvil_set_auto_mine(false).await.unwrap();

    let provider = handle.http_provider();

    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let from = accounts[0].address();
    let to = accounts[1].address();

    let nonce = provider.get_transaction_count(from).await.unwrap();
    let gas_price = provider.get_gas_price().await.unwrap();
    let amount = handle.genesis_balance().checked_div(U256::from(3u64)).unwrap();

    let tx = TransactionRequest::default().to(to).value(amount).from(from).nonce(nonce);

    let mut tx = WithOtherFields::new(tx);

    tx.set_gas_price(gas_price);
    // send transaction with lower gas price
    let _lower_priced_pending_tx = provider.send_transaction(tx.clone()).await.unwrap();

    tx.set_gas_price(gas_price + 1);
    // send the same transaction with higher gas price
    let higher_priced_pending_tx = provider.send_transaction(tx).await.unwrap();

    let higher_tx_hash = *higher_priced_pending_tx.tx_hash();
    // mine exactly one block
    api.mine_one().await.unwrap();

    let block = provider.get_block(1.into()).await.unwrap().unwrap();

    assert_eq!(block.transactions.len(), 1);
    assert_eq!(BlockTransactions::Hashes(vec![higher_tx_hash]), block.transactions);

    // verify the higher priced transaction was included
    let higher_priced_receipt = higher_priced_pending_tx.get_receipt().await.unwrap();
    assert_eq!(higher_priced_receipt.transaction_hash, higher_tx_hash);

    // verify only one transaction was included in the block (lower priced was replaced)
    assert_eq!(1, block.transactions.len());
    assert_eq!(
        BlockTransactions::Hashes(vec![higher_priced_receipt.transaction_hash]),
        block.transactions
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn can_resend_transaction() {
    let (api, handle) = spawn(NodeConfig::test()).await;

    api.anvil_set_auto_mine(false).await.unwrap();

    let provider = handle.http_provider();

    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let from = accounts[0].address();
    let to = accounts[1].address();

    let nonce = provider.get_transaction_count(from).await.unwrap();
    let gas_price = provider.get_gas_price().await.unwrap();
    let amount = handle.genesis_balance().checked_div(U256::from(3u64)).unwrap();

    let tx = TransactionRequest::default()
        .to(to)
        .value(amount)
        .from(from)
        .nonce(nonce)
        .gas_price(gas_price);

    let tx = WithOtherFields::new(tx);
    let original_pending_tx = provider.send_transaction(tx.clone()).await.unwrap();

    let replacement_gas_price = gas_price + 1;
    let replacement_gas_limit = 22_000;
    let replacement_hash: TxHash = provider
        .client()
        .request(
            "eth_resend",
            (tx, Some(U256::from(replacement_gas_price)), Some(U64::from(replacement_gas_limit))),
        )
        .await
        .unwrap();

    assert_ne!(*original_pending_tx.tx_hash(), replacement_hash);

    api.mine_one().await.unwrap();

    let block = provider.get_block(1.into()).await.unwrap().unwrap();
    assert_eq!(BlockTransactions::Hashes(vec![replacement_hash]), block.transactions);

    let replacement_tx: AnyRpcTransaction =
        provider.get_transaction_by_hash(replacement_hash).await.unwrap().unwrap();
    assert_eq!(replacement_tx.inner.tx_hash(), replacement_hash);
    assert_eq!(replacement_tx.inner.gas_limit(), replacement_gas_limit);
    assert_eq!(Transaction::max_fee_per_gas(replacement_tx.inner()), replacement_gas_price);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_reject_invalid_resend_transaction() {
    let (api, handle) = spawn(NodeConfig::test()).await;

    api.anvil_set_auto_mine(false).await.unwrap();

    let provider = handle.http_provider();

    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let from = accounts[0].address();
    let to = accounts[1].address();

    let nonce = provider.get_transaction_count(from).await.unwrap();
    let gas_price = provider.get_gas_price().await.unwrap();
    let amount = handle.genesis_balance().checked_div(U256::from(3u64)).unwrap();

    let missing_nonce_tx =
        TransactionRequest::default().to(to).value(amount).from(from).gas_price(gas_price);
    let missing_nonce_resend: Result<TxHash, _> = provider
        .client()
        .request("eth_resend", (WithOtherFields::new(missing_nonce_tx), None::<U256>, None::<U64>))
        .await;
    assert!(missing_nonce_resend.unwrap_err().to_string().contains("missing transaction nonce"));

    let tx = TransactionRequest::default()
        .to(to)
        .value(amount)
        .from(from)
        .nonce(nonce)
        .gas_price(gas_price);

    let not_in_pool_resend: Result<TxHash, _> = provider
        .client()
        .request("eth_resend", (WithOtherFields::new(tx.clone()), None::<U256>, None::<U64>))
        .await;
    assert!(not_in_pool_resend.unwrap_err().to_string().contains("transaction not found"));

    let mut tx = WithOtherFields::new(tx);
    tx.set_gas_price(gas_price + 1);
    let pending_tx = provider.send_transaction(tx.clone()).await.unwrap();

    let underpriced_resend: Result<TxHash, _> = provider
        .client()
        .request("eth_resend", (tx, Some(U256::from(gas_price)), None::<U64>))
        .await;
    assert!(
        underpriced_resend.unwrap_err().to_string().contains("replacement transaction underpriced")
    );

    api.mine_one().await.unwrap();
    pending_tx.get_receipt().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn can_reject_too_high_gas_limits() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let from = accounts[0].address();
    let to = accounts[1].address();

    let gas_limit = api.gas_limit().to::<u64>();
    let amount = handle.genesis_balance().checked_div(U256::from(3u64)).unwrap();

    let tx =
        TransactionRequest::default().to(to).value(amount).from(from).with_gas_limit(gas_limit);

    let mut tx = WithOtherFields::new(tx);

    // send transaction with the exact gas limit
    let pending = provider.send_transaction(tx.clone()).await.unwrap();

    let pending_receipt = pending.get_receipt().await;
    assert!(pending_receipt.is_ok());

    tx.set_gas_limit(gas_limit + 1);

    // send transaction with higher gas limit
    let pending = provider.send_transaction(tx.clone()).await;

    assert!(pending.is_err());
    let err = pending.unwrap_err();
    assert!(err.to_string().contains("gas too high"));

    api.anvil_set_balance(from, U256::MAX).await.unwrap();

    tx.set_gas_limit(gas_limit);
    let pending = provider.send_transaction(tx).await;
    let _ = pending.unwrap();
}

// <https://github.com/foundry-rs/foundry/issues/8094>
#[tokio::test(flavor = "multi_thread")]
async fn can_mine_large_gas_limit() {
    let (_, handle) = spawn(NodeConfig::test().disable_block_gas_limit(true)).await;
    let provider = handle.http_provider();

    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let from = accounts[0].address();
    let to = accounts[1].address();

    let gas_limit = anvil::DEFAULT_GAS_LIMIT;
    let amount = handle.genesis_balance().checked_div(U256::from(3u64)).unwrap();

    let tx =
        TransactionRequest::default().to(to).value(amount).from(from).with_gas_limit(gas_limit);

    // send transaction with higher gas limit
    let pending = provider.send_transaction(WithOtherFields::new(tx)).await.unwrap();

    let _resp = pending.get_receipt().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn can_reject_underpriced_replacement() {
    let (api, handle) = spawn(NodeConfig::test()).await;

    // disable auto mining
    api.anvil_set_auto_mine(false).await.unwrap();

    let provider = handle.http_provider();

    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let from = accounts[0].address();
    let to = accounts[1].address();

    let nonce = provider.get_transaction_count(from).await.unwrap();
    let gas_price = provider.get_gas_price().await.unwrap();
    let amount = handle.genesis_balance().checked_div(U256::from(3u64)).unwrap();

    let tx = TransactionRequest::default().to(to).value(amount).from(from).nonce(nonce);

    let mut tx = WithOtherFields::new(tx);

    tx.set_gas_price(gas_price + 1);
    // send transaction with higher gas price
    let higher_priced_pending_tx = provider.send_transaction(tx.clone()).await.unwrap();

    tx.set_gas_price(gas_price);
    // send the same transaction with lower gas price
    let lower_priced_pending_tx = provider.send_transaction(tx).await;

    let replacement_err = lower_priced_pending_tx.unwrap_err();
    assert!(replacement_err.to_string().contains("replacement transaction underpriced"));

    // mine exactly one block
    api.mine_one().await.unwrap();
    let higher_priced_receipt = higher_priced_pending_tx.get_receipt().await.unwrap();

    // ensure that only the higher priced tx was mined
    let block = provider.get_block(1.into()).await.unwrap().unwrap();
    assert_eq!(1, block.transactions.len());
    assert_eq!(
        BlockTransactions::Hashes(vec![higher_priced_receipt.transaction_hash]),
        block.transactions
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn can_deploy_greeter_http() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let wallet = handle.dev_wallets().next().unwrap();

    let signer: EthereumWallet = wallet.clone().into();

    let alloy_provider = http_provider_with_signer(&handle.http_endpoint(), signer);

    let alloy_greeter_addr =
        Greeter::deploy_builder(alloy_provider.clone(), "Hello World!".to_string())
            // .legacy() unimplemented! in alloy
            .deploy()
            .await
            .unwrap();

    let alloy_greeter = Greeter::new(alloy_greeter_addr, alloy_provider);

    let greeting = alloy_greeter.greet().call().await.unwrap();

    assert_eq!("Hello World!", greeting);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_deploy_and_mine_manually() {
    let (api, handle) = spawn(NodeConfig::test()).await;

    // can mine in auto-mine mode
    api.evm_mine(None).await.unwrap();
    // disable auto mine
    api.anvil_set_auto_mine(false).await.unwrap();
    // can mine in manual mode
    api.evm_mine(None).await.unwrap();

    let provider = handle.http_provider();

    let wallet = handle.dev_wallets().next().unwrap();
    let from = wallet.address();

    let greeter_builder =
        Greeter::deploy_builder(provider.clone(), "Hello World!".to_string()).from(from);
    let greeter_calldata = greeter_builder.calldata();

    let tx = TransactionRequest::default().from(from).with_input(greeter_calldata.to_owned());

    let tx = WithOtherFields::new(tx);

    let tx = provider.send_transaction(tx).await.unwrap();

    // mine block with tx manually
    api.evm_mine(None).await.unwrap();

    let receipt = tx.get_receipt().await.unwrap();

    let address = receipt.contract_address.unwrap();
    let greeter_contract = Greeter::new(address, provider);
    let greeting = greeter_contract.greet().call().await.unwrap();
    assert_eq!("Hello World!", greeting);

    let set_greeting = greeter_contract.setGreeting("Another Message".to_string());
    let tx = set_greeting.send().await.unwrap();

    // mine block manually
    api.evm_mine(None).await.unwrap();

    let _tx = tx.get_receipt().await.unwrap();
    let greeting = greeter_contract.greet().call().await.unwrap();
    assert_eq!("Another Message", greeting);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_mine_automatically() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    // disable auto mine
    api.anvil_set_auto_mine(false).await.unwrap();

    let wallet = handle.dev_wallets().next().unwrap();

    let greeter_builder = Greeter::deploy_builder(provider.clone(), "Hello World!".to_string())
        .from(wallet.address());

    let greeter_calldata = greeter_builder.calldata();

    let tx = TransactionRequest::default()
        .from(wallet.address())
        .with_input(greeter_calldata.to_owned());

    let tx = WithOtherFields::new(tx);

    let sent_tx = provider.send_transaction(tx).await.unwrap();

    // re-enable auto mine
    api.anvil_set_auto_mine(true).await.unwrap();

    let receipt = sent_tx.get_receipt().await.unwrap();
    assert_eq!(receipt.block_number, Some(1));
}

#[tokio::test(flavor = "multi_thread")]
async fn can_call_greeter_historic() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let wallet = handle.dev_wallets().next().unwrap();

    let greeter_addr = Greeter::deploy_builder(provider.clone(), "Hello World!".to_string())
        .from(wallet.address())
        .deploy()
        .await
        .unwrap();

    let greeter_contract = Greeter::new(greeter_addr, provider.clone());

    let greeting = greeter_contract.greet().call().await.unwrap();
    assert_eq!("Hello World!", greeting);

    let block_number = provider.get_block_number().await.unwrap();

    let _receipt = greeter_contract
        .setGreeting("Another Message".to_string())
        .send()
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();

    let greeting = greeter_contract.greet().call().await.unwrap();
    assert_eq!("Another Message", greeting);

    // min
    api.mine_one().await.unwrap();

    // returns previous state
    let greeting =
        greeter_contract.greet().block(BlockId::number(block_number)).call().await.unwrap();
    assert_eq!("Hello World!", greeting);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_deploy_greeter_ws() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.ws_provider();

    let wallet = handle.dev_wallets().next().unwrap();

    let greeter_addr = Greeter::deploy_builder(provider.clone(), "Hello World!".to_string())
        .from(wallet.address())
        // .legacy() unimplemented! in alloy
        .deploy()
        .await
        .unwrap();

    let greeter_contract = Greeter::new(greeter_addr, provider.clone());

    let greeting = greeter_contract.greet().call().await.unwrap();
    assert_eq!("Hello World!", greeting);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_deploy_get_code() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.ws_provider();

    let wallet = handle.dev_wallets().next().unwrap();

    let greeter_addr = Greeter::deploy_builder(provider.clone(), "Hello World!".to_string())
        .from(wallet.address())
        .deploy()
        .await
        .unwrap();

    let code = provider.get_code_at(greeter_addr).await.unwrap();
    assert!(!code.as_ref().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn get_blocktimestamp_works() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let contract = Multicall::deploy(provider.clone()).await.unwrap();

    let timestamp = contract.getCurrentBlockTimestamp().call().await.unwrap();

    assert!(timestamp > U256::ONE);

    let latest_block =
        api.block_by_number(alloy_rpc_types::BlockNumberOrTag::Latest).await.unwrap().unwrap();

    let timestamp = contract.getCurrentBlockTimestamp().call().await.unwrap();
    assert_eq!(timestamp.to::<u64>(), latest_block.header.timestamp);

    // repeat call same result
    let timestamp = contract.getCurrentBlockTimestamp().call().await.unwrap();
    assert_eq!(timestamp.to::<u64>(), latest_block.header.timestamp);

    // mock timestamp
    let next_timestamp = timestamp.to::<u64>() + 1337;
    api.evm_set_next_block_timestamp(next_timestamp).unwrap();

    let timestamp =
        contract.getCurrentBlockTimestamp().block(BlockId::pending()).call().await.unwrap();
    assert_eq!(timestamp, U256::from(next_timestamp));

    // repeat call same result
    let timestamp =
        contract.getCurrentBlockTimestamp().block(BlockId::pending()).call().await.unwrap();
    assert_eq!(timestamp, U256::from(next_timestamp));
}

#[tokio::test(flavor = "multi_thread")]
async fn call_past_state() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let wallet = handle.dev_wallets().next().unwrap();
    let contract_addr =
        SimpleStorage::deploy_builder(provider.clone(), "initial value".to_string())
            .from(wallet.address())
            .deploy()
            .await
            .unwrap();

    let contract = SimpleStorage::new(contract_addr, provider.clone());

    let deployed_block = provider.get_block_number().await.unwrap();

    let value = contract.getValue().call().await.unwrap();
    assert_eq!(value, "initial value");

    let gas_price = api.gas_price();
    let set_tx = contract.setValue("hi".to_string()).gas_price(gas_price + 1);

    let _receipt = set_tx.send().await.unwrap().get_receipt().await.unwrap();

    // assert new value
    let value = contract.getValue().call().await.unwrap();
    assert_eq!(value, "hi");

    // assert previous value
    let value = contract.getValue().block(BlockId::number(deployed_block)).call().await.unwrap();
    assert_eq!(value, "initial value");

    let hash = provider.get_block(BlockId::number(1)).await.unwrap().unwrap().header.hash;
    let value = contract.getValue().block(BlockId::hash(hash)).call().await.unwrap();
    assert_eq!(value, "initial value");
}

#[tokio::test(flavor = "multi_thread")]
async fn can_handle_multiple_concurrent_transfers_with_same_nonce() {
    let (_api, handle) = spawn(NodeConfig::test()).await;

    let provider = handle.ws_provider();

    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let from = accounts[0].address();
    let to = accounts[1].address();

    let nonce = provider.get_transaction_count(from).await.unwrap();

    // explicitly set the nonce
    let tx = TransactionRequest::default()
        .to(to)
        .value(U256::from(100))
        .from(from)
        .nonce(nonce)
        .with_gas_limit(21000);

    let tx = WithOtherFields::new(tx);

    let mut tasks = Vec::new();
    for _ in 0..10 {
        let tx = tx.clone();
        let provider = provider.clone();
        let task = tokio::task::spawn(async move {
            provider.send_transaction(tx).await.unwrap().get_receipt().await
        });
        tasks.push(task);
    }

    // only one succeeded
    let successful_tx =
        join_all(tasks).await.into_iter().filter(|res| res.as_ref().is_ok()).count();
    assert_eq!(successful_tx, 1);

    assert_eq!(provider.get_transaction_count(from).await.unwrap(), 1u64);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_handle_multiple_concurrent_deploys_with_same_nonce() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.ws_provider();

    let wallet = handle.dev_wallets().next().unwrap();
    let from = wallet.address();
    let nonce = provider.get_transaction_count(from).await.unwrap();

    let mut tasks = Vec::new();

    let greeter = Greeter::deploy_builder(provider.clone(), "Hello World!".to_string());

    let greeter_calldata = greeter.calldata();

    let tx = TransactionRequest::default()
        .from(from)
        .with_input(greeter_calldata.to_owned())
        .nonce(nonce)
        .with_gas_limit(300_000);

    let tx = WithOtherFields::new(tx);

    for _ in 0..10 {
        let provider = provider.clone();
        let tx = tx.clone();
        let task = tokio::task::spawn(async move {
            Ok(provider.send_transaction(tx).await?.get_receipt().await.unwrap())
        });
        tasks.push(task);
    }

    // only one succeeded
    let successful_tx =
        join_all(tasks).await.into_iter().filter(|res| res.as_ref().unwrap().is_ok()).count();
    assert_eq!(successful_tx, 1);
    assert_eq!(provider.get_transaction_count(from).await.unwrap(), 1u64);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_handle_multiple_concurrent_transactions_with_same_nonce() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.ws_provider();

    let wallet = handle.dev_wallets().next().unwrap();
    let from = wallet.address();

    let greeter_contract =
        Greeter::deploy(provider.clone(), "Hello World!".to_string()).await.unwrap();

    let nonce = provider.get_transaction_count(from).await.unwrap();

    let mut tasks = Vec::new();

    let deploy = Greeter::deploy_builder(provider.clone(), "Hello World!".to_string());
    let deploy_calldata = deploy.calldata();
    let deploy_tx = TransactionRequest::default()
        .from(from)
        .with_input(deploy_calldata.to_owned())
        .nonce(nonce)
        .with_gas_limit(300_000);
    let deploy_tx = WithOtherFields::new(deploy_tx);

    let set_greeting = greeter_contract.setGreeting("Hello".to_string());
    let set_greeting_calldata = set_greeting.calldata();

    let set_greeting_tx = TransactionRequest::default()
        .from(from)
        .with_input(set_greeting_calldata.to_owned())
        .nonce(nonce)
        .with_gas_limit(300_000);
    let set_greeting_tx = WithOtherFields::new(set_greeting_tx);

    for idx in 0..10 {
        let provider = provider.clone();
        let task = if idx % 2 == 0 {
            let tx = deploy_tx.clone();
            tokio::task::spawn(async move {
                Ok(provider.send_transaction(tx).await?.get_receipt().await.unwrap())
            })
        } else {
            let tx = set_greeting_tx.clone();
            tokio::task::spawn(async move {
                Ok(provider.send_transaction(tx).await?.get_receipt().await.unwrap())
            })
        };

        tasks.push(task);
    }

    // only one succeeded
    let successful_tx =
        join_all(tasks).await.into_iter().filter(|res| res.as_ref().unwrap().is_ok()).count();
    assert_eq!(successful_tx, 1);
    assert_eq!(provider.get_transaction_count(from).await.unwrap(), nonce + 1);
}
#[tokio::test(flavor = "multi_thread")]
async fn can_get_pending_transaction() {
    let (api, handle) = spawn(NodeConfig::test()).await;

    // disable auto mining so we can check if we can return pending tx from the mempool
    api.anvil_set_auto_mine(false).await.unwrap();

    let provider = handle.http_provider();

    let from = handle.dev_wallets().next().unwrap().address();
    let tx = TransactionRequest::default().from(from).value(U256::from(1337)).to(Address::random());
    let tx = WithOtherFields::new(tx);
    let tx = provider.send_transaction(tx).await.unwrap();

    let pending = provider.get_transaction_by_hash(*tx.tx_hash()).await;
    assert!(pending.is_ok());

    api.mine_one().await.unwrap();
    let mined = provider.get_transaction_by_hash(*tx.tx_hash()).await.unwrap().unwrap();

    assert_eq!(mined.tx_hash(), pending.unwrap().unwrap().tx_hash());
}

#[tokio::test(flavor = "multi_thread")]
async fn can_listen_full_pending_transaction() {
    let (api, handle) = spawn(NodeConfig::test()).await;

    // Disable auto-mining so transactions remain pending
    api.anvil_set_auto_mine(false).await.unwrap();

    let provider = alloy_provider::ProviderBuilder::new()
        .connect_ws(WsConnect::new(handle.ws_endpoint()))
        .await
        .unwrap();

    // Subscribe to full pending transactions
    let sub = provider.subscribe_full_pending_transactions().await;
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let mut stream = sub.expect("Failed to subscribe to pending tx").into_stream().take(5);

    let from = handle.dev_wallets().next().unwrap().address();
    let tx = TransactionRequest::default().from(from).value(U256::from(1337)).to(Address::random());

    let tx = provider.send_transaction(tx).await.unwrap();

    // Wait for the subscription to yield a transaction
    let received = stream.next().await.expect("Failed to receive pending tx");

    assert_eq!(received.tx_hash(), *tx.tx_hash());
}

#[tokio::test(flavor = "multi_thread")]
async fn can_get_raw_transaction() {
    let (api, handle) = spawn(NodeConfig::test()).await;

    // first test the pending tx, disable auto mine
    api.anvil_set_auto_mine(false).await.unwrap();

    let provider = handle.http_provider();

    let from = handle.dev_wallets().next().unwrap().address();
    let tx = TransactionRequest::default().from(from).value(U256::from(1488)).to(Address::random());
    let tx = WithOtherFields::new(tx);
    let tx = provider.send_transaction(tx).await.unwrap();

    let res1 = api.raw_transaction(*tx.tx_hash()).await;
    assert!(res1.is_ok());

    api.mine_one().await.unwrap();
    let res2 = api.raw_transaction(*tx.tx_hash()).await;

    assert_eq!(res1.unwrap(), res2.unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn can_get_raw_receipts() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    api.anvil_set_auto_mine(false).await.unwrap();

    let provider = handle.http_provider();
    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let first = TransactionRequest::default()
        .from(accounts[0].address())
        .value(U256::ONE)
        .to(Address::random());
    let second = TransactionRequest::default()
        .from(accounts[1].address())
        .value(U256::from(2))
        .to(Address::random());

    let first = provider.send_transaction(WithOtherFields::new(first)).await.unwrap();
    let second = provider.send_transaction(WithOtherFields::new(second)).await.unwrap();

    api.mine_one().await.unwrap();
    let first_receipt = first.get_receipt().await.unwrap();
    let second_receipt = second.get_receipt().await.unwrap();
    assert_eq!(first_receipt.block_number, Some(1));
    assert_eq!(second_receipt.block_number, Some(1));

    let block = provider.get_block(BlockId::number(1)).await.unwrap().unwrap();
    let raw_by_number: Vec<Bytes> =
        provider.client().request("debug_getRawReceipts", (BlockId::number(1),)).await.unwrap();
    let raw_by_hash: Vec<Bytes> = provider
        .client()
        .request("debug_getRawReceipts", (BlockId::hash(block.header.hash),))
        .await
        .unwrap();
    let missing: Result<Vec<Bytes>, _> =
        provider.client().request("debug_getRawReceipts", (BlockId::number(999),)).await;

    assert_eq!(raw_by_number, raw_by_hash);
    assert_eq!(raw_by_number.len(), 2);
    assert!(missing.is_err());

    let mut first_raw = raw_by_number[0].as_ref();
    let first_decoded = FoundryReceiptEnvelope::decode_2718(&mut first_raw).unwrap();
    let mut second_raw = raw_by_number[1].as_ref();
    let second_decoded = FoundryReceiptEnvelope::decode_2718(&mut second_raw).unwrap();

    assert!(first_decoded.status());
    assert!(second_decoded.status());
    assert_eq!(first_decoded.cumulative_gas_used(), 21_000);
    assert_eq!(second_decoded.cumulative_gas_used(), 42_000);

    // Loaded state can contain transaction metadata that is inconsistent with the block body.
    // Receipt lookup must continue to use transaction hashes in block-body order.
    let mut state = api.serialized_state(false).await.unwrap();
    state.transactions.reverse();
    for transaction in &mut state.transactions {
        transaction.info.transaction_index = 99;
        transaction.block_hash = B256::repeat_byte(0xff);
        transaction.block_number = 999;
    }
    let (loaded_api, _loaded_handle) =
        spawn(NodeConfig::test().with_init_state(Some(state.clone()))).await;
    let loaded_raw = loaded_api.raw_receipts(BlockId::number(1)).await.unwrap();
    assert_eq!(loaded_raw, raw_by_number);

    // A block with any missing stored transaction must not return a partial receipt list.
    state.transactions.pop();
    let (incomplete_api, _incomplete_handle) =
        spawn(NodeConfig::test().with_init_state(Some(state))).await;
    assert!(incomplete_api.raw_receipts(BlockId::number(1)).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn can_get_raw_transactions() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    api.anvil_set_auto_mine(false).await.unwrap();

    let provider = handle.http_provider();
    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let first = TransactionRequest::default()
        .from(accounts[0].address())
        .value(U256::ONE)
        .to(Address::random());
    let second = TransactionRequest::default()
        .from(accounts[1].address())
        .value(U256::from(2))
        .to(Address::random());

    let first = provider.send_transaction(WithOtherFields::new(first)).await.unwrap();
    let second = provider.send_transaction(WithOtherFields::new(second)).await.unwrap();
    let first_hash = *first.tx_hash();
    let second_hash = *second.tx_hash();

    api.mine_one().await.unwrap();
    let first_receipt = first.get_receipt().await.unwrap();
    let second_receipt = second.get_receipt().await.unwrap();
    assert_eq!(first_receipt.block_number, Some(1));
    assert_eq!(second_receipt.block_number, Some(1));

    let block = provider.get_block(BlockId::number(1)).await.unwrap().unwrap();
    let raw_by_number: Vec<Bytes> =
        provider.client().request("debug_getRawTransactions", (BlockId::number(1),)).await.unwrap();
    let raw_by_hash: Vec<Bytes> = provider
        .client()
        .request("debug_getRawTransactions", (BlockId::hash(block.header.hash),))
        .await
        .unwrap();
    let missing: Vec<Bytes> = provider
        .client()
        .request("debug_getRawTransactions", (BlockId::number(999),))
        .await
        .unwrap();

    assert_eq!(raw_by_number, raw_by_hash);
    assert_eq!(raw_by_number.len(), 2);
    assert!(missing.is_empty());

    let first_raw = api.raw_transaction(first_hash).await.unwrap().unwrap();
    let second_raw = api.raw_transaction(second_hash).await.unwrap().unwrap();
    assert!(raw_by_number.contains(&first_raw));
    assert!(raw_by_number.contains(&second_raw));
}

#[tokio::test(flavor = "multi_thread")]
async fn can_get_raw_header() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let from = handle.dev_wallets().next().unwrap().address();
    let tx = TransactionRequest::default().from(from).value(U256::ONE).to(Address::random());
    provider.send_transaction(WithOtherFields::new(tx)).await.unwrap().get_receipt().await.unwrap();

    let block = provider.get_block(BlockId::number(1)).await.unwrap().unwrap();
    let raw_by_number: Bytes =
        provider.client().request("debug_getRawHeader", (BlockId::number(1),)).await.unwrap();
    let raw_by_hash: Bytes = provider
        .client()
        .request("debug_getRawHeader", (BlockId::hash(block.header.hash),))
        .await
        .unwrap();

    assert_eq!(raw_by_number, raw_by_hash);
    assert!(!raw_by_number.is_empty());

    let decoded = Header::decode(&mut raw_by_number.as_ref()).unwrap();
    assert_eq!(decoded.number, 1);
    assert_eq!(decoded.hash_slow(), block.header.hash);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_get_raw_block() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let from = handle.dev_wallets().next().unwrap().address();
    let tx = TransactionRequest::default().from(from).value(U256::ONE).to(Address::random());
    provider.send_transaction(WithOtherFields::new(tx)).await.unwrap().get_receipt().await.unwrap();

    let block = provider.get_block(BlockId::number(1)).await.unwrap().unwrap();
    let raw_by_number: Bytes =
        provider.client().request("debug_getRawBlock", (BlockId::number(1),)).await.unwrap();
    let raw_by_hash: Bytes = provider
        .client()
        .request("debug_getRawBlock", (BlockId::hash(block.header.hash),))
        .await
        .unwrap();

    assert_eq!(raw_by_number, raw_by_hash);
    assert!(!raw_by_number.is_empty());

    let decoded: Block = Block::decode(&mut raw_by_number.as_ref()).unwrap();
    assert_eq!(decoded.header.hash_slow(), block.header.hash);
    assert_eq!(decoded.header.number, 1);
    assert_eq!(decoded.body.transactions.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_first_nonce_is_zero() {
    let (api, handle) = spawn(NodeConfig::test()).await;

    api.anvil_set_auto_mine(false).await.unwrap();

    let provider = handle.http_provider();
    let from = handle.dev_wallets().next().unwrap().address();

    let nonce = provider.get_transaction_count(from).block_id(BlockId::pending()).await.unwrap();

    assert_eq!(nonce, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn can_handle_different_sender_nonce_calculation() {
    let (api, handle) = spawn(NodeConfig::test()).await;

    api.anvil_set_auto_mine(false).await.unwrap();

    let provider = handle.http_provider();
    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let from_first = accounts[0].address();
    let from_second = accounts[1].address();

    let tx_count = 10u64;

    // send a bunch of tx to the mempool and check nonce is returned correctly
    for idx in 1..=tx_count {
        let tx_from_first = TransactionRequest::default()
            .from(from_first)
            .value(U256::from(1337u64))
            .to(Address::random());
        let tx_from_first = WithOtherFields::new(tx_from_first);
        let _tx = provider.send_transaction(tx_from_first).await.unwrap();
        let nonce_from_first =
            provider.get_transaction_count(from_first).block_id(BlockId::pending()).await.unwrap();
        assert_eq!(nonce_from_first, idx);

        let tx_from_second = TransactionRequest::default()
            .from(from_second)
            .value(U256::from(1337u64))
            .to(Address::random());
        let tx_from_second = WithOtherFields::new(tx_from_second);
        let _tx = provider.send_transaction(tx_from_second).await.unwrap();
        let nonce_from_second =
            provider.get_transaction_count(from_second).block_id(BlockId::pending()).await.unwrap();
        assert_eq!(nonce_from_second, idx);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn includes_pending_tx_for_transaction_count() {
    let (api, handle) = spawn(NodeConfig::test()).await;

    api.anvil_set_auto_mine(false).await.unwrap();

    let provider = handle.http_provider();
    let from = handle.dev_wallets().next().unwrap().address();

    let tx_count = 10u64;

    // send a bunch of tx to the mempool and check nonce is returned correctly
    for idx in 1..=tx_count {
        let tx =
            TransactionRequest::default().from(from).value(U256::from(1337)).to(Address::random());
        let tx = WithOtherFields::new(tx);
        let _tx = provider.send_transaction(tx).await.unwrap();
        let nonce =
            provider.get_transaction_count(from).block_id(BlockId::pending()).await.unwrap();
        assert_eq!(nonce, idx);
    }

    api.mine_one().await.unwrap();
    let nonce = provider.get_transaction_count(from).block_id(BlockId::pending()).await.unwrap();
    assert_eq!(nonce, tx_count);
}

// A pooled transaction that cannot pay the next block's base fee is omitted from the pending
// block, so the pending nonce must stay at the on-chain nonce. Counting it would make
// `eth_sendTransaction` skip that nonce and queue the replacement behind a transaction that
// cannot be mined.
#[tokio::test(flavor = "multi_thread")]
async fn pending_nonce_ignores_transactions_waiting_on_base_fee() {
    let gwei = 1_000_000_000u128;
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    api.anvil_set_auto_mine(false).await.unwrap();

    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let from = accounts[0].address();
    let to = accounts[1].address();
    let on_chain = provider.get_transaction_count(from).await.unwrap();

    let waiting = TransactionRequest::default()
        .from(from)
        .to(to)
        .nonce(on_chain)
        .max_fee_per_gas(2 * gwei)
        .max_priority_fee_per_gas(gwei);
    let _waiting = provider.send_transaction(WithOtherFields::new(waiting)).await.unwrap();
    assert_eq!(
        provider.get_transaction_count(from).block_id(BlockId::pending()).await.unwrap(),
        on_chain + 1
    );

    api.anvil_set_next_block_base_fee_per_gas(U256::from(40 * gwei)).await.unwrap();

    let pending_block = provider.get_block(BlockId::pending()).await.unwrap().unwrap();
    assert!(pending_block.transactions.is_empty());
    assert_eq!(provider.get_transaction_count(from).await.unwrap(), on_chain);
    assert_eq!(
        provider.get_transaction_count(from).block_id(BlockId::pending()).await.unwrap(),
        on_chain
    );

    let follow_up = TransactionRequest::default()
        .from(from)
        .to(to)
        .max_fee_per_gas(100 * gwei)
        .max_priority_fee_per_gas(gwei);
    let pending = provider.send_transaction(WithOtherFields::new(follow_up)).await.unwrap();
    let sent = provider.get_transaction_by_hash(*pending.tx_hash()).await.unwrap().unwrap();
    assert_eq!(sent.nonce(), on_chain);
}

// <https://github.com/foundry-rs/foundry/issues/17354>
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_unlocked_transactions_assign_unique_pending_nonces() {
    assert_concurrent_unlocked_transactions(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_unlocked_transactions_assign_unique_nonces_with_automining() {
    assert_concurrent_unlocked_transactions(true).await;
}

async fn assert_concurrent_unlocked_transactions(automine: bool) {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let from = handle.dev_wallets().next().unwrap().address();
    let to = Address::random();

    // Start from a mined nonce to exercise both chain state and the pending pool.
    let initial = WithOtherFields::new(TransactionRequest::default().from(from).to(to));
    provider.send_transaction(initial).await.unwrap().get_receipt().await.unwrap();
    api.anvil_set_auto_mine(automine).await.unwrap();

    let tx_count = 32u64;
    let requests = (1..=tx_count).map(|value| {
        let request = TransactionRequest::default().from(from).to(to).value(U256::from(value));
        // Send raw RPC requests so client nonce fillers cannot hide server-side races.
        provider.raw_request::<_, TxHash>("eth_sendTransaction".into(), (request,))
    });
    let hashes = timeout(Duration::from_secs(30), join_all(requests)).await.unwrap();
    let hashes = hashes.into_iter().collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(hashes.iter().copied().collect::<B256HashSet>().len(), tx_count as usize);

    let mut nonces = Vec::new();
    for hash in &hashes {
        let tx = provider.get_transaction_by_hash(*hash).await.unwrap().unwrap();
        assert_eq!(tx.from(), from);
        nonces.push(tx.nonce());
    }
    nonces.sort_unstable();
    assert_eq!(nonces, (1..=tx_count).collect::<Vec<_>>());

    if !automine {
        assert_eq!(provider.get_transaction_count(from).await.unwrap(), 1);
        assert_eq!(
            provider.get_transaction_count(from).block_id(BlockId::pending()).await.unwrap(),
            tx_count + 1
        );
        api.mine_one().await.unwrap();
    }

    for hash in hashes {
        let receipt = PendingTransactionBuilder::new(provider.root().clone(), hash)
            .with_timeout(Some(Duration::from_secs(30)))
            .get_receipt()
            .await
            .unwrap();
        assert!(receipt.status());
    }
    assert_eq!(provider.get_transaction_count(from).await.unwrap(), tx_count + 1);
    assert_eq!(provider.get_balance(to).await.unwrap(), U256::from(tx_count * (tx_count + 1) / 2));
}

#[tokio::test(flavor = "multi_thread")]
async fn can_get_historic_info() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let from = accounts[0].address();
    let to = accounts[1].address();

    let amount = handle.genesis_balance().checked_div(U256::from(2u64)).unwrap();
    let tx = TransactionRequest::default().to(to).value(amount).from(from);
    let tx = WithOtherFields::new(tx);
    let tx = provider.send_transaction(tx).await.unwrap();
    let _ = tx.get_receipt().await.unwrap();

    let nonce_pre = provider.get_transaction_count(from).number(0).await.unwrap();

    let nonce_post = provider.get_transaction_count(from).await.unwrap();

    assert!(nonce_pre < nonce_post);

    let balance_pre = provider.get_balance(from).number(0).await.unwrap();

    let balance_post = provider.get_balance(from).await.unwrap();

    assert!(balance_post < balance_pre);

    let to_balance = provider.get_balance(to).await.unwrap();
    assert_eq!(balance_pre.saturating_add(amount), to_balance);
}

// <https://github.com/eth-brownie/brownie/issues/1549>
#[tokio::test(flavor = "multi_thread")]
async fn test_tx_receipt() {
    let (_api, handle) = spawn(NodeConfig::test()).await;

    let wallet = handle.dev_wallets().next().unwrap();
    let provider = handle.http_provider();

    let tx = TransactionRequest::default().to(Address::random()).value(U256::from(1337));

    let tx = WithOtherFields::new(tx);
    let tx = provider.send_transaction(tx).await.unwrap().get_receipt().await.unwrap();
    assert!(tx.to.is_some());

    let greeter_deploy = Greeter::deploy_builder(provider.clone(), "Hello World!".to_string());
    let greeter_calldata = greeter_deploy.calldata();

    let tx = TransactionRequest::default()
        .from(wallet.address())
        .with_input(greeter_calldata.to_owned());

    let tx = WithOtherFields::new(tx);
    let tx = provider.send_transaction(tx).await.unwrap().get_receipt().await.unwrap();

    // `to` field is none if it's a contract creation transaction: https://ethereum.org/en/developers/docs/apis/json-rpc/#eth_gettransactionreceipt
    assert!(tx.to.is_none());
    assert!(tx.contract_address.is_some());
}

// <https://github.com/foundry-rs/foundry/issues/12837>
#[tokio::test(flavor = "multi_thread")]
async fn test_reverted_contract_creation_has_contract_address() {
    let (_api, handle) = spawn(NodeConfig::test()).await;

    let provider = handle.http_provider();
    let wallet = handle.dev_wallets().next().unwrap();

    // Init code that immediately reverts: PUSH1 0x00 PUSH1 0x00 REVERT (0x60006000fd)
    let reverting_init_code = hex!("60006000fd");

    let tx = TransactionRequest::default()
        .from(wallet.address())
        .with_input(reverting_init_code.to_vec());

    let tx = WithOtherFields::new(tx);
    let receipt = provider.send_transaction(tx).await.unwrap().get_receipt().await.unwrap();

    // Transaction should have reverted
    assert!(!receipt.status());

    // `to` field should be none (contract creation)
    assert!(receipt.to.is_none());

    // `contractAddress` should still be set even though the transaction reverted
    // This matches geth's behavior: https://github.com/ethereum/go-ethereum/issues/27937
    assert!(
        receipt.contract_address.is_some(),
        "contractAddress should be set for reverted contract creation"
    );

    // Verify the computed address is correct (sender.create(nonce))
    let expected_addr = wallet.address().create(0);
    assert_eq!(receipt.contract_address, Some(expected_addr));
}

#[tokio::test(flavor = "multi_thread")]
async fn can_stream_pending_transactions() {
    let (_api, handle) =
        spawn(NodeConfig::test().with_blocktime(Some(Duration::from_secs(2)))).await;
    let num_txs = 5;

    let provider = handle.http_provider();
    let ws_provider = connect_pubsub(&handle.ws_endpoint()).await;

    let accounts = provider.get_accounts().await.unwrap();
    let tx =
        TransactionRequest::default().from(accounts[0]).to(accounts[0]).value(U256::from(1e18));

    let mut sending = futures::future::join_all(
        std::iter::repeat_n(tx.clone(), num_txs)
            .enumerate()
            .map(|(nonce, tx)| tx.nonce(nonce as u64))
            .map(|tx| async {
                let tx = WithOtherFields::new(tx);
                provider.send_transaction(tx).await.unwrap().get_receipt().await.unwrap()
            }),
    )
    .fuse();

    let mut watch_tx_stream = provider
        .watch_pending_transactions()
        .await
        .unwrap()
        .into_stream()
        .flat_map(futures::stream::iter)
        .take(num_txs)
        .fuse();

    let mut sub_tx_stream = ws_provider
        .subscribe_pending_transactions()
        .await
        .unwrap()
        .into_stream()
        .take(num_txs)
        .fuse();

    let mut sent = None;
    let mut watch_received = Vec::with_capacity(num_txs);
    let mut sub_received = Vec::with_capacity(num_txs);

    loop {
        futures::select! {
            txs = sending => {
                sent = Some(txs)
            },
            tx = watch_tx_stream.next() => {
                if let Some(tx) = tx {
                    watch_received.push(tx);
                }
            },
            tx = sub_tx_stream.next() => {
                if let Some(tx) = tx {
                    sub_received.push(tx);
                }
            },
            complete => unreachable!(),
        };

        if watch_received.len() == num_txs
            && sub_received.len() == num_txs
            && let Some(sent) = &sent
        {
            assert_eq!(sent.len(), watch_received.len());
            let sent_txs = sent.iter().map(|tx| tx.transaction_hash).collect::<B256HashSet>();
            assert_eq!(sent_txs, watch_received.iter().copied().collect());
            assert_eq!(sent_txs, sub_received.iter().copied().collect());
            break;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_tx_access_list() {
    /// returns a String representation of the AccessList, with sorted
    /// keys (address) and storage slots
    fn access_list_to_sorted_string(a: AccessList) -> String {
        let mut a = a.0;
        a.sort_by_key(|v| v.address);

        let a = a
            .iter_mut()
            .map(|v| {
                v.storage_keys.sort();
                (v.address, std::mem::take(&mut v.storage_keys))
            })
            .collect::<Vec<_>>();

        format!("{a:?}")
    }

    /// asserts that the two access lists are equal, by comparing their sorted
    /// string representation
    fn assert_access_list_eq(a: AccessList, b: AccessList) {
        assert_eq!(access_list_to_sorted_string(a), access_list_to_sorted_string(b))
    }

    // We want to test a couple of things:
    //     - When calling a contract with no storage read/write, it shouldn't be in the AL
    //     - When a contract calls a contract, the latter one should be in the AL
    //     - No precompiles should be in the AL
    //     - The sender shouldn't be in the AL
    let (_api, handle) = spawn(NodeConfig::test()).await;

    let provider = handle.http_provider();

    let sender = Address::random();
    let other_acc = Address::random();
    let multicall = Multicall::deploy(provider.clone()).await.unwrap();
    let simple_storage = SimpleStorage::deploy(provider.clone(), "foo".to_string()).await.unwrap();

    // Mirrors execution-apis `create-al-contract.io`:
    // https://github.com/ethereum/execution-apis/blob/8d6b784cc57047ef10e4044ec2efc1c60950dd7f/tests/eth_createAccessList/create-al-contract.io
    // when calling `setValue` on SimpleStorage, both the `lastSender` and `_value` storages are
    // modified The `_value` is a `string`, so the storage slots here (small string) are `0x1`
    // and `keccak(0x1)`
    let set_value = simple_storage.setValue("bar".to_string());
    let set_value_calldata = set_value.calldata();
    let set_value_tx = TransactionRequest::default()
        .from(sender)
        .to(*simple_storage.address())
        .with_input(set_value_calldata.to_owned());
    let set_value_tx = WithOtherFields::new(set_value_tx);
    let access_list = provider.create_access_list(&set_value_tx).await.unwrap();
    assert_access_list_eq(
        access_list.access_list,
        AccessList::from(vec![AccessListItem {
            address: *simple_storage.address(),
            storage_keys: vec![
                FixedBytes::ZERO,
                FixedBytes::with_last_byte(1),
                b256!("0xb10e2d527612073b26eecdfd717e6a320cf44b4afac2b0732d9fcbe2b7fa0cf6"),
            ],
        }]),
    );

    // With a subcall that fetches the balances of an account (`other_acc`), only the address
    // of this account should be in the Access List
    let call_tx = multicall.getEthBalance(other_acc);
    let call_tx_data = call_tx.calldata();
    let call_tx = TransactionRequest::default()
        .from(sender)
        .to(*multicall.address())
        .with_input(call_tx_data.to_owned());
    let call_tx = WithOtherFields::new(call_tx);
    let access_list = provider.create_access_list(&call_tx).await.unwrap();
    assert_access_list_eq(
        access_list.access_list,
        AccessList::from(vec![AccessListItem { address: other_acc, storage_keys: vec![] }]),
    );

    // With a subcall to another contract, the AccessList should be the same as when calling the
    // subcontract directly (given that the proxy contract doesn't read/write any state)
    let subcall_tx = multicall.aggregate(vec![Multicall::Call {
        target: *simple_storage.address(),
        callData: set_value_calldata.to_owned(),
    }]);

    let subcall_tx_calldata = subcall_tx.calldata();

    let subcall_tx = TransactionRequest::default()
        .from(sender)
        .to(*multicall.address())
        .with_input(subcall_tx_calldata.to_owned());
    let subcall_tx = WithOtherFields::new(subcall_tx);
    let access_list = provider.create_access_list(&subcall_tx).await.unwrap();
    assert_access_list_eq(
        access_list.access_list,
        AccessList::from(vec![AccessListItem {
            address: *simple_storage.address(),
            storage_keys: vec![
                FixedBytes::ZERO,
                FixedBytes::with_last_byte(1),
                b256!("0xb10e2d527612073b26eecdfd717e6a320cf44b4afac2b0732d9fcbe2b7fa0cf6"),
            ],
        }]),
    );

    // Mirrors execution-apis `create-al-abi-revert.io`:
    // https://github.com/ethereum/execution-apis/blob/8d6b784cc57047ef10e4044ec2efc1c60950dd7f/tests/eth_createAccessList/create-al-abi-revert.io
    // eth_createAccessList should return a successful RPC result for reverted execution,
    // preserving the generated access list and reporting the revert in the result object.
    //
    // Runtime:
    //   60 00      PUSH1 0x00       ; calldata offset
    //   35         CALLDATALOAD     ; read the 32-byte storage slot from calldata
    //   54         SLOAD            ; access that slot so it appears in the access list
    //   60 00      PUSH1 0x00       ; revert data offset
    //   60 00      PUSH1 0x00       ; revert data length
    //   fd         REVERT           ; fail after the storage read
    let reverter_initcode = bytes!("6009600c60003960096000f36000355460006000fd");
    let funded_sender = handle.dev_accounts().next().unwrap();
    let deploy_reverter_tx =
        TransactionRequest::default().from(funded_sender).with_deploy_code(reverter_initcode);
    let reverter_receipt = provider
        .send_transaction(WithOtherFields::new(deploy_reverter_tx))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    let reverter = reverter_receipt.contract_address.unwrap();

    let slot = b256!("0x00000000000000000000000000000000000000000000000000000000000042ff");
    let reverter_call_tx = TransactionRequest::default()
        .from(funded_sender)
        .to(reverter)
        .input(Bytes::from(slot).into());
    let reverter_call_tx = WithOtherFields::new(reverter_call_tx);
    let access_list = provider.create_access_list(&reverter_call_tx).await.unwrap();

    assert_eq!(access_list.error.as_deref(), Some("execution reverted"));
    assert!(access_list.gas_used > U256::ZERO);
    assert_access_list_eq(
        access_list.access_list,
        AccessList::from(vec![AccessListItem { address: reverter, storage_keys: vec![slot] }]),
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn access_list_converges_when_gas_changes_the_storage_slot() {
    let (api, handle) =
        spawn(NodeConfig::test().with_hardfork(Some(EthereumHardfork::Cancun.into()))).await;
    let provider = handle.http_provider();
    let target = Address::random();
    // Read slot 0 above 77,000 remaining gas, slot 1 above 73,800, and slot 2 otherwise.
    // Each replay reads only one slot, so the earlier slots must survive subsequent passes.
    api.anvil_set_code(
        target,
        bytes!("5a8062012cc89011601d57620120489011601857600254005b600154005b60005400"),
    )
    .await
    .unwrap();
    let mut tx = WithOtherFields::new(
        TransactionRequest::default()
            .from(handle.dev_accounts().next().unwrap())
            .to(target)
            .gas_limit(100_000),
    );

    let result = provider.create_access_list(&tx).await.unwrap();
    assert_eq!(result.error, None);
    assert_eq!(
        result.access_list,
        AccessList(vec![AccessListItem {
            address: target,
            storage_keys: vec![B256::ZERO, B256::with_last_byte(1), B256::with_last_byte(2)],
        }])
    );
    tx.access_list = Some(result.access_list);
    let receipt = provider.send_transaction(tx).await.unwrap().get_receipt().await.unwrap();
    assert!(receipt.status());
    assert_eq!(result.gas_used, U256::from(receipt.gas_used()));
}

#[tokio::test(flavor = "multi_thread")]
async fn can_create_access_list_with_state_override() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let sender = Address::random();
    let target = Address::random();
    let tx = TransactionRequest::default().from(sender).to(target);
    let tx = WithOtherFields::new(tx);

    // PUSH1 0; SLOAD; STOP.
    let code = bytes!("60005400");
    let state_override = StateOverridesBuilder::default()
        .append(target, AccountOverride::default().with_code(code.to_vec()))
        .build();

    let access_list: AccessListResult = provider
        .client()
        .request("eth_createAccessList", (tx, None::<BlockId>, state_override))
        .await
        .unwrap();

    assert_eq!(access_list.access_list.0.len(), 1);
    let item = access_list.access_list.0.first().unwrap();
    assert_eq!(item.address, target);
    assert_eq!(item.storage_keys, vec![FixedBytes::ZERO]);
}

// ensures that the gas estimate is running on pending block by default
#[tokio::test(flavor = "multi_thread")]
async fn estimates_gas_on_pending_by_default() {
    let (api, handle) = spawn(NodeConfig::test()).await;

    // disable auto mine
    api.anvil_set_auto_mine(false).await.unwrap();

    let provider = handle.http_provider();

    let wallet = handle.dev_wallets().next().unwrap();
    let sender = wallet.address();
    let recipient = Address::random();

    let tx = TransactionRequest::default().from(sender).to(recipient).value(U256::from(1e18));
    let tx = WithOtherFields::new(tx);

    let _pending = provider.send_transaction(tx).await.unwrap();

    let tx = TransactionRequest::default()
        .from(recipient)
        .to(sender)
        .value(U256::from(1e10))
        .input(Bytes::from(vec![0x42]).into());
    api.estimate_gas(WithOtherFields::new(tx), None, EvmOverrides::default()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn test_estimate_gas() {
    let (api, handle) = spawn(NodeConfig::test()).await;

    let wallet = handle.dev_wallets().next().unwrap();
    let sender = wallet.address();
    let recipient = Address::random();

    let tx = TransactionRequest::default()
        .from(recipient)
        .to(sender)
        .value(U256::from(1e10))
        .input(Bytes::from(vec![0x42]).into());
    // Expect the gas estimation to fail due to insufficient funds.
    let error_result =
        api.estimate_gas(WithOtherFields::new(tx.clone()), None, EvmOverrides::default()).await;

    assert!(error_result.is_err(), "Expected an error due to insufficient funds");
    let error_message = error_result.unwrap_err().to_string();
    assert!(
        error_message.contains("Insufficient funds for gas * price + value"),
        "Error message did not match expected: {error_message}"
    );

    // Setup state override to simulate sufficient funds for the recipient.
    let addr = recipient;
    let account_override =
        AccountOverride { balance: Some(alloy_primitives::U256::from(1e18)), ..Default::default() };
    let mut state_override = StateOverride::default();
    state_override.insert(addr, account_override);

    // Estimate gas with state override implying sufficient funds.
    let gas_estimate = api
        .estimate_gas(WithOtherFields::new(tx), None, EvmOverrides::new(Some(state_override), None))
        .await
        .expect("Failed to estimate gas with state override");

    // Assert the gas estimate meets the expected minimum.
    assert!(gas_estimate >= U256::from(21000), "Gas estimate is lower than expected minimum");
}

#[tokio::test(flavor = "multi_thread")]
async fn test_block_override() {
    let (api, handle) = spawn(NodeConfig::test()).await;

    let wallet = handle.dev_wallets().next().unwrap();
    let sender = wallet.address();
    let recipient = Address::random();

    let tx =
        TransactionRequest::default().from(sender).to(recipient).input(bytes!("42cbb15c").into());

    //     function getBlockNumber() external view returns (uint256) {
    //         return block.number;
    //     }
    let code = hex!(
        "6080604052348015600e575f5ffd5b50600436106026575f3560e01c806342cbb15c14602a575b5f5ffd5b60306044565b604051603b91906061565b60405180910390f35b5f43905090565b5f819050919050565b605b81604b565b82525050565b5f60208201905060725f8301846054565b9291505056fea26469706673582212207741266d8151c5e7d1a96fc1697f8fc94e60e730b3f2861d398339c74a2180d464736f6c634300081e0033"
    );

    let account_override =
        AccountOverride { balance: Some(U256::from(1e18)), ..Default::default() };
    let state_override = StateOverridesBuilder::default()
        .append(sender, account_override)
        .append(recipient, AccountOverride::default().with_code(code.to_vec()))
        .build();

    let block_override = BlockOverrides { number: Some(U256::from(99)), ..Default::default() };

    let output = api
        .call(
            WithOtherFields::new(tx),
            None,
            EvmOverrides::new(Some(state_override), Some(Box::new(block_override))),
        )
        .await
        .expect("Failed to estimate gas with state override");

    assert_eq!(output, U256::from(99).abi_encode());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_reject_gas_too_low() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let account = handle.dev_accounts().next().unwrap();

    let gas = 21_000u64 - 1;
    let tx = TransactionRequest::default()
        .to(Address::random())
        .value(U256::from(1337u64))
        .from(account)
        .with_gas_limit(gas);
    let tx = WithOtherFields::new(tx);

    let resp = provider.send_transaction(tx).await;

    let err = resp.unwrap_err().to_string();
    assert!(err.contains("intrinsic gas too low"));
}

// <https://github.com/foundry-rs/foundry/issues/3783>
#[tokio::test(flavor = "multi_thread")]
async fn can_call_with_high_gas_limit() {
    let (_api, handle) = spawn(NodeConfig::test().with_gas_limit(Some(100_000_000))).await;
    let provider = handle.http_provider();

    let greeter_contract = Greeter::deploy(provider, "Hello World!".to_string()).await.unwrap();

    let greeting = greeter_contract.greet().gas(60_000_000).call().await.unwrap();
    assert_eq!("Hello World!", greeting);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_reject_eip1559_pre_london() {
    let (api, handle) =
        spawn(NodeConfig::test().with_hardfork(Some(EthereumHardfork::Berlin.into()))).await;
    let provider = handle.http_provider();

    let gas_limit = api.gas_limit().to::<u64>();
    let gas_price = api.gas_price();

    let unsupported_call_builder =
        Greeter::deploy_builder(provider.clone(), "Hello World!".to_string());
    let unsupported_calldata = unsupported_call_builder.calldata();

    let unsup_tx = TransactionRequest::default()
        .from(handle.dev_accounts().next().unwrap())
        .with_input(unsupported_calldata.to_owned())
        .with_gas_limit(gas_limit)
        .with_max_fee_per_gas(gas_price)
        .with_max_priority_fee_per_gas(gas_price);

    let unsup_tx = WithOtherFields::new(unsup_tx);

    let unsupported = provider.send_transaction(unsup_tx).await.unwrap_err().to_string();
    assert!(unsupported.contains("not supported by the current hardfork"), "{unsupported}");

    let greeter_contract_addr =
        Greeter::deploy_builder(provider.clone(), "Hello World!".to_string())
            .gas(gas_limit)
            .gas_price(gas_price)
            .deploy()
            .await
            .unwrap();

    let greeter_contract = Greeter::new(greeter_contract_addr, provider);

    let greeting = greeter_contract.greet().call().await.unwrap();
    assert_eq!("Hello World!", greeting);
}

// Pre-London chains fill a legacy gas price into requests without fees.
#[tokio::test(flavor = "multi_thread")]
async fn test_fill_legacy_fees_pre_london() {
    let (api, handle) =
        spawn(NodeConfig::test().with_hardfork(Some(EthereumHardfork::Berlin.into()))).await;
    let provider = handle.http_provider();
    let mut accounts = handle.dev_accounts();
    let tx = TransactionRequest::default()
        .from(accounts.next().unwrap())
        .to(accounts.next().unwrap())
        .value(U256::from(1));
    let tx = WithOtherFields::new(tx);

    let signed = hex::decode(api.sign_transaction(tx.clone()).await.unwrap()).unwrap();
    let signed = TxEnvelope::decode_2718(&mut signed.as_slice()).unwrap();
    assert!(signed.is_legacy());
    assert_eq!(signed.gas_price(), Some(api.gas_price()));

    // A request with an access list becomes an EIP-2930 transaction.
    let mut access_list_tx = tx.clone();
    access_list_tx.access_list = Some(Default::default());
    let signed = hex::decode(api.sign_transaction(access_list_tx).await.unwrap()).unwrap();
    let signed = TxEnvelope::decode_2718(&mut signed.as_slice()).unwrap();
    assert!(signed.is_eip2930());
    assert_eq!(signed.gas_price(), Some(api.gas_price()));

    let receipt = provider.send_transaction(tx).await.unwrap().get_receipt().await.unwrap();
    assert!(receipt.status());
    let mined = provider.get_transaction_by_hash(receipt.transaction_hash).await.unwrap().unwrap();
    assert!(mined.inner.inner.is_legacy());
    assert_eq!(Transaction::gas_price(&mined), Some(api.gas_price()));
}

// https://github.com/foundry-rs/foundry/issues/6931
#[tokio::test(flavor = "multi_thread")]
async fn can_mine_multiple_in_block() {
    let (api, _handle) = spawn(NodeConfig::test()).await;

    // disable auto mine
    api.anvil_set_auto_mine(false).await.unwrap();

    let tx = TransactionRequest {
        from: Some(address!("0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266")),
        ..Default::default()
    };

    // broadcast it via the eth_sendTransaction API
    let first = api.send_transaction(WithOtherFields::new(tx.clone())).await.unwrap();
    let second = api.send_transaction(WithOtherFields::new(tx.clone())).await.unwrap();

    api.anvil_mine(Some(U256::ONE), Some(U256::ZERO)).await.unwrap();

    let block = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();

    let txs = block.transactions.hashes().collect::<Vec<_>>();
    assert_eq!(txs, vec![first, second]);
}

// ensures that the gas estimate is running on pending block by default
#[tokio::test(flavor = "multi_thread")]
async fn can_estimate_gas_prague() {
    let (api, _handle) =
        spawn(NodeConfig::test().with_hardfork(Some(EthereumHardfork::Prague.into()))).await;

    // {"data":"0xcafebabe","from":"0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266","to":"
    // 0x70997970c51812dc3a010c7d01b50e0d17dc79c8"}
    let req = TransactionRequest::default()
        .with_input(hex!("0xcafebabe"))
        .with_from(address!("0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266"))
        .with_to(address!("0x70997970c51812dc3a010c7d01b50e0d17dc79c8"));
    api.estimate_gas(WithOtherFields::new(req), None, EvmOverrides::default()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn can_send_tx_osaka_valid_with_limit_enabled() {
    let (_api, handle) = spawn(
        NodeConfig::test()
            .enable_tx_gas_limit(true)
            .with_hardfork(Some(EthereumHardfork::Osaka.into())),
    )
    .await;
    let provider = handle.http_provider();
    let wallet = handle.dev_wallets().next().unwrap();
    let sender = wallet.address();
    let recipient = Address::random();

    let base_tx = TransactionRequest::default().from(sender).to(recipient).value(U256::from(1e18));

    // gas limit below the cap is accepted
    let tx = base_tx.clone().gas_limit(TX_GAS_LIMIT_CAP - 1);
    let tx = WithOtherFields::new(tx);
    let pending_tx = provider.send_transaction(tx).await.unwrap();
    let tx_receipt = pending_tx.get_receipt().await.unwrap();
    assert!(tx_receipt.inner.inner.is_success());

    // gas limit at the cap is accepted
    let tx = base_tx.clone().gas_limit(TX_GAS_LIMIT_CAP);
    let tx = WithOtherFields::new(tx);
    let pending_tx = provider.send_transaction(tx).await.unwrap();
    let tx_receipt = pending_tx.get_receipt().await.unwrap();
    assert!(tx_receipt.inner.inner.is_success());

    // gas limit above the cap is rejected
    let tx = base_tx.clone().gas_limit(TX_GAS_LIMIT_CAP + 1);
    let tx = WithOtherFields::new(tx);
    let err = provider.send_transaction(tx).await.unwrap_err().to_string();
    assert!(
        err.contains("intrinsic gas too high -- tx.gas_limit > resolved tx gas limit cap"),
        "{err}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn can_send_tx_osaka_valid_with_limit_disabled() {
    let (_api, handle) =
        spawn(NodeConfig::test().with_hardfork(Some(EthereumHardfork::Osaka.into()))).await;
    let provider = handle.http_provider();
    let wallet = handle.dev_wallets().next().unwrap();
    let sender = wallet.address();
    let recipient = Address::random();

    let base_tx = TransactionRequest::default().from(sender).to(recipient).value(U256::from(1e18));

    // gas limit below the cap is accepted
    let tx = base_tx.clone().gas_limit(TX_GAS_LIMIT_CAP - 1);
    let tx = WithOtherFields::new(tx);
    let pending_tx = provider.send_transaction(tx).await.unwrap();
    let tx_receipt = pending_tx.get_receipt().await.unwrap();
    assert!(tx_receipt.inner.inner.is_success());

    // gas limit at the cap is accepted
    let tx = base_tx.clone().gas_limit(TX_GAS_LIMIT_CAP);
    let tx = WithOtherFields::new(tx);
    let pending_tx = provider.send_transaction(tx).await.unwrap();
    let tx_receipt = pending_tx.get_receipt().await.unwrap();
    assert!(tx_receipt.inner.inner.is_success());

    // gas limit above the cap is accepted when the limit is disabled
    let tx = base_tx.clone().gas_limit(TX_GAS_LIMIT_CAP + 1);
    let tx = WithOtherFields::new(tx);
    let pending_tx = provider.send_transaction(tx).await.unwrap();
    let tx_receipt = pending_tx.get_receipt().await.unwrap();
    assert!(tx_receipt.inner.inner.is_success());
}

#[tokio::test(flavor = "multi_thread")]
async fn can_get_tx_by_sender_and_nonce() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let sender = accounts[0].address();
    let recipient = accounts[1].address();

    api.anvil_set_auto_mine(false).await.unwrap();

    let mut tx_hashes = std::collections::BTreeMap::new();

    // send 4 transactions from the same sender with consecutive nonces
    for i in 0..4 {
        let tx_request = TransactionRequest::default()
            .to(recipient)
            .value(U256::from(1000 + i))
            .from(sender)
            .nonce(i as u64);

        let tx = WithOtherFields::new(tx_request);
        let pending_tx = provider.send_transaction(tx).await.unwrap();
        tx_hashes.insert(i as u64, *pending_tx.tx_hash());
    }

    // mine all transactions
    api.mine_one().await.unwrap();

    for nonce in 0..4 {
        let result: Option<alloy_network::AnyRpcTransaction> = provider
            .client()
            .request("eth_getTransactionBySenderAndNonce", (sender, U256::from(nonce)))
            .await
            .unwrap();

        assert!(result.is_some());
        let found_tx = result.unwrap();

        assert_eq!(found_tx.inner.nonce(), nonce);
        assert_eq!(found_tx.from(), sender);
        assert_eq!(found_tx.inner.to(), Some(recipient));
        assert_eq!(found_tx.inner.value(), U256::from(1000 + nonce));
        assert_eq!(found_tx.inner.tx_hash(), tx_hashes[&nonce]);
    }

    let result: Option<alloy_network::AnyRpcTransaction> = provider
        .client()
        .request("eth_getTransactionBySenderAndNonce", (sender, U256::from(999)))
        .await
        .unwrap();
    assert!(result.is_none());

    let different_sender = accounts[2].address();
    let result: Option<alloy_network::AnyRpcTransaction> = provider
        .client()
        .request("eth_getTransactionBySenderAndNonce", (different_sender, U256::ZERO))
        .await
        .unwrap();
    assert!(result.is_none());

    // send a pending transaction with explicit nonce 4
    let pending_tx_request =
        TransactionRequest::default().to(recipient).value(U256::from(5000)).from(sender).nonce(4);

    let tx = WithOtherFields::new(pending_tx_request);
    let pending_tx = provider.send_transaction(tx).await.unwrap();

    // find the pending transaction with nonce 4
    let result: Option<alloy_network::AnyRpcTransaction> = provider
        .client()
        .request("eth_getTransactionBySenderAndNonce", (sender, U256::from(4)))
        .await
        .unwrap();

    assert!(result.is_some());
    let found_tx = result.unwrap();
    assert_eq!(found_tx.inner.nonce(), 4);
    assert_eq!(found_tx.inner.tx_hash(), *pending_tx.tx_hash());

    api.mine_one().await.unwrap();

    let result: Option<alloy_network::AnyRpcTransaction> = provider
        .client()
        .request("eth_getTransactionBySenderAndNonce", (sender, U256::from(4)))
        .await
        .unwrap();

    assert!(result.is_some());
    let found_tx = result.unwrap();
    assert_eq!(found_tx.inner.nonce(), 4);
}

// Instant-mine coalescing regression tests.

/// Polls `eth_getTransactionReceipt` until a block number is available.
async fn poll_receipt_block(client: &reqwest::Client, endpoint: &str, tx_hash: &str) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let payload = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "eth_getTransactionReceipt",
            "params": [tx_hash],
        });
        let resp: serde_json::Value =
            client.post(endpoint).json(&payload).send().await.unwrap().json().await.unwrap();
        if let Some(receipt) = resp.get("result").and_then(|r| r.as_object())
            && let Some(block_hex) = receipt.get("blockNumber").and_then(|b| b.as_str())
        {
            return u64::from_str_radix(block_hex.trim_start_matches("0x"), 16).unwrap();
        }
        assert!(Instant::now() < deadline, "timed out waiting for receipt of {tx_hash}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Opt-in coalescing groups txs in one JSON-RPC batch POST into a block.
#[tokio::test(flavor = "multi_thread")]
async fn instant_mine_groups_json_rpc_batch_in_one_block() {
    let (_api, handle) =
        spawn(NodeConfig::test().with_transaction_coalescing_window(Duration::from_millis(5)))
            .await;
    let endpoint = handle.http_endpoint();
    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let from1 = accounts[1].address();
    let from2 = accounts[2].address();
    let to = accounts[0].address();

    let batch = serde_json::json!([
        {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "eth_sendTransaction",
            "params": [{"from": from1, "to": to, "value": "0x1"}]
        },
        {
            "jsonrpc": "2.0",
            "id": 2,
            "method": "eth_sendTransaction",
            "params": [{"from": from2, "to": to, "value": "0x1"}]
        }
    ]);

    let client = reqwest::Client::new();
    let resp: serde_json::Value =
        client.post(&endpoint).json(&batch).send().await.unwrap().json().await.unwrap();

    let arr = resp.as_array().expect("expected JSON-RPC batch response");
    assert_eq!(arr.len(), 2);
    let hashes: Vec<String> = arr
        .iter()
        .map(|r| r.get("result").expect("expected result").as_str().unwrap().to_owned())
        .collect();

    let mut blocks = Vec::new();
    for hash in &hashes {
        let block = poll_receipt_block(&client, &endpoint, hash).await;
        blocks.push(block);
    }

    assert_eq!(
        blocks[0], blocks[1],
        "batched eth_sendTransaction txs landed in different blocks ({blocks:?})"
    );
}

/// Opt-in coalescing groups txs from in-process parallel HTTP requests into a block.
#[tokio::test(flavor = "multi_thread")]
async fn instant_mine_groups_in_process_parallel_http_in_one_block() {
    let (_api, handle) =
        spawn(NodeConfig::test().with_transaction_coalescing_window(Duration::from_millis(5)))
            .await;
    let endpoint = handle.http_endpoint();
    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let from1 = accounts[1].address();
    let from2 = accounts[2].address();
    let to = accounts[0].address();

    let client = reqwest::Client::new();

    let send = |from: Address, id: u64| {
        let client = client.clone();
        let endpoint = endpoint.clone();
        async move {
            let payload = serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "eth_sendTransaction",
                "params": [{"from": from, "to": to, "value": "0x1"}],
            });
            let resp: serde_json::Value =
                client.post(&endpoint).json(&payload).send().await.unwrap().json().await.unwrap();
            resp.get("result").unwrap().as_str().unwrap().to_owned()
        }
    };

    let (h1, h2) = tokio::join!(send(from1, 1), send(from2, 2));

    let b1 = poll_receipt_block(&client, &endpoint, &h1).await;
    let b2 = poll_receipt_block(&client, &endpoint, &h2).await;

    assert_eq!(b1, b2, "parallel-HTTP txs landed in different blocks (b1={b1}, b2={b2})");
}

/// Sends spaced beyond the coalescing window must still mine in separate blocks.
#[tokio::test(flavor = "multi_thread")]
async fn instant_mine_does_not_group_sequential_sends_beyond_window() {
    let (_api, handle) =
        spawn(NodeConfig::test().with_transaction_coalescing_window(Duration::from_millis(5)))
            .await;
    let endpoint = handle.http_endpoint();
    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let from1 = accounts[1].address();
    let from2 = accounts[2].address();
    let to = accounts[0].address();
    let client = reqwest::Client::new();

    let send = |from: Address, id: u64| {
        let client = client.clone();
        let endpoint = endpoint.clone();
        async move {
            let payload = serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "eth_sendTransaction",
                "params": [{"from": from, "to": to, "value": "0x1"}],
            });
            let resp: serde_json::Value =
                client.post(&endpoint).json(&payload).send().await.unwrap().json().await.unwrap();
            resp.get("result").unwrap().as_str().unwrap().to_owned()
        }
    };

    let h1 = send(from1, 1).await;
    let b1 = poll_receipt_block(&client, &endpoint, &h1).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let h2 = send(from2, 2).await;
    let b2 = poll_receipt_block(&client, &endpoint, &h2).await;

    assert_ne!(b1, b2, "sequential sends with delay coalesced into the same block ({b1})");
}

/// Ready txs skipped because the block ran out of gas must be mined in follow-up blocks.
#[tokio::test(flavor = "multi_thread")]
async fn instant_mine_retries_txs_skipped_by_block_gas_limit() {
    // Room for exactly three transfers per block.
    let (api, handle) = spawn(NodeConfig::test().with_gas_limit(Some(63_000))).await;
    let provider = handle.http_provider();
    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let from = accounts[0].address();
    let to = accounts[1].address();

    api.anvil_set_auto_mine(false).await.unwrap();

    let mut pending = Vec::new();
    for nonce in 0..5 {
        let tx = TransactionRequest::default()
            .from(from)
            .to(to)
            .value(U256::ONE)
            .nonce(nonce)
            .gas_limit(21_000);
        pending.push(provider.send_transaction(WithOtherFields::new(tx)).await.unwrap());
    }

    // The new instant miner selects all five ready txs, but only three fit in the first block.
    api.anvil_set_auto_mine(true).await.unwrap();

    for tx in pending {
        timeout(Duration::from_secs(5), tx.get_receipt())
            .await
            .expect("tx skipped by the block gas limit was never mined")
            .unwrap();
    }
    assert_eq!(provider.get_transaction_count(from).await.unwrap(), 5);
    assert_eq!(api.txpool_status().await.unwrap().pending, 0);
}

/// Builds a plain value transfer with an explicit nonce and gas limit.
fn transfer(
    from: Address,
    to: Address,
    nonce: u64,
    gas_limit: u64,
) -> WithOtherFields<TransactionRequest> {
    let tx = TransactionRequest::default()
        .from(from)
        .to(to)
        .value(U256::ONE)
        .nonce(nonce)
        .gas_limit(gas_limit);
    WithOtherFields::new(tx)
}

/// Waits for every transaction to be mined and returns the block number of each receipt.
async fn mined_blocks<N: Network>(pending: Vec<PendingTransactionBuilder<N>>) -> Vec<u64> {
    let mut blocks = Vec::with_capacity(pending.len());
    for tx in pending {
        let receipt = timeout(Duration::from_secs(5), tx.get_receipt())
            .await
            .expect("ready tx left behind by a full block was never mined")
            .unwrap();
        blocks.push(receipt.block_number().unwrap());
    }
    blocks
}

/// Returns the largest number of the given transactions that were mined in the same block.
fn max_txs_per_block(blocks: &[u64]) -> usize {
    let mut blocks = blocks.to_vec();
    blocks.sort_unstable();
    blocks.chunk_by(|a, b| a == b).map(<[u64]>::len).max().unwrap_or_default()
}

/// A concurrent burst spanning several blocks must be drained by chained retries, both in auto
/// and in mixed mining mode.
#[tokio::test(flavor = "multi_thread")]
async fn instant_mine_drains_concurrent_burst_across_blocks() {
    // The mixed mode interval never fires within the test, so only the instant miner can mine.
    for config in [
        NodeConfig::test(),
        NodeConfig::test().with_mixed_mining(true, Some(Duration::from_secs(60))),
    ] {
        // Room for exactly three transfers per block.
        let (api, handle) = spawn(config.with_gas_limit(Some(63_000))).await;
        let provider = handle.http_provider();
        let accounts = handle.dev_wallets().map(|wallet| wallet.address()).collect::<Vec<_>>();
        let senders = &accounts[..3];
        let to = accounts[3];

        let mut txs = Vec::new();
        for from in senders {
            for nonce in 0..4 {
                txs.push(transfer(*from, to, nonce, 21_000));
            }
        }
        let pending = join_all(txs.into_iter().map(|tx| provider.send_transaction(tx)))
            .await
            .into_iter()
            .map(Result::unwrap)
            .collect();
        let blocks = mined_blocks(pending).await;

        assert!(max_txs_per_block(&blocks) <= 3, "block exceeded the gas limit: {blocks:?}");
        for sender_blocks in blocks.chunks(4) {
            assert!(sender_blocks.is_sorted(), "nonces mined out of order: {sender_blocks:?}");
        }
        for from in senders {
            assert_eq!(provider.get_transaction_count(*from).await.unwrap(), 4);
        }
        assert_eq!(api.txpool_status().await.unwrap().pending, 0);
    }
}

/// Successors of a tx skipped for gas must stay in the pool and be mined right after it, even
/// though they would have fit into the block that skipped their predecessor.
#[tokio::test(flavor = "multi_thread")]
async fn instant_mine_keeps_successors_of_tx_skipped_by_block_gas_limit() {
    let (api, handle) = spawn(NodeConfig::test().with_gas_limit(Some(100_000))).await;
    let provider = handle.http_provider();
    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let from = accounts[0].address();
    let to = accounts[1].address();

    api.anvil_set_auto_mine(false).await.unwrap();

    // Nonce 1 does not fit after nonce 0, its smaller successors would.
    let mut pending = Vec::new();
    for (nonce, gas_limit) in [21_000, 90_000, 21_000, 21_000].into_iter().enumerate() {
        let tx = transfer(from, to, nonce as u64, gas_limit);
        pending.push(provider.send_transaction(tx).await.unwrap());
    }

    api.anvil_set_auto_mine(true).await.unwrap();

    let blocks = mined_blocks(pending).await;
    let first = blocks[0];
    assert_eq!(blocks, [first, first + 1, first + 1, first + 1]);
    assert_eq!(api.txpool_status().await.unwrap().pending, 0);
}

/// A leftover tx that can never fit must not keep the instant miner producing blocks.
#[tokio::test(flavor = "multi_thread")]
async fn instant_mine_stops_retrying_tx_exceeding_block_gas_limit() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let accounts = handle.dev_wallets().map(|wallet| wallet.address()).collect::<Vec<_>>();
    let to = accounts[2];

    api.anvil_set_auto_mine(false).await.unwrap();
    let stuck = provider.send_transaction(transfer(accounts[0], to, 0, 100_000)).await.unwrap();
    // Lowering the limit below the pooled tx keeps it ready but impossible to include.
    api.evm_set_block_gas_limit(U256::from(50_000)).unwrap();
    api.anvil_set_auto_mine(true).await.unwrap();

    // Every block that includes another tx makes progress and leaves the stuck tx behind.
    for nonce in 0..3 {
        let tx = provider.send_transaction(transfer(accounts[1], to, nonce, 21_000)).await.unwrap();
        mined_blocks(vec![tx]).await;
    }

    let settled = timeout(Duration::from_secs(5), async {
        let mut last = provider.get_block_number().await.unwrap();
        loop {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let current = provider.get_block_number().await.unwrap();
            if current == last {
                break current;
            }
            last = current;
        }
    })
    .await
    .expect("miner keeps producing blocks for a tx that cannot fit");

    // The initial selection plus at most one retry per block that made progress.
    assert!(settled <= 7, "mined {settled} blocks for three includable txs");
    assert!(provider.get_transaction_receipt(*stuck.tx_hash()).await.unwrap().is_none());
    assert_eq!(api.txpool_status().await.unwrap().pending, 1);
}

/// Manually mining a block that leaves ready txs behind must hand them back to the instant miner.
#[tokio::test(flavor = "multi_thread")]
async fn manual_mine_resumes_instant_mining_of_leftover_txs() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let from = accounts[0].address();
    let to = accounts[1].address();

    api.anvil_set_auto_mine(false).await.unwrap();

    let mut pending = Vec::new();
    for nonce in 0..5 {
        pending.push(provider.send_transaction(transfer(from, to, nonce, 21_000)).await.unwrap());
    }

    // Nothing fits, so the new instant miner selects the txs once, makes no progress and idles.
    api.evm_set_block_gas_limit(U256::from(20_000)).unwrap();
    api.anvil_set_auto_mine(true).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(api.txpool_status().await.unwrap().pending, 5);

    // Room for three transfers: the manual block takes three, the instant miner the rest.
    api.evm_set_block_gas_limit(U256::from(63_000)).unwrap();
    api.evm_mine(None).await.unwrap();

    mined_blocks(pending).await;
    assert_eq!(provider.get_transaction_count(from).await.unwrap(), 5);
    assert_eq!(api.txpool_status().await.unwrap().pending, 0);
}

/// A backlog larger than `max_transactions` must be drained in consecutive capped blocks.
#[tokio::test(flavor = "multi_thread")]
async fn instant_mine_drains_backlog_larger_than_max_transactions() {
    let (api, handle) = spawn(NodeConfig::test().with_max_transactions(Some(2))).await;
    let provider = handle.http_provider();
    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let from = accounts[0].address();
    let to = accounts[1].address();

    let sends = (0..7).map(|nonce| provider.send_transaction(transfer(from, to, nonce, 21_000)));
    let pending = join_all(sends).await.into_iter().map(Result::unwrap).collect();
    let blocks = mined_blocks(pending).await;

    assert!(max_txs_per_block(&blocks) <= 2, "block exceeded max_transactions: {blocks:?}");
    assert_eq!(provider.get_transaction_count(from).await.unwrap(), 7);
    assert_eq!(api.txpool_status().await.unwrap().pending, 0);
}

/// A sync send whose tx is deferred to a follow-up block must still return its receipt.
#[tokio::test(flavor = "multi_thread")]
async fn tx_sync_returns_receipt_for_tx_skipped_by_block_gas_limit() {
    // Room for exactly three transfers per block.
    let (api, handle) = spawn(NodeConfig::test().with_gas_limit(Some(63_000))).await;
    let accounts = handle.dev_wallets().collect::<Vec<_>>();
    let from = accounts[0].address();
    let to = accounts[1].address();

    api.anvil_set_auto_mine(false).await.unwrap();

    let sends = (0..5).map(|nonce| api.send_transaction_sync(transfer(from, to, nonce, 21_000)));
    let enable_mining = async {
        // All five sync sends must be waiting before the instant miner selects them.
        while api.txpool_status().await.unwrap().pending < 5 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        api.anvil_set_auto_mine(true).await.unwrap();
    };
    let (receipts, ()) =
        timeout(Duration::from_secs(5), async { tokio::join!(join_all(sends), enable_mining) })
            .await
            .expect("sync send of a tx skipped by the block gas limit never returned");

    let blocks = receipts
        .into_iter()
        .map(|receipt| receipt.unwrap().block_number().unwrap())
        .collect::<Vec<_>>();
    let first = blocks[0];
    assert_eq!(blocks, [first, first, first, first + 1, first + 1]);
}

/// A backlog larger than the default per-block transaction cap must be drained in capped blocks.
#[tokio::test(flavor = "multi_thread")]
async fn instant_mine_drains_backlog_larger_than_default_block_cap() {
    const TXS_PER_SENDER: u64 = 250;

    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let senders = handle.dev_wallets().map(|wallet| wallet.address()).collect::<Vec<_>>();
    let to = Address::random();

    api.anvil_set_auto_mine(false).await.unwrap();

    // The fee cap leaves room for the base fee to rise while the backlog fills several blocks.
    let sends = senders.iter().map(|from| {
        let api = &api;
        async move {
            for nonce in 0..TXS_PER_SENDER {
                let tx = transfer(*from, to, nonce, 21_000)
                    .with_max_fee_per_gas(100_000_000_000)
                    .with_max_priority_fee_per_gas(1);
                api.send_transaction(tx).await.unwrap();
            }
        }
    });
    join_all(sends).await;

    api.anvil_set_auto_mine(true).await.unwrap();

    timeout(Duration::from_secs(30), async {
        for from in &senders {
            while provider.get_transaction_count(*from).await.unwrap() < TXS_PER_SENDER {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    })
    .await
    .expect("backlog was not mined completely");

    let mut txs_per_block = Vec::new();
    for number in 1..=provider.get_block_number().await.unwrap() {
        let block = provider.get_block_by_number(number.into()).await.unwrap().unwrap();
        txs_per_block.push(block.transactions.len());
    }
    assert_eq!(txs_per_block, [1_000, 1_000, 500]);
    assert_eq!(api.txpool_status().await.unwrap().pending, 0);
}

/// Txs left behind by a full block must also be retried when state is fetched from a fork.
#[tokio::test(flavor = "multi_thread")]
async fn instant_mine_drains_concurrent_burst_on_local_fork() {
    let (_origin_api, origin_handle) = spawn(NodeConfig::test()).await;
    // Room for exactly three transfers per block.
    let fork_config = NodeConfig::test()
        .with_eth_rpc_url(Some(origin_handle.http_endpoint()))
        .with_gas_limit(Some(63_000));
    let (api, handle) = spawn(fork_config).await;
    let provider = handle.http_provider();
    let accounts = handle.dev_wallets().map(|wallet| wallet.address()).collect::<Vec<_>>();
    let senders = &accounts[..3];
    let to = Address::random();

    let mut txs = Vec::new();
    for from in senders {
        for nonce in 0..4 {
            txs.push(transfer(*from, to, nonce, 21_000));
        }
    }
    let pending = join_all(txs.into_iter().map(|tx| provider.send_transaction(tx)))
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();
    let blocks = mined_blocks(pending).await;

    assert!(max_txs_per_block(&blocks) <= 3, "block exceeded the gas limit: {blocks:?}");
    for from in senders {
        assert_eq!(provider.get_transaction_count(*from).await.unwrap(), 4);
    }
    assert_eq!(api.txpool_status().await.unwrap().pending, 0);
}

/// A configured window applies both at startup and after automining is re-enabled.
#[tokio::test(flavor = "multi_thread")]
async fn instant_mine_configured_coalescing_window_survives_toggle() {
    for window in [Duration::ZERO, Duration::from_secs(60)] {
        let (api, handle) =
            spawn(NodeConfig::test().with_transaction_coalescing_window(window)).await;
        let provider = handle.http_provider();
        let accounts = handle.dev_wallets().collect::<Vec<_>>();
        for toggle in [false, true] {
            if toggle {
                api.anvil_set_auto_mine(false).await.unwrap();
                api.anvil_set_auto_mine(true).await.unwrap();
            }
            let tx = TransactionRequest::default()
                .from(accounts[0].address())
                .to(accounts[1].address())
                .value(U256::ONE);
            let pending = provider.send_transaction(WithOtherFields::new(tx)).await.unwrap();
            if window.is_zero() {
                timeout(Duration::from_secs(5), pending.get_receipt()).await.unwrap().unwrap();
            } else {
                tokio::time::sleep(Duration::from_millis(20)).await;
                assert!(
                    provider.get_transaction_receipt(*pending.tx_hash()).await.unwrap().is_none()
                );
                api.mine_one().await.unwrap();
                assert!(
                    provider.get_transaction_receipt(*pending.tx_hash()).await.unwrap().is_some()
                );
            }
        }
    }
}

// https://github.com/foundry-rs/foundry/issues/17725
#[tokio::test(flavor = "multi_thread")]
async fn can_get_tx_by_sender_and_nonce_with_genesis_block_number() {
    let (api, handle) = spawn(NodeConfig::test().with_genesis_block_number(Some(100u64))).await;
    let provider = handle.http_provider();
    let sender = handle.dev_accounts().next().unwrap();

    // Mine empty blocks first so the transactions land in blocks 104 and 105.
    api.anvil_mine(Some(U256::from(3)), None).await.unwrap();
    let mut tx_hashes = Vec::new();
    for _ in 0..2 {
        let tx = TransactionRequest::default().from(sender).to(Address::random());
        let receipt = provider
            .send_transaction(WithOtherFields::new(tx))
            .await
            .unwrap()
            .get_receipt()
            .await
            .unwrap();
        tx_hashes.push((receipt.transaction_hash, receipt.block_number.unwrap()));
    }
    assert_eq!(tx_hashes.iter().map(|(_, block)| *block).collect::<Vec<_>>(), [104, 105]);

    for (nonce, (hash, _)) in tx_hashes.into_iter().enumerate() {
        let tx: Option<AnyRpcTransaction> = provider
            .client()
            .request("eth_getTransactionBySenderAndNonce", (sender, U256::from(nonce)))
            .await
            .unwrap();
        assert_eq!(tx.unwrap().tx_hash(), hash, "nonce={nonce}");
    }
}

/// A fork finds transactions mined before the fork block as well as local ones.
#[tokio::test(flavor = "multi_thread")]
async fn can_get_tx_by_sender_and_nonce_on_local_fork() {
    let (_origin_api, origin_handle) = spawn(NodeConfig::test()).await;
    let origin = origin_handle.http_provider();
    let sender = origin_handle.dev_accounts().next().unwrap();

    let send = async |provider: &RetryProvider| {
        let tx = TransactionRequest::default().from(sender).to(Address::random());
        let receipt = provider
            .send_transaction(WithOtherFields::new(tx))
            .await
            .unwrap()
            .get_receipt()
            .await
            .unwrap();
        (receipt.transaction_hash, receipt.block_number.unwrap())
    };

    // Mined on the origin in blocks 1 and 2, then forked at block 2.
    let mut tx_hashes = vec![send(&origin).await, send(&origin).await];
    let (_api, handle) =
        spawn(NodeConfig::test().with_eth_rpc_url(Some(origin_handle.http_endpoint()))).await;
    let provider = handle.http_provider();
    tx_hashes.push(send(&provider).await);
    assert_eq!(tx_hashes.iter().map(|(_, block)| *block).collect::<Vec<_>>(), [1, 2, 3]);

    for (nonce, (hash, _)) in tx_hashes.into_iter().enumerate() {
        let tx: Option<AnyRpcTransaction> = provider
            .client()
            .request("eth_getTransactionBySenderAndNonce", (sender, U256::from(nonce)))
            .await
            .unwrap();
        assert_eq!(tx.map(|tx| tx.tx_hash()), Some(hash), "nonce={nonce}");
    }
}

/// A legacy transaction signed for another chain must be rejected.
///
/// EIP-155 binds the signature to a chain id. An EIP-1559 transaction signed for chain 1 is
/// already rejected on the default chain. A legacy transaction with the same chain id must be
/// rejected too. Accepting it returns a hash, mining then drops the transaction, and the sender's
/// next nonce stays queued.
#[tokio::test(flavor = "multi_thread")]
async fn legacy_transaction_signed_for_another_chain_is_rejected() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let sender = handle.dev_wallets().next().unwrap().with_chain_id(Some(1));
    let recipient = handle.dev_accounts().nth(1).unwrap();

    let mut typed = TxEip1559 {
        chain_id: 1,
        nonce: 0,
        to: TxKind::Call(recipient),
        value: U256::from(1),
        max_fee_per_gas: 2_000_000_000,
        max_priority_fee_per_gas: 1_000_000_000,
        gas_limit: 21_000,
        ..Default::default()
    };
    let typed_signature = sender.sign_transaction_sync(&mut typed).unwrap();
    let typed = typed.into_signed(typed_signature);
    let typed_encoded = typed.encoded_2718();
    let typed_error = provider.send_raw_transaction(&typed_encoded).await.unwrap_err().to_string();
    assert!(
        typed_error.contains("invalid chain id"),
        "typed transaction signed for another chain should be rejected: {typed_error}"
    );

    let mut tx = TxLegacy {
        chain_id: Some(1),
        nonce: 0,
        gas_price: 2_000_000_000,
        gas_limit: 21_000,
        to: TxKind::Call(recipient),
        value: U256::from(1),
        input: Default::default(),
    };
    let signature = sender.sign_transaction_sync(&mut tx).unwrap();
    let signed = tx.into_signed(signature);
    let encoded = signed.encoded_2718();

    let error = provider.send_raw_transaction(&encoded).await.unwrap_err().to_string();
    assert!(
        error.contains("Incompatible EIP-155 transaction, signed for another chain"),
        "{error}"
    );
}

// Receipts only carry standard fields; the block timestamp is not one of them.
#[tokio::test(flavor = "multi_thread")]
async fn receipts_have_no_block_timestamp() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let tx = TransactionRequest::default().to(Address::random()).value(U256::from(1));
    let tx = provider.send_transaction(WithOtherFields::new(tx)).await.unwrap();
    let receipt = tx.get_receipt().await.unwrap();

    let single: serde_json::Value = provider
        .raw_request("eth_getTransactionReceipt".into(), (receipt.transaction_hash,))
        .await
        .unwrap();
    let block: Vec<serde_json::Value> = provider
        .raw_request("eth_getBlockReceipts".into(), (BlockId::from(receipt.block_hash.unwrap()),))
        .await
        .unwrap();
    assert_eq!(block, vec![single.clone()]);
    assert_eq!(single.get("blockTimestamp"), None);
}
