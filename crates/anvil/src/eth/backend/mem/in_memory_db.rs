//! The in memory DB

use crate::{
    eth::backend::db::{
        AccountInfo, AccountState, BLOCK_HASH_HISTORY, BlockEnv, BlockchainDb, Bytecode, Cache,
        CacheDB, DatabaseRef, DatabaseResult, Db, DbAccount, EmptyDb, MaybeForkedDatabase,
        MaybeFullDatabase, RevertStateSnapshotAction, SerializableAccountRecord, SerializableBlock,
        SerializableHistoricalStates, SerializableState, SerializableTransaction, StateDb,
        StateSnapshot, StateSnapshots, cache_block_hash,
    },
    mem::state::{
        DirtyAccount, StateRootCache, merge_dirty, record_dirty_changes, record_dirty_diff,
        state_root,
    },
};
use alloy_primitives::{
    Address, B256, Bytes, U256,
    map::{AddressMap, B256Map},
};
use alloy_rpc_types::EIP1186AccountProofResponse;
use evm2::evm::BlockStateAccumulator;
use imbl::HashMap as PersistentMap;
use parking_lot::Mutex;
use std::sync::{Arc, OnceLock};

/// In-memory local state with numbered snapshots.
#[derive(Clone, Debug, Default)]
pub struct MemDb {
    /// The state.
    pub inner: CacheDB<EmptyDb>,
    /// Snapshots of the state.
    pub state_snapshots: StateSnapshots<CacheDB<EmptyDb>>,
}

impl DatabaseRef for MemDb {
    fn basic_ref(&self, address: Address) -> DatabaseResult<Option<AccountInfo>> {
        self.inner.basic_ref(address)
    }

    fn code_by_hash_ref(&self, code_hash: B256) -> DatabaseResult<Bytecode> {
        self.inner.code_by_hash_ref(code_hash)
    }

    fn storage_ref(&self, address: Address, index: U256) -> DatabaseResult<U256> {
        self.inner.storage_ref(address, index)
    }

    fn block_hash_ref(&self, number: u64) -> DatabaseResult<B256> {
        self.inner.block_hash_ref(number)
    }
}

/// An in-memory database that incrementally maintains Anvil's mined-block state root.
#[derive(Debug, Default)]
pub struct StateRootDb {
    inner: MemDb,
    state_root: Mutex<StateRootCache>,
    history: Mutex<HistoricalStateCache>,
    /// Live cache head used to make sequential block-hash insertion constant-time.
    block_hash_head: Option<U256>,
}

impl StateRootDb {
    /// Creates a new database, optionally tracking the state used by block-history snapshots.
    ///
    /// Anvil disables history tracking when state history is pruned, since historical snapshots
    /// are never taken in that mode and the recorded dirty sets would accumulate without ever
    /// being drained. With tracking disabled, [`Db::current_state`] still returns a correct,
    /// freshly built snapshot.
    pub fn new(track_history: bool) -> Self {
        Self { history: Mutex::new(HistoricalStateCache::new(track_history)), ..Default::default() }
    }

    fn normalize_block_hashes(&mut self) {
        let block_hashes = &mut self.inner.inner.cache.block_hashes;
        let Some(head) = block_hashes.keys().copied().max() else {
            self.block_hash_head = None;
            return;
        };
        let min_number = head.saturating_sub(U256::from(BLOCK_HASH_HISTORY));
        block_hashes.retain(|cached, _| *cached >= min_number && *cached <= head);
        self.block_hash_head = Some(head);
    }
}

/// Incrementally maintained, structurally shared state used by block-history snapshots.
#[derive(Debug, Default)]
pub(crate) struct HistoricalStateCache {
    state: Option<PersistentStateDb>,
    dirty: AddressMap<DirtyAccount>,
    /// Disables recording and snapshot caching; set when historical snapshots are never taken.
    disabled: bool,
}

impl HistoricalStateCache {
    /// Creates a cache that records changes only if `track_history` is set.
    pub(crate) fn new(track_history: bool) -> Self {
        Self { disabled: !track_history, ..Default::default() }
    }

    pub(crate) fn record_changes(&mut self, changes: &BlockStateAccumulator) {
        if self.disabled {
            return;
        }
        record_dirty_changes(&mut self.dirty, changes);
    }

    pub(crate) fn record_account(&mut self, address: Address) {
        if self.disabled {
            return;
        }
        self.dirty.entry(address).or_default();
    }

    pub(crate) fn record_storage(&mut self, address: Address, slot: U256) {
        if self.disabled {
            return;
        }
        self.dirty.entry(address).or_default().storage.insert(slot);
    }

    pub(crate) fn record_block_hash(&mut self, number: U256, hash: B256, is_next: bool) {
        if self.disabled {
            return;
        }
        let Some(state) = &mut self.state else { return };
        if is_next {
            let min_number = number.saturating_sub(U256::from(BLOCK_HASH_HISTORY));
            if min_number > U256::ZERO {
                state.block_hashes.remove(&(min_number - U256::ONE));
            }
            state.block_hashes.insert(number, hash);
            return;
        }

        let head = state.block_hashes.keys().copied().max().map_or(number, |head| head.max(number));
        let min_number = head.saturating_sub(U256::from(BLOCK_HASH_HISTORY));
        state.block_hashes.retain(|cached, _| *cached >= min_number && *cached <= head);
        if number >= min_number {
            state.block_hashes.insert(number, hash);
        }
    }

    /// Records a revert to `cache`, whose accounts differ from the replaced ones as marked in
    /// `dirty`.
    pub(crate) fn record_revert(&mut self, cache: &Cache, dirty: &AddressMap<DirtyAccount>) {
        let Some(state) = &mut self.state else { return };
        state.block_hashes =
            cache.block_hashes.iter().map(|(number, hash)| (*number, *hash)).collect();
        merge_dirty(&mut self.dirty, dirty.clone());
    }

    pub(crate) fn invalidate(&mut self) {
        self.state = None;
        self.dirty.clear();
    }

    /// Returns a snapshot of `cache`, sharing everything unchanged since the previous snapshot.
    pub(crate) fn snapshot(&mut self, cache: &Cache) -> PersistentStateDb {
        if self.disabled {
            return PersistentStateDb::from_cache(cache);
        }
        let Some(state) = &mut self.state else {
            let state = PersistentStateDb::from_cache(cache);
            self.state = Some(state.clone());
            self.dirty.clear();
            return state;
        };

        for (address, dirty) in std::mem::take(&mut self.dirty) {
            let Some(account) = cache.accounts.get(&address) else {
                state.accounts.remove(&address);
                continue;
            };

            let storage = if dirty.reset_storage {
                account.storage.iter().map(|(slot, value)| (*slot, *value)).collect()
            } else {
                let mut storage = state
                    .accounts
                    .get(&address)
                    .map(|account| account.storage.clone())
                    .unwrap_or_default();
                for slot in dirty.storage {
                    if let Some(value) = account.storage.get(&slot) {
                        storage.insert(slot, *value);
                    } else {
                        storage.remove(&slot);
                    }
                }
                storage
            };

            let info = account_info_with_code(&account.info, &cache.contracts);
            if let Some(code) = &info.code {
                state.contracts.insert(info.code_hash, code.clone());
            }
            state.accounts.insert(
                address,
                Arc::new(PersistentAccount {
                    info,
                    account_state: account.account_state.clone(),
                    storage,
                }),
            );
        }

        state.full = OnceLock::new();
        state.clone()
    }
}

#[derive(Clone, Debug, Default)]
struct PersistentAccount {
    info: AccountInfo,
    account_state: AccountState,
    storage: PersistentMap<U256, U256>,
}

/// A read-only historical state whose maps are cheap structural-sharing clones.
#[derive(Clone, Debug, Default)]
pub(crate) struct PersistentStateDb {
    /// Accounts behind pointers, so each map node that a change copies is small.
    accounts: PersistentMap<Address, Arc<PersistentAccount>>,
    contracts: PersistentMap<B256, Bytecode>,
    block_hashes: PersistentMap<U256, B256>,
    #[allow(clippy::type_complexity)]
    full: OnceLock<AddressMap<DbAccount>>,
}

impl PersistentStateDb {
    /// Copies `cache` into a new state.
    pub(crate) fn from_cache(cache: &Cache) -> Self {
        let contracts = cache
            .contracts
            .iter()
            .map(|(hash, code)| (*hash, code.clone()))
            .collect::<PersistentMap<_, _>>();
        let accounts = cache
            .accounts
            .iter()
            .map(|(address, account)| {
                (
                    *address,
                    Arc::new(PersistentAccount {
                        info: account_info_with_code(&account.info, &cache.contracts),
                        account_state: account.account_state.clone(),
                        storage: account
                            .storage
                            .iter()
                            .map(|(slot, value)| (*slot, *value))
                            .collect(),
                    }),
                )
            })
            .collect();
        let block_hashes =
            cache.block_hashes.iter().map(|(number, hash)| (*number, *hash)).collect();
        Self { accounts, contracts, block_hashes, full: OnceLock::new() }
    }

    fn state_snapshot(&self) -> StateSnapshot {
        StateSnapshot {
            accounts: self
                .accounts
                .iter()
                .filter(|(_, account)| account.account_state != AccountState::NotExisting)
                .map(|(address, account)| (*address, account.info.clone()))
                .collect(),
            storage: self
                .accounts
                .iter()
                .filter(|(_, account)| account.account_state != AccountState::NotExisting)
                .map(|(address, account)| {
                    (
                        *address,
                        account.storage.iter().map(|(slot, value)| (*slot, *value)).collect(),
                    )
                })
                .collect(),
            block_hashes: self.block_hashes.iter().map(|(number, hash)| (*number, *hash)).collect(),
            ..Default::default()
        }
    }

    /// Returns the accounts, including the ones known not to exist only if `with_not_existing`.
    pub(crate) fn full_db(&self, with_not_existing: bool) -> AddressMap<DbAccount> {
        self.accounts
            .iter()
            .filter(|(_, account)| {
                with_not_existing || account.account_state != AccountState::NotExisting
            })
            .map(|(address, account)| {
                (
                    *address,
                    DbAccount {
                        info: account.info.clone(),
                        account_state: account.account_state.clone(),
                        storage: account
                            .storage
                            .iter()
                            .map(|(slot, value)| (*slot, *value))
                            .collect(),
                    },
                )
            })
            .collect()
    }

    /// Returns the cached info of `address`, which is `Some(None)` if it is known not to exist.
    pub(crate) fn cached_account(&self, address: Address) -> Option<Option<AccountInfo>> {
        let account = self.accounts.get(&address)?;
        Some((account.account_state != AccountState::NotExisting).then(|| account.info.clone()))
    }

    /// Returns the cached storage slot, which is zero if the account's storage is cleared.
    pub(crate) fn cached_storage(&self, address: Address, index: U256) -> Option<U256> {
        let account = self.accounts.get(&address)?;
        match account.storage.get(&index) {
            Some(value) => Some(*value),
            None => account.account_state.is_storage_cleared().then_some(U256::ZERO),
        }
    }

    /// Returns the cached bytecode for `code_hash`.
    pub(crate) fn cached_code(&self, code_hash: B256) -> Option<Bytecode> {
        self.contracts.get(&code_hash).cloned()
    }

    /// Returns the cached hash of block `number`.
    pub(crate) fn cached_block_hash(&self, number: u64) -> Option<B256> {
        self.block_hashes.get(&U256::from(number)).copied()
    }

    /// Returns the state as a [`Cache`], including the accounts known not to exist.
    pub(crate) fn to_cache(&self) -> Cache {
        let mut contracts = Cache::default().contracts;
        contracts.extend(self.contracts.iter().map(|(hash, code)| (*hash, code.clone())));
        let block_hashes =
            self.block_hashes.iter().map(|(number, hash)| (*number, *hash)).collect();
        Cache { accounts: self.full_db(true), contracts, block_hashes }
    }
}

fn account_info_with_code(info: &AccountInfo, contracts: &B256Map<Bytecode>) -> AccountInfo {
    let mut info = info.clone();
    if info.code.is_none() {
        info.code = contracts.get(&info.code_hash).cloned();
    }
    info
}

impl DatabaseRef for PersistentStateDb {
    fn basic_ref(&self, address: Address) -> DatabaseResult<Option<AccountInfo>> {
        Ok(self.cached_account(address).unwrap_or_else(|| Some(AccountInfo::default())))
    }

    fn code_by_hash_ref(&self, code_hash: B256) -> DatabaseResult<Bytecode> {
        Ok(self.cached_code(code_hash).unwrap_or_default())
    }

    fn storage_ref(&self, address: Address, index: U256) -> DatabaseResult<U256> {
        Ok(self.cached_storage(address, index).unwrap_or_default())
    }

    fn block_hash_ref(&self, number: u64) -> DatabaseResult<B256> {
        Ok(self.cached_block_hash(number).unwrap_or_default())
    }
}

impl MaybeFullDatabase for PersistentStateDb {
    fn maybe_as_full_db(&self) -> Option<&AddressMap<DbAccount>> {
        Some(self.full.get_or_init(|| self.full_db(false)))
    }

    fn is_persistent(&self) -> bool {
        true
    }

    fn clear_into_state_snapshot(&mut self) -> StateSnapshot {
        let snapshot = self.state_snapshot();
        self.clear();
        snapshot
    }

    fn read_as_state_snapshot(&self) -> StateSnapshot {
        self.state_snapshot()
    }

    fn clear(&mut self) {
        *self = Self::default();
    }

    fn init_from_state_snapshot(&mut self, snapshot: StateSnapshot) {
        let StateSnapshot { accounts, mut storage, block_hashes, .. } = snapshot;
        let mut contracts = PersistentMap::new();
        let accounts = accounts
            .into_iter()
            .map(|(address, info)| {
                if let Some(code) = &info.code {
                    contracts.insert(info.code_hash, code.clone());
                }
                let storage = storage
                    .remove(&address)
                    .unwrap_or_default()
                    .into_iter()
                    .collect::<PersistentMap<_, _>>();
                let account =
                    PersistentAccount { info, account_state: AccountState::None, storage };
                (address, Arc::new(account))
            })
            .collect();
        let block_hashes = block_hashes.into_iter().collect();
        *self = Self { accounts, contracts, block_hashes, full: OnceLock::new() };
    }
}

impl DatabaseRef for StateRootDb {
    fn basic_ref(&self, address: Address) -> DatabaseResult<Option<AccountInfo>> {
        self.inner.basic_ref(address)
    }

    fn code_by_hash_ref(&self, code_hash: B256) -> DatabaseResult<Bytecode> {
        self.inner.code_by_hash_ref(code_hash)
    }

    fn storage_ref(&self, address: Address, index: U256) -> DatabaseResult<U256> {
        self.inner.storage_ref(address, index)
    }

    fn block_hash_ref(&self, number: u64) -> DatabaseResult<B256> {
        self.inner.block_hash_ref(number)
    }
}

impl Db for StateRootDb {
    fn commit(&mut self, changes: &BlockStateAccumulator) {
        self.state_root.get_mut().record_changes(changes);
        self.history.get_mut().record_changes(changes);
        Db::commit(&mut self.inner, changes);
    }

    fn insert_account(&mut self, address: Address, account: AccountInfo) {
        self.state_root.get_mut().record_account(address);
        self.history.get_mut().record_account(address);
        Db::insert_account(&mut self.inner, address, account);
    }

    fn set_storage_at(&mut self, address: Address, slot: B256, val: B256) -> DatabaseResult<()> {
        let storage_slot = slot.into();
        self.state_root.get_mut().record_storage(address, storage_slot);
        self.history.get_mut().record_storage(address, storage_slot);
        Db::set_storage_at(&mut self.inner, address, slot, val)
    }

    fn insert_block_hash(&mut self, number: U256, hash: B256) {
        let is_next =
            self.block_hash_head.is_some_and(|head| number == head.saturating_add(U256::ONE));
        if is_next {
            let min_number = number.saturating_sub(U256::from(BLOCK_HASH_HISTORY));
            if min_number > U256::ZERO {
                self.inner.inner.cache.block_hashes.remove(&(min_number - U256::ONE));
            }
            self.inner.inner.cache.block_hashes.insert(number, hash);
            self.block_hash_head = Some(number);
        } else {
            self.block_hash_head =
                Some(cache_block_hash(&mut self.inner.inner.cache.block_hashes, number, hash));
        }
        self.history.get_mut().record_block_hash(number, hash, is_next);
    }

    fn set_block_hashes(&mut self, block_hashes: Vec<(U256, B256)>) {
        Db::set_block_hashes(&mut self.inner, block_hashes);
        self.normalize_block_hashes();
        self.history.get_mut().invalidate();
    }

    fn dump_state(
        &self,
        at: BlockEnv,
        best_number: u64,
        blocks: Vec<SerializableBlock>,
        transactions: Vec<SerializableTransaction>,
        historical_states: Option<SerializableHistoricalStates>,
    ) -> DatabaseResult<Option<SerializableState>> {
        Db::dump_state(&self.inner, at, best_number, blocks, transactions, historical_states)
    }

    fn snapshot_state(&mut self) -> U256 {
        Db::snapshot_state(&mut self.inner)
    }

    fn revert_state(&mut self, id: U256, action: RevertStateSnapshotAction) -> bool {
        let previous = std::mem::take(&mut self.inner.inner);
        if !Db::revert_state(&mut self.inner, id, action) {
            self.inner.inner = previous;
            return false;
        }
        // Comparing the states is much cheaper than hashing and copying the reverted one again.
        let cache = &self.inner.inner.cache;
        let mut dirty = AddressMap::default();
        record_dirty_diff(&mut dirty, &cache.accounts, &previous.cache.accounts);
        self.history.get_mut().record_revert(cache, &dirty);
        self.state_root.get_mut().record_dirty(dirty);
        self.block_hash_head = cache.block_hashes.keys().copied().max();
        true
    }

    fn delete_state_snapshot(&mut self, id: U256) -> bool {
        Db::delete_state_snapshot(&mut self.inner, id)
    }

    fn maybe_state_root(&self) -> Option<B256> {
        Some(self.state_root.lock().root(&self.inner.inner.cache.accounts))
    }

    fn current_state(&self) -> StateDb {
        StateDb::new(self.history.lock().snapshot(&self.inner.inner.cache))
    }
}

impl MaybeFullDatabase for StateRootDb {
    fn maybe_as_full_db(&self) -> Option<&AddressMap<DbAccount>> {
        MaybeFullDatabase::maybe_as_full_db(&self.inner)
    }

    fn maybe_account_proof(
        &self,
        address: Address,
        keys: &[B256],
    ) -> Option<EIP1186AccountProofResponse> {
        self.state_root.lock().prove(&self.inner.inner.cache.accounts, address, keys)
    }

    fn maybe_full_db(&self) -> Option<AddressMap<DbAccount>> {
        MaybeFullDatabase::maybe_full_db(&self.inner)
    }

    fn clear_into_state_snapshot(&mut self) -> StateSnapshot {
        self.state_root.get_mut().invalidate();
        self.history.get_mut().invalidate();
        self.block_hash_head = None;
        MaybeFullDatabase::clear_into_state_snapshot(&mut self.inner)
    }

    fn read_as_state_snapshot(&self) -> StateSnapshot {
        MaybeFullDatabase::read_as_state_snapshot(&self.inner)
    }

    fn clear(&mut self) {
        self.state_root.get_mut().invalidate();
        self.history.get_mut().invalidate();
        self.block_hash_head = None;
        MaybeFullDatabase::clear(&mut self.inner)
    }

    fn init_from_state_snapshot(&mut self, snapshot: StateSnapshot) {
        MaybeFullDatabase::init_from_state_snapshot(&mut self.inner, snapshot);
        self.state_root.get_mut().invalidate();
        self.history.get_mut().invalidate();
        self.normalize_block_hashes();
    }
}

impl MaybeForkedDatabase for StateRootDb {
    fn maybe_flush_cache(&self) -> Result<(), String> {
        self.inner.maybe_flush_cache()
    }

    fn maybe_inner(&self) -> Result<&BlockchainDb, String> {
        self.inner.maybe_inner()
    }
}

impl Db for MemDb {
    fn commit(&mut self, changes: &BlockStateAccumulator) {
        self.inner.commit(changes);
    }

    fn insert_account(&mut self, address: Address, account: AccountInfo) {
        self.inner.insert_account_info(address, account)
    }

    fn set_storage_at(&mut self, address: Address, slot: B256, val: B256) -> DatabaseResult<()> {
        self.inner.insert_account_storage(address, slot.into(), val.into())
    }

    fn insert_block_hash(&mut self, number: U256, hash: B256) {
        cache_block_hash(&mut self.inner.cache.block_hashes, number, hash);
    }

    fn set_block_hashes(&mut self, block_hashes: Vec<(U256, B256)>) {
        self.inner.cache.block_hashes = block_hashes.into_iter().collect();
    }

    fn dump_state(
        &self,
        at: BlockEnv,
        best_number: u64,
        blocks: Vec<SerializableBlock>,
        transactions: Vec<SerializableTransaction>,
        historical_states: Option<SerializableHistoricalStates>,
    ) -> DatabaseResult<Option<SerializableState>> {
        dump_cache_db(&self.inner, at, best_number, blocks, transactions, historical_states)
    }

    /// Creates a new snapshot
    fn snapshot_state(&mut self) -> U256 {
        let id = self.state_snapshots.insert(self.inner.clone());
        trace!(target: "backend::memdb", "Created new state snapshot {}", id);
        id
    }

    fn revert_state(&mut self, id: U256, action: RevertStateSnapshotAction) -> bool {
        if let Some(state_snapshot) = self.state_snapshots.remove(id) {
            if action.is_keep() {
                self.state_snapshots.insert_at(state_snapshot.clone(), id);
            }
            self.inner = state_snapshot;
            trace!(target: "backend::memdb", "Reverted state snapshot {}", id);
            true
        } else {
            warn!(target: "backend::memdb", "No state snapshot to revert for {}", id);
            false
        }
    }

    fn delete_state_snapshot(&mut self, id: U256) -> bool {
        self.state_snapshots.remove_at(id).is_some()
    }

    fn maybe_state_root(&self) -> Option<B256> {
        Some(state_root(&self.inner.cache.accounts))
    }

    fn current_state(&self) -> StateDb {
        StateDb::new(Self { inner: self.inner.clone(), state_snapshots: Default::default() })
    }
}

impl MaybeFullDatabase for MemDb {
    fn maybe_as_full_db(&self) -> Option<&AddressMap<DbAccount>> {
        Some(&self.inner.cache.accounts)
    }

    fn maybe_as_full_db_mut(&mut self) -> Option<&mut AddressMap<DbAccount>> {
        Some(&mut self.inner.cache.accounts)
    }

    // Nothing backs a `MemDb`, so its snapshots do not track account states.
    fn clear_into_state_snapshot(&mut self) -> StateSnapshot {
        self.inner.clear_into_state_snapshot().into_standalone()
    }

    fn read_as_state_snapshot(&self) -> StateSnapshot {
        self.inner.read_as_state_snapshot().into_standalone()
    }

    fn clear(&mut self) {
        self.inner.clear();
    }

    fn init_from_state_snapshot(&mut self, snapshot: StateSnapshot) {
        self.inner.init_from_state_snapshot(snapshot)
    }
}

impl MaybeForkedDatabase for MemDb {
    fn maybe_flush_cache(&self) -> Result<(), String> {
        Err("not supported".to_string())
    }

    fn maybe_inner(&self) -> Result<&BlockchainDb, String> {
        Err("not supported".to_string())
    }
}

/// Dumps the existing accounts of `db`, with their code and storage, as a [`SerializableState`].
pub(crate) fn dump_cache_db<D: DatabaseRef>(
    db: &CacheDB<D>,
    at: BlockEnv,
    best_number: u64,
    blocks: Vec<SerializableBlock>,
    transactions: Vec<SerializableTransaction>,
    historical_states: Option<SerializableHistoricalStates>,
) -> DatabaseResult<Option<SerializableState>> {
    let accounts = db
        .cache
        .accounts
        .iter()
        .filter(|(_, account)| account.account_state != AccountState::NotExisting)
        .map(|(address, account)| -> DatabaseResult<_> {
            let code = match &account.info.code {
                Some(code) => code.clone(),
                None => db.code_by_hash_ref(account.info.code_hash)?,
            };
            Ok((
                *address,
                SerializableAccountRecord {
                    nonce: account.info.nonce,
                    balance: account.info.balance,
                    code: code.original_bytes(),
                    extension: Bytes::copy_from_slice(&account.info.extension),
                    storage: account
                        .storage
                        .iter()
                        .map(|(k, v)| ((*k).into(), (*v).into()))
                        .collect(),
                },
            ))
        })
        .collect::<Result<_, _>>()?;
    Ok(Some(SerializableState {
        block: Some(at),
        accounts,
        best_block_number: Some(best_number),
        blocks,
        transactions,
        #[cfg(feature = "monad")]
        monad_block_participants: Default::default(),
        #[cfg(feature = "monad")]
        monad_block_replay_profiles: Default::default(),
        historical_states,
        fork_replayed_blocks: Default::default(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::{KECCAK256_EMPTY, address};
    use std::collections::BTreeMap;

    // verifies that all substantial aspects of a loaded account remain the same after an account
    // is dumped and reloaded
    #[test]
    fn test_dump_reload_cycle() {
        let test_addr: Address = address!("0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266");

        let mut dump_db = MemDb::default();

        let contract_code = Bytecode::new_raw(Bytes::from("fake contract code"));
        dump_db.insert_account(
            test_addr,
            AccountInfo {
                balance: U256::from(123456),
                code_hash: KECCAK256_EMPTY,
                code: Some(contract_code.clone()),
                nonce: 1234,
                ..Default::default()
            },
        );
        dump_db.set_storage_at(test_addr, U256::from(1234567).into(), U256::ONE.into()).unwrap();

        // blocks dumping/loading tested in storage.rs
        let state = dump_db
            .dump_state(Default::default(), 0, Vec::new(), Vec::new(), Default::default())
            .unwrap()
            .unwrap();

        let mut load_db = MemDb::default();

        load_db.load_state(state).unwrap();

        let loaded_account = load_db.basic_ref(test_addr).unwrap().unwrap();

        assert_eq!(loaded_account.balance, U256::from(123456));
        assert_eq!(load_db.code_by_hash_ref(loaded_account.code_hash).unwrap(), contract_code);
        assert_eq!(loaded_account.nonce, 1234);
        assert_eq!(load_db.storage_ref(test_addr, U256::from(1234567)).unwrap(), U256::ONE);
    }

    // verifies that multiple accounts can be loaded at a time, and storage is merged within those
    // accounts as well.
    #[test]
    fn test_load_state_merge() {
        let test_addr: Address = address!("0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266");
        let test_addr2: Address = address!("0x70997970c51812dc3a010c7d01b50e0d17dc79c8");

        let contract_code = Bytecode::new_raw(Bytes::from("fake contract code"));

        let mut db = MemDb::default();

        db.insert_account(
            test_addr,
            AccountInfo {
                balance: U256::from(123456),
                code_hash: KECCAK256_EMPTY,
                code: Some(contract_code.clone()),
                nonce: 1234,
                ..Default::default()
            },
        );

        db.set_storage_at(test_addr, U256::from(1234567).into(), U256::ONE.into()).unwrap();
        db.set_storage_at(test_addr, U256::from(1234568).into(), U256::from(2).into()).unwrap();

        let mut new_state = SerializableState::default();

        new_state.accounts.insert(
            test_addr2,
            SerializableAccountRecord {
                balance: Default::default(),
                code: Default::default(),
                extension: Default::default(),
                nonce: 1,
                storage: Default::default(),
            },
        );

        let mut new_storage = BTreeMap::default();
        new_storage.insert(U256::from(1234568).into(), U256::from(5).into());

        new_state.accounts.insert(
            test_addr,
            SerializableAccountRecord {
                balance: U256::from(100100),
                code: contract_code.original_bytes(),
                extension: Default::default(),
                nonce: 100,
                storage: new_storage,
            },
        );

        db.load_state(new_state).unwrap();

        let loaded_account = db.basic_ref(test_addr).unwrap().unwrap();
        let loaded_account2 = db.basic_ref(test_addr2).unwrap().unwrap();

        assert_eq!(loaded_account2.nonce, 1);

        assert_eq!(loaded_account.balance, U256::from(100100));
        assert_eq!(db.code_by_hash_ref(loaded_account.code_hash).unwrap(), contract_code);
        assert_eq!(loaded_account.nonce, 1234);
        assert_eq!(db.storage_ref(test_addr, U256::from(1234567)).unwrap(), U256::ONE);
        assert_eq!(db.storage_ref(test_addr, U256::from(1234568)).unwrap(), U256::from(5));
    }

    #[test]
    fn incremental_state_root_matches_full_rebuild() {
        let address = address!("0000000000000000000000000000000000002935");
        let deleted = Address::with_last_byte(1);
        let mut db = StateRootDb::default();
        db.insert_account(address, AccountInfo::default());
        db.insert_account(deleted, AccountInfo::default().with_balance(U256::ONE));

        assert_eq!(db.maybe_state_root(), Some(state_root(&db.inner.inner.cache.accounts)));

        // Model the EIP-2935 history contract filling one new ring-buffer slot per block.
        for slot in 0..1_024 {
            db.set_storage_at(address, U256::from(slot).into(), B256::from(U256::from(slot + 1)))
                .unwrap();
            let _ = db.maybe_state_root().unwrap();
        }

        db.set_balance(address, U256::from(42)).unwrap();
        db.set_storage_at(address, U256::from(7).into(), B256::ZERO).unwrap();
        db.set_storage_at(address, U256::from(8).into(), B256::from(U256::from(2_048))).unwrap();
        db.inner.inner.cache.accounts.get_mut(&deleted).unwrap().account_state =
            AccountState::NotExisting;
        db.state_root.get_mut().record_account(deleted);
        assert_eq!(db.maybe_state_root(), Some(state_root(&db.inner.inner.cache.accounts)));

        let snapshot = db.snapshot_state();
        db.set_balance(address, U256::from(43)).unwrap();
        assert!(db.revert_state(snapshot, RevertStateSnapshotAction::RevertRemove));
        assert_eq!(db.maybe_state_root(), Some(state_root(&db.inner.inner.cache.accounts)));
    }

    #[test]
    fn evm_block_hash_cache_is_bounded() {
        let mut db = StateRootDb::default();
        for number in 0..1_024 {
            db.insert_block_hash(U256::from(number), B256::from(U256::from(number)));
        }

        let block_hashes = &db.inner.inner.cache.block_hashes;
        assert_eq!(block_hashes.len(), BLOCK_HASH_HISTORY as usize + 1);
        assert!(!block_hashes.contains_key(&U256::from(766)));
        assert!(block_hashes.contains_key(&U256::from(767)));
        assert!(block_hashes.contains_key(&U256::from(768)));
        assert!(block_hashes.contains_key(&U256::from(1_023)));

        let snapshot = db.snapshot_state();
        db.insert_block_hash(U256::from(1_024), B256::from(U256::from(1_024)));
        assert!(db.revert_state(snapshot, RevertStateSnapshotAction::RevertRemove));
        db.insert_block_hash(U256::from(1_024), B256::from(U256::from(1_024)));

        let block_hashes = &db.inner.inner.cache.block_hashes;
        assert_eq!(block_hashes.len(), BLOCK_HASH_HISTORY as usize + 1);
        assert!(!block_hashes.contains_key(&U256::from(767)));
        assert!(block_hashes.contains_key(&U256::from(768)));
        assert!(block_hashes.contains_key(&U256::from(1_024)));
    }

    #[test]
    fn oversized_seeded_block_hash_caches_are_normalized() {
        let block_hashes = (0..=1_000)
            .map(|number| (U256::from(number), B256::from(U256::from(number))))
            .collect::<Vec<_>>();

        let mut db = StateRootDb::default();
        db.set_block_hashes(block_hashes.clone());
        assert_block_hash_window(&db, 744, 1_000);
        db.insert_block_hash(U256::from(1_001), B256::from(U256::from(1_001)));
        assert_block_hash_window(&db, 745, 1_001);

        let mut snapshot_source = MemDb::default();
        snapshot_source.set_block_hashes(block_hashes);
        let snapshot = snapshot_source.read_as_state_snapshot();
        let mut restored = StateRootDb::default();
        restored.init_from_state_snapshot(snapshot);
        assert_block_hash_window(&restored, 744, 1_000);
        restored.insert_block_hash(U256::from(1_001), B256::from(U256::from(1_001)));
        assert_block_hash_window(&restored, 745, 1_001);
    }

    fn assert_block_hash_window(db: &StateRootDb, min: u64, head: u64) {
        let block_hashes = &db.inner.inner.cache.block_hashes;
        assert_eq!(block_hashes.len(), BLOCK_HASH_HISTORY as usize + 1);
        assert!(
            block_hashes
                .keys()
                .all(|number| *number >= U256::from(min) && *number <= U256::from(head))
        );
        assert!(block_hashes.contains_key(&U256::from(min)));
        assert!(block_hashes.contains_key(&U256::from(head)));
    }

    #[test]
    fn evm_block_hash_cache_is_bounded_across_block_number_jumps() {
        let mut db = StateRootDb::default();
        // Initialize the persistent historical-state cache as well as the live EVM cache.
        db.current_state();

        for number in [0, 516, 400] {
            db.insert_block_hash(U256::from(number), B256::from(U256::from(number)));
        }

        // An out-of-order insertion within the active window must not discard the current head.
        let block_hashes = &db.inner.inner.cache.block_hashes;
        assert_eq!(block_hashes.len(), 2);
        assert!(block_hashes.contains_key(&U256::from(400)));
        assert!(block_hashes.contains_key(&U256::from(516)));

        db.insert_block_hash(U256::from(774), B256::from(U256::from(774)));

        let block_hashes = &db.inner.inner.cache.block_hashes;
        assert_eq!(block_hashes.len(), 1);
        assert!(block_hashes.contains_key(&U256::from(774)));

        let historical = db.history.get_mut().state.as_ref().unwrap();
        assert_eq!(historical.block_hashes.len(), 1);
        assert!(historical.block_hashes.contains_key(&U256::from(774)));
    }

    #[test]
    fn historical_states_are_persistent_and_isolated() {
        let address = address!("0000000000000000000000000000000000002935");
        let slot = U256::ONE;
        let mut db = StateRootDb::default();
        db.insert_account(address, AccountInfo::default().with_balance(U256::ONE));

        let first = db.current_state();
        assert!(first.is_persistent());

        db.set_balance(address, U256::from(2)).unwrap();
        db.set_storage_at(address, slot.into(), B256::with_last_byte(3)).unwrap();
        let second = db.current_state();

        assert_eq!(first.basic_ref(address).unwrap().unwrap().balance, U256::ONE);
        assert_eq!(first.storage_ref(address, slot).unwrap(), U256::ZERO);
        assert_eq!(second.basic_ref(address).unwrap().unwrap().balance, U256::from(2));
        assert_eq!(second.storage_ref(address, slot).unwrap(), U256::from(3));
    }

    #[test]
    fn historical_missing_accounts_match_live_state() {
        let missing = Address::with_last_byte(1);
        let deleted = Address::with_last_byte(2);
        let mut db = StateRootDb::default();
        let historical = db.current_state();

        let live_account = db.basic_ref(missing).unwrap();
        assert_eq!(live_account, Some(AccountInfo::default()));
        assert_eq!(historical.basic_ref(missing).unwrap(), live_account);

        db.insert_account(deleted, AccountInfo::default().with_balance(U256::ONE));
        db.inner.inner.cache.accounts.get_mut(&deleted).unwrap().account_state =
            AccountState::NotExisting;
        db.history.get_mut().record_account(deleted);
        let historical = db.current_state();
        assert_eq!(historical.basic_ref(deleted).unwrap(), None);
        assert!(!historical.maybe_as_full_db().unwrap().contains_key(&deleted));
        assert!(!historical.read_as_state_snapshot().accounts.contains_key(&deleted));

        let mut fresh = StateRootDb::default();
        fresh.insert_account(deleted, AccountInfo::default().with_balance(U256::ONE));
        fresh.inner.inner.cache.accounts.get_mut(&deleted).unwrap().account_state =
            AccountState::NotExisting;
        let historical = fresh.current_state();
        assert_eq!(historical.basic_ref(deleted).unwrap(), None);
        assert!(!historical.maybe_as_full_db().unwrap().contains_key(&deleted));
    }

    #[test]
    fn disabled_history_tracking_records_nothing() {
        let address = address!("0000000000000000000000000000000000002935");
        let slot = U256::ONE;
        let mut db = StateRootDb::new(false);

        db.insert_account(address, AccountInfo::default().with_balance(U256::ONE));
        db.set_storage_at(address, slot.into(), B256::with_last_byte(2)).unwrap();
        db.basic_ref(address).unwrap();
        db.storage_ref(address, slot).unwrap();
        db.maybe_state_root().unwrap();

        assert!(db.history.get_mut().dirty.is_empty());
        assert!(db.history.get_mut().state.is_none());

        // `current_state` must still produce a correct snapshot without caching it.
        let historical = db.current_state();
        assert_eq!(historical.basic_ref(address).unwrap().unwrap().balance, U256::ONE);
        assert_eq!(historical.storage_ref(address, slot).unwrap(), U256::from(2));
        assert!(db.history.get_mut().state.is_none());
    }

    #[test]
    fn caches_follow_reverted_states() {
        let [changed, deleted, created, recreated, missing] =
            [1, 2, 3, 4, 5].map(Address::with_last_byte);
        let [kept, updated, removed] = [1, 2, 3].map(U256::from);
        let value = B256::with_last_byte(7);

        // The caches are brought up to date on every block, but also change between blocks.
        for (seen_before, seen_after) in [(true, true), (true, false), (false, true)] {
            let mut db = StateRootDb::default();
            for address in [changed, deleted] {
                db.insert_account(address, AccountInfo::default().with_balance(U256::ONE));
                db.set_storage_at(address, kept.into(), value).unwrap();
            }
            db.insert_block_hash(U256::ONE, value);
            db.maybe_state_root().unwrap();
            db.current_state();

            db.set_storage_at(changed, updated.into(), value).unwrap();
            db.insert_account(missing, AccountInfo::default().with_balance(U256::ONE));
            db.inner.inner.cache.accounts.get_mut(&missing).unwrap().account_state =
                AccountState::NotExisting;
            db.state_root.get_mut().record_account(missing);
            db.history.get_mut().record_account(missing);
            if seen_before {
                db.maybe_state_root().unwrap();
                db.current_state();
            }

            let snapshot = db.snapshot_state();
            let expected = db.inner.inner.cache.clone();
            db.set_balance(changed, U256::from(2)).unwrap();
            db.set_storage_at(changed, updated.into(), B256::ZERO).unwrap();
            db.set_storage_at(changed, removed.into(), value).unwrap();
            let account = db.inner.inner.cache.accounts.get_mut(&deleted).unwrap();
            account.account_state = AccountState::NotExisting;
            account.storage.clear();
            for address in [deleted, created] {
                db.state_root.get_mut().record_account(address);
                db.history.get_mut().record_account(address);
            }
            db.insert_account(created, AccountInfo::default().with_balance(U256::ONE));
            for slot in [kept, removed] {
                db.set_storage_at(recreated, slot.into(), value).unwrap();
            }
            db.set_balance(missing, U256::from(2)).unwrap();
            db.insert_block_hash(U256::from(2), value);
            if seen_after {
                db.maybe_state_root().unwrap();
                db.current_state();
            }

            assert!(db.revert_state(snapshot, RevertStateSnapshotAction::RevertRemove));
            assert_eq!(db.inner.inner.cache.accounts, expected.accounts);
            // An account that the revert removed can return before the caches are used again.
            db.set_storage_at(recreated, kept.into(), value).unwrap();
            let expected = db.inner.inner.cache.clone();
            assert_eq!(db.maybe_state_root(), Some(state_root(&expected.accounts)));
            db.current_state();
            let historical = db.history.get_mut().state.as_ref().unwrap();
            let rebuilt = PersistentStateDb::from_cache(&expected);
            assert_eq!(historical.full_db(true), rebuilt.full_db(true));
            assert_eq!(historical.block_hashes, rebuilt.block_hashes);
        }
    }
}
