//! Support for generating the state root for memdb storage

use crate::eth::backend::db::{AccountInfo, AccountState, DbAccount};
use alloy_primitives::{
    Address, B256, Bytes, U256, keccak256,
    map::{AddressMap, B256Map, HashSet, U256Map},
};
use alloy_rlp::EMPTY_STRING_CODE;
use alloy_rpc_types::EIP1186AccountProofResponse;
use alloy_trie::{
    EMPTY_ROOT_HASH, HashBuilder, Nibbles, TrieAccount, TrieMask,
    nodes::{BranchNodeRef, ExtensionNodeRef, LeafNodeRef, RlpNode},
};
use evm2::evm::BlockStateAccumulator;
use std::{array, mem};

/// Incrementally maintains the state trie used for block headers.
///
/// The old state-root path rebuilt and sorted every account and storage trie after each block.
/// That made EIP-2935's block-hash storage contract turn mining into linear work as its ring was
/// populated. This cache keeps an in-memory Merkle Patricia trie and only rehashes paths changed
/// by the latest block.
#[derive(Debug, Default)]
pub struct StateRootCache {
    trie: Option<IncrementalStateTrie>,
    dirty: AddressMap<DirtyAccount>,
    /// Reused while encoding dirty trie nodes.
    rlp_buf: Vec<u8>,
}

/// An account or storage slots changed since a cached state was last brought up to date.
#[derive(Clone, Debug, Default)]
pub(crate) struct DirtyAccount {
    pub(crate) storage: HashSet<U256>,
    pub(crate) reset_storage: bool,
}

/// Marks the accounts and storage slots that `changes` will commit to the database.
pub(crate) fn record_dirty_changes(
    dirty: &mut AddressMap<DirtyAccount>,
    changes: &BlockStateAccumulator,
) {
    for (address, delta) in changes.accounts() {
        let account = dirty.entry(address).or_default();
        account.reset_storage |= delta.original.is_none() || delta.current.is_none();
    }
    for address in changes.storage_wipes() {
        dirty.entry(address).or_default().reset_storage = true;
    }
    for (key, _) in changes.storage() {
        dirty.entry(key.address()).or_default().storage.insert(key.key());
    }
}

/// Marks the accounts and storage slots of `accounts` that differ from `previous`.
pub(crate) fn record_dirty_diff(
    dirty: &mut AddressMap<DirtyAccount>,
    accounts: &AddressMap<DbAccount>,
    previous: &AddressMap<DbAccount>,
) {
    // Counting matches lets the reverse walks below skip when nothing was removed.
    let mut found_accounts = 0;
    for (address, account) in accounts {
        let previous_account = previous.get(address);
        found_accounts += previous_account.is_some() as usize;
        // New and recreated accounts have no storage left to update.
        let Some(previous) = previous_account.filter(|previous| {
            previous.account_state != AccountState::NotExisting
                || account.account_state == AccountState::NotExisting
        }) else {
            dirty.entry(*address).or_default().reset_storage = true;
            continue;
        };
        if previous.account_state != account.account_state || previous.info != account.info {
            dirty.entry(*address).or_default();
        }
        let mut found_slots = 0;
        for (slot, value) in &account.storage {
            let previous_value = previous.storage.get(slot);
            found_slots += previous_value.is_some() as usize;
            if previous_value != Some(value) {
                dirty.entry(*address).or_default().storage.insert(*slot);
            }
        }
        if found_slots < previous.storage.len() {
            for slot in previous.storage.keys() {
                if !account.storage.contains_key(slot) {
                    dirty.entry(*address).or_default().storage.insert(*slot);
                }
            }
        }
    }
    // Removed accounts can return before the caches are used again, without their old storage.
    if found_accounts < previous.len() {
        for address in previous.keys().filter(|address| !accounts.contains_key(*address)) {
            dirty.entry(*address).or_default().reset_storage = true;
        }
    }
}

/// Adds the accounts and storage slots marked in `other` to `dirty`.
pub(crate) fn merge_dirty(dirty: &mut AddressMap<DirtyAccount>, other: AddressMap<DirtyAccount>) {
    if dirty.is_empty() {
        *dirty = other;
        return;
    }
    for (address, other) in other {
        let account = dirty.entry(address).or_default();
        account.reset_storage |= other.reset_storage;
        account.storage.extend(other.storage);
    }
}

impl StateRootCache {
    /// Records changes that will be committed to the database.
    pub fn record_changes(&mut self, changes: &BlockStateAccumulator) {
        record_dirty_changes(&mut self.dirty, changes);
    }

    /// Records an account-info change or a database load caused by `basic`.
    pub fn record_account(&mut self, address: alloy_primitives::Address) {
        self.dirty.entry(address).or_default();
    }

    /// Records a storage change or a database load caused by `storage`.
    pub fn record_storage(&mut self, address: alloy_primitives::Address, slot: U256) {
        self.dirty.entry(address).or_default().storage.insert(slot);
    }

    /// Records a cumulative overlay relative to the overlay used for the previous root.
    /// Returns false and invalidates the cache if entries disappeared or storage no longer
    /// replaces the base. The caller must then supply full, merged state to `root`.
    /// The base must not contain storage-bearing `NotExisting` accounts: their storage is
    /// omitted from the trie but can reappear when a full database merge touches them.
    pub fn record_overlay(
        &mut self,
        accounts: &AddressMap<DbAccount>,
        previous: &AddressMap<DbAccount>,
    ) -> bool {
        let incremental = previous.iter().all(|(address, previous)| {
            accounts.get(address).is_some_and(|account| {
                matches!(
                    account.account_state,
                    AccountState::StorageCleared | AccountState::NotExisting
                ) || (!matches!(
                    previous.account_state,
                    AccountState::StorageCleared | AccountState::NotExisting
                ) && previous.storage.keys().all(|slot| account.storage.contains_key(slot)))
            })
        });
        if !incremental {
            self.invalidate();
            return false;
        }

        for (address, account) in accounts {
            let dirty = self.dirty.entry(*address).or_default();
            if account.account_state.is_storage_cleared() {
                dirty.reset_storage = true;
            } else {
                dirty.storage.extend(account.storage.keys().copied());
            }
        }
        true
    }

    /// Records every account and storage slot in `accounts` that differs from `previous`.
    ///
    /// `previous` must be the full state passed to the previous `root` call, and `accounts` must
    /// be passed to the next one. Comparing complete states captures changes however they reached
    /// `accounts`.
    pub fn record_diff(
        &mut self,
        accounts: &AddressMap<DbAccount>,
        previous: &AddressMap<DbAccount>,
    ) {
        record_dirty_diff(&mut self.dirty, accounts, previous);
    }

    /// Records the accounts and storage slots marked in `dirty`, such as by [`record_dirty_diff`].
    pub(crate) fn record_dirty(&mut self, dirty: AddressMap<DirtyAccount>) {
        merge_dirty(&mut self.dirty, dirty);
    }

    /// Invalidates the trie after wholesale database replacement or clearing.
    pub fn invalidate(&mut self) {
        self.trie = None;
        self.dirty.clear();
    }

    /// Returns the current root, applying only changes recorded since the previous call.
    /// After initialization from full state, `accounts` may be a partial overlay containing
    /// every dirty address; uncached accounts and storage slots retain their previous values.
    pub fn root(&mut self, accounts: &AddressMap<DbAccount>) -> B256 {
        let Self { trie, dirty, rlp_buf } = self;
        if trie.is_none() {
            *trie = Some(IncrementalStateTrie::from_accounts(accounts, rlp_buf));
            dirty.clear();
            return trie.as_mut().unwrap().root(rlp_buf);
        }

        let trie = trie.as_mut().unwrap();
        for (address, dirty) in mem::take(dirty) {
            let hashed_address = keccak256(address);
            let Some(account) = accounts
                .get(&address)
                .filter(|account| account.account_state != AccountState::NotExisting)
            else {
                trie.accounts.remove(hashed_address);
                trie.storage.remove(&hashed_address);
                continue;
            };

            let storage_trie = if dirty.reset_storage {
                trie.storage
                    .entry(hashed_address)
                    .insert_entry(IncrementalTrie::from_storage(&account.storage))
                    .into_mut()
            } else {
                let storage_trie = trie.storage.entry(hashed_address).or_default();
                for slot in dirty.storage {
                    let key = keccak256(slot.to_be_bytes::<32>());
                    if let Some(value) = account.storage.get(&slot).filter(|value| !value.is_zero())
                    {
                        storage_trie.insert(key, alloy_rlp::encode(value));
                    } else {
                        storage_trie.remove(key);
                    }
                }
                storage_trie
            };
            let storage_root = storage_trie.root_with_buf(rlp_buf);
            trie.accounts.insert(
                hashed_address,
                trie_account_rlp_with_storage_root(&account.info, storage_root),
            );
        }

        trie.root(rlp_buf)
    }

    /// Proves `address` and its storage `keys` in `accounts`, the full state passed to `root`.
    ///
    /// Returns `None` if the trie holds no storage trie for an existing account.
    pub fn prove(
        &mut self,
        accounts: &AddressMap<DbAccount>,
        address: Address,
        keys: &[B256],
    ) -> Option<EIP1186AccountProofResponse> {
        self.root(accounts);
        let Self { trie, rlp_buf, .. } = self;
        let trie = trie.as_mut()?;
        let hashed_address = keccak256(address);
        let exists = accounts
            .get(&address)
            .is_some_and(|account| account.account_state != AccountState::NotExisting);
        let storage = if exists { Some(trie.storage.get_mut(&hashed_address)?) } else { None };
        let proof = trie.accounts.root.proof(Nibbles::unpack(hashed_address), rlp_buf);
        Some(super::account_proof(accounts, address, keys, proof, |_| {
            let storage = storage.expect("existing accounts have a storage trie");
            let root = storage.root_with_buf(rlp_buf);
            let proofs = keys
                .iter()
                .map(|key| storage.root.proof(Nibbles::unpack(keccak256(key)), rlp_buf))
                .collect();
            (root, proofs)
        }))
    }
}

#[derive(Debug, Default)]
struct IncrementalStateTrie {
    accounts: IncrementalTrie,
    storage: B256Map<IncrementalTrie>,
}

impl IncrementalStateTrie {
    fn from_accounts(accounts: &AddressMap<DbAccount>, rlp_buf: &mut Vec<u8>) -> Self {
        let mut trie = Self::default();
        for (address, account) in accounts {
            if account.account_state == AccountState::NotExisting {
                continue;
            }
            let hashed_address = keccak256(address);
            let mut storage_trie = IncrementalTrie::from_storage(&account.storage);
            let storage_root = storage_trie.root_with_buf(rlp_buf);
            trie.accounts.insert(
                hashed_address,
                trie_account_rlp_with_storage_root(&account.info, storage_root),
            );
            trie.storage.insert(hashed_address, storage_trie);
        }
        trie
    }

    fn root(&mut self, rlp_buf: &mut Vec<u8>) -> B256 {
        self.accounts.root_with_buf(rlp_buf)
    }
}

/// A mutable Merkle Patricia trie that caches the RLP reference for every unchanged node.
#[derive(Debug, Default)]
struct IncrementalTrie {
    root: TrieNode,
}

impl IncrementalTrie {
    fn from_storage(storage: &U256Map<U256>) -> Self {
        let mut trie = Self::default();
        for (slot, value) in storage.iter().filter(|(_, value)| !value.is_zero()) {
            trie.insert(keccak256(slot.to_be_bytes::<32>()), alloy_rlp::encode(value));
        }
        trie
    }

    fn insert(&mut self, key: B256, value: Vec<u8>) {
        self.root.insert(Nibbles::unpack(key), value);
    }

    fn remove(&mut self, key: B256) {
        self.root.remove(Nibbles::unpack(key));
    }

    #[cfg(test)]
    fn root(&mut self) -> B256 {
        self.root_with_buf(&mut Vec::new())
    }

    fn root_with_buf(&mut self, rlp_buf: &mut Vec<u8>) -> B256 {
        let Some(root) = self.root.rlp(rlp_buf) else { return EMPTY_ROOT_HASH };
        root.as_hash().unwrap_or_else(|| keccak256(root.as_ref()))
    }
}

#[derive(Debug, Default)]
struct TrieNode {
    kind: TrieNodeKind,
    rlp: Option<RlpNode>,
}

#[derive(Debug, Default)]
enum TrieNodeKind {
    #[default]
    Empty,
    Leaf {
        path: Nibbles,
        value: Vec<u8>,
    },
    Extension {
        path: Nibbles,
        child: Box<TrieNode>,
    },
    Branch {
        children: [Option<Box<TrieNode>>; 16],
    },
}

impl TrieNode {
    const fn leaf(path: Nibbles, value: Vec<u8>) -> Self {
        Self { kind: TrieNodeKind::Leaf { path, value }, rlp: None }
    }

    fn extension(path: Nibbles, child: Self) -> Self {
        debug_assert!(!path.is_empty());
        Self { kind: TrieNodeKind::Extension { path, child: Box::new(child) }, rlp: None }
    }

    const fn branch(children: [Option<Box<Self>>; 16]) -> Self {
        Self { kind: TrieNodeKind::Branch { children }, rlp: None }
    }

    fn empty_children() -> [Option<Box<Self>>; 16] {
        Default::default()
    }

    fn insert(&mut self, key: Nibbles, value: Vec<u8>) {
        let kind = mem::take(&mut self.kind);
        self.rlp = None;
        *self = match kind {
            TrieNodeKind::Empty => Self::leaf(key, value),
            TrieNodeKind::Leaf { path, value: old_value } => {
                let common = path.common_prefix_length(&key);
                if common == path.len() {
                    debug_assert_eq!(common, key.len());
                    Self::leaf(path, value)
                } else {
                    let mut children = Self::empty_children();
                    let old_index = path.get(common).unwrap() as usize;
                    let new_index = key.get(common).unwrap() as usize;
                    children[old_index] =
                        Some(Box::new(Self::leaf(path.slice(common + 1..), old_value)));
                    children[new_index] =
                        Some(Box::new(Self::leaf(key.slice(common + 1..), value)));
                    let branch = Self::branch(children);
                    if common == 0 { branch } else { Self::extension(path.slice(..common), branch) }
                }
            }
            TrieNodeKind::Extension { path, mut child } => {
                let common = path.common_prefix_length(&key);
                if common == path.len() {
                    child.insert(key.slice(common..), value);
                    Self::extension(path, *child)
                } else {
                    let mut children = Self::empty_children();
                    let old_index = path.get(common).unwrap() as usize;
                    let old_path = path.slice(common + 1..);
                    let old_child = if old_path.is_empty() {
                        *child
                    } else {
                        Self::extension(old_path, *child)
                    };
                    children[old_index] = Some(Box::new(old_child));

                    let new_index = key.get(common).unwrap() as usize;
                    children[new_index] =
                        Some(Box::new(Self::leaf(key.slice(common + 1..), value)));
                    let branch = Self::branch(children);
                    if common == 0 { branch } else { Self::extension(path.slice(..common), branch) }
                }
            }
            TrieNodeKind::Branch { mut children } => {
                let index = key.first().expect("trie keys have equal lengths") as usize;
                children[index]
                    .get_or_insert_with(|| Box::new(Self::default()))
                    .insert(key.slice(1..), value);
                Self::branch(children)
            }
        };
    }

    fn remove(&mut self, key: Nibbles) {
        let kind = mem::take(&mut self.kind);
        self.rlp = None;
        *self = match kind {
            TrieNodeKind::Empty => Self::default(),
            TrieNodeKind::Leaf { path, value } => {
                if path == key {
                    Self::default()
                } else {
                    Self::leaf(path, value)
                }
            }
            TrieNodeKind::Extension { path, mut child } => {
                if key.starts_with(&path) {
                    child.remove(key.slice(path.len()..));
                    Self::normalize_extension(path, *child)
                } else {
                    Self::extension(path, *child)
                }
            }
            TrieNodeKind::Branch { mut children } => {
                let index = key.first().expect("trie keys have equal lengths") as usize;
                if let Some(child) = &mut children[index] {
                    child.remove(key.slice(1..));
                    if matches!(child.kind, TrieNodeKind::Empty) {
                        children[index] = None;
                    }
                }
                Self::normalize_branch(children)
            }
        };
    }

    fn normalize_extension(path: Nibbles, child: Self) -> Self {
        match child.kind {
            TrieNodeKind::Empty => Self::default(),
            TrieNodeKind::Leaf { path: child_path, value } => {
                Self::leaf(path.join(&child_path), value)
            }
            TrieNodeKind::Extension { path: child_path, child } => {
                Self::extension(path.join(&child_path), *child)
            }
            TrieNodeKind::Branch { children } => Self::extension(path, Self::branch(children)),
        }
    }

    fn normalize_branch(mut children: [Option<Box<Self>>; 16]) -> Self {
        let mut indexes =
            children.iter().enumerate().filter_map(|(index, child)| child.as_ref().map(|_| index));
        let Some(index) = indexes.next() else { return Self::default() };
        if indexes.next().is_some() {
            return Self::branch(children);
        }

        let child = *children[index].take().unwrap();
        let prefix = Nibbles::from_nibbles([index as u8]);
        match child.kind {
            TrieNodeKind::Empty => unreachable!("empty branch children are removed"),
            TrieNodeKind::Leaf { path, value } => Self::leaf(prefix.join(&path), value),
            TrieNodeKind::Extension { path, child } => Self::extension(prefix.join(&path), *child),
            TrieNodeKind::Branch { children } => Self::extension(prefix, Self::branch(children)),
        }
    }

    fn rlp(&mut self, out: &mut Vec<u8>) -> Option<RlpNode> {
        if let Some(rlp) = &self.rlp {
            return Some(rlp.clone());
        }

        let rlp = self.encode(out)?;
        self.rlp = Some(rlp.clone());
        Some(rlp)
    }

    /// Encodes this node into `out`, returning its RLP reference without consulting the cache.
    fn encode(&mut self, out: &mut Vec<u8>) -> Option<RlpNode> {
        let rlp = match &mut self.kind {
            TrieNodeKind::Empty => return None,
            TrieNodeKind::Leaf { path, value } => {
                out.clear();
                LeafNodeRef::new(path, value).rlp(out)
            }
            TrieNodeKind::Extension { path, child } => {
                let child = child.rlp(out).expect("extension nodes have a child");
                out.clear();
                ExtensionNodeRef::new(path, child.as_ref()).rlp(out)
            }
            TrieNodeKind::Branch { children } => {
                let mut stack: [RlpNode; 16] = array::from_fn(|_| RlpNode::default());
                let mut stack_len = 0;
                let mut state_mask = TrieMask::default();
                for (index, child) in children.iter_mut().enumerate() {
                    if let Some(child) = child {
                        stack[stack_len] = child.rlp(out).expect("branch children are not empty");
                        stack_len += 1;
                        state_mask.set_bit(index as u8);
                    }
                }
                out.clear();
                BranchNodeRef::new(&stack[..stack_len], state_mask).rlp(out)
            }
        };
        Some(rlp)
    }

    /// Appends the RLP encoding of this node and all of its descendants to `nodes`.
    fn collect_nodes(&mut self, rlp_buf: &mut Vec<u8>, nodes: &mut Vec<Bytes>) {
        match &mut self.kind {
            TrieNodeKind::Empty => return,
            TrieNodeKind::Leaf { .. } => {}
            TrieNodeKind::Extension { child, .. } => child.collect_nodes(rlp_buf, nodes),
            TrieNodeKind::Branch { children } => {
                for child in children.iter_mut().flatten() {
                    child.collect_nodes(rlp_buf, nodes);
                }
            }
        }
        self.encode(rlp_buf);
        nodes.push(Bytes::copy_from_slice(rlp_buf));
    }

    /// Returns the RLP encodings of the nodes on the path to `key`, starting with this node, which
    /// prove the value of `key` or its absence. The nodes below this one must have cached
    /// references, as after [`Self::rlp`].
    fn proof(&mut self, mut key: Nibbles, rlp_buf: &mut Vec<u8>) -> Vec<Bytes> {
        if matches!(self.kind, TrieNodeKind::Empty) {
            return vec![Bytes::from_static(&[EMPTY_STRING_CODE])];
        }
        let mut proof = Vec::new();
        let mut node = self;
        loop {
            node.encode(rlp_buf);
            proof.push(Bytes::copy_from_slice(rlp_buf));
            match &mut node.kind {
                TrieNodeKind::Extension { path, child } if key.starts_with(path) => {
                    key = key.slice(path.len()..);
                    node = child;
                }
                TrieNodeKind::Branch { children } => {
                    let Some(child) = &mut children[key.first().unwrap() as usize] else { break };
                    key = key.slice(1..);
                    node = child;
                }
                _ => break,
            }
        }
        proof
    }
}

/// Builds the state trie for the given accounts and returns its root together with the RLP
/// encoding of every node of the account trie and all storage tries.
///
/// The node set is a witness for any execution against this state: it is a strict superset of
/// the nodes touched by any particular block.
pub fn state_trie_witness(accounts: &AddressMap<DbAccount>) -> (B256, Vec<Bytes>) {
    let mut rlp_buf = Vec::new();
    let mut account_trie = IncrementalTrie::default();
    let mut nodes = Vec::new();
    for (address, account) in accounts {
        if account.account_state == AccountState::NotExisting {
            continue;
        }

        // Keep only one storage trie alive while collecting the witness.
        let mut storage_trie = IncrementalTrie::from_storage(&account.storage);
        let storage_root = storage_trie.root_with_buf(&mut rlp_buf);
        storage_trie.root.collect_nodes(&mut rlp_buf, &mut nodes);
        account_trie.insert(
            keccak256(address),
            trie_account_rlp_with_storage_root(&account.info, storage_root),
        );
    }
    account_trie.root.collect_nodes(&mut rlp_buf, &mut nodes);
    let root = account_trie.root_with_buf(&mut rlp_buf);
    nodes.sort_unstable();
    nodes.dedup();
    (root, nodes)
}

pub fn build_root(values: impl IntoIterator<Item = (Nibbles, Vec<u8>)>) -> B256 {
    let mut builder = HashBuilder::default();
    for (key, value) in values {
        builder.add_leaf(key, value.as_ref());
    }
    builder.root()
}

/// Builds state root from the given accounts
pub fn state_root(accounts: &AddressMap<DbAccount>) -> B256 {
    build_root(trie_accounts(accounts))
}

/// Builds storage root from the given storage
pub fn storage_root(storage: &U256Map<U256>) -> B256 {
    build_root(trie_storage(storage))
}

/// Builds iterator over stored key-value pairs ready for storage trie root calculation.
pub fn trie_storage(storage: &U256Map<U256>) -> Vec<(Nibbles, Vec<u8>)> {
    let mut storage = storage
        .iter()
        .filter(|(_, value)| !value.is_zero())
        .map(|(key, value)| {
            let data = alloy_rlp::encode(value);
            (Nibbles::unpack(keccak256(key.to_be_bytes::<32>())), data)
        })
        .collect::<Vec<_>>();
    storage.sort_by_key(|(key, _)| *key);

    storage
}

/// Builds iterator over stored key-value pairs ready for account trie root calculation.
pub fn trie_accounts(accounts: &AddressMap<DbAccount>) -> Vec<(Nibbles, Vec<u8>)> {
    let mut accounts: Vec<(Nibbles, Vec<u8>)> = accounts
        .iter()
        .filter(|(_, account)| account.account_state != AccountState::NotExisting)
        .map(|(address, account)| {
            let data = trie_account_rlp(&account.info, &account.storage);
            (Nibbles::unpack(keccak256(*address)), data)
        })
        .collect();
    accounts.sort_by_key(|(key, _)| *key);

    accounts
}

/// Returns the RLP for this account.
pub fn trie_account_rlp(info: &AccountInfo, storage: &U256Map<U256>) -> Vec<u8> {
    trie_account_rlp_with_storage_root(info, storage_root(storage))
}

/// Returns the RLP for this account with an already computed storage root.
fn trie_account_rlp_with_storage_root(info: &AccountInfo, storage_root: B256) -> Vec<u8> {
    alloy_rlp::encode(TrieAccount::new(info.nonce, info.balance, storage_root, info.code_hash))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_roots_omit_zero_storage_and_non_existing_accounts() {
        let mut storage = U256Map::default();
        storage.insert(U256::ONE, U256::ZERO);
        assert_eq!(storage_root(&storage), EMPTY_ROOT_HASH);

        let mut accounts = AddressMap::default();
        accounts
            .insert(alloy_primitives::Address::with_last_byte(1), DbAccount::new_not_existing());
        assert_eq!(state_root(&accounts), EMPTY_ROOT_HASH);
        assert_eq!(StateRootCache::default().root(&accounts), EMPTY_ROOT_HASH);
    }

    #[test]
    fn incremental_roots_preserve_uncached_state_and_replace_cleared_storage() {
        let address = alloy_primitives::Address::with_last_byte(1);
        let untouched = alloy_primitives::Address::with_last_byte(2);
        let [one, two, three, four] = [1u64, 2, 3, 4].map(U256::from);
        let original = DbAccount {
            info: AccountInfo { balance: U256::from(100), ..Default::default() },
            account_state: AccountState::None,
            storage: [(one, U256::from(11)), (two, U256::from(22))].into_iter().collect(),
        };
        let mut full = AddressMap::from_iter([(address, original.clone()), (untouched, original)]);
        let mut cache = StateRootCache::default();
        assert_eq!(cache.root(&full), state_root(&full));
        let mut previous = AddressMap::default();
        let mut check = |overlay: &AddressMap<DbAccount>, full: &AddressMap<DbAccount>| {
            assert!(cache.record_overlay(overlay, &previous));
            assert_eq!(cache.root(overlay), state_root(full));
            previous.clone_from(overlay);
        };

        // An ordinary write must retain storage and accounts absent from the overlay.
        let mut overlay = AddressMap::from_iter([(
            address,
            DbAccount {
                info: full[&address].info.clone(),
                account_state: AccountState::Touched,
                storage: [(one, U256::from(33))].into_iter().collect(),
            },
        )]);
        full.get_mut(&address).unwrap().storage.insert(one, U256::from(33));
        check(&overlay, &full);

        // Zero removes a leaf originally present only in the base; a new slot adds one.
        overlay.get_mut(&address).unwrap().storage.extend([(two, U256::ZERO), (three, four)]);
        full.get_mut(&address).unwrap().storage.remove(&two);
        full.get_mut(&address).unwrap().storage.insert(three, four);
        check(&overlay, &full);

        // A balance-only override must not clear unread storage.
        overlay.get_mut(&address).unwrap().info.balance = U256::from(101);
        full.get_mut(&address).unwrap().info.balance = U256::from(101);
        check(&overlay, &full);

        // A deleted account must lose both its account leaf and its storage trie.
        overlay.insert(address, DbAccount::new_not_existing());
        full.remove(&address);
        check(&overlay, &full);

        // Recreate, then replace storage again without changing StorageCleared. Each replacement
        // must discard the previous slot set, including slots introduced by earlier blocks.
        for slot in [three, four] {
            let account = DbAccount {
                info: AccountInfo { balance: U256::from(102), ..Default::default() },
                account_state: AccountState::StorageCleared,
                storage: [(slot, U256::from(55))].into_iter().collect(),
            };
            overlay.insert(address, account.clone());
            full.insert(address, account);
            check(&overlay, &full);
        }
    }

    #[test]
    fn overlay_roots_rebuild_when_base_storage_is_exposed_again() {
        let address = alloy_primitives::Address::with_last_byte(1);
        let [one, two] = [1u64, 2].map(U256::from);
        let base = DbAccount {
            info: AccountInfo { balance: U256::from(100), ..Default::default() },
            storage: [(one, U256::from(11)), (two, U256::from(22))].into_iter().collect(),
            ..Default::default()
        };
        for account_state in
            [AccountState::Touched, AccountState::StorageCleared, AccountState::NotExisting]
        {
            let storage = if account_state == AccountState::NotExisting {
                U256Map::default()
            } else {
                [(one, U256::from(33))].into_iter().collect()
            };
            let previous = AddressMap::from_iter([(
                address,
                DbAccount { account_state: account_state.clone(), storage, ..base.clone() },
            )]);
            // Retain every overlay key when losing StorageCleared: the newly exposed base slot
            // still requires a rebuild. NotExisting likewise has no keys to lose.
            let storage = if account_state.is_storage_cleared() {
                previous[&address].storage.clone()
            } else {
                U256Map::default()
            };
            let mut merged = base.clone();
            merged.storage.extend(storage.clone());
            let overlay = AddressMap::from_iter([(
                address,
                DbAccount { account_state: AccountState::Touched, storage, ..base.clone() },
            )]);
            let mut cache = StateRootCache::default();
            cache.root(&previous);
            assert!(!cache.record_overlay(&overlay, &previous));
            let full = AddressMap::from_iter([(address, merged)]);
            assert_eq!(cache.root(&full), state_root(&full));
            assert!(!cache.record_overlay(&AddressMap::default(), &overlay));
        }
    }

    fn rebuilt_root(values: &B256Map<Vec<u8>>) -> B256 {
        let mut leaves = values
            .iter()
            .map(|(key, value)| (Nibbles::unpack(*key), value.clone()))
            .collect::<Vec<_>>();
        leaves.sort_by_key(|(key, _)| *key);
        build_root(leaves)
    }

    #[test]
    fn incremental_trie_matches_full_rebuild() {
        let mut trie = IncrementalTrie::default();
        let mut values = B256Map::default();
        assert_eq!(trie.root(), EMPTY_ROOT_HASH);

        for index in 0..128 {
            let key = keccak256(U256::from(index).to_be_bytes::<32>());
            let value = alloy_rlp::encode(U256::from(index + 1));
            trie.insert(key, value.clone());
            values.insert(key, value);
            assert_eq!(trie.root(), rebuilt_root(&values));
        }

        for index in (0..128).step_by(3) {
            let key = keccak256(U256::from(index).to_be_bytes::<32>());
            let value = alloy_rlp::encode(U256::from(index + 1_000));
            trie.insert(key, value.clone());
            values.insert(key, value);
            assert_eq!(trie.root(), rebuilt_root(&values));
        }

        for index in (0..128).rev() {
            let key = keccak256(U256::from(index).to_be_bytes::<32>());
            trie.remove(key);
            values.remove(&key);
            assert_eq!(trie.root(), rebuilt_root(&values));
        }
    }

    #[test]
    fn diff_roots_match_full_rebuild() {
        let [address, other, empty] = [1, 2, 3].map(alloy_primitives::Address::with_last_byte);
        let [one, two, three] = [1u64, 2, 3].map(U256::from);
        let account = DbAccount {
            info: AccountInfo { balance: U256::from(100), ..Default::default() },
            storage: [(one, U256::from(11)), (two, U256::from(22))].into_iter().collect(),
            ..Default::default()
        };
        let mut accounts = AddressMap::from_iter([(address, account.clone()), (other, account)]);
        let mut cache = StateRootCache::default();
        let mut previous = AddressMap::default();
        let mut check = |accounts: &AddressMap<DbAccount>| {
            cache.record_diff(accounts, &previous);
            assert_eq!(cache.root(accounts), state_root(accounts));
            previous.clone_from(accounts);
        };
        check(&accounts);

        // Slot updates, additions, removals, and zero values.
        let storage = &mut accounts.get_mut(&address).unwrap().storage;
        storage.insert(one, U256::from(33));
        storage.insert(three, U256::from(44));
        storage.remove(&two);
        check(&accounts);
        accounts.get_mut(&address).unwrap().storage.insert(one, U256::ZERO);
        check(&accounts);

        // Account changes without storage changes.
        accounts.get_mut(&address).unwrap().info.balance = U256::from(101);
        check(&accounts);
        accounts.get_mut(&address).unwrap().account_state = AccountState::Touched;
        check(&accounts);
        accounts.insert(
            empty,
            DbAccount { account_state: AccountState::Touched, ..Default::default() },
        );
        check(&accounts);
        accounts.get_mut(&empty).unwrap().account_state = AccountState::NotExisting;
        check(&accounts);

        // A deleted account keeps cached storage, which must reappear when it is recreated.
        accounts.get_mut(&other).unwrap().account_state = AccountState::NotExisting;
        check(&accounts);
        accounts.get_mut(&other).unwrap().storage.insert(three, U256::from(55));
        check(&accounts);
        accounts.get_mut(&other).unwrap().account_state = AccountState::Touched;
        check(&accounts);

        // Replaced storage drops every previous slot.
        let replaced = accounts.get_mut(&other).unwrap();
        replaced.account_state = AccountState::StorageCleared;
        replaced.storage = [(two, U256::from(66))].into_iter().collect();
        check(&accounts);

        // Accounts missing from the next state lose their leaves.
        accounts.remove(&address);
        check(&accounts);
    }

    #[test]
    fn cached_proofs_match_rebuilt_proofs() {
        let [large, single, empty, absent, deleted] =
            [1, 2, 3, 4, 5].map(alloy_primitives::Address::with_last_byte);
        let slot = |index: u64| B256::from(U256::from(index));
        let keys = [0, 1, 2, 7, 63, 64, 500].map(slot);
        let mut accounts = AddressMap::default();
        let mut cache = StateRootCache::default();
        let mut previous = AddressMap::default();
        let mut check = |accounts: &AddressMap<DbAccount>| {
            cache.record_diff(accounts, &previous);
            for address in [large, single, empty, absent, deleted] {
                let expected = super::super::prove_account(accounts, address, &keys);
                assert_eq!(cache.prove(accounts, address, &keys), Some(expected), "{address}");
            }
            previous.clone_from(accounts);
        };
        check(&accounts);
        let account = |slots: &[u64]| DbAccount {
            info: AccountInfo { balance: U256::from(7), nonce: 3, ..Default::default() },
            account_state: AccountState::Touched,
            storage: slots
                .iter()
                .map(|&index| (U256::from(index), U256::from(index + 1)))
                .collect(),
        };
        accounts.insert(single, account(&[7]));
        check(&accounts);

        accounts.insert(large, account(&(0..64).collect::<Vec<_>>()));
        accounts.insert(empty, account(&[]));
        accounts.insert(deleted, DbAccount::new_not_existing());
        check(&accounts);

        let storage = &mut accounts.get_mut(&large).unwrap().storage;
        storage.insert(U256::from(1), U256::from(99));
        storage.insert(U256::from(2), U256::ZERO);
        storage.remove(&U256::from(7));
        storage.insert(U256::from(500), U256::from(5));
        accounts.insert(deleted, account(&[0]));
        accounts.get_mut(&single).unwrap().account_state = AccountState::NotExisting;
        check(&accounts);
    }
}
