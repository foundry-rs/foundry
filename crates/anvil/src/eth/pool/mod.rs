//! # Transaction Pool implementation
//!
//! The transaction pool is responsible for managing a set of transactions that can be included in
//! upcoming blocks.
//!
//! The main task of the pool is to prepare an ordered list of transactions that are ready to be
//! included in a new block.
//!
//! Each imported block can affect the validity of transactions already in the pool.
//! The miner expects the most up-to-date transactions when attempting to create a new block.
//! After being included in a block, a transaction should be removed from the pool, this process is
//! called _pruning_ and due to separation of concerns is triggered externally.
//! The pool essentially performs following services:
//!   * import transactions
//!   * order transactions
//!   * provide ordered set of transactions that are ready for inclusion
//!   * prune transactions
//!
//! Each transaction in the pool contains markers that it _provides_ or _requires_. This property is
//! used to determine whether it can be included in a block (transaction is ready) or whether it
//! still _requires_ other transactions to be mined first (transaction is pending).
//! A transaction is associated with the nonce of the account it's sent from. A unique identifying
//! marker for a transaction is therefore the pair `(nonce + account)`. An incoming transaction with
//! a `nonce > nonce on chain` will _require_ `(nonce -1, account)` first, before it is ready to be
//! included in a block.
//!
//! This implementation is adapted from <https://github.com/paritytech/substrate/tree/master/client/transaction-pool>

use crate::{
    eth::{
        backend::executor::is_expired,
        error::PoolError,
        fees::FeeManager,
        pool::transactions::{
            PendingPoolTransaction, PendingTransactions, PoolTransaction, ReadyTransactions,
            TransactionsIterator, TxMarker, to_marker,
        },
    },
    mem::storage::MinedBlockOutcome,
};
use alloy_consensus::Transaction;
use alloy_primitives::{
    Address, TxHash, U256,
    map::{AddressMap, HashSet},
};
use alloy_rpc_types::txpool::TxpoolStatus;
use anvil_core::eth::transaction::PendingTransaction;
use foundry_primitives::FoundryTxEnvelope;
use futures::channel::mpsc::{Receiver, Sender, channel};
use parking_lot::{Mutex, RwLock};
use std::{cmp::Ordering, collections::VecDeque, fmt, sync::Arc, time::Duration};

#[cfg(feature = "base")]
use alloy_consensus::Typed2718;

#[cfg(any(feature = "base", feature = "optimism"))]
use op_alloy_consensus::DEPOSIT_TX_TYPE_ID;

pub mod transactions;

/// How long mining waits before it selects skipped not-yet-valid transactions again.
pub const NOT_YET_VALID_RETRY_DELAY: Duration = Duration::from_secs(1);

/// Transaction pool that performs validation.
pub struct Pool<T> {
    /// processes all pending transactions
    inner: RwLock<PoolInner<T>>,
    /// listeners for new ready transactions
    transaction_listener: Mutex<Vec<ReadyListener>>,
    /// source of the base fee that ready transactions are ranked at.
    fees: Option<FeeManager>,
}

struct ReadyListener {
    sender: Sender<TxHash>,
    close_on_full: bool,
}

/// An independent snapshot of a transaction pool.
#[derive(Debug)]
pub(crate) struct PoolSnapshot<T> {
    inner: PoolInner<T>,
}

impl<T> Default for Pool<T> {
    fn default() -> Self {
        Self {
            inner: RwLock::new(PoolInner::default()),
            transaction_listener: Default::default(),
            fees: None,
        }
    }
}

// == impl Pool ==

impl<T> Pool<T> {
    /// Creates a pool that ranks ready transactions at the base fee of the given fee manager.
    pub fn new(fees: FeeManager) -> Self {
        Self { fees: Some(fees), ..Default::default() }
    }

    /// Returns the base fee of the next block.
    fn base_fee(&self) -> u64 {
        self.fees.as_ref().map_or(0, FeeManager::base_fee)
    }

    /// Returns an independent snapshot of the pool.
    pub(crate) fn snapshot(&self) -> PoolSnapshot<T> {
        let pool = self.inner.read();
        PoolSnapshot {
            inner: PoolInner {
                ready_transactions: pool.ready_transactions.snapshot(),
                pending_transactions: pool.pending_transactions.snapshot(),
            },
        }
    }

    /// Restores the pool to a previous snapshot.
    pub(crate) fn restore(&self, snapshot: PoolSnapshot<T>) {
        let ready = {
            let mut pool = self.inner.write();
            *pool = snapshot.inner;
            pool.ready_transactions(self.base_fee()).map(|tx| tx.hash()).collect::<Vec<_>>()
        };
        for hash in ready {
            self.notify_listener(hash);
        }
    }

    /// Returns an iterator that yields all transactions that are currently ready
    pub fn ready_transactions(&self) -> TransactionsIterator<T> {
        self.inner.read().ready_transactions(self.base_fee())
    }

    /// Returns the ready transactions from `sender`, in no particular order.
    ///
    /// Unlike [`Self::ready_transactions`], this neither copies nor ranks the rest of the pool.
    pub fn ready_transactions_by_sender(&self, sender: Address) -> Vec<Arc<PoolTransaction<T>>> {
        self.inner.read().ready_transactions_by_sender(sender)
    }

    /// Returns the ready transactions that can pay the next block's fees, in mining order.
    ///
    /// A transaction whose fee cap is below the next block's base fee or blob base fee waits in
    /// the pool for a lower one, like its sender's later transactions.
    pub fn mineable_transactions(&self) -> impl Iterator<Item = Arc<PoolTransaction<T>>>
    where
        T: Transaction,
    {
        let base_fee = self.base_fee() as u128;
        let blob_base_fee = self.fees.as_ref().map_or(0, FeeManager::base_fee_per_blob_gas);
        let mut underpriced = HashSet::<TxMarker>::default();
        self.ready_transactions().filter(move |tx| {
            let transaction = &tx.pending_transaction.transaction;
            #[cfg(any(feature = "base", feature = "optimism"))]
            if transaction.ty() == DEPOSIT_TX_TYPE_ID {
                return true;
            }
            if transaction.max_fee_per_gas() < base_fee
                || transaction.max_fee_per_blob_gas().is_some_and(|fee| fee < blob_base_fee)
                || tx.requires.iter().any(|marker| underpriced.contains(marker))
            {
                underpriced.extend(tx.provides.iter().cloned());
                return false;
            }
            true
        })
    }

    /// Returns all transactions that are not ready to be included in a block yet
    pub fn pending_transactions(&self) -> Vec<Arc<PoolTransaction<T>>> {
        self.inner.read().pending_transactions.transactions().collect()
    }

    /// Returns every ready and queued transaction.
    #[cfg(feature = "base")]
    pub fn all_transactions(&self) -> Vec<Arc<PoolTransaction<T>>> {
        let pool = self.inner.read();
        pool.pending_transactions
            .transactions()
            .chain(pool.ready_transactions(self.base_fee()))
            .collect()
    }

    /// Returns the number of tx that are ready and queued for further execution
    pub fn txpool_status(&self) -> TxpoolStatus {
        // Note: naming differs here compared to geth's `TxpoolStatus`
        let pool = self.inner.read();
        let pending: u64 = pool.ready_transactions.len().try_into().unwrap_or(0);
        let queued: u64 = pool.pending_transactions.len().try_into().unwrap_or(0);
        TxpoolStatus { pending, queued }
    }

    /// Adds a new transaction listener to the pool that gets notified about every new ready
    /// transaction
    pub fn add_ready_listener(&self) -> Receiver<TxHash> {
        self.add_ready_listener_with_policy(false)
    }

    /// Adds a subscription listener that closes instead of dropping notifications on overflow.
    pub(crate) fn add_ready_subscription_listener(&self) -> Receiver<TxHash> {
        self.add_ready_listener_with_policy(true)
    }

    fn add_ready_listener_with_policy(&self, close_on_full: bool) -> Receiver<TxHash> {
        const TX_LISTENER_BUFFER_SIZE: usize = 2048;
        let (tx, rx) = channel(TX_LISTENER_BUFFER_SIZE);
        self.transaction_listener.lock().push(ReadyListener { sender: tx, close_on_full });
        rx
    }

    /// Returns true if this pool already contains the transaction
    pub fn contains(&self, tx_hash: &TxHash) -> bool {
        self.inner.read().contains(tx_hash)
    }

    /// Returns true if this pool contains a transaction from `sender` with `nonce`.
    pub fn contains_sender_nonce(&self, sender: Address, nonce: u64) -> bool
    where
        T: Transaction,
    {
        self.inner
            .read()
            .transactions_by_sender(sender)
            .any(|tx| tx.pending_transaction.nonce() == nonce)
    }

    /// Returns a transaction from `sender` that provides exactly `markers`.
    #[cfg(feature = "base")]
    pub fn transaction_with_markers(
        &self,
        sender: Address,
        markers: &[TxMarker],
    ) -> Option<Arc<PoolTransaction<T>>> {
        self.inner.read().transactions_by_sender(sender).find(|tx| tx.provides == markers)
    }

    /// Removes all transactions from the pool
    pub fn clear(&self) {
        let mut pool = self.inner.write();
        pool.clear();
    }

    /// Removes the given transactions from the pool and queues the ready transactions that depend
    /// on them until their missing nonces are provided again.
    pub fn remove_invalid(&self, tx_hashes: Vec<TxHash>) -> Vec<Arc<PoolTransaction<T>>>
    where
        T: Transaction + Clone,
    {
        self.inner.write().remove_invalid(tx_hashes)
    }

    /// Remove transactions by sender
    pub fn remove_transactions_by_address(&self, sender: Address) -> Vec<Arc<PoolTransaction<T>>> {
        self.inner.write().remove_transactions_by_address(sender)
    }

    /// Removes a single transaction from the pool
    ///
    /// **Note**: this will also drop any transaction that depend on the `tx`
    pub fn drop_transaction(&self, tx: TxHash) -> Option<Arc<PoolTransaction<T>>> {
        trace!(target: "txpool", "Dropping transaction: [{:?}]", tx);
        let removed = {
            let mut pool = self.inner.write();
            let mut removed = pool.ready_transactions.remove_with_markers(vec![tx], None);
            let invalidated = removed.iter().flat_map(|tx| tx.provides.iter().cloned());
            removed.extend(pool.pending_transactions.remove_with_dependents(vec![tx], invalidated));
            removed
        };
        trace!(target: "txpool", "Dropped transactions: {:?}", removed.iter().map(|tx| tx.hash()).collect::<Vec<_>>());

        removed.into_iter().find(|t| *t.pending_transaction.hash() == tx)
    }

    /// Notifies listeners if the transaction was added to the ready queue.
    fn notify_ready(&self, tx: &AddedTransaction<T>) {
        if let AddedTransaction::Ready(ready) = tx {
            self.notify_listener(ready.hash);
            for promoted in ready.promoted.iter().copied() {
                self.notify_listener(promoted);
            }
        }
    }

    /// notifies all listeners about the transaction
    fn notify_listener(&self, hash: TxHash) {
        let mut listener = self.transaction_listener.lock();
        // this is basically a retain but with mut reference
        for n in (0..listener.len()).rev() {
            let mut listener_tx = listener.swap_remove(n);
            let retain = match listener_tx.sender.try_send(hash) {
                Ok(()) => true,
                Err(e) => {
                    if e.is_full() {
                        warn!(
                            target: "txpool",
                            "[{:?}] Failed to send tx notification because channel is full",
                            hash,
                        );
                        !listener_tx.close_on_full
                    } else {
                        false
                    }
                }
            };
            if retain {
                listener.push(listener_tx)
            }
        }
    }
}

impl<T: Clone> Pool<T> {
    /// Returns the _pending_ transaction for that `hash` if it exists in the mempool
    pub fn get_transaction(&self, hash: TxHash) -> Option<PendingTransaction<T>> {
        self.inner.read().get_transaction(hash)
    }
}

impl<T: Transaction + Clone> Pool<T> {
    /// Invoked when a set of transactions ([Self::ready_transactions()]) was executed.
    ///
    /// This will remove the transactions from the pool.
    ///
    /// Returns after how long mining should select the ready transactions again, if at all: right
    /// away when the block left some behind, e.g. because it hit `max_transactions` or ran out of
    /// gas, or priced out a transaction that can pay the next block, and after
    /// [`NOT_YET_VALID_RETRY_DELAY`] when it skipped not-yet-valid transactions.
    pub fn on_mined_block(&self, outcome: MinedBlockOutcome<T>) -> Option<Duration> {
        let MinedBlockOutcome {
            block_number,
            included,
            stale,
            invalid,
            not_yet_valid,
            account_nonces,
            base_fee,
            blob_base_fee,
            ..
        } = outcome;
        // Requiring txs to leave the pool keeps this retry from mining empty blocks for txs that
        // can never be included. Not-yet-valid txs and their dependents are retried after a delay
        // instead.
        let made_progress = !included.is_empty() || !stale.is_empty() || !invalid.is_empty();

        // remove invalid transactions from the pool
        self.remove_invalid(invalid.into_iter().map(|tx| tx.hash()).collect());

        // Execution can consume nonces without a sender transaction, e.g. through EIP-7702. The
        // included transactions are pruned with the mined markers below.
        let mined = included.iter().map(|tx| tx.hash()).collect();
        self.prune_account_nonces_except(&account_nonces, &mined);

        // Prune mined and stale markers; both are satisfied by the resulting state.
        let res = self.prune_markers(
            block_number,
            included.into_iter().chain(stale).flat_map(|tx| tx.provides.clone()),
        );
        trace!(target: "txpool", "pruned transaction markers {:?}", res);

        if !not_yet_valid.is_empty() {
            // Let time advance, or the fork recover, before the next attempt.
            return Some(NOT_YET_VALID_RETRY_DELAY);
        }
        // A transaction priced out of this block that can pay the next one is retried too. It
        // can't loop on empty blocks: the next block either includes it or still doesn't price
        // it out.
        let mut mineable = self.mineable_transactions();
        let retry = if made_progress {
            mineable.next().is_some()
        } else {
            mineable.any(|tx| {
                let transaction = &tx.pending_transaction.transaction;
                #[cfg(any(feature = "base", feature = "optimism"))]
                if transaction.ty() == DEPOSIT_TX_TYPE_ID {
                    return false;
                }
                transaction.max_fee_per_gas() < base_fee as u128
                    || transaction.max_fee_per_blob_gas().is_some_and(|fee| fee < blob_base_fee)
            })
        };
        retry.then_some(Duration::ZERO)
    }

    /// Removes ready transactions for the given iterator of identifying markers.
    ///
    /// For each marker we can remove transactions in the pool that either provide the marker
    /// directly or are a dependency of the transaction associated with that marker.
    pub fn prune_markers(
        &self,
        block_number: u64,
        markers: impl IntoIterator<Item = TxMarker>,
    ) -> PruneResult<T> {
        debug!(target: "txpool", ?block_number, "pruning transactions");
        let res = self.inner.write().prune_markers(markers);
        for tx in &res.promoted {
            self.notify_ready(tx);
        }
        res
    }

    /// Drops transactions below the given account nonces and promotes those at them.
    ///
    /// Nonces can move without a pool transaction, e.g. through EIP-7702 or `anvil_setNonce`.
    pub fn prune_account_nonces(&self, nonces: &AddressMap<u64>) {
        self.prune_account_nonces_except(nonces, &HashSet::default());
    }

    /// Like [`Self::prune_account_nonces`], but leaves the transactions in `mined` to the caller.
    ///
    /// Each mined transaction comes after the ready transactions it requires in its block, so
    /// pruning its markers only takes mined transactions and the stale ones this already removed.
    fn prune_account_nonces_except(&self, nonces: &AddressMap<u64>, mined: &HashSet<TxHash>) {
        if nonces.is_empty() {
            return;
        }
        let res = self.inner.write().prune_account_nonces(nonces, mined);
        for tx in &res.promoted {
            self.notify_ready(tx);
        }
    }

    /// Adds a new transaction to the pool
    pub fn add_transaction(
        &self,
        tx: PoolTransaction<T>,
    ) -> Result<AddedTransaction<T>, PoolError> {
        let added = self.inner.write().add_transaction(tx)?;
        self.notify_ready(&added);
        Ok(added)
    }

    /// Updates the sender's transactions after its account nonce was set to `nonce`.
    ///
    /// Ready transactions above the account nonce that do not depend on a pooled transaction are
    /// linked to their pooled predecessor or queued, and queued transactions at or below the new
    /// nonce become ready.
    pub fn set_sender_nonce(&self, sender: Address, nonce: u64)
    where
        T: Clone,
    {
        let promoted = self.inner.write().set_sender_nonce(sender, nonce);
        for tx in &promoted {
            self.notify_ready(tx);
        }
    }
}

#[cfg(feature = "base")]
impl<T: Transaction + Clone> Pool<T> {
    /// Removes every transaction with the given EIP-2718 type.
    pub fn clear_transaction_type(&self, tx_type: u8) -> Vec<Arc<PoolTransaction<T>>> {
        let hashes = self
            .all_transactions()
            .into_iter()
            .filter_map(|tx| {
                (tx.pending_transaction.transaction.ty() == tx_type).then_some(tx.hash())
            })
            .collect();
        self.remove_invalid(hashes)
    }
}

impl Pool<FoundryTxEnvelope> {
    /// Adds the ready transactions that expired by the mined block to its invalid ones. A block
    /// skips a transaction priced out of it without executing it, so it would never drop it.
    pub fn add_expired_transactions(&self, outcome: &mut MinedBlockOutcome<FoundryTxEnvelope>) {
        let number = U256::from(outcome.block_number);
        let timestamp = U256::from(outcome.timestamp);
        // Avoid copying and ranking the ready pool when nothing has expired.
        let ready = {
            let pool = self.inner.read();
            if !pool.ready_transactions.any(|tx| is_expired(tx, number, timestamp)) {
                return;
            }
            pool.ready_transactions(self.base_fee())
        };
        let handled = outcome
            .included
            .iter()
            .chain(&outcome.stale)
            .chain(&outcome.invalid)
            .map(|tx| tx.hash())
            .collect::<HashSet<_>>();
        outcome.invalid.extend(
            ready.filter(|tx| !handled.contains(&tx.hash()) && is_expired(tx, number, timestamp)),
        );
    }
}

/// A Transaction Pool
///
/// Contains all transactions that are ready to be executed
#[derive(Debug)]
struct PoolInner<T> {
    ready_transactions: ReadyTransactions<T>,
    pending_transactions: PendingTransactions<T>,
}

impl<T> Default for PoolInner<T> {
    fn default() -> Self {
        Self { ready_transactions: Default::default(), pending_transactions: Default::default() }
    }
}

// == impl PoolInner ==

impl<T> PoolInner<T> {
    /// Returns an iterator over transactions that are ready.
    fn ready_transactions(&self, base_fee: u64) -> TransactionsIterator<T> {
        self.ready_transactions.get_transactions(base_fee)
    }

    /// Clears
    fn clear(&mut self) {
        self.ready_transactions.clear();
        self.pending_transactions.clear();
    }

    /// Returns an iterator over all transactions in the pool filtered by the sender
    pub fn transactions_by_sender(
        &self,
        sender: Address,
    ) -> impl Iterator<Item = Arc<PoolTransaction<T>>> + '_ {
        let pending_txs = self
            .pending_transactions
            .transactions()
            .filter(move |tx| tx.pending_transaction.sender().eq(&sender));

        pending_txs.chain(self.ready_transactions_by_sender(sender))
    }

    /// Returns the ready transactions from `sender`, in no particular order.
    fn ready_transactions_by_sender(&self, sender: Address) -> Vec<Arc<PoolTransaction<T>>> {
        self.ready_transactions.select(|tx| *tx.pending_transaction.sender() == sender)
    }

    /// Returns true if this pool already contains the transaction
    fn contains(&self, tx_hash: &TxHash) -> bool {
        self.pending_transactions.contains(tx_hash) || self.ready_transactions.contains(tx_hash)
    }

    /// Remove the given transactions from the pool
    fn remove_invalid(&mut self, tx_hashes: Vec<TxHash>) -> Vec<Arc<PoolTransaction<T>>>
    where
        T: Transaction + Clone,
    {
        // early exit in case there is no invalid transactions.
        if tx_hashes.is_empty() {
            return vec![];
        }
        trace!(target: "txpool", "Removing invalid transactions: {:?}", tx_hashes);

        let (mut removed, dependents) = self
            .ready_transactions
            .remove_with_markers(tx_hashes.clone(), None)
            .into_iter()
            .partition::<Vec<_>, _>(|tx| tx_hashes.contains(&tx.hash()));
        removed.extend(self.pending_transactions.remove(tx_hashes));

        // Demote ready dependents instead of dropping them: they wait behind the gap until a
        // replacement provides the missing nonce.
        for tx in dependents {
            if let Err(err) = self.add_transaction((*tx).clone()) {
                warn!(target: "txpool", ?err, "failed to queue transaction [{:?}]", tx.hash());
            }
        }

        trace!(target: "txpool", "Removed invalid transactions: {:?}", removed.iter().map(|tx| tx.hash()).collect::<Vec<_>>());

        removed
    }

    /// Remove transactions by sender address
    fn remove_transactions_by_address(&mut self, sender: Address) -> Vec<Arc<PoolTransaction<T>>> {
        let tx_hashes =
            self.transactions_by_sender(sender).map(move |tx| tx.hash()).collect::<Vec<TxHash>>();

        if tx_hashes.is_empty() {
            return vec![];
        }

        trace!(target: "txpool", "Removing transactions: {:?}", tx_hashes);

        let mut removed = self.ready_transactions.remove_with_markers(tx_hashes.clone(), None);
        removed.extend(self.pending_transactions.remove(tx_hashes));

        trace!(target: "txpool", "Removed transactions: {:?}", removed.iter().map(|tx| tx.hash()).collect::<Vec<_>>());

        removed
    }
}

impl<T: Clone> PoolInner<T> {
    /// checks both pools for the matching transaction
    ///
    /// Returns `None` if the transaction does not exist in the pool
    fn get_transaction(&self, hash: TxHash) -> Option<PendingTransaction<T>> {
        if let Some(pending) = self.pending_transactions.get(&hash) {
            return Some(pending.transaction.pending_transaction.clone());
        }
        Some(
            self.ready_transactions.get(&hash)?.transaction.transaction.pending_transaction.clone(),
        )
    }
}

impl<T: Transaction> PoolInner<T> {
    fn add_transaction(
        &mut self,
        tx: PoolTransaction<T>,
    ) -> Result<AddedTransaction<T>, PoolError> {
        if self.contains(&tx.hash()) {
            debug!(target: "txpool", "[{:?}] Already imported", tx.hash());
            return Err(PoolError::AlreadyImported(tx.hash()));
        }

        let tx = PendingPoolTransaction::new(tx, self.ready_transactions.provided_markers());
        trace!(target: "txpool", "[{:?}] ready={}", tx.transaction.hash(), tx.is_ready());

        // If all markers are not satisfied import to future
        if !tx.is_ready() {
            let hash = tx.transaction.hash();
            self.pending_transactions.add_transaction(tx)?;
            return Ok(AddedTransaction::Pending { hash });
        }
        self.add_ready_transaction(tx)
    }

    /// Adds the transaction to the ready queue
    fn add_ready_transaction(
        &mut self,
        tx: PendingPoolTransaction<T>,
    ) -> Result<AddedTransaction<T>, PoolError> {
        let hash = tx.transaction.hash();
        trace!(target: "txpool", "adding ready transaction [{:?}]", hash);
        let mut ready = ReadyTransaction::new(hash);

        let mut tx_queue = VecDeque::from([tx]);
        // tracks whether we're processing the given `tx`
        let mut is_new_tx = true;

        // take first transaction from the list
        while let Some(current_tx) = tx_queue.pop_front() {
            // also add the transaction that the current transaction unlocks
            tx_queue.extend(
                self.pending_transactions.mark_and_unlock(&current_tx.transaction.provides),
            );

            let current_hash = current_tx.transaction.hash();
            // try to add the transaction to the ready pool
            match self.ready_transactions.add_transaction(current_tx) {
                Ok(replaced_transactions) => {
                    if !is_new_tx {
                        ready.promoted.push(current_hash);
                    }
                    // tx removed from ready pool
                    ready.removed.extend(replaced_transactions);
                }
                Err(err) => {
                    // failed to add transaction
                    if is_new_tx {
                        debug!(target: "txpool", "[{:?}] Failed to add tx: {:?}", current_hash,
        err);
                        return Err(err);
                    }
                    ready.discarded.push(current_hash);
                }
            }
            is_new_tx = false;
        }

        // check for a cycle where importing a transaction resulted in pending transactions to be
        // added while removing current transaction. in which case we move this transaction back to
        // the pending queue
        if ready.removed.iter().any(|tx| *tx.hash() == hash) {
            self.ready_transactions.remove_with_markers(ready.promoted.clone(), None);
            return Err(PoolError::CyclicTransaction);
        }

        Ok(AddedTransaction::Ready(ready))
    }

    /// See [`Pool::set_sender_nonce`].
    fn set_sender_nonce(&mut self, sender: Address, nonce: u64) -> Vec<AddedTransaction<T>>
    where
        T: Clone,
    {
        // A pooled deposit provides the nonce 0 marker and advances the account nonce by one, so
        // it stands in for the predecessor of the transaction right above the account nonce. A
        // stale transaction at nonce 0 provides the same marker but does not.
        let deposit = to_marker(0, sender);
        let deposit_pooled = self.has_pooled_deposit(sender);
        // A ready transaction above the account nonce is only valid while it depends on the
        // pooled transaction of the previous nonce, and a link to a deposit only holds for the
        // account nonce it was made for.
        let reopened = self
            .ready_transactions
            .get_transactions(0)
            .filter(|tx| {
                let tx_nonce = tx.pending_transaction.nonce();
                *tx.pending_transaction.sender() == sender
                    && tx.provides == [to_marker(tx_nonce, sender)]
                    && (tx_nonce > nonce
                        && self.ready_transactions.get(&tx.hash()).is_some_and(|ready| {
                            ready.requires_offset == ready.transaction.transaction.requires.len()
                        })
                        || deposit_pooled && tx.requires == std::slice::from_ref(&deposit))
            })
            .collect::<Vec<_>>();
        let mut queued = Vec::new();
        for tx in reopened {
            // Link it to its pooled predecessor in place, keeping its arrival order.
            let tx_nonce = tx.pending_transaction.nonce();
            let previous = to_marker(tx_nonce.saturating_sub(1), sender);
            let predecessor = if tx_nonce <= nonce {
                None
            } else if self.ready_transactions.provided_markers().contains_key(&previous) {
                Some(previous)
            } else if deposit_pooled && tx_nonce == nonce + 1 {
                Some(deposit.clone())
            } else {
                queued.push(tx.hash());
                continue;
            };
            self.ready_transactions.relink(&tx.hash(), predecessor);
        }
        for tx in self.ready_transactions.remove_with_markers(queued, None) {
            let requires = vec![to_marker(tx.pending_transaction.nonce() - 1, sender)];
            if let Err(err) = self.add_transaction(PoolTransaction { requires, ..(*tx).clone() }) {
                warn!(target: "txpool", ?err, "failed to re-add transaction [{:?}]", tx.hash());
            }
        }

        // Release the queued transactions the new nonce no longer waits for: the next one, and
        // stale ones below it, which the caller prunes first.
        let mut markers = self
            .pending_transactions
            .transactions()
            .filter(|tx| {
                let tx_nonce = tx.pending_transaction.nonce();
                *tx.pending_transaction.sender() == sender
                    && tx.provides == [to_marker(tx_nonce, sender)]
                    && tx_nonce <= nonce
            })
            .flat_map(|tx| tx.requires.clone())
            .collect::<Vec<_>>();
        markers.extend(nonce.checked_sub(1).map(|prev_nonce| to_marker(prev_nonce, sender)));
        let unlocked = self.pending_transactions.mark_and_unlock(&markers);
        unlocked
            .into_iter()
            .filter_map(|tx| {
                let hash = tx.transaction.hash();
                self.add_ready_transaction(tx)
                    .inspect_err(
                        |err| warn!(target: "txpool", ?err, "failed to promote tx [{hash:?}]"),
                    )
                    .ok()
            })
            .collect()
    }

    /// Returns true if the pool holds a deposit from `sender`.
    #[cfg_attr(not(any(feature = "base", feature = "optimism")), allow(unused_variables))]
    fn has_pooled_deposit(&self, sender: Address) -> bool {
        #[cfg(any(feature = "base", feature = "optimism"))]
        if let Some(hash) = self.ready_transactions.provided_markers().get(&to_marker(0, sender)) {
            return self
                .ready_transactions
                .get(hash)
                .is_some_and(|tx| tx.transaction.transaction.tx_type() == DEPOSIT_TX_TYPE_ID);
        }
        false
    }

    /// Prunes the transactions that provide the given markers
    ///
    /// This will effectively remove those transactions that satisfy the markers and transactions
    /// from the pending queue might get promoted to if the markers unlock them.
    pub fn prune_markers(&mut self, markers: impl IntoIterator<Item = TxMarker>) -> PruneResult<T> {
        let mut imports = vec![];
        let mut pruned = vec![];

        for marker in markers {
            // mark as satisfied and store the transactions that got unlocked
            imports.extend(self.pending_transactions.mark_and_unlock(Some(&marker)));
            // prune transactions
            pruned.extend(self.ready_transactions.prune_tags(marker.clone()));
        }

        let mut promoted = vec![];
        let mut failed = vec![];
        for tx in imports {
            let hash = tx.transaction.hash();
            match self.add_ready_transaction(tx) {
                Ok(res) => promoted.push(res),
                Err(e) => {
                    warn!(target: "txpool", "Failed to promote tx [{:?}] : {:?}", hash, e);
                    failed.push(hash)
                }
            }
        }

        PruneResult { pruned, failed, promoted }
    }

    /// Drops transactions below the account nonce and promotes the queued transaction at it.
    ///
    /// A stale ready transaction is pruned like a mined one, so its dependents don't wait for it.
    /// Custom nonce lanes and deposits don't follow the account nonce, and transactions in `mined`
    /// are left in place.
    fn prune_account_nonces(
        &mut self,
        nonces: &AddressMap<u64>,
        mined: &HashSet<TxHash>,
    ) -> PruneResult<T>
    where
        T: Clone,
    {
        let mut stale = Vec::new();
        let mut markers = Vec::new();
        let stale_ready = self.ready_transactions.select(|tx| {
            let transaction = &tx.pending_transaction;
            #[cfg(any(feature = "base", feature = "optimism"))]
            if transaction.transaction.ty() == DEPOSIT_TX_TYPE_ID {
                return false;
            }
            let sender = *transaction.sender();
            let nonce = transaction.nonce();
            nonces.get(&sender).is_some_and(|&state_nonce| nonce < state_nonce)
                && tx.provides == [to_marker(nonce, sender)]
                && !mined.contains(&tx.hash())
        });
        for tx in stale_ready {
            // Unlink it first, so pruning doesn't also take its unmined predecessors, such as a
            // deposit.
            self.ready_transactions.relink(&tx.hash(), None);
            markers.extend(tx.provides.iter().cloned());
        }
        for tx in self.pending_transactions.transactions() {
            let sender = *tx.pending_transaction.sender();
            let nonce = tx.pending_transaction.nonce();
            if let Some(&state_nonce) = nonces.get(&sender)
                && tx.provides == [to_marker(nonce, sender)]
            {
                match nonce.cmp(&state_nonce) {
                    Ordering::Less => stale.push(tx.hash()),
                    Ordering::Equal => markers.extend(tx.requires.iter().cloned()),
                    Ordering::Greater => {}
                }
            }
        }
        // Keep the successors of stale transactions; the one at the account nonce is promoted.
        self.pending_transactions.remove(stale);
        self.prune_markers(markers)
    }
}

/// Represents the outcome of a prune
pub struct PruneResult<T> {
    /// a list of added transactions that a pruned marker satisfied
    pub promoted: Vec<AddedTransaction<T>>,
    /// all transactions that  failed to be promoted and now are discarded
    pub failed: Vec<TxHash>,
    /// all transactions that were pruned from the ready pool
    pub pruned: Vec<Arc<PoolTransaction<T>>>,
}

impl<T> fmt::Debug for PruneResult<T> {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(fmt, "PruneResult {{ ")?;
        write!(
            fmt,
            "promoted: {:?}, ",
            self.promoted.iter().map(|tx| *tx.hash()).collect::<Vec<_>>()
        )?;
        write!(fmt, "failed: {:?}, ", self.failed)?;
        write!(
            fmt,
            "pruned: {:?}, ",
            self.pruned.iter().map(|tx| *tx.pending_transaction.hash()).collect::<Vec<_>>()
        )?;
        write!(fmt, "}}")?;
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct ReadyTransaction<T> {
    /// the hash of the submitted transaction
    hash: TxHash,
    /// transactions promoted to the ready queue
    promoted: Vec<TxHash>,
    /// transaction that failed and became discarded
    discarded: Vec<TxHash>,
    /// Transactions removed from the Ready pool
    removed: Vec<Arc<PoolTransaction<T>>>,
}

impl<T> ReadyTransaction<T> {
    pub fn new(hash: TxHash) -> Self {
        Self {
            hash,
            promoted: Default::default(),
            discarded: Default::default(),
            removed: Default::default(),
        }
    }
}

#[derive(Clone, Debug)]
pub enum AddedTransaction<T> {
    /// transaction was successfully added and being processed
    Ready(ReadyTransaction<T>),
    /// Transaction was successfully added but not yet queued for processing
    Pending {
        /// the hash of the submitted transaction
        hash: TxHash,
    },
}

impl<T> AddedTransaction<T> {
    pub const fn hash(&self) -> &TxHash {
        match self {
            Self::Ready(tx) => &tx.hash,
            Self::Pending { hash } => hash,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::{SignableTransaction, TxEnvelope, TxLegacy};
    use alloy_primitives::Signature;
    use futures::StreamExt;
    use std::task::{Context, Poll, Waker};

    #[test]
    fn subscription_listener_closes_on_overflow_without_closing_ordinary_listener() {
        let pool = Pool::<()>::default();
        let mut ordinary = pool.add_ready_listener();
        let mut subscription = pool.add_ready_subscription_listener();
        let hashes = (0..4_096).map(|index| TxHash::from(U256::from(index))).collect::<Vec<_>>();

        // Overflow both listeners without draining either.
        for &hash in &hashes {
            pool.notify_listener(hash);
        }

        let mut cx = Context::from_waker(Waker::noop());
        let mut expected = Vec::new();
        while let Poll::Ready(Some(hash)) = ordinary.poll_next_unpin(&mut cx) {
            expected.push(hash);
        }
        assert!(!expected.is_empty());
        assert!(expected.len() < hashes.len());
        assert_eq!(expected, hashes[..expected.len()]);
        assert_eq!(ordinary.poll_next_unpin(&mut cx), Poll::Pending);

        let mut received = Vec::new();
        while let Poll::Ready(Some(hash)) = subscription.poll_next_unpin(&mut cx) {
            received.push(hash);
        }
        assert_eq!(received, expected);
        assert_eq!(subscription.poll_next_unpin(&mut cx), Poll::Ready(None));

        let hash = TxHash::from(U256::MAX);
        pool.notify_listener(hash);
        assert_eq!(ordinary.poll_next_unpin(&mut cx), Poll::Ready(Some(hash)));
    }

    #[test]
    fn account_nonces_drop_stale_and_promote_queued_transactions() {
        let pool = Pool::default();
        let sender = Address::with_last_byte(1);
        let add = |nonce, requires, provides| {
            let transaction = TxEnvelope::Legacy(
                TxLegacy { nonce, ..Default::default() }.into_signed(Signature::test_signature()),
            );
            let mut tx =
                PoolTransaction::new(PendingTransaction::with_impersonated(transaction, sender));
            tx.requires = requires;
            tx.provides = provides;
            *pool.add_transaction(tx).unwrap().hash()
        };
        // Nonce 2 waits for nonce 1, which is not in the pool, and nonce 3 waits for nonce 2.
        let stale = add(2, vec![to_marker(1, sender)], vec![to_marker(2, sender)]);
        let next = add(3, vec![to_marker(2, sender)], vec![to_marker(3, sender)]);
        // Custom lanes are left alone.
        let lane = add(1, vec![b"lane:0".to_vec()], vec![b"lane:1".to_vec()]);
        let ready_stale = add(0, vec![], vec![to_marker(0, sender)]);
        let mut ready = pool.add_ready_listener();

        pool.prune_account_nonces(&[(sender, 3)].into_iter().collect());

        assert!(!pool.contains(&stale));
        assert!(pool.contains(&lane));
        assert!(!pool.contains(&ready_stale));
        assert_eq!(pool.txpool_status(), TxpoolStatus { pending: 1, queued: 1 });
        assert_eq!(ready.try_recv().unwrap(), next);
        assert!(ready.try_recv().is_err());
    }

    #[test]
    fn skipped_transaction_is_retried_without_announcing_it_again() {
        let pool = Pool::default();
        let transaction =
            TxEnvelope::Legacy(TxLegacy::default().into_signed(Signature::test_signature()));
        let tx = Arc::new(PoolTransaction::new(PendingTransaction::with_impersonated(
            transaction,
            Address::with_last_byte(1),
        )));
        let mut ready = pool.add_ready_listener();

        let retry = pool.on_mined_block(MinedBlockOutcome {
            block_number: 1,
            included: Vec::new(),
            stale: Vec::new(),
            invalid: Vec::new(),
            not_yet_valid: vec![tx],
            account_nonces: Default::default(),
            timestamp: 0,
            base_fee: 0,
            blob_base_fee: 0,
        });

        assert_eq!(retry, Some(NOT_YET_VALID_RETRY_DELAY));
        // Pending transaction filters and subscriptions already saw it.
        assert!(ready.try_recv().is_err());
    }
}
