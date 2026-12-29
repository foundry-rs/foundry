use alloy_primitives::map::foldhash::fast::FixedState;
use hashbrown::{HashTable, hash_table::Entry};
use std::{
    cmp::Ordering,
    fmt,
    hash::{BuildHasher, Hash, Hasher},
    sync::{Arc, Weak},
};

/// Shared handle for a hash-consed value.
///
/// Equality is pointer equality only. Hashing writes the cached structural hash
/// instead of walking the value. `M` holds facts computed once per value, outside its identity.
pub(in crate::runtime) struct HashConsed<T, M = ()> {
    inner: Arc<HashConsedInner<T, M>>,
}

struct HashConsedInner<T, M> {
    hash: u64,
    value: T,
    memo: M,
}

impl<T, M> HashConsed<T, M> {
    #[inline]
    pub(in crate::runtime::expr) fn stable_hash_cmp(&self, other: &Self) -> Ordering {
        self.inner.hash.cmp(&other.inner.hash)
    }

    /// Orders nodes within one hash-consing context without inspecting or rendering their value.
    ///
    /// The cached structural hash handles the common case. Pointer identity is only a tie-breaker
    /// for distinct nodes with the same hash; structurally equal values share one node.
    #[inline]
    pub(in crate::runtime::expr) fn identity_cmp(&self, other: &Self) -> Ordering {
        self.stable_hash_cmp(other)
            .then_with(|| Arc::as_ptr(&self.inner).cmp(&Arc::as_ptr(&other.inner)))
    }

    #[inline]
    pub(in crate::runtime) fn value(&self) -> &T {
        &self.inner.value
    }

    #[inline]
    pub(in crate::runtime) fn memo(&self) -> &M {
        &self.inner.memo
    }
}

impl<T, M> Clone for HashConsed<T, M> {
    #[inline]
    fn clone(&self) -> Self {
        Self { inner: self.inner.clone() }
    }
}

impl<T, M> PartialEq for HashConsed<T, M> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

impl<T, M> Eq for HashConsed<T, M> {}

impl<T, M> Hash for HashConsed<T, M> {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.inner.hash.hash(state);
    }
}

impl<T: fmt::Debug, M> fmt::Debug for HashConsed<T, M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.value().fmt(f)
    }
}

const MIN_GC_THRESHOLD: usize = 1024;

/// Hash-consing table for sharing structurally equal immutable values.
///
/// The table stores weak references so interned values disappear when the rest of
/// the symbolic state stops using them. `make` removes dead entries encountered
/// during lookup and periodically sweeps distinct dead values before they can
/// grow the table without bound.
pub(in crate::runtime) struct HashCons<T, M = ()> {
    table: HashTable<HashConsEntry<T, M>>,
    hash_builder: FixedState,
    gc_threshold: usize,
}

struct HashConsEntry<T, M> {
    hash: u64,
    value: Weak<HashConsedInner<T, M>>,
}

impl<T, M> HashConsEntry<T, M> {
    const fn hash(&self) -> u64 {
        self.hash
    }
}

impl<T, M> HashCons<T, M> {
    pub(in crate::runtime) fn new() -> Self {
        Self {
            table: HashTable::new(),
            hash_builder: FixedState::default(),
            gc_threshold: MIN_GC_THRESHOLD,
        }
    }

    fn hash<Q: Hash + ?Sized>(&self, value: &Q) -> u64 {
        self.hash_builder.hash_one(value)
    }
}

impl<T: Eq + Hash, M: Default> HashCons<T, M> {
    pub(in crate::runtime) fn make(&mut self, value: T) -> HashConsed<T, M> {
        self.make_with(value, |_| M::default())
    }
}

impl<T: Eq + Hash, M> HashCons<T, M> {
    /// Returns the shared handle for `value`, computing its facts with `memo` if it is new.
    pub(in crate::runtime) fn make_with(
        &mut self,
        value: T,
        memo: impl FnOnce(&T) -> M,
    ) -> HashConsed<T, M> {
        if self.table.len() >= self.gc_threshold {
            self.table.retain(|entry| entry.value.strong_count() != 0);
            self.gc_threshold = self.table.len().saturating_mul(2).max(MIN_GC_THRESHOLD);
        }

        let hash = self.hash(&value);
        loop {
            let mut found = None;
            let mut matched_dead_entry = false;
            match self.table.entry(
                hash,
                |entry| {
                    if entry.hash() != hash {
                        return false;
                    }
                    match entry.value.upgrade() {
                        Some(existing) if existing.value == value => {
                            found = Some(existing);
                            true
                        }
                        None => {
                            matched_dead_entry = true;
                            true
                        }
                        Some(_) => false,
                    }
                },
                HashConsEntry::hash,
            ) {
                Entry::Occupied(entry) => {
                    if let Some(inner) = found {
                        return HashConsed { inner };
                    }
                    debug_assert!(matched_dead_entry);
                    let _ = entry.remove();
                }
                Entry::Vacant(entry) => {
                    let memo = memo(&value);
                    let inner = Arc::new(HashConsedInner { hash, value, memo });
                    entry.insert(HashConsEntry { hash, value: Arc::downgrade(&inner) });
                    return HashConsed { inner };
                }
            }
        }
    }
}
