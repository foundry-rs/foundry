//! Cache related abstraction

use alloy_chains::Chain;
use alloy_primitives::{
    Address, B256, Bytes, FixedBytes, KECCAK256_EMPTY, U256,
    map::{AddressHashMap, U256Map},
};
use parking_lot::RwLock;
use serde::{
    Deserialize, Deserializer, Serialize, Serializer, de::DeserializeOwned, ser::SerializeMap,
};
#[cfg(not(feature = "zstd"))]
use std::io::{BufWriter, Write};
use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};
use url::Url;
#[cfg(feature = "zstd")]
use zstd::{Encoder, decode_all};

pub type StorageInfo = U256Map<U256>;

/// Account metadata and code fetched from the remote endpoint.
///
/// The cache holds what the remote reports, without EVM semantics: an account the remote does not
/// hold is an empty account, since RPCs cannot tell the two apart.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountInfo {
    /// Account balance.
    pub balance: U256,
    /// Account nonce.
    pub nonce: u64,
    /// Hash of `code`, or [`KECCAK256_EMPTY`] for an account without code.
    pub code_hash: B256,
    /// Raw account code, or `None` when only `code_hash` is known.
    #[serde(default, deserialize_with = "deserialize_code")]
    pub code: Option<Bytes>,
    /// Raw chain-specific account payload, such as a Tempo account's configuration commitment.
    ///
    /// Only [`AccountFetchPolicy::RequireAccountInfoWithExtension`] fetches it; it is empty
    /// otherwise, and in caches written before it was recorded.
    #[serde(default, skip_serializing_if = "<[u8]>::is_empty")]
    pub extension: Bytes,
}

impl Default for AccountInfo {
    fn default() -> Self {
        Self {
            balance: U256::ZERO,
            nonce: 0,
            code_hash: KECCAK256_EMPTY,
            code: Some(Bytes::new()),
            extension: Bytes::new(),
        }
    }
}

/// Reads account code as raw bytes, or as REVM's bytecode encoding in caches written before.
fn deserialize_code<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Bytes>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Code {
        Raw(Bytes),
        Revm(RevmBytecode),
    }

    #[derive(Deserialize)]
    enum RevmBytecode {
        LegacyAnalyzed { bytecode: Bytes, original_len: usize },
        Eip7702 { delegated_address: Address },
    }

    Ok(match Option::<Code>::deserialize(deserializer)? {
        None => None,
        Some(Code::Raw(code)) => Some(code),
        Some(Code::Revm(RevmBytecode::LegacyAnalyzed { bytecode, original_len })) => {
            if original_len > bytecode.len() {
                return Err(serde::de::Error::custom(
                    "original_len is greater than bytecode length",
                ));
            }
            Some(bytecode.slice(..original_len))
        }
        Some(Code::Revm(RevmBytecode::Eip7702 { delegated_address })) => {
            Some([&[0xef, 0x01, 0x00], delegated_address.as_slice()].concat().into())
        }
    })
}

/// Zstd frame magic number: `0x28B52FFD` (little-endian).
const ZSTD_FRAME_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

/// Policy for loading remote account balances, nonces, and code.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountFetchPolicy {
    /// Race `eth_getAccountInfo` against separate balance, nonce, and code requests.
    #[default]
    Auto,
    /// Require `eth_getAccountInfo`, without falling back to separate requests.
    ///
    /// Use this when `eth_getBalance` does not expose the balance used by execution,
    /// such as Tempo RPCs that return a placeholder native balance.
    RequireAccountInfo,
    /// Require `eth_getAccountInfo` as [`Self::RequireAccountInfo`] does, and keep the
    /// chain-specific `extension` it returns in [`AccountInfo::extension`].
    ///
    /// Use this for chains whose execution reads the account extension, such as Tempo from T14,
    /// which stores the configuration commitment of a configurable account there.
    RequireAccountInfoWithExtension,
}

/// A shareable Block database
#[derive(Clone, Debug)]
pub struct BlockchainDb<B = serde_json::Value> {
    /// Contains all the data
    db: Arc<MemDb>,
    /// metadata of the current config
    meta: Arc<RwLock<BlockchainDbMeta<B>>>,
    /// the cache that can be flushed
    cache: Arc<JsonBlockCacheDB<B>>,
}

impl<B: ForkBlockEnv> BlockchainDb<B> {
    /// Creates a new instance of the [BlockchainDb].
    ///
    /// If a `cache_path` is provided it attempts to load a previously stored [JsonBlockCacheData]
    /// and will try to use the cached entries it holds.
    ///
    /// This will return a new and empty [MemDb] if
    ///   - `cache_path` is `None`
    ///   - the file the `cache_path` points to, does not exist
    ///   - the file contains malformed data, or if it couldn't be read
    ///   - the provided `meta` differs from [BlockchainDbMeta] that's stored on disk
    pub fn new(meta: BlockchainDbMeta<B>, cache_path: Option<PathBuf>) -> Self {
        Self::new_db(meta, cache_path, false)
    }

    /// Creates a new instance of the [BlockchainDb] without comparing block metadata.
    /// Account-fetch policies must still match, preventing reuse of incompatible account data.
    /// This is useful for offline-start mode when we don't want to fetch metadata of `block`.
    ///
    /// if a `cache_path` is provided it attempts to load a previously stored [JsonBlockCacheData]
    /// and will try to use the cached entries it holds.
    ///
    /// This will return a new and empty [MemDb] if
    ///   - `cache_path` is `None`
    ///   - the file the `cache_path` points to, does not exist
    ///   - the file contains malformed data, or if it couldn't be read
    ///   - the provided `meta` differs from [BlockchainDbMeta] that's stored on disk
    pub fn new_skip_check(meta: BlockchainDbMeta<B>, cache_path: Option<PathBuf>) -> Self {
        Self::new_db(meta, cache_path, true)
    }

    fn new_db(meta: BlockchainDbMeta<B>, cache_path: Option<PathBuf>, skip_check: bool) -> Self {
        trace!(target: "forge::cache", cache=?cache_path, "initialising blockchain db");
        // read cache and check if metadata matches
        let cache = cache_path
            .as_ref()
            .and_then(|p| {
                JsonBlockCacheDB::load(p).ok().filter(|cache| {
                    // Account-loading semantics must match even when block checks are skipped.
                    if cache.meta().read().account_fetch_policy != meta.account_fetch_policy {
                        return false;
                    }
                    if skip_check {
                        return true;
                    }
                    let mut existing = cache.meta().write();
                    existing.hosts.extend(meta.hosts.clone());
                    if meta == *existing {
                        true
                    } else {
                        warn!(target: "cache", "non-matching block metadata");
                        false
                    }
                })
            })
            .unwrap_or_else(|| JsonBlockCacheDB::new(Arc::new(RwLock::new(meta)), cache_path));

        Self { db: Arc::clone(cache.db()), meta: Arc::clone(cache.meta()), cache: Arc::new(cache) }
    }

    /// Returns the map that holds the account related info
    pub fn accounts(&self) -> &RwLock<AddressHashMap<AccountInfo>> {
        &self.db.accounts
    }

    /// Returns the map that holds the storage related info
    pub fn storage(&self) -> &RwLock<AddressHashMap<StorageInfo>> {
        &self.db.storage
    }

    /// Returns the map that holds all the block hashes
    pub fn block_hashes(&self) -> &RwLock<U256Map<B256>> {
        &self.db.block_hashes
    }

    /// Returns the Env related metadata
    pub const fn meta(&self) -> &Arc<RwLock<BlockchainDbMeta<B>>> {
        &self.meta
    }

    /// Returns the inner cache
    pub const fn cache(&self) -> &Arc<JsonBlockCacheDB<B>> {
        &self.cache
    }

    /// Returns the underlying storage
    pub const fn db(&self) -> &Arc<MemDb> {
        &self.db
    }
}

/// Marker trait for block environment types that can be used with the forking backend.
///
/// Automatically implemented for any `B: Serialize + DeserializeOwned + Default + Clone +
/// PartialEq + Send + Sync + 'static`.
pub trait ForkBlockEnv:
    Serialize + DeserializeOwned + Default + Clone + PartialEq + Send + Sync + 'static
{
}

impl<B: Serialize + DeserializeOwned + Default + Clone + PartialEq + Send + Sync + 'static>
    ForkBlockEnv for B
{
}

/// relevant identifying markers in the context of [BlockchainDb]
#[derive(Clone, Debug, Default, Eq)]
pub struct BlockchainDbMeta<B> {
    /// The chain of the blockchain of the block environment
    pub chain: Option<Chain>,
    /// The block environment
    pub block_env: B,
    /// All the hosts used to connect to
    pub hosts: BTreeSet<String>,
    /// Hash of the exact block anchoring the cached state.
    pub fork_hash: Option<B256>,
    /// Opaque identity of the RPC source and its authentication context.
    pub source_id: Option<B256>,
    /// Account-loading semantics used to populate this cache.
    pub account_fetch_policy: AccountFetchPolicy,
}

impl<B> BlockchainDbMeta<B> {
    /// Creates a new instance
    pub fn new(block_env: B, url: String) -> Self {
        let host = Url::parse(&url)
            .ok()
            .and_then(|url| url.host().map(|host| host.to_string()))
            .unwrap_or(url);

        Self {
            chain: None,
            block_env,
            hosts: BTreeSet::from([host]),
            fork_hash: None,
            source_id: None,
            account_fetch_policy: AccountFetchPolicy::Auto,
        }
    }

    /// Sets the remote account-loading policy and binds cached data to that policy.
    pub const fn with_account_fetch_policy(mut self, policy: AccountFetchPolicy) -> Self {
        self.account_fetch_policy = policy;
        self
    }

    /// Infers the host from the provided url and adds it to the set of hosts
    pub fn with_url(mut self, url: &str) -> Self {
        let host = Url::parse(url)
            .ok()
            .and_then(|url| url.host().map(|host| host.to_string()))
            .unwrap_or(url.to_string());
        self.hosts.insert(host);
        self
    }

    /// Sets the [Chain] of this instance
    pub const fn set_chain(mut self, chain: Chain) -> Self {
        self.chain = Some(chain);
        self
    }

    /// Sets the block environment of this instance
    pub fn set_block_env(mut self, block_env: B) -> Self {
        self.block_env = block_env;
        self
    }

    /// Binds cached data to an exact fork block and opaque RPC source identity.
    pub const fn with_fork_identity(mut self, fork_hash: B256, source_id: B256) -> Self {
        self.fork_hash = Some(fork_hash);
        self.source_id = Some(source_id);
        self
    }
}

// Ignore hosts, which only record where the cache was fetched from. The endpoint's identity is
// `source_id`; callers keep each endpoint's cache in its own file.
impl<B: PartialEq> PartialEq for BlockchainDbMeta<B> {
    fn eq(&self, other: &Self) -> bool {
        self.block_env == other.block_env
            && self.fork_hash == other.fork_hash
            && self.source_id == other.source_id
            && self.account_fetch_policy == other.account_fetch_policy
    }
}

impl<B: Serialize> Serialize for BlockchainDbMeta<B> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        let field_count = 3
            + usize::from(self.chain.is_some())
            + usize::from(self.fork_hash.is_some())
            + usize::from(self.source_id.is_some());
        let mut s = serializer.serialize_struct("BlockchainDbMeta", field_count)?;
        if let Some(chain) = &self.chain {
            s.serialize_field("chain", chain)?;
        }
        s.serialize_field("block_env", &self.block_env)?;
        s.serialize_field("hosts", &self.hosts)?;
        s.serialize_field("account_fetch_policy", &self.account_fetch_policy)?;
        if let Some(fork_hash) = self.fork_hash {
            s.serialize_field("fork_hash", &fork_hash)?;
        }
        if let Some(source_id) = self.source_id {
            s.serialize_field("source_id", &source_id)?;
        }
        s.end()
    }
}

/// A backwards compatible representation of a block environment type `B`.
///
/// This prevents deserialization errors of cache files caused by breaking changes to the
/// block environment, for example enabling an optional feature that adds new fields.
/// By filling in missing fields from `B::default()` we can prevent cache file issues.
struct BlockEnvBackwardsCompat<B> {
    inner: B,
}

impl<'de, B: DeserializeOwned + Default + Serialize> Deserialize<'de>
    for BlockEnvBackwardsCompat<B>
{
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut value = serde_json::Value::deserialize(deserializer)?;

        // Fill missing fields only for object defaults; serde_json::Value defaults to null.
        if let Some(obj) = value.as_object_mut()
            && let serde_json::Value::Object(defaults) =
                serde_json::to_value(B::default()).map_err(serde::de::Error::custom)?
        {
            for (key, value) in defaults {
                obj.entry(key).or_insert(value);
            }
        }

        let inner: B = serde_json::from_value(value).map_err(serde::de::Error::custom)?;
        Ok(Self { inner })
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Hosts {
    Multi(BTreeSet<String>),
    Single(String),
}

impl From<Hosts> for BTreeSet<String> {
    fn from(hosts: Hosts) -> Self {
        match hosts {
            Hosts::Multi(hosts) => hosts,
            Hosts::Single(host) => Self::from([host]),
        }
    }
}

impl<'de, B: DeserializeOwned + Default + Serialize> Deserialize<'de> for BlockchainDbMeta<B> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(bound = "B: DeserializeOwned + Default + Serialize")]
        struct Meta<B> {
            chain: Option<Chain>,
            block_env: BlockEnvBackwardsCompat<B>,
            #[serde(alias = "host")]
            hosts: Hosts,
            #[serde(default)]
            fork_hash: Option<B256>,
            #[serde(default)]
            source_id: Option<B256>,
            #[serde(default)]
            account_fetch_policy: AccountFetchPolicy,
        }

        let Meta { chain, block_env, hosts, fork_hash, source_id, account_fetch_policy } =
            Meta::deserialize(deserializer)?;
        Ok(Self {
            chain,
            block_env: block_env.inner,
            hosts: hosts.into(),
            fork_hash,
            source_id,
            account_fetch_policy,
        })
    }
}

/// In Memory cache containing all fetched accounts and storage slots
/// and their values from RPC
#[derive(Debug, Default)]
pub struct MemDb {
    /// Account related data
    pub accounts: RwLock<AddressHashMap<AccountInfo>>,
    /// Storage related data
    pub storage: RwLock<AddressHashMap<StorageInfo>>,
    /// All retrieved block hashes
    pub block_hashes: RwLock<U256Map<B256>>,
}

impl MemDb {
    /// Clears all data stored in this db
    pub fn clear(&self) {
        self.accounts.write().clear();
        self.storage.write().clear();
        self.block_hashes.write().clear();
    }

    // Inserts the account, replacing it if it exists already
    pub fn do_insert_account(&self, address: Address, account: AccountInfo) {
        self.accounts.write().insert(address, account);
    }
}

impl Clone for MemDb {
    fn clone(&self) -> Self {
        Self {
            storage: RwLock::new(self.storage.read().clone()),
            accounts: RwLock::new(self.accounts.read().clone()),
            block_hashes: RwLock::new(self.block_hashes.read().clone()),
        }
    }
}

/// A DB that stores the cached content in a json file
#[derive(Debug)]
pub struct JsonBlockCacheDB<B> {
    /// Where this cache file is stored.
    ///
    /// If this is a [None] then caching is disabled
    cache_path: Option<PathBuf>,
    /// Object that's stored in a json file
    data: JsonBlockCacheData<B>,
    /// Number of database requests that were served from the cache.
    cache_hits: HitCounter,
    /// Number of cache lookups that scheduled a provider request.
    cache_misses: AtomicU64,
}

/// Number of [`HitCounter`] slots. A thread always counts into the same slot.
const HIT_SLOTS: usize = 16;

/// Counts cache hits in per-thread slots, each on its own cache line.
///
/// Every thread that reads a cached value counts a hit, so one shared counter would move its
/// cache line between those threads on every read.
#[derive(Debug, Default)]
struct HitCounter([CacheLine; HIT_SLOTS]);

/// A counter alone on a 128-byte line: the line size of Apple silicon, and the pair of lines
/// that x86 prefetches together.
#[derive(Debug, Default)]
#[repr(align(128))]
struct CacheLine(AtomicU64);

impl HitCounter {
    fn increment(&self) {
        static NEXT_SLOT: AtomicUsize = AtomicUsize::new(0);
        thread_local! {
            static SLOT: usize = NEXT_SLOT.fetch_add(1, Ordering::Relaxed) % HIT_SLOTS;
        }
        let slot = SLOT.with(|slot| *slot);
        self.0[slot].0.fetch_add(1, Ordering::Relaxed);
    }

    fn get(&self) -> u64 {
        self.0.iter().map(|line| line.0.load(Ordering::Relaxed)).sum()
    }
}

impl<B> JsonBlockCacheDB<B> {
    /// Creates a new instance.
    fn new(meta: Arc<RwLock<BlockchainDbMeta<B>>>, cache_path: Option<PathBuf>) -> Self {
        Self {
            cache_path,
            data: JsonBlockCacheData { meta, data: Arc::new(Default::default()) },
            cache_hits: HitCounter::default(),
            cache_misses: AtomicU64::new(0),
        }
    }

    /// Returns the [MemDb] it holds access to
    pub const fn db(&self) -> &Arc<MemDb> {
        &self.data.data
    }

    /// Metadata stored alongside the data
    pub const fn meta(&self) -> &Arc<RwLock<BlockchainDbMeta<B>>> {
        &self.data.meta
    }

    /// Returns `true` if this is a transient cache and nothing will be flushed
    pub const fn is_transient(&self) -> bool {
        self.cache_path.is_none()
    }

    /// Returns the cache path.
    pub fn cache_path(&self) -> Option<&Path> {
        self.cache_path.as_deref()
    }

    pub(crate) fn record_cache_hit(&self) {
        self.cache_hits.increment();
    }

    pub(crate) fn record_cache_miss(&self) {
        self.cache_misses.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn cache_hits(&self) -> u64 {
        self.cache_hits.get()
    }

    pub(crate) fn cache_misses(&self) -> u64 {
        self.cache_misses.load(Ordering::Relaxed)
    }
}

impl<B: ForkBlockEnv> JsonBlockCacheDB<B> {
    /// Loads the contents of the diskmap file and returns the read object.
    ///
    /// When the `zstd` feature is enabled, this will transparently detect and decompress
    /// zstd-compressed cache files (by checking for the zstd magic bytes `0x28B52FFD`).
    /// Plain JSON files are always supported regardless of feature flags.
    ///
    /// # Errors
    /// This will fail if
    ///   - the `path` does not exist
    ///   - the format does not match [JsonBlockCacheData]
    pub fn load(path: impl Into<PathBuf>) -> eyre::Result<Self> {
        let path = path.into();
        trace!(target: "cache", ?path, "reading json cache");
        let raw = fs::read(&path).inspect_err(|err| {
            warn!(?err, ?path, "Failed to read cache file");
        })?;

        let json_bytes = maybe_decompress(&raw, &path).inspect_err(|err| {
            warn!(target: "cache", ?err, ?path, "Failed to decode cache file");
        })?;

        let data = serde_json::from_slice(&json_bytes).inspect_err(|err| {
            warn!(target: "cache", ?err, ?path, "Failed to deserialize cache data");
        })?;
        trace!(target: "cache", ?path, "read json cache");
        Ok(Self {
            cache_path: Some(path),
            data,
            cache_hits: HitCounter::default(),
            cache_misses: AtomicU64::new(0),
        })
    }
}

/// Decompresses the raw bytes if they are zstd-compressed, otherwise returns them as-is.
///
/// When the `zstd` feature is **not** enabled and zstd-compressed data is detected, this
/// returns an error with a helpful message.
fn maybe_decompress(raw: &[u8], path: &Path) -> eyre::Result<Vec<u8>> {
    if !raw.starts_with(&ZSTD_FRAME_MAGIC) {
        return Ok(raw.to_vec());
    }

    #[cfg(feature = "zstd")]
    {
        trace!(target: "cache", ?path, "decompressing zstd cache");
        let decompressed = decode_all(raw).inspect_err(|err| {
            warn!(target: "cache", ?err, ?path, "Failed to decompress zstd cache");
        })?;
        Ok(decompressed)
    }

    #[cfg(not(feature = "zstd"))]
    {
        eyre::bail!(
            "cache file at `{}` is zstd-compressed but the `zstd` feature is not enabled",
            path.display()
        );
    }
}

impl<B: Serialize + Clone> JsonBlockCacheDB<B> {
    /// Flushes the DB to disk if caching is enabled.
    #[instrument(level = "warn", skip_all, fields(path = ?self.cache_path))]
    pub fn flush(&self) {
        let Some(path) = &self.cache_path else { return };
        self.flush_to(path.as_path());
    }

    /// Flushes the DB to a specific file.
    ///
    /// The cache is written to a temporary file next to `cache_path` and then renamed over it, so
    /// an interrupted or failed flush keeps the previous cache. If the temporary file cannot be
    /// created for lack of permission, or cannot be renamed, the cache is overwritten in place.
    ///
    /// When the `zstd` feature is enabled, the cache is written as zstd-compressed JSON.
    /// Otherwise, plain JSON is written.
    pub fn flush_to(&self, cache_path: &Path) {
        trace!(target: "cache", "saving json cache");

        if let Some(parent) = cache_path.parent() {
            let _ = fs::create_dir_all(parent);
        }

        // Replace the target of a symlinked cache file rather than the link itself.
        let path = fs::canonicalize(cache_path).unwrap_or_else(|_| cache_path.to_path_buf());
        remove_stale_temp_files(&path);
        // The random name keeps concurrent flushes of the same cache apart.
        let mut tmp_path = path.clone().into_os_string();
        tmp_path.push(format!(".{:x}.tmp", FixedBytes::<8>::random()));

        let write_in_place = || fs::File::create(&path).and_then(|file| self.write_to(file));
        let result = match fs::File::create_new(&tmp_path) {
            // A bind-mounted or locked cache file cannot be replaced, so overwrite it in place.
            Ok(file) => self
                .write_to(file)
                .and_then(|()| fs::rename(&tmp_path, &path).or_else(|_| write_in_place())),
            // A read-only directory cannot hold the temporary file.
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
                ) =>
            {
                write_in_place()
            }
            Err(e) => Err(e),
        };
        // A successful rename already moved the temporary file.
        let _ = fs::remove_file(&tmp_path);
        if let Err(e) = result {
            return warn!(target: "cache", %e, ?path, "Failed to write json cache");
        }

        trace!(target: "cache", "saved json cache");
    }

    /// Writes the complete cache to `file`.
    fn write_to(&self, file: fs::File) -> io::Result<()> {
        #[cfg(feature = "zstd")]
        {
            // Default zstd compression level (3) offers a good balance of speed and ratio.
            let mut encoder = Encoder::new(file, 3)?;
            serde_json::to_writer(&mut encoder, &self.data)?;
            encoder.finish()?;
        }

        #[cfg(not(feature = "zstd"))]
        {
            let mut writer = BufWriter::new(file);
            serde_json::to_writer(&mut writer, &self.data)?;
            writer.flush()?;
        }

        Ok(())
    }
}

/// Age after which a temporary cache file is a leftover of a killed process.
///
/// A flush takes seconds, so this never matches a file that another process still writes.
const STALE_TEMP_FILE_AGE: Duration = Duration::from_secs(10 * 60);

/// Removes old `<file>.<16 hex digits>.tmp` files that killed flushes of `path` left behind.
fn remove_stale_temp_files(path: &Path) {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) else {
        return;
    };
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let is_temp = entry.file_name().to_str().is_some_and(|file| {
            file.strip_prefix(name)
                .and_then(|rest| rest.strip_prefix('.')?.strip_suffix(".tmp"))
                .is_some_and(|id| id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        });
        let age = || entry.metadata().ok()?.modified().ok()?.elapsed().ok();
        if is_temp && age().is_some_and(|age| age > STALE_TEMP_FILE_AGE) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// The Data the [JsonBlockCacheDB] can read and flush
///
/// This will be deserialized in a JSON object with the keys:
/// `["meta", "accounts", "storage", "block_hashes", "block_hash_cache_version"]`
#[derive(Debug)]
pub struct JsonBlockCacheData<B> {
    pub meta: Arc<RwLock<BlockchainDbMeta<B>>>,
    pub data: Arc<MemDb>,
}

const BLOCK_HASH_CACHE_VERSION: u8 = 1;

impl<B: Serialize + Clone> Serialize for JsonBlockCacheData<B> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(5))?;

        map.serialize_entry("meta", &self.meta.read().clone())?;
        map.serialize_entry("accounts", &*self.data.accounts.read())?;
        map.serialize_entry("storage", &*self.data.storage.read())?;
        map.serialize_entry("block_hashes", &*self.data.block_hashes.read())?;
        map.serialize_entry("block_hash_cache_version", &BLOCK_HASH_CACHE_VERSION)?;

        map.end()
    }
}

impl<'de, B: DeserializeOwned + Default + Serialize> Deserialize<'de> for JsonBlockCacheData<B> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Data<B> {
            meta: B,
            accounts: AddressHashMap<AccountInfo>,
            storage: AddressHashMap<StorageInfo>,
            block_hashes: U256Map<B256>,
            #[serde(default)]
            block_hash_cache_version: u8,
        }

        let Data { meta, accounts, storage, mut block_hashes, block_hash_cache_version } =
            Data::<BlockchainDbMeta<B>>::deserialize(deserializer)?;
        if block_hash_cache_version != BLOCK_HASH_CACHE_VERSION {
            block_hashes.clear();
        }

        Ok(Self {
            meta: Arc::new(RwLock::new(meta)),
            data: Arc::new(MemDb {
                accounts: RwLock::new(accounts),
                storage: RwLock::new(storage),
                block_hashes: RwLock::new(block_hashes),
            }),
        })
    }
}

/// A type that flushes a `JsonBlockCacheDB` on drop
///
/// This type intentionally does not implement `Clone` since it's intended that there's only once
/// instance that will flush the cache.
#[derive(Debug)]
pub struct FlushJsonBlockCacheDB<B: Serialize + Clone>(pub Arc<JsonBlockCacheDB<B>>);

impl<B: Serialize + Clone> Drop for FlushJsonBlockCacheDB<B> {
    fn drop(&mut self) {
        trace!(target: "fork::cache", "flushing cache");
        self.0.flush();
        trace!(target: "fork::cache", "flushed cache");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::test_utils::BlockEnv;
    use alloy_primitives::{hex, keccak256};
    use std::time::SystemTime;

    #[test]
    fn hit_counter_sums_every_thread() {
        let counter = HitCounter::default();
        let threads = HIT_SLOTS as u64 + 3;
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(|| (0..1_000).for_each(|_| counter.increment()));
            }
        });
        assert_eq!(counter.get(), threads * 1_000);
    }

    #[test]
    fn can_deserialize_cache() {
        let s = r#"{
    "meta": {
        "cfg_env": {
            "chain_id": 1337,
            "perf_analyse_created_bytecodes": "Analyse",
            "limit_contract_code_size": 18446744073709551615,
            "memory_limit": 4294967295,
            "disable_block_gas_limit": false,
            "disable_eip3607": false,
            "disable_base_fee": false
        },
        "block_env": {
            "number": 15547871,
            "coinbase": "0x0000000000000000000000000000000000000000",
            "timestamp": 1663351871,
            "difficulty": "0x0",
            "basefee": 12448539171,
            "gas_limit": 30000000,
            "prevrandao": "0x0000000000000000000000000000000000000000000000000000000000000000"
        },
        "hosts": [
            "eth-mainnet.alchemyapi.io"
        ]
    },
    "accounts": {
        "0xb8ffc3cd6e7cf5a098a1c92f48009765b24088dc": {
            "balance": "0x0",
            "nonce": 10,
            "code_hash": "0x3ac64c95eedf82e5d821696a12daac0e1b22c8ee18a9fd688b00cfaf14550aad",
            "code": {
                "LegacyAnalyzed": {
                    "bytecode": "0x00",
                    "original_len": 0,
                    "jump_table": {
                      "order": "bitvec::order::Lsb0",
                      "head": {
                        "width": 8,
                        "index": 0
                      },
                      "bits": 1,
                      "data": [0]
                    }
                }
            }
        }
    },
    "storage": {
        "0xa354f35829ae975e850e23e9615b11da1b3dc4de": {
            "0x290decd9548b62a8d60345a988386fc84ba6bc95484008f6362f93160ef3e564": "0x5553444320795661756c74000000000000000000000000000000000000000000",
            "0x10": "0x37fd60ff8346",
            "0x290decd9548b62a8d60345a988386fc84ba6bc95484008f6362f93160ef3e563": "0xb",
            "0x6": "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48",
            "0x5": "0x36ff5b93162e",
            "0x14": "0x29d635a8e000",
            "0x11": "0x63224c73",
            "0x2": "0x6"
        }
    },
    "block_hashes": {
        "0xed3deb": "0xbf7be3174b261ea3c377b6aba4a1e05d5fae7eee7aab5691087c20cf353e9877",
        "0xed3de9": "0xba1c3648e0aee193e7d00dffe4e9a5e420016b4880455641085a4731c1d32eef",
        "0xed3de8": "0x61d1491c03a9295fb13395cca18b17b4fa5c64c6b8e56ee9cc0a70c3f6cf9855",
        "0xed3de7": "0xb54560b5baeccd18350d56a3bee4035432294dc9d2b7e02f157813e1dee3a0be",
        "0xed3dea": "0x816f124480b9661e1631c6ec9ee39350bda79f0cbfc911f925838d88e3d02e4b"
    }
}"#;

        let cache: JsonBlockCacheData<BlockEnv> = serde_json::from_str(s).unwrap();
        assert_eq!(cache.data.accounts.read().len(), 1);
        assert_eq!(cache.data.storage.read().len(), 1);
        assert!(cache.data.block_hashes.read().is_empty());

        serde_json::to_string(&cache).unwrap();
    }

    #[test]
    fn can_deserialize_cache_post_4844() {
        let s = r#"{
    "meta": {
        "cfg_env": {
            "chain_id": 1,
            "kzg_settings": "Default",
            "perf_analyse_created_bytecodes": "Analyse",
            "limit_contract_code_size": 18446744073709551615,
            "memory_limit": 134217728,
            "disable_block_gas_limit": false,
            "disable_eip3607": true,
            "disable_base_fee": false,
            "optimism": false
        },
        "block_env": {
            "number": 18651580,
            "coinbase": "0x4838b106fce9647bdf1e7877bf73ce8b0bad5f97",
            "timestamp": 1700950019,
            "gas_limit": 30000000,
            "basefee": 26886078239,
            "difficulty": "0xc6b1a299886016dea3865689f8393b9bf4d8f4fe8c0ad25f0058b3569297c057",
            "prevrandao": "0xc6b1a299886016dea3865689f8393b9bf4d8f4fe8c0ad25f0058b3569297c057",
            "blob_excess_gas_and_price": {
                "excess_blob_gas": 0,
                "blob_gasprice": 1
            }
        },
        "hosts": [
            "eth-mainnet.alchemyapi.io"
        ]
    },
    "accounts": {
        "0x4838b106fce9647bdf1e7877bf73ce8b0bad5f97": {
            "balance": "0x8e0c373cfcdfd0eb",
            "nonce": 128912,
            "code_hash": "0xc5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470",
            "code": {
                "LegacyAnalyzed": {
                    "bytecode": "0x00",
                    "original_len": 0,
                    "jump_table": {
                      "order": "bitvec::order::Lsb0",
                      "head": {
                        "width": 8,
                        "index": 0
                      },
                      "bits": 1,
                      "data": [0]
                    }
                }
            }
        }
    },
    "storage": {},
    "block_hashes": {}
}"#;

        let cache: JsonBlockCacheData<BlockEnv> = serde_json::from_str(s).unwrap();
        assert_eq!(cache.data.accounts.read().len(), 1);

        serde_json::to_string(&cache).unwrap();
    }

    #[test]
    fn account_fetch_policy_invalidates_incompatible_disk_caches() {
        for skip_check in [false, true] {
            for (stored, requested) in [
                (AccountFetchPolicy::Auto, AccountFetchPolicy::RequireAccountInfo),
                (AccountFetchPolicy::RequireAccountInfo, AccountFetchPolicy::Auto),
                // Caches written without extensions are refetched rather than read as accounts
                // without one.
                (
                    AccountFetchPolicy::RequireAccountInfo,
                    AccountFetchPolicy::RequireAccountInfoWithExtension,
                ),
            ] {
                let temp = tempfile::tempdir().unwrap();
                let path = temp.path().join("cache.json");
                let meta = BlockchainDbMeta::new(BlockEnv::default(), "http://localhost".into())
                    .with_account_fetch_policy(stored);
                let db = BlockchainDb::new(meta.clone(), Some(path.clone()));
                let address = Address::with_last_byte(1);
                db.accounts()
                    .write()
                    .insert(address, AccountInfo { balance: U256::from(42), ..Default::default() });
                db.cache().flush();

                // Matching semantics preserve the actual balance, including nonzero values.
                let compatible = BlockchainDb::new_db(meta.clone(), Some(path.clone()), skip_check);
                assert_eq!(compatible.accounts().read()[&address].balance, U256::from(42));
                let incompatible = BlockchainDb::new_db(
                    meta.with_account_fetch_policy(requested),
                    Some(path),
                    skip_check,
                );
                assert!(incompatible.accounts().read().is_empty());
                assert_eq!(incompatible.meta().read().account_fetch_policy, requested);
            }
        }
    }

    #[test]
    fn legacy_account_cache_defaults_to_auto_policy() {
        let mut value = serde_json::to_value(BlockchainDbMeta::<BlockEnv>::default()).unwrap();
        value.as_object_mut().unwrap().remove("account_fetch_policy");
        let legacy = serde_json::from_value::<BlockchainDbMeta<BlockEnv>>(value).unwrap();
        assert_eq!(legacy.account_fetch_policy, AccountFetchPolicy::Auto);
        assert_ne!(
            legacy,
            legacy.clone().with_account_fetch_policy(AccountFetchPolicy::RequireAccountInfo)
        );
    }

    #[test]
    fn roundtrip_meta_block_env() {
        let meta = BlockchainDbMeta {
            chain: Some(Chain::mainnet()),
            block_env: BlockEnv { number: U256::from(1u64) },
            hosts: BTreeSet::from(["eth-mainnet.alchemyapi.io".to_string()]),
            fork_hash: Some(B256::with_last_byte(1)),
            source_id: Some(B256::with_last_byte(2)),
            account_fetch_policy: AccountFetchPolicy::RequireAccountInfo,
        };
        let json = serde_json::to_string(&meta).unwrap();
        let recovered: BlockchainDbMeta<BlockEnv> = serde_json::from_str(&json).unwrap();
        assert_eq!(meta, recovered);

        let mut value = serde_json::to_value(&meta).unwrap();
        value["block_env"] = serde_json::json!({});
        let recovered: BlockchainDbMeta<BlockEnv> = serde_json::from_value(value).unwrap();
        assert_eq!(recovered.block_env.number, U256::ZERO);
        assert_eq!(recovered.fork_hash, meta.fork_hash);
    }

    #[test]
    fn set_block_env_replaces_block_env() {
        let block_env = BlockEnv { number: U256::from(123) };
        let meta = BlockchainDbMeta::default().set_block_env(block_env.clone());
        assert_eq!(meta.block_env, block_env);
    }

    #[test]
    fn exact_fork_identity_invalidates_cache_metadata() {
        let meta = |fork_hash, source_id| {
            BlockchainDbMeta::<BlockEnv>::default().with_fork_identity(
                B256::with_last_byte(fork_hash),
                B256::with_last_byte(source_id),
            )
        };
        assert_ne!(meta(1, 2), meta(3, 2));
        assert_ne!(meta(1, 2), meta(1, 4));
    }

    #[test]
    fn can_return_cache_path_if_set() {
        let cache_db = |path| JsonBlockCacheDB::<BlockEnv>::new(Arc::default(), path);
        assert_eq!(cache_db(Some("/tmp/foo".into())).cache_path(), Some(Path::new("/tmp/foo")));
        assert_eq!(cache_db(None).cache_path(), None);
    }

    #[test]
    fn is_zstd_detection() {
        // zstd magic bytes
        assert!([0x28, 0xB5, 0x2F, 0xFD, 0x00].starts_with(&ZSTD_FRAME_MAGIC));
        // plain JSON
        assert!(!b"{\"meta\":{}}".starts_with(&ZSTD_FRAME_MAGIC));
        // too short
        assert!(![0x28, 0xB5].starts_with(&ZSTD_FRAME_MAGIC));
        // empty
        assert!(![].starts_with(&ZSTD_FRAME_MAGIC));
    }

    #[test]
    fn flush_and_load_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.json");

        let meta = BlockchainDbMeta::<BlockEnv>::default();
        let db = BlockchainDb::new(meta, Some(path.clone()));

        // Insert some data
        db.accounts().write().insert(
            Address::ZERO,
            AccountInfo { balance: U256::from(42u64), nonce: 1, ..Default::default() },
        );
        let extension = Bytes::from_static(&[0x01, 0xaa]);
        db.accounts().write().insert(
            Address::with_last_byte(1),
            AccountInfo { extension: extension.clone(), ..Default::default() },
        );
        // Accounts without an extension serialize as before.
        assert!(serde_json::to_value(AccountInfo::default()).unwrap().get("extension").is_none());
        db.block_hashes().write().insert(U256::from(1), B256::with_last_byte(1));

        db.cache().flush();
        assert!(path.exists());

        let raw = fs::read(&path).unwrap();
        #[cfg(feature = "zstd")]
        assert!(
            raw.starts_with(&ZSTD_FRAME_MAGIC),
            "should be zstd-compressed with the zstd feature"
        );
        #[cfg(not(feature = "zstd"))]
        assert!(!raw.starts_with(&ZSTD_FRAME_MAGIC), "should be plain JSON without zstd feature");

        // Reload
        let loaded = JsonBlockCacheDB::<BlockEnv>::load(&path).unwrap();
        assert_eq!(loaded.db().accounts.read().len(), 2);
        assert_eq!(loaded.db().accounts.read()[&Address::ZERO].balance, U256::from(42u64));
        assert!(loaded.db().accounts.read()[&Address::ZERO].extension.is_empty());
        assert_eq!(loaded.db().accounts.read()[&Address::with_last_byte(1)].extension, extension);
        assert_eq!(loaded.db().block_hashes.read().len(), 1);
    }

    #[test]
    fn failed_flush_keeps_previous_cache() {
        #[derive(Clone, Default)]
        struct FailingBlockEnv;

        impl Serialize for FailingBlockEnv {
            fn serialize<S: Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("interrupted"))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.json");

        let db = BlockchainDb::new(BlockchainDbMeta::<BlockEnv>::default(), Some(path.clone()));
        db.accounts().write().insert(Address::ZERO, AccountInfo::default());
        db.cache().flush();

        // Only an old file with the exact name pattern is a leftover of a killed flush.
        let old = SystemTime::now() - STALE_TEMP_FILE_AGE * 2;
        let stale = dir.path().join("cache.json.0123456789abcdef.tmp");
        let fresh = dir.path().join("cache.json.fedcba9876543210.tmp");
        let unrelated = dir.path().join("cache.json.tmp");
        fs::File::create(&stale).unwrap().set_modified(old).unwrap();
        fs::File::create(&fresh).unwrap();
        fs::File::create(&unrelated).unwrap().set_modified(old).unwrap();

        // This flush fails after it wrote the start of the JSON object.
        JsonBlockCacheDB::<FailingBlockEnv>::new(Arc::default(), Some(path.clone())).flush();

        let loaded = JsonBlockCacheDB::<BlockEnv>::load(&path).unwrap();
        assert_eq!(loaded.db().accounts.read().len(), 1);
        assert!(!stale.exists());
        assert!(fresh.exists());
        assert!(unrelated.exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3, "temporary file was not removed");
    }

    #[cfg(unix)]
    #[test]
    fn flush_overwrites_cache_in_read_only_dir() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.json");
        fs::write(&path, "old").unwrap();

        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o555)).unwrap();
        JsonBlockCacheDB::<BlockEnv>::new(Arc::default(), Some(path.clone())).flush();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();

        JsonBlockCacheDB::<BlockEnv>::load(&path).unwrap();
    }

    #[cfg(not(feature = "zstd"))]
    #[test]
    fn load_errors_on_zstd_data_without_feature() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.json.zst");

        fs::write(&path, [0x28, 0xB5, 0x2F, 0xFD, 0x00]).unwrap();

        let err = JsonBlockCacheDB::<BlockEnv>::load(&path).unwrap_err();
        assert!(err.to_string().contains("zstd-compressed but the `zstd` feature is not enabled"));
    }

    #[cfg(feature = "zstd")]
    #[test]
    fn zstd_flush_and_load_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.json.zst");

        let meta = BlockchainDbMeta::<BlockEnv>::default();
        let db = BlockchainDb::new(meta, Some(path.clone()));

        db.accounts().write().insert(
            Address::ZERO,
            AccountInfo { balance: U256::from(100u64), nonce: 5, ..Default::default() },
        );
        db.storage().write().insert(Address::ZERO, Default::default());

        db.cache().flush();
        assert!(path.exists());

        // Verify on-disk bytes have zstd magic
        let raw = fs::read(&path).unwrap();
        assert!(
            raw.starts_with(&ZSTD_FRAME_MAGIC),
            "should be zstd-compressed with the zstd feature"
        );

        // Reload and verify data integrity
        let loaded = JsonBlockCacheDB::<BlockEnv>::load(&path).unwrap();
        assert_eq!(loaded.db().accounts.read().len(), 1);
        assert_eq!(loaded.db().accounts.read()[&Address::ZERO].nonce, 5);
    }

    #[cfg(feature = "zstd")]
    #[test]
    fn zstd_can_load_plain_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.json");

        // Write plain JSON manually
        let meta = BlockchainDbMeta::<BlockEnv>::default();
        let data = JsonBlockCacheData::<BlockEnv> {
            meta: Arc::new(RwLock::new(meta)),
            data: Arc::new(MemDb::default()),
        };
        let json = serde_json::to_vec(&data).unwrap();
        fs::write(&path, &json).unwrap();

        // Should load fine even with zstd feature enabled
        let loaded = JsonBlockCacheDB::<BlockEnv>::load(&path).unwrap();
        assert_eq!(loaded.db().accounts.read().len(), 0);
    }

    #[test]
    fn persisted_revm_and_raw_code_roundtrip() {
        let address = Address::with_last_byte(1);
        let delegate = Address::with_last_byte(0x42);
        let delegation =
            Bytes::from_static(&hex!("ef01000000000000000000000000000000000000000042"));
        for (code, original) in [
            (
                serde_json::json!({"LegacyAnalyzed": {
                    "bytecode": "0x605b5b000000000000000000000000000000000000000000000000000000000000000000",
                    "original_len": 4,
                    "jump_table": {
                        "order": "bitvec::order::Lsb0",
                        "head": {"width": 8, "index": 0},
                        "bits": 4,
                        "data": [4]
                    }
                }}),
                Some(Bytes::from_static(&[0x60, 0x5b, 0x5b, 0x00])),
            ),
            (
                serde_json::json!({"Eip7702": {
                    "delegated_address": delegate,
                    "version": 0,
                    "raw": delegation
                }}),
                Some(delegation.clone()),
            ),
            (serde_json::json!(delegation), Some(delegation)),
            // Historical legacy code may have an incomplete EIP-7702 prefix.
            (serde_json::json!("0xef0100"), Some(Bytes::from_static(&[0xef, 0x01, 0x00]))),
            // Accounts whose code is known only by hash.
            (serde_json::Value::Null, None),
        ] {
            let hash = original.as_ref().map_or(B256::with_last_byte(0xfe), keccak256);
            let fork_hash = B256::with_last_byte(2);
            let source_id = B256::with_last_byte(3);
            let json = serde_json::to_vec(&serde_json::json!({
                "meta": {
                    "block_env": {"number": "0xa", "timestamp": 123},
                    "hosts": ["localhost"],
                    "fork_hash": fork_hash,
                    "source_id": source_id
                },
                "accounts": {address.to_string(): {
                    "balance": "0x2a", "nonce": 7, "code_hash": hash, "code": code
                }},
                "storage": {address.to_string(): {"0x5": "0x63"}},
                "block_hashes": {"0x9": B256::with_last_byte(4)},
                "block_hash_cache_version": 1
            }))
            .unwrap();
            #[cfg(not(feature = "zstd"))]
            let payloads = [json];
            #[cfg(feature = "zstd")]
            let payloads = [json.clone(), zstd::encode_all(json.as_slice(), 3).unwrap()];

            for payload in payloads {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("cache.json");
                fs::write(&path, payload).unwrap();
                let meta = BlockchainDbMeta::new(
                    serde_json::json!({"number": "0xa", "timestamp": 123}),
                    "http://localhost".into(),
                )
                .with_fork_identity(fork_hash, source_id);
                // Exercise the default metadata type as well as disk loading and flushing.
                for _ in 0..2 {
                    let loaded = JsonBlockCacheDB::<serde_json::Value>::load(&path).unwrap();
                    assert_eq!(*loaded.meta().read(), meta);
                    let db: BlockchainDb = BlockchainDb::new(meta.clone(), Some(path.clone()));
                    let accounts = db.accounts().read();
                    let account = &accounts[&address];
                    assert_eq!(account.balance, U256::from(42));
                    assert_eq!(account.nonce, 7);
                    assert_eq!(account.code_hash, hash);
                    assert_eq!(account.code, original);
                    assert!(account.extension.is_empty());
                    drop(accounts);
                    assert_eq!(db.storage().read()[&address][&U256::from(5)], U256::from(99));
                    assert_eq!(db.block_hashes().read()[&U256::from(9)], B256::with_last_byte(4));
                    db.cache().flush();
                }
                // Flushed caches store raw code.
                let written = JsonBlockCacheDB::<serde_json::Value>::load(&path).unwrap();
                let account =
                    serde_json::to_value(&written.db().accounts.read()[&address]).unwrap();
                assert_eq!(account["code"], serde_json::json!(original));
            }
        }
    }
}
