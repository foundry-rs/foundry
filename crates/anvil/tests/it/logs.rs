//! log/event related tests

use crate::{
    abi::SimpleStorage,
    utils::{http_provider_with_signer, ws_provider_with_signer},
};
use alloy_network::{AnyNetwork, EthereumWallet, TransactionBuilder};
use alloy_primitives::{Address, B256, bytes, map::B256HashSet};
use alloy_provider::Provider;
use alloy_rpc_types::{BlockId, BlockNumberOrTag, Filter, FilteredParams, Log, TransactionRequest};
use alloy_serde::WithOtherFields;
use anvil::{NodeConfig, NodeHandle, pubsub::filter_logs, spawn};
use anvil_core::types::ReorgOptions;
use foundry_common::provider::RetryProviderWithSigner;
use futures::StreamExt;
use serde_json::json;

type Storage = SimpleStorage::SimpleStorageInstance<RetryProviderWithSigner, AnyNetwork>;

/// Deploys `SimpleStorage` from the first dev account, which emits one `ValueChanged` log, and
/// returns the account's signer, its HTTP provider, the account, and the contract.
async fn deploy_storage(
    handle: &NodeHandle,
) -> (EthereumWallet, RetryProviderWithSigner, Address, Storage) {
    let wallet = handle.dev_wallets().next().unwrap();
    let account = wallet.address();
    let signer = EthereumWallet::from(wallet);
    let provider = http_provider_with_signer(&handle.http_endpoint(), signer.clone());
    let contract =
        SimpleStorage::deploy(provider.clone(), "initial value".to_string()).await.unwrap();
    (signer, provider, account, contract)
}

/// Mines a `setValue(value)` call from `account`.
async fn set_value(contract: &Storage, account: Address, value: String) {
    contract.setValue(value).from(account).send().await.unwrap().get_receipt().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn get_past_events() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let (_, provider, account, contract) = deploy_storage(&handle).await;
    set_value(&contract, account, "hi".to_string()).await;
    let simple_storage_address = *contract.address();

    let filter = Filter::new()
        .address(simple_storage_address)
        .topic1(B256::from(account.into_word()))
        .from_block(BlockNumberOrTag::from(0));

    let logs = provider
        .get_logs(&filter)
        .await
        .unwrap()
        .into_iter()
        .map(|log| log.log_decode::<SimpleStorage::ValueChanged>().unwrap())
        .collect::<Vec<_>>();

    // 2 events, 1 in constructor, 1 in call
    assert_eq!(logs[0].inner.newValue, "initial value");
    assert_eq!(logs[1].inner.newValue, "hi");
    assert_eq!(logs.len(), 2);

    // and we can fetch the events at a block hash
    let hash =
        provider.get_block_by_number(BlockNumberOrTag::from(1)).await.unwrap().unwrap().header.hash;

    let filter = Filter::new()
        .address(simple_storage_address)
        .topic1(B256::from(account.into_word()))
        .at_block_hash(hash);

    let logs = provider.get_logs(&filter).await.unwrap();
    let storage = api.storage_info();
    let block = storage.block(hash).unwrap();
    let receipts = storage.receipts(hash).unwrap();
    assert_eq!(filter_logs(block, receipts, &FilteredParams::new(Some(filter))), logs);

    assert_eq!(logs.len(), 1);
    assert_eq!(
        logs[0].log_decode::<SimpleStorage::ValueChanged>().unwrap().inner.newValue,
        "initial value"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn get_all_events() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let (_, provider, account, contract) = deploy_storage(&handle).await;

    api.anvil_set_auto_mine(false).await.unwrap();

    let pre_logs =
        provider.get_logs(&Filter::new().from_block(BlockNumberOrTag::Earliest)).await.unwrap();
    assert_eq!(pre_logs.len(), 1);

    let pre_logs =
        provider.get_logs(&Filter::new().from_block(BlockNumberOrTag::Number(0))).await.unwrap();
    assert_eq!(pre_logs.len(), 1);

    // spread logs across several blocks
    let num_tx = 10;
    let tx = contract.setValue("hi".to_string()).from(account);
    for _ in 0..num_tx {
        let tx = tx.send().await.unwrap();
        api.mine_one().await.unwrap();
        tx.get_receipt().await.unwrap();
    }

    let logs =
        provider.get_logs(&Filter::new().from_block(BlockNumberOrTag::Earliest)).await.unwrap();

    let num_logs = num_tx + pre_logs.len();
    assert_eq!(logs.len(), num_logs);

    // test that logs returned from get_logs and get_transaction_receipt have
    // the same log_index, block_number, and transaction_hash
    let mut tasks = vec![];
    let mut seen_tx_hashes = B256HashSet::default();
    for log in &logs {
        if seen_tx_hashes.contains(&log.transaction_hash.unwrap()) {
            continue;
        }
        tasks.push(provider.get_transaction_receipt(log.transaction_hash.unwrap()));
        seen_tx_hashes.insert(log.transaction_hash.unwrap());
    }

    let receipt_logs = futures::future::join_all(tasks)
        .await
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
        .into_iter()
        .flat_map(|receipt| receipt.unwrap().inner.inner.inner.receipt.logs.clone())
        .collect::<Vec<_>>();

    assert_eq!(receipt_logs.len(), logs.len());
    for (receipt_log, log) in receipt_logs.iter().zip(logs.iter()) {
        assert_eq!(receipt_log.transaction_hash, log.transaction_hash);
        assert_eq!(receipt_log.block_number, log.block_number);
        assert_eq!(receipt_log.log_index, log.log_index);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn get_block_receipts_assigns_log_indices() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let sender = handle.dev_wallets().next().unwrap().address();
    let one_log = Address::random();
    let two_logs = Address::random();
    api.anvil_set_code(one_log, bytes!("60006000a000")).await.unwrap();
    api.anvil_set_code(two_logs, bytes!("60006000a060006000a000")).await.unwrap();
    api.anvil_set_auto_mine(false).await.unwrap();

    let mut hashes = Vec::new();
    for (nonce, target) in [one_log, Address::random(), two_logs].into_iter().enumerate() {
        let transaction = TransactionRequest::default()
            .from(sender)
            .to(target)
            .nonce(nonce as u64)
            .gas_limit(30_000);
        hashes.push(api.send_transaction(WithOtherFields::new(transaction)).await.unwrap());
    }

    // The timestamp of a pending block follows the wall clock and is part of its hash. A fixed
    // timestamp keeps the pending reads below equal.
    let latest = api.block_by_number(BlockNumberOrTag::Latest).await.unwrap().unwrap();
    let timestamp = latest.header.timestamp + 1_000;
    api.evm_set_next_block_timestamp(timestamp).unwrap();

    // A range that ends at `pending` reports the logs of the pending block, as its receipts do.
    let pending = BlockNumberOrTag::Pending;
    let pending_logs = api.logs(Filter::new().from_block(pending).to_block(pending)).await.unwrap();
    let pending_receipts = api.block_receipts(BlockId::pending()).await.unwrap().unwrap();
    let receipt_logs = pending_receipts
        .iter()
        .flat_map(|receipt| receipt.0.inner.inner.logs().to_vec())
        .collect::<Vec<_>>();
    assert_eq!(pending_logs.len(), 3);
    assert_eq!(pending_logs, receipt_logs);
    assert_eq!(pending_logs[0].block_number, Some(1));
    assert_eq!(
        api.logs(Filter::new().from_block(0).to_block(pending)).await.unwrap(),
        pending_logs
    );
    let one_log_filter = Filter::new().address(one_log).from_block(0).to_block(pending);
    assert_eq!(api.logs(one_log_filter.clone()).await.unwrap(), pending_logs[..1]);
    // A range that does not end at `pending` only covers mined blocks.
    assert!(api.logs(Filter::new().from_block(0)).await.unwrap().is_empty());

    api.mine_one().await.unwrap();

    // The mined part of the range comes before the pending block.
    let mined_logs = api.logs(Filter::new().from_block(0)).await.unwrap();
    assert_eq!(mined_logs.len(), 3);
    api.evm_set_next_block_timestamp(timestamp + 1_000).unwrap();
    let transaction =
        TransactionRequest::default().from(sender).to(one_log).nonce(3).gas_limit(30_000);
    api.send_transaction(WithOtherFields::new(transaction)).await.unwrap();
    let logs = api.logs(Filter::new().from_block(0).to_block(pending)).await.unwrap();
    assert_eq!(logs[..3], mined_logs);
    assert_eq!(logs[3..], api.logs(one_log_filter.from_block(pending)).await.unwrap());
    assert_eq!((logs.len(), logs[3].block_number, logs[3].log_index), (4, Some(2), Some(0)));
    assert_eq!(api.logs(Filter::new().from_block(0)).await.unwrap(), mined_logs);

    // Only an explicit `pending` upper bound includes the pending block for installed filters.
    for (filter, expected) in [
        (Filter::new().from_block(pending).to_block(pending), &logs[3..]),
        (Filter::new().from_block(0).to_block(pending), &logs[..]),
        (Filter::new().from_block(0).to_block(BlockNumberOrTag::Latest), &mined_logs[..]),
        (Filter::new().from_block(0).to_block(2), &mined_logs[..]),
    ] {
        let id = api.new_filter(filter).await.unwrap();
        assert_eq!(api.get_filter_logs(&id).await.unwrap(), expected);
    }

    let receipts = api.block_receipts(BlockId::latest()).await.unwrap().unwrap();
    assert_eq!(receipts.len(), 3);
    let log_indices = receipts
        .iter()
        .map(|receipt| {
            receipt
                .0
                .inner
                .inner
                .logs()
                .iter()
                .map(|log| log.log_index.unwrap())
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    assert_eq!(log_indices, [vec![0], vec![], vec![1, 2]]);

    for (hash, receipt) in hashes.into_iter().zip(&receipts) {
        assert_eq!(api.transaction_receipt(hash).await.unwrap().as_ref(), Some(receipt));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn watch_events() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let (signer, provider, account, contract1) = deploy_storage(&handle).await;

    // Spawn the event listener.
    let event1 = contract1.event_filter::<SimpleStorage::ValueChanged>();
    let mut stream1 = event1.watch().await.unwrap().into_stream();

    // Also set up a subscription for the same thing.
    let ws = ws_provider_with_signer(&handle.ws_endpoint(), signer);
    let contract2 = SimpleStorage::new(*contract1.address(), ws);
    let event2 = contract2.event_filter::<SimpleStorage::ValueChanged>();
    let mut stream2 = event2.watch().await.unwrap().into_stream();

    let num_tx = 3;

    let starting_block_number = provider.get_block_number().await.unwrap();
    for i in 0..num_tx {
        set_value(&contract1, account, i.to_string()).await;

        let log = stream1.next().await.unwrap().unwrap();
        let log2 = stream2.next().await.unwrap().unwrap();

        assert_eq!(log.0.newValue, log2.0.newValue);
        assert_eq!(log.0.newValue, i.to_string());
        assert_eq!(log.1.block_number.unwrap(), starting_block_number + i + 1);

        let hash = provider
            .get_block_by_number(BlockNumberOrTag::from(starting_block_number + i + 1))
            .await
            .unwrap()
            .unwrap()
            .header
            .hash;
        assert_eq!(log.1.block_hash.unwrap(), hash);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn get_filter_changes_reorg_removed() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let (_, provider, account, contract) = deploy_storage(&handle).await;

    // install a log filter for the contract
    let filter = Filter::new().address(*contract.address());
    let filter_id: String = provider.client().request("eth_newFilter", (filter,)).await.unwrap();

    set_value(&contract, account, "hi".to_string()).await;

    let changes: Vec<Log> =
        provider.client().request("eth_getFilterChanges", (filter_id.clone(),)).await.unwrap();
    assert_eq!(changes.len(), 1);
    let log = changes.into_iter().next().unwrap();
    assert!(!log.removed);

    // reorg out the block containing the `setValue` transaction
    api.anvil_reorg(ReorgOptions { depth: 1, tx_block_pairs: vec![] }).await.unwrap();

    // the filter yields the log of the reorged out block again, marked as removed
    let changes: Vec<Log> =
        provider.client().request("eth_getFilterChanges", (filter_id,)).await.unwrap();
    let mut expected = log.clone();
    expected.removed = true;
    assert_eq!(changes, vec![expected]);

    // eth_getLogs only returns the log emitted in the constructor, which is still canonical
    let logs = provider
        .get_logs(
            &Filter::new().address(*contract.address()).from_block(BlockNumberOrTag::Earliest),
        )
        .await
        .unwrap();
    assert_eq!(logs.len(), 1);
    assert!(!logs[0].removed);
    assert_ne!(logs[0].transaction_hash, log.transaction_hash);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_filter_changes_skips_unpolled_reverted_blocks() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let (_, provider, account, contract) = deploy_storage(&handle).await;

    let filter = Filter::new().address(*contract.address());
    let filter_id: String = provider.client().request("eth_newFilter", (filter,)).await.unwrap();
    let snapshot = api.evm_snapshot().await.unwrap();

    set_value(&contract, account, "polled".to_string()).await;
    let changes: Vec<Log> =
        provider.client().request("eth_getFilterChanges", (filter_id.clone(),)).await.unwrap();
    assert_eq!(changes.len(), 1);
    let mut polled = changes.into_iter().next().unwrap();
    assert!(!polled.removed);

    // This block is reverted before the filter sees it.
    set_value(&contract, account, "unpolled".to_string()).await;
    assert!(api.evm_revert(snapshot).await.unwrap());

    // Only the log the filter returned comes back as removed.
    let changes: Vec<Log> =
        provider.client().request("eth_getFilterChanges", (filter_id,)).await.unwrap();
    polled.removed = true;
    assert_eq!(changes, vec![polled]);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_logs_invalid_filters_return_errors() {
    // Each case mines `mined` blocks and builds its filter from the resulting head.
    type FilterAt = fn(u64) -> Filter;
    let cases: [(&str, u64, FilterAt, &str); 3] = [
        (
            "unknown block hash",
            0,
            |_| Filter::new().at_block_hash(B256::with_last_byte(1)),
            "unknown block",
        ),
        (
            "future to block",
            0,
            |best| Filter::new().from_block(0).to_block(best + 1),
            "BlockOutOfRangeError",
        ),
        (
            "reversed block range",
            1,
            |_| Filter::new().from_block(1).to_block(0),
            "invalid block range params",
        ),
    ];
    for (name, mined, filter, expected) in cases {
        let (api, handle) = spawn(NodeConfig::test()).await;
        let provider = handle.http_provider();
        for _ in 0..mined {
            api.mine_one().await.unwrap();
        }
        let best = provider.get_block_number().await.unwrap();

        let err = provider.get_logs(&filter(best)).await.unwrap_err();
        assert!(
            err.to_string().contains(expected),
            "{name}: expected `{expected}` in error, got: {err}"
        );
    }
}

// Like geth, `topics: [null]` requires a first topic, so it skips LOG0 logs.
#[tokio::test(flavor = "multi_thread")]
async fn get_logs_null_first_topic_skips_log0() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();
    let sender = handle.dev_accounts().next().unwrap();

    // PUSH0 PUSH0 LOG0, then PUSH1 0x01 PUSH0 PUSH0 LOG1, then STOP.
    let code = bytes!("5f5fa060015f5fa100");
    let tx = TransactionRequest::default().from(sender).with_deploy_code(code);
    let receipt = provider
        .send_transaction(WithOtherFields::new(tx))
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap();
    assert_eq!(receipt.inner.inner.logs().len(), 2);

    let all = provider
        .raw_request::<_, Vec<Log>>("eth_getLogs".into(), (json!({ "fromBlock": "0x0" }),))
        .await
        .unwrap();
    assert_eq!(all.len(), 2);

    let logs = provider
        .raw_request::<_, Vec<Log>>(
            "eth_getLogs".into(),
            (json!({ "fromBlock": "0x0", "topics": [null] }),),
        )
        .await
        .unwrap();
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0].topics(), [B256::with_last_byte(1)]);
}
