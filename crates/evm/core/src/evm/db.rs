//! Backing databases.
//!
//! A backing database only serves reads that miss evm2's accepted-state overlay. Fork lifecycle,
//! snapshots and cheatcode policy live in [`ForkRegistry`](super::ForkRegistry) and
//! [`ExecutionLifecycle`](super::ExecutionLifecycle), not here.

use crate::{cancellation, fork::prefetch};
use alloy_network::Network;
use alloy_primitives::{Address, B256, Bytes, U256, map::B256Map};
use evm2::{
    DatabaseError, EvmFeatures,
    bytecode::Bytecode,
    evm::{
        AccountFlags, AccountInfo, Cache, DbResult, DynDatabase, EmptyDB, InMemoryDB, JournalEntry,
        NonStaticAny, State,
    },
    interpreter::Word,
};
use foundry_evm_hardforks::FoundryHardfork;
use foundry_fork_db::{ForkBlockEnv, SharedBackend};
use parking_lot::RwLock;
use std::{
    any::TypeId,
    cell::RefCell,
    mem,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

/// Database view the factory needs at construction time.
pub trait FoundryDatabase: DynDatabase {
    /// Whether the database is currently in forked mode.
    fn is_forked_mode(&self) -> bool {
        false
    }

    /// Returns the source chain ID of the active fork, independent of execution overrides.
    fn active_fork_source_chain_id(&self) -> Option<u64> {
        None
    }

    /// Returns the hardfork the active fork's remote state is at, independent of the execution
    /// spec, or `None` if it is unknown.
    fn active_fork_hardfork(&self) -> Option<FoundryHardfork> {
        None
    }

    /// Drops remotely cached state of `address`, so the next read refetches it.
    fn evict_account(&self, _address: &Address) {}

    /// Drops a remotely cached storage slot, so the next read refetches it.
    fn evict_storage(&self, _address: &Address, _slot: &U256) {}

    /// Sets whether the execution reading this database applies EIP-161, under which empty
    /// accounts do not exist.
    fn set_eip161(&self, _eip161: bool) {}

    /// Prefetches the remote state a call is about to read, if this database reads a remote
    /// fork. With `overrides`, the `local` state over this database goes along as overrides.
    /// A call sent without overrides is skipped when the fork loaded its target without code. It
    /// is also skipped when `local` holds its target but the fork never loaded it.
    fn prefetch_call(
        &self,
        _caller: Address,
        _target: Address,
        _value: U256,
        _input: Bytes,
        _local: Option<&Cache>,
        _overrides: bool,
    ) {
    }

    /// Stops sharing the code this handle builds from its source with the handles it was cloned
    /// from, see [`ExecutionLifecycle::unshare_code`](super::ExecutionLifecycle::unshare_code).
    fn unshare_code(&mut self) {}
}

impl FoundryDatabase for EmptyDB {}

impl FoundryDatabase for LocalDb {}

impl FoundryDatabase for InMemoryDB {}

/// A shareable backing database: every fork and every nested transaction reads through its own
/// handle to the same source.
pub trait BackingDb: FoundryDatabase + Send + Sync + 'static {
    /// Returns another handle to the same source.
    fn clone_backing(&self) -> Box<dyn BackingDb>;
}

impl<D: FoundryDatabase + Clone + Send + Sync + 'static> BackingDb for D {
    fn clone_backing(&self) -> Box<dyn BackingDb> {
        Box::new(self.clone())
    }
}

impl FoundryDatabase for Box<dyn BackingDb> {
    fn is_forked_mode(&self) -> bool {
        (**self).is_forked_mode()
    }

    fn active_fork_source_chain_id(&self) -> Option<u64> {
        (**self).active_fork_source_chain_id()
    }

    fn active_fork_hardfork(&self) -> Option<FoundryHardfork> {
        (**self).active_fork_hardfork()
    }

    fn evict_account(&self, address: &Address) {
        (**self).evict_account(address);
    }

    fn evict_storage(&self, address: &Address, slot: &U256) {
        (**self).evict_storage(address, slot);
    }

    fn set_eip161(&self, eip161: bool) {
        (**self).set_eip161(eip161);
    }

    fn prefetch_call(
        &self,
        caller: Address,
        target: Address,
        value: U256,
        input: Bytes,
        local: Option<&Cache>,
        overrides: bool,
    ) {
        (**self).prefetch_call(caller, target, value, input, local, overrides);
    }

    fn unshare_code(&mut self) {
        (**self).unshare_code();
    }
}

/// How many block hashes of local chains a thread remembers, which includes all that one `vm.roll`
/// stores in the EIP-2935 history contract.
const LOCAL_BLOCK_HASHES: usize = crate::eip2935::HISTORY_SERVE_WINDOW.next_power_of_two();

thread_local! {
    /// Blocks of local chains and their hashes, at the index of the block number modulo
    /// [`LOCAL_BLOCK_HASHES`]. Empty until the first one.
    static LOCAL_BLOCKS: RefCell<Vec<(U256, B256)>> = const { RefCell::new(Vec::new()) };
}

/// The backing database of a local chain, which starts without any state.
///
/// It is an [`EmptyDB`], which derives the hash of each block from its number, but remembers these
/// hashes, because `vm.roll` reads them for all blocks that it skips.
#[derive(Clone, Copy, Debug, Default)]
pub struct LocalDb(EmptyDB);

impl DynDatabase for LocalDb {
    fn get_account(&mut self, address: &Address) -> DbResult<Option<AccountInfo>> {
        self.0.get_account(address)
    }

    fn get_code_by_hash(&mut self, code_hash: &B256) -> DbResult<Bytecode> {
        self.0.get_code_by_hash(code_hash)
    }

    fn get_storage(&mut self, address: &Address, key: &U256) -> DbResult<U256> {
        self.0.get_storage(address, key)
    }

    fn get_block_hash(&mut self, number: &U256) -> DbResult<B256> {
        LOCAL_BLOCKS.with_borrow_mut(|blocks| {
            if blocks.is_empty() {
                let genesis = (U256::ZERO, self.0.get_block_hash(&U256::ZERO)?);
                blocks.resize(LOCAL_BLOCK_HASHES, genesis);
            }
            let block = &mut blocks[number.as_limbs()[0] as usize % LOCAL_BLOCK_HASHES];
            if block.0 != *number {
                *block = (*number, self.0.get_block_hash(number)?);
            }
            Ok(block.1)
        })
    }
}

/// Converts accounts of the fork cache, which holds raw code, into evm2 accounts.
///
/// Each distinct code is built into [`Bytecode`] once and shared by every account that reads it
/// and every handle cloned from this one, so loads do not copy code and its jump analysis is
/// reused.
#[derive(Clone, Debug, Default)]
pub struct ForkCode(Arc<RwLock<B256Map<Bytecode>>>);

impl ForkCode {
    /// Returns the fork cache's `account` as an evm2 account.
    pub fn account(&self, account: foundry_fork_db::AccountInfo) -> AccountInfo {
        let code = account.code.map(|code| self.bytecode(account.code_hash, code));
        AccountInfo {
            extension: account.extension.into(),
            ..AccountInfo::new(account.balance, account.nonce, account.code_hash, code)
        }
    }

    /// Returns the bytecode of `code`, whose hash is `code_hash`.
    fn bytecode(&self, code_hash: B256, code: alloy_primitives::Bytes) -> Bytecode {
        if code.is_empty() {
            return Bytecode::new();
        }
        if let Some(bytecode) = self.0.read().get(&code_hash) {
            return bytecode.clone();
        }
        self.0.write().entry(code_hash).or_insert_with(|| Bytecode::from_stored(code)).clone()
    }

    /// Returns the code with `code_hash` that an account of `db` holds.
    pub fn code_by_hash(
        &self,
        db: &foundry_fork_db::cache::MemDb,
        code_hash: B256,
    ) -> Option<Bytecode> {
        if let Some(bytecode) = self.0.read().get(&code_hash) {
            return Some(bytecode.clone());
        }
        let code =
            db.accounts.read().values().find_map(|info| {
                (info.code_hash == code_hash).then(|| info.code.clone()).flatten()
            })?;
        Some(self.bytecode(code_hash, code))
    }
}

/// A remote fork's backing database: Foundry's RPC-backed fork cache, read by evm2.
///
/// The fork cache stores raw remote accounts. This adapter converts them into evm2 accounts and
/// supplies the source chain identity and hardfork and the execution spec's empty-account policy.
#[derive(Debug)]
pub struct ForkDb<D> {
    db: D,
    source_chain_id: u64,
    /// Hardfork of the forked block, if known.
    hardfork: Option<FoundryHardfork>,
    /// Whether empty accounts do not exist (EIP-161), local to this execution's handle.
    eip161: AtomicBool,
    /// Bytecode built from the fork cache, shared by the handles cloned from this one.
    code: ForkCode,
}

impl<D> ForkDb<D> {
    /// Wraps a fork cache whose remote state belongs to `source_chain_id` and is at `hardfork`, if
    /// known.
    pub fn new(db: D, source_chain_id: u64, hardfork: Option<FoundryHardfork>) -> Self {
        Self {
            db,
            source_chain_id,
            hardfork,
            eip161: AtomicBool::new(true),
            code: ForkCode::default(),
        }
    }

    /// Returns the wrapped fork cache.
    pub const fn inner(&self) -> &D {
        &self.db
    }
}

impl<D: Clone> Clone for ForkDb<D> {
    fn clone(&self) -> Self {
        Self {
            db: self.db.clone(),
            source_chain_id: self.source_chain_id,
            hardfork: self.hardfork,
            eip161: AtomicBool::new(self.eip161.load(Ordering::Relaxed)),
            code: self.code.clone(),
        }
    }
}

/// Every read that can wait for the remote makes the next poll of the running execution check its
/// cancellation, so that a loop over such reads stops after the current one.
impl<N: Network, B: ForkBlockEnv> DynDatabase for ForkDb<SharedBackend<N, B>> {
    fn get_account(&mut self, address: &Address) -> DbResult<Option<AccountInfo>> {
        cancellation::poll_soon();
        let info = self.db.account(*address).map_err(fatal)?.map(|info| self.code.account(info));
        // The fork cache reports accounts the remote does not hold as existing empty accounts.
        // From Spurious Dragon on an empty account does not exist (EIP-161), so load it as absent;
        // otherwise fresh EIP-7702 authorities would be refunded as existing ones. Before, the
        // remote cannot tell an existing empty account apart from an absent one; load it as
        // existing, as the account a historical call reaches usually is.
        Ok(existing_account(self.eip161.load(Ordering::Relaxed), info))
    }

    fn get_code_by_hash(&mut self, code_hash: &B256) -> DbResult<Bytecode> {
        // RPC cannot fetch code by hash; the fork cache stores it inline.
        self.code
            .code_by_hash(&self.db.data(), *code_hash)
            .ok_or_else(|| fatal(foundry_fork_db::DatabaseError::MissingCode(*code_hash)))
    }

    fn get_storage(&mut self, address: &Address, key: &U256) -> DbResult<U256> {
        cancellation::poll_soon();
        self.db.storage_at(*address, *key).map_err(fatal)
    }

    fn get_block_hash(&mut self, number: &U256) -> DbResult<B256> {
        cancellation::poll_soon();
        self.db.block_hash(u64::try_from(*number).map_err(fatal)?).map_err(fatal)
    }
}

impl<N: Network, B: ForkBlockEnv> FoundryDatabase for ForkDb<SharedBackend<N, B>> {
    fn is_forked_mode(&self) -> bool {
        true
    }

    fn active_fork_source_chain_id(&self) -> Option<u64> {
        Some(self.source_chain_id)
    }

    fn active_fork_hardfork(&self) -> Option<FoundryHardfork> {
        self.hardfork
    }

    fn evict_account(&self, address: &Address) {
        self.db.evict(*address, None);
    }

    fn evict_storage(&self, address: &Address, slot: &U256) {
        self.db.evict(*address, Some(*slot));
    }

    fn set_eip161(&self, eip161: bool) {
        self.eip161.store(eip161, Ordering::Relaxed);
    }

    fn prefetch_call(
        &self,
        caller: Address,
        target: Address,
        value: U256,
        input: Bytes,
        local: Option<&Cache>,
        overrides: bool,
    ) {
        prefetch::prefetch_call(&self.db, caller, target, value, input, local, overrides);
    }

    fn unshare_code(&mut self) {
        self.code = ForkCode::default();
    }
}

/// Returns `account`, which a database reports as an existing empty account when it does not hold
/// it, as an execution applying EIP-161 or not loads it. Under EIP-161 an empty account does not
/// exist, so it is loaded as absent.
pub fn existing_account(eip161: bool, account: Option<AccountInfo>) -> Option<AccountInfo> {
    account.filter(|account| !eip161 || !account.is_empty())
}

fn fatal(err: impl std::error::Error + Send + Sync + 'static) -> DatabaseError {
    DatabaseError::new(err, true)
}

/// A context's accepted state layered over its backing database, shared without copying.
///
/// EVMs start over this view, so creating one does not copy the accepted state; their overlay
/// only collects what they read and write. Snapshots share the accepted state as well, while
/// operations that write accepted accounts or storage into the overlay or need a copy of the whole
/// accepted state first materialize the view into the overlay (see
/// [`ExecutionLifecycle::materialize`](super::ExecutionLifecycle::materialize)).
pub(super) struct AcceptedView {
    cache: Arc<Cache>,
    backing: Box<dyn BackingDb>,
    /// See [`Self::has_absent_storage`].
    absent_storage: OnceLock<bool>,
}

impl Clone for AcceptedView {
    fn clone(&self) -> Self {
        Self::new(Arc::clone(&self.cache), self.backing.clone_backing())
    }
}

impl AcceptedView {
    /// Creates a view of the accepted state `cache` over `backing`.
    pub(super) const fn new(cache: Arc<Cache>, backing: Box<dyn BackingDb>) -> Self {
        Self { cache, backing, absent_storage: OnceLock::new() }
    }

    /// Returns the accepted state that `db` shares if it is an accepted view.
    pub(super) fn cache_of<'a>(db: &'a (dyn DynDatabase + '_)) -> Option<&'a Arc<Cache>> {
        Self::of(db).map(|view| &view.cache)
    }

    /// Returns `db` as an accepted view if it is one.
    pub(super) fn of<'a>(db: &'a (dyn DynDatabase + '_)) -> Option<&'a Self> {
        let db: &dyn NonStaticAny = db;
        // SAFETY: `db` is an accepted view, a type without lifetimes.
        (db.type_id() == TypeId::of::<Self>()).then(|| unsafe { db.downcast_ref_unchecked() })
    }

    /// Returns whether the accepted state holds storage of an account that does not exist.
    pub(super) fn has_absent_storage(&self) -> bool {
        *self.absent_storage.get_or_init(|| has_absent_storage(&self.cache, None))
    }

    /// Sets the hash of block `number` in the accepted state that `db` reads if it is an accepted
    /// view. This copies the state while others share it.
    pub(super) fn set_block_hash(db: &mut (dyn DynDatabase + '_), number: U256, hash: B256) {
        if Self::of(db).is_some() {
            let db: &mut dyn NonStaticAny = db;
            // SAFETY: `db` is an accepted view, a type without lifetimes.
            let view = unsafe { db.downcast_mut_unchecked::<Self>() };
            Arc::make_mut(&mut view.cache).block_hashes.insert(number, hash);
        }
    }
}

impl DynDatabase for AcceptedView {
    fn get_account(&mut self, address: &Address) -> DbResult<Option<AccountInfo>> {
        let account = match self.cache.accounts.get(address) {
            Some(account) => account.clone(),
            None => self.backing.get_account(address)?,
        };
        // Storage written to an absent account, such as by `vm.store`, is accepted without the
        // account. evm2 reads no storage for an absent account, so report it as an empty one.
        if account.is_none()
            && self
                .cache
                .storage
                .get(address)
                .is_some_and(|storage| storage.slots.values().any(|value| !value.is_zero()))
        {
            return Ok(Some(AccountInfo::default()));
        }
        Ok(account)
    }

    fn get_code_by_hash(&mut self, hash: &B256) -> DbResult<Bytecode> {
        match self.cache.contracts.get(hash) {
            Some(code) => Ok(code.clone()),
            None => self.backing.get_code_by_hash(hash),
        }
    }

    fn get_storage(&mut self, address: &Address, key: &Word) -> DbResult<Word> {
        if let Some(value) = cached_storage(&self.cache, address, key) {
            return Ok(value);
        }
        if matches!(self.cache.accounts.get(address), Some(None)) {
            return Ok(Word::ZERO);
        }
        self.backing.get_storage(address, key)
    }

    fn get_block_hash(&mut self, number: &Word) -> DbResult<B256> {
        match self.cache.block_hashes.get(number) {
            Some(hash) => Ok(*hash),
            None => self.backing.get_block_hash(number),
        }
    }
}

impl FoundryDatabase for AcceptedView {
    fn is_forked_mode(&self) -> bool {
        self.backing.is_forked_mode()
    }

    fn active_fork_source_chain_id(&self) -> Option<u64> {
        self.backing.active_fork_source_chain_id()
    }

    fn active_fork_hardfork(&self) -> Option<FoundryHardfork> {
        self.backing.active_fork_hardfork()
    }

    fn evict_account(&self, address: &Address) {
        self.backing.evict_account(address);
    }

    fn evict_storage(&self, address: &Address, slot: &U256) {
        self.backing.evict_storage(address, slot);
    }

    fn set_eip161(&self, eip161: bool) {
        self.backing.set_eip161(eip161);
    }

    fn prefetch_call(
        &self,
        caller: Address,
        target: Address,
        value: U256,
        input: Bytes,
        local: Option<&Cache>,
        overrides: bool,
    ) {
        self.backing.prefetch_call(caller, target, value, input, local, overrides);
    }
}

/// The state of a running transaction, read in place by the EVM of an isolated call.
///
/// An isolated call starts from the running transaction's state as if its changes were committed.
/// This view answers each read like [`State::committed_copy`] would, without copying the running
/// state, which is usually much larger than what the call reads. Operations that capture or
/// replace the isolated call's state copy the running one first (see
/// [`ExecutionLifecycle::materialize`](super::ExecutionLifecycle::materialize)).
///
/// Reads are not cached in the running state: an isolated call can change the remote they came
/// from, such as with `vm.rpc`, which the running transaction then has to see.
pub(super) struct RunningView<'a, 'db> {
    state: &'a mut State<'db>,
    /// Whether the running transaction applies EIP-161, see [`FoundryDatabase::set_eip161`].
    eip161: bool,
}

impl<'a, 'db> RunningView<'a, 'db> {
    /// Creates a view of `state`, for which [`Self::serves`] returned `true`. `eip161` tells
    /// whether its transaction applies EIP-161.
    pub(super) const fn new(state: &'a mut State<'db>, eip161: bool) -> Self {
        Self { state, eip161 }
    }

    /// Returns whether a view can serve `state` to isolated calls, which otherwise need a copy.
    ///
    /// It cannot if `state` holds storage of an account that does not exist, such as from
    /// `vm.store`: evm2 reads no storage of an account its database reports as absent, so only a
    /// state that holds the storage itself finds it. Neither can it if `state` itself reads another
    /// running state in place, which [`Self::materialized_cache`] would not copy.
    pub(super) fn serves(state: &mut State<'_>) -> bool {
        if RunningView::of(state.initial()).is_some() {
            return false;
        }
        let accepted = AcceptedView::of(state.initial());
        if accepted.is_some_and(AcceptedView::has_absent_storage) {
            return false;
        }
        let accepted = accepted.map(|accepted| &*accepted.cache);
        if has_absent_storage(&state.overlay_db().cache, accepted) {
            return false;
        }
        let with_storage = state
            .loaded_accounts()
            .filter_map(|(address, mut slots)| slots.next().map(|_| *address))
            .collect::<Vec<_>>();
        with_storage
            .iter()
            .all(|address| state.account(address).is_ok_and(|account| account.exists()))
    }

    /// Returns `db` as a running view if it is one.
    pub(super) fn of<'v>(db: &'v (dyn DynDatabase + '_)) -> Option<&'v RunningView<'v, 'v>> {
        let db: &dyn NonStaticAny = db;
        // SAFETY: `db` is a running view. Its lifetimes outlive `'v`, and a shared reference does
        // not allow storing anything that lives shorter in it.
        (db.type_id() == TypeId::of::<RunningView<'static, 'static>>())
            .then(|| unsafe { db.downcast_ref_unchecked() })
    }

    /// Returns whether the running transaction applies EIP-161.
    pub(super) const fn eip161(&self) -> bool {
        self.eip161
    }

    /// Returns the accounts and slots that the running transaction loaded.
    pub(super) fn loaded_slots(&self) -> Vec<(Address, Vec<U256>)> {
        super::loaded_slots(self.state)
    }

    /// Returns the slots of `address` that the running transaction loaded or holds in its overlay.
    pub(super) fn storage_slots(&self, address: &Address) -> impl Iterator<Item = U256> {
        self.state
            .loaded_accounts()
            .filter(move |(loaded, _)| *loaded == address)
            .flat_map(|(_, slots)| slots.copied())
            .chain(overlay_slots(self.state, address))
    }

    /// Copies the running transaction's whole accepted state, with its changes committed.
    pub(super) fn materialized_cache(&self) -> Cache {
        let committed = self.committed_cache();
        let Some(accepted) = AcceptedView::cache_of(self.state.initial()) else {
            return committed;
        };
        let mut cache = Cache::clone(accepted);
        cache.merge(committed);
        cache
    }

    /// Copies the running transaction's overlay, with its changes committed.
    fn committed_cache(&self) -> Cache {
        let mut committed = self.state.committed_copy(EmptyDB::default());
        mem::take(&mut committed.overlay_db_mut().cache)
    }

    /// Returns whether the running transaction created the account at `address`, which it loaded,
    /// and discarded the storage that the account held before.
    ///
    /// evm2 only shows this in the journal, so this adds an entry for the account and undoes it.
    fn discards_storage(&mut self, address: &Address) -> DbResult<bool> {
        let checkpoint = self.state.checkpoint();
        let mut account = self.state.account(address)?;
        if !account.is_created() {
            return Ok(false);
        }
        account.mark_created();
        drop(account);
        let discards = matches!(
            self.state.journal().last(),
            Some(JournalEntry::AccountChange { previous_flags, .. })
                if previous_flags.contains(AccountFlags::DISCARDS_STORAGE)
        );
        self.state.rollback(checkpoint, EvmFeatures::empty());
        Ok(discards)
    }

    /// Reads a slot that the running transaction's database reports as zero.
    ///
    /// The database finds no storage of an account that it holds as absent. If the running
    /// transaction has made such an account exist without creating it, such as with `vm.etch`,
    /// committing the account uncovers the storage that the backing database holds for it. A
    /// fork's remote can hold some, such as from `anvil_setStorageAt`.
    fn uncovered_storage(&mut self, address: &Address, key: &Word) -> DbResult<Word> {
        let absent = matches!(self.state.overlay_db().cache.accounts.get(address), Some(None));
        if !absent
            || self.state.account_info_untracked(address)?.is_none()
            || self.state.storage(address)?.is_wiped()
            || self.discards_storage(address)?
        {
            return Ok(Word::ZERO);
        }
        let overlay = self.state.overlay_db_mut();
        if let Some(value) = cached_storage(&overlay.cache, address, key) {
            return Ok(value);
        }
        let Some(accepted) = AcceptedView::of(&*overlay.db) else {
            return overlay.db.get_storage(address, key);
        };
        match cached_storage(&accepted.cache, address, key) {
            Some(value) => Ok(value),
            None => accepted.backing.clone_backing().get_storage(address, key),
        }
    }

    /// Runs `read`, which reads the slot at `key` of `address`, and drops what it cached.
    fn uncached(
        &mut self,
        address: &Address,
        key: &Word,
        read: impl FnOnce(&mut State<'db>) -> DbResult<Word>,
    ) -> DbResult<Word> {
        let storage = &self.state.overlay_db().cache.storage;
        let cached = storage.get(address).map(|storage| storage.slots.contains_key(key));
        let value = read(self.state);
        let storage = &mut self.state.overlay_db_mut().cache.storage;
        match cached {
            Some(true) => {}
            Some(false) => {
                if let Some(storage) = storage.get_mut(address) {
                    storage.slots.remove(key);
                }
            }
            None => {
                storage.remove(address);
            }
        }
        value
    }
}

impl DynDatabase for RunningView<'_, '_> {
    fn get_account(&mut self, address: &Address) -> DbResult<Option<AccountInfo>> {
        let cached = self.state.overlay_db().cache.accounts.get(address).cloned();
        let running = self.state.account_info_untracked(address)?;
        // Reading an account that the running transaction did not load caches it.
        let unloaded = cached.is_none()
            && self.state.overlay_db_mut().cache.accounts.remove(address).is_some();
        if unloaded || cached.as_ref() == Some(&running) {
            return Ok(running);
        }
        // Committing writes the accounts that changed. It leaves the accepted info of the others in
        // place, which differs from the loaded one if `vm.rpc` refreshed it before the running
        // transaction set the account back to what it started with.
        let account = self.state.account(address)?;
        if account.get() != account.original() {
            return Ok(running);
        }
        drop(account);
        let overlay = self.state.overlay_db_mut();
        let accepted = overlay.get_account(address);
        if cached.is_none() {
            overlay.cache.accounts.remove(address);
        }
        accepted
    }

    fn get_code_by_hash(&mut self, hash: &B256) -> DbResult<Bytecode> {
        let overlay = self.state.overlay_db_mut();
        match overlay.cache.contracts.get(hash) {
            Some(code) => Ok(code.clone()),
            None => overlay.db.get_code_by_hash(hash),
        }
    }

    fn get_storage(&mut self, address: &Address, key: &Word) -> DbResult<Word> {
        let value = if let Some(current) = self.state.get_storage(address, key) {
            // Committing writes the slots that changed, and those of a wiped account anew.
            let storage = self.state.storage(address)?;
            if storage.is_wiped() || storage.into_slot(*key)?.get().is_changed() {
                return Ok(current);
            }
            // It drops the storage that the account held before the running transaction created it,
            // which must not be read: a fork would request it from the remote.
            if self.discards_storage(address)? {
                return Ok(Word::ZERO);
            }
            // It leaves the accepted value of other slots in place. The loaded value differs from
            // the accepted one if the slot was first read during a creation of its account that was
            // reverted since.
            self.uncached(address, key, |state| state.read_committed_storage(address, key))?
        } else {
            self.uncached(address, key, |state| state.storage_slot_untracked(address, key))?
        };
        if value.is_zero() { self.uncovered_storage(address, key) } else { Ok(value) }
    }

    fn get_block_hash(&mut self, number: &Word) -> DbResult<B256> {
        let overlay = self.state.overlay_db_mut();
        match overlay.cache.block_hashes.get(number) {
            Some(hash) => Ok(*hash),
            None => overlay.db.get_block_hash(number),
        }
    }
}

/// Returns the slots of `address` that the overlay of `state` holds.
pub(super) fn overlay_slots(state: &State<'_>, address: &Address) -> impl Iterator<Item = U256> {
    let storage = state.overlay_db().cache.storage.get(address);
    storage.into_iter().flat_map(|storage| storage.slots.keys().copied())
}

/// Returns the value that `cache` holds for a slot, which is zero for the other slots of a wiped
/// account.
fn cached_storage(cache: &Cache, address: &Address, key: &Word) -> Option<Word> {
    let storage = cache.storage.get(address)?;
    storage.slots.get(key).copied().or_else(|| storage.wiped.then_some(Word::ZERO))
}

/// Returns whether `cache`, layered over `below` if given, holds storage of an account that neither
/// of them knows to exist.
fn has_absent_storage(cache: &Cache, below: Option<&Cache>) -> bool {
    let exists = |address: &Address| {
        [Some(cache), below]
            .into_iter()
            .flatten()
            .any(|cache| cache.accounts.get(address).is_some_and(Option::is_some))
    };
    // Checking the account first skips the slots of existing accounts, which a running
    // transaction holds many of, most of them zero after their first read.
    cache.storage.iter().any(|(address, storage)| {
        !exists(address) && storage.slots.values().any(|value| !value.is_zero())
    })
}
