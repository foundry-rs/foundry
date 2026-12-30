use alloy_json_abi::{Error, Event, Function, JsonAbi};
use alloy_primitives::{
    B256, Selector, keccak256_uncached,
    map::{HashMap, HashSet},
};
use eyre::Result;
use foundry_common::{
    abi::{get_error, get_event, get_func},
    fs,
    selectors::{OpenChainClient, SelectorKind},
};
use foundry_config::Config;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io::BufWriter,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::RwLock;

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt, fchown};

/// Cache for function, event and error signatures. Used by [`SignaturesIdentifier`].
#[derive(Debug, Default, Deserialize)]
#[serde(try_from = "SignaturesDiskCache")]
pub struct SignaturesCache {
    signatures: HashMap<SelectorKind, Option<String>>,
}

/// Disk representation of the signatures cache.
///
/// `S` is the signature string type: owned when the cache is loaded, borrowed when it is saved.
#[derive(Serialize, Deserialize)]
struct SignaturesDiskCache<S = String> {
    functions: BTreeMap<Selector, S>,
    errors: BTreeMap<Selector, S>,
    events: BTreeMap<B256, S>,
}

impl From<SignaturesDiskCache> for SignaturesCache {
    fn from(value: SignaturesDiskCache) -> Self {
        let functions = value
            .functions
            .into_iter()
            .map(|(selector, signature)| (SelectorKind::Function(selector), signature));
        let errors = value
            .errors
            .into_iter()
            .map(|(selector, signature)| (SelectorKind::Error(selector), signature));
        let events = value
            .events
            .into_iter()
            .map(|(selector, signature)| (SelectorKind::Event(selector), signature));
        Self {
            signatures: functions
                .chain(errors)
                .chain(events)
                .map(|(sel, sig)| (sel, (!sig.is_empty()).then_some(sig)))
                .collect(),
        }
    }
}

impl<'a, S: From<&'a str>> From<&'a SignaturesCache> for SignaturesDiskCache<S> {
    fn from(value: &'a SignaturesCache) -> Self {
        let (functions, errors, events) = value.signatures.iter().fold(
            (BTreeMap::new(), BTreeMap::new(), BTreeMap::new()),
            |mut acc, (kind, signature)| {
                // Only persist resolved signatures. Unknown selectors (None) are kept
                // in-memory for session dedup but not written to disk, so they can be
                // re-queried in future sessions once the signature database is updated.
                if let Some(value) = signature.as_deref().map(S::from) {
                    match *kind {
                        SelectorKind::Function(selector) => _ = acc.0.insert(selector, value),
                        SelectorKind::Error(selector) => _ = acc.1.insert(selector, value),
                        SelectorKind::Event(selector) => _ = acc.2.insert(selector, value),
                    }
                }
                acc
            },
        );
        Self { functions, errors, events }
    }
}

impl Serialize for SignaturesCache {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        SignaturesDiskCache::<&str>::from(self).serialize(serializer)
    }
}

impl SignaturesCache {
    /// Loads the cache from a file.
    #[instrument(target = "evm::traces", name = "SignaturesCache::load")]
    pub fn load(path: &Path) -> Self {
        trace!(target: "evm::traces", ?path, "reading signature cache");
        fs::read_json_file(path)
            .inspect_err(
                |err| warn!(target: "evm::traces", ?path, ?err, "failed to read cache file"),
            )
            .unwrap_or_default()
    }

    /// Saves the cache to a file.
    #[instrument(target = "evm::traces", name = "SignaturesCache::save", skip(self))]
    pub fn save(&self, path: &Path) {
        if let Err(err) = self.save_atomic(path) {
            warn!(target: "evm::traces", ?path, %err, "failed to flush signature cache");
        } else {
            trace!(target: "evm::traces", "flushed signature cache")
        }
    }

    fn save_atomic(&self, path: &Path) -> Result<()> {
        // Follow an existing symlink instead of replacing it with the cache.
        let target = if path.is_symlink() {
            if !path.try_exists()? {
                // A dangling link has no previous cache to preserve.
                return Ok(fs::write_json_file(path, self)?);
            }
            fs::canonicalize_path(path)?
        } else {
            path.to_owned()
        };
        let parent = target.parent().ok_or_else(|| eyre::eyre!("missing cache directory"))?;
        fs::create_dir_all(parent)?;
        let existing = target.metadata().ok();
        if let Some(metadata) = &existing {
            eyre::ensure!(metadata.is_file(), "not a regular cache file");
            std::fs::OpenOptions::new().write(true).open(&target)?;
        }
        let mut builder = tempfile::Builder::new();
        builder.prefix(".signatures");
        #[cfg(unix)]
        if existing.is_none() {
            builder.permissions(std::fs::Permissions::from_mode(0o666));
        }
        let tmp = match builder.tempfile_in(parent) {
            Ok(tmp) => tmp,
            // A read-only directory cannot hold the temporary file, so write the cache in place.
            // Other errors, such as a full disk, would also fail the in-place write after it
            // truncated the cache.
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                return Ok(fs::write_json_file(&target, self)?);
            }
            Err(err) => return Err(err.into()),
        };
        // Keep the previous cache readable until the entire replacement has been flushed.
        let mut writer = BufWriter::new(tmp);
        serde_json::to_writer(&mut writer, self)?;
        let tmp = writer.into_inner()?;
        #[cfg(unix)]
        if let Some(metadata) = existing {
            let file = tmp.as_file();
            let current = file.metadata()?;
            let same_owner = (current.uid(), current.gid()) == (metadata.uid(), metadata.gid());
            let permissions = std::fs::Permissions::from_mode(metadata.mode() & 0o777);
            // A shared cache may be writable even if we cannot reproduce its ownership or mode.
            if (!same_owner && fchown(file, Some(metadata.uid()), Some(metadata.gid())).is_err())
                || file.set_permissions(permissions).is_err()
            {
                return Ok(fs::write_json_file(&target, self)?);
            }
        }
        // The cache cannot be replaced while another handle holds it open on Windows, so write
        // it in place.
        if tmp.persist(&target).is_err() {
            fs::write_json_file(&target, self)?;
        }
        Ok(())
    }

    /// Updates the cache from an ABI.
    pub fn extend_from_abi(&mut self, abi: &JsonAbi) {
        self.extend(Self::signatures_from_abi(abi));
    }

    /// Updates the cache from ABIs without overwriting previous entries from the same batch.
    fn extend_from_abis_without_collisions<'a>(
        &mut self,
        abis: impl IntoIterator<Item = &'a JsonAbi>,
    ) {
        let mut seeded: HashSet<SelectorKind> = HashSet::default();
        for abi in abis {
            for (selector, signature) in Self::signatures_from_abi(abi) {
                if seeded.insert(selector) {
                    self.insert(selector, signature);
                } else {
                    trace!(target: "evm::traces", ?selector, %signature, "skipping duplicate ABI signature");
                }
            }
        }
    }

    /// Returns the signatures of all functions, errors and events of an ABI.
    ///
    /// This does not use the global Keccak cache. Most signatures are only hashed once, and filling
    /// the cache with those of a whole project costs more than hashing them.
    pub fn signatures_from_abi(abi: &JsonAbi) -> impl Iterator<Item = (SelectorKind, String)> + '_ {
        let selector = |signature: &str| Selector::from_slice(&keccak256_uncached(signature)[..4]);
        abi.items().filter_map(move |item| match item {
            alloy_json_abi::AbiItem::Function(f) => {
                let signature = f.signature();
                Some((SelectorKind::Function(selector(&signature)), signature))
            }
            alloy_json_abi::AbiItem::Error(e) => {
                let signature = e.signature();
                Some((SelectorKind::Error(selector(&signature)), signature))
            }
            alloy_json_abi::AbiItem::Event(e) => {
                let selector = keccak256_uncached(e.signature());
                Some((SelectorKind::Event(selector), event_cache_signature(&e)))
            }
            _ => None,
        })
    }

    /// Inserts a single signature into the cache.
    pub fn insert(&mut self, key: SelectorKind, value: String) {
        self.signatures.insert(key, (!value.is_empty()).then_some(value));
    }

    /// Extends the cache with multiple signatures. The last signature of a selector wins.
    ///
    /// Returns `true` if this changed the signatures that [`Self::save`] writes.
    pub fn extend(&mut self, signatures: impl IntoIterator<Item = (SelectorKind, String)>) -> bool {
        // Collect them first, because a selector can have several signatures, such as an event
        // whose parameter names differ between contracts.
        let signatures = signatures.into_iter().collect::<HashMap<_, _>>();
        let mut changed = false;
        for (selector, signature) in signatures {
            let signature = (!signature.is_empty()).then_some(signature);
            let cached = self.signatures.entry(selector).or_default();
            if *cached != signature {
                *cached = signature;
                changed = true;
            }
        }
        changed
    }

    /// Gets a signature from the cache.
    pub fn get(&self, key: &SelectorKind) -> Option<Option<String>> {
        self.signatures.get(key).cloned()
    }

    /// Returns true if the cache contains a signature.
    pub fn contains_key(&self, key: &SelectorKind) -> bool {
        self.signatures.contains_key(key)
    }
}

/// Returns the event signature stored in the cache: like [`Event::full_signature`], with indexed
/// flags and parameter names, but with struct parameters written as plain tuples, because
/// [`Event::parse`] rejects named tuple components.
fn event_cache_signature(event: &Event) -> String {
    let mut sig = format!("event {}(", event.name);
    for (i, input) in event.inputs.iter().enumerate() {
        if i > 0 {
            sig.push_str(", ");
        }
        input.selector_type_raw(&mut sig);
        if input.indexed {
            sig.push_str(" indexed");
        }
        if !input.name.is_empty() {
            sig.push(' ');
            sig.push_str(&input.name);
        }
    }
    sig.push(')');
    if event.anonymous {
        sig.push_str(" anonymous");
    }
    sig
}

/// An identifier that tries to identify functions and events using signatures found at
/// `https://openchain.xyz` or a local cache.
#[derive(Clone, Debug)]
pub struct SignaturesIdentifier(Arc<SignaturesIdentifierInner>);

#[derive(Debug)]
struct SignaturesIdentifierInner {
    /// Cached selectors for functions, events and custom errors.
    cache: RwLock<SignaturesCache>,
    /// ABI events keyed by topic0 and indexed topic count.
    local_events: HashMap<(B256, usize), Vec<Event>>,
    /// Location where to save the signature cache.
    cache_path: Option<PathBuf>,
    /// The OpenChain client to fetch signatures from. `None` if disabled on construction.
    client: Option<OpenChainClient>,
}

impl SignaturesIdentifier {
    /// Creates a new `SignaturesIdentifier` with the default cache directory.
    pub fn new(offline: bool) -> Result<Self> {
        Self::new_with(Config::foundry_cache_dir().as_deref(), offline)
    }

    /// Creates a new `SignaturesIdentifier` from the global configuration.
    pub fn from_config(config: &Config) -> Result<Self> {
        Self::new(config.offline || config.tracing.external_identification_timeout == 0)
    }

    /// Creates an offline `SignaturesIdentifier` with the default cache directory and local ABIs.
    pub fn new_offline_with_abis<'a>(abis: impl IntoIterator<Item = &'a JsonAbi>) -> Result<Self> {
        Ok(Self::new_offline_with_abis_from_cache(Config::foundry_cache_dir().as_deref(), abis))
    }

    /// Creates a new `SignaturesIdentifier`.
    ///
    /// - `cache_dir` is the cache directory to store the signatures.
    /// - `offline` disables the OpenChain client.
    pub fn new_with(cache_dir: Option<&Path>, offline: bool) -> Result<Self> {
        let client = if offline { None } else { Some(OpenChainClient::new()?) };
        Ok(Self::from_cache(Self::load_cache(cache_dir), client))
    }

    fn new_offline_with_abis_from_cache<'a>(
        cache_dir: Option<&Path>,
        abis: impl IntoIterator<Item = &'a JsonAbi>,
    ) -> Self {
        let abis = abis.into_iter().collect::<Vec<_>>();
        let (mut cache, cache_path) = Self::load_cache(cache_dir);
        cache.extend_from_abis_without_collisions(abis.iter().copied());
        let local_events = Self::local_events_from_abis(abis);
        Self::from_cache_and_events((cache, cache_path), None, local_events)
    }

    fn load_cache(cache_dir: Option<&Path>) -> (SignaturesCache, Option<PathBuf>) {
        if let Some(cache_dir) = cache_dir {
            let path = cache_dir.join("signatures");
            let cache = SignaturesCache::load(&path);
            (cache, Some(path))
        } else {
            Default::default()
        }
    }

    fn from_cache(
        (cache, cache_path): (SignaturesCache, Option<PathBuf>),
        client: Option<OpenChainClient>,
    ) -> Self {
        Self::from_cache_and_events((cache, cache_path), client, Default::default())
    }

    fn from_cache_and_events(
        (cache, cache_path): (SignaturesCache, Option<PathBuf>),
        client: Option<OpenChainClient>,
        local_events: HashMap<(B256, usize), Vec<Event>>,
    ) -> Self {
        Self(Arc::new(SignaturesIdentifierInner {
            cache: RwLock::new(cache),
            local_events,
            cache_path,
            client,
        }))
    }

    fn local_events_from_abis<'a>(
        abis: impl IntoIterator<Item = &'a JsonAbi>,
    ) -> HashMap<(B256, usize), Vec<Event>> {
        let mut local_events: HashMap<(B256, usize), Vec<Event>> = HashMap::default();
        for abi in abis {
            for event in abi.events() {
                local_events
                    .entry((
                        event.selector(),
                        event.inputs.iter().filter(|input| input.indexed).count(),
                    ))
                    .or_default()
                    .push(event.clone());
            }
        }
        local_events
    }

    /// Saves the cache to the file system.
    pub fn save(&self) {
        self.0.save();
    }

    /// Identifies `Function`s.
    pub async fn identify_functions(
        &self,
        identifiers: impl IntoIterator<Item = Selector>,
    ) -> Vec<Option<Function>> {
        self.identify_map(identifiers.into_iter().map(SelectorKind::Function), get_func).await
    }

    /// Identifies a `Function`.
    pub async fn identify_function(&self, identifier: Selector) -> Option<Function> {
        self.identify_functions([identifier]).await.pop().unwrap()
    }

    /// Identifies `Event`s.
    pub async fn identify_events(
        &self,
        identifiers: impl IntoIterator<Item = B256>,
    ) -> Vec<Option<Event>> {
        self.identify_map(identifiers.into_iter().map(SelectorKind::Event), get_event).await
    }

    /// Identifies an `Event`.
    pub async fn identify_event(&self, identifier: B256) -> Option<Event> {
        self.identify_events([identifier]).await.pop().unwrap()
    }

    /// Identifies an `Event`, preferring local ABI events with the matching indexed topic count.
    pub async fn identify_event_with_indexed_count(
        &self,
        identifier: B256,
        indexed_count: usize,
    ) -> Option<Event> {
        if let Some(events) = self.0.local_events.get(&(identifier, indexed_count))
            && let Some(event) = events.first()
        {
            return Some(event.clone());
        }
        self.identify_event(identifier).await
    }

    /// Identifies `Error`s.
    pub async fn identify_errors(
        &self,
        identifiers: impl IntoIterator<Item = Selector>,
    ) -> Vec<Option<Error>> {
        self.identify_map(identifiers.into_iter().map(SelectorKind::Error), get_error).await
    }

    /// Identifies an `Error`.
    pub async fn identify_error(&self, identifier: Selector) -> Option<Error> {
        self.identify_errors([identifier]).await.pop().unwrap()
    }

    /// Identifies a list of selectors.
    pub async fn identify(&self, selectors: &[SelectorKind]) -> Vec<Option<String>> {
        if selectors.is_empty() {
            return vec![];
        }
        trace!(target: "evm::traces", ?selectors, "identifying selectors");

        let mut cache_r = self.0.cache.read().await;
        if let Some(client) = &self.0.client
            && selectors.iter().any(|selector| !cache_r.contains_key(selector))
        {
            drop(cache_r);
            let mut cache_w = self.0.cache.write().await;
            let query = selectors
                .iter()
                .copied()
                .filter(|selector| !cache_w.contains_key(selector))
                .collect::<Vec<_>>();
            if !query.is_empty()
                && let Ok(res) = client.decode_selectors(&query).await
            {
                for (selector, signatures) in std::iter::zip(query, res) {
                    cache_w.signatures.insert(selector, signatures.into_iter().next());
                }
            }
            drop(cache_w);
            cache_r = self.0.cache.read().await;
        }
        selectors.iter().map(|selector| cache_r.get(selector).unwrap_or_default()).collect()
    }

    async fn identify_map<T>(
        &self,
        selectors: impl IntoIterator<Item = SelectorKind>,
        get_type: impl Fn(&str) -> Result<T>,
    ) -> Vec<Option<T>> {
        let results = self.identify(&Vec::from_iter(selectors)).await;
        results.into_iter().map(|r| r.and_then(|r| get_type(&r).ok())).collect()
    }
}

impl SignaturesIdentifierInner {
    fn save(&self) {
        // We only identify new signatures if the client is enabled.
        if let Some(path) = &self.cache_path
            && self.client.is_some()
        {
            self.cache
                .try_read()
                .expect("SignaturesIdentifier cache is locked while attempting to save")
                .save(path);
        }
    }
}

impl Drop for SignaturesIdentifierInner {
    fn drop(&mut self) {
        self.save();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_external_identification_timeout_disables_client() {
        let mut config = Config::default();
        config.tracing.external_identification_timeout = 0;

        let identifier = SignaturesIdentifier::from_config(&config).unwrap();

        assert!(identifier.0.client.is_none());
    }

    #[test]
    fn saving_preserves_in_flight_signature_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("signatures");
        let mut cache = SignaturesCache::default();
        cache.save(&path);
        // An open handle makes the second save write in place on Windows.
        let reader = std::fs::File::open(&path).unwrap();

        let selector = SelectorKind::Function(Selector::ZERO);
        cache.insert(selector, "foo()".into());
        cache.save(&path);

        assert!(SignaturesCache::load(&path).contains_key(&selector));
        if cfg!(unix) {
            let previous: SignaturesCache = serde_json::from_reader(reader).unwrap();
            assert!(!previous.contains_key(&selector));
        }
    }

    #[cfg(unix)]
    #[test]
    fn saving_preserves_signature_cache_ownership() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("signatures");
        let file = std::fs::File::create(&path).unwrap();
        // Keep group write access for containers that can change owners but cannot bypass modes.
        file.set_permissions(std::fs::Permissions::from_mode(0o660)).unwrap();
        // Exercise replacement of another user's cache when running as root.
        if file.metadata().unwrap().uid() == 0 {
            // A restricted container may lack permission to change owners.
            let _ = fchown(&file, Some(1000), None);
        }
        let before = file.metadata().unwrap();
        SignaturesCache::default().save_atomic(&path).unwrap();
        let after = path.metadata().unwrap();
        assert_eq!(after.mode(), before.mode());
        assert_eq!((after.uid(), after.gid()), (before.uid(), before.gid()));
    }

    #[cfg(unix)]
    #[test]
    fn saving_overwrites_signature_cache_in_read_only_dir() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("signatures");
        SignaturesCache::default().save(&path);
        let selector = SelectorKind::Function(Selector::ZERO);
        let mut cache = SignaturesCache::default();
        cache.insert(selector, "foo()".into());

        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        cache.save(&path);
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();

        assert!(SignaturesCache::load(&path).contains_key(&selector));
    }

    #[test]
    fn unknown_signatures_not_persisted_to_disk() {
        let known_selector = SelectorKind::Function(Selector::from([0xaa, 0xbb, 0xcc, 0xdd]));
        let unknown_selector = SelectorKind::Error(Selector::from([0x11, 0x22, 0x33, 0x44]));

        let mut cache = SignaturesCache::default();
        cache.signatures.insert(known_selector, Some("transfer(address,uint256)".into()));
        cache.signatures.insert(unknown_selector, None);

        // Verify both are in memory.
        assert!(cache.contains_key(&known_selector));
        assert!(cache.contains_key(&unknown_selector));

        // Round-trip through the disk format.
        let disk: SignaturesDiskCache = (&cache).into();
        let reloaded = SignaturesCache::from(disk);

        // Known signature survives the round-trip.
        assert_eq!(reloaded.get(&known_selector), Some(Some("transfer(address,uint256)".into())));
        // Unknown signature is gone — it will be re-queried next session.
        assert_eq!(reloaded.get(&unknown_selector), None);
        assert!(!reloaded.contains_key(&unknown_selector));
    }

    #[test]
    fn extending_reports_changes_to_the_final_signatures() {
        let selector = SelectorKind::Function(Selector::from([0xaa, 0xbb, 0xcc, 0xdd]));
        let extend = |cache: &mut SignaturesCache, signatures: &[&str]| {
            cache.extend(signatures.iter().map(|signature| (selector, signature.to_string())))
        };

        let mut cache = SignaturesCache::default();
        assert!(extend(&mut cache, &["first()", "second()"]));
        assert_eq!(cache.get(&selector), Some(Some("second()".into())));
        assert!(!extend(&mut cache, &["first()", "second()"]));
        assert!(!extend(&mut cache, &[]));

        assert!(extend(&mut cache, &["second()", "first()"]));
        assert_eq!(cache.get(&selector), Some(Some("first()".into())));
        assert!(extend(&mut cache, &[""]));
        assert_eq!(cache.get(&selector), Some(None));
    }

    #[tokio::test]
    async fn abi_seeded_signatures_are_not_persisted_to_disk() {
        let temp = tempfile::tempdir().unwrap();
        let event = Event::parse("event CodexEphemeral(uint256 indexed value)").unwrap();
        let mut abi = JsonAbi::new();
        abi.events.insert(event.name.clone(), vec![event.clone()]);

        {
            let identifier =
                SignaturesIdentifier::new_offline_with_abis_from_cache(Some(temp.path()), [&abi]);
            let decoded = identifier.identify_event(event.selector()).await;
            assert_eq!(decoded.as_ref().map(Event::full_signature), Some(event.full_signature()));
            identifier.save();
        }

        let reloaded = SignaturesCache::load(&temp.path().join("signatures"));
        assert!(!reloaded.contains_key(&SelectorKind::Event(event.selector())));
    }

    #[test]
    fn abi_seeded_collisions_keep_first_signature() {
        let first = Event::parse("event CodexCollision(uint256 indexed value)").unwrap();
        let second = Event::parse("event CodexCollision(uint256 value)").unwrap();

        let mut first_abi = JsonAbi::new();
        first_abi.events.insert(first.name.clone(), vec![first.clone()]);
        let mut second_abi = JsonAbi::new();
        second_abi.events.insert(second.name.clone(), vec![second]);

        let mut cache = SignaturesCache::default();
        cache.extend_from_abis_without_collisions([&first_abi, &second_abi]);

        assert_eq!(
            cache.get(&SelectorKind::Event(first.selector())),
            Some(Some(first.full_signature()))
        );
    }

    #[tokio::test]
    async fn abi_seeded_events_prefer_matching_indexed_count() {
        let one_topic =
            Event::parse("event CodexIndexedCount(uint256 indexed marker, uint256 value)").unwrap();
        let two_topics =
            Event::parse("event CodexIndexedCount(uint256 indexed marker, uint256 indexed value)")
                .unwrap();

        let mut one_topic_abi = JsonAbi::new();
        one_topic_abi.events.insert(one_topic.name.clone(), vec![one_topic.clone()]);
        let mut two_topics_abi = JsonAbi::new();
        two_topics_abi.events.insert(two_topics.name.clone(), vec![two_topics.clone()]);

        let identifier = SignaturesIdentifier::new_offline_with_abis_from_cache(
            None,
            [&two_topics_abi, &one_topic_abi],
        );

        let decoded_one_topic =
            identifier.identify_event_with_indexed_count(one_topic.selector(), 1).await.unwrap();
        let decoded_two_topics =
            identifier.identify_event_with_indexed_count(two_topics.selector(), 2).await.unwrap();

        assert_eq!(decoded_one_topic.full_signature(), one_topic.full_signature());
        assert_eq!(decoded_two_topics.full_signature(), two_topics.full_signature());
    }

    #[tokio::test]
    async fn abi_seeded_events_with_struct_params_are_identified() {
        let event: Event = serde_json::from_str(
            r#"{"type":"event","name":"Placed","anonymous":false,"inputs":[
                {"name":"by","type":"address","indexed":true},
                {"name":"order","type":"tuple","indexed":false,"components":[
                    {"name":"who","type":"address"},{"name":"amount","type":"uint256"}]},
                {"name":"orders","type":"tuple[]","indexed":false,"components":[
                    {"name":"who","type":"address"},{"name":"amount","type":"uint256"}]}]}"#,
        )
        .unwrap();
        let mut abi = JsonAbi::new();
        abi.events.insert(event.name.clone(), vec![event.clone()]);

        let mut cache = SignaturesCache::default();
        cache.extend_from_abi(&abi);
        assert_eq!(
            cache.get(&SelectorKind::Event(event.selector())),
            Some(Some(
                "event Placed(address indexed by, (address,uint256) order, (address,uint256)[] orders)"
                    .into()
            ))
        );

        let identifier = SignaturesIdentifier::from_cache((cache, None), None);
        let decoded = identifier.identify_event(event.selector()).await.unwrap();
        assert_eq!(decoded.selector(), event.selector());
        assert_eq!(decoded.inputs.iter().filter(|i| i.indexed).count(), 1);
    }
}
