//! Foundry's execution lifecycle over evm2: fork switching, snapshots and nested execution.
//!
//! evm2's [`State`] owns transaction scratch, journaling, warmth, transient storage, logs and the
//! accepted overlay of the running context. This module owns everything Foundry layers on top:
//! which backing database is active, the accepted state of every inactive fork, user-visible
//! snapshots, and nested transactions.
//!
//! # Executions
//!
//! [`ExecutionLifecycle::create_evm`] builds an EVM over the active context without copying its
//! accepted state: the EVM reads it through a shared view and its overlay only collects what the
//! execution reads and writes. [`ExecutionLifecycle::park`] accepts the EVM's state back into the
//! active context, after a commit; dropping the EVM instead discards it, as for calls. Snapshots
//! share the accepted state with the EVM, and a fork switch merges the EVM's overlay into it. The
//! operations that write accepted accounts or storage while a transaction runs or need a copy of
//! the whole accepted state, such as nested transactions, first materialize the view into the EVM's
//! overlay.
//!
//! An isolated call is a nested transaction that runs in the middle of another one, usually to
//! read a few slots. [`ExecutionLifecycle::isolated_evm`] therefore builds an EVM that reads the
//! running transaction's state in place, until an operation captures or replaces it.
//!
//! # Execution phases
//!
//! evm2 allows replacing state and the block environment while a transaction runs, but not the
//! spec or runtime [`Version`](evm2::Version), which also carries the chain ID. Operations that
//! need a different spec or chain ID while a transaction is in flight apply everything else at
//! once and record the rest as the pending environment ([`ExecutionLifecycle::pending_env`]);
//! [`ExecutionLifecycle::begin_transaction`] then applies it at the next transaction boundary.
//! Until then, the inspector stack runs frames started after the change on a frame EVM built with
//! the pending environment ([`ExecutionLifecycle::begin_frame_evm`]).
//!
//! Suspending a context accepts its in-flight writes, so a fork switch is not undone when an
//! enclosing call reverts.

use super::{
    AcceptedView, BackingDb, CapturedState, EvmEnv, ForkEntry, ForkInfo, ForkPosition,
    ForkRegistry, FoundryDatabase, FoundryEvmExt, FoundryEvmFactory, FoundryExecutionHooks,
    LifecycleSnapshot, Parked, RunningView, StoredExt, evm_env, overlay_slots,
};
use crate::{
    backend::{RevertStateSnapshotAction, transaction_error},
    state_snapshot::StateSnapshots,
};
use alloy_consensus::{Typed2718, transaction::Recovered};
use alloy_eips::eip2930::AccessList;
use alloy_primitives::{
    Address, B256, KECCAK256_EMPTY, Log, U256, U512,
    aliases::I512,
    map::{AddressMap, AddressSet, Entry, HashMap, HashSet},
};
use evm2::{
    Evm, EvmFeatures, EvmTypes, EvmTypesHost, ExecutedTx, Inspector, TxResult, TxResultWithState,
    bytecode::Bytecode,
    evm::{
        AccountChanges, AccountExtension, AccountFlags, AccountHandle, AccountInfo, Cache, CacheDB,
        DbResult, DynDatabase, EmptyDB, JournalEntry, PendingState, PrewarmSet, State,
        StateCheckpoint,
    },
};
use std::{iter, mem, sync::Arc};

/// Whether a lifecycle operation runs between transactions or inside one, such as from a
/// cheatcode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecutionPhase {
    /// Between transactions: every part of the environment can change.
    Boundary,
    /// Inside a running transaction.
    InFlight,
}

/// A transaction prepared to execute as a nested transaction of the running one, such as for
/// `vm.transact`, whose inspector may hold the lifecycle's owner while it runs.
///
/// Build it with [`ExecutionLifecycle::prepare_nested`] or
/// [`ExecutionLifecycle::prepare_on_inactive`], run it with [`Self::execute`] and store its
/// outcome with [`ExecutionLifecycle::store_executed`].
pub struct PreparedTx<T: EvmTypesHost> {
    executor: Evm<'static, T>,
    tx: Recovered<T::Tx>,
    /// The inactive context the transaction executes on, with the persistent accounts whose
    /// changes merge back into the running transaction.
    inactive: Option<(Option<U256>, AddressSet)>,
    /// The fork whose canonical position and block cursor advance once the transaction executed.
    cursor: Option<ForkCursor<T>>,
    /// The transaction's EIP-2930 access list, if its caller recorded it.
    access_list: Option<AccessList>,
}

/// A fork's canonical position and the network state retaining its block cursor.
pub type ForkCursor<T> = (U256, ForkPosition, <T as EvmTypesHost>::EvmExt);

impl<T: EvmTypes<Tx: Typed2718>> PreparedTx<T> {
    /// Returns the transaction.
    pub const fn tx(&self) -> &Recovered<T::Tx> {
        &self.tx
    }

    /// Advances fork `id` to `position`, with the network state retaining its block `cursor`,
    /// once the transaction executed.
    pub fn set_cursor(&mut self, id: U256, position: ForkPosition, cursor: T::EvmExt) {
        self.cursor = Some((id, position, cursor));
    }

    /// Returns the environment the transaction executes in.
    pub const fn env(&self) -> EvmEnv<T> {
        evm_env(&self.executor)
    }

    /// Returns the transaction's EIP-2930 access list, if recorded.
    pub const fn access_list(&self) -> Option<&AccessList> {
        self.access_list.as_ref()
    }

    /// Records the transaction's EIP-2930 access list.
    pub fn set_access_list(&mut self, access_list: Option<AccessList>) {
        self.access_list = access_list;
    }

    /// Executes the transaction observed by `inspector` and merges its changes into the running
    /// transaction of `evm` as journaled writes: all of them on the running transaction's
    /// context, where a failed transaction only keeps its nonce increment and fee payment, and
    /// the changes to persistent accounts on an inactive context, which accepts the transaction
    /// and whose resulting state the running transaction's other loaded accounts then take.
    /// With `untracked`, changes on the active context survive reverts of the enclosing calls.
    pub fn execute(
        self,
        evm: &mut Evm<'_, T>,
        inspector: Option<&mut dyn Inspector<T>>,
        untracked: bool,
    ) -> eyre::Result<ExecutedNested<T>> {
        let Self { executor, tx, inactive, cursor, access_list: _ } = self;
        let mut executor: Evm<'_, T> = executor;
        if let Some(inspector) = inspector {
            executor.set_inspector(inspector);
        }
        let executed = executor.transact(&tx).map_err(transaction_error)?;
        let Some((id, persistent)) = inactive else {
            let (persistent, accepted) = if untracked {
                merge_untracked_nested_changes(evm.state_mut(), &executed)?
            } else {
                let reloads = merge_changes(
                    evm.state_mut(),
                    executed.account_changes(),
                    |_| true,
                    None,
                    None,
                )?;
                (reloads, Vec::new())
            };
            let result = executed.result().clone();
            return Ok(ExecutedNested { result, context: None, cursor, persistent, accepted });
        };
        // The inactive context's code is not in the running transaction's database.
        let TxResultWithState { result, pending_state, .. } = executed.detach();
        let source = executor.state_mut().overlay_db_mut();
        let reloads = merge_changes(
            evm.state_mut(),
            pending_state.account_changes(),
            |address| persistent.contains(address),
            None,
            Some(source),
        )?;
        source.commit_pending(&pending_state);
        rebase_loaded_accounts(evm.state_mut(), executor.state_mut(), &persistent)?;
        executor.clear_inspector();
        // The transaction started from a copy of the accepted state, but one that restored a
        // snapshot reads the accepted state the snapshot shares.
        let accepted = AcceptedView::cache_of(executor.database()).cloned();
        let local = mem::take(&mut executor.state_mut().overlay_db_mut().cache);
        let cache = merge_accepted(accepted, local);
        Ok(ExecutedNested {
            result,
            context: Some((id, cache)),
            cursor,
            persistent: reloads,
            accepted: Vec::new(),
        })
    }
}

/// The outcome of a [`PreparedTx`], to store with [`ExecutionLifecycle::store_executed`].
#[must_use = "an inactive context's accepted state must be stored"]
pub struct ExecutedNested<T: EvmTypesHost> {
    result: TxResult<T>,
    /// The inactive context the transaction was accepted on, with its new accepted state.
    context: Option<(Option<U256>, Arc<Cache>)>,
    /// See [`PreparedTx::set_cursor`].
    cursor: Option<ForkCursor<T>>,
    /// Writes of an untracked merge, or the storage reloads of a tracked one, to replay when an
    /// enclosing call reverts.
    persistent: Vec<PersistentWrite>,
    /// Changes of an untracked merge accepted into the running state, see
    /// [`merge_untracked_nested_changes`].
    accepted: Vec<PersistentWrite>,
}

impl<T: EvmTypesHost> ExecutedNested<T> {
    /// Takes the fork cursor to advance, see [`PreparedTx::set_cursor`].
    pub const fn take_cursor(&mut self) -> Option<ForkCursor<T>> {
        self.cursor.take()
    }

    /// Takes the writes of an untracked merge or the storage reloads of a tracked one, see
    /// [`PersistentWrite`].
    pub fn take_persistent(&mut self) -> Vec<PersistentWrite> {
        mem::take(&mut self.persistent)
    }

    /// Takes the changes of an untracked merge accepted into the running state.
    pub fn take_accepted(&mut self) -> Vec<PersistentWrite> {
        mem::take(&mut self.accepted)
    }
}

/// A write that must survive reverts of the enclosing calls, such as a cheatcode's state edit. It
/// is applied as a journaled write, and the owner replays it after each enclosing call that
/// reverts. Balance and nonce writes replay as deltas, so they compose with value transfers and
/// nonce bumps undone by the revert, saturating at their bounds, unless their [`Replay`] mode
/// says otherwise.
#[derive(Clone, Debug)]
pub enum PersistentWrite {
    /// Changes an account's balance.
    Balance {
        /// The account.
        address: Address,
        /// The change to the balance, added saturating at its bounds.
        delta: I512,
        /// The balance the write left.
        balance: U256,
        /// Whether the write adds `delta` or sets `balance`.
        replay: Replay,
    },
    /// Changes an account's nonce.
    Nonce {
        /// The account.
        address: Address,
        /// The change to the nonce, added saturating at its bounds.
        delta: i128,
        /// The nonce the write left.
        nonce: u64,
        /// Whether the running transaction had created the account when the write was made. A
        /// revert that undoes the creation also undoes the write. Unset for the reset of an
        /// account a nested transaction created, which outlives the creation.
        created: bool,
        /// Whether the write adds `delta` or sets `nonce`.
        replay: Replay,
    },
    /// Sets an account's code.
    Code(Address, B256, Bytecode),
    /// Sets an account's extension, such as the configuration of a Tempo configurable account.
    Extension(Address, AccountExtension),
    /// Wipes an account's storage.
    Wipe(Address),
    /// Sets a storage slot.
    Slot(Address, U256, U256),
    /// Marks an account self-destructed, so the running transaction destroys it when it ends.
    Destruct(Address),
    /// Reloads the slots that the running transaction read while a merged creation discarded an
    /// account's storage, other than the listed ones it had loaded before, once a revert undid the
    /// creation. evm2 keeps the zero those slots read, with a zero original, so they are reread
    /// from the committed state as both their original and current values.
    ReloadDiscarded(Address, Vec<U256>),
}

/// How a balance or nonce [`PersistentWrite`] replays, ordered by precedence when combined.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Replay {
    /// Adds its delta.
    #[default]
    Delta,
    /// Adds its delta, except that a failing frame replaying it over the state a snapshot
    /// restoration it followed replaced sets the value it left instead, see
    /// [`PersistentWrite::reinstated`]. Writes that set a value, such as `deal`, replay this way.
    Set,
    /// Sets the value it left.
    Absolute,
}

/// The state a nested transaction left an account in before the transaction ended and destroyed
/// it, which the running transaction keeps until it ends itself.
#[derive(Clone, Debug)]
pub struct DestructedAccount {
    info: AccountInfo,
    code: Bytecode,
    slots: Vec<(U256, U256)>,
}

/// Returns the accounts the running transaction in `state` self-destructed, with their state before
/// the transaction ends and destroys them, such as at the end of the root frame of a nested
/// transaction.
pub fn destructed_accounts(state: &mut State<'_>) -> DbResult<AddressMap<DestructedAccount>> {
    let loaded = loaded_slots(state);
    let mut destructed = AddressMap::default();
    for (address, keys) in loaded {
        let code = {
            let mut account = state.account(&address)?;
            if !account.is_destructed() {
                continue;
            }
            account.load_code()?
        };
        let Some(info) = state.account_info_untracked(&address)? else { continue };
        let slots = keys
            .into_iter()
            .map(|key| Ok((key, state.storage_slot_untracked(&address, &key)?)))
            .collect::<DbResult<_>>()?;
        destructed.insert(address, DestructedAccount { info, code, slots });
    }
    Ok(destructed)
}

impl PersistentWrite {
    /// Returns the write that changes the balance of `address` from `previous` to `balance`.
    pub fn balance(address: Address, previous: U256, balance: U256) -> Self {
        let widen = |value| I512::from_raw(U512::from(value));
        Self::Balance {
            address,
            delta: widen(balance) - widen(previous),
            balance,
            replay: Replay::Delta,
        }
    }

    /// Returns the nonce write that `account`, whose nonce was `previous`, just made.
    pub fn nonce(account: &AccountHandle<'_, '_>, previous: u64) -> Self {
        Self::Nonce {
            address: account.address(),
            delta: i128::from(account.nonce()) - i128::from(previous),
            nonce: account.nonce(),
            created: account.is_created(),
            replay: Replay::Delta,
        }
    }

    /// Returns the write with `replay` as its mode, if it is a balance or nonce write.
    pub const fn with_replay(mut self, mode: Replay) -> Self {
        if let Self::Balance { replay, .. } | Self::Nonce { replay, .. } = &mut self {
            *replay = mode;
        }
        self
    }

    /// Returns the write to replay over the state a snapshot restoration it followed replaced,
    /// which sets the value a [`Replay::Set`] write left.
    pub const fn reinstated(self) -> Self {
        match self {
            Self::Balance { replay: Replay::Set, .. } | Self::Nonce { replay: Replay::Set, .. } => {
                self.with_replay(Replay::Absolute)
            }
            write => write,
        }
    }

    /// Applies the write to `state` as a journaled write.
    pub fn apply(&self, state: &mut State<'_>) -> DbResult<()> {
        match self {
            Self::Balance { .. } | Self::Nonce { .. } => {
                Self::apply_all([self], state)?;
            }
            Self::Code(address, code_hash, code) => {
                state.account(address)?.set_code(*code_hash, code.clone());
            }
            Self::Extension(address, extension) => {
                state.account(address)?.set_extension(extension.clone());
            }
            Self::Wipe(address) => state.storage(address)?.wipe(),
            Self::Slot(address, key, value) => state.storage_slot(address, *key)?.set(*value),
            Self::Destruct(address) => state.account(address)?.mark_destructed(),
            Self::ReloadDiscarded(address, loaded) => {
                let keys = state
                    .loaded_accounts()
                    .find(|(account, _)| *account == address)
                    .map(|(_, slots)| {
                        slots.filter(|key| !loaded.contains(key)).copied().collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                if keys.is_empty()
                    || state.account(address)?.is_created()
                    || state.storage(address)?.is_wiped()
                {
                    return Ok(());
                }
                for key in keys {
                    // A slot read under the creation holds zero as its original and value.
                    let slot = state.storage_slot(address, key)?;
                    if !slot.original().is_zero() || !slot.current().is_zero() {
                        continue;
                    }
                    state.reload_storage_slot(address, &key)?;
                }
            }
        }
        Ok(())
    }

    /// Returns whether the write is a balance or nonce write, which [`Self::apply_all`] combines
    /// with the account's other ones.
    pub const fn is_balance_or_nonce(&self) -> bool {
        matches!(self, Self::Balance { .. } | Self::Nonce { .. })
    }

    /// Applies `writes` in order like [`Self::apply`], except that the balance and nonce deltas
    /// of each account since its last absolute write of the kind are summed and saturated once,
    /// instead of per write.
    ///
    /// Returns the balance and nonce changes the writes made, to record in their place, so that a
    /// later replay keeps the saturation. Each change takes the highest [`Replay`] mode of the
    /// writes it combines, so a change that includes an absolute write keeps setting the value it
    /// left under enclosing rollbacks.
    pub fn apply_all<'w>(
        writes: impl IntoIterator<Item = &'w Self>,
        state: &mut State<'_>,
    ) -> DbResult<Vec<Self>> {
        // The value of the last absolute write, if any, the deltas since, and the mode of the
        // combined write.
        let mut balances = AddressMap::<(Option<U256>, I512, Replay)>::default();
        let mut nonces = AddressMap::<(Option<u64>, i128, Replay)>::default();
        for write in writes {
            match write {
                Self::Balance { address, delta, balance, replay } => {
                    let entry = balances.entry(*address).or_default();
                    *entry = if *replay == Replay::Absolute {
                        (Some(*balance), I512::ZERO, Replay::Absolute)
                    } else {
                        (entry.0, entry.1 + *delta, entry.2.max(*replay))
                    };
                }
                Self::Nonce { address, delta, nonce, created, replay } => {
                    if !*created || state.account(address)?.is_created() {
                        let entry = nonces.entry(*address).or_default();
                        *entry = if *replay == Replay::Absolute {
                            (Some(*nonce), 0, Replay::Absolute)
                        } else {
                            (entry.0, entry.1 + delta, entry.2.max(*replay))
                        };
                    }
                }
                write => write.apply(state)?,
            }
        }
        let mut applied = Vec::new();
        for (address, (set, delta, replay)) in balances {
            let mut account = state.account(&address)?;
            let previous = account.balance();
            let balance = I512::from_raw(U512::from(set.unwrap_or(previous))) + delta;
            let balance = if balance.is_negative() {
                U256::ZERO
            } else {
                U256::saturating_from(balance.into_raw())
            };
            account.set_balance(balance);
            applied.push(Self::balance(address, previous, balance).with_replay(replay));
        }
        for (address, (set, delta, replay)) in nonces {
            let mut account = state.account(&address)?;
            let previous = account.nonce();
            account.touch();
            let nonce = (i128::from(set.unwrap_or(previous)) + delta).max(0);
            account.set_nonce(u64::try_from(nonce).unwrap_or(u64::MAX));
            applied.push(Self::nonce(&account, previous).with_replay(replay));
        }
        Ok(applied)
    }
}

/// Fork, snapshot and nested-execution lifecycle for one EVM network family.
pub struct ExecutionLifecycle<F: FoundryEvmFactory> {
    factory: F,
    forks: ForkRegistry<F::Types>,
    /// User-visible snapshots. Shared, so cloning the lifecycle does not copy the states they
    /// hold.
    snapshots: StateSnapshots<Arc<LifecycleSnapshot<F::Types>>>,
    pending_env: Option<EvmEnv<F::Types>>,
    /// Base warm set of the running transaction from before a fork switch carried warmth into it.
    tx_prewarm: Option<PrewarmSet>,
    /// Transaction-start info of the persistent accounts a fork switch accepted the running
    /// transaction's changes to.
    tx_original: AddressMap<Option<AccountInfo>>,
    /// Warm slots of persistent accounts the last fork switch carried into the next context.
    switch_slots: AddressMap<HashSet<U256>>,
    /// Number of transactions begun, which tells whether a snapshot was taken in the running
    /// transaction.
    transactions: u64,
}

impl<F: FoundryEvmFactory> Clone for ExecutionLifecycle<F> {
    fn clone(&self) -> Self {
        Self {
            factory: self.factory.clone(),
            forks: self.forks.clone(),
            snapshots: self.snapshots.clone(),
            pending_env: self.pending_env,
            tx_prewarm: self.tx_prewarm.clone(),
            tx_original: self.tx_original.clone(),
            switch_slots: self.switch_slots.clone(),
            transactions: self.transactions,
        }
    }
}

impl<F: FoundryEvmFactory> std::fmt::Debug for ExecutionLifecycle<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecutionLifecycle").field("forks", &self.forks).finish_non_exhaustive()
    }
}

impl<F: FoundryEvmFactory> ExecutionLifecycle<F> {
    /// Creates a lifecycle whose active context is local execution over `db`.
    pub fn new(factory: F, db: impl BackingDb, env: EvmEnv<F::Types>) -> Self {
        let ext = factory.configure_for(&db, &env).evm_ext(&env);
        Self {
            factory,
            forks: ForkRegistry::new(Parked::new(Box::new(db), env, ext)),
            snapshots: StateSnapshots::default(),
            pending_env: None,
            tx_prewarm: None,
            tx_original: AddressMap::default(),
            switch_slots: AddressMap::default(),
            transactions: 0,
        }
    }

    /// Returns the factory.
    pub const fn factory(&self) -> &F {
        &self.factory
    }

    /// Replaces the factory used for EVMs built from now on.
    pub fn set_factory(&mut self, factory: F) {
        self.factory = factory;
    }

    /// Returns the fork registry.
    pub const fn forks(&self) -> &ForkRegistry<F::Types> {
        &self.forks
    }

    /// Returns the fork registry mutably, for persistent-account changes.
    pub const fn forks_mut(&mut self) -> &mut ForkRegistry<F::Types> {
        &mut self.forks
    }

    /// Returns the active context.
    pub fn active(&self) -> &Parked<F::Types> {
        self.forks.context(self.forks.active()).expect("active context exists")
    }

    /// Returns the active context mutably.
    ///
    /// Use it between executions only: a running EVM holds its own view of the context.
    pub fn active_mut(&mut self) -> &mut Parked<F::Types> {
        let active = self.forks.active();
        self.forks.context_mut(active).expect("active context exists")
    }

    /// Sets the environment that fork `id`, or the local context for `None`, resumes with.
    ///
    /// With another spec, a seeded fork gets the state changes of its activation, so the accepted
    /// state of a fork is always at the spec of its environment. Use it on the active context
    /// between executions only.
    pub fn set_context_env(&mut self, id: Option<U256>, env: EvmEnv<F::Types>) {
        let Some(context) = self.forks.context_mut(id) else { return };
        let changed = context.env.spec != env.spec;
        context.env = env;
        if changed {
            self.upgrade_fork(id);
        }
    }

    /// Applies the state changes that the network makes when the spec of fork `id` activates to
    /// the fork's accepted state, see [`FoundryEvmFactory::upgrade_fork`].
    ///
    /// Does nothing for the local context and for a fork that is not seeded yet, whose seeding
    /// applies them.
    pub fn upgrade_fork(&mut self, id: Option<U256>) {
        let Some(context) = self.forks.context_mut(id) else { return };
        let Some(accepted) = &mut context.cache else { return };
        if context.needs_init || !context.db.is_forked_mode() {
            return;
        }
        // Collects the changes over a view, so that networks without any leave a shared accepted
        // state uncopied.
        let view = AcceptedView::new(Arc::clone(accepted), context.db.clone_backing());
        let mut db: CacheDB<Box<dyn DynDatabase>> = CacheDB::new(Box::new(view));
        self.factory.upgrade_fork(&mut db, context.env.spec, context.db.active_fork_hardfork());
        let changes = mem::take(&mut db.cache);
        drop(db);
        if !changes.accounts.is_empty() {
            Arc::make_mut(accepted).merge(changes);
        }
    }

    /// Records `value` as the accepted value of a slot the running transaction restored the
    /// original of when it resumed the active context, such as after refreshing the slot from the
    /// remote, so that a revert leaving the context keeps it.
    pub fn refresh_switched_slot(&mut self, address: &Address, slot: U256, value: U256) {
        if let Some(switched) = self.active_mut().switched.get_mut(address)
            && let Some(accepted) = switched.get_mut(&slot)
        {
            *accepted = value;
        }
    }

    /// Returns the active context's accepted state for modification between executions,
    /// initializing the context first if it never ran.
    pub fn accepted_mut(&mut self) -> &mut Cache {
        if self.active().cache.is_none() {
            let evm = self.create_evm();
            self.park(evm);
        }
        Arc::make_mut(self.active_mut().cache.as_mut().expect("context is initialized"))
    }

    /// Returns a database reading the active context's accepted state over its backing database,
    /// for reads between executions.
    pub fn accepted_db(&self) -> impl BackingDb + use<F> {
        self.active().accepted_db()
    }

    /// Returns whether a snapshot exists.
    pub fn has_snapshot(&self, id: U256) -> bool {
        self.snapshots.get(id).is_some()
    }

    /// Returns the id the next snapshot gets.
    pub const fn next_snapshot_id(&self) -> U256 {
        self.snapshots.peek_next_id()
    }

    /// Creates an EVM over the active context without copying its accepted state.
    ///
    /// A context that never ran is initialized first (network genesis, sentinels). Pass the EVM to
    /// [`Self::park`] to accept its state, or drop it to discard it.
    pub fn create_evm<'a>(&self) -> Evm<'a, F::Types> {
        let context = self.active();
        let db = context.db.clone_backing();
        let env = context.env;
        match &context.cache {
            None => self.factory.create_evm(db, env),
            Some(cache) => {
                let factory = self.factory.configure_for(&db, &env);
                let view = AcceptedView::new(Arc::clone(cache), db);
                factory.new_evm_with_ext(view, env, context.ext.get())
            }
        }
    }

    /// Accepts `evm`'s state, environment and network extension state into the active context. A
    /// fork keeps its own chain ID.
    ///
    /// Call this between transactions, with an EVM created by [`Self::create_evm`] whose
    /// executions were committed. In-flight state that was not committed is discarded, and a
    /// deferred environment change is applied first.
    pub fn park(&mut self, evm: Evm<'_, F::Types>) {
        self.accept(evm, true);
    }

    /// Like [`Self::park`], for an EVM whose executions were not committed, such as a call's: its
    /// pending writes are discarded, but the accepted state it carries, such as after a fork
    /// switch, is kept.
    pub(crate) fn park_detached(&mut self, evm: Evm<'_, F::Types>) {
        self.accept(evm, false);
    }

    /// Accepts `evm`'s state, environment and network extension state into the active context.
    ///
    /// An EVM that materialized its accepted state holds the context's whole accepted state, which
    /// replaces the context's. One that still reads it through a shared view only holds what its
    /// executions read and, if `committed`, wrote, which is merged into the state it reads;
    /// without committed writes it only caches reads, so it is dropped rather than copying the
    /// shared accepted state.
    fn accept(&mut self, mut evm: Evm<'_, F::Types>, committed: bool) {
        self.begin_transaction(&mut evm);
        evm.state_mut().clear_transaction_state();
        let accepted = AcceptedView::cache_of(evm.database()).cloned();
        let local = mem::take(&mut evm.state_mut().overlay_db_mut().cache);
        let env = evm_env(&evm);
        let mut ext = evm.ext().clone();
        // Permission to replay protocol history belongs to one transaction, not to the context.
        ext.set_protocol_replay(false);
        // Release the EVM's and the context's handles on the accepted state before updating it in
        // place.
        drop(evm);
        let context = self.active_mut();
        context.cache = None;
        context.cache = Some(match accepted {
            Some(accepted) if !committed => accepted,
            accepted => merge_accepted(accepted, local),
        });
        context.ext = StoredExt::new(&ext);
        // Inactive contexts keep what they loaded and created until they finish a transaction
        // themselves, and the local context keeps seeding forks.
        context.loaded.clear();
        context.created.clear();
        self.store_env(env);
    }

    /// Materializes the state `evm` reads through a shared view into its own overlay: the context's
    /// accepted state, or the running transaction's state if it executes an
    /// [isolated call](Self::isolated_evm).
    ///
    /// Operations that write accepted accounts or storage into the overlay of a running EVM call
    /// this first, since `park_detached` only keeps an overlay that holds the whole accepted
    /// state, and so do those that need all of it. It copies the whole state unless the overlay
    /// holds it.
    pub fn materialize(&self, evm: &mut Evm<'_, F::Types>) {
        let db = evm.database();
        let mut cache = if let Some(running) = RunningView::of(db) {
            running.materialized_cache()
        } else if let Some(accepted) = AcceptedView::cache_of(db) {
            Cache::clone(accepted)
        } else {
            return;
        };
        // Replace only the overlay's cache and backing database: `Evm::set_database` would also
        // clear the overlay and the in-flight transaction state.
        let overlay = evm.state_mut().overlay_db_mut();
        cache.merge(mem::take(&mut overlay.cache));
        overlay.cache = cache;
        overlay.db = Box::new(self.forks.active_db());
        self.sync_database_policy(evm);
    }

    /// Materializes the state of `evm` unless it can be captured or replaced as it is, sharing the
    /// accepted state it reads.
    ///
    /// The state of an [isolated call](Self::isolated_evm) borrows the running transaction's. A
    /// view that holds storage of an account that does not exist reports the account as an empty
    /// one, while a materialized state reports it as absent, which a captured one must do as well.
    fn detach(&self, evm: &mut Evm<'_, F::Types>) {
        let db = evm.database();
        if RunningView::of(db).is_some()
            || AcceptedView::of(db).is_some_and(AcceptedView::has_absent_storage)
        {
            self.materialize(evm);
        }
    }

    /// Gives the active context's accepted state its own copy of each contract's code, and every
    /// context's backing database its own code map.
    ///
    /// A clone of the lifecycle shares the code of its contracts, so the clones that run on other
    /// threads write the same refcounts on every frame, which bounces the cache line the
    /// interpreter reads the code through between cores. The accepted state of inactive forks
    /// stays shared, since copying it would copy the whole state of forks a clone may never
    /// select.
    pub fn unshare_code(&mut self) {
        let ForkRegistry { local, forks, .. } = &mut self.forks;
        for context in iter::once(local).chain(forks.values_mut().map(|entry| &mut entry.context)) {
            context.db.unshare_code();
        }
        let Some(cache) = &mut self.active_mut().cache else { return };
        let cache = Arc::make_mut(cache);
        // Copies by the code they replace, so that code shared within the state stays shared. Codes
        // sliced from one buffer share its pointer, so the length and hash tell them apart.
        let mut copies = HashMap::<(*const u8, usize, B256), Bytecode>::default();
        let mut unshare = |code: &mut Bytecode| {
            *code = copies
                .entry((code.bytes_slice().as_ptr(), code.len(), code.hash_slow()))
                .or_insert_with(|| unshared_code(code))
                .clone();
        };
        cache.contracts.values_mut().for_each(&mut unshare);
        cache
            .accounts
            .values_mut()
            .flatten()
            .filter_map(|info| info.code.as_mut())
            .for_each(&mut unshare);
    }

    /// Registers a fork without selecting it and returns its local fork ID.
    pub fn create_fork(
        &mut self,
        info: ForkInfo,
        db: impl BackingDb,
        env: EvmEnv<F::Types>,
    ) -> U256 {
        let ext = self.factory.configure_for(&db, &env).evm_ext(&env);
        let mut context = Parked::new(Box::new(db), env, ext);
        context.inherit_local(&self.forks.local);
        self.forks.insert(info, context)
    }

    /// Makes `id` the running context, or the local context for `None`.
    ///
    /// Persistent accounts carry their accepted state into the target. Leaving the local context
    /// makes what the running transaction loaded and created there the initial state of every
    /// fork.
    pub fn select_fork(
        &mut self,
        evm: &mut Evm<'_, F::Types>,
        id: Option<U256>,
        phase: ExecutionPhase,
    ) -> eyre::Result<()> {
        if self.forks.context(id).is_none() {
            eyre::bail!("fork {} does not exist", id.unwrap_or_default());
        }
        if id == self.forks.active() {
            return Ok(());
        }
        let suspended = self.suspend(evm);
        if self.forks.active.is_none() {
            let ForkRegistry { local, forks, .. } = &mut self.forks;
            for entry in forks.values_mut() {
                entry.context.inherit_local(local);
            }
        }
        self.forks.active = id;
        self.resume(evm, suspended, false, phase);
        Ok(())
    }

    /// Makes `id` the active context, or the local context for `None`, without suspending the
    /// running state: for a throwaway copy of the lifecycle whose transaction already runs over
    /// `id`'s state, such as one prepared with [`Self::prepare_on_inactive`].
    pub const fn activate_detached(&mut self, id: Option<U256>) {
        self.forks.active = id;
    }

    /// Moves fork `id`, or the running context for `None`, onto a new backing database and
    /// environment, such as a later block.
    ///
    /// The fork starts over from the initial fork state, keeping persistent accounts and accounts
    /// created on the fork. Rolling the running context also keeps other loaded accounts, but
    /// reloads only their info from the new database, discarding their pre-roll storage slots.
    ///
    /// With `cache`, the fork resumes with it as its accepted state, such as state replayed up to a
    /// transaction.
    pub fn roll_fork(
        &mut self,
        evm: &mut Evm<'_, F::Types>,
        id: Option<U256>,
        db: impl BackingDb,
        env: EvmEnv<F::Types>,
        cache: Option<Cache>,
        phase: ExecutionPhase,
    ) -> eyre::Result<()> {
        let active = self.forks.active();
        let id = id.or(active);
        if id != active {
            return self.replace_inactive(id, db, env, cache);
        }
        let ext = self.factory.configure_for(&db, &env).evm_ext(&env);
        let mut suspended = self.suspend(evm);
        for (address, slots) in &mut suspended.loaded {
            if !suspended.created.contains_key(address) && !self.forks.is_persistent(address) {
                slots.clear();
            }
        }
        let mut context = Parked::new(Box::new(db), env, ext);
        context.cache = cache.map(Arc::new);
        context.inherit_local(&self.forks.local);
        *self.active_mut() = context;
        self.resume(evm, suspended, true, phase);
        Ok(())
    }

    /// Moves the inactive fork `id`, or the local context for `None`, onto a new backing database
    /// and environment, optionally with `cache` as its accepted state.
    ///
    /// The fork's accepted state is discarded except for persistent accounts and accounts created
    /// on it, and the fork starts over from the initial fork state.
    pub fn replace_inactive(
        &mut self,
        id: Option<U256>,
        db: impl BackingDb,
        env: EvmEnv<F::Types>,
        cache: Option<Cache>,
    ) -> eyre::Result<()> {
        eyre::ensure!(id != self.forks.active(), "fork {} is active", id.unwrap_or_default());
        let Some(previous) = self.forks.context(id) else {
            eyre::bail!("fork {} does not exist", id.unwrap_or_default());
        };
        let ext = self.factory.configure_for(&db, &env).evm_ext(&env);
        let mut context = Parked::new(Box::new(db), env, ext);
        if let Some(mut cache) = cache {
            if let Some(previous_cache) = &previous.cache {
                self.forks.merge_persistent(previous_cache, &mut cache);
                self.forks.merge_persistent_loaded(&previous.loaded, &mut context.loaded);
            }
            context.cache = Some(Arc::new(cache));
        }
        if id.is_some() {
            context.inherit_local(&self.forks.local);
        }
        if let Some(previous_cache) = &previous.cache {
            let loaded = previous
                .loaded
                .iter()
                .filter(|(address, _)| previous.created.contains_key(*address))
                .map(|(address, slots)| (*address, slots.clone()))
                .collect();
            context.inherit(&loaded, &previous.created, previous_cache);
        }
        *self.forks.context_mut(id).expect("context exists") = context;
        Ok(())
    }

    /// Returns the environment change deferred by an in-flight operation, applied at the next
    /// transaction.
    pub const fn pending_env(&self) -> Option<&EvmEnv<F::Types>> {
        self.pending_env.as_ref()
    }

    /// Returns the base warm set of the running transaction if a fork switch carried warmth into
    /// its warm set, which cooling the transaction's state must restore.
    pub const fn tx_prewarm(&self) -> Option<&PrewarmSet> {
        self.tx_prewarm.as_ref()
    }

    /// Removes `address` from the running transaction's base warmth in `state` and in the
    /// warmth that fork switches and isolated static calls restore, so it stays cold until it is
    /// accessed again.
    pub fn remove_prewarm(&mut self, state: &mut State<'_>, address: &Address) {
        state.prewarm_set_mut().remove(address);
        if let Some(prewarm) = &mut self.tx_prewarm {
            prewarm.remove(address);
        }
        // Fork switches carry the state of persistent accounts but not their warmth, so a
        // persistent account resumes cold in every context.
        if self.forks.is_persistent(address) {
            self.forks.local.warm.remove(address);
            for entry in self.forks.forks.values_mut() {
                entry.context.warm.remove(address);
            }
        } else {
            self.active_mut().warm.remove(address);
        }
    }

    /// Returns whether [`Self::remove_prewarm`] would change the lifecycle, not only `state`.
    pub fn tracks_prewarm(&self, address: &Address) -> bool {
        self.tx_prewarm.as_ref().is_some_and(|prewarm| prewarm.is_warm(address))
            || iter::once(&self.forks.local)
                .chain(self.forks.forks.values().map(|entry| &entry.context))
                .any(|context| context.warm.contains_key(address))
    }

    /// Returns whether any context keeps warmth of a persistent account for the running
    /// transaction, which [`Self::take_persistent_warmth`] would take.
    pub fn has_persistent_warmth(&self) -> bool {
        let ForkRegistry { local, forks, persistent, .. } = &self.forks;
        iter::once(local)
            .chain(forks.values().map(|entry| &entry.context))
            .any(|context| context.warm.keys().any(|address| persistent.contains(address)))
    }

    /// Takes the warmth of persistent accounts that contexts kept for the running transaction, so
    /// that a nested transaction, such as an isolated call, resumes them cold in every context.
    /// Hand it back with [`Self::restore_persistent_warmth`] when the
    /// nested transaction ends.
    pub fn take_persistent_warmth(&mut self) -> Vec<(Option<U256>, AddressMap<HashSet<U256>>)> {
        let ForkRegistry { local, forks, persistent, .. } = &mut self.forks;
        let forks = forks.iter_mut().map(|(id, entry)| (Some(*id), &mut entry.context));
        iter::once((None, local))
            .chain(forks)
            .map(|(id, context)| {
                let (taken, kept) = mem::take(&mut context.warm)
                    .into_iter()
                    .partition::<AddressMap<_>, _>(|(address, _)| persistent.contains(address));
                context.warm = kept;
                (id, taken)
            })
            .collect()
    }

    /// Hands persistent warmth taken with [`Self::take_persistent_warmth`] back to its contexts.
    pub fn restore_persistent_warmth(
        &mut self,
        warmth: Vec<(Option<U256>, AddressMap<HashSet<U256>>)>,
    ) {
        for (id, warm) in warmth {
            if let Some(context) = self.forks.context_mut(id) {
                for (address, slots) in warm {
                    context.warm.entry(address).or_default().extend(slots);
                }
            }
        }
    }

    /// Applies an environment change deferred by an in-flight operation and forgets the warmth
    /// contexts kept from the previous transaction, whose creations they only carry from then on.
    /// Call before every transaction.
    pub fn begin_transaction(&mut self, evm: &mut Evm<'_, F::Types>) {
        self.transactions += 1;
        self.tx_prewarm = None;
        self.tx_original.clear();
        self.forks.local.warm.clear();
        self.forks.local.originals.clear();
        self.forks.local.switched.clear();
        self.forks.local.transient.clear();
        self.forks.local.created.values_mut().for_each(|in_tx| *in_tx = false);
        for entry in self.forks.forks.values_mut() {
            entry.context.warm.clear();
            entry.context.originals.clear();
            entry.context.switched.clear();
            entry.context.transient.clear();
            entry.context.created.values_mut().for_each(|in_tx| *in_tx = false);
        }
        if let Some(mut env) = self.pending_env.take() {
            env.block = *evm.block();
            let db = self.forks.active_db();
            self.factory.configure_for(&db, &env).set_env(evm, env);
            self.sync_database_policy(evm);
        }
    }

    /// Switches `evm` to `env`. The block applies at once; a spec or chain ID change applies at
    /// once between transactions and is deferred to the next transaction while one is in flight.
    pub fn set_env(
        &mut self,
        evm: &mut Evm<'_, F::Types>,
        env: EvmEnv<F::Types>,
        phase: ExecutionPhase,
    ) {
        let db = self.forks.active_db();
        let factory = self.factory.configure_for(&db, &env);
        self.apply_env(&factory, evm, env, phase)
    }

    /// Captures the running context and returns the snapshot ID.
    pub fn snapshot(&mut self, evm: &mut Evm<'_, F::Types>) -> U256 {
        self.detach(evm);
        // A deferred spec or chain ID change, such as `vm.chainId`, is part of the environment.
        let env = self.pending_env.map_or_else(
            || evm_env(evm),
            |mut env| {
                env.block = *evm.block();
                env
            },
        );
        let (context, fork) = match self.forks.active {
            Some(id) => {
                let ForkEntry { context, info } = self.forks.forks[&id].clone();
                (context, Some((id, info)))
            }
            None => (self.forks.local.clone(), None),
        };
        // Restores keep the running logs, so the snapshot never needs its own copy.
        let logs = mem::take(evm.state_mut().logs_mut());
        let state = CapturedState::new(evm.state());
        *evm.state_mut().logs_mut() = logs;
        self.snapshots.insert(Arc::new(LifecycleSnapshot {
            state,
            context,
            fork,
            env,
            ext: StoredExt::new(evm.ext()),
            transaction: self.transactions,
        }))
    }

    /// Restores snapshot `id`, or returns `None` if it does not exist.
    ///
    /// With `capture`, returns a copy of the running state that it replaced. Only a frame that can
    /// still fail needs one, see [`SnapshotRestores::retains_next`](super::SnapshotRestores).
    ///
    /// Logs emitted since the snapshot are kept. Only the context that was active at the snapshot
    /// gets its state back and becomes active again; other contexts, persistent
    /// accounts and forks created after the snapshot are left as they are.
    /// A failing frame can reinstate the replaced state with
    /// [`SnapshotRestores`](super::SnapshotRestores).
    pub fn revert(
        &mut self,
        evm: &mut Evm<'_, F::Types>,
        id: U256,
        action: RevertStateSnapshotAction,
        phase: ExecutionPhase,
        capture: bool,
    ) -> Option<Option<CapturedState>> {
        let snapshot = if action.is_keep() {
            self.snapshots.get(id).cloned()
        } else {
            self.snapshots.remove_at(id)
        }?;
        self.detach(evm);
        let LifecycleSnapshot { state, mut context, fork, env, ext, transaction } =
            Arc::unwrap_or_clone(snapshot);
        // A snapshot an earlier transaction took holds that transaction in flight, which ended
        // since. Its changes are accepted, and the accounts it created are no longer created ones,
        // which EIP-6780 SELFDESTRUCT would delete, here or when the running transaction resumes
        // their fork. What it loaded is no longer loaded either. Its warmth stays.
        let earlier = transaction != self.transactions;
        if earlier {
            context.created.values_mut().for_each(|in_tx| *in_tx = false);
            context.loaded.clear();
        }
        let active = fork.as_ref().map(|(id, _)| *id);
        // A failing frame needs the replaced state with its logs. Move the live logs into
        // the restored state after capturing that rollback point.
        let replaced = capture.then(|| CapturedState::new(evm.state()));
        let logs = mem::take(evm.state_mut().logs_mut());
        if active != self.forks.active {
            // Other contexts are not part of the snapshot. The running context keeps what reached
            // its state before the running transaction and drops the transaction's changes.
            self.materialize(evm);
            let running = evm.state_mut();
            running.clear_transaction_state();
            let mut cache = mem::take(&mut running.overlay_db_mut().cache);
            // Values accepted at the switch into the context stay accepted, as before their
            // originals were restored.
            for (address, slots) in mem::take(&mut self.active_mut().switched) {
                cache.storage.entry(address).or_default().slots.extend(slots);
            }
            self.active_mut().cache = Some(Arc::new(cache));
        }
        if let Some((id, info)) = fork {
            self.forks.forks.insert(id, ForkEntry { info, context });
        } else {
            self.forks.local = context;
        }
        self.forks.active = active;
        let db = self.forks.active_db();
        let mut state = state.into_state(db.clone_backing());
        if earlier {
            let warmth = warm_set(&mut state);
            state.commit_transaction();
            state.clear_transaction_state();
            *state.prewarm_set_mut() = warmth;
        }
        *state.logs_mut() = logs;
        *evm.state_mut() = state;
        if earlier {
            // Accept the earlier transaction's changes even if the running one's are discarded.
            self.materialize(evm);
        }
        evm.ext_mut().replace_while_executing(ext.into_inner());
        let factory = self.factory.configure_for(&db, &env);
        self.apply_env(&factory, evm, env, phase);
        Some(replaced)
    }

    /// Deletes a snapshot, returning whether it existed.
    pub fn delete_snapshot(&mut self, id: U256) -> bool {
        self.snapshots.remove_at(id).is_some()
    }

    /// Deletes every snapshot.
    pub fn delete_snapshots(&mut self) {
        self.snapshots.clear();
    }

    /// Builds the EVM a nested transaction of the running one executes on: a copy of the running
    /// transaction's current state, with `env` or the running environment, and `ext` or network
    /// extension state derived from the running EVM for `tx`.
    pub fn nested_evm<'a>(
        &self,
        evm: &mut Evm<'_, F::Types>,
        tx: &Recovered<<F::Types as EvmTypesHost>::Tx>,
        env: Option<EvmEnv<F::Types>>,
        ext: Option<<F::Types as EvmTypesHost>::EvmExt>,
    ) -> Evm<'a, F::Types> {
        self.materialize(evm);
        let db = self.forks.active_db();
        let ext = ext.unwrap_or_else(|| {
            let mut ext = evm.ext().clone();
            ext.for_next_transaction(tx);
            ext
        });
        let env = env.unwrap_or_else(|| evm_env(evm));
        let mut executor = self.factory.configure_for(&db, &env).new_evm_with_ext(db, env, ext);
        // Copy the running state without its journal. Keep the child database the factory
        // already configured for the nested transaction's empty-account policy.
        let db = mem::replace(&mut executor.overlay_db_mut().db, Box::new(EmptyDB::default()));
        *executor.state_mut() = evm.state().committed_copy(db);
        executor
    }

    /// Returns whether an isolated call of the running transaction in `evm` with `env` reads that
    /// transaction's state in place, see [`Self::isolated_evm`].
    pub fn isolates_in_place(&self, evm: &mut Evm<'_, F::Types>, env: &EvmEnv<F::Types>) -> bool {
        env.version.feature(EvmFeatures::EIP161) == evm.version().feature(EvmFeatures::EIP161)
            && RunningView::serves(evm.state_mut())
    }

    /// Builds the EVM an isolated call of the running transaction executes on as `tx` with `env`,
    /// continuing the running transaction's network extension state.
    ///
    /// Like the EVM [`Self::nested_evm`] builds, it starts from the running transaction's current
    /// state. It reads that state in place instead of copying it, unless only a copy can serve it,
    /// so `evm` stays borrowed until the returned EVM is dropped.
    pub fn isolated_evm<'a>(
        &self,
        evm: &'a mut Evm<'_, F::Types>,
        tx: &Recovered<<F::Types as EvmTypesHost>::Tx>,
        env: EvmEnv<F::Types>,
    ) -> Evm<'a, F::Types> {
        // Starting a transaction resets state that extensions share, such as recorded storage
        // accesses. Apart from that, the call continues the state of the running transaction.
        evm.ext().clone().for_next_transaction(tx);
        let mut ext = evm.ext().clone();
        ext.set_preserve_transaction_state(true);
        if !self.isolates_in_place(evm, &env) {
            return self.nested_evm(evm, tx, Some(env), Some(ext));
        }
        let eip161 = evm.version().feature(EvmFeatures::EIP161);
        let factory = self.factory.configure_for(&self.active().db, &env);
        let mut executor = factory.new_evm_with_ext(EmptyDB::default(), env, ext);
        executor.overlay_db_mut().db = Box::new(RunningView::new(evm.state_mut(), eip161));
        executor
    }

    /// Moves the transaction `evm` is running onto a separate frame EVM executing with `env`,
    /// such as for `deployCode` or an in-flight spec change.
    ///
    /// Execute messages on the returned EVM with [`Host::execute_message`] and hand its state back
    /// with [`Self::end_frame_evm`]; `evm` must not execute in between.
    ///
    /// # Safety
    ///
    /// The running state of `evm` moves into the returned EVM, whose lifetime `'a` the caller
    /// chooses. Every database in that state must outlive `'a`: it must be one the lifecycle
    /// installed, all of which are owned (`'static`) except in the EVM of an isolated call, which
    /// `'a` must not outlive (see [`Self::isolated_evm`]).
    ///
    /// [`Host::execute_message`]: evm2::interpreter::Host::execute_message
    pub unsafe fn begin_frame_evm<'a>(
        &self,
        evm: &mut Evm<'_, F::Types>,
        env: EvmEnv<F::Types>,
    ) -> Evm<'a, F::Types> {
        let db = self.forks.active_db();
        let factory = self.factory.configure_for(&db, &env);
        let mut frame = factory.new_evm_with_ext(EmptyDB::default(), env, evm.ext().clone());
        let state = mem::replace(evm.state_mut(), State::new(EmptyDB::default()));
        // SAFETY: `State`'s lifetime only bounds its databases, which the caller guarantees
        // outlive `'a`.
        *frame.state_mut() = unsafe { mem::transmute::<State<'_>, State<'a>>(state) };
        *frame.tx_env_mut() = mem::take(evm.tx_env_mut());
        self.sync_database_policy(&mut frame);
        frame
    }

    /// Hands the state, transaction environment, block and network extension state of a frame EVM
    /// created with
    /// [`Self::begin_frame_evm`] back to `evm`, restoring `evm`'s empty-account policy on the
    /// active backing database.
    ///
    /// # Safety
    ///
    /// The running state of `frame` moves into `evm`. Every database in that state must outlive
    /// `evm`: it must be one the lifecycle installed, as for [`Self::begin_frame_evm`]. An isolated
    /// call's state must be [materialized](Self::materialize) to move into any EVM but the call's
    /// own.
    pub unsafe fn end_frame_evm(&self, evm: &mut Evm<'_, F::Types>, mut frame: Evm<'_, F::Types>) {
        frame.clear_inspector();
        let state = mem::replace(frame.state_mut(), State::new(EmptyDB::default()));
        // SAFETY: `State`'s lifetime only bounds its databases, which the caller guarantees
        // outlive `evm`.
        *evm.state_mut() = unsafe { mem::transmute::<State<'_>, State<'_>>(state) };
        *evm.tx_env_mut() = mem::take(frame.tx_env_mut());
        *evm.ext_mut() = frame.ext().clone();
        evm.set_block(*frame.block());
        self.sync_database_policy(evm);
    }

    /// Prepares `tx` to execute as a nested transaction of the running one on the EVM
    /// [`Self::nested_evm`] builds.
    pub fn prepare_nested(
        &self,
        evm: &mut Evm<'_, F::Types>,
        tx: Recovered<<F::Types as EvmTypesHost>::Tx>,
        env: Option<EvmEnv<F::Types>>,
        ext: Option<<F::Types as EvmTypesHost>::EvmExt>,
    ) -> PreparedTx<F::Types> {
        PreparedTx {
            executor: self.nested_evm(evm, &tx, env, ext),
            tx,
            inactive: None,
            cursor: None,
            access_list: None,
        }
    }

    /// Prepares `tx` to execute on the inactive fork `id`, or the local context for `None`, and
    /// be accepted there, such as for `vm.transact` on another fork.
    ///
    /// Persistent accounts carry the running transaction's state into the fork, and the
    /// transaction's changes to them are merged back into the running transaction as journaled
    /// writes. The running transaction's other loaded accounts then take the fork's resulting
    /// state, see [`Self::rebase_onto_inactive`].
    pub fn prepare_on_inactive(
        &self,
        evm: &mut Evm<'_, F::Types>,
        id: Option<U256>,
        tx: Recovered<<F::Types as EvmTypesHost>::Tx>,
        env: Option<EvmEnv<F::Types>>,
        ext: Option<<F::Types as EvmTypesHost>::EvmExt>,
    ) -> eyre::Result<PreparedTx<F::Types>> {
        eyre::ensure!(id != self.forks.active(), "fork {} is active", id.unwrap_or_default());
        let Some(context) = self.forks.context(id) else {
            eyre::bail!("fork {} does not exist", id.unwrap_or_default());
        };
        let db = context.db.clone_backing();
        let env = env.unwrap_or(context.env);
        let ext = ext.unwrap_or_else(|| {
            let mut ext = context.ext.get();
            ext.for_next_transaction(&tx);
            ext
        });
        let factory = self.factory.configure_for(&db, &env);
        // A context that never ran gets its network genesis before the transaction.
        let is_forked = db.is_forked_mode();
        let fork_hardfork = db.active_fork_hardfork();
        let mut executor = factory.new_evm_with_ext(db, env, ext);
        if let Some(cache) = &context.cache {
            executor.state_mut().overlay_db_mut().cache = Cache::clone(cache);
        }
        if context.cache.is_none() || context.needs_init {
            factory.initialize_evm(&mut executor, is_forked);
            if is_forked {
                factory.upgrade_fork(executor.overlay_db_mut(), env.spec, fork_hardfork);
            }
        }

        // Carry the running transaction's accepted and in-flight persistent accounts over.
        self.materialize(evm);
        let mut running = evm.state().snapshot().into_state(self.forks.active_db());
        running.commit_transaction();
        self.forks.merge_persistent(
            &running.overlay_db().cache,
            &mut executor.state_mut().overlay_db_mut().cache,
        );
        let inactive = Some((id, self.forks.persistent.clone()));
        Ok(PreparedTx { executor, tx, inactive, cursor: None, access_list: None })
    }

    /// Stores the outcome of a [`PreparedTx`]: an inactive context's new accepted state.
    pub fn store_executed(&mut self, executed: ExecutedNested<F::Types>) -> TxResult<F::Types> {
        let ExecutedNested { result, context, .. } = executed;
        if let Some((id, cache)) = context {
            let context = self.forks.context_mut(id).expect("prepared context exists");
            context.cache = Some(cache);
        }
        result
    }

    /// Replaces the accounts the running transaction of `evm` loaded, except persistent ones,
    /// with their accepted state on the inactive fork `id`, or the local context for `None`, as
    /// journaled writes, such as after replaying transactions there.
    pub fn rebase_onto_inactive(
        &self,
        evm: &mut Evm<'_, F::Types>,
        id: Option<U256>,
    ) -> eyre::Result<()> {
        eyre::ensure!(id != self.forks.active(), "fork {} is active", id.unwrap_or_default());
        let Some(context) = self.forks.context(id) else {
            eyre::bail!("fork {} does not exist", id.unwrap_or_default());
        };
        let db = context.db.clone_backing();
        db.set_eip161(context.env.version.feature(EvmFeatures::EIP161));
        let mut source = State::new(db);
        if let Some(cache) = &context.cache {
            source.overlay_db_mut().cache = Cache::clone(cache);
        }
        rebase_loaded_accounts(evm.state_mut(), &mut source, &self.forks.persistent)?;
        Ok(())
    }

    /// Accepts the running state and stores it, with the running environment, in the active
    /// context. A fork keeps its own chain ID. Returns what the running transaction carries into
    /// the next context.
    fn suspend(&mut self, evm: &mut Evm<'_, F::Types>) -> Suspended {
        // The context keeps the whole state, which an isolated call only reads in place.
        self.detach(evm);
        // Fold the running transaction's execution so far into its network state before the
        // state is replaced.
        F::Types::sync_transaction(evm);
        let loaded_persistent = evm
            .state()
            .loaded_accounts()
            .map(|(address, _)| *address)
            .filter(|address| self.forks.is_persistent(address))
            .collect::<Vec<_>>();
        for address in loaded_persistent {
            if let Entry::Vacant(entry) = self.tx_original.entry(address) {
                // Read the accepted info without caching it, which would carry it into the next
                // context.
                let db = evm.overlay_db_mut();
                let info = match db.cache.accounts.get(&address) {
                    Some(info) => info.clone(),
                    None => db.db.get_account(&address).ok().flatten(),
                };
                entry.insert(info);
            }
        }
        let state = evm.state_mut();
        let loaded = loaded_slots(state);
        let mut warm = warm_accounts(state);
        let cold_slots = cold_account_warm_slots(state, &self.forks.persistent);
        let transient = take_transient(state);
        let context = self.active_mut();
        context.transient = transient;
        for (address, slots) in loaded {
            if state.account(&address).is_ok_and(|account| account.is_created()) {
                context.created.insert(address, true);
            }
            // Committing the running transaction below makes the slots' current values their
            // originals, so record the transaction-start ones SSTORE gas and refunds depend on.
            for key in &slots {
                if let Ok(slot) = state.storage_slot(&address, *key)
                    && slot.original() != slot.current()
                {
                    context.originals.entry(address).or_default().insert(*key, slot.original());
                }
            }
            context.loaded.entry(address).or_default().extend(slots);
        }
        // The running state holds the warmth the context resumed with in its prewarm set rather
        // than in loaded accounts. The context keeps it, and the next context carries what is
        // still warm of it, even if this visit did not touch it, but not what was cooled since,
        // such as by an isolated static call.
        let prewarm = state.prewarm_set();
        for (address, slots) in &context.warm {
            if prewarm.is_warm(address) {
                let slots = slots.iter().filter(|key| prewarm.is_storage_warm(address, key));
                warm.entry(*address).or_default().extend(slots);
            }
        }
        for (address, slots) in &warm {
            context.warm.entry(*address).or_default().extend(slots);
        }
        let accepted = AcceptedView::cache_of(evm.database()).cloned();
        let backing = self.active().db.clone_backing();
        let state = evm.state_mut();
        state.commit_transaction();
        let logs = mem::take(state.logs_mut());
        let prewarm = self.tx_prewarm.get_or_insert_with(|| state.prewarm_set().clone()).clone();
        // `resume` replaces the running state, so its committed overlay moves into the context's
        // accepted state and is shared with what the transaction carries over instead of being
        // copied. Dropping the EVM's view and the context's handle first leaves no other owner of
        // a shared accepted state, which is then updated in place.
        let overlay = state.overlay_db_mut();
        let local = mem::take(&mut overlay.cache);
        overlay.db = Box::new(backing);
        let ext = evm.ext().clone();
        let context = self.active_mut();
        context.cache = None;
        let cache = merge_accepted(accepted, local);
        context.cache = Some(Arc::clone(&cache));
        context.switched.clear();
        context.ext = StoredExt::new(&ext);
        self.store_env(evm_env(evm));
        let context = self.active();
        Suspended {
            cache,
            loaded: context.loaded.clone(),
            created: context.created.clone(),
            originals: context.originals.clone(),
            logs,
            prewarm,
            warm,
            cold_slots,
        }
    }

    /// Installs the active context into `evm`, carrying persistent accounts, logs and base warmth
    /// over from the suspended context. With `carry`, the loaded and created accounts of the
    /// suspended context are carried over as well.
    fn resume(
        &mut self,
        evm: &mut Evm<'_, F::Types>,
        suspended: Suspended,
        carry: bool,
        phase: ExecutionPhase,
    ) {
        let Suspended {
            cache: source,
            loaded: source_loaded,
            created: source_created,
            originals: source_originals,
            logs,
            mut prewarm,
            warm: source_warm,
            cold_slots: source_cold_slots,
        } = suspended;
        if carry {
            self.active_mut().inherit(&source_loaded, &source_created, &source);
        }
        let context = self.active_mut();
        let fresh = mem::take(&mut context.needs_init) || context.cache.is_none();
        // The running EVM owns the active context's accepted state.
        let mut cache = context.cache.take().map(Arc::unwrap_or_clone).unwrap_or_default();
        let mut loaded = mem::take(&mut context.loaded);
        let db = context.db.clone_backing();
        let env = context.env;
        let ext = context.ext.get();
        self.forks.merge_persistent(&source, &mut cache);
        self.forks.merge_persistent_loaded(&source_loaded, &mut loaded);
        let persistent_created = source_created
            .into_iter()
            .filter(|(address, _)| self.forks.is_persistent(address))
            .collect::<Vec<_>>();
        let persistent = self.forks.persistent.clone();
        let context = self.active_mut();
        context.loaded = loaded;
        context.created.retain(|address, _| {
            !persistent.contains(address) || !source.accounts.contains_key(address)
        });
        context.created.extend(persistent_created);
        let created = context.created.clone();
        // A selected context resumes with its own warmth from this
        // transaction, and a rolled one keeps every account warm that was, with slots for created
        // accounts. Loaded accounts can be cold, such as those that only the transaction around an
        // isolated call accessed. Persistent accounts keep their warmth.
        let mut warm = mem::take(&mut context.warm);
        if carry {
            for (address, slots) in &source_warm {
                let warm = warm.entry(*address).or_default();
                if created.contains_key(address) {
                    warm.extend(slots);
                }
            }
        }
        self.switch_slots.clear();
        for address in &persistent {
            if let Some(slots) = source_warm.get(address) {
                warm.entry(*address).or_default().extend(slots);
                self.switch_slots.insert(*address, slots.clone());
            }
        }
        for (address, slots) in &warm {
            prewarm.warm_storage(address, slots.iter().copied());
        }
        self.active_mut().warm = warm;
        // Persistent and carried accounts keep the originals they suspended with, other accounts
        // the ones of their previous visit to this context. Records this context kept for
        // persistent accounts can predate the running transaction's baseline, such as that of an
        // isolated call, so the suspended context's records replace them.
        let mut originals = mem::take(&mut self.active_mut().originals);
        originals.retain(|address, _| !persistent.contains(address));
        for (address, slots) in source_originals {
            if persistent.contains(&address) || (carry && created.contains_key(&address)) {
                originals.entry(address).or_default().extend(slots);
            }
        }

        let mut state = State::new(db.clone_backing());
        state.overlay_db_mut().cache = cache;
        *state.logs_mut() = logs;
        *state.prewarm_set_mut() = prewarm;
        *evm.state_mut() = state;
        // Before anything else journals, so a revert to a checkpoint taken before the switch keeps
        // as much of it as possible.
        put_transient(evm.state_mut(), mem::take(&mut self.active_mut().transient));
        evm.ext_mut().resume_context(ext);

        let factory = self.factory.configure_for(&db, &env);
        self.apply_env(&factory, evm, env, phase);
        evm.warm_precompiles();
        if fresh {
            let is_forked = db.is_forked_mode();
            factory.initialize_evm(evm, is_forked);
            if is_forked {
                factory.upgrade_fork(evm.overlay_db_mut(), env.spec, db.active_fork_hardfork());
            }
        }
        // After the network initialization, which can commit the overlay.
        self.active_mut().switched = restore_originals(evm.state_mut(), &originals);
        // The new transaction overlay does not know which accounts the transaction created, which
        // EIP-6780 `SELFDESTRUCT` depends on. Its database already holds their storage.
        for (address, _) in created.iter().filter(|(_, in_tx)| **in_tx) {
            if let Ok(mut account) = evm.state_mut().account(address)
                && account.exists()
            {
                account.mark_created();
            }
        }
        // Persistent slots warm while their account is cold, such as the test contract's after an
        // isolated static call cooled it, stay warm without warming the account, which the
        // prewarm set cannot express. Only slots this context caches, including the implicit zeros
        // of wiped storage, are loaded to warm them, so the switch reads nothing from the fork.
        let state = evm.state_mut();
        for (address, slots) in source_cold_slots {
            for key in slots {
                let cache = &state.overlay_db().cache;
                let cached = cache.accounts.contains_key(&address)
                    && cache
                        .storage
                        .get(&address)
                        .is_some_and(|storage| storage.wiped || storage.slots.contains_key(&key));
                if cached && state.storage_slot(&address, key).is_ok() {
                    state.set_storage_warm(&address, key, true);
                }
            }
        }
        F::Types::refresh_switched_transaction(evm, &self.tx_original);
    }

    /// Applies `env`, deferring a spec or chain ID change while a transaction is in flight.
    fn apply_env(
        &mut self,
        factory: &F,
        evm: &mut Evm<'_, F::Types>,
        env: EvmEnv<F::Types>,
        phase: ExecutionPhase,
    ) {
        let current = evm_env(evm);
        self.sync_database_policy(evm);
        if current.spec == env.spec && current.chain_id() == env.chain_id() {
            evm.set_block(env.block);
            // `evm` can be a frame EVM that already runs the pending environment while the frames
            // it suspended do not, so the request stays pending for them.
            self.pending_env = match phase {
                ExecutionPhase::InFlight if self.pending_env.is_some() => Some(env),
                _ => None,
            };
            return;
        }
        match phase {
            ExecutionPhase::Boundary => {
                factory.set_env(evm, env);
                self.sync_database_policy(evm);
                self.pending_env = None;
            }
            ExecutionPhase::InFlight => {
                evm.set_block(env.block);
                self.pending_env = Some(env);
            }
        }
    }

    /// Stores `env` as the active context's environment.
    ///
    /// A fork keeps the chain ID it was created or rolled with: a running change such as
    /// `vm.chainId` does not follow the fork to its next selection. The executor carries such a
    /// change to its next transaction instead.
    ///
    /// Call it after storing the context's accepted state, which a new spec can change, see
    /// [`Self::set_context_env`].
    fn store_env(&mut self, mut env: EvmEnv<F::Types>) {
        let active = self.forks.active();
        if active.is_some() {
            env.set_chain_id(self.active().env.chain_id());
        }
        self.set_context_env(active, env);
    }

    /// Returns the warm slots of persistent accounts the last fork switch carried into the next
    /// context.
    pub const fn switch_slots(&self) -> &AddressMap<HashSet<U256>> {
        &self.switch_slots
    }

    /// Returns the accounts the running transaction created that it held created when it last
    /// resumed the active context. A revert to a checkpoint taken before that switch drops their
    /// mark from the running state, although the switch, and the state it resumed, stay.
    pub fn resumed_created(&self) -> impl Iterator<Item = &Address> {
        self.active().created.iter().filter(|(_, in_tx)| **in_tx).map(|(address, _)| address)
    }

    /// Returns the accounts loaded in the running transaction, including accounts loaded as
    /// absent and accounts loaded before fork switches, with their loaded slots.
    ///
    /// Accepted state the running transaction did not load is not included.
    pub fn loaded_state(&self, state: &State<'_>) -> AddressMap<HashSet<U256>> {
        let mut loaded = self.active().loaded.clone();
        for (address, slots) in state.loaded_accounts() {
            loaded.entry(*address).or_default().extend(slots);
        }
        loaded
    }

    /// Returns the slots of `address` loaded in the running transaction, including before fork
    /// switches.
    pub fn loaded_storage(&self, state: &State<'_>, address: &Address) -> Vec<U256> {
        let mut slots =
            self.active().loaded.get(address).into_iter().flatten().copied().collect::<Vec<_>>();
        if let Some((_, loaded)) = state.loaded_accounts().find(|(loaded, _)| *loaded == address) {
            slots.extend(loaded);
        }
        slots.sort_unstable();
        slots.dedup();
        slots
    }

    /// Returns the slots of `address` that `state` holds on top of the accepted state it shares:
    /// the [loaded ones](Self::loaded_storage), those in its overlay and, for the state of an
    /// [isolated call](Self::isolated_evm), those that the transaction around the call holds.
    pub fn held_storage(&self, state: &State<'_>, address: &Address) -> Vec<U256> {
        let mut slots = self.loaded_storage(state, address);
        slots.extend(overlay_slots(state, address));
        if let Some(running) = RunningView::of(state.initial()) {
            slots.extend(running.storage_slots(address));
        }
        slots.sort_unstable();
        slots.dedup();
        slots
    }

    /// Adds what the transaction around an isolated call loaded before the call to what the running
    /// transaction loaded in the active context, so that snapshots and fork switches include it.
    pub fn record_loaded(&mut self, loaded: Vec<(Address, Vec<U256>)>) {
        let context = self.active_mut();
        for (address, slots) in loaded {
            context.loaded.entry(address).or_default().extend(slots);
        }
    }

    /// Returns storage keys retained from earlier context visits, attributed to their forks.
    /// These can be absent from the final pending state when an unchanged slot was read before
    /// a fork switch. Collect them before parking clears the active context's loaded keys.
    pub fn suspended_storage(&self) -> impl Iterator<Item = (Option<U256>, Address, U256)> + '_ {
        iter::once((None, &self.forks.local))
            .chain(self.forks.iter().map(|(id, entry)| (Some(id), &entry.context)))
            .flat_map(|(fork, context)| {
                context.loaded.iter().flat_map(move |(address, slots)| {
                    slots.iter().map(move |slot| (fork, *address, *slot))
                })
            })
    }

    /// Rebinds the running state's backing handle to its EVM's empty-account policy without
    /// changing another execution's policy. This only copies accepted state for an isolated call
    /// whose policy differs from that of the running transaction it reads.
    pub fn sync_database_policy(&self, evm: &mut Evm<'_, F::Types>) {
        let eip161 = evm.version().feature(EvmFeatures::EIP161);
        if let Some(running) = RunningView::of(evm.database()) {
            // The running transaction, whose state an isolated call reads, keeps its own policy.
            if running.eip161() != eip161 {
                self.materialize(evm);
            }
            return;
        }
        let db = self.forks.active_db();
        db.set_eip161(eip161);
        let overlay = evm.state_mut().overlay_db_mut();
        overlay.db = match AcceptedView::cache_of(&*overlay.db).cloned() {
            Some(accepted) => Box::new(AcceptedView::new(accepted, db)),
            None => Box::new(db),
        };
    }
}

/// What a running transaction carries from a suspended context into the next one.
struct Suspended {
    /// The suspended context's accepted state, the source of persistent and carried accounts.
    cache: Arc<Cache>,
    /// Accounts and slots loaded in the suspended context.
    loaded: AddressMap<HashSet<U256>>,
    /// Accounts created in the suspended context, and whether the running transaction created
    /// them.
    created: AddressMap<bool>,
    /// Transaction-start values of the slots changed in the suspended context.
    originals: AddressMap<HashMap<U256, U256>>,
    /// Logs of the running transaction.
    logs: Vec<Log>,
    /// Base warmth of the running transaction, such as its access list, without warmth carried
    /// by fork switches.
    prewarm: PrewarmSet,
    /// Accounts and slots warm in the running transaction.
    warm: AddressMap<HashSet<U256>>,
    /// Warm slots of persistent accounts the running transaction holds cold.
    cold_slots: AddressMap<HashSet<U256>>,
}

/// Clears `evm`'s inspector and returns the EVM without the borrows the inspector held, such as
/// to park an EVM whose inspector borrowed the lifecycle's owner.
///
/// # Safety
///
/// An EVM's lifetime bounds its inspector, which is cleared, and its databases and precompiles.
/// Those must outlive `'b`, the lifetime the caller chooses. The ones Foundry's factories and
/// [`ExecutionLifecycle`] install are owned (`'static`), except in the EVM of an isolated call,
/// which borrows the running transaction's state until it is
/// [materialized](ExecutionLifecycle::materialize).
pub unsafe fn release_inspector<'b, T: EvmTypes>(mut evm: Evm<'_, T>) -> Evm<'b, T> {
    evm.clear_inspector();
    let evm = mem::ManuallyDrop::new(evm);
    // SAFETY: The inspector is cleared and the caller guarantees the databases and precompiles
    // outlive `'b`. The value is moved out exactly once and the original is never dropped.
    unsafe { std::ptr::read((&raw const *evm).cast::<Evm<'b, T>>()) }
}

/// Applies a nested transaction's changes to the running transaction's `state` as journaled
/// writes and returns them as [`PersistentWrite`]s, for the caller to replay when an enclosing
/// call reverts, such as for `broadcastRawTransaction`.
///
/// Also returns the changes accepted into `state` instead, which no revert undoes, for the caller
/// to replay only when it discards the running state.
pub fn merge_untracked_nested_changes<T: EvmTypesHost>(
    state: &mut State<'_>,
    executed: &ExecutedTx<'_, '_, T>,
) -> DbResult<(Vec<PersistentWrite>, Vec<PersistentWrite>)> {
    // Accounts and slots the running transaction has not loaded start from the nested
    // transaction's writes.
    let unloaded = unloaded_changes(state, executed.account_changes());
    state.commit_source(&unloaded);
    let mut accepted = Vec::new();
    for change in unloaded.account_changes() {
        let address = change.address;
        let (balance, nonce) =
            change.original.map_or((U256::ZERO, 0), |info| (info.balance, info.nonce));
        if let Some(current) = change.current {
            if current.balance != balance {
                accepted.push(PersistentWrite::balance(address, balance, current.balance));
            }
            if current.nonce != nonce {
                accepted.push(PersistentWrite::Nonce {
                    address,
                    delta: i128::from(current.nonce) - i128::from(nonce),
                    nonce: current.nonce,
                    created: false,
                    replay: Replay::Delta,
                });
            }
            let extension = change.original.map(|info| &*info.extension).unwrap_or_default();
            if *current.extension != *extension {
                accepted.push(PersistentWrite::Extension(address, current.extension.clone()));
            }
        }
        accepted.extend(
            change
                .storage
                .changed_slots()
                .map(|(key, slot)| PersistentWrite::Slot(address, *key, slot.current)),
        );
    }
    let mut persistent = Vec::new();
    merge_changes(state, executed.account_changes(), |_| true, Some(&mut persistent), None)?;
    Ok((persistent, accepted))
}

/// Applies the changes of a nested transaction that `child` ran and detached into `pending` to the
/// running transaction's `state` like [`merge_untracked_nested_changes`], and also warms the
/// accounts and slots the nested transaction left warm, such as for `executeTransaction`.
///
/// Accounts the running transaction had already loaded keep their warmth, and accesses the nested
/// transaction reverted stay cold. Like the merged changes, the warmth survives reverts of the
/// enclosing calls.
///
/// Existing accounts the nested transaction self-destructed take the state of `destructed`, see
/// [`destructed_accounts`], and are only marked self-destructed. Without one, their balance is
/// emptied and the rest of their state is kept.
pub fn merge_untracked_pending_changes_with_warmth<T: EvmTypes>(
    state: &mut State<'_>,
    child: &mut Evm<'_, T>,
    pending: PendingState,
    destructed: AddressMap<DestructedAccount>,
) -> DbResult<Vec<PersistentWrite>> {
    // The detached accounts keep their warmth, which reattaching them to `child` exposes.
    let child = child.state_mut();
    child.set_pending_state(pending.clone());
    let warm = warm_accounts(child);
    child.clear_transaction_state();
    // Warm before merging, so that the merge journals the warmth as the accounts' previous one and
    // reverts of the enclosing calls restore it.
    let loaded = state.loaded_accounts().map(|(address, _)| *address).collect::<AddressSet>();
    for (address, slots) in warm {
        state.account(&address)?;
        if !loaded.contains(&address) {
            state.set_account_warm(&address, true);
        }
        for key in slots {
            state.storage_slot(&address, key)?;
            state.set_storage_warm(&address, key, true);
        }
    }
    let mut persistent = Vec::new();
    merge_pending_changes(
        state,
        &pending,
        destructed,
        |change| !change.created,
        Some(&mut persistent),
    )?;
    Ok(persistent)
}

/// Applies the changes of a nested transaction detached into `pending` to the running
/// transaction's `state` as journaled writes, so they revert with the enclosing call.
///
/// An account the nested transaction self-destructed and `kept` selects keeps the state the
/// transaction left it in until the running transaction ends and destroys it: it takes the state of
/// `destructed`, see [`destructed_accounts`], and is only marked self-destructed. Without one, its
/// balance is emptied and the rest of its state is kept.
pub fn merge_pending_changes(
    state: &mut State<'_>,
    pending: &PendingState,
    mut destructed: AddressMap<DestructedAccount>,
    kept: impl Fn(&AccountChanges<'_>) -> bool,
    mut persistent: Option<&mut Vec<PersistentWrite>>,
) -> DbResult<()> {
    let destroyed = pending
        .account_changes()
        .filter(|change| change.selfdestructed && kept(change))
        .map(|change| (change.address, change.created))
        .collect::<AddressMap<_>>();
    let filter = |address: &Address| !destroyed.contains_key(address);
    // Its tracked merges, of isolated calls, go into the transaction's root frame, which no
    // revert outlives, so they need no storage reloads.
    merge_changes(state, pending.account_changes(), filter, persistent.as_deref_mut(), None)?;
    for (address, created) in destroyed {
        if let Some(DestructedAccount { info, code, slots }) = destructed.remove(&address) {
            let code = || Ok(code);
            apply_account(
                state,
                address,
                Some(&info),
                code,
                false,
                false,
                slots,
                persistent.as_deref_mut(),
            )?;
        } else {
            let balance = state.account(&address)?.balance();
            // Self-destruction empties the balance whatever it was, so a replay sets it.
            let write = PersistentWrite::balance(address, balance, U256::ZERO)
                .with_replay(Replay::Absolute);
            write.apply(state)?;
            if let Some(persistent) = persistent.as_deref_mut() {
                persistent.push(write);
            }
        }
        // An account the nested transaction created stays created, so that EIP-6780
        // `SELFDESTRUCT` in a later call of the running transaction still destroys it.
        if created {
            let mut account = state.account(&address)?;
            if !account.is_created() {
                account.mark_created();
            }
        }
        let write = PersistentWrite::Destruct(address);
        write.apply(state)?;
        if let Some(persistent) = persistent.as_deref_mut() {
            persistent.push(write);
        }
    }
    Ok(())
}

/// Returns the warmth of the running transaction in `state`: its base warm set and the accounts and
/// slots it warmed, for a transaction that continues in a replaced state.
pub fn warm_set(state: &mut State<'_>) -> PrewarmSet {
    let mut prewarm = state.prewarm_set().clone();
    for (address, slots) in warm_accounts(state) {
        prewarm.warm_storage(&address, slots);
    }
    prewarm
}

/// Undoes, without journaling, the warmth that the running transaction in `state` gained since
/// `checkpoint`, keeping all other warmth, including unjournaled changes made since.
pub fn restore_access_warmth(state: &mut State<'_>, checkpoint: &StateCheckpoint) {
    let mut accounts = AddressSet::default();
    let mut slots = Vec::new();
    // A callback that reverted to a snapshot or switched forks can leave a shorter journal.
    for entry in state.journal().get(checkpoint.journal_len()..).unwrap_or_default() {
        match entry {
            // Any account mutation journals an entry; only one taken while cold means it was
            // warmed since.
            JournalEntry::AccountChange { address, previous_flags, .. }
                if !previous_flags.contains(AccountFlags::WARM) =>
            {
                accounts.insert(*address);
            }
            JournalEntry::StorageWarmed { address, key } => slots.push((*address, *key)),
            _ => {}
        }
    }
    for address in accounts {
        state.set_account_warm(&address, false);
    }
    for (address, key) in slots {
        state.set_storage_warm(&address, key, false);
    }
}

/// Returns the accounts the running transaction in `state` loaded and that are warm, with their
/// warm slots.
pub fn warm_accounts(state: &mut State<'_>) -> AddressMap<HashSet<U256>> {
    let loaded = loaded_slots(state);
    let mut warm = AddressMap::default();
    for (address, slots) in loaded {
        if !state.account(&address).is_ok_and(|account| account.is_warm()) {
            continue;
        }
        let slots = slots
            .into_iter()
            .filter(|key| state.storage_slot(&address, *key).is_ok_and(|slot| slot.is_warm()))
            .collect();
        warm.insert(address, slots);
    }
    warm
}

/// Returns the warm slots of the `persistent` accounts the running transaction in `state` loaded
/// but holds cold, such as the test contract after an isolated static call cooled it.
fn cold_account_warm_slots(
    state: &mut State<'_>,
    persistent: &AddressSet,
) -> AddressMap<HashSet<U256>> {
    let loaded = state
        .loaded_accounts()
        .filter(|(address, _)| persistent.contains(*address))
        .map(|(address, slots)| (*address, slots.copied().collect::<Vec<_>>()))
        .collect::<Vec<_>>();
    let mut warm = AddressMap::default();
    for (address, slots) in loaded {
        if state.account(&address).is_ok_and(|account| account.is_warm()) {
            continue;
        }
        let slots = slots
            .into_iter()
            .filter(|key| state.storage_slot(&address, *key).is_ok_and(|slot| slot.is_warm()))
            .collect::<HashSet<_>>();
        if !slots.is_empty() {
            warm.insert(address, slots);
        }
    }
    warm
}

/// Removes and returns the transient storage of the running transaction in `state`, as address, key
/// and value, sorted so writing it back is deterministic.
pub fn take_transient(state: &mut State<'_>) -> Vec<(Address, U256, U256)> {
    // `tstore` journals every change and the journal is only cleared together with transient
    // storage, so the journal names every address that holds some.
    let addresses = state
        .journal()
        .iter()
        .filter_map(|entry| match entry {
            JournalEntry::TransientStorageChange { address, .. } => Some(*address),
            _ => None,
        })
        .collect::<AddressSet>();
    let mut transient = Vec::new();
    for address in addresses {
        for (key, value) in state.take_transient_storage(&address) {
            transient.push((address, key, value));
        }
    }
    transient.sort_unstable();
    transient
}

/// Writes `transient` storage taken with [`take_transient`] into the running transaction in
/// `state`.
pub fn put_transient(state: &mut State<'_>, transient: Vec<(Address, U256, U256)>) {
    for (address, key, value) in transient {
        state.tstore(&address, &key, &value);
    }
}

/// Sets the hash of block `number` in the running `state`.
///
/// The hash is not a change of the running transaction, so an execution that is not committed
/// keeps it: it goes into the accepted state as well. An
/// [isolated call](ExecutionLifecycle::isolated_evm) loses it when it ends, unless it replaced the
/// running state.
pub fn set_block_hash(state: &mut State<'_>, number: U256, hash: B256) {
    let overlay = state.overlay_db_mut();
    overlay.insert_block_hash(&number, &hash);
    AcceptedView::set_block_hash(&mut *overlay.db, number, hash);
}

/// Turns the accepted values of the slots of `originals` in the fresh `state` back into pending
/// writes of the running transaction over their transaction-start values.
///
/// The accepted state takes the transaction-start values as well, since committing the
/// transaction only writes slots whose values differ from their originals. Returns the replaced
/// accepted values.
fn restore_originals(
    state: &mut State<'_>,
    originals: &AddressMap<HashMap<U256, U256>>,
) -> AddressMap<HashMap<U256, U256>> {
    let mut pending = PendingState::default();
    let mut switched = AddressMap::<HashMap<_, _>>::default();
    for (address, slots) in originals {
        let Ok(info) = state.account_info_untracked(address) else { continue };
        pending.insert_account(*address, info.clone(), info);
        for (key, original) in slots {
            if let Ok(current) = state.storage_slot_untracked(address, key) {
                pending.insert_storage(*address, *key, *original, current);
                switched.entry(*address).or_default().insert(*key, current);
                let cache = &mut state.overlay_db_mut().cache;
                cache.storage.entry(*address).or_default().slots.insert(*key, *original);
            }
        }
    }
    state.set_pending_state(pending);
    switched
}

/// Applies a nested transaction's `changes` to the accounts selected by `filter` to `state` as
/// journaled writes, also recorded in `persistent` if given.
///
/// Changes only carry changed code, so the code of an account whose code hash differs from
/// `state`'s is read from `source`, the nested transaction's database. Without one, the nested
/// transaction ran over a copy of `state`, where an unchanged code hash is already `state`'s.
///
/// Returns a [`PersistentWrite::ReloadDiscarded`] for each account whose storage a journaled
/// creation discarded, for the caller to replay when an enclosing call reverts.
fn merge_changes<'c>(
    state: &mut State<'_>,
    changes: impl Iterator<Item = AccountChanges<'c>>,
    filter: impl Fn(&Address) -> bool,
    mut persistent: Option<&mut Vec<PersistentWrite>>,
    mut source: Option<&mut CacheDB<Box<dyn DynDatabase + '_>>>,
) -> DbResult<Vec<PersistentWrite>> {
    let mut reloads = Vec::new();
    for change in changes.filter(|change| change.is_changed()) {
        let address = change.address;
        if !filter(&address) {
            continue;
        }
        let created_before = state.account(&address)?.is_created();
        // An isolated call holds created the accounts the running transaction created. One that
        // only carries that mark back has nothing to merge, and merging it would journal it again
        // on every later call.
        if persistent.is_none() && created_before && is_created_mark_only(&change) {
            continue;
        }
        // An account the running transaction already created keeps the storage it holds.
        let created = change.created && !created_before;
        // An account the nested transaction created starts from empty storage, as it did there.
        // Journaled writes discard it with the creation and zero its loaded slots, including the
        // ones it writes, which load first so that a revert of the enclosing call restores them.
        // Slots first read under the creation keep that zero, which the returned reload undoes.
        // Untracked writes, a destroyed account, and an account the running transaction holds
        // with code or a nonce wipe it instead.
        let tracked = created && persistent.is_none() && change.current.is_some();
        if tracked {
            for (key, _) in change.storage.changed_slots() {
                state.storage_slot(&address, *key)?;
            }
        }
        let discarded = tracked
            && state.create_account(&address, &address, &U256::ZERO, EvmFeatures::empty())?.is_ok();
        let zeroed = if discarded {
            let zeroed = state
                .loaded_accounts()
                .find(|(loaded, _)| **loaded == address)
                .map(|(_, slots)| slots.copied().collect::<Vec<_>>())
                .unwrap_or_default();
            reloads.push(PersistentWrite::ReloadDiscarded(address, zeroed.clone()));
            zeroed
        } else {
            Vec::new()
        };
        {
            let mut account = state.account(&address)?;
            account.touch();
            if created && !discarded {
                account.mark_created();
            }
        }
        let code = || match (change.code, change.current, source.as_deref_mut()) {
            (Some((_, code)), ..) => Ok(code.clone()),
            (None, Some(info), Some(source)) if !info.is_empty_code_hash() => {
                source.get_code_by_hash(&info.code_hash)
            }
            _ => Ok(Bytecode::default()),
        };
        let wiped = (created && !discarded) || change.current.is_none() || change.storage.wiped;
        let reset = change.created || change.current.is_none();
        let slots = zeroed
            .into_iter()
            .map(|key| (key, U256::ZERO))
            .chain(change.storage.changed_slots().map(|(key, slot)| (*key, slot.current)));
        apply_account(
            state,
            address,
            change.current,
            code,
            wiped,
            reset,
            slots,
            persistent.as_deref_mut(),
        )?;
    }
    Ok(reloads)
}

/// Returns whether `change` only marks an account created, without changing it or touching it.
fn is_created_mark_only(change: &AccountChanges<'_>) -> bool {
    change.created
        && !change.selfdestructed
        && !change.touched
        && change.code.is_none()
        && change.original == change.current
        && !change.storage.is_changed()
}

/// Returns the `changes` to accounts and storage slots the running transaction in `state` has not
/// loaded, as a pending state to accept. Accounts that were created, self-destructed, wiped or
/// given code are left out.
fn unloaded_changes<'c>(
    state: &State<'_>,
    changes: impl Iterator<Item = AccountChanges<'c>>,
) -> PendingState {
    let loaded = state
        .loaded_accounts()
        .map(|(address, slots)| (*address, slots.copied().collect::<HashSet<_>>()))
        .collect::<AddressMap<_>>();
    let mut pending = PendingState::default();
    for change in changes.filter(|change| change.is_changed()) {
        if change.created
            || change.selfdestructed
            || change.storage.wiped
            || change.code.is_some()
            || change.current.is_none()
        {
            continue;
        }
        let loaded = loaded.get(&change.address);
        // A loaded account keeps its info, which merges as a journaled write.
        let current = if loaded.is_some() { change.original } else { change.current };
        pending.insert_account(change.address, change.original.cloned(), current.cloned());
        for (key, slot) in change.storage.changed_slots() {
            if !loaded.is_some_and(|slots| slots.contains(key)) {
                pending.insert_storage(change.address, *key, slot.original, slot.current);
            }
        }
    }
    pending
}

/// Replaces the accounts the running transaction in `state` loaded, except persistent ones, with
/// their accepted state in `source`, as journaled writes: info and loaded storage slots.
///
/// Used after replaying transactions on a fork while another one is active.
fn rebase_loaded_accounts(
    state: &mut State<'_>,
    source: &mut State<'_>,
    persistent: &AddressSet,
) -> DbResult<()> {
    let loaded = state
        .loaded_accounts()
        .filter(|(address, _)| !persistent.contains(*address))
        .map(|(address, slots)| (*address, slots.copied().collect::<Vec<_>>()))
        .collect::<Vec<_>>();
    for (address, keys) in loaded {
        let info = source.account_info_untracked(&address)?;
        let slots = keys
            .into_iter()
            .map(|key| Ok((key, source.storage_slot_untracked(&address, &key)?)))
            .collect::<DbResult<Vec<_>>>()?;
        let code = || match info.as_ref().map(|info| (info.code_hash, &info.code)) {
            Some((code_hash, None)) if code_hash != KECCAK256_EMPTY => {
                source.overlay_db_mut().get_code_by_hash(&code_hash)
            }
            Some((_, code)) => Ok(code.clone().unwrap_or_default()),
            None => Ok(Bytecode::default()),
        };
        apply_account(state, address, info.as_ref(), code, false, false, slots, None)?;
    }
    Ok(())
}

/// Sets the account at `address` in `state` to `info`, or to no account, and writes `slots` to
/// its storage after wiping it if `wiped`, as journaled writes, also recorded in `persistent` if
/// given. Fields that already hold their value are left alone; `code` is only built when the code
/// hash changes.
///
/// If `reset`, such as for an account the nested transaction created or destroyed, the nonce is
/// recorded as an absolute write even when it already holds its value, so that a replay does not
/// bring back the value it replaced, and so is the emptied balance of a destroyed account. A
/// created account keeps the balance it had, which may come from transfers a revert undoes.
///
/// A journaled wipe is not undone by a revert of the enclosing call: evm2 does not journal the
/// wipe marker, and slots the running transaction never loaded cannot be cleared one by one.
/// [`merge_changes`] discards the storage of tracked creations through the journaled creation
/// instead.
#[expect(clippy::too_many_arguments)]
fn apply_account(
    state: &mut State<'_>,
    address: Address,
    info: Option<&AccountInfo>,
    code: impl FnOnce() -> DbResult<Bytecode>,
    wiped: bool,
    reset: bool,
    slots: impl IntoIterator<Item = (U256, U256)>,
    mut persistent: Option<&mut Vec<PersistentWrite>>,
) -> DbResult<()> {
    let mut record = |write| {
        if let Some(persistent) = persistent.as_deref_mut() {
            persistent.push(write);
        }
    };
    {
        let mut account = state.account(&address)?;
        let (balance, nonce, code_hash) = info.map_or((U256::ZERO, 0, KECCAK256_EMPTY), |info| {
            (info.balance, info.nonce, info.code_hash)
        });
        let emptied = reset && info.is_none();
        if emptied || account.balance() != balance {
            let write = PersistentWrite::balance(address, account.balance(), balance);
            record(if emptied { write.with_replay(Replay::Absolute) } else { write });
            account.set_balance(balance);
        }
        if reset || account.nonce() != nonce {
            let previous = account.nonce();
            account.set_nonce(nonce);
            record(if reset {
                // Like the code, the reset outlives the creation flag a revert undoes.
                PersistentWrite::Nonce {
                    address,
                    delta: i128::from(nonce) - i128::from(previous),
                    nonce,
                    created: false,
                    replay: Replay::Absolute,
                }
            } else {
                PersistentWrite::nonce(&account, previous)
            });
        }
        if account.code_hash() != code_hash {
            let code = code()?;
            record(PersistentWrite::Code(address, code_hash, code.clone()));
            account.set_code(code_hash, code);
        }
        let extension = info.map(|info| info.extension.clone()).unwrap_or_default();
        if account.get().map(|info| &*info.extension).unwrap_or_default() != &*extension {
            record(PersistentWrite::Extension(address, extension.clone()));
            account.set_extension(extension);
        }
    }
    if wiped {
        record(PersistentWrite::Wipe(address));
        state.storage(&address)?.wipe();
    }
    for (key, value) in slots {
        // A slot the account already holds, such as one the nested transaction only read, is not
        // a write.
        let mut slot = state.storage_slot(&address, key)?;
        if slot.current() != value {
            record(PersistentWrite::Slot(address, key, value));
            slot.set(value);
        }
    }
    Ok(())
}

/// Returns the accounts `state` loaded with their loaded slots.
pub fn loaded_slots(state: &State<'_>) -> Vec<(Address, Vec<U256>)> {
    state.loaded_accounts().map(|(address, slots)| (*address, slots.copied().collect())).collect()
}

/// Returns the [loaded slots](loaded_slots) of the running transaction that `state`, the state of
/// an [isolated call](ExecutionLifecycle::isolated_evm), reads in place, or `None` if it reads
/// none.
pub fn running_loaded_slots(state: &State<'_>) -> Option<Vec<(Address, Vec<U256>)>> {
    RunningView::of(state.initial()).map(RunningView::loaded_slots)
}

/// Returns a copy of `code`, with the same hash, that shares no allocation with it.
fn unshared_code(code: &Bytecode) -> Bytecode {
    if code.is_empty() {
        return code.clone();
    }
    let copy = match code.eip7702_address() {
        Some(address) => Bytecode::new_eip7702(address),
        None => Bytecode::new_legacy(code.original_byte_slice().to_vec().into()),
    };
    copy.seed_hash(code.hash_slow());
    copy
}

/// Merges `local`, the overlay of an execution, into the `accepted` state that the execution read
/// through a shared view, in place unless something else holds it. Without a view, the overlay
/// holds the whole accepted state.
fn merge_accepted(accepted: Option<Arc<Cache>>, local: Cache) -> Arc<Cache> {
    let Some(mut accepted) = accepted else { return Arc::new(local) };
    Arc::make_mut(&mut accepted).merge(local);
    accepted
}
