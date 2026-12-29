//! Support for polling based filters
use crate::{
    StorageInfo,
    eth::{
        backend::notifications::{ChainNotification, ChainNotifications},
        error::{BlockchainError, ToRpcResponseResult},
    },
    pubsub::{filter_logs_ref, filter_removed_logs},
};
use alloy_consensus::TxReceipt;
use alloy_network::{AnyRpcTransaction, Network};
use alloy_primitives::{
    TxHash,
    map::{B256Set, HashMap},
};
use alloy_rpc_types::{Filter, FilteredParams, Log};
use anvil_core::eth::subscription::SubscriptionId;
use anvil_rpc::response::ResponseResult;
use futures::{Stream, StreamExt, channel::mpsc::Receiver};
use std::{
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, mpsc};

/// Type alias for filters identified by their id and their expiration timestamp
type FilterMap<N> = Arc<Mutex<HashMap<String, (EthFilter<N>, Instant)>>>;

/// timeout after which to remove an active filter if it wasn't polled since then
pub const ACTIVE_FILTER_TIMEOUT_SECS: u64 = 60 * 5;

/// Contains all registered filters
#[derive(Clone)]
pub struct Filters<N: Network> {
    /// all currently active filters
    active_filters: FilterMap<N>,
    /// How long we keep a live the filter after the last poll
    keepalive: Duration,
}

impl<N: Network> std::fmt::Debug for Filters<N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Filters").field("keepalive", &self.keepalive).finish_non_exhaustive()
    }
}

impl<N: Network> Filters<N> {
    /// Adds a new `EthFilter` to the set
    pub async fn add_filter(&self, filter: EthFilter<N>) -> String {
        let id = new_id();
        trace!(target: "node::filter", "Adding new filter id {}", id);
        let mut filters = self.active_filters.lock().await;
        filters.insert(id.clone(), (filter, self.next_deadline()));
        id
    }

    /// Returns the original `Filter` of an `eth_newFilter`
    pub async fn get_log_filter(&self, id: &str) -> Option<Filter> {
        let mut filters = self.active_filters.lock().await;
        if let Some((EthFilter::Logs(log), deadline)) = filters.get_mut(id) {
            *deadline = self.next_deadline();
            return log.filter.filter.clone();
        }
        None
    }

    /// Removes the filter identified with the `id`
    pub async fn uninstall_filter(&self, id: &str) -> Option<EthFilter<N>> {
        trace!(target: "node::filter", "Uninstalling filter id {}", id);
        self.active_filters.lock().await.remove(id).map(|(f, _)| f)
    }

    /// The duration how long to keep alive stale filters
    pub const fn keep_alive(&self) -> Duration {
        self.keepalive
    }

    /// Returns the timestamp after which a filter should expire
    fn next_deadline(&self) -> Instant {
        Instant::now() + self.keep_alive()
    }

    /// Evict all filters that weren't updated and reached there deadline
    pub async fn evict(&self) {
        trace!(target: "node::filter", "Evicting stale filters");
        let now = Instant::now();
        let mut active_filters = self.active_filters.lock().await;
        active_filters.retain(|id, (_, deadline)| {
            if now > *deadline {
                trace!(target: "node::filter",?id, "Evicting stale filter");
                return false;
            }
            true
        });
    }
}

impl<N: Network> Filters<N>
where
    N::ReceiptEnvelope: TxReceipt<Log = alloy_primitives::Log>,
{
    pub async fn get_filter_changes(&self, id: &str) -> ResponseResult {
        {
            let mut filters = self.active_filters.lock().await;
            if let Some((filter, deadline)) = filters.get_mut(id) {
                let resp = filter
                    .next()
                    .await
                    .unwrap_or_else(|| ResponseResult::success(Vec::<()>::new()));
                *deadline = self.next_deadline();
                return resp;
            }
        }
        warn!(target: "node::filter", "No filter found for {}", id);
        Err::<(), _>(BlockchainError::FilterNotFound).to_rpc_result()
    }
}

impl<N: Network> Default for Filters<N> {
    fn default() -> Self {
        Self {
            active_filters: Arc::new(Default::default()),
            keepalive: Duration::from_secs(ACTIVE_FILTER_TIMEOUT_SECS),
        }
    }
}

/// returns a new random hex id
fn new_id() -> String {
    SubscriptionId::random_hex().to_string()
}

/// Represents a poll based filter
pub enum EthFilter<N: Network> {
    Logs(Box<LogsFilter<N>>),
    Blocks(ChainNotifications),
    PendingTransactions(Receiver<TxHash>),
    FullPendingTransactions(mpsc::Receiver<AnyRpcTransaction>),
}

impl<N: Network> std::fmt::Debug for EthFilter<N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Logs(_) => f.debug_tuple("Logs").finish(),
            Self::Blocks(_) => f.debug_tuple("Blocks").finish(),
            Self::PendingTransactions(_) => f.debug_tuple("PendingTransactions").finish(),
            Self::FullPendingTransactions(_) => f.debug_tuple("FullPendingTransactions").finish(),
        }
    }
}

impl<N: Network> Stream for EthFilter<N>
where
    N::ReceiptEnvelope: TxReceipt<Log = alloy_primitives::Log>,
{
    type Item = ResponseResult;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let pin = self.get_mut();
        match pin {
            Self::Logs(logs) => Poll::Ready(Some(Ok(logs.poll(cx)).to_rpc_result())),
            Self::Blocks(blocks) => {
                let mut new_blocks = Vec::new();
                while let Poll::Ready(Some(notification)) = blocks.poll_next_unpin(cx) {
                    if let Some(block) = notification.as_new_block() {
                        new_blocks.push(block.hash);
                    }
                }
                Poll::Ready(Some(Ok(new_blocks).to_rpc_result()))
            }
            Self::PendingTransactions(tx) => {
                let mut new_txs = Vec::new();
                while let Poll::Ready(Some(tx_hash)) = tx.poll_next_unpin(cx) {
                    new_txs.push(tx_hash);
                }
                Poll::Ready(Some(Ok(new_txs).to_rpc_result()))
            }
            Self::FullPendingTransactions(tx) => {
                let mut new_txs = Vec::new();
                while let Poll::Ready(Some(tx)) = tx.poll_recv(cx) {
                    new_txs.push(tx);
                }
                Poll::Ready(Some(Ok(new_txs).to_rpc_result()))
            }
        }
    }
}

/// Listens for new blocks and matching logs emitted in that block
pub struct LogsFilter<N: Network> {
    /// listener for new blocks
    pub blocks: ChainNotifications,
    /// accessor for block storage
    pub storage: StorageInfo<N>,
    /// matcher with all provided filter params
    pub filter: FilteredParams,
    /// existing logs that matched the filter when the listener was installed
    ///
    /// They'll be returned on the first poll
    pub historic: Option<Vec<Log>>,
    /// Blocks whose logs were returned from `historic` and whose notification hasn't arrived yet.
    pub historic_blocks: B256Set,
}

impl<N: Network> std::fmt::Debug for LogsFilter<N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LogsFilter").field("filter", &self.filter).finish_non_exhaustive()
    }
}

impl<N: Network> LogsFilter<N>
where
    N::ReceiptEnvelope: TxReceipt<Log = alloy_primitives::Log>,
{
    /// Returns all the logs since the last time this filter was polled
    pub fn poll(&mut self, cx: &mut Context<'_>) -> Vec<Log> {
        let mut logs = self.historic.take().unwrap_or_default();
        // A block mined while the filter was installed can be in history and still notify, so its
        // removals are delivered until that notification arrives, possibly in a later poll.
        self.historic_blocks.extend(logs.iter().filter_map(|log| log.block_hash));
        // Unwinds queue their removed logs before dropping blocks, so a block found missing here
        // has its removed logs in this same drain.
        let mut skipped = B256Set::default();
        while let Poll::Ready(Some(notification)) = self.blocks.poll_next_unpin(cx) {
            match notification {
                ChainNotification::Block(block) => {
                    let historic = self.historic_blocks.remove(&block.hash);
                    match self.storage.with_block_and_receipts(block.hash, |block, receipts| {
                        filter_logs_ref(block, receipts, &self.filter)
                    }) {
                        Some(block_logs) => {
                            skipped.remove(&block.hash);
                            logs.extend(block_logs)
                        }
                        // The block was unwound before this poll, so its logs were never
                        // returned and its removed logs are dropped too.
                        None if !historic => {
                            skipped.insert(block.hash);
                        }
                        None => {}
                    }
                }
                ChainNotification::RemovedLogs(removed) => logs.extend(
                    filter_removed_logs(&removed, &self.filter)
                        .into_iter()
                        .filter(|log| !log.block_hash.is_some_and(|hash| skipped.contains(&hash))),
                ),
            }
        }
        logs
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NodeConfig, eth::backend::notifications::NewBlockNotification, spawn};
    use alloy_primitives::B256;

    #[tokio::test(flavor = "multi_thread")]
    async fn log_queries_refresh_expiry_without_preserving_idle_filters() {
        let (api, _handle) = spawn(NodeConfig::test()).await;
        let filters = Filters::default();
        let mut ids = Vec::new();
        for _ in 0..3 {
            ids.push(
                filters
                    .add_filter(EthFilter::Logs(Box::new(LogsFilter {
                        blocks: api.new_block_notifications(),
                        storage: api.storage_info(),
                        filter: FilteredParams::new(Some(Filter::default())),
                        historic: None,
                        historic_blocks: Default::default(),
                    })))
                    .await,
            );
        }
        let block_id = filters.add_filter(EthFilter::Blocks(api.new_block_notifications())).await;
        // Expire all filters before polling, without a wall-clock sleep or eviction race.
        let expired = Instant::now() - Duration::from_secs(1);
        for (_, deadline) in filters.active_filters.lock().await.values_mut() {
            *deadline = expired;
        }

        assert_eq!(filters.get_log_filter(&ids[0]).await, Some(Filter::default()));
        filters.get_filter_changes(&ids[1]).await;
        assert!(filters.get_log_filter(&block_id).await.is_none());
        assert!(filters.get_log_filter("missing").await.is_none());
        filters.evict().await;

        let active = filters.active_filters.lock().await;
        assert_eq!(active.len(), 2);
        for id in &ids[..2] {
            assert!(active.get(id).unwrap().1 > expired);
        }
        assert!(!active.contains_key(&ids[2]));
        assert!(!active.contains_key(&block_id));
    }

    // A filter installed before a block's notification gets the block's logs as history, so an
    // unwind still returns their removals, whether the notification arrives in the first poll or
    // a later one.
    #[tokio::test(flavor = "multi_thread")]
    async fn historic_logs_keep_removals_of_unwound_blocks() {
        let (api, _handle) = spawn(NodeConfig::test()).await;
        let hash = B256::with_last_byte(1);
        let log = Log { block_hash: Some(hash), block_number: Some(1), ..Default::default() };
        let removed = Log { removed: true, ..log.clone() };
        let unwind = [
            ChainNotification::Block(NewBlockNotification { hash, header: Default::default() }),
            ChainNotification::RemovedLogs(Arc::new(vec![removed.clone()])),
        ];

        for notify_before_first_poll in [true, false] {
            let (tx, blocks) = futures::channel::mpsc::unbounded();
            let mut filter = LogsFilter {
                blocks,
                storage: api.storage_info(),
                filter: FilteredParams::new(Some(Filter::default())),
                historic: Some(vec![log.clone()]),
                historic_blocks: Default::default(),
            };
            let expected = if notify_before_first_poll {
                for notification in &unwind {
                    tx.unbounded_send(notification.clone()).unwrap();
                }
                vec![log.clone(), removed.clone()]
            } else {
                let logs = futures::future::poll_fn(|cx| Poll::Ready(filter.poll(cx))).await;
                assert_eq!(logs, vec![log.clone()]);
                for notification in &unwind {
                    tx.unbounded_send(notification.clone()).unwrap();
                }
                vec![removed.clone()]
            };
            let logs = futures::future::poll_fn(|cx| Poll::Ready(filter.poll(cx))).await;
            assert_eq!(logs, expected, "{notify_before_first_poll}");
        }
    }
}
