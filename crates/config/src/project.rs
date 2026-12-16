//! Project construction, compiler selection and artifact settings.

use crate::{
    Config, FromEvmVersion, Present, SkipBuildFilters, evm_spec_id, get_dir_remapping,
    read_build_info_input,
};
use eyre::WrapErr;
use foundry_compilers::{
    ArtifactOutput, ConfigurableArtifacts, Graph, Project, ProjectBuilder, ProjectPathsConfig,
    RestrictionsWithVersion, SVM_BUILD, VyperLanguage,
    artifacts::{
        Contract, DebuggingSettings, Libraries, ModelCheckerTarget, Optimizer, Settings,
        SettingsMetadata, Severity,
        output_selection::{
            BytecodeOutputSelection, ContractOutputSelection, DeployedBytecodeOutputSelection,
            EvmOutputSelection, OutputSelection,
        },
        remappings::Remapping,
    },
    cache::SOLIDITY_FILES_CACHE_FILENAME,
    compilers::{
        Compiler,
        multi::{MultiCompiler, MultiCompilerSettings},
        solc::{Solc, SolcCompiler},
        vyper::{Vyper, VyperSettings},
    },
    error::SolcError,
    multi::{MultiCompilerLanguage, MultiCompilerParser, MultiCompilerRestrictions},
    solc::{CliSettings, SolcLanguage, SolcSettings},
    utils::canonicalize,
};
use semver::{BuildMetadata, Version, VersionReq};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::{
    collections::{BTreeMap, HashSet},
    fs, io,
    path::{Component, Path, PathBuf},
    str::FromStr,
};

#[cfg(doc)]
use foundry_compilers::artifacts::EvmVersion;

#[cfg(windows)]
use path_slash::PathBufExt as _;

/// The compiler outputs that internal call decoding reads: the `functionDebugData` of the creation
/// and the runtime code.
pub const INTERNAL_CALL_OUTPUT: [ContractOutputSelection; 2] = [
    ContractOutputSelection::Evm(EvmOutputSelection::ByteCode(
        BytecodeOutputSelection::FunctionDebugData,
    )),
    ContractOutputSelection::Evm(EvmOutputSelection::DeployedByteCode(
        DeployedBytecodeOutputSelection::FunctionDebugData,
    )),
];

impl Config {
    /// Serves as the entrypoint for obtaining the project.
    ///
    /// Returns the `Project` configured with all `solc` and path related values.
    ///
    /// *Note*: this also _cleans_ [`Project::cleanup`] the workspace if `force` is set to true.
    ///
    /// # Example
    ///
    /// ```
    /// use foundry_config::Config;
    /// let config = Config::load_with_root(".")?.sanitized();
    /// let project = config.project()?;
    /// # Ok::<_, eyre::Error>(())
    /// ```
    pub fn project(&self) -> Result<Project<MultiCompiler>, SolcError> {
        self.create_project(self.cache, false)
    }

    /// Same as [`Self::project()`] but sets configures the project to not emit artifacts and ignore
    /// cache.
    pub fn ephemeral_project(&self) -> Result<Project<MultiCompiler>, SolcError> {
        self.create_project(false, true)
    }

    /// A cached, in-memory project that does not request any artifacts.
    ///
    /// Use this when you just want the source graph or the Solar compiler context.
    pub fn solar_project(&self) -> Result<Project<MultiCompiler>, SolcError> {
        let ui_testing = std::env::var_os("FOUNDRY_LINT_UI_TESTING").is_some();
        let mut project = self.create_project(self.cache && !ui_testing, false)?;
        project.update_output_selection(|selection| {
            // We have to request something to populate `contracts` in the output and thus
            // artifacts.
            *selection = OutputSelection::common_output_selection(["abi".into()]);
        });
        Ok(project)
    }

    /// Builds mapping with additional settings profiles.
    fn additional_settings(
        &self,
        base: &MultiCompilerSettings,
    ) -> BTreeMap<String, MultiCompilerSettings> {
        let mut map = BTreeMap::new();

        for profile in &self.additional_compiler_profiles {
            let mut settings = base.clone();
            profile.apply(&mut settings);
            map.insert(profile.name.clone(), settings);
        }

        map
    }

    /// Resolves globs and builds a mapping from individual source files to their restrictions
    #[expect(clippy::disallowed_macros)]
    fn restrictions(
        &self,
        paths: &ProjectPathsConfig,
    ) -> Result<BTreeMap<PathBuf, RestrictionsWithVersion<MultiCompilerRestrictions>>, SolcError>
    {
        let mut map: BTreeMap<PathBuf, RestrictionsWithVersion<MultiCompilerRestrictions>> =
            BTreeMap::new();
        if self.compilation_restrictions.is_empty() {
            return Ok(BTreeMap::new());
        }

        let graph = Graph::<MultiCompilerParser>::resolve(paths)?;
        let (sources, _) = graph.into_sources();

        for res in &self.compilation_restrictions {
            let compiler = res.compiler.as_ref().map(restriction_build).transpose()?;
            // A version names the solc release with exactly that version.
            let exact = match &res.compiler {
                Some(SolcReq::Version(version)) => {
                    Some(VersionReq::parse(&format!("={version}")).map_err(SolcError::msg)?)
                }
                _ => None,
            };
            for source in
                sources.keys().filter(|path| res.paths.is_match_with_root(path, &paths.root))
            {
                let mut res: RestrictionsWithVersion<_> =
                    res.clone().try_into().map_err(SolcError::msg)?;
                res.compiler.clone_from(&compiler);
                if let Some(exact) = &exact {
                    res.version
                        .get_or_insert_default()
                        .comparators
                        .extend(exact.comparators.clone());
                }
                if let Some(value) = map.remove(source.as_path()) {
                    if let Some(merged) = value.clone().merge(res) {
                        map.insert(source.clone(), merged);
                    } else {
                        // `sh_warn!` is a circular dependency, preventing us from using it here.
                        eprintln!(
                            "{}",
                            yansi::Paint::yellow(&format!(
                                "Failed to merge compilation restrictions for {}",
                                source.display()
                            ))
                        );
                        map.insert(source.clone(), value);
                    }
                } else {
                    map.insert(source.clone(), res);
                }
            }
        }

        // Without a configured compiler the project already builds with solc releases, so a
        // restriction to them needs no tag to tell its builds apart. Conflicting restrictions
        // were detected above, so dropping it doesn't lose the choice.
        if self.solc.is_none() {
            for res in map.values_mut() {
                if res.compiler.as_ref().is_some_and(|build| build.as_str() == SVM_BUILD) {
                    res.compiler = None;
                }
            }
        }

        Ok(map)
    }

    /// Creates a [`Project`] with the given `cached` and `no_artifacts` flags.
    ///
    /// Prefer using [`Self::project`] or [`Self::ephemeral_project`] instead.
    pub fn create_project(&self, cached: bool, no_artifacts: bool) -> Result<Project, SolcError> {
        let project =
            self.create_project_with_compiler(|| self.compiler(), cached, no_artifacts)?;

        if self.force {
            // Warnings are intentionally dropped here because `sh_warn!` is a circular
            // dependency. Callers that need warnings should call `cleanup()` directly.
            let _ = self.cleanup(&project);
        }

        Ok(project)
    }

    /// Creates a project using the supplied compiler constructor after validating its settings.
    ///
    /// Unlike [`Self::create_project`], this does not clean cached artifacts when `force` is set.
    /// Use this to inspect the source graph with compiler metadata supplied by the caller.
    pub fn create_project_with_compiler<C>(
        &self,
        compiler: impl FnOnce() -> Result<C, SolcError>,
        cached: bool,
        no_artifacts: bool,
    ) -> Result<Project<C>, SolcError>
    where
        C: Compiler<
                Settings = MultiCompilerSettings,
                Language = MultiCompilerLanguage,
                CompilerContract = Contract,
            >,
    {
        let settings = self.compiler_settings()?;
        let paths = self.project_paths();

        // Strip "./" prefix for consistent path matching
        let parse_path = |path: &PathBuf| path.strip_prefix("./").unwrap_or(path).to_path_buf();

        // Solar warns on every build that its code generation is experimental. Configuring Solar
        // already chose that, so the notice is not a project warning, including under `deny`. A
        // Solar pin counts before its first install, since the compiler is resolved after
        // this.
        let solar_codes = self.uses_solar().then_some(2264);

        let mut builder = ProjectBuilder::<C>::default()
            .artifacts(self.configured_artifacts_handler())
            .additional_settings(self.additional_settings(&settings))
            .restrictions(self.restrictions(&paths)?)
            .settings(settings)
            .paths(paths)
            // Uses the active Rayon pool rather than global `-j` directly, so callers running in
            // a scoped worker pool (such as `forge mutate`'s per-mutant compilation) inherit that
            // pool's thread count.
            .solc_jobs(rayon::current_num_threads())
            .ignore_error_codes(
                self.ignored_error_codes.iter().copied().map(Into::into).chain(solar_codes),
            )
            .ignore_error_codes_from(self.ignored_error_codes_from.iter().map(|(path, codes)| {
                (parse_path(path), codes.iter().copied().map(Into::into).collect())
            }))
            .ignore_paths(self.ignored_file_paths.iter().map(parse_path).collect())
            .set_compiler_severity_filter(if self.deny.warnings() {
                Severity::Warning
            } else {
                Severity::Error
            })
            .set_offline(self.offline)
            .set_cached(cached && !self.deny.warnings())
            .set_build_info(!no_artifacts && self.build_info)
            .set_no_artifacts(no_artifacts);

        if !self.skip.is_empty() {
            let filter = SkipBuildFilters::new(self.skip.clone(), self.root.clone());
            builder = builder.sparse_output(filter);
        }

        let project = builder.build(compiler()?)?;

        // `ProjectBuilder` slashes paths on Windows. Re-encode a contextual remapping's trailing
        // directory boundary with the native separator so a later `Remapping::to_string` does not
        // discard it while converting the context back to slash-separated solc syntax.
        #[cfg(windows)]
        let mut project = project;
        #[cfg(windows)]
        for remapping in &mut project.paths.remappings {
            if let Some(context) = &mut remapping.context
                && context.ends_with('/')
            {
                context.pop();
                context.push(std::path::MAIN_SEPARATOR);
            }
        }

        Ok(project)
    }

    /// Disables optimizations and enables viaIR with minimum optimization if `ir_minimum` is true.
    pub fn disable_optimizations(&self, project: &mut Project, ir_minimum: bool) {
        if ir_minimum {
            // Enable viaIR with minimum optimization: https://github.com/ethereum/solidity/issues/12533#issuecomment-1013073350
            // And also in new releases of Solidity: https://github.com/ethereum/solidity/issues/13972#issuecomment-1628632202
            project.settings.solc.settings = std::mem::take(&mut project.settings.solc.settings)
                .with_via_ir_minimum_optimization();

            // Sanitize settings for solc 0.8.4 if version cannot be detected: https://github.com/foundry-rs/foundry/issues/9322
            // But keep the EVM version: https://github.com/ethereum/solidity/issues/15775
            let evm_version = project.settings.solc.evm_version;
            let version = self.solc_version().unwrap_or_else(|| Version::new(0, 8, 4));
            project.settings.solc.settings.sanitize(&version, SolcLanguage::Solidity);
            project.settings.solc.evm_version = evm_version;
        } else {
            project.settings.solc.optimizer.disable();
            project.settings.solc.optimizer.runs = None;
            project.settings.solc.optimizer.details = None;
            project.settings.solc.via_ir = None;
        }
    }

    /// Cleans the project.
    ///
    /// Returns a list of warning messages for any non-fatal cleanup failures. Cleanup is
    /// best-effort: all steps are attempted even if some fail.
    pub fn cleanup<C: Compiler, T: ArtifactOutput<CompilerContract = C::CompilerContract>>(
        &self,
        project: &Project<C, T>,
    ) -> Result<Vec<String>, SolcError> {
        let mut warnings = Vec::new();

        if let Some(coverage_cache) = self.coverage_cache_path()
            && coverage_cache.exists()
        {
            let result = Self::lock_coverage_cache(&coverage_cache)
                .and_then(|_lock| fs::remove_dir_all(&coverage_cache));
            if let Err(err) = result
                && err.kind() != io::ErrorKind::NotFound
            {
                warnings.push(format!(
                    "failed to remove coverage cache {}: {err}",
                    coverage_cache.display()
                ));
            }
        }

        let external_cache = self.root.join(&self.cache_path).join("external-compilers");
        if let Err(err) = fs::remove_dir_all(&external_cache)
            && err.kind() != io::ErrorKind::NotFound
        {
            warnings.push(format!(
                "failed to remove external compiler cache {}: {err}",
                external_cache.display()
            ));
        }

        // Remove the lint result cache first, so that the cleanup below can remove the then empty
        // cache directory.
        let lint_cache = self.lint_cache_path();
        let removed_lint_cache = match fs::remove_file(&lint_cache) {
            Ok(()) => true,
            Err(err) => {
                if err.kind() != io::ErrorKind::NotFound {
                    warnings.push(format!(
                        "failed to remove lint cache {}: {err}",
                        lint_cache.display()
                    ));
                }
                false
            }
        };

        if let Err(err) = project.cleanup() {
            warnings.push(format!("failed to clean project artifacts: {err}"));
        }

        // The cleanup above removes the cache directory only when the compiler cache exists, so
        // also remove it when the lint result was its only file.
        if removed_lint_cache
            && let Some(cache_dir) = lint_cache.parent()
            && cache_dir != self.root
            && cache_dir.read_dir().is_ok_and(|mut entries| entries.next().is_none())
            && let Err(err) = fs::remove_dir(cache_dir)
        {
            warnings
                .push(format!("failed to remove cache directory {}: {err}", cache_dir.display()));
        }

        // Remove last test run failures file.
        if let Err(err) = fs::remove_file(&self.test_failures_file)
            && err.kind() != io::ErrorKind::NotFound
        {
            warnings.push(format!(
                "failed to remove test failures file {}: {err}",
                self.test_failures_file.display()
            ));
        }

        // Remove mutation test cache directory
        let _ = fs::remove_dir_all(project.root().join(&self.mutation_dir));

        // Remove fuzz and invariant cache directories.
        let mut remove_test_dir = |test_dir: &Option<PathBuf>| {
            if let Some(test_dir) = test_dir {
                let path = project.root().join(test_dir);
                if let Err(err) = fs::remove_dir_all(&path)
                    && err.kind() != io::ErrorKind::NotFound
                {
                    warnings.push(format!(
                        "failed to remove test cache directory {}: {err}",
                        path.display()
                    ));
                }
            }
        };
        remove_test_dir(&self.fuzz.failure_persist_dir);
        remove_test_dir(&self.fuzz.corpus.corpus_dir);
        remove_test_dir(&self.fuzz.corpus.frontier_dir);
        remove_test_dir(&self.invariant.corpus.corpus_dir);
        remove_test_dir(&self.invariant.failure_persist_dir);

        Ok(warnings)
    }

    /// Marks directories owned by the coverage compiler cache.
    pub const COVERAGE_CACHE_MARKER: &str = ".foundry-coverage-cache";

    /// Returns the coverage cache directory when it does not overlap project data.
    pub fn coverage_cache_path(&self) -> Option<PathBuf> {
        // Resolve existing ancestors so symlinks and parent components cannot make cleanup
        // target a protected directory. Unresolvable paths disable this optional cache.
        let resolve = |path: PathBuf| {
            let existing = path.ancestors().find(|path| path.exists())?;
            let suffix = path.strip_prefix(existing).ok()?;
            if suffix.components().any(|part| !matches!(part, Component::Normal(_))) {
                return None;
            }
            let path = canonicalize(existing).ok()?.join(suffix);
            #[cfg(windows)]
            let path = PathBuf::from(path.to_slash_lossy().as_ref());
            Some(path)
        };
        let root = resolve(self.root.clone())?;
        let cache = resolve(self.root.join(&self.cache_path).join("coverage"))?;
        if root.starts_with(&cache) {
            return None;
        }
        for path in [&self.src, &self.test, &self.script, &self.out]
            .into_iter()
            .chain(&self.libs)
            .chain(&self.build_info_path)
        {
            let path = resolve(self.root.join(path))?;
            if path.starts_with(&cache) || cache.starts_with(path) {
                return None;
            }
        }
        if cache.exists() && !cache.join(Self::COVERAGE_CACHE_MARKER).is_file() {
            return None;
        }
        Some(cache)
    }

    /// Returns the file that stores the last lint-on-build result.
    pub fn lint_cache_path(&self) -> PathBuf {
        self.root.join(&self.cache_path).join("lint-cache.json")
    }

    /// Locks the coverage cache for loading, publishing, or cleanup without waiting.
    ///
    /// Keep the lock file outside the cache directory and never remove it: all operations must
    /// lock the same file even when cleanup removes the directory.
    pub fn lock_coverage_cache(path: &Path) -> io::Result<fs::File> {
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_extension("lock"))?;
        lock.try_lock()?;
        Ok(lock)
    }

    /// Ensures that the configured version is installed if explicitly set
    ///
    /// If `solc` is [`SolcReq::Version`] then this will download and install the solc version if
    /// it's missing, unless the `offline` flag is enabled, in which case an error is thrown.
    ///
    /// If `solc` is [`SolcReq::Solar`] then this will download and install the Solar release if
    /// it's missing, unless the `offline` flag is enabled, in which case an error is thrown.
    ///
    /// If `solc` is [`SolcReq::Local`] then this will ensure that the path exists.
    fn ensure_solc(&self) -> Result<Option<Solc>, SolcError> {
        self.ensure_solc_req(self.solc.as_ref())
    }

    /// Ensures that `solc` is installed, as [`Self::ensure_solc`] does for the configured one.
    fn ensure_solc_req(&self, solc: Option<&SolcReq>) -> Result<Option<Solc>, SolcError> {
        if let Some(solc) = solc {
            let solc = match solc {
                SolcReq::Version(version) => {
                    if let Some(solc) = Solc::find_svm_installed_version(version)? {
                        solc
                    } else {
                        if self.offline {
                            return Err(SolcError::msg(format!(
                                "can't install missing solc {version} in offline mode"
                            )));
                        }
                        Solc::blocking_install(version)?
                    }
                }
                SolcReq::Solar(version) => {
                    if let Some(solar) = Solc::find_installed_solar(version) {
                        solar
                    } else {
                        if self.offline {
                            return Err(SolcError::msg(format!(
                                "can't install missing solar {version} in offline mode"
                            )));
                        }
                        Solc::blocking_install_solar(version)?
                    }
                }
                SolcReq::Local(solc) => Solc::new(resolve_solc_path(solc)?)?,
            };
            return Ok(Some(solc));
        }

        Ok(None)
    }

    /// Returns the Spec derived from the configured [EvmVersion]
    pub fn evm_spec_id<SPEC: FromEvmVersion>(&self) -> SPEC {
        self.hardfork.map(Into::into).unwrap_or_else(|| evm_spec_id(self.evm_version))
    }

    /// Returns whether the compiler version should be auto-detected
    ///
    /// Returns `false` if `solc_version` is explicitly set, otherwise returns the value of
    /// `auto_detect_solc`
    pub const fn is_auto_detect(&self) -> bool {
        if self.solc.is_some() {
            return false;
        }
        self.auto_detect_solc
    }

    /// Whether caching should be enabled for the given chain id
    pub fn enable_caching(&self, endpoint: &str, chain_id: impl Into<u64>) -> bool {
        !self.no_storage_caching
            && self.rpc_storage_caching.enable_for_chain_id(chain_id.into())
            && self.rpc_storage_caching.enable_for_endpoint(endpoint)
    }

    /// Returns the `ProjectPathsConfig` sub set of the config.
    ///
    /// **NOTE**: this uses the paths as they are and does __not__ modify them, see
    /// `[Self::sanitized]`
    ///
    /// # Example
    ///
    /// ```
    /// use foundry_compilers::solc::Solc;
    /// use foundry_config::Config;
    /// let config = Config::load_with_root(".")?.sanitized();
    /// let paths = config.project_paths::<Solc>();
    /// # Ok::<_, eyre::Error>(())
    /// ```
    pub fn project_paths<L>(&self) -> ProjectPathsConfig<L> {
        let mut builder = ProjectPathsConfig::builder()
            .cache(self.cache_path.join(SOLIDITY_FILES_CACHE_FILENAME))
            .sources(&self.src)
            .tests(&self.test)
            .scripts(&self.script)
            .artifacts(&self.out)
            .libs(self.libs.iter())
            .remappings(self.project_remappings())
            .allowed_path(&self.root)
            .allowed_paths(&self.libs)
            .allowed_paths(&self.allow_paths)
            .include_paths(&self.include_paths);

        if let Some(build_info_path) = &self.build_info_path {
            builder = builder.build_infos(build_info_path);
        }

        builder.build_with_root(&self.root)
    }

    /// Returns configuration for a compiler to use when setting up a [Project].
    pub fn solc_compiler(&self) -> Result<SolcCompiler, SolcError> {
        if let Some(mut solc) = self.ensure_solc()? {
            self.forward_solar_threads(&mut solc);
            Ok(SolcCompiler::Specific(solc))
        } else {
            Ok(SolcCompiler::AutoDetect)
        }
    }

    /// Runs Solar with as many threads as the global thread pool, so `-j` reaches it and it
    /// otherwise uses every core instead of its own default. The count is passed on the compiler
    /// instance rather than in the settings, so it does not change the build cache. A thread
    /// count already set in `extra_args` wins.
    fn forward_solar_threads(&self, solc: &mut Solc) {
        if solc.solar_version().is_none() {
            return;
        }
        let is_threads_arg = |arg: &str| {
            arg.starts_with("--threads") || arg.starts_with("--jobs") || arg.starts_with("-j")
        };
        if solc.extra_args.iter().chain(&self.extra_args).any(|arg| is_threads_arg(arg)) {
            return;
        }
        solc.extra_args.push(format!("--threads={}", rayon::current_num_threads()));
    }

    /// Returns the compiler a restriction names, or `None` for solc releases.
    fn restriction_solc(&self, solc: &SolcReq) -> Result<Option<Solc>, SolcError> {
        if restriction_selects_solc_releases(solc) {
            return Ok(None);
        }
        let Some(mut solc) = self.ensure_solc_req(Some(solc))? else { return Ok(None) };
        self.forward_solar_threads(&mut solc);
        Ok(Some(solc))
    }

    /// Returns whether the configured compiler is Solar, either a Solar pin or an executable that
    /// reports a Solar version.
    pub fn is_solar(&self) -> bool {
        self.solc.as_ref().is_some_and(SolcReq::is_solar)
    }

    /// Returns whether Solar builds any source, as the configured compiler or as the compiler of
    /// a restriction.
    pub fn uses_solar(&self) -> bool {
        self.is_solar()
            || self
                .compilation_restrictions
                .iter()
                .filter_map(|restriction| restriction.compiler.as_ref())
                .any(SolcReq::is_solar)
    }

    /// Returns the solc version, if any.
    pub fn solc_version(&self) -> Option<Version> {
        self.solc.as_ref().and_then(|solc| solc.try_version().ok())
    }

    /// Returns configured [Vyper] compiler.
    pub fn vyper_compiler(&self) -> Result<Option<Vyper>, SolcError> {
        // Only instantiate Vyper if there are any Vyper files in the project.
        if !self.project_paths::<VyperLanguage>().has_input_files() {
            return Ok(None);
        }
        let vyper = if let Some(path) = &self.vyper.path {
            Some(Vyper::new(path)?)
        } else {
            Vyper::new("vyper").ok()
        };
        Ok(vyper)
    }

    /// Returns configuration for a compiler to use when setting up a [Project].
    pub fn compiler(&self) -> Result<MultiCompiler, SolcError> {
        let restricted_solc = self
            .compilation_restrictions
            .iter()
            .filter_map(|restriction| restriction.compiler.as_ref())
            .filter_map(|solc| self.restriction_solc(solc).transpose())
            .collect::<Result<_, _>>()?;
        Ok(MultiCompiler {
            solc: Some(self.solc_compiler()?),
            vyper: self.vyper_compiler()?,
            restricted_solc,
        })
    }

    /// Returns configured [MultiCompilerSettings].
    pub fn compiler_settings(&self) -> Result<MultiCompilerSettings, SolcError> {
        Ok(MultiCompilerSettings { solc: self.solc_settings()?, vyper: self.vyper_settings()? })
    }

    /// Returns all configured remappings.
    pub fn get_all_remappings(&self) -> impl Iterator<Item = Remapping> + '_ {
        self.remappings.iter().map(|m| m.clone().into())
    }

    /// Returns project remappings with absolute aliases for relative external filesystem contexts.
    fn project_remappings(&self) -> Vec<Remapping> {
        let remappings = self.get_all_remappings().collect::<Vec<_>>();
        let mut adjusted = Vec::with_capacity(remappings.len());

        // External source unit names remain absolute in the compiler input, while configured
        // contexts are root-relative. Preserve the configured order and add an equivalent absolute
        // context immediately after each relative form so both the project resolver and compiler
        // select the same mapping.
        for remapping in &remappings {
            adjusted.push(remapping.clone());

            let Some(context) = remapping.context.as_deref() else { continue };
            if Path::new(context).is_absolute() {
                continue;
            }
            let Ok(context_path) = foundry_compilers::utils::normalize_solidity_import_path(
                &self.root,
                Path::new(context),
            ) else {
                continue;
            };
            // `normalize_solidity_import_path` returns a slash path on Windows. Convert it back to
            // a native path before it enters `ProjectBuilder`, which performs the one canonical
            // slash conversion for compiler source-unit names.
            #[cfg(windows)]
            let context_path = PathBuf::from_slash(context_path.to_string_lossy());
            if context_path.starts_with(&self.root) {
                continue;
            }
            let mut context_path = context_path.display().to_string();
            if context.ends_with(['/', '\\']) && !context_path.ends_with(['/', '\\']) {
                context_path.push(std::path::MAIN_SEPARATOR);
            }

            let mut absolute = remapping.clone();
            absolute.context = Some(context_path);
            if !remappings.contains(&absolute) && !adjusted.contains(&absolute) {
                adjusted.push(absolute);
            }
        }
        adjusted
    }

    /// Returns the remapping for the project's _src_ directory
    ///
    /// **Note:** this will add an additional `<src>/=<src path>` remapping here so imports that
    /// look like `import {Foo} from "src/Foo.sol";` are properly resolved.
    ///
    /// This is due the fact that `solc`'s VFS resolves [direct imports](https://docs.soliditylang.org/en/develop/path-resolution.html#direct-imports) that start with the source directory's name.
    pub fn get_source_dir_remapping(&self) -> Option<Remapping> {
        get_dir_remapping(&self.src)
    }

    /// Returns the remapping for the project's _test_ directory, but only if it exists
    pub fn get_test_dir_remapping(&self) -> Option<Remapping> {
        if self.root.join(&self.test).exists() { get_dir_remapping(&self.test) } else { None }
    }

    /// Returns the remapping for the project's _script_ directory, but only if it exists
    pub fn get_script_dir_remapping(&self) -> Option<Remapping> {
        if self.root.join(&self.script).exists() { get_dir_remapping(&self.script) } else { None }
    }

    /// Returns the `Optimizer` based on the configured settings
    ///
    /// Note: optimizer details can be set independently of `enabled`
    /// See also: <https://github.com/foundry-rs/foundry/issues/7689>
    /// and  <https://github.com/ethereum/solidity/blob/bbb7f58be026fdc51b0b4694a6f25c22a1425586/docs/using-the-compiler.rst?plain=1#L293-L294>
    pub fn optimizer(&self) -> Optimizer {
        Optimizer {
            enabled: self.optimizer,
            runs: self.optimizer_runs,
            // we always set the details because `enabled` is effectively a specific details profile
            // that can still be modified
            details: self.optimizer_details.clone(),
        }
    }

    /// returns the [`foundry_compilers::ConfigurableArtifacts`] for this config, that includes the
    /// `extra_output` fields
    pub fn configured_artifacts_handler(&self) -> ConfigurableArtifacts {
        let mut extra_output = self.extra_output.clone();

        // Sourcify verification requires solc metadata output. Since, it doesn't
        // affect the UX & performance of the compiler, output the metadata files
        // by default.
        // For more info see: <https://github.com/foundry-rs/foundry/issues/2795>
        // Metadata is not emitted as separate file because this breaks typechain support: <https://github.com/foundry-rs/foundry/issues/2969>
        if !extra_output.contains(&ContractOutputSelection::Metadata) {
            extra_output.push(ContractOutputSelection::Metadata);
        }

        ConfigurableArtifacts::new(extra_output, self.extra_output_files.iter().copied())
    }

    /// Parses all libraries in the form of
    /// `<file>:<lib>:<addr>`
    pub fn parsed_libraries(&self) -> Result<Libraries, SolcError> {
        Libraries::parse(&self.libraries)
    }

    /// Returns all configured libraries with applied remappings.
    pub fn libraries_with_remappings(&self) -> Result<Libraries, SolcError> {
        let paths: ProjectPathsConfig = self.project_paths();
        Ok(self.parsed_libraries()?.apply(|libs| paths.apply_lib_remappings(libs)))
    }

    /// Returns the configured `solc` `Settings` that includes:
    /// - all libraries
    /// - the optimizer (including details, if configured)
    /// - evm version
    pub fn solc_settings(&self) -> Result<SolcSettings, SolcError> {
        // By default if no targets are specifically selected the model checker uses all targets.
        // This might be too much here, so only enable assertion checks.
        // If users wish to enable all options they need to do so explicitly.
        let mut model_checker = self.model_checker.clone();
        if let Some(model_checker_settings) = &mut model_checker
            && model_checker_settings.targets.is_none()
        {
            model_checker_settings.targets = Some(vec![ModelCheckerTarget::Assert]);
        }

        // Keep configured addresses out of solc's input when linking is forbidden. Otherwise
        // solc consumes the link references, making actual dependencies invisible to the check.
        let mut libraries = self.libraries_with_remappings()?;
        if !self.allow_linked_libraries {
            libraries.libs.clear();
        }

        let mut settings = Settings {
            libraries,
            optimizer: self.optimizer(),
            evm_version: Some(self.evm_version),
            metadata: Some(SettingsMetadata {
                use_literal_content: Some(self.use_literal_content),
                bytecode_hash: Some(self.bytecode_hash),
                cbor_metadata: Some(self.cbor_metadata),
            }),
            debug: self.revert_strings.map(|revert_strings| DebuggingSettings {
                revert_strings: Some(revert_strings),
                // Not used.
                debug_info: Vec::new(),
            }),
            model_checker,
            // via_ssa_cfg implies via_ir only when via_ir is omitted, so we need to set both flags
            // to true if via_ssa_cfg is enabled.
            via_ir: Some(self.via_ir || self.via_ssa_cfg),
            via_ssa_cfg: Some(self.via_ssa_cfg),
            experimental: Some(self.experimental),
            // Not used.
            solar: None,
            // Not used.
            stop_after: None,
            // Set in project paths.
            remappings: Vec::new(),
            // Set with `with_extra_output` below.
            output_selection: Default::default(),
        }
        .with_extra_output(self.configured_artifacts_handler().output_selection());

        // We're keeping AST in `--build-info` for backwards compatibility with HardHat.
        if self.ast || (self.build_info && !self.build_info_without_ast) {
            settings = settings.with_ast();
        }

        let cli_settings =
            CliSettings { extra_args: self.extra_args.clone(), ..Default::default() };

        Ok(SolcSettings { settings, cli_settings })
    }

    /// Requests what internal call decoding reads from the artifacts: the `functionDebugData` of
    /// the creation and the runtime code, which lists the functions.
    ///
    /// The tables are small, but they change the compiler output selection, so the first run
    /// that needs them compiles the files it runs again.
    pub fn enable_internal_call_artifacts(&mut self) {
        for selection in INTERNAL_CALL_OUTPUT {
            if !self.extra_output.contains(&selection) {
                self.extra_output.push(selection);
            }
        }
    }

    /// Enables build infos for a debug run, which reads the compiled sources from them. Unless
    /// build infos were already enabled, they leave out the AST, which debug runs do not use.
    ///
    /// The compiler cache does not track build infos, so a cached build keeps the ones it wrote
    /// without the compiler input. Dynamic test linking rewrites test and script sources, which
    /// only the input holds, so the cache entries of the tests and scripts that such a build info
    /// built are removed then, and the next build compiles those files again. Other sources
    /// compile as they are on disk.
    pub fn enable_debug_build_info(&mut self) -> eyre::Result<()> {
        if self.build_info {
            return Ok(());
        }
        self.build_info = true;
        self.build_info_without_ast = true;
        if !self.dynamic_test_linking {
            return Ok(());
        }
        let paths = self.project_paths::<MultiCompilerLanguage>();
        let without_input = fs::read_dir(&paths.build_infos)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension().is_some_and(|extension| extension == "json")
                    && matches!(read_build_info_input::<Present>(path), Ok(None))
            })
            .filter_map(|path| Some(path.file_stem()?.to_str()?.to_string()))
            .collect::<HashSet<_>>();
        if without_input.is_empty() || !paths.cache.exists() {
            return Ok(());
        }
        let mut cache = serde_json::from_slice::<serde_json::Value>(&fs::read(&paths.cache)?)?;
        let Some(files) = cache.get_mut("files").and_then(|files| files.as_object_mut()) else {
            return Ok(());
        };
        fn values(value: &serde_json::Value) -> impl Iterator<Item = &serde_json::Value> {
            value.as_object().into_iter().flat_map(|map| map.values())
        }
        let len = files.len();
        files.retain(|file, entry| {
            let file = self.root.join(file);
            // Artifacts are keyed by contract, compiler version, and profile.
            !((file.starts_with(&self.test) || file.starts_with(&self.script))
                && values(&entry["artifacts"]).flat_map(values).flat_map(values).any(|artifact| {
                    artifact["build_id"].as_str().is_some_and(|id| without_input.contains(id))
                }))
        });
        if files.len() == len {
            return Ok(());
        }
        // A new file replaces the cache at once, so an interrupted write leaves no partial cache.
        let temp = paths.cache.with_extension("json.tmp");
        fs::write(&temp, serde_json::to_vec(&cache)?)
            .and_then(|()| fs::rename(&temp, &paths.cache))
            .wrap_err_with(|| format!("failed to write {}", paths.cache.display()))
    }

    /// Returns the configured [VyperSettings] that includes:
    /// - evm version
    pub fn vyper_settings(&self) -> Result<VyperSettings, SolcError> {
        // Let `opt_level` override `optimize` so child profiles can switch away from an
        // inherited optimization mode without sending both mutually exclusive settings to Vyper.
        let optimize = if self.vyper.opt_level.is_some() { None } else { self.vyper.optimize };

        Ok(VyperSettings {
            evm_version: Some(self.evm_version),
            optimize,
            opt_level: self.vyper.opt_level,
            bytecode_metadata: None,
            // TODO: We don't yet have a way to deserialize other outputs correctly, so request only
            // those for now. It should be enough to run tests and deploy contracts.
            output_selection: OutputSelection::common_output_selection([
                "abi".to_string(),
                "evm.bytecode".to_string(),
                "evm.deployedBytecode".to_string(),
            ]),
            search_paths: None,
            experimental_codegen: self.vyper.experimental_codegen,
            debug: self.vyper.debug,
            enable_decimals: self.vyper.enable_decimals,
            venom_experimental: self.vyper.venom_experimental,
            venom: self.vyper.venom.clone(),
        })
    }
}

/// Variants for selecting the [`Solc`] instance
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SolcReq {
    /// Requires a specific solc version, that's either already installed (via `svm`) or will be
    /// auto installed (via `svm`)
    Version(Version),
    /// Requires an exact Solar release, written as `solar:<version>`.
    ///
    /// Uses the release installed in `~/.foundry/solar/<version>`, and otherwise downloads and
    /// verifies it.
    Solar(
        #[serde(
            serialize_with = "serialize_solar_req",
            deserialize_with = "deserialize_solar_req"
        )]
        Version,
    ),
    /// Path to an existing local solc installation, or an executable name on `PATH`.
    Local(PathBuf),
}

fn serialize_solar_req<S: Serializer>(version: &Version, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(&format_args!("solar:{version}"))
}

fn deserialize_solar_req<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Version, D::Error> {
    let req = String::deserialize(deserializer)?;
    parse_solar_pin(&req).ok_or_else(|| de::Error::custom("not a Solar pin"))
}

/// Parses `solar:<version>`, which must name a downloadable release that reports its Solar
/// version, so 0.2.0 or later without pre-release or build metadata.
fn parse_solar_pin(req: &str) -> Option<Version> {
    let version = Version::parse(req.strip_prefix("solar:")?).ok()?;
    (version >= Version::new(0, 2, 0) && version.pre.is_empty() && version.build.is_empty())
        .then_some(version)
}

/// Returns whether a restriction's `compiler` selects solc releases: `solc` or a version.
fn restriction_selects_solc_releases(solc: &SolcReq) -> bool {
    matches!(solc, SolcReq::Version(_)) || *solc == SolcReq::Local("solc".into())
}

/// Returns what identifies the compiler a restriction names, without installing it: the end of
/// the build metadata of its versions, or [`SVM_BUILD`] for solc releases.
fn restriction_build(solc: &SolcReq) -> Result<BuildMetadata, SolcError> {
    let build = match solc {
        _ if restriction_selects_solc_releases(solc) => SVM_BUILD.to_string(),
        SolcReq::Solar(version) => format!("solar.{version}"),
        SolcReq::Version(_) | SolcReq::Local(_) => solc.try_version()?.build.to_string(),
    };
    if let SolcReq::Local(path) = solc
        && build.is_empty()
    {
        return Err(SolcError::msg(format!(
            "compiler {} in `compilation_restrictions` must report build metadata, which tells \
             it apart from solc releases",
            path.display()
        )));
    }
    BuildMetadata::new(&build).map_err(SolcError::msg)
}

fn resolve_solc_path(solc: &Path) -> Result<PathBuf, SolcError> {
    if solc.is_file() {
        Ok(solc.to_path_buf())
    } else if solc.to_str().is_some_and(|solc| solc.starts_with("solar:")) {
        Err(SolcError::msg(format!(
            "invalid Solar pin {solc:?}, expected `solar:<version>` naming a release 0.2.0 or \
             later, without pre-release or build metadata"
        )))
    } else {
        which::which(solc).map_err(|_| SolcError::msg(format!("`solc` {solc:?} does not exist")))
    }
}

impl SolcReq {
    /// Tries to get the solc version from the `SolcReq`
    ///
    /// If the `SolcReq` is a `Version` it will return the version, if it's a path to a binary it
    /// will try to get the version from the binary. A Solar pin returns the version of the
    /// installed release, and never downloads it.
    pub fn try_version(&self) -> Result<Version, SolcError> {
        match self {
            Self::Version(version) => Ok(version.clone()),
            Self::Solar(version) => Solc::find_installed_solar(version)
                .map(|solar| solar.version)
                .ok_or_else(|| SolcError::msg(format!("solar {version} is not installed"))),
            Self::Local(path) => Solc::new(resolve_solc_path(path)?).map(|solc| solc.version),
        }
    }

    /// Returns whether this is Solar, either a Solar pin or an executable that reports a Solar
    /// version.
    pub fn is_solar(&self) -> bool {
        matches!(self, Self::Solar(_))
            || self.try_version().is_ok_and(|version| version.build.as_str().contains("solar"))
    }
}

impl<T: AsRef<str>> From<T> for SolcReq {
    fn from(s: T) -> Self {
        let s = s.as_ref();
        if let Ok(v) = Version::from_str(s) {
            Self::Version(v)
        } else if let Some(v) = parse_solar_pin(s) {
            Self::Solar(v)
        } else {
            Self::Local(s.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;
    use tempfile::tempdir;

    #[test]
    fn project_remappings_alias_relative_filesystem_contexts_in_place() {
        let root = tempdir().unwrap();
        let project = root.path().join("project");
        fs::create_dir(&project).unwrap();
        let internal_dependency = project.join("dependency");
        fs::create_dir(&internal_dependency).unwrap();
        let dependency = root.path().join("dependency");
        let absolute_dependency = root.path().join("absolute-dependency");
        fs::create_dir(&dependency).unwrap();
        fs::create_dir(&absolute_dependency).unwrap();

        let global_before = Remapping {
            context: None,
            name: "global-before/".into(),
            path: "lib/global-before/".into(),
        };
        let relative = Remapping {
            context: Some(format!("../dependency{}", std::path::MAIN_SEPARATOR)),
            name: "relative/".into(),
            path: "lib/relative/".into(),
        };
        let absolute = Remapping {
            context: Some(format!(
                "{}{}",
                absolute_dependency.display(),
                std::path::MAIN_SEPARATOR
            )),
            name: "absolute/".into(),
            path: "lib/absolute/".into(),
        };
        let missing = Remapping {
            context: Some(format!("missing{}", std::path::MAIN_SEPARATOR)),
            name: "missing/".into(),
            path: "lib/missing/".into(),
        };
        let global_after = Remapping {
            context: None,
            name: "global-after/".into(),
            path: "lib/global-after/".into(),
        };
        let internal = Remapping {
            context: Some(format!("dependency{}", std::path::MAIN_SEPARATOR)),
            name: "internal/".into(),
            path: "lib/internal/".into(),
        };
        let mut config = Config::with_root(&project);
        config.remappings = [
            global_before.clone(),
            internal.clone(),
            relative.clone(),
            absolute.clone(),
            missing.clone(),
            global_after.clone(),
        ]
        .map(Into::into)
        .into();

        let mut absolute_alias = relative.clone();
        let absolute_context = config.root.parent().unwrap().join("dependency");
        #[cfg(windows)]
        let absolute_context = PathBuf::from_slash(absolute_context.to_string_lossy());
        let mut absolute_context = absolute_context.display().to_string();
        absolute_context.push(std::path::MAIN_SEPARATOR);
        absolute_alias.context = Some(absolute_context);
        assert_eq!(
            config.project_remappings(),
            vec![
                global_before,
                internal,
                relative,
                absolute_alias,
                absolute,
                missing,
                global_after
            ]
        );
    }
}
