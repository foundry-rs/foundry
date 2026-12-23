//! Tests for the polling-based `eth_*Filter` RPC surface.
//!
//! Log filter *changes* are covered in [`crate::logs`]; these tests cover filter installation,
//! draining, `eth_getFilterLogs`, uninstallation, and the error paths for unknown ids.

use crate::{abi::SimpleStorage, utils::http_provider_with_signer};
use alloy_network::{AnyNetwork, AnyTransactionReceipt};
use alloy_primitives::{Address, B256};
use alloy_provider::Provider;
use alloy_rpc_types::{BlockNumberOrTag, Filter, Log};
use anvil::{NodeConfig, NodeHandle, spawn};
use foundry_common::provider::RetryProviderWithSigner;
use std::fmt::Display;

/// An id that was never handed out by `eth_new*Filter`.
const UNKNOWN_FILTER_ID: &str = "0xdeadbeefdeadbeefdeadbeefdeadbeef";

type Storage = SimpleStorage::SimpleStorageInstance<RetryProviderWithSigner, AnyNetwork>;

/// Deploys `SimpleStorage` from the first dev account, which emits one `ValueChanged` log, and
/// returns the signer provider, the account, and the contract.
async fn deploy_storage(handle: &NodeHandle) -> (RetryProviderWithSigner, Address, Storage) {
    let wallet = handle.dev_wallets().next().unwrap();
    let account = wallet.address();
    let provider = http_provider_with_signer(&handle.http_endpoint(), wallet.into());
    let contract =
        SimpleStorage::deploy(provider.clone(), "initial value".to_string()).await.unwrap();
    (provider, account, contract)
}

/// Mines a `setValue(value)` call from `account` and returns its receipt.
async fn set_value(contract: &Storage, account: Address, value: &str) -> AnyTransactionReceipt {
    contract
        .setValue(value.to_string())
        .from(account)
        .send()
        .await
        .unwrap()
        .get_receipt()
        .await
        .unwrap()
}

/// Installs a log filter and returns its id.
async fn new_filter(provider: &impl Provider<AnyNetwork>, filter: Filter) -> String {
    provider.client().request("eth_newFilter", (filter,)).await.unwrap()
}

/// Polls the log filter `id` for changes.
async fn log_changes(provider: &impl Provider<AnyNetwork>, id: &str) -> Vec<Log> {
    provider.client().request("eth_getFilterChanges", (id,)).await.unwrap()
}

fn assert_filter_not_found(err: impl Display) {
    assert!(err.to_string().contains("filter not found"), "unexpected error: {err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn block_filter_drains_new_block_hashes() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let filter_id: String = provider.client().request_noparams("eth_newBlockFilter").await.unwrap();

    // A filter installed on an idle node has nothing to report yet.
    let changes: Vec<B256> =
        provider.client().request("eth_getFilterChanges", (filter_id.clone(),)).await.unwrap();
    assert!(changes.is_empty(), "expected no blocks before mining, got {changes:?}");

    api.mine_one().await.unwrap();
    api.mine_one().await.unwrap();

    let changes: Vec<B256> =
        provider.client().request("eth_getFilterChanges", (filter_id.clone(),)).await.unwrap();
    let mut expected = Vec::new();
    for number in [1u64, 2] {
        let block =
            provider.get_block_by_number(BlockNumberOrTag::Number(number)).await.unwrap().unwrap();
        expected.push(block.header.hash);
    }
    assert_eq!(changes, expected);

    // Polling drains the filter: the same blocks are not reported twice.
    let changes: Vec<B256> =
        provider.client().request("eth_getFilterChanges", (filter_id,)).await.unwrap();
    assert!(changes.is_empty(), "expected drained filter, got {changes:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn new_filter_seeds_historic_logs_only_with_from_block() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    // The constructor emits a `ValueChanged` log before either filter is installed.
    let (provider, account, contract) = deploy_storage(&handle).await;
    let address = *contract.address();

    // A filter with a past `fromBlock` replays the logs that predate it.
    let historic_id = new_filter(
        &provider,
        Filter::new().address(address).from_block(BlockNumberOrTag::Earliest),
    )
    .await;
    // A filter without a block range only reports logs emitted from now on.
    let live_id = new_filter(&provider, Filter::new().address(address)).await;
    // `latest` behaves like an omitted `fromBlock`, even though the head block has a log.
    let latest_id =
        new_filter(&provider, Filter::new().address(address).from_block(BlockNumberOrTag::Latest))
            .await;

    let changes = log_changes(&provider, &historic_id).await;
    assert_eq!(changes.len(), 1, "expected the constructor log to be replayed");

    for id in [&live_id, &latest_id] {
        let changes = log_changes(&provider, id).await;
        assert!(changes.is_empty(), "expected no historic logs, got {changes:?}");
    }

    // A future range starts reporting logs only when its first block is mined.
    let start = provider.get_block_number().await.unwrap() + 2;
    let future_id = new_filter(&provider, Filter::new().address(address).from_block(start)).await;
    let before = set_value(&contract, account, "before range").await;
    let receipt = set_value(&contract, account, "in range").await;
    assert_eq!(log_changes(&provider, &future_id).await, receipt.inner.inner.logs());
    assert_eq!(
        log_changes(&provider, &latest_id).await,
        [before.inner.inner.logs(), receipt.inner.inner.logs()].concat()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn reverting_snapshot_reports_removed_logs() {
    let (api, handle) = spawn(NodeConfig::test()).await;
    let (provider, account, contract) = deploy_storage(&handle).await;
    let filter_id = new_filter(&provider, Filter::new().address(*contract.address())).await;
    let snapshot = api.evm_snapshot().await.unwrap();

    set_value(&contract, account, "reverted value").await;

    let changes = log_changes(&provider, &filter_id).await;
    assert_eq!(changes.len(), 1);
    assert!(!changes[0].removed);

    assert!(api.evm_revert(snapshot).await.unwrap());

    let mut expected = changes[0].clone();
    expected.removed = true;
    assert_eq!(log_changes(&provider, &filter_id).await, vec![expected]);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_filter_logs_ignores_poll_position() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let (provider, account, contract) = deploy_storage(&handle).await;
    let filter = Filter::new().address(*contract.address()).from_block(BlockNumberOrTag::Earliest);
    let filter_id = new_filter(&provider, filter).await;

    set_value(&contract, account, "hi").await;

    // Drain the filter so that a subsequent `eth_getFilterChanges` would report nothing.
    let changes = log_changes(&provider, &filter_id).await;
    assert_eq!(changes.len(), 2, "expected the constructor and `setValue` logs");

    let changes = log_changes(&provider, &filter_id).await;
    assert!(changes.is_empty(), "expected drained filter, got {changes:?}");

    // `eth_getFilterLogs` re-evaluates the filter instead of continuing from the poll position.
    let logs: Vec<Log> =
        provider.client().request("eth_getFilterLogs", (filter_id,)).await.unwrap();
    assert_eq!(logs.len(), 2, "expected all matching logs regardless of prior polling");
}

#[tokio::test(flavor = "multi_thread")]
async fn get_filter_logs_rejects_non_log_filters() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let block_filter: String =
        provider.client().request_noparams("eth_newBlockFilter").await.unwrap();
    let pending_filter: String =
        provider.client().request("eth_newPendingTransactionFilter", (false,)).await.unwrap();
    for filter_id in [block_filter, pending_filter] {
        let err = provider
            .client()
            .request::<_, Vec<Log>>("eth_getFilterLogs", (filter_id,))
            .await
            .unwrap_err();
        assert_filter_not_found(err);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn uninstall_filter_reports_whether_a_filter_was_removed() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let filter_id: String = provider.client().request_noparams("eth_newBlockFilter").await.unwrap();

    // Uninstalling twice is not an error, but reports that nothing was removed.
    let id = filter_id.as_str();
    for (id, expected) in [(id, true), (id, false), (UNKNOWN_FILTER_ID, false)] {
        let removed: bool = provider.client().request("eth_uninstallFilter", (id,)).await.unwrap();
        assert_eq!(removed, expected, "{id}");
    }

    // An uninstalled filter can no longer be polled.
    let err = provider
        .client()
        .request::<_, Vec<B256>>("eth_getFilterChanges", (filter_id,))
        .await
        .unwrap_err();
    assert_filter_not_found(err);
}

#[tokio::test(flavor = "multi_thread")]
async fn get_filter_changes_rejects_unknown_ids() {
    let (_api, handle) = spawn(NodeConfig::test()).await;
    let provider = handle.http_provider();

    let err = provider
        .client()
        .request::<_, Vec<B256>>("eth_getFilterChanges", (UNKNOWN_FILTER_ID,))
        .await
        .unwrap_err();
    assert_filter_not_found(err);
}
