use alloy_json_abi::Function;
use clap::Parser;
use eyre::Result;
use foundry_common::{
    TestFilter, TestFunctionKind,
    fs::{canonicalize_path, normalize_path},
    sh_warn,
};
use foundry_compilers::{
    ArtifactId, ArtifactOutput, ConfigurableArtifacts, FileFilter, Graph, Project,
    ProjectCompileOutput, ProjectPathsConfig, artifacts::Source,
    compilers::multi::MultiCompilerParser, resolver::GraphEdges, utils::source_name,
};
use foundry_config::{Config, filter::GlobMatcher};
use itertools::Itertools;
use semver::Version;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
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

    fn has_input(&self, graph: &GraphEdges<MultiCompilerParser>, path: &Path) -> bool {
        input_importers(graph, path).any(|(_, job, _)| job == self.job())
    }

    fn unavailable(&self, target: impl fmt::Display) -> eyre::Report {
        let Self { version, profile, .. } = self;
        eyre::eyre!("Cannot rerun {target} with compiler {version} and profile {profile}")
    }
}

/// Visit the closest compilation inputs first, including a script compiled directly.
fn input_importers<'a>(
    graph: &'a GraphEdges<MultiCompilerParser>,
    file: &Path,
) -> impl Iterator<Item = (&'a Path, (&'a Version, &'a str), usize)> {
    let mut queue = VecDeque::new();
    if graph.contains(file) {
        queue.push_back((graph.node_path(graph.node_id(file)), 0));
    }
    let mut seen = HashSet::new();
    std::iter::from_fn(move || {
        while let Some((path, depth)) = queue.pop_front() {
            if seen.insert(path) {
                queue.extend(graph.importers(path).into_iter().map(|p| (p, depth + 1)));
                if let Some(job) = graph.input_job(graph.node_id(path)) {
                    return Some((path, job, depth));
                }
            }
        }
        None
    })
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
                let input = input_importers(output.graph(), &path)
                    .filter(|(_, candidate, _)| *candidate == job)
                    .min_by_key(|(path, _, depth)| (*depth, *path))
                    .and_then(|(path, _, _)| path.strip_prefix(&paths.root).ok())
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

    pub(super) fn has_script_jobs(&self) -> bool {
        !self.scripts.is_empty()
    }
}

/// Legacy records only have the display name, which may include a version and profile.
fn original_name<'a>(suite: &'a str, saved: Option<&'a ScriptArtifact>) -> &'a str {
    saved.map_or_else(|| suite.split('.').next().unwrap_or(suite), |s| &s.name)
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
    ConfigurableArtifacts::contract_name(&file).expect("artifact file has a name")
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
            selected_scripts: None,
            skipped_coverage: Vec::new(),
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
    /// Scripts selected by contract name during discovery, before suffixes can change.
    selected_scripts: Option<Vec<ArtifactId>>,
    /// Standalone failures that only coverage can retry.
    skipped_coverage: Vec<(RerunFailure, ScriptArtifact)>,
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

    /// An imported script can lose its profile suffix when built on its own.
    fn matches_script(&self, suite: &str, job: (&Version, &str)) -> bool {
        let matches = |pattern: &regex::Regex| {
            pattern.is_match(suite)
                || pattern.is_match(&suite_name(original_name(suite, None), job, false, true))
        };
        self.args_filter.contract_pattern.as_ref().is_none_or(matches)
            && !self.args_filter.contract_pattern_inverse.as_ref().is_some_and(matches)
    }

    /// Apply contract filters to recorded names once. A filtered build can drop a
    /// suite's version or profile suffix, but the exact failure pairs still apply.
    pub(super) fn select_rerun_failures(&mut self, mut record: RerunFailures) {
        record.failures.retain(|failure| {
            failure.contract.rsplit_once(':').is_some_and(|(source, suite)| {
                self.matches_path(Path::new(source))
                    && match record.scripts.get(&failure.contract) {
                        Some(saved) => self.matches_script(suite, saved.job()),
                        None => self.matches_contract(suite),
                    }
            })
        });
        self.rerun_failures = Some(record);
    }

    /// A legacy record has no compiler job. Resolve it from the current imports.
    fn script_jobs(&self) -> impl Iterator<Item = (&Path, &RerunFailure, Option<&ScriptArtifact>)> {
        self.rerun_failures.iter().flat_map(|record| {
            record.failures.iter().filter_map(|failure| {
                let (path, _) = failure.script(&self.paths)?;
                Some((path, failure, record.scripts.get(&failure.contract)))
            })
        })
    }

    /// Check missing inputs using the saved names when there is no ABI to match.
    pub(super) fn rerun_scripts(&self) -> impl Iterator<Item = (&Path, Option<&Path>)> {
        self.script_jobs().filter_map(|(path, failure, saved)| {
            let input = saved.and_then(|job| job.input.as_deref());
            (input == Some(path) || self.matches_test(&failure.test)).then_some((path, input))
        })
    }

    /// Restore recorded versions before ABI discovery. With a positive path filter,
    /// also recover importers without compiling unrelated tests.
    pub(super) fn add_script_inputs(
        &self,
        project: &Project,
        versions: &mut HashMap<PathBuf, Version>,
        sources: &mut BTreeSet<PathBuf>,
        candidates: BTreeSet<PathBuf>,
    ) -> Result<()> {
        let scripts = self
            .script_jobs()
            .dedup_by(|a, b| a.1.contract == b.1.contract)
            .map(|(source, _, job)| (self.paths.root.join(source), job))
            .collect::<Vec<_>>();
        if scripts.is_empty() {
            return Ok(());
        }

        // Intersect persisted paths with the current inputs before reading them.
        let preferred = scripts
            .iter()
            .filter_map(|(_, job)| {
                let path = self.paths.root.join((*job)?.input.as_ref()?);
                (sources.contains(&path) || candidates.contains(&path)).then_some(path)
            })
            .collect::<BTreeSet<_>>();
        let graph = Graph::<MultiCompilerParser>::resolve_sources(
            &project.paths,
            Source::read_all(&preferred)?,
        )?;
        for (script, saved) in &scripts {
            if let Some(job) = saved
                && let Some(input) = &job.input
                && let Some(path) = preferred.get(&self.paths.root.join(input))
                && let Some(&root) = graph.files().get(path)
                && graph.node_ids(root).any(|id| graph.node(id).path() == script)
            {
                versions.insert(path.clone(), job.version.clone());
                sources.insert(path.clone());
            }
        }
        if candidates.is_subset(sources) {
            return Ok(());
        }

        // A saved importer can move or change profile. Only search the remaining
        // tests for scripts that still need an input, including legacy records.
        let graph = graph.into_sources_with_versions(project, versions)?.edges;
        let missing = scripts
            .into_iter()
            .filter_map(|(path, saved)| {
                (!saved.is_some_and(|job| job.has_input(&graph, &path))).then_some(path)
            })
            .collect::<HashSet<_>>();
        if !missing.is_empty() {
            let graph = Graph::<MultiCompilerParser>::resolve_sources(
                &project.paths,
                Source::read_all(candidates.difference(sources))?,
            )?;
            for (idx, node) in graph.input_nodes().enumerate() {
                if graph.all_imported_nodes(idx).any(|id| missing.contains(graph.node(id).path())) {
                    sources.insert(node.path().to_owned());
                }
            }
        }
        Ok(())
    }

    /// Match saved test names against the current ABI before validating their jobs.
    pub(super) fn select_test_jobs(&mut self, output: &ProjectCompileOutput) {
        let Some(record) = &mut self.rerun_failures else { return };
        let graph = output.graph();
        record.failures.retain(|failure| {
            let Some((source, suite)) = failure.script(&self.paths) else { return true };
            let path = self.paths.root.join(source);
            let saved = record.scripts.get(&failure.contract);
            // The failure file usually stores a bare name, while test filters match signatures.
            let name = original_name(suite, saved);
            if let Some(abi) = output.find(&path, name).and_then(|artifact| artifact.abi.as_ref()) {
                let test = &failure.test;
                let matches = if test.contains('(') {
                    self.args_filter.matches_test(test)
                } else {
                    abi.function(test).is_some_and(|functions| {
                        functions.iter().any(|f| self.args_filter.matches_test(&f.signature()))
                    })
                };
                if !matches {
                    return false;
                }
            } else if graph.contains(&path)
                || !path.is_file()
                || self
                    .args_filter
                    .test_pattern_inverse
                    .as_ref()
                    .is_some_and(|re| re.is_match(&failure.test))
            {
                return false;
            }
            // A script can be a normal test input when the project roots overlap.
            if let Some(job) = saved
                && job.input.as_deref() == Some(source)
                && !graph.is_input_file(&path)
                && !job.has_input(graph, &path)
            {
                self.skipped_coverage.push((failure.clone(), job.clone()));
                return false;
            }
            true
        });
    }

    pub(super) const fn skipped_coverage(&self) -> bool {
        !self.skipped_coverage.is_empty()
    }

    /// A test build may shorten Deploy.prod to Deploy, which is already the
    /// standalone coverage suite. Restore the imported suite's key before merging.
    pub(super) fn restore_coverage(&self, record: &mut RerunFailures) {
        for (failure, job) in &self.skipped_coverage {
            let key = &failure.contract;
            if let Some(current) = record.scripts.get(key)
                && current.job() != job.job()
            {
                let name = suite_name(
                    &current.name,
                    current.job(),
                    current.version != job.version,
                    current.profile != job.profile,
                );
                let (path, _) = key.rsplit_once(':').unwrap();
                let new_key = format!("{path}:{name}");
                let current = record.scripts.remove(key).unwrap();
                record.scripts.insert(new_key.clone(), current);
                for f in &mut record.failures {
                    if f.contract == *key {
                        f.contract.clone_from(&new_key);
                    }
                }
            }
            record.scripts.insert(key.clone(), job.clone());
            record.failures.push(failure.clone());
        }
    }

    /// Bind saved script identities to this compilation's suite names. ABI discovery and the
    /// filtered build can assign different names to the same artifact.
    pub(super) fn bind_script_jobs(&mut self, output: &ProjectCompileOutput) -> Result<()> {
        let Some(record) = &mut self.rerun_failures else { return Ok(()) };
        let mut jobs = BTreeMap::new();
        let mut stale = Vec::new();
        record.failures.retain_mut(|failure| {
            let Some((source, suite)) = failure.script(&self.paths) else { return true };
            let path = self.paths.root.join(source);
            let saved = record.scripts.get(&failure.contract);
            let name = original_name(suite, saved);
            let mut files = script_artifacts(output, &path, &self.paths.root)
                .filter(|(contract, ..)| *contract == name)
                .peekable();
            // A removed or renamed contract is stale, like a renamed test.
            if files.peek().is_none() {
                return false;
            }
            let mut matches = files
                .filter(|(_, actual, job)| {
                    if let Some(saved) = saved {
                        return saved.job() == *job;
                    }
                    // A legacy name may have lost a suffix on a filtered or cached build.
                    name == suite || actual == suite || [(false, true), (true, false), (true, true)]
                        .into_iter()
                        .any(|(version, profile)| suite_name(name, *job, version, profile) == suite)
                })
                .filter(|(_, _, job)| {
                    input_importers(output.graph(), &path).any(|(_, candidate, _)| candidate == *job)
                });
            let Ok((_, actual, (version, profile))) = matches.all_equal_value() else {
                let error = if let Some(saved) = saved {
                    saved.unavailable(&failure.contract)
                } else {
                    eyre::eyre!("Ambiguous script failure {}. Run the original test selection again to record the compiler version and profile.", failure.contract)
                };
                stale.push(error);
                return false;
            };
            let job = saved.cloned().unwrap_or_else(|| ScriptArtifact {
                name: name.to_owned(),
                version: version.clone(),
                profile: profile.to_owned(),
                input: None,
            });
            if actual != suite {
                failure.contract = format!("{}:{actual}", source.display());
            }
            jobs.insert(failure.contract.clone(), job);
            true
        });
        record.scripts = jobs;
        for error in stale {
            if record.failures.is_empty() {
                return Err(error);
            }
            sh_warn!("Skipping stale failure. {error}")?;
        }
        Ok(())
    }

    /// Compile one input per selected script job. The display name can change when
    /// other jobs are omitted, so never compile an extra root just to keep a suffix.
    pub(super) fn retain_script_roots(
        &mut self,
        graph: &GraphEdges<MultiCompilerParser>,
        files: &mut BTreeSet<PathBuf>,
        mut targets: Vec<ArtifactId>,
    ) -> HashMap<PathBuf, Version> {
        // Select shared roots for multi-job scripts before single builds can reuse them.
        targets.sort_by(|a, b| {
            (!a.name.contains('.'), &a.source).cmp(&(!b.name.contains('.'), &b.source))
        });
        let by_contract = self.args_filter.contract_pattern.is_some()
            || self.args_filter.contract_pattern_inverse.is_some();
        let mut versions = HashMap::new();
        for target in &targets {
            let path = self.paths.root.join(&target.source);
            let job = (&target.version, target.profile.as_str());
            let preferred = self
                .rerun_failures
                .as_ref()
                .and_then(|record| record.scripts.get(&target.identifier()))
                .and_then(|saved| saved.input.as_deref());
            let root = input_importers(graph, &path)
                .filter(|(_, candidate, _)| *candidate == job)
                .min_by_key(|(path, _, depth)| {
                    (
                        !files.contains(*path),
                        preferred != Some(source_name(path, &self.paths.root)),
                        *depth,
                        *path,
                    )
                });
            if let Some((root, _, _)) = root {
                // Ordinary tests already selected as roots keep normal version resolution.
                if files.insert(root.to_owned()) || self.rerun_failures.is_some() || by_contract {
                    versions.insert(root.to_owned(), target.version.clone());
                }
            }
        }
        if self.rerun_failures.is_none() && by_contract {
            self.selected_scripts = Some(targets);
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

    fn matches_artifact(&self, id: &ArtifactId) -> bool {
        if self.paths.is_script(&id.source) {
            if let Some(record) = &self.rerun_failures
                && record.has_script_jobs()
            {
                // Cached and freshly compiled jobs can have identical display names.
                return record
                    .scripts
                    .get(&id.identifier())
                    .is_some_and(|saved| saved.job() == (&id.version, id.profile.as_str()));
            }
            if !self.paths.is_test(&id.source)
                && !self.paths.root.join(&id.source).starts_with(&self.paths.sources)
            {
                let Some(selected) = &self.selected_scripts else {
                    return self.matches_script(&id.name, (&id.version, &id.profile));
                };
                return selected.iter().any(|target| {
                    target.source == id.source
                        && target.version == id.version
                        && target.profile == id.profile
                        && original_name(&target.name, None) == original_name(&id.name, None)
                });
            }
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
