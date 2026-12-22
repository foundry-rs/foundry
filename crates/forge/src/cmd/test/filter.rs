use crate::multi_runner::DeployableContracts;
use alloy_json_abi::Function;
use clap::Parser;
use eyre::Result;
use foundry_common::{
    TestFilter, TestFunctionKind,
    external_compiler::is_builtin_compiler_source,
    fs::{canonicalize_path, normalize_path},
    get_contract_name,
};
use foundry_compilers::{
    ArtifactId, ArtifactOutput, ConfigurableArtifacts, FileFilter, ProjectCompileOutput,
    ProjectPathsConfig, compilers::multi::MultiCompilerParser, resolver::GraphEdges,
    utils::source_name,
};
use foundry_config::{Config, InlineConfig, NatSpec, filter::GlobMatcher};
use itertools::Itertools;
use semver::Version;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
};

mod rerun;

pub(super) use rerun::RerunFailures;

pub(super) type InputVersions = HashMap<PathBuf, Version>;

/// A failed test persisted for `forge test --rerun`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct RerunFailure {
    /// The test suite identifier (`path:contract_name`).
    pub contract: String,
    /// The test signature or invariant predicate name.
    pub test: String,
}

/// Display names may include compiler version and profile suffixes.
fn original_name(suite: &str) -> &str {
    suite.split('.').next().unwrap_or(suite)
}

/// Recreate a suite name with the same suffixes as the artifact writer.
fn suite_name(
    name: &str,
    (version, profile): (&Version, &str),
    with_version: bool,
    with_profile: bool,
) -> String {
    let file =
        ConfigurableArtifacts::output_file_name(name, version, profile, with_version, with_profile);
    ConfigurableArtifacts::contract_name(&file).unwrap_or_else(|| name.to_owned())
}

/// Follow reverse imports through intermediate roots, nearest first.
fn input_importers<'a>(
    graph: &'a GraphEdges<MultiCompilerParser>,
    file: &Path,
    job: (&'a Version, &'a str),
) -> impl Iterator<Item = (&'a Path, usize)> {
    let start = graph.contains(file).then(|| (graph.node_path(graph.node_id(file)), 0));
    let mut queue = VecDeque::from_iter(start);
    let mut seen = HashSet::new();
    std::iter::from_fn(move || {
        while let Some((path, depth)) = queue.pop_front() {
            if seen.insert(path) {
                queue.extend(graph.importers(path).into_iter().map(|p| (p, depth + 1)));
                if graph.input_job(graph.node_id(path)) == Some(job) {
                    return Some((path, depth));
                }
            }
        }
        None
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
            && !self.has_contract_filter()
            && self.path_pattern.is_none()
            && self.path_pattern_inverse.is_none()
    }

    /// Returns whether either contract pattern is set.
    pub(super) const fn has_contract_filter(&self) -> bool {
        self.contract_pattern.is_some() || self.contract_pattern_inverse.is_some()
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
            rerun_by_contract: HashMap::new(),
            selected_scripts: None,
            script_names: HashMap::new(),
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
    rerun_failures: Option<RerunFailures>,
    /// Group by bare contract name so absolute paths and shortened script IDs still match.
    rerun_by_contract: HashMap<String, Vec<usize>>,
    /// Scripts selected by contract name during discovery, before suffixes can change.
    selected_scripts: Option<Vec<SelectedScript>>,
    /// Artifact paths whose cached names lack compiler suffixes.
    script_names: HashMap<PathBuf, String>,
    /// Captured at selection time because tests can change the process environment.
    pub(super) has_selection_override: bool,
    external_compiler_roots: Vec<PathBuf>,
}

impl ProjectPathsAwareFilter {
    /// Returns true if the filter is empty.
    pub const fn is_empty(&self) -> bool {
        !self.is_rerun() && self.args_filter.is_empty()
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
        self.set_rerun_record(RerunFailures { failures, ..Default::default() });
    }

    pub(super) fn set_rerun_record(&mut self, record: RerunFailures) {
        // Allocate one index key per adjacent group of failures.
        let failures = &record.failures;
        let index = &mut self.rerun_by_contract;
        index.clear();
        let mut start = 0;
        for group in failures.chunk_by(|a, b| a.contract == b.contract) {
            let name = original_name(get_contract_name(&group[0].contract));
            index.entry(name.to_owned()).or_default().extend(start..start + group.len());
            start += group.len();
        }
        self.rerun_failures = Some(record);
    }

    /// Returns exact contract/test pairs persisted by `forge test --rerun`.
    pub fn rerun_failures(&self) -> Option<&[RerunFailure]> {
        self.rerun_failures.as_ref().map(|record| record.failures.as_slice())
    }

    pub(in crate::cmd) const fn is_rerun(&self) -> bool {
        self.rerun_failures.is_some()
    }

    /// Imported scripts in the failure record, including ones excluded by path filters.
    fn rerun_scripts(&self) -> impl Iterator<Item = &Path> {
        self.rerun_failures()
            .into_iter()
            .flatten()
            .filter_map(|f| f.contract.rsplit_once(':').map(|(path, _)| path))
            .dedup()
            .map(Path::new)
            .filter(|path| self.script_only(path))
    }

    /// The importer of a selected script can be outside --match-path.
    pub(super) fn reruns_scripts(&self) -> bool {
        self.rerun_scripts().any(|path| self.matches_path(path))
    }

    /// Script inputs outside both discovery roots are only built directly by coverage.
    fn script_only(&self, path: &Path) -> bool {
        self.paths.is_script(path)
            && is_builtin_compiler_source(path)
            && !self.paths.is_test(path)
            && !self.paths.root.join(path).starts_with(&self.paths.sources)
    }

    /// Rerun paths can be absolute, and even excluded scripts can match a contract
    /// pattern after a filtered build drops their suffix.
    pub(super) fn needs_mutation_replay(&self, contracts: &DeployableContracts) -> bool {
        self.is_rerun()
            || (self.args().has_contract_filter()
                && contracts.keys().any(|id| self.script_only(&id.source)))
    }

    /// Keep the discovery name even if a filtered build shortens the suite.
    fn selected_name<'a>(
        &'a self,
        source: &Path,
        suite: &'a str,
        (version, profile): (&Version, &str),
    ) -> Option<&'a str> {
        let Some(targets) = &self.selected_scripts else { return Some(suite) };
        let key = (source, original_name(suite), profile);
        let selected = targets
            .iter()
            .filter(|target| {
                script_key(&target.id) == key
                    && (!target.exact_version || &target.id.version == version)
            })
            .min_by_key(|target| &target.id.version != version)?;
        // Several discovery versions can collapse to a different compiler. Keep the
        // displayed name unless the original filter requires a discovery suffix.
        if &selected.id.version != version && self.matches_contract(suite) {
            return Some(suite);
        }
        Some(&selected.id.name)
    }

    /// Separate builds can cache different jobs as `Deploy.json` in different directories.
    /// Restore the compiler suffixes before the runner groups results by suite name.
    pub(super) fn resolve_script_names(
        &mut self,
        output: &ProjectCompileOutput,
        inline: &mut Arc<InlineConfig>,
        mutation: bool,
    ) -> Result<()> {
        let root = &self.paths.root;
        self.script_names.clear();
        let mut aliases = HashMap::<_, Vec<_>>::new();
        let compiled = output.compiled_artifacts();
        for (path, contracts) in output.cached_artifacts() {
            if compiled.is_empty() && contracts.values().all(|cached| cached.len() < 2) {
                continue;
            }
            let source = source_name(path, root);
            let path = root.join(source);
            let fresh = compiled.get(&path).or_else(|| compiled.get(source));
            for (name, cached) in contracts {
                let extra = fresh.and_then(|m| m.get(name)).map_or(&[][..], Vec::as_slice);
                if cached.len() + extra.len() < 2 {
                    continue;
                }
                let files = extra.iter().chain(cached);
                // Direct inputs can omit their primary profile. For imports, a full build
                // can cache `Deploy` alongside `Deploy.prod` from ABI discovery.
                if output.graph().is_input_file(&path)
                    && files.clone().map(|f| f.file.file_stem()).all_unique()
                {
                    continue;
                }
                if !self.paths.is_script(&path) {
                    break;
                }
                let jobs = files
                    .filter(|file| {
                        let job = (&file.version, file.profile.as_str());
                        // A fresh mutation worker also emits suffixes for excluded jobs.
                        (mutation || self.selected_name(source, name, job).is_some())
                            && input_importers(output.graph(), &path, job).next().is_some()
                    })
                    .collect_vec();
                let versions = !jobs.iter().map(|f| &f.version).all_equal();
                let profiles = !jobs.iter().map(|f| &f.profile).all_equal();
                if !versions && !profiles {
                    continue;
                }
                for file in jobs {
                    let job = (&file.version, file.profile.as_str());
                    let suite = suite_name(name, job, versions, profiles);
                    if let Some(old) = ConfigurableArtifacts::contract_name(&file.file)
                        && old != suite
                    {
                        let contract = format!("{}:{old}", source.display());
                        aliases
                            .entry(contract)
                            .or_default()
                            .push(format!("{}:{suite}", source.display()));
                        self.script_names.insert(file.file.clone(), suite);
                    }
                }
            }
        }
        // Inline config is keyed by the original artifact identifier.
        if !aliases.is_empty() {
            for mut spec in NatSpec::parse(output, root) {
                if let Some(names) = aliases.get(&spec.contract) {
                    for name in names {
                        spec.contract.clone_from(name);
                        Arc::make_mut(inline).insert(&spec)?;
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn resolve_id(&self, mut id: ArtifactId) -> ArtifactId {
        if let Some(name) = self.script_names.get(&id.path) {
            id.name.clone_from(name);
        }
        id
    }

    pub(super) fn resolve_suites(&self, contracts: &mut DeployableContracts) {
        if !self.script_names.is_empty() {
            let renamed = contracts
                .extract_if(.., |id, _| self.script_names.contains_key(&id.path))
                .map(|(id, contract)| (self.resolve_id(id), contract))
                .collect_vec();
            contracts.extend(renamed);
        }
    }

    /// Compile one input per selected script job. The display name can change when
    /// other jobs are omitted, so never compile an extra root just to keep a suffix.
    pub(super) fn retain_script_roots(
        &mut self,
        graph: &GraphEdges<MultiCompilerParser>,
        files: &mut BTreeSet<PathBuf>,
        mut targets: Vec<ArtifactId>,
        excluded: &[ArtifactId],
    ) -> InputVersions {
        // Select shared roots for multi-job scripts before single builds can reuse them.
        targets.sort_by(|a, b| {
            (!a.name.contains('.'), &a.source).cmp(&(!b.name.contains('.'), &b.source))
        });
        // A version suffix can come from a different profile. Only constrain versions
        // when the contract filter excluded another build within this profile.
        let excluded = excluded.iter().map(script_key).collect::<HashSet<_>>();
        self.selected_scripts =
            self.args().has_contract_filter().then(|| Vec::with_capacity(targets.len()));
        let mut versions = InputVersions::new();
        for id in targets {
            let exact_version = excluded.contains(&script_key(&id));
            let path = self.paths.root.join(&id.source);
            let job = (&id.version, id.profile.as_str());
            let root = input_importers(graph, &path, job)
                .min_by_key(|(path, depth)| (!files.contains(*path), *depth, *path));
            // An existing root can switch compilers after filtering. Pin it only if the
            // selected script would reject a different version.
            if let Some((root, _)) = root
                && (files.insert(root.to_owned()) || exact_version)
            {
                versions.insert(root.to_owned(), id.version.clone());
            }
            if let Some(scripts) = &mut self.selected_scripts {
                scripts.push(SelectedScript { id, exact_version });
            }
        }
        versions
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
            // A filtered script build can drop a suffix. Keep two explicit suffixes distinct.
            let shortened = failure_name == original_name(contract_name)
                || contract_name == original_name(failure_name);
            if !shortened || !self.paths.is_script(Path::new(contract_path)) {
                return false;
            }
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

    fn matches_artifact(&self, id: &ArtifactId) -> bool {
        let job = (&id.version, id.profile.as_str());
        if let Some(record) = &self.rerun_failures
            && !record.scripts.is_empty()
            && self.script_only(&id.source)
        {
            return record.scripts.get(&id.identifier()).is_some_and(|saved| saved.job() == job);
        }
        if self.selected_scripts.is_some() && self.script_only(&id.source) {
            return self.selected_name(&id.source, &id.name, job).is_some();
        }
        self.matches_contract(&id.name)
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
        let name = original_name(get_contract_name(contract_id));
        let Some(indices) = self.rerun_by_contract.get(name) else { return false };
        indices.iter().any(|&i| {
            let failure = &failures[i];
            (failure.test == signature || failure.test == func.name)
                && self.matches_rerun_contract(&failure.contract, contract_id)
        })
    }
}

impl fmt::Display for ProjectPathsAwareFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.args_filter.fmt(f)
    }
}

#[derive(Clone, Debug)]
struct SelectedScript {
    id: ArtifactId,
    exact_version: bool,
}

fn script_key(id: &ArtifactId) -> (&Path, &str, &str) {
    (&id.source, original_name(&id.name), &id.profile)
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
