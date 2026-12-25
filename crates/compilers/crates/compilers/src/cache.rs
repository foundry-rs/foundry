//! Support for compiling contracts.

use crate::{
    ArtifactFile, ArtifactOutput, Artifacts, ArtifactsMap, Graph, OutputContext, Project,
    ProjectPaths, ProjectPathsConfig, SourceCompilationKind, SourceParser,
    compilers::{Compiler, CompilerSettings, Language},
    output::{AggregatedCompilerOutput, Builds},
    project::{
        NativeDependencyContexts, NativeDependencyState, NativeDependencyUpdates, Preprocessor,
        collapse_native_dependency_contexts,
    },
    resolver::GraphEdges,
};
use foundry_compilers_artifacts::{
    Remapping, Settings,
    sources::{Source, Sources},
};
use foundry_compilers_core::{
    error::{Result, SolcError},
    utils::{self, strip_prefix},
};
use rayon::prelude::*;
use semver::Version;
use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};
use std::{
    collections::{BTreeSet, HashMap, HashSet, btree_map::BTreeMap, hash_map},
    fs, mem,
    path::{Path, PathBuf},
    time::{Duration, UNIX_EPOCH},
};

pub(crate) mod abi;

mod iface;
use iface::{interface_repr_hash, interface_repr_hash_compiler};

/// ethers-rs format version
///
/// `ethers-solc` uses a different format version id, but the actual format is consistent with
/// hardhat This allows ethers-solc to detect if the cache file was written by hardhat or
/// `ethers-solc`
const ETHERS_FORMAT_VERSION: &str = "ethers-rs-sol-cache-4";

/// The file name of the default cache file
pub const SOLIDITY_FILES_CACHE_FILENAME: &str = "solidity-files-cache.json";

/// A multi version cache file
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompilerCache<S = Settings> {
    #[serde(rename = "_format")]
    pub format: String,
    /// contains all directories used for the project
    pub paths: ProjectPaths,
    pub files: BTreeMap<PathBuf, CacheEntry>,
    pub builds: BTreeSet<String>,
    pub profiles: BTreeMap<String, S>,
    pub preprocessed: bool,
    /// Version of the preprocessor policy used to produce this cache.
    #[serde(default)]
    pub preprocessor_version: u64,
    /// Source units observed by the preprocessor across compiler requests.
    #[serde(default)]
    pub preprocessor_source_units: BTreeSet<PathBuf>,
    /// Ordered remappings used to resolve the cached import graph.
    #[serde(default)]
    pub remappings: Vec<Remapping>,
    pub mocks: HashSet<PathBuf>,
    /// Native bytecode dependencies keyed by source, compiler version, and profile.
    #[serde(default)]
    pub native_dependencies: NativeDependencyContexts,
}

impl<S> CompilerCache<S> {
    /// Creates a new empty cache.
    pub fn new(format: String, paths: ProjectPaths, preprocessed: bool) -> Self {
        Self {
            format,
            paths,
            files: Default::default(),
            builds: Default::default(),
            profiles: Default::default(),
            preprocessed,
            preprocessor_version: 0,
            preprocessor_source_units: Default::default(),
            remappings: Default::default(),
            mocks: Default::default(),
            native_dependencies: Default::default(),
        }
    }
}

impl<S: CompilerSettings> CompilerCache<S> {
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Removes entry for the given file
    pub fn remove(&mut self, file: &Path) -> Option<CacheEntry> {
        self.files.remove(file)
    }

    fn reverse_imports(&self, root: &Path) -> HashMap<PathBuf, Vec<PathBuf>> {
        let mut importers = HashMap::<PathBuf, Vec<PathBuf>>::new();
        for (importer, entry) in &self.files {
            for import in &entry.imports {
                let import = if import.is_absolute() { import.clone() } else { root.join(import) };
                importers.entry(import).or_default().push(importer.clone());
            }
        }
        importers
    }

    fn import_closure(
        source: &Path,
        importers: &HashMap<PathBuf, Vec<PathBuf>>,
    ) -> HashSet<PathBuf> {
        let mut closure = HashSet::from([source.to_path_buf()]);
        let mut pending = vec![source.to_path_buf()];
        while let Some(import) = pending.pop() {
            for importer in importers.get(&import).into_iter().flatten() {
                if closure.insert(importer.clone()) {
                    pending.push(importer.clone());
                }
            }
        }
        closure
    }

    fn has_surviving_importer_artifact(
        &self,
        source: &Path,
        version: &Version,
        profile: &str,
        importers: &HashMap<PathBuf, Vec<PathBuf>>,
    ) -> bool {
        Self::import_closure(source, importers).into_iter().any(|file| {
            file != source
                && self.files.get(&file).is_some_and(|entry| entry.contains(version, profile))
        })
    }

    /// Removes dependency contexts that cannot describe any surviving cached artifact.
    fn prune_native_dependency_contexts(&mut self, root: &Path) {
        if self.native_dependencies.is_empty() {
            return;
        }
        let importers = self.reverse_imports(root);

        let files = &self.files;
        self.native_dependencies.retain(|source, versions| {
            let closure = Self::import_closure(source, &importers);

            versions.retain(|version, profiles| {
                profiles.retain(|profile, _| {
                    closure.iter().any(|file| {
                        files.get(file).is_some_and(|entry| entry.contains(version, profile))
                    })
                });
                !profiles.is_empty()
            });
            !versions.is_empty()
        });
    }

    /// Finds context-sensitive sources and every cached consumer of their artifacts.
    fn source_context_dirty_sources(
        &self,
        root: &Path,
        is_sensitive: impl Fn(&Path) -> bool,
    ) -> HashSet<PathBuf> {
        let mut dirty = self
            .files
            .keys()
            .filter(|source| is_sensitive(source))
            .cloned()
            .collect::<HashSet<_>>();
        if !dirty.is_empty() && dirty.len() == self.files.len() {
            return dirty;
        }

        let mut importers = self.reverse_imports(root);
        let mut conservative = Vec::new();
        for (source, state) in collapse_native_dependency_contexts(&self.native_dependencies) {
            if is_sensitive(&source) {
                dirty.insert(source.clone());
            }
            match state {
                NativeDependencyState::Known(dependencies) => {
                    for dependency in dependencies {
                        importers.entry(dependency).or_default().push(source.clone());
                    }
                }
                NativeDependencyState::Conservative => conservative.push(source),
            }
        }
        // An optimized dependency's own artifact may be absent while cached consumers survive.
        dirty.extend(importers.keys().filter(|source| is_sensitive(source)).cloned());
        if dirty.is_empty() {
            return dirty;
        }
        dirty.extend(conservative);
        let mut pending = dirty.iter().cloned().collect::<Vec<_>>();
        while let Some(source) = pending.pop() {
            for importer in importers.get(&source).into_iter().flatten() {
                if dirty.insert(importer.clone()) {
                    pending.push(importer.clone());
                }
            }
        }
        dirty
    }

    /// How many entries the cache contains where each entry represents a source file
    pub fn len(&self) -> usize {
        self.files.len()
    }

    /// How many `Artifacts` this cache references, where a source file can have multiple artifacts
    pub fn artifacts_len(&self) -> usize {
        self.entries().map(|entry| entry.artifacts().count()).sum()
    }

    /// Returns an iterator over all `CacheEntry` this cache contains
    pub fn entries(&self) -> impl Iterator<Item = &CacheEntry> {
        self.files.values()
    }

    /// Returns the corresponding `CacheEntry` for the file if it exists
    pub fn entry(&self, file: &Path) -> Option<&CacheEntry> {
        self.files.get(file)
    }

    /// Returns the corresponding `CacheEntry` for the file if it exists
    pub fn entry_mut(&mut self, file: &Path) -> Option<&mut CacheEntry> {
        self.files.get_mut(file)
    }

    /// Reads the cache json file from the given path
    ///
    /// See also [`Self::read_joined()`]
    ///
    /// # Errors
    ///
    /// If the cache file does not exist
    ///
    /// # Examples
    /// ```no_run
    /// use foundry_compilers::{Project, cache::CompilerCache, solc::SolcSettings};
    ///
    /// let project = Project::builder().build(Default::default())?;
    /// let mut cache = CompilerCache::<SolcSettings>::read(project.cache_path())?;
    /// cache.join_artifacts_files(project.artifacts_path());
    /// # Ok::<_, Box<dyn std::error::Error>>(())
    /// ```
    #[instrument(name = "CompilerCache::read", err)]
    pub fn read(path: &Path) -> Result<Self> {
        let cache: Self = utils::read_json_file(path)?;
        trace!(cache.format, cache.files = cache.files.len(), "read cache");
        Ok(cache)
    }

    /// Reads the cache json file from the given path and returns the cache with paths adjoined to
    /// the `ProjectPathsConfig`.
    ///
    /// This expects the `artifact` files to be relative to the artifacts dir of the `paths` and the
    /// `CacheEntry` paths to be relative to the root dir of the `paths`
    ///
    ///
    ///
    /// # Examples
    /// ```no_run
    /// use foundry_compilers::{Project, cache::CompilerCache, solc::SolcSettings};
    ///
    /// let project = Project::builder().build(Default::default())?;
    /// let cache: CompilerCache<SolcSettings> = CompilerCache::read_joined(&project.paths)?;
    /// # Ok::<_, Box<dyn std::error::Error>>(())
    /// ```
    pub fn read_joined<L>(paths: &ProjectPathsConfig<L>) -> Result<Self> {
        let mut cache = Self::read(&paths.cache)?;
        cache.join_entries(&paths.root).join_artifacts_files(&paths.artifacts);
        Ok(cache)
    }

    /// Write the cache as json file to the given path
    #[instrument(name = "CompilerCache::write", skip_all)]
    pub fn write(&self, path: &Path) -> Result<()> {
        trace!("writing cache with {} entries to json file: \"{}\"", self.len(), path.display());
        utils::create_parent_dir_all(path)?;
        utils::write_json_file(self, path, 128 * 1024)?;
        trace!("cache file located: \"{}\"", path.display());
        Ok(())
    }

    /// Removes build infos which don't have any artifacts or coverage maps linked to them.
    #[instrument(skip_all)]
    pub fn remove_outdated_builds(&mut self) {
        self.remove_outdated_builds_at(&self.paths.build_infos.clone());
    }

    fn remove_outdated_builds_at(&mut self, build_infos: &Path) {
        let outdated =
            self.builds.iter().filter(|id| !self.references_build(id)).cloned().collect::<Vec<_>>();
        for build_id in outdated {
            self.builds.remove(&build_id);
            let path = build_infos.join(build_id).with_extension("json");
            let _ = std::fs::remove_file(path);
        }
    }

    /// Returns whether an artifact or coverage map of any entry links to the build info.
    fn references_build(&self, build_id: &str) -> bool {
        self.entries().any(|e| {
            e.coverage_builds.values().any(|id| id == build_id)
                || e.artifacts().any(|a| a.build_id == build_id)
        })
    }

    /// Sets the `CacheEntry`'s file paths to `root` adjoined to `self.file`.
    #[instrument(skip_all)]
    pub fn join_entries(&mut self, root: &Path) -> &mut Self {
        self.files = mem::take(&mut self.files)
            .into_iter()
            .map(|(path, entry)| (root.join(path), entry))
            .collect();
        self.native_dependencies = mem::take(&mut self.native_dependencies)
            .into_iter()
            .map(|(file, mut versions)| {
                for state in versions.values_mut().flat_map(BTreeMap::values_mut) {
                    if let NativeDependencyState::Known(dependencies) = state {
                        *dependencies = mem::take(dependencies)
                            .into_iter()
                            .map(|path| root.join(path))
                            .collect();
                    }
                }
                (root.join(file), versions)
            })
            .collect();
        self
    }

    /// Removes `base` from all `CacheEntry` paths
    #[instrument(skip_all)]
    pub fn strip_entries_prefix(&mut self, base: &Path) -> &mut Self {
        self.files = mem::take(&mut self.files)
            .into_iter()
            .map(|(path, entry)| (path.strip_prefix(base).map(Into::into).unwrap_or(path), entry))
            .collect();
        self.native_dependencies = mem::take(&mut self.native_dependencies)
            .into_iter()
            .map(|(file, mut versions)| {
                for state in versions.values_mut().flat_map(BTreeMap::values_mut) {
                    if let NativeDependencyState::Known(dependencies) = state {
                        *dependencies = mem::take(dependencies)
                            .into_iter()
                            .map(|path| path.strip_prefix(base).map(Into::into).unwrap_or(path))
                            .collect();
                    }
                }
                (file.strip_prefix(base).map(Into::into).unwrap_or(file), versions)
            })
            .collect();
        self
    }

    /// Sets the artifact files location to `base` adjoined to the `CacheEntries` artifacts.
    #[instrument(skip_all)]
    pub fn join_artifacts_files(&mut self, base: &Path) -> &mut Self {
        self.files.values_mut().for_each(|entry| entry.join_artifacts_files(base));
        self
    }

    /// Removes `base` from all artifact file paths
    #[instrument(skip_all)]
    pub fn strip_artifact_files_prefixes(&mut self, base: &Path) -> &mut Self {
        self.files.values_mut().for_each(|entry| entry.strip_artifact_files_prefixes(base));
        self
    }

    /// Removes all `CacheEntry` which source files don't exist on disk
    ///
    /// **NOTE:** this assumes the `files` are absolute
    #[instrument(skip_all)]
    pub fn remove_missing_files(&mut self) {
        trace!("remove non existing files from cache");
        self.files.retain(|file, _| {
            let exists = file.exists();
            if !exists {
                trace!("remove {} from cache", file.display());
            }
            exists
        });
        self.native_dependencies.retain(|file, _| file.exists());
    }

    /// Checks if all artifact files exist
    pub fn all_artifacts_exist(&self) -> bool {
        self.files.values().all(|entry| entry.all_artifacts_exist())
    }

    /// Strips the given prefix from all `file` paths that identify a `CacheEntry` to make them
    /// relative to the given `base` argument
    ///
    /// In other words this sets the keys (the file path of a solidity file) relative to the `base`
    /// argument, so that the key `/Users/me/project/src/Greeter.sol` will be changed to
    /// `src/Greeter.sol` if `base` is `/Users/me/project`
    ///
    /// # Examples
    /// ```no_run
    /// use foundry_compilers::{
    ///     Project, artifacts::contract::CompactContract, cache::CompilerCache, solc::SolcSettings,
    /// };
    ///
    /// let project = Project::builder().build(Default::default())?;
    /// let cache: CompilerCache<SolcSettings> =
    ///     CompilerCache::read(project.cache_path())?.with_stripped_file_prefixes(project.root());
    /// let artifact: CompactContract = cache.read_artifact("src/Greeter.sol".as_ref(), "Greeter")?;
    /// # Ok::<_, Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// **Note:** this only affects the source files, see [`Self::strip_artifact_files_prefixes()`]
    pub fn with_stripped_file_prefixes(mut self, base: &Path) -> Self {
        self.files = self
            .files
            .into_iter()
            .map(|(f, e)| (utils::source_name(&f, base).to_path_buf(), e))
            .collect();
        self
    }

    /// Returns the path to the artifact of the given `(file, contract)` pair
    ///
    /// # Examples
    /// ```no_run
    /// use foundry_compilers::{Project, cache::CompilerCache, solc::SolcSettings};
    ///
    /// let project = Project::builder().build(Default::default())?;
    /// let cache: CompilerCache<SolcSettings> = CompilerCache::read_joined(&project.paths)?;
    /// cache.find_artifact_path("/Users/git/myproject/src/Greeter.sol".as_ref(), "Greeter");
    /// # Ok::<_, Box<dyn std::error::Error>>(())
    /// ```
    pub fn find_artifact_path(&self, contract_file: &Path, contract_name: &str) -> Option<&Path> {
        let entry = self.entry(contract_file)?;
        entry.find_artifact_path(contract_name)
    }

    /// Finds the path to the artifact of the given `(file, contract)` pair (see
    /// [`Self::find_artifact_path()`]) and deserializes the artifact file as JSON.
    /// Checks the content hash when present. Legacy files can be read directly, but are
    /// excluded from [`Self::read_artifacts`] and must be rebuilt before reuse.
    ///
    /// # Examples
    /// ```no_run
    /// use foundry_compilers::{
    ///     Project, artifacts::contract::CompactContract, cache::CompilerCache, solc::SolcSettings,
    /// };
    ///
    /// let project = Project::builder().build(Default::default())?;
    /// let cache = CompilerCache::<SolcSettings>::read_joined(&project.paths)?;
    /// let artifact: CompactContract =
    ///     cache.read_artifact("/Users/git/myproject/src/Greeter.sol".as_ref(), "Greeter")?;
    /// # Ok::<_, Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// **NOTE**: unless the cache's `files` keys were modified `contract_file` is expected to be
    /// absolute.
    #[instrument(skip_all)]
    pub fn read_artifact<Artifact: DeserializeOwned>(
        &self,
        contract_file: &Path,
        contract_name: &str,
    ) -> Result<Artifact> {
        let missing =
            || SolcError::ArtifactNotFound(contract_file.to_owned(), contract_name.to_owned());
        let artifact = self
            .entry(contract_file)
            .and_then(|entry| entry.first_artifact(contract_name))
            .ok_or_else(missing)?;
        if artifact.content_hash.is_none() {
            return utils::read_json_file(&artifact.path);
        }
        artifact.read_verified(|json| serde_json::from_str(json))?.ok_or_else(missing)
    }

    /// Reads cached artifacts whose content hashes match the files on disk.
    /// Omits source files with no verified artifacts.
    ///
    /// # Examples
    /// ```no_run
    /// use foundry_compilers::{
    ///     Project, artifacts::contract::CompactContractBytecode, cache::CompilerCache,
    ///     solc::SolcSettings,
    /// };
    ///
    /// let project = Project::builder().build(Default::default())?;
    /// let cache: CompilerCache<SolcSettings> = CompilerCache::read_joined(&project.paths)?;
    /// let artifacts = cache.read_artifacts::<CompactContractBytecode>()?;
    /// # Ok::<_, Box<dyn std::error::Error>>(())
    /// ```
    #[instrument(skip_all)]
    pub fn read_artifacts<Artifact: DeserializeOwned + Send + Sync>(
        &self,
    ) -> Result<Artifacts<Artifact>> {
        self.read_artifacts_filtered(|_| true, |json| serde_json::from_str(json))
    }

    /// Reads the cached artifacts of all source files that match `filter`, using `parse` to
    /// deserialize them.
    fn read_artifacts_filtered<Artifact: Send>(
        &self,
        filter: impl Fn(&Path) -> bool,
        parse: impl Fn(&str) -> serde_json::Result<Artifact> + Sync,
    ) -> Result<Artifacts<Artifact>> {
        let mut cached_artifacts = Vec::new();
        for (file, entry) in self.files.iter().filter(|(file, _)| filter(file)) {
            for (name, versions) in &entry.artifacts {
                for (version, profiles) in versions {
                    for (profile, artifact) in profiles {
                        cached_artifacts.push((file, name, version, profile, artifact));
                    }
                }
            }
        }

        let files = cached_artifacts
            .into_par_iter()
            // Large artifacts are often next to each other. Do not leave a series of them to one
            // thread.
            .with_max_len(1)
            .map(|(file, name, version, profile, cached_artifact)| {
                // One stale artifact must not evict unrelated files or profiles.
                let Some(artifact) = cached_artifact.read_verified(&parse)? else {
                    return Ok(None);
                };
                let artifact = ArtifactFile {
                    artifact,
                    file: cached_artifact.path.clone(),
                    version: version.clone(),
                    build_id: cached_artifact.build_id.clone(),
                    profile: profile.clone(),
                };
                Ok(Some((file, name, artifact)))
            })
            .collect::<Result<Vec<_>>>()?;

        let mut artifacts = ArtifactsMap::new();
        for (file, name, artifact) in files.into_iter().flatten() {
            artifacts
                .entry(file.clone())
                .or_default()
                .entry(name.clone())
                .or_default()
                .push(artifact);
        }
        Ok(Artifacts(artifacts))
    }

    /// Reads all cached [BuildContext]s from disk. [BuildContext] is inlined into [RawBuildInfo]
    /// objects, so we are basically just partially deserializing build infos here.
    ///
    /// [BuildContext]: crate::buildinfo::BuildContext
    /// [RawBuildInfo]: crate::buildinfo::RawBuildInfo
    #[instrument(skip_all)]
    pub fn read_builds<L: Language>(&self, build_info_dir: &Path) -> Result<Builds<L>> {
        self.builds
            .par_iter()
            .map(|build_id| {
                utils::read_json_file(&build_info_dir.join(build_id).with_extension("json"))
                    .map(|b| (build_id.clone(), b))
            })
            .collect::<Result<_>>()
            .map(|b| Builds(b))
    }
}

#[cfg(feature = "async")]
impl<S: CompilerSettings> CompilerCache<S> {
    pub async fn async_read(path: &Path) -> Result<Self> {
        let path = path.to_owned();
        Self::asyncify(move || Self::read(&path)).await
    }

    pub async fn async_write(&self, path: &Path) -> Result<()> {
        let content = serde_json::to_vec(self)?;
        tokio::fs::write(path, content).await.map_err(|err| SolcError::io(err, path))
    }

    async fn asyncify<F, T>(f: F) -> Result<T>
    where
        F: FnOnce() -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        match tokio::task::spawn_blocking(f).await {
            Ok(res) => res,
            Err(_) => Err(SolcError::io(std::io::Error::other("background task failed"), "")),
        }
    }
}

impl<S> Default for CompilerCache<S> {
    fn default() -> Self {
        Self {
            format: ETHERS_FORMAT_VERSION.to_string(),
            builds: Default::default(),
            files: Default::default(),
            paths: Default::default(),
            profiles: Default::default(),
            preprocessed: false,
            preprocessor_version: 0,
            preprocessor_source_units: Default::default(),
            remappings: Default::default(),
            mocks: Default::default(),
            native_dependencies: Default::default(),
        }
    }
}

impl<'a, S: CompilerSettings> From<&'a ProjectPathsConfig> for CompilerCache<S> {
    fn from(config: &'a ProjectPathsConfig) -> Self {
        let paths = config.paths_relative();
        Self::new(Default::default(), paths, false)
    }
}

/// Cached artifact data.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedArtifact {
    /// Path to the artifact file.
    pub path: PathBuf,
    /// Build id which produced the given artifact.
    pub build_id: String,
    /// Hash of the serialized artifact, absent for legacy entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
}

impl CachedArtifact {
    /// Reads the artifact file with `parse`.
    ///
    /// Returns `None` if no hash is cached or the content of the file does not have it.
    fn read_verified<T>(
        &self,
        parse: impl FnOnce(&str) -> serde_json::Result<T>,
    ) -> Result<Option<T>> {
        let Some(hash) = &self.content_hash else { return Ok(None) };
        // Another build can share the output directory without updating this cache.
        utils::read_json_file_with(&self.path, |json| {
            (utils::unique_hash(json) == *hash).then(|| parse(json)).transpose()
        })
    }
}

pub type CachedArtifacts = BTreeMap<String, BTreeMap<Version, BTreeMap<String, CachedArtifact>>>;

/// A `CacheEntry` in the cache file represents a solidity file
///
/// A solidity file can contain several contracts, for every contract a separate `Artifact` is
/// emitted. so the `CacheEntry` tracks the artifacts by name. A file can be compiled with multiple
/// `solc` versions generating version specific artifacts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheEntry {
    /// the last modification time of this file
    pub last_modification_date: u64,
    /// hash to identify whether the content of the file changed
    pub content_hash: String,
    /// hash of the interface representation of the file, if it's a source file
    pub interface_repr_hash: Option<String>,
    /// identifier name see [`foundry_compilers_core::utils::source_name()`]
    pub source_name: PathBuf,
    /// fully resolved imports of the file
    ///
    /// all paths start relative from the project's root: `src/importedFile.sol`
    #[serde(deserialize_with = "deserialize_paths")]
    pub imports: BTreeSet<PathBuf>,
    /// The solidity version pragma
    pub version_requirement: Option<String>,
    /// all artifacts produced for this file
    ///
    /// In theory a file can be compiled by different solc versions:
    /// `A(<=0.8.10) imports C(>0.4.0)` and `B(0.8.11) imports C(>0.4.0)`
    /// file `C` would be compiled twice, with `0.8.10` and `0.8.11`, producing two different
    /// artifacts.
    ///
    /// This map tracks the artifacts by `name -> (Version -> profile -> PathBuf)`.
    /// This mimics the default artifacts directory structure
    pub artifacts: CachedArtifacts,
    /// Whether this file was compiled at least once.
    pub seen_by_compiler: bool,
    /// Jobs that produced no artifacts for this source, keyed by compiler version and profile.
    /// Legacy entries have no such record and must be recompiled once.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub empty_outputs: BTreeSet<(Version, String)>,
    /// The builds whose build infos hold this file's instrumented coverage maps, by profile.
    ///
    /// They keep those build infos when the file produces no artifacts, such as a file of free
    /// functions, so a warm build still serves the maps. A map depends on its profile's settings.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub coverage_builds: BTreeMap<String, String>,
}

impl CacheEntry {
    /// Returns the last modified timestamp `Duration`
    pub const fn last_modified(&self) -> Duration {
        Duration::from_millis(self.last_modification_date)
    }

    /// Returns the artifact path for the contract name.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use foundry_compilers::cache::CacheEntry;
    ///
    /// # fn t(entry: CacheEntry) {
    /// # stringify!(
    /// let entry: CacheEntry = ...;
    /// # );
    /// entry.find_artifact_path("Greeter");
    /// # }
    /// ```
    pub fn find_artifact_path(&self, contract_name: &str) -> Option<&Path> {
        self.first_artifact(contract_name).map(|artifact| artifact.path.as_path())
    }

    fn first_artifact(&self, contract_name: &str) -> Option<&CachedArtifact> {
        self.artifacts.get(contract_name)?.values().next()?.values().next()
    }

    /// Reads the last modification date from the file's metadata
    pub fn read_last_modification_date(file: &Path) -> Result<u64> {
        let last_modification_date = fs::metadata(file)
            .map_err(|err| SolcError::io(err, file.to_path_buf()))?
            .modified()
            .map_err(|err| SolcError::io(err, file.to_path_buf()))?
            .duration_since(UNIX_EPOCH)
            .map_err(SolcError::msg)?
            .as_millis() as u64;
        Ok(last_modification_date)
    }

    #[instrument(skip_all)]
    fn merge_artifacts<T: Serialize>(
        &mut self,
        artifacts: &BTreeMap<String, Vec<ArtifactFile<T>>>,
        hash_content: bool,
    ) -> Result<()> {
        for (name, artifacts) in artifacts {
            for artifact in artifacts {
                // Hash our own output, since the file could already have been overwritten.
                let content_hash = if hash_content {
                    Some(utils::unique_hash(serde_json::to_vec(&artifact.artifact)?))
                } else {
                    None
                };
                self.artifacts
                    .entry(name.clone())
                    .or_default()
                    .entry(artifact.version.clone())
                    .or_default()
                    .insert(
                        artifact.profile.clone(),
                        CachedArtifact {
                            build_id: artifact.build_id.clone(),
                            path: artifact.file.clone(),
                            content_hash,
                        },
                    );
            }
        }
        Ok(())
    }

    /// Removes only the artifacts replaced by this compiler job.
    fn invalidate_artifacts(&mut self, version: &Version, profile: &str) {
        self.empty_outputs.retain(|(v, p)| v != version || p != profile);
        self.artifacts.retain(|_, versions| {
            versions.retain(|cached_version, profiles| {
                if cached_version == version {
                    profiles.remove(profile);
                }
                !profiles.is_empty()
            });
            !versions.is_empty()
        });
    }

    /// Returns `true` if the artifacts set contains the given version
    pub fn contains(&self, version: &Version, profile: &str) -> bool {
        self.artifacts.values().any(|artifacts| {
            artifacts.get(version).and_then(|artifacts| artifacts.get(profile)).is_some()
        })
    }

    /// Iterator that yields all artifact files and their version
    pub fn artifacts_versions(&self) -> impl Iterator<Item = (&Version, &str, &CachedArtifact)> {
        self.artifacts
            .values()
            .flatten()
            .flat_map(|(v, a)| a.iter().map(move |(p, a)| (v, p.as_str(), a)))
    }

    /// Returns the artifact file for the contract and version pair
    pub fn find_artifact(
        &self,
        contract: &str,
        version: &Version,
        profile: &str,
    ) -> Option<&CachedArtifact> {
        self.artifacts
            .get(contract)
            .and_then(|files| files.get(version))
            .and_then(|files| files.get(profile))
    }

    /// Iterator that yields all artifact files and their version
    pub fn artifacts_for_version<'a>(
        &'a self,
        version: &'a Version,
    ) -> impl Iterator<Item = &'a CachedArtifact> + 'a {
        self.artifacts_versions().filter_map(move |(ver, _, file)| (ver == version).then_some(file))
    }

    /// Iterator that yields all artifact files
    pub fn artifacts(&self) -> impl Iterator<Item = &CachedArtifact> {
        self.artifacts.values().flat_map(BTreeMap::values).flat_map(BTreeMap::values)
    }

    /// Mutable iterator over all artifact files
    pub fn artifacts_mut(&mut self) -> impl Iterator<Item = &mut CachedArtifact> {
        self.artifacts.values_mut().flat_map(BTreeMap::values_mut).flat_map(BTreeMap::values_mut)
    }

    /// Checks if all artifact files exist
    pub fn all_artifacts_exist(&self) -> bool {
        self.artifacts().all(|a| a.path.exists())
    }

    /// Sets the artifact's paths to `base` adjoined to the artifact's `path`.
    pub fn join_artifacts_files(&mut self, base: &Path) {
        self.artifacts_mut().for_each(|a| a.path = base.join(&a.path))
    }

    /// Removes `base` from the artifact's path
    pub fn strip_artifact_files_prefixes(&mut self, base: &Path) {
        self.artifacts_mut().for_each(|a| {
            if let Ok(rem) = a.path.strip_prefix(base) {
                a.path = rem.to_path_buf();
            }
        })
    }
}

/// Collection of source file paths mapped to versions.
#[derive(Clone, Debug, Default)]
pub struct GroupedSources {
    pub inner: HashMap<PathBuf, HashSet<Version>>,
}

impl GroupedSources {
    /// Inserts provided source and version into the collection.
    pub fn insert(&mut self, file: PathBuf, version: Version) {
        match self.inner.entry(file) {
            hash_map::Entry::Occupied(mut entry) => {
                entry.get_mut().insert(version);
            }
            hash_map::Entry::Vacant(entry) => {
                entry.insert(HashSet::from([version]));
            }
        }
    }

    /// Returns true if the file was included with the given version.
    pub fn contains(&self, file: &Path, version: &Version) -> bool {
        self.inner.get(file).is_some_and(|versions| versions.contains(version))
    }
}

/// A helper abstraction over the [`CompilerCache`] used to determine what files need to compiled
/// and which `Artifacts` can be reused.
#[derive(Debug)]
pub(crate) struct ArtifactsCacheInner<
    'a,
    T: ArtifactOutput<CompilerContract = C::CompilerContract>,
    C: Compiler,
> {
    /// The preexisting cache file.
    pub cache: CompilerCache<C::Settings>,

    /// All already existing artifacts.
    pub cached_artifacts: Artifacts<T::Artifact>,

    /// All already existing build infos.
    pub cached_builds: Builds<C::Language>,

    /// Relationship between all the files.
    pub edges: GraphEdges<C::Parser>,

    /// The project.
    pub project: &'a Project<C, T>,

    /// Optional physical storage paths; compilation keeps using the project paths.
    pub storage_paths: Option<Box<ProjectPathsConfig<C::Language>>>,

    /// Files that were invalidated and removed from cache.
    /// Those are not grouped by version and purged completely.
    pub dirty_sources: HashSet<PathBuf>,

    /// Artifact+version pairs which are in scope for each solc version.
    ///
    /// Only those files will be included into cached artifacts list for each version.
    pub sources_in_scope: GroupedSources,

    /// The file hashes.
    pub content_hashes: HashMap<PathBuf, String>,

    /// The interface representations for source files.
    pub interface_repr_hashes: HashMap<PathBuf, String>,

    /// All sources and profiles share the same artifacts and output handler during filtering.
    missing_extra_files: Option<bool>,
}

impl<T: ArtifactOutput<CompilerContract = C::CompilerContract>, C: Compiler>
    ArtifactsCacheInner<'_, T, C>
{
    /// Whether given file is a source file or a test/script file.
    fn is_source_file(&self, file: &Path) -> bool {
        self.project.paths.is_source_file(file)
    }

    /// Creates a new cache entry for the file
    fn create_cache_entry(&mut self, file: PathBuf, source: &Source) {
        let imports = self
            .edges
            .imported_files(&file)
            .map(|import| strip_prefix(import, self.project.root()).into())
            .collect();

        let interface_repr_hash = (self.cache.preprocessed && self.is_source_file(&file))
            .then(|| self.interface_repr_hash(source, &file).to_string());

        let entry = CacheEntry {
            last_modification_date: CacheEntry::read_last_modification_date(&file)
                .unwrap_or_default(),
            content_hash: source.content_hash(),
            interface_repr_hash,
            source_name: strip_prefix(&file, self.project.root()).into(),
            imports,
            version_requirement: self.edges.version_requirement(&file).map(|v| v.to_string()),
            // artifacts remain empty until we received the compiler output
            artifacts: Default::default(),
            seen_by_compiler: false,
            empty_outputs: BTreeSet::new(),
            coverage_builds: BTreeMap::new(),
        };

        self.cache.files.insert(file, entry);
    }

    /// Gets or calculates the content hash for the given source file.
    fn content_hash(&mut self, source: &Source, file: &Path) -> &str {
        self.content_hashes.entry(file.to_path_buf()).or_insert_with(|| source.content_hash())
    }

    /// Gets or calculates the interface representation hash for the given source file.
    fn interface_repr_hash(&mut self, source: &Source, file: &Path) -> &str {
        let Self { edges, content_hashes, interface_repr_hashes, .. } = self;
        Self::interface_repr_hash_with_parser(
            source,
            file,
            edges.parser(),
            content_hashes,
            interface_repr_hashes,
        )
    }

    fn interface_repr_hash_with_parser<'a, P: SourceParser>(
        source: &Source,
        file: &Path,
        parser: &P,
        content_hashes: &mut HashMap<PathBuf, String>,
        interface_repr_hashes: &'a mut HashMap<PathBuf, String>,
    ) -> &'a str {
        interface_repr_hashes.entry(file.to_path_buf()).or_insert_with(|| {
            if let Some(compiler) = parser.solar_compiler()
                && let Some(hash) = interface_repr_hash_compiler(compiler, file)
            {
                return hash;
            }

            if let Some(hash) = interface_repr_hash(&source.content, file) {
                return hash;
            }

            content_hashes
                .entry(file.to_path_buf())
                .or_insert_with(|| source.content_hash())
                .clone()
        })
    }

    /// Returns the set of [Source]s that need to be compiled to produce artifacts for requested
    /// input.
    ///
    /// Source file may have one of the two [SourceCompilationKind]s:
    /// 1. [SourceCompilationKind::Complete] - the file has been modified or compiled with different
    ///    settings and its cache is invalidated. For such sources we request full data needed for
    ///    artifact construction.
    /// 2. [SourceCompilationKind::Optimized] - the file is not dirty, but is imported by a dirty
    ///    file and thus will be processed by solc. For such files we don't need full data, so we
    ///    are marking them as clean to optimize output selection later.
    fn filter(&mut self, sources: &mut Sources, version: &Version, profile: &str) {
        // sources that should be passed to compiler.
        let mut compile_complete = HashSet::new();
        let mut compile_optimized = HashSet::new();

        for (file, source) in sources.iter() {
            self.sources_in_scope.insert(file.clone(), version.clone());

            // If we are missing artifact for file, compile it.
            if (self.storage_paths.is_none() || source.kind == SourceCompilationKind::Complete)
                && self.is_missing_artifacts(file, version, profile)
            {
                compile_complete.insert(file.clone());
            }

            // Ensure that we have a cache entry for all sources.
            if !self.cache.files.contains_key(file) {
                self.create_cache_entry(file.clone(), source);
            }
        }

        // Prepare optimization by collecting sources which are imported by files requiring complete
        // compilation.
        for source in &compile_complete {
            for import in self.edges.imported_files(source) {
                if !compile_complete.contains(import) {
                    compile_optimized.insert(import);
                }
            }
        }

        sources.retain(|file, source| {
            source.kind = if compile_complete.contains(file.as_path()) {
                SourceCompilationKind::Complete
            } else if compile_optimized.contains(file.as_path()) {
                SourceCompilationKind::Optimized
            } else {
                return false;
            };
            true
        });
    }

    /// Returns whether we are missing artifacts for the given file and version.
    fn is_missing_artifacts(&mut self, file: &Path, version: &Version, profile: &str) -> bool {
        self.is_missing_artifacts_impl(file, version, profile).is_err()
    }

    /// Returns whether we are missing artifacts for the given file and version.
    #[instrument(level = "trace", name = "is_missing_artifacts", skip(self), ret)]
    fn is_missing_artifacts_impl(
        &mut self,
        file: &Path,
        version: &Version,
        profile: &str,
    ) -> Result<(), &'static str> {
        let Some(entry) = self.cache.entry(file) else {
            return Err("missing cache entry");
        };

        // A reference to a missing build info stays until the file recompiles, and every build
        // reads all build infos, so check the maps of every profile.
        if entry.coverage_builds.values().any(|id| !self.cached_builds.contains_key(id)) {
            return Err("missing coverage build info");
        }
        let coverage_build = entry.coverage_builds.get(profile);

        // An instrumented profile gives every Solidity file a coverage map, which a file compiled
        // with another profile lacks.
        if coverage_build.is_none()
            && file.extension().is_some_and(|extension| extension == "sol")
            && self
                .cache
                .profiles
                .get(profile)
                .is_some_and(|settings| settings.instruments_coverage())
        {
            return Err("missing coverage map");
        }

        if !entry.contains(version, profile) {
            // An empty result for one job says nothing about the outputs of another.
            return entry
                .empty_outputs
                .iter()
                .any(|(v, p)| v == version && p == profile)
                .then_some(())
                .ok_or("missing linked artifacts");
        }

        if entry.artifacts.iter().any(|(name, versions)| {
            versions.get(version).is_some_and(|profiles| profiles.contains_key(profile))
                && self
                    .cached_artifacts
                    .find_artifact_with_profile(file, name, version, profile)
                    .is_none()
        }) {
            return Err("missing artifact");
        }

        if *self.missing_extra_files.get_or_insert_with(|| {
            self.cached_artifacts
                .artifact_files()
                .any(|artifact| self.project.artifacts_handler().is_dirty(artifact).unwrap_or(true))
        }) {
            return Err("missing extra files");
        }

        Ok(())
    }

    // Detects dirty files and removes them from the cache. Walks over all cache entries unless
    // nothing in scope changed.
    fn remove_dirty_sources(&mut self) {
        fn populate_dirty_files<P: SourceParser>(
            file: &Path,
            dirty_files: &mut HashSet<PathBuf>,
            edges: &GraphEdges<P>,
        ) {
            for file in edges.importers(file) {
                // If file is marked as dirty we either have already visited it or it was marked as
                // dirty initially and will be visited at some point later.
                if !dirty_files.contains(file) {
                    dirty_files.insert(file.to_path_buf());
                    populate_dirty_files(file, dirty_files, edges);
                }
            }
        }

        self.update_profiles();

        // Compiling a dirty source replaces its entry, which hides the change from later builds,
        // so its importers have to be removed now, even if they are not part of this compilation.
        // Without dirty sources in scope, changes to other files stay visible in their entries.
        if self.dirty_sources.is_empty() && self.is_scope_clean() {
            return;
        }

        // Iterate over existing cache entries.
        let files = self.cache.files.keys().cloned().collect::<HashSet<_>>();

        let mut sources = Sources::new();

        // Conservative classifications depend on every remembered source. A sparse build can
        // evict an out-of-scope source's cache entry, so the missing fingerprint itself must keep
        // conservative consumers dirty until that source is observed again.
        if self.cache.native_dependencies.values().any(|versions| {
            versions
                .values()
                .flat_map(BTreeMap::values)
                .any(|state| matches!(state, NativeDependencyState::Conservative))
        }) {
            self.dirty_sources.extend(
                self.cache
                    .preprocessor_source_units
                    .iter()
                    .map(|file| {
                        if file.is_absolute() {
                            file.clone()
                        } else {
                            self.project.root().join(file)
                        }
                    })
                    .filter(|file| !files.contains(file)),
            );
        }

        // Read all sources, marking entries as dirty on I/O errors.
        let read = files.par_iter().map(|file| (file, Source::read(file))).collect::<Vec<_>>();
        for (file, source) in read {
            if let Ok(source) = source {
                sources.insert(file.clone(), source);
            } else {
                self.dirty_sources.insert(file.clone());
            }
        }

        // `self.edges` only contains graph data for in-scope sources, but we are operating on
        // cache entries. If every cache entry is in scope, as in a full build, walk imports in
        // `self.edges` and do not parse the sources again. Otherwise build a temporary graph.
        let in_scope = sources.keys().all(|file| self.edges.contains(file));
        let graph = if in_scope {
            let edges = mem::take(&mut self.edges);
            // Cache entries can import files that have no cache entry.
            let mut pending = sources.keys().map(|file| edges.node_id(file)).collect::<Vec<_>>();
            let mut visited = pending.iter().copied().collect::<HashSet<_>>();
            while let Some(id) = pending.pop() {
                for &import in edges.imported_nodes(id) {
                    if visited.insert(import) {
                        pending.push(import);
                        let file = edges.node_path(import);
                        if !sources.contains_key(file) {
                            if let Ok(source) = Source::read(file) {
                                sources.insert(file.to_path_buf(), source);
                            } else {
                                // A file that only exists in memory, as with
                                // `ProjectCompiler::with_sources`, has no cache entry. Mark it
                                // dirty so that its importers compile again.
                                self.dirty_sources.insert(file.to_path_buf());
                            }
                        }
                    }
                }
            }
            Ok((sources, edges))
        } else {
            Graph::<C::Parser>::resolve_sources(&self.project.paths, sources)
                .map(Graph::into_sources)
        };
        if let Ok((sources, edges)) = graph {
            let mut imports = ImportMatcher::new(&edges, self.project.root());

            // Pre-add all sources that are guaranteed to be dirty
            for (file, source) in &sources {
                self.content_hash(source, file);
                if self.is_dirty(file, false)
                    || self
                        .cache
                        .entry(file)
                        .is_none_or(|entry| !imports.matches(file, &entry.imports))
                {
                    self.dirty_sources.insert(file.clone());
                }
            }

            let has_dirty_sources = !self.dirty_sources.is_empty();
            if has_dirty_sources && self.cache.preprocessed {
                self.fill_interface_hashes(&sources, edges.parser());
                let native_dependencies =
                    collapse_native_dependency_contexts(&self.cache.native_dependencies);
                // Propagate changes until every importer has been considered. Native bytecode
                // dependencies are explicit edges and are invalidated by any implementation
                // change, while dynamically linked dependencies retain interface-only invalidation.
                loop {
                    let mut changed = false;
                    for file in sources.keys() {
                        if self.dirty_sources.contains(file) {
                            continue;
                        }
                        let is_src = self.is_source_file(file);
                        let native_dependency = native_dependencies.get(file);
                        if native_dependency.is_some_and(|state| match state {
                            NativeDependencyState::Known(dependencies) => {
                                dependencies.iter().any(|dep| self.dirty_sources.contains(dep))
                            }
                            NativeDependencyState::Conservative => !self.dirty_sources.is_empty(),
                        }) {
                            changed = self.dirty_sources.insert(file.clone()) || changed;
                            continue;
                        }
                        for import in edges.imports(file) {
                            // Any source file importing dirty source file is dirty.
                            if is_src && self.dirty_sources.contains(import) {
                                changed = self.dirty_sources.insert(file.clone()) || changed;
                                break;
                            // For non-src files we mark them as dirty only if they import dirty
                            // non-src file, a native bytecode dependency, or a src file for which
                            // interface representation changed. Identified mocks retain their
                            // existing conservative invalidation behavior.
                            } else if !is_src
                                && self.dirty_sources.contains(import)
                                && (!self.is_source_file(import)
                                    || self.is_dirty(import, true)
                                    || native_dependency.is_some_and(|state| {
                                        matches!(state, NativeDependencyState::Known(dependencies) if dependencies.contains(import))
                                    })
                                    || self.cache.mocks.contains(file))
                            {
                                if self.cache.mocks.contains(file) {
                                    // Mark all mock edges as dirty.
                                    populate_dirty_files(file, &mut self.dirty_sources, &edges);
                                }
                                changed = self.dirty_sources.insert(file.clone()) || changed;
                                break;
                            }
                        }
                    }
                    if !changed {
                        break;
                    }
                }
            } else if has_dirty_sources {
                // Perform DFS to find direct/indirect importers of dirty files.
                for file in &self.dirty_sources.clone() {
                    populate_dirty_files(file, &mut self.dirty_sources, &edges);
                }
            }

            if in_scope {
                self.edges = edges;
            }
        } else {
            // Purge all sources on graph resolution error.
            self.dirty_sources.extend(files);
        }

        // Remove all dirty files from cache.
        for file in &self.dirty_sources {
            debug!("removing dirty file from cache: {}", file.display());
            self.cache.remove(file);
        }
    }

    /// Returns whether everything this compilation reads is the same as in the cache: its sources,
    /// their imports and the sources whose native bytecode they use. Returns `false` if that is
    /// not known.
    fn is_scope_clean(&self) -> bool {
        let Self { cache, edges, project, .. } = self;

        let Some(entries) = edges
            .files()
            .map(|id| edges.node_path(id))
            .map(|file| cache.entry(file).map(|entry| (file, entry)))
            .collect::<Option<Vec<_>>>()
        else {
            return false;
        };
        let is_unchanged = |(file, entry): &(&Path, &CacheEntry)| {
            Source::read(file).is_ok_and(|source| source.content_hash() == entry.content_hash)
        };
        let mut imports = ImportMatcher::new(edges, project.root());
        if !entries.par_iter().all(is_unchanged)
            || !entries.iter().all(|(file, entry)| imports.matches(file, &entry.imports))
        {
            return false;
        }

        // Sources can depend on the native bytecode of sources they do not import.
        cache
            .native_dependencies
            .iter()
            .filter(|(file, _)| edges.contains(file))
            .flat_map(|(_, versions)| versions.values().flat_map(BTreeMap::values))
            .all(|state| match state {
                NativeDependencyState::Known(dependencies) => {
                    dependencies.iter().all(|dependency| edges.contains(dependency))
                }
                NativeDependencyState::Conservative => false,
            })
    }

    /// Updates the profiles in the cache, removing those which are dirty alongside their artifacts.
    fn update_profiles(&mut self) {
        let existing_profiles = self.project.settings_profiles().collect::<BTreeMap<_, _>>();

        let mut dirty_profiles = HashSet::new();
        let mut invalid_empty_profiles = HashSet::new();
        for (profile, settings) in &self.cache.profiles {
            let current = existing_profiles.get(profile.as_str());
            if !current.is_some_and(|p| p.can_use_cached(settings)) {
                dirty_profiles.insert(profile.clone());
                if current.is_none_or(|p| !p.can_use_cached_outputs(settings)) {
                    invalid_empty_profiles.insert(profile.clone());
                }
            }
        }

        for profile in &dirty_profiles {
            trace!(profile, "removing dirty profile and artifacts");
            self.cache.profiles.remove(profile);
        }
        self.cache.native_dependencies.retain(|_, versions| {
            versions.retain(|_, contexts| {
                contexts.retain(|profile, _| !dirty_profiles.contains(profile));
                !contexts.is_empty()
            });
            !versions.is_empty()
        });

        for (profile, settings) in existing_profiles {
            if !self.cache.profiles.contains_key(profile) {
                trace!(profile, "adding new profile");
                self.cache.profiles.insert(profile.to_string(), settings.clone());
            }
        }

        self.cache.files.retain(|_, entry| {
            // a missing map recompiles the file when an instrumented profile selects it
            entry.coverage_builds.retain(|profile, _| !dirty_profiles.contains(profile));
            // Optimizer changes alone cannot turn empty output into an artifact.
            entry.empty_outputs.retain(|(_, profile)| !invalid_empty_profiles.contains(profile));
            if entry.artifacts.is_empty() {
                return true;
            }
            entry.artifacts.retain(|_, artifacts| {
                artifacts.retain(|_, artifacts| {
                    artifacts.retain(|profile, _| !dirty_profiles.contains(profile));
                    !artifacts.is_empty()
                });
                !artifacts.is_empty()
            });
            !entry.artifacts.is_empty() || !entry.empty_outputs.is_empty()
        });
    }

    fn is_dirty(&self, file: &Path, use_interface_repr: bool) -> bool {
        self.is_dirty_impl(file, use_interface_repr).is_err()
    }

    #[instrument(level = "trace", name = "is_dirty", skip(self), ret)]
    fn is_dirty_impl(&self, file: &Path, use_interface_repr: bool) -> Result<(), &'static str> {
        let Some(entry) = self.cache.entry(file) else {
            return Err("missing cache entry");
        };

        if use_interface_repr && self.cache.preprocessed {
            let Some(interface_hash) = self.interface_repr_hashes.get(file) else {
                return Err("missing interface hash");
            };

            if entry.interface_repr_hash.as_ref() != Some(interface_hash) {
                return Err("interface hash changed");
            }
        } else {
            let Some(content_hash) = self.content_hashes.get(file) else {
                return Err("missing content hash");
            };

            if entry.content_hash != *content_hash {
                return Err("content hash changed");
            }
        }

        // all things match, can be reused
        Ok(())
    }

    /// Propagation can mark additional sources dirty, so their interfaces are needed too.
    fn fill_interface_hashes(&mut self, sources: &Sources, parser: &C::Parser) {
        for (file, source) in sources {
            if self.is_source_file(file) {
                let _ = Self::interface_repr_hash_with_parser(
                    source,
                    file,
                    parser,
                    &mut self.content_hashes,
                    &mut self.interface_repr_hashes,
                );
            }
        }
    }
}

/// Abstraction over configured caching which can be either non-existent or an already loaded cache
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub(crate) enum ArtifactsCache<
    'a,
    T: ArtifactOutput<CompilerContract = C::CompilerContract>,
    C: Compiler,
> {
    /// Cache nothing on disk
    Ephemeral(GraphEdges<C::Parser>, &'a Project<C, T>),
    /// Handles the actual cached artifacts, detects artifacts that can be reused
    Cached(ArtifactsCacheInner<'a, T, C>),
}

impl<'a, T: ArtifactOutput<CompilerContract = C::CompilerContract>, C: Compiler>
    ArtifactsCache<'a, T, C>
{
    /// Create a new cache instance with the given files
    #[instrument(name = "ArtifactsCache::new", skip(project, edges))]
    pub fn new(
        project: &'a Project<C, T>,
        edges: GraphEdges<C::Parser>,
        preprocessor: Option<&dyn Preprocessor<C>>,
    ) -> Result<Self> {
        Self::with_storage(project, edges, None, preprocessor)
    }

    pub fn with_storage(
        project: &'a Project<C, T>,
        edges: GraphEdges<C::Parser>,
        storage_paths: Option<Box<ProjectPathsConfig<C::Language>>>,
        preprocessor: Option<&dyn Preprocessor<C>>,
    ) -> Result<Self> {
        Self::with_storage_impl(project, edges, storage_paths, preprocessor, false)
    }

    /// Creates a cache instance for an ABI-only compilation without a preprocessor that also
    /// reads a cache written with one, see
    /// [`crate::project::ProjectCompiler::reuse_preprocessed_abis`].
    pub(crate) fn new_abi_only(
        project: &'a Project<C, T>,
        edges: GraphEdges<C::Parser>,
    ) -> Result<Self> {
        Self::with_storage_impl(project, edges, None, None, true)
    }

    fn with_storage_impl(
        project: &'a Project<C, T>,
        edges: GraphEdges<C::Parser>,
        storage_paths: Option<Box<ProjectPathsConfig<C::Language>>>,
        preprocessor: Option<&dyn Preprocessor<C>>,
        abi_only: bool,
    ) -> Result<Self> {
        let preprocessed = preprocessor.is_some();
        let current_source_units = if preprocessed {
            edges
                .files()
                .map(|id| {
                    let path = edges.node_path(id);
                    path.strip_prefix(&project.paths.root).unwrap_or(path).to_path_buf()
                })
                .collect::<BTreeSet<_>>()
        } else {
            BTreeSet::new()
        };
        let storage = storage_paths.as_deref().unwrap_or(&project.paths);
        /// Returns the [CompilerCache] to use, whether its preprocessor context changed, and the
        /// build IDs of a discarded cache.
        ///
        /// Returns a new empty cache if the cache does not exist or `invalidate_cache` is set.
        fn get_cache<T: ArtifactOutput<CompilerContract = C::CompilerContract>, C: Compiler>(
            project: &Project<C, T>,
            storage: &ProjectPathsConfig<C::Language>,
            invalidate_cache: bool,
            preprocessor: Option<&dyn Preprocessor<C>>,
            current_source_units: &BTreeSet<PathBuf>,
            abi_only: bool,
        ) -> (CompilerCache<C::Settings>, bool, BTreeSet<String>) {
            let preprocessed = preprocessor.is_some();
            let preprocessor_version = preprocessor.map_or(0, Preprocessor::cache_version);
            // the currently configured paths
            let paths = project.paths.paths_relative();
            // Store remappings relative to the root, like `paths` and `files`, so the cache stays
            // valid when the project directory is moved or copied.
            let remappings = project
                .paths
                .remappings
                .iter()
                .cloned()
                .map(|remapping| {
                    // Relativize both the target and the context; `Remapping::strip_prefix` only
                    // touches the target.
                    remapping.into_relative(&project.paths.root).to_relative_remapping()
                })
                .collect::<Vec<_>>();

            let mut discarded_builds = BTreeSet::new();
            if storage.cache.exists()
                && let Ok(mut cache) = CompilerCache::read_joined(storage)
            {
                if !invalidate_cache
                    && cache.paths == paths
                    && ((abi_only && cache.preprocessed)
                        || (preprocessed == cache.preprocessed
                            && preprocessor_version == cache.preprocessor_version))
                    // Compare the serialized compiler form: remapping serialization normalizes
                    // Windows separators and trailing slashes. Keep order significant.
                    && remappings
                        .iter()
                        .map(ToString::to_string)
                        .eq(cache.remappings.iter().map(ToString::to_string))
                {
                    let previous_source_units = cache.preprocessor_source_units.clone();
                    cache.preprocessor_source_units.retain(|path| {
                        let path = if path.is_absolute() {
                            path.clone()
                        } else {
                            project.paths.root.join(path)
                        };
                        path.exists()
                    });
                    cache.preprocessor_source_units.extend(current_source_units.iter().cloned());
                    // Unchanged project paths and preprocessor policy. The source-unit context
                    // changed only if the preprocessor can produce different output for it.
                    // ABIs do not depend on the source-unit context.
                    let context_changed = !abi_only
                        && cache.preprocessor_source_units != previous_source_units
                        && preprocessor.is_none_or(|preprocessor| {
                            preprocessor.is_source_context_change_relevant(
                                &previous_source_units,
                                &cache.preprocessor_source_units,
                            )
                        });
                    return (cache, context_changed, discarded_builds);
                }
                // The new cache no longer references these build infos.
                discarded_builds = cache.builds;
            }

            trace!(invalidate_cache, "cache invalidated");

            // new empty cache
            (
                CompilerCache {
                    preprocessor_version,
                    preprocessor_source_units: current_source_units.clone(),
                    remappings,
                    ..CompilerCache::new(Default::default(), paths, preprocessed)
                },
                false,
                discarded_builds,
            )
        }

        let cache = if project.cached {
            // we only read the existing cache if we were able to resolve the entire graph
            // if we failed to resolve an import we invalidate the cache so don't get any false
            // positives
            let invalidate_cache = !edges.unresolved_imports().is_empty();

            // read the cache file if it already exists
            let (mut cache, source_context_changed, discarded_builds) = get_cache(
                project,
                storage,
                invalidate_cache,
                preprocessor,
                &current_source_units,
                abi_only,
            );

            cache.remove_missing_files();

            // read all artifacts
            let mut cached_artifacts = if storage.artifacts.exists() {
                trace!("reading artifacts from cache...");
                // if we failed to read the whole set of artifacts we use an empty set
                // Only artifacts in the current source graph can be returned by this compilation.
                // Avoid deserializing cached artifacts from unrelated partial compilations.
                let filter = |file: &Path| edges.contains(file);
                let artifacts = if abi_only {
                    cache.read_artifacts_filtered(filter, T::parse_cached_abi)
                } else {
                    cache.read_artifacts_filtered(filter, |json| serde_json::from_str(json))
                }
                .unwrap_or_default();
                trace!("read {} artifacts from cache", artifacts.artifact_files().count());
                artifacts
            } else {
                Default::default()
            };

            trace!("reading build infos from cache...");
            let cached_builds = cache.read_builds(&storage.build_infos).unwrap_or_default();
            // Track discarded build infos only after reading cached builds so they are removed as
            // outdated when the new cache is written, instead of being left orphaned.
            cache.builds.extend(discarded_builds);

            // Remove artifacts for which we are missing a build info.
            cached_artifacts.0.retain(|_, artifacts| {
                artifacts.retain(|_, artifacts| {
                    artifacts.retain(|artifact| cached_builds.contains_key(&artifact.build_id));
                    !artifacts.is_empty()
                });
                !artifacts.is_empty()
            });

            let dirty_sources = if source_context_changed {
                // Include cached sources outside this request before persisting the new context.
                cache.source_context_dirty_sources(&project.paths.root, |source| {
                    preprocessor.is_none_or(|preprocessor| {
                        preprocessor.is_source_context_sensitive(source, &project.paths)
                    })
                })
            } else {
                HashSet::new()
            };

            let cache = ArtifactsCacheInner {
                cache,
                cached_artifacts,
                cached_builds,
                edges,
                project,
                storage_paths,
                dirty_sources,
                content_hashes: Default::default(),
                sources_in_scope: Default::default(),
                interface_repr_hashes: Default::default(),
                missing_extra_files: None,
            };

            ArtifactsCache::Cached(cache)
        } else {
            // nothing to cache
            ArtifactsCache::Ephemeral(edges, project)
        };

        Ok(cache)
    }

    pub fn storage_paths(&self) -> &ProjectPathsConfig<C::Language> {
        match self {
            Self::Ephemeral(_, project) => &project.paths,
            Self::Cached(cache) => cache.storage_paths.as_deref().unwrap_or(&cache.project.paths),
        }
    }

    /// Returns the graph data for this project
    pub const fn graph(&self) -> &GraphEdges<C::Parser> {
        match self {
            ArtifactsCache::Ephemeral(graph, _) => graph,
            ArtifactsCache::Cached(inner) => &inner.edges,
        }
    }

    #[cfg(test)]
    #[allow(unused)]
    #[doc(hidden)]
    // only useful for debugging for debugging purposes
    pub const fn as_cached(&self) -> Option<&ArtifactsCacheInner<'a, T, C>> {
        match self {
            ArtifactsCache::Ephemeral(..) => None,
            ArtifactsCache::Cached(cached) => Some(cached),
        }
    }

    pub fn output_ctx(&self) -> OutputContext<'_> {
        match self {
            ArtifactsCache::Ephemeral(..) => Default::default(),
            ArtifactsCache::Cached(inner) => OutputContext::new(&inner.cache),
        }
    }

    pub const fn project(&self) -> &'a Project<C, T> {
        match self {
            ArtifactsCache::Ephemeral(_, project) => project,
            ArtifactsCache::Cached(cache) => cache.project,
        }
    }

    /// Adds the file's hashes to the set if not set yet
    #[instrument(skip_all)]
    pub fn remove_dirty_sources(&mut self) {
        match self {
            ArtifactsCache::Ephemeral(..) => {}
            ArtifactsCache::Cached(cache) => cache.remove_dirty_sources(),
        }
    }

    /// Updates files with mock contracts identified in preprocess phase.
    pub fn update_mocks(&mut self, mocks: HashSet<PathBuf>) {
        match self {
            ArtifactsCache::Ephemeral(..) => {}
            ArtifactsCache::Cached(cache) => cache.cache.mocks = mocks,
        }
    }

    /// Returns the set of files with mock contracts currently in cache.
    /// This set is passed to preprocessors and updated accordingly.
    /// Cache is then updated by using `update_mocks` call.
    pub fn mocks(&self) -> HashSet<PathBuf> {
        match self {
            ArtifactsCache::Ephemeral(..) => HashSet::default(),
            ArtifactsCache::Cached(cache) => cache.cache.mocks.clone(),
        }
    }

    /// Replaces persisted native bytecode dependency contexts.
    pub fn update_native_dependency_contexts(&mut self, dependencies: NativeDependencyContexts) {
        match self {
            ArtifactsCache::Ephemeral(..) => {}
            ArtifactsCache::Cached(cache) => cache.cache.native_dependencies = dependencies,
        }
    }

    /// Returns persisted native bytecode dependency contexts.
    pub fn native_dependency_contexts(&self) -> NativeDependencyContexts {
        match self {
            ArtifactsCache::Ephemeral(..) => BTreeMap::default(),
            ArtifactsCache::Cached(cache) => cache.cache.native_dependencies.clone(),
        }
    }

    /// Applies classifications from compiler jobs.
    ///
    /// Recompiled artifacts replace their matching contexts unless a cached importer can still
    /// embed the old observation. Observations from optimized inputs are merged because newly
    /// compiled consumers can embed their transitive native dependencies.
    pub fn apply_native_dependency_updates(&mut self, updates: NativeDependencyUpdates) {
        let ArtifactsCache::Cached(cache) = self else { return };
        if updates.contexts.is_empty() {
            return;
        }
        let importers = cache.cache.reverse_imports(cache.project.root());
        for ((version, profile), updates) in updates.contexts {
            for file in updates.processed {
                let preserve = cache
                    .cache
                    .has_surviving_importer_artifact(&file, &version, &profile, &importers);
                let versions = cache.cache.native_dependencies.entry(file.clone()).or_default();
                let profiles = versions.entry(version.clone()).or_default();
                if !preserve {
                    profiles.remove(&profile);
                }
                if let Some(state) = updates.replacements.get(&file) {
                    if preserve && let Some(existing) = profiles.get_mut(&profile) {
                        existing.merge(state.clone());
                    } else {
                        profiles.insert(profile.clone(), state.clone());
                    }
                }
                if profiles.is_empty() {
                    versions.remove(&version);
                }
                if versions.is_empty() {
                    cache.cache.native_dependencies.remove(&file);
                }
            }
            for (file, state) in updates.observations {
                let current = cache
                    .cache
                    .native_dependencies
                    .entry(file)
                    .or_default()
                    .entry(version.clone())
                    .or_default();
                if let Some(existing) = current.get_mut(&profile) {
                    existing.merge(state);
                } else {
                    current.insert(profile.clone(), state);
                }
            }
        }
    }

    /// Returns the stable source-unit context accumulated for preprocessing.
    pub fn preprocessor_source_units(&self) -> Vec<PathBuf> {
        match self {
            ArtifactsCache::Ephemeral(edges, project) => edges
                .files()
                .map(|id| {
                    let path = edges.node_path(id);
                    path.strip_prefix(&project.paths.root).unwrap_or(path).to_path_buf()
                })
                .collect(),
            ArtifactsCache::Cached(cache) => {
                cache.cache.preprocessor_source_units.iter().cloned().collect()
            }
        }
    }

    /// Replaces the stable source-unit context used by preprocessing.
    pub fn update_preprocessor_source_units(&mut self, source_units: BTreeSet<PathBuf>) {
        if let ArtifactsCache::Cached(cache) = self {
            cache.cache.preprocessor_source_units = source_units;
        }
    }

    /// Filters out those sources that don't need to be compiled
    #[instrument(name = "ArtifactsCache::filter", skip_all)]
    pub fn filter(&mut self, sources: &mut Sources, version: &Version, profile: &str) {
        match self {
            ArtifactsCache::Ephemeral(..) => {}
            ArtifactsCache::Cached(cache) => cache.filter(sources, version, profile),
        }
    }

    /// Invalidates the artifact set for a source that will be compiled again.
    pub fn invalidate_artifacts(&mut self, file: &Path, version: &Version, profile: &str) {
        if let Self::Cached(cache) = self
            && let Some(entry) = cache.cache.files.get_mut(file)
        {
            entry.invalidate_artifacts(version, profile);
        }
    }

    /// Consumes the `Cache`, rebuilds the `SolFileCache` by merging all artifacts that were
    /// filtered out in the previous step (`Cache::filtered`) and the artifacts that were just
    /// compiled and written to disk `written_artifacts`.
    ///
    /// Returns all the _cached_ artifacts.
    #[instrument(name = "ArtifactsCache::consume", skip_all)]
    #[allow(clippy::type_complexity)]
    pub fn consume<A: Serialize + Sync>(
        self,
        written_artifacts: &Artifacts<A>,
        written_output: &AggregatedCompilerOutput<C>,
        write_to_disk: bool,
    ) -> Result<(Artifacts<A>, Builds<C::Language>, GraphEdges<C::Parser>)>
    where
        T: ArtifactOutput<Artifact = A>,
    {
        let cache = match self {
            ArtifactsCache::Ephemeral(edges, _project) => {
                trace!("no cache configured, ephemeral");
                return Ok((Default::default(), Default::default(), edges));
            }
            ArtifactsCache::Cached(cache) => cache,
        };

        let ArtifactsCacheInner {
            mut cache,
            mut cached_artifacts,
            mut cached_builds,
            dirty_sources,
            sources_in_scope,
            project,
            edges,
            content_hashes: _,
            interface_repr_hashes: _,
            missing_extra_files: _,
            storage_paths,
        } = cache;

        // Remove cached artifacts which are out of scope, dirty or appear in `written_artifacts`.
        cached_artifacts.0.retain(|file, artifacts| {
            let file = Path::new(file);
            artifacts.retain(|name, artifacts| {
                artifacts.retain(|artifact| {
                    let version = &artifact.version;

                    if !sources_in_scope.contains(file, version) {
                        return false;
                    }
                    if dirty_sources.contains(file) {
                        return false;
                    }
                    if written_artifacts
                        .find_artifact_with_profile(file, name, version, &artifact.profile)
                        .is_some()
                    {
                        return false;
                    }
                    cache
                        .entry(file)
                        .and_then(|entry| entry.find_artifact(name, version, &artifact.profile))
                        .is_some_and(|CachedArtifact { path, build_id, .. }| {
                            path == &artifact.file && build_id == &artifact.build_id
                        })
                });
                !artifacts.is_empty()
            });
            !artifacts.is_empty()
        });

        let written_entries = cache
            .files
            .iter_mut()
            .filter_map(|(file, entry)| Some((entry, written_artifacts.get(file)?)))
            .collect::<Vec<_>>();
        written_entries
            .into_par_iter()
            .with_max_len(1)
            .try_for_each(|(entry, artifacts)| entry.merge_artifacts(artifacts, write_to_disk))?;

        // A recompiled file drops its reference to missing build info; a new coverage map sets it
        // again. Files outside this compilation keep theirs and rebuild when requested.
        let written_build_infos = &written_output.build_infos;
        for path in
            written_build_infos.iter().flat_map(|b| b.build_context.source_id_to_path.values())
        {
            if let Some(entry) = cache.files.get_mut(&project.root().join(path)) {
                entry.coverage_builds.retain(|_, id| cached_builds.contains_key(id));
            }
        }
        // Every build compiles at least one source, which records the build's profile.
        let profiles = written_output
            .sources
            .0
            .values()
            .flatten()
            .map(|source| (source.build_id.as_str(), source.profile.as_str()))
            .collect::<HashMap<_, _>>();
        for build_info in written_build_infos {
            cache.builds.insert(build_info.id.clone());
            let context = &build_info.build_context;
            let Some(&profile) = profiles.get(build_info.id.as_str()) else { continue };
            for source_id in context.coverage.keys() {
                if let Some(path) = context.source_id_to_path.get(source_id)
                    && let Some(entry) = cache.files.get_mut(&project.root().join(path))
                {
                    entry.coverage_builds.insert(profile.to_owned(), build_info.id.clone());
                }
            }
        }

        // Return only build infos the cache still links, so a settings change also drops the old
        // coverage maps from this output.
        cached_builds.retain(|id, _| cache.references_build(id));

        cache.prune_native_dependency_contexts(project.root());

        // write to disk
        if write_to_disk {
            let storage = storage_paths.as_deref().unwrap_or(&project.paths);
            cache.remove_outdated_builds_at(&storage.build_infos);
            // make all `CacheEntry` paths relative to the project root and all artifact
            // paths relative to the artifact's directory
            cache
                .strip_entries_prefix(project.root())
                .strip_artifact_files_prefixes(&storage.artifacts);
            let result = if storage_paths.is_some() {
                // The generation is unpublished; expose its manifest only after a complete write.
                (|| -> Result<()> {
                    let file = tempfile::NamedTempFile::new_in(storage.cache.parent().unwrap())
                        .map_err(|err| SolcError::io(err, &storage.cache))?;
                    cache.write(file.path())?;
                    file.persist(&storage.cache)
                        .map_err(|err| SolcError::io(err.error, &storage.cache))?;
                    Ok(())
                })()
            } else {
                cache.write(&storage.cache)
            };
            if let Err(err) = result {
                if storage_paths.is_some() && matches!(err, SolcError::Io(_)) {
                    debug!(%err, "ABI cache manifest unavailable");
                } else {
                    return Err(err);
                }
            }
        }

        Ok((cached_artifacts, cached_builds, edges))
    }

    /// Retires a job's prior outputs once their paths have been used to name replacements.
    pub fn record_compilation(
        &mut self,
        version: &Version,
        profile: &str,
        files: &[PathBuf],
        written: &Artifacts<T::Artifact>,
    ) {
        let Self::Cached(cache) = self else { return };
        // A repair with fewer outputs, including an empty result after editing a source,
        // cannot promise all outputs of the original profile.
        let settings =
            cache.project.additional_settings.get(profile).unwrap_or(&cache.project.settings);
        let manifest = &mut cache.cache;
        let mut wider_profile = manifest
            .profiles
            .get_mut(profile)
            .filter(|cached| !cached.can_use_cached_outputs(settings));
        for file in files {
            if let Some(entry) = manifest.files.get_mut(file) {
                let empty = !written.get(file).is_some_and(|names| {
                    names.values().flatten().any(|a| a.version == *version && a.profile == profile)
                });
                if let Some(cached) =
                    wider_profile.take_if(|_| empty || entry.contains(version, profile))
                {
                    cached.clone_from(settings);
                }
                entry.invalidate_artifacts(version, profile);
                entry.seen_by_compiler = true;
                if empty {
                    entry.empty_outputs.insert((version.clone(), profile.to_owned()));
                }
            }
        }
    }
}

/// Compares cached transitive imports without collecting and sorting owned paths for each source.
struct ImportMatcher<'a, P: SourceParser> {
    edges: &'a GraphEdges<P>,
    paths: Vec<&'a Path>,
    /// Position of each node's path in the order of the cached imports.
    ranks: Vec<usize>,
    visited: Vec<bool>,
    pending: Vec<usize>,
    touched: Vec<usize>,
}

impl<'a, P: SourceParser> ImportMatcher<'a, P> {
    fn new(edges: &'a GraphEdges<P>, root: &Path) -> Self {
        let paths =
            edges.files().map(|id| strip_prefix(edges.node_path(id), root)).collect::<Vec<_>>();
        let mut sorted = (0..paths.len()).collect::<Vec<_>>();
        sorted.sort_unstable_by_key(|&id| paths[id]);
        let mut ranks = vec![0; paths.len()];
        for (rank, id) in sorted.into_iter().enumerate() {
            ranks[id] = rank;
        }
        Self {
            edges,
            visited: vec![false; paths.len()],
            paths,
            ranks,
            pending: Vec::new(),
            touched: Vec::new(),
        }
    }

    fn matches(&mut self, file: &Path, expected: &BTreeSet<PathBuf>) -> bool {
        for id in self.touched.drain(..) {
            self.visited[id] = false;
        }
        // Do not mark the starting node visited up front: a cycle includes the source in its own
        // transitive imports.
        self.enqueue_imports(self.edges.node_id(file));

        while let Some(id) = self.pending.pop() {
            self.enqueue_imports(id);
        }

        // With both sides in the same order, each path is compared once instead of being looked up
        // in the set.
        self.touched.sort_unstable_by_key(|&id| self.ranks[id]);
        self.touched.len() == expected.len()
            && self.touched.iter().zip(expected).all(|(&id, path)| self.paths[id] == path)
    }

    fn enqueue_imports(&mut self, source: usize) {
        for &id in self.edges.imported_nodes(source) {
            if !mem::replace(&mut self.visited[id], true) {
                self.touched.push(id);
                self.pending.push(id);
            }
        }
    }
}

/// Deserializes a set of paths that is listed in order, as the cache writes it.
///
/// Builds the set at once. Inserting the paths one by one compares each of them to several others,
/// and the transitive imports of all sources can add up to tens of thousands of paths.
fn deserialize_paths<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeSet<PathBuf>, D::Error> {
    Vec::deserialize(deserializer).map(BTreeSet::from_iter)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{resolver::parse::SolParser, solc::SolcSettings};

    fn context(
        state: NativeDependencyState,
    ) -> BTreeMap<Version, BTreeMap<String, NativeDependencyState>> {
        BTreeMap::from([(Version::new(0, 8, 30), BTreeMap::from([("default".to_owned(), state)]))])
    }

    #[test]
    fn cached_remappings_survive_serialization() {
        let root = tempfile::tempdir().unwrap();
        let paths = ProjectPathsConfig::builder().no_remappings().build_with_root(root.path());
        let mut project = Project::builder().paths(paths).build(Default::default()).unwrap();
        // Set these after building the project so Windows separators are not normalized upfront.
        // Missing trailing slashes also exercise serialization normalization on Unix.
        let remappings = vec![
            Remapping {
                context: Some(PathBuf::from("src").join("nested").display().to_string()),
                name: "dep/".into(),
                path: root.path().join("lib").join("a").display().to_string(),
            },
            Remapping { context: None, name: "dep/".into(), path: "lib/b".into() },
        ];
        project.paths.remappings = remappings.clone();
        let (_, edges) =
            Graph::resolve_sources(&project.paths, Default::default()).unwrap().into_sources();
        let ArtifactsCache::Cached(mut original) =
            ArtifactsCache::new(&project, edges.clone(), None).unwrap()
        else {
            panic!("expected persistent cache");
        };
        original.cache.profiles.insert("cached-profile".into(), Default::default());
        original.cache.write(&project.paths.cache).unwrap();

        let ArtifactsCache::Cached(reloaded) =
            ArtifactsCache::new(&project, edges.clone(), None).unwrap()
        else {
            panic!("expected persistent cache");
        };
        assert!(reloaded.cache.profiles.contains_key("cached-profile"));

        // Reordering, retargeting, recontextualizing, renaming, or removing a remapping must
        // still invalidate the persisted import graph.
        for change in 0..5 {
            project.paths.remappings = remappings.clone();
            match change {
                0 => project.paths.remappings.swap(0, 1),
                1 => project.paths.remappings[0].path = "lib/changed".into(),
                2 => project.paths.remappings[0].context = Some("test/".into()),
                3 => project.paths.remappings[0].name = "other/".into(),
                _ => {
                    project.paths.remappings.pop();
                }
            }
            let ArtifactsCache::Cached(reloaded) =
                ArtifactsCache::new(&project, edges.clone(), None).unwrap()
            else {
                panic!("expected persistent cache");
            };
            assert!(reloaded.cache.profiles.is_empty(), "remapping change {change}");
        }
    }

    #[test]
    fn cached_remappings_survive_moving_the_project() {
        let temp = tempfile::tempdir().unwrap();
        let project_at = |root: &Path| {
            fs::create_dir_all(root.join("lib").join("dep")).unwrap();
            let paths = ProjectPathsConfig::builder().no_remappings().build_with_root(root);
            let mut project = Project::builder().paths(paths).build(Default::default()).unwrap();
            let lib = project.paths.root.join("lib");
            project.paths.remappings = vec![
                Remapping {
                    context: None,
                    name: "dep/".into(),
                    path: format!("{}/", lib.join("dep").display()),
                },
                Remapping {
                    context: Some(format!("{}/", lib.join("owner").display())),
                    name: "dep/".into(),
                    path: format!("{}/", lib.join("dep").display()),
                },
            ];
            project
        };

        let old = project_at(&temp.path().join("a"));
        let (_, edges) =
            Graph::resolve_sources(&old.paths, Default::default()).unwrap().into_sources();
        let ArtifactsCache::Cached(mut original) = ArtifactsCache::new(&old, edges, None).unwrap()
        else {
            panic!("expected persistent cache");
        };
        assert_eq!(
            original.cache.remappings.iter().map(ToString::to_string).collect::<Vec<_>>(),
            ["dep/=lib/dep/", "lib/owner/:dep/=lib/dep/"]
        );
        original.cache.profiles.insert("cached-profile".into(), Default::default());
        original.cache.write(&old.paths.cache).unwrap();

        // Copy the project, including its cache, to another directory.
        let new = project_at(&temp.path().join("b"));
        fs::create_dir_all(new.paths.cache.parent().unwrap()).unwrap();
        fs::copy(&old.paths.cache, &new.paths.cache).unwrap();
        let (_, edges) =
            Graph::resolve_sources(&new.paths, Default::default()).unwrap().into_sources();
        let ArtifactsCache::Cached(reloaded) = ArtifactsCache::new(&new, edges, None).unwrap()
        else {
            panic!("expected persistent cache");
        };
        assert!(reloaded.cache.profiles.contains_key("cached-profile"));
    }

    #[test]
    fn dependency_paths_follow_cache_root() {
        let old_root = PathBuf::from("old-root");
        let new_root = PathBuf::from("new-root");
        let importer = old_root.join("test/Importer.t.sol");
        let dependency = old_root.join("src/Dependency.sol");
        let mut cache = CompilerCache::<SolcSettings> {
            mocks: HashSet::from([importer.clone()]),
            native_dependencies: [(
                importer,
                context(NativeDependencyState::Known(BTreeSet::from([dependency]))),
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        };

        cache.strip_entries_prefix(&old_root);
        assert_eq!(cache.mocks, HashSet::from([old_root.join("test/Importer.t.sol")]));
        assert_eq!(
            cache.native_dependencies,
            [(
                PathBuf::from("test/Importer.t.sol"),
                context(NativeDependencyState::Known(BTreeSet::from([PathBuf::from(
                    "src/Dependency.sol",
                )]))),
            )]
            .into_iter()
            .collect()
        );

        cache.join_entries(&new_root);
        assert_eq!(cache.mocks, HashSet::from([old_root.join("test/Importer.t.sol")]));
        assert_eq!(
            cache.native_dependencies,
            [(
                new_root.join("test/Importer.t.sol"),
                context(NativeDependencyState::Known(BTreeSet::from([
                    new_root.join("src/Dependency.sol"),
                ]))),
            )]
            .into_iter()
            .collect()
        );
    }

    #[test]
    fn import_matcher_preserves_transitive_sets() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(temp.path().join("External.sol"), "contract External {}").unwrap();
        fs::write(
            src.join("A.sol"),
            "import './B.sol'; import './C.sol'; import '../../External.sol';",
        )
        .unwrap();
        fs::write(src.join("B.sol"), "import './D.sol';").unwrap();
        fs::write(src.join("C.sol"), "import './D.sol';").unwrap();
        fs::write(src.join("Isolated.sol"), "contract Isolated {}").unwrap();
        let paths = ProjectPathsConfig::builder().no_remappings().build_with_root(&root);

        for dependency in ["contract D {}", "import './A.sol';"] {
            fs::write(src.join("D.sol"), dependency).unwrap();
            let (sources, edges) = Graph::<SolParser>::resolve(&paths).unwrap().into_sources();
            assert!(edges.unresolved_imports().is_empty());
            let mut matcher = ImportMatcher::new(&edges, &root);

            for file in sources.keys() {
                let expected = edges
                    .imports(file)
                    .into_iter()
                    .map(|import| strip_prefix(import, &root).to_path_buf())
                    .collect::<BTreeSet<_>>();
                assert!(matcher.matches(file, &expected), "{}", file.display());

                let mut extra = expected.clone();
                extra.insert(PathBuf::from("src/Absent.sol"));
                assert!(!matcher.matches(file, &extra));

                if !expected.is_empty() {
                    let mut missing = expected.clone();
                    missing.pop_first();
                    assert!(!matcher.matches(file, &missing));
                    missing.insert(PathBuf::from("src/Absent.sol"));
                    assert_eq!(missing.len(), expected.len());
                    assert!(!matcher.matches(file, &missing));
                }

                // A failed comparison must not leave traversal state behind for the next source.
                assert!(matcher.matches(file, &expected));
            }
        }
    }
    #[test]
    fn import_matcher_bounds_pending_on_dense_cycles() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        let imports = (0..16).map(|id| format!("import './C{id}.sol';\n")).collect::<String>();
        for id in 0..16 {
            fs::write(src.join(format!("C{id}.sol")), &imports).unwrap();
        }
        let paths = ProjectPathsConfig::builder().no_remappings().build_with_root(root);
        let (_, edges) = Graph::<SolParser>::resolve(&paths).unwrap().into_sources();
        assert!(edges.unresolved_imports().is_empty());
        let expected = (0..16).map(|id| PathBuf::from(format!("src/C{id}.sol"))).collect();
        let mut matcher = ImportMatcher::new(&edges, &paths.root);
        let file = paths.sources.join("C0.sol");

        matcher.enqueue_imports(edges.node_id(&file));
        assert_eq!(matcher.pending.len(), 16);
        while let Some(id) = matcher.pending.pop() {
            matcher.enqueue_imports(id);
            assert!(matcher.pending.len() <= 16);
        }
        assert_eq!(matcher.touched.len(), 16);
        assert!(matcher.matches(&file, &expected));
    }

    #[test]
    fn clean_preprocessed_cache_skips_interface_hashes() {
        let root = tempfile::tempdir().unwrap();
        let paths = ProjectPathsConfig::builder().no_remappings().build_with_root(root.path());
        let file = paths.sources.join("A.sol");
        fs::create_dir_all(&paths.sources).unwrap();
        fs::write(&file, "contract A {}").unwrap();
        let project = Project::builder().paths(paths).build(Default::default()).unwrap();
        let (sources, edges) = Graph::resolve(&project.paths).unwrap().into_sources();
        let ArtifactsCache::Cached(mut cache) = ArtifactsCache::new(&project, edges, None).unwrap()
        else {
            panic!("expected persistent cache");
        };
        cache.cache.preprocessed = true;
        cache.create_cache_entry(file.clone(), &sources[&file]);
        cache.interface_repr_hashes.clear();

        cache.remove_dirty_sources();

        assert!(cache.dirty_sources.is_empty());
        assert!(cache.interface_repr_hashes.is_empty());
        assert!(cache.edges.contains(&file));
    }

    #[test]
    fn source_context_invalidation_follows_cached_dependency_edges() {
        let root = Path::new("/project");
        let sensitive = root.join("test/Sensitive.sol");
        let importer = root.join("src/Importer.sol");
        let native = root.join("src/Native.sol");
        let conservative = root.join("src/Conservative.sol");
        let unrelated = root.join("src/Unrelated.sol");
        let mut cache = CompilerCache::<SolcSettings>::default();
        for source in [&sensitive, &importer, &native, &conservative, &unrelated] {
            cache.files.insert(
                source.clone(),
                CacheEntry {
                    last_modification_date: 0,
                    content_hash: String::new(),
                    interface_repr_hash: None,
                    source_name: source.strip_prefix(root).unwrap().to_path_buf(),
                    imports: BTreeSet::new(),
                    version_requirement: None,
                    artifacts: Default::default(),
                    seen_by_compiler: true,
                    empty_outputs: BTreeSet::new(),
                    coverage_builds: BTreeMap::new(),
                },
            );
        }
        // Persisted imports are root-relative; native dependency paths are joined on cache read.
        cache.files.get_mut(&importer).unwrap().imports.insert(PathBuf::from("test/Sensitive.sol"));
        cache.native_dependencies.insert(
            native.clone(),
            context(NativeDependencyState::Known(BTreeSet::from([importer.clone()]))),
        );
        cache
            .native_dependencies
            .insert(conservative.clone(), context(NativeDependencyState::Conservative));
        assert_eq!(
            cache.source_context_dirty_sources(root, |source| source == sensitive),
            HashSet::from([
                sensitive.clone(),
                importer.clone(),
                native.clone(),
                conservative.clone()
            ])
        );
        assert!(cache.source_context_dirty_sources(root, |_| false).is_empty());
        assert_eq!(
            cache.source_context_dirty_sources(root, |_| true),
            cache.files.keys().cloned().collect()
        );
        cache.files.remove(&sensitive);
        assert_eq!(
            cache.source_context_dirty_sources(root, |source| source == sensitive),
            HashSet::from([sensitive, importer, native, conservative])
        );
    }

    #[test]
    fn coverage_keeps_build_info_without_artifacts() {
        let build_infos = tempfile::tempdir().unwrap();
        let mut cache = CompilerCache::<SolcSettings>::default();
        cache.files.insert(
            PathBuf::from("/project/src/Free.sol"),
            CacheEntry {
                last_modification_date: 0,
                content_hash: String::new(),
                interface_repr_hash: None,
                source_name: PathBuf::from("src/Free.sol"),
                imports: BTreeSet::new(),
                version_requirement: None,
                artifacts: Default::default(),
                seen_by_compiler: true,
                empty_outputs: BTreeSet::new(),
                coverage_builds: BTreeMap::from([("default".to_owned(), "coverage".to_owned())]),
            },
        );
        for id in ["coverage", "stale"] {
            cache.builds.insert(id.to_owned());
            fs::write(build_infos.path().join(id).with_extension("json"), "{}").unwrap();
        }
        cache.remove_outdated_builds_at(build_infos.path());
        assert_eq!(cache.builds, BTreeSet::from(["coverage".to_owned()]));
        assert!(build_infos.path().join("coverage.json").is_file());
        assert!(!build_infos.path().join("stale.json").exists());
    }
}
