//! Backing databases.
//!
//! A backing database only serves reads that miss evm2's accepted-state overlay. Fork lifecycle,
//! snapshots and cheatcode policy live in [`ForkRegistry`](super::ForkRegistry) and
//! [`ExecutionLifecycle`](super::ExecutionLifecycle), not here.

use crate::{cancellation, fork::prefetch};
use alloy_network::Network;
use alloy_primitives::{Address, B256, Bytes, U256, map::B256Map};
use evm2::{
    DatabaseError,
    bytecode::Bytecode,
    evm::{AccountInfo, Cache, DbResult, DynDatabase, EmptyDB, InMemoryDB, NonStaticAny},
    interpreter::Word,
};
use foundry_evm_hardforks::FoundryHardfork;
use foundry_fork_db::{ForkBlockEnv, SharedBackend};
use parking_lot::RwLock;
use std::{
    any::TypeId,
    sync::{
        Arc,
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
/// only collects what they read and write. Operations that capture or replace the whole state
/// first materialize the view into the overlay (see
/// [`ExecutionLifecycle`](super::ExecutionLifecycle)).
pub(super) struct AcceptedView {
    pub(super) cache: Arc<Cache>,
    pub(super) backing: Box<dyn BackingDb>,
}

impl Clone for AcceptedView {
    fn clone(&self) -> Self {
        Self { cache: Arc::clone(&self.cache), backing: self.backing.clone_backing() }
    }
}

impl AcceptedView {
    /// Returns whether `db` is an accepted view.
    pub(super) fn is(db: &dyn DynDatabase) -> bool {
        let db: &dyn NonStaticAny = db;
        db.type_id() == TypeId::of::<Self>()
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
        if let Some(storage) = self.cache.storage.get(address) {
            if let Some(value) = storage.slots.get(key) {
                return Ok(*value);
            }
            if storage.wiped {
                return Ok(Word::ZERO);
            }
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
