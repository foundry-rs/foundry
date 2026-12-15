use alloy_json_abi::Function;
use clap::Parser;
use eyre::{Result, ensure};
use foundry_common::{
    TestFilter, TestFunctionKind,
    fs::{canonicalize_path, normalize_path},
};
use foundry_compilers::{
    ArtifactOutput, ConfigurableArtifacts, FileFilter, ProjectCompileOutput, ProjectPathsConfig,
    compilers::multi::MultiCompilerParser, resolver::GraphEdges, utils::source_name,
};
use foundry_config::{Config, filter::GlobMatcher};
use itertools::Itertools;
use semver::Version;
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashSet},
    fmt,
    path::{Path, PathBuf},
};

/// A failed test persisted for `forge test --rerun`.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RerunFailure {
    /// The test suite identifier (`path:contract_name`).
    pub contract: String,
    /// The test signature or invariant predicate name.
    pub test: String,
}

impl RerunFailure {
    fn script(&self, paths: &ProjectPathsConfig) -> Option<(&Path, &str)> {
        let (source, suite) = self.contract.rsplit_once(':')?;
        let path = Path::new(source);
        paths.is_script(path).then_some((path, suite))
    }
}

/// Persisted `forge test --rerun` failures.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RerunFailures {
    pub version: u8,
    pub failures: Vec<RerunFailure>,
    /// A filtered build may omit both suffixes from a script's suite name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    scripts: BTreeMap<String, ScriptArtifact>,
}

/// Identifies an imported contract independently of the other jobs in the build.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct ScriptArtifact {
    name: String,
    version: Version,
    profile: String,
    /// Prefer an input known to build this script when a job has several importers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    input: Option<PathBuf>,
}

impl ScriptArtifact {
    fn job(&self) -> (&Version, &str) {
        (&self.version, &self.profile)
    }

    fn unavailable(&self, target: impl fmt::Display) -> eyre::Report {
        let Self { version, profile, .. } = self;
        eyre::eyre!("Cannot rerun {target} with compiler {version} and profile {profile}")
    }
}

impl RerunFailures {
    pub(super) const fn new(failures: Vec<RerunFailure>) -> Self {
        Self { version: 1, failures, scripts: BTreeMap::new() }
    }

    /// Read the original contract name from the artifact map, including on a cache hit.
    pub(super) fn record_scripts(
        &mut self,
        output: &ProjectCompileOutput,
        paths: &ProjectPathsConfig,
    ) {
        for failure in self.failures.iter().dedup_by(|a, b| a.contract == b.contract) {
            let Some((source, suite)) = failure.script(paths) else { continue };
            let path = paths.root.join(source);
            if let Ok((name, job)) = script_artifacts(output, &path, &paths.root)
                .filter_map(|(name, actual, job)| (actual == suite).then_some((name, job)))
                .all_equal_value()
            {
                let input = output
                    .graph()
                    .input_importers(&path)
                    .find(|root| (root.version, root.profile) == job)
                    .and_then(|root| root.path.strip_prefix(&paths.root).ok())
                    .map(Path::to_owned);
                let artifact = ScriptArtifact {
                    name: name.to_owned(),
                    version: job.0.clone(),
                    profile: job.1.to_owned(),
                    input,
                };
                self.scripts.insert(failure.contract.clone(), artifact);
            }
        }
    }
}

/// Original contract name, displayed suite and compiler job, including cache hits.
fn script_artifacts<'a>(
    output: &'a ProjectCompileOutput,
    path: &'a Path,
    root: &Path,
) -> impl Iterator<Item = (&'a str, String, (&'a Version, &'a str))> {
    // Coverage strips the project root from artifact keys before running tests.
    let source = source_name(path, root);
    [output.cached_artifacts(), output.compiled_artifacts()]
        .into_iter()
        .filter_map(move |artifacts| artifacts.get(path).or_else(|| artifacts.get(source)))
        .flatten()
        .flat_map(|(name, files)| {
            files.iter().filter_map(move |file| {
                let suite = ConfigurableArtifacts::contract_name(&file.file)?;
                Some((name.as_str(), suite, (&file.version, file.profile.as_str())))
            })
        })
}

/// The filter to use during testing.
///
/// See also `FileFilter`.
#[derive(Clone, Default, Parser)]
#[command(next_help_heading = "Test filtering")]
pub struct FilterArgs {
    /// Only run test functions matching the specified regex pattern.
    #[arg(long = "match-test", visible_alias = "mt", value_name = "REGEX")]
    pub test_pattern: Option<regex::Regex>,

    /// Only run test functions that do not match the specified regex pattern.
    #[arg(long = "no-match-test", visible_alias = "nmt", value_name = "REGEX")]
    pub test_pattern_inverse: Option<regex::Regex>,

    /// Only run tests in contracts matching the specified regex pattern.
    #[arg(long = "match-contract", visible_alias = "mc", value_name = "REGEX")]
    pub contract_pattern: Option<regex::Regex>,

    /// Only run tests in contracts that do not match the specified regex pattern.
    #[arg(long = "no-match-contract", visible_alias = "nmc", value_name = "REGEX")]
    pub contract_pattern_inverse: Option<regex::Regex>,

    /// Only run tests in source files matching the specified glob pattern.
    #[arg(long = "match-path", visible_alias = "mp", value_name = "GLOB")]
    pub path_pattern: Option<GlobMatcher>,

    /// Only run tests in source files that do not match the specified glob pattern.
    #[arg(
        id = "no-match-path",
        long = "no-match-path",
        visible_alias = "nmp",
        value_name = "GLOB"
    )]
    pub path_pattern_inverse: Option<GlobMatcher>,

    /// Only show coverage for files that do not match the specified regex pattern.
    #[arg(long = "no-match-coverage", visible_alias = "nmco", value_name = "REGEX")]
    pub coverage_pattern_inverse: Option<regex::Regex>,
}

impl FilterArgs {
    /// Returns true if the filter is empty.
    pub const fn is_empty(&self) -> bool {
        self.test_pattern.is_none()
            && self.test_pattern_inverse.is_none()
            && self.contract_pattern.is_none()
            && self.contract_pattern_inverse.is_none()
            && self.path_pattern.is_none()
            && self.path_pattern_inverse.is_none()
    }

    /// Merges the set filter globs with the config's values
    pub fn merge_with_config(mut self, config: &Config) -> ProjectPathsAwareFilter {
        self.test_pattern =
            self.test_pattern.or_else(|| config.test_pattern.clone().map(Into::into));
        self.test_pattern_inverse = self
            .test_pattern_inverse
            .or_else(|| config.test_pattern_inverse.clone().map(Into::into));
        self.contract_pattern =
            self.contract_pattern.or_else(|| config.contract_pattern.clone().map(Into::into));
        self.contract_pattern_inverse = self
            .contract_pattern_inverse
            .or_else(|| config.contract_pattern_inverse.clone().map(Into::into));
        self.path_pattern =
            self.path_pattern.or_else(|| config.path_pattern.clone().map(Into::into));
        self.path_pattern_inverse = self
            .path_pattern_inverse
            .or_else(|| config.path_pattern_inverse.clone().map(Into::into));
        self.coverage_pattern_inverse = self
            .coverage_pattern_inverse
            .or_else(|| config.coverage_pattern_inverse.clone().map(Into::into));
        ProjectPathsAwareFilter {
            args_filter: self,
            paths: config.project_paths(),
            rerun_failures: None,
            has_selection_override: config.has_test_selection_override(),
            external_compiler_roots: config
                .external_compilers
                .iter()
                .flat_map(|compiler| &compiler.roots)
                // External artifacts use canonical source paths, including through symlink roots.
                .map(|root| {
                    let path = config.root.join(root);
                    canonicalize_path(&path).unwrap_or_else(|_| normalize_path(&path))
                })
                .collect(),
        }
    }

    /// Returns all patterns as `(flag, pattern)` pairs.
    fn patterns(&self) -> [(&'static str, Option<&str>); 7] {
        [
            ("match-test", self.test_pattern.as_ref().map(|r| r.as_str())),
            ("no-match-test", self.test_pattern_inverse.as_ref().map(|r| r.as_str())),
            ("match-contract", self.contract_pattern.as_ref().map(|r| r.as_str())),
            ("no-match-contract", self.contract_pattern_inverse.as_ref().map(|r| r.as_str())),
            ("match-path", self.path_pattern.as_ref().map(|g| g.as_str())),
            ("no-match-path", self.path_pattern_inverse.as_ref().map(|g| g.as_str())),
            ("no-match-coverage", self.coverage_pattern_inverse.as_ref().map(|r| r.as_str())),
        ]
    }
}

impl fmt::Debug for FilterArgs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = f.debug_struct("FilterArgs");
        for (name, pattern) in self.patterns() {
            s.field(name, &pattern);
        }
        s.finish_non_exhaustive()
    }
}

impl FileFilter for FilterArgs {
    /// Returns true if the file regex pattern match the `file`
    ///
    /// If no file regex is set this returns true by default
    fn is_match(&self, file: &Path) -> bool {
        self.matches_path(file)
    }
}

impl TestFilter for FilterArgs {
    fn matches_test(&self, test_signature: &str) -> bool {
        self.test_pattern.as_ref().is_none_or(|re| re.is_match(test_signature))
            && self.test_pattern_inverse.as_ref().is_none_or(|re| !re.is_match(test_signature))
    }

    fn matches_contract(&self, contract_name: &str) -> bool {
        self.contract_pattern.as_ref().is_none_or(|re| re.is_match(contract_name))
            && self.contract_pattern_inverse.as_ref().is_none_or(|re| !re.is_match(contract_name))
    }

    fn matches_path(&self, path: &Path) -> bool {
        self.path_pattern.as_ref().is_none_or(|g| g.is_match(path))
            && self.path_pattern_inverse.as_ref().is_none_or(|g| !g.is_match(path))
    }
}

impl fmt::Display for FilterArgs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (name, pattern) in self.patterns() {
            if let Some(pattern) = pattern {
                writeln!(f, "\t{name}: `{pattern}`")?;
            }
        }
        Ok(())
    }
}

/// A filter that combines all command line arguments and the paths of the current projects
#[derive(Clone, Debug)]
pub struct ProjectPathsAwareFilter {
    args_filter: FilterArgs,
    paths: ProjectPathsConfig,
    pub(super) rerun_failures: Option<RerunFailures>,
    /// Captured at selection time because tests can change the process environment.
    pub(super) has_selection_override: bool,
    external_compiler_roots: Vec<PathBuf>,
}

impl ProjectPathsAwareFilter {
    /// Returns true if the filter is empty.
    pub const fn is_empty(&self) -> bool {
        self.args_filter.is_empty()
    }

    /// Returns the CLI arguments.
    pub const fn args(&self) -> &FilterArgs {
        &self.args_filter
    }

    /// Returns the CLI arguments mutably.
    pub const fn args_mut(&mut self) -> &mut FilterArgs {
        &mut self.args_filter
    }

    /// Returns the project paths.
    pub const fn paths(&self) -> &ProjectPathsConfig {
        &self.paths
    }

    /// Sets exact contract/test pairs persisted by `forge test --rerun`.
    pub fn set_rerun_failures(&mut self, failures: Vec<RerunFailure>) {
        self.rerun_failures = Some(RerunFailures::new(failures));
    }

    /// Returns exact contract/test pairs persisted by `forge test --rerun`.
    pub fn rerun_failures(&self) -> Option<&[RerunFailure]> {
        self.rerun_failures.as_ref().map(|f| f.failures.as_slice())
    }

    /// Scripts selected for rerun, including legacy records without compiler metadata.
    pub(super) fn rerun_scripts(&self) -> impl Iterator<Item = &Path> {
        self.rerun_failures().into_iter().flatten().filter_map(|failure| {
            let (path, suite) = failure.script(&self.paths)?;
            (self.matches_path(path)
                && self.matches_contract(suite)
                && self.matches_test(&failure.test))
            .then_some(path)
        })
    }

    /// Bind saved script identities to this compilation's suite names. ABI discovery and the
    /// filtered build can assign different names to the same artifact.
    pub(super) fn for_output(&self, output: &ProjectCompileOutput) -> Result<Cow<'_, Self>> {
        let mut filter = Cow::Borrowed(self);
        let Some(record) = &self.rerun_failures else { return Ok(filter) };
        for (i, failure) in record.failures.iter().enumerate() {
            let Some((source, suite)) = failure.script(&self.paths) else { continue };
            if !self.args_filter.matches_path(source) {
                continue;
            }
            let path = self.paths.root.join(source);
            let saved = record.scripts.get(&failure.contract);
            let name = saved.map_or_else(|| suite.split('.').next().unwrap_or(suite), |s| &s.name);
            let mut files = script_artifacts(output, &path, &self.paths.root)
                .filter_map(|(contract, actual, job)| (contract == name).then_some((actual, job)));
            // A removed or renamed contract is stale, like a renamed test.
            let Some((first, job)) = files.next() else { continue };
            let actual = if let Some(saved) = saved {
                std::iter::once((first, job))
                    .chain(files)
                    .find_map(|(suite, job)| (job == saved.job()).then_some(suite))
                    .ok_or_else(|| saved.unavailable(&failure.contract))?
            } else if name != suite {
                ensure!(
                    first == suite || files.any(|(actual, _)| actual == suite),
                    "Cannot rerun {}. Run the original test selection again to record the compiler version and profile.",
                    failure.contract
                );
                continue;
            } else {
                ensure!(
                    files.all(|(_, other)| other == job),
                    "Ambiguous script failure {}. Run the original test selection again to record the compiler version and profile.",
                    failure.contract
                );
                first
            };
            if actual != suite
                && let Some(rerun) = &mut filter.to_mut().rerun_failures
            {
                rerun.failures[i].contract = format!("{}:{actual}", source.display());
            }
        }
        Ok(filter)
    }

    /// Select a root for each required version and compiler profile.
    pub(super) fn retain_script_roots(
        &self,
        graph: &GraphEdges<MultiCompilerParser>,
        sources: &BTreeSet<PathBuf>,
        files: &mut BTreeSet<PathBuf>,
        targets: BTreeMap<(bool, PathBuf), BTreeSet<String>>,
    ) -> Result<()> {
        let by_contract = self.args_filter.contract_pattern.is_some()
            || self.args_filter.contract_pattern_inverse.is_some();
        let mut jobs = BTreeMap::<_, BTreeMap<_, _>>::new();
        if !by_contract && let Some(record) = &self.rerun_failures {
            for (suite, job) in &record.scripts {
                if let Some((file, _)) = suite.rsplit_once(':') {
                    let builds = jobs.entry(self.paths.root.join(file)).or_default();
                    builds.insert(job.job(), job);
                }
            }
        }
        // Only a root from the original selection covers all builds of a script.
        // Resolve qualified jobs first so single builds can reuse their roots.
        let skip_covered = !by_contract && self.rerun_failures.is_none();
        let mut added = BTreeSet::<&Path>::new();
        'targets: for ((_, target), profiles) in targets {
            let saved = jobs.get(&target);
            let mut roots = BTreeMap::new();
            for root in graph.input_importers(&target).filter(|root| sources.contains(root.path)) {
                let selected = files.contains(root.path);
                if skip_covered && selected {
                    continue 'targets;
                }
                let key = (root.version, root.profile);
                let preferred =
                    saved.and_then(|jobs| jobs.get(&key)).and_then(|job| job.input.as_deref());
                let relative = source_name(root.path, &self.paths.root);
                let selected = selected || added.contains(root.path);
                let rank = (!selected, preferred != Some(relative), root.depth, root.path);
                let best = roots.entry(key).or_insert(rank);
                *best = (*best).min(rank);
            }
            if let Some(saved) = saved {
                for (key, job) in saved {
                    let &(.., path) =
                        roots.get(key).ok_or_else(|| job.unavailable(target.display()))?;
                    added.insert(path);
                }
                continue;
            }

            let mut versions = HashSet::new();
            for ((version, _), (.., path)) in
                roots.extract_if(.., |(_, p), _| profiles.contains(*p))
            {
                added.insert(path);
                versions.insert(version);
            }
            // An unqualified script needs just one root. A qualified name may need
            // a second version or profile to retain its suffix in the filtered build.
            let needs_profile = !sources.contains(&target) && profiles.len() <= 1;
            let companion = roots
                .into_iter()
                .filter_map(|((version, _), rank)| {
                    let needs_version = versions.len() == 1 && !versions.contains(version);
                    (needs_version || needs_profile).then_some((!needs_version, rank))
                })
                .min();
            if let Some((_, (.., root))) = companion {
                added.insert(root);
            }
        }
        files.extend(added.into_iter().map(Path::to_owned));
        Ok(())
    }

    fn matches_rerun_contract(&self, failure_contract: &str, contract_id: &str) -> bool {
        if failure_contract == contract_id {
            return true;
        }
        let (Some((failure_path, failure_name)), Some((contract_path, contract_name))) =
            (failure_contract.rsplit_once(':'), contract_id.rsplit_once(':'))
        else {
            return false;
        };
        if failure_name != contract_name {
            return false;
        }

        let normalize = |path: &str| {
            let path = Path::new(path);
            if let Ok(path) = path.strip_prefix(&self.paths.root) {
                return path.to_path_buf();
            }
            if path.is_absolute()
                && let Ok(root) = canonicalize_path(&self.paths.root)
                && let Ok(path) = canonicalize_path(path)
                && let Ok(path) = path.strip_prefix(root)
            {
                return path.to_path_buf();
            }
            path.to_path_buf()
        };
        normalize(failure_path) == normalize(contract_path)
    }

    /// Returns whether `path` matches the CLI path filters and lies inside the project root,
    /// outside its libraries and `node_modules`, but in none of the roots that test discovery
    /// runs.
    pub fn is_outside_test_roots(&self, path: &Path) -> bool {
        let relative_path = path.strip_prefix(&self.paths.root).unwrap_or(path);
        let path = normalize_path(&self.paths.root.join(path));
        self.args_filter.matches_path(relative_path)
            && path.strip_prefix(&self.paths.root).is_ok_and(|project_path| {
                !project_path.components().any(|component| component.as_os_str() == "node_modules")
            })
            && !self.paths.has_library_ancestor(&path)
            && !self.is_in_test_roots(&path)
    }

    /// Returns whether the normalized absolute `path` is under a root that test discovery runs.
    fn is_in_test_roots(&self, path: &Path) -> bool {
        [&self.paths.sources, &self.paths.tests, &self.paths.scripts]
            .into_iter()
            .chain(&self.external_compiler_roots)
            .any(|dir| path.starts_with(self.paths.root.join(dir)))
    }
}

impl FileFilter for ProjectPathsAwareFilter {
    /// Returns true if the file regex pattern match the `file`
    ///
    /// If no file regex is set this returns true by default
    fn is_match(&self, mut file: &Path) -> bool {
        file = file.strip_prefix(&self.paths.root).unwrap_or(file);
        self.args_filter.is_match(file)
    }
}

impl TestFilter for ProjectPathsAwareFilter {
    fn matches_test(&self, test_signature: &str) -> bool {
        self.args_filter.matches_test(test_signature)
    }

    fn matches_contract(&self, contract_name: &str) -> bool {
        self.args_filter.matches_contract(contract_name)
    }

    fn matches_path(&self, path: &Path) -> bool {
        let relative_path = path.strip_prefix(&self.paths.root).unwrap_or(path);
        if !self.args_filter.matches_path(relative_path) {
            return false;
        }

        // Imported dependencies are compiled too, but only project files may run as test suites.
        // Normalize `..` without resolving links, which the compiler's walker preserves.
        let path = normalize_path(&self.paths.root.join(path));
        self.is_in_test_roots(&path) && !self.paths.has_library_ancestor(&path)
    }

    fn matches_test_function_kind_in_contract(
        &self,
        contract_id: &str,
        func: &Function,
        kind: TestFunctionKind,
    ) -> bool {
        let signature = func.signature();
        if !kind.is_any_test() || !self.args_filter.matches_test(&signature) {
            return false;
        }
        let Some(failures) = self.rerun_failures() else { return true };
        let name = signature.split('(').next().unwrap_or(&signature);
        failures.iter().any(|failure| {
            self.matches_rerun_contract(&failure.contract, contract_id)
                && (failure.test == signature || failure.test == name)
        })
    }
}

impl fmt::Display for ProjectPathsAwareFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.args_filter.fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use foundry_config::ExternalCompiler;

    #[cfg(unix)]
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn only_matches_configured_project_paths() {
        let root = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let mut config = Config::with_root(root.path());
        config.src = "contracts".into();
        config.test = external.path().into();
        config.script = "tasks".into();
        config.libs = vec!["contracts/vendor".into(), "lib".into()];
        config.external_compilers.push(ExternalCompiler {
            id: "fixture".into(),
            command: "adapter".into(),
            args: Vec::new(),
            roots: vec!["native".into(), "lib".into()],
            settings: Default::default(),
        });
        let config = config.sanitized();
        let filter = FilterArgs::default().merge_with_config(&config);

        for (path, expected) in [
            ("contracts/Source.sol", true),
            ("tasks/Script.sol", true),
            ("contracts/../tasks/Script.sol", true),
            ("contracts/../node_modules/Dependency.sol", false),
            ("contracts-other/Dependency.sol", false),
            ("contracts/vendor/Dependency.sol", false),
            ("node_modules/Dependency.sol", false),
            ("Dependency.sol", false),
            ("src/Source.sol", false),
            ("test/Test.sol", false),
            ("script/Script.sol", false),
            ("native/Counter.fe", true),
            ("native/Counter.sol", true),
            ("native-other/Counter.fe", false),
            ("native/../dependency/Counter.fe", false),
            ("lib/Counter.fe", false),
            ("contracts/../lib/Counter.fe", false),
        ] {
            assert_eq!(filter.matches_path(Path::new(path)), expected, "{path}");
            assert_eq!(filter.matches_path(&config.root.join(path)), expected, "{path}");
        }
        assert!(filter.matches_path(&config.test.join("Test.sol")));
    }

    #[cfg(unix)]
    #[test]
    fn matches_external_artifacts_through_symlinked_roots() {
        let root = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        fs::write(external.path().join("Counter.fe"), "").unwrap();
        symlink(external.path(), root.path().join("native")).unwrap();
        let mut config = Config::with_root(root.path());
        config.external_compilers.push(ExternalCompiler {
            id: "fixture".into(),
            command: "adapter".into(),
            args: Vec::new(),
            roots: vec!["native".into()],
            settings: Default::default(),
        });
        let config = config.sanitized();
        let filter = FilterArgs::default().merge_with_config(&config);
        let source = canonicalize_path(root.path().join("native/Counter.fe")).unwrap();

        assert!(filter.matches_path(&source));
    }
}
