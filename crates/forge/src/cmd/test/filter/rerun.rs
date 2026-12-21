//! Recover failed script builds and bind them to the suites in each compilation.

use super::{
    ArtifactId, ArtifactOutput, ConfigurableArtifacts, FilterArgs, Function, InputVersions,
    MultiCompilerParser, ProjectCompileOutput, ProjectPathsAwareFilter, RerunFailure, TestFilter,
    input_importers, original_name, source_name, suite_name,
};
use eyre::Result;
use foundry_common::{fs, get_contract_name, sh_warn};
use foundry_compilers::{
    ArtifactFile, Graph, Project,
    artifacts::{ConfigurableContractArtifact, Source},
};
use foundry_config::Config;
use itertools::Itertools;
use regex::Regex;
use semver::Version;
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::OnceLock,
};

/// Persisted `forge test --rerun` failures.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(in crate::cmd::test) struct RerunFailures {
    pub version: u8,
    pub failures: Vec<RerunFailure>,
    /// A filtered build may omit both suffixes from a script's suite name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    scripts: BTreeMap<String, ScriptArtifact>,
}

/// Group script tests once. A filtered build can change the suite key but not
/// which signatures failed. Keep the public flat view for mutation and debugging.
#[derive(Clone, Debug, Default)]
pub(super) struct RerunPlan {
    ordinary: Vec<RerunFailure>,
    scripts: BTreeMap<String, ScriptTarget>,
    script_pattern: Option<regex::Regex>,
    pairs: OnceLock<Vec<RerunFailure>>,
    by_contract: OnceLock<HashMap<String, Vec<usize>>>,
    /// Standalone builds deferred until the next coverage rerun.
    deferred: RerunFailures,
}

#[derive(Clone, Debug, Default)]
struct ScriptTarget {
    job: Option<ScriptArtifact>,
    tests: BTreeSet<String>,
}

impl RerunPlan {
    fn job(&self, contract: &str) -> Option<&ScriptArtifact> {
        self.scripts.get(contract)?.job.as_ref()
    }

    fn matches_signature(&self, args: &FilterArgs, signature: &str) -> bool {
        args.matches_test(signature)
            && self.script_pattern.as_ref().is_none_or(|p| p.is_match(signature))
    }

    /// Older records have bare function names. Keep all selected overloads for that job.
    fn signatures<'a>(
        &self,
        filter: &FilterArgs,
        test: &str,
        files: impl Iterator<Item = &'a ScriptFile>,
    ) -> impl Iterator<Item = String> {
        files
            .filter_map(move |file| file.artifact.abi.as_ref()?.function(test))
            .flatten()
            .map(Function::signature)
            .filter(move |signature| self.matches_signature(filter, signature))
    }

    /// Without an artifact, a bare name might still match an excluded build.
    fn keep_test<'a>(
        &self,
        args: &FilterArgs,
        test: &str,
        files: impl Iterator<Item = &'a ScriptFile>,
    ) -> bool {
        let mut files = files.peekable();
        test.contains('(')
            || files.peek().is_none()
            || self.signatures(args, test, files).next().is_some()
    }

    fn failures(&self) -> &[RerunFailure] {
        if self.scripts.is_empty() {
            return &self.ordinary;
        }
        self.pairs.get_or_init(|| {
            let mut pairs = self.ordinary.clone();
            for (contract, target) in &self.scripts {
                for test in &target.tests {
                    pairs.push(RerunFailure { contract: contract.clone(), test: test.clone() });
                }
            }
            pairs
        })
    }

    /// Group by bare contract name so absolute and relative paths share a lookup.
    fn ordinary_for_contract(&self, contract_id: &str) -> impl Iterator<Item = &RerunFailure> {
        let failures = &self.ordinary;
        let by_contract = self.by_contract.get_or_init(|| {
            (0..failures.len()).into_group_map_by(|&i| {
                original_name(get_contract_name(&failures[i].contract)).to_owned()
            })
        });
        let name = original_name(get_contract_name(contract_id));
        by_contract.get(name).into_iter().flatten().map(move |&i| &failures[i])
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::cmd::test) enum ScriptPhase {
    Discovery,
    Final,
}

type ScriptFile = ArtifactFile<ConfigurableContractArtifact>;

enum ScriptBuild<'a> {
    Bound(String, ScriptArtifact, &'a ScriptFile),
    Missing,
    Ambiguous,
}

/// Identifies an imported contract independently of the other jobs in the build.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct ScriptArtifact {
    version: Version,
    profile: String,
    /// Prefer an input known to build this script when a job has several importers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) input: Option<PathBuf>,
    /// Name matched during discovery if the final build dropped a suffix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    selected_as: Option<String>,
}

impl ScriptArtifact {
    pub(super) fn job(&self) -> (&Version, &str) {
        (&self.version, &self.profile)
    }
}

impl ScriptTarget {
    /// Only infer a compiler hint when the suffix is not itself a profile name.
    /// The resolved job still has to match the recorded suite.
    fn version_hint(&self, project: &Project, suite: &str) -> Option<Version> {
        if let Some(job) = &self.job {
            return Some(job.version.clone());
        }
        let (_, suffix) = suite.split_once('.')?;
        if project.settings_profiles().any(|(name, _)| name == suffix) {
            return None;
        }
        suffix.split('.').take(3).join(".").parse().ok()
    }

    /// A legacy suite may identify the job by either or both filename suffixes.
    fn matches_job(&self, suite: &str, job: (&Version, &str)) -> bool {
        if let Some(saved) = &self.job {
            return saved.job() == job;
        }
        let name = original_name(suite);
        name == suite
            || [(false, true), (true, false), (true, true)]
                .into_iter()
                .any(|(v, p)| suite_name(name, job, v, p) == suite)
    }

    /// Check the job even if an importer was renamed. Isolate each candidate so an
    /// unrelated excluded root with incompatible settings cannot affect the result.
    fn has_excluded_importer(
        &self,
        project: &Project,
        graph: &Graph<MultiCompilerParser>,
        script: &Path,
        suite: &str,
    ) -> Result<bool> {
        let Some(&script_id) = graph.files().get(script) else { return Ok(false) };
        let version = self.version_hint(project, suite);
        for (id, input) in graph.input_nodes().enumerate() {
            if graph.node_ids(id).contains(&script_id)
                && let Some((version, profile)) =
                    input_job(project, input.unpack(), version.as_ref())?
                && self.matches_job(suite, (&version, &profile))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl Default for RerunFailures {
    fn default() -> Self {
        Self { version: 1, failures: Vec::new(), scripts: BTreeMap::new() }
    }
}

fn input_graph<'a>(
    project: &Project,
    paths: impl IntoIterator<Item = &'a PathBuf>,
) -> Result<Graph<MultiCompilerParser>> {
    Ok(Graph::resolve_sources(&project.paths, Source::read_all(paths)?)?)
}

/// Resolve an isolated input without compiling it. Other excluded roots may
/// have unrelated compiler or settings conflicts.
fn input_job(
    project: &Project,
    (path, source): (&Path, &Source),
    version: Option<&Version>,
) -> Result<Option<(Version, String)>> {
    let versions = version.into_iter().map(|v| (path.to_owned(), v.clone())).collect();
    let graph = Graph::resolve_sources(&project.paths, [(path.to_owned(), source.clone())].into())?;
    let Ok(resolved) = graph.into_sources_with_versions(project, &versions) else {
        return Ok(None);
    };
    Ok(resolved.edges.input_job(0).map(|(v, p)| (v.clone(), p.to_owned())))
}

/// Coverage strips the project root from artifact keys before running tests.
fn script_files<'a>(
    output: &'a ProjectCompileOutput,
    path: &Path,
    root: &Path,
    suite: &str,
) -> impl Iterator<Item = &'a ScriptFile> + Clone + use<'a> {
    let name = original_name(suite);
    let source = source_name(path, root);
    [output.compiled_artifacts(), output.cached_artifacts()]
        .map(|artifacts| artifacts.get(path).or_else(|| artifacts.get(source))?.get(name))
        .into_iter()
        .flatten()
        .flatten()
}

impl FilterArgs {
    /// Replace the test pattern with the last run's failures before merging config defaults.
    pub(in crate::cmd::test) fn load_rerun(&mut self, config: &Config) -> Option<RerunFailures> {
        self.test_pattern = None;
        let path = &config.test_failures_file;
        let filter = fs::read_to_string(path).ok()?;
        let Ok(record) = serde_json::from_str::<RerunFailures>(&filter) else {
            // Legacy format: a plain regex.
            self.test_pattern = Regex::new(&filter)
                .inspect_err(|e| _ = sh_warn!("failed to parse test filter from {path:?}: {e}"))
                .ok();
            return None;
        };
        if record.failures.is_empty() {
            return None;
        }
        let pattern = record.failures.iter().map(|failure| regex::escape(&failure.test)).join("|");
        self.test_pattern = Regex::new(&pattern).ok();
        Some(record)
    }
}

impl ProjectPathsAwareFilter {
    /// Sets exact contract/test pairs persisted by `forge test --rerun`.
    pub fn set_rerun_failures(&mut self, failures: Vec<RerunFailure>) {
        self.rerun_failures = Some(RerunPlan { ordinary: failures, ..Default::default() });
    }

    /// Returns exact contract/test pairs persisted by `forge test --rerun`.
    pub fn rerun_failures(&self) -> Option<&[RerunFailure]> {
        self.rerun_failures.as_ref().map(RerunPlan::failures)
    }

    /// Apply contract filters to recorded names once. A filtered build can drop a
    /// suite's version or profile suffix, but the exact failure pairs still apply.
    pub(in crate::cmd::test) fn select_rerun_failures(
        &mut self,
        record: RerunFailures,
        pattern: Option<&regex::Regex>,
    ) {
        let mut plan = RerunPlan { script_pattern: pattern.cloned(), ..Default::default() };
        for failure in record.failures {
            let Some((source, suite)) = failure.contract.rsplit_once(':') else { continue };
            let source = Path::new(source);
            let saved = record.scripts.get(&failure.contract);
            let name = saved.and_then(|job| job.selected_as.as_deref()).unwrap_or(suite);
            if !self.matches_contract(name) {
                continue;
            }
            // Ordinary reruns override --mt. Only scripts need explicit signature
            // filtering before checking for missing inputs. Bare names wait for ABI.
            if !self.script_only(source) {
                plan.ordinary.push(failure);
                continue;
            }
            if !self.matches_path(source)
                || (failure.test.contains('(')
                    && !plan.matches_signature(self.args(), &failure.test))
            {
                continue;
            }
            let source = source_name(source, &self.paths.root);
            let target = plan
                .scripts
                .entry(format!("{}:{suite}", source.display()))
                .or_insert_with(|| ScriptTarget { job: saved.cloned(), ..Default::default() });
            target.tests.insert(failure.test);
        }
        self.rerun_failures = Some(plan);
    }

    pub(in crate::cmd) fn has_script_targets(&self) -> bool {
        self.rerun_failures.as_ref().is_some_and(|plan| !plan.scripts.is_empty())
    }

    /// Recover only the roots that can build the requested scripts. A positive path
    /// pattern selects suites. Never restore skipped files or excluded test roots.
    pub(in crate::cmd::test) fn add_script_inputs(
        &self,
        project: &Project,
        sources: &mut BTreeSet<PathBuf>,
        omitted: &mut BTreeSet<PathBuf>,
    ) -> Result<InputVersions> {
        let root = &self.paths.root;
        let Some(plan) = &self.rerun_failures else { return Ok(InputVersions::new()) };
        let skipped = |p: &Path| project.sparse_output.as_ref().is_some_and(|s| !s.is_match(p));
        let inverse = self.args().path_pattern_inverse.as_ref();
        let candidates = omitted
            .extract_if(.., |p| {
                self.args().path_pattern.is_some()
                    && !skipped(p)
                    && inverse.is_none_or(|g| !g.is_match(source_name(p, root)))
            })
            .collect::<BTreeSet<_>>();
        omitted.extend(sources.extract_if(.., |p| skipped(p)));

        let mut scripts = Vec::with_capacity(plan.scripts.len());
        let mut preferred = HashMap::<_, Vec<_>>::new();
        for (contract, target) in &plan.scripts {
            let Some((source, suite)) = contract.rsplit_once(':') else { continue };
            let script = root.join(source);
            if skipped(&script) {
                continue;
            }
            // Only read saved paths that are still project inputs.
            if let Some(job) = &target.job
                && let Some(input) = job.input.as_ref().map(|path| root.join(path))
                && (sources.contains(&input) || candidates.contains(&input))
            {
                preferred.entry(input).or_default().push((script.clone(), &job.version));
            }
            scripts.push((script, suite, target));
        }
        let mut versions = InputVersions::new();
        let mut graph = input_graph(project, preferred.keys())?;
        // Drop former importers before resolving potentially unavailable compilers.
        for (i, input) in graph.input_nodes().enumerate() {
            if let Some((_, version)) = preferred[input.path()].iter().find(|(path, _)| {
                graph.files().get(path).is_some_and(|id| graph.node_ids(i).contains(id))
            }) {
                versions.insert(input.path().to_owned(), (*version).clone());
            }
        }
        if preferred.len() != versions.len() {
            graph = input_graph(project, versions.keys())?;
        }
        let edges = graph.into_sources_with_versions(project, &versions)?.edges;
        // A saved input can now build another profile. Recover each job from the current graph.
        versions.clear();
        let mut missing = HashMap::<_, Vec<_>>::new();
        for (path, suite, target) in scripts {
            if let Some(job) = &target.job
                && let Some((input, _)) =
                    input_importers(&edges, &path, job.job()).min_by_key(|(p, depth)| {
                        (Some(source_name(p, root)) != job.input.as_deref(), *depth, *p)
                    })
            {
                versions.insert(input.to_owned(), job.version.clone());
                continue;
            }
            let profile = target.job.as_ref().map(|j| j.profile.as_str());
            let hint = target.version_hint(project, suite).map(|v| (v, profile));
            // A legacy script without a hint still needs an importer.
            missing.entry(path).or_default().extend(hint);
        }
        sources.extend(versions.keys().cloned());
        if missing.is_empty() {
            return Ok(versions);
        }
        let inputs = sources.union(&candidates).filter(|p| !versions.contains_key(*p));
        let graph = input_graph(project, inputs)?;
        let mut alternatives = BTreeMap::<_, Vec<_>>::new();
        for (i, node) in graph.input_nodes().enumerate() {
            let mut jobs =
                graph.nodes(i).filter_map(|n| missing.get_key_value(n.path())).peekable();
            if jobs.peek().is_none() {
                continue;
            }
            sources.insert(node.path().to_owned());
            let hints = jobs
                .flat_map(|(path, hints)| hints.iter().map(move |(v, p)| (path, v, *p)))
                .collect_vec();
            if let Ok(version) = hints.iter().map(|(_, v, _)| *v).all_equal_value() {
                versions.insert(node.path().to_owned(), version.clone());
                continue;
            }
            // Renamed importers may still cover different jobs in the same profile.
            // Probe only conflicting hints, using the compiler's own compatibility checks.
            for (path, version, profile) in hints {
                if let Some((v, p)) = input_job(project, node.unpack(), Some(version))?
                    && v == *version
                    && profile.is_none_or(|name| name == p)
                {
                    alternatives.entry((path, version, profile)).or_default().push(node.path());
                }
            }
        }
        // Reserve constrained inputs first and reuse a compatible root when possible.
        for ((_, version, _), inputs) in
            alternatives.into_iter().sorted_by_key(|(_, paths)| paths.len())
        {
            if inputs.iter().any(|path| versions.get(*path) == Some(version)) {
                continue;
            }
            if let Some(path) = inputs.into_iter().find(|path| !versions.contains_key(*path)) {
                versions.insert(path.to_owned(), version.clone());
            }
        }
        Ok(versions)
    }

    /// Distinguish a removed import from an excluded importer without compiling excluded files.
    pub(in crate::cmd) fn check_excluded_inputs(
        &self,
        project: &Project,
        output: &ProjectCompileOutput,
        excluded: &BTreeSet<PathBuf>,
    ) -> Result<()> {
        if excluded.is_empty() {
            return Ok(());
        }
        let Some(plan) = &self.rerun_failures else { return Ok(()) };
        let root = &self.paths.root;
        let graph = output.graph();
        let mut omitted = None;
        for (contract, target) in &plan.scripts {
            let Some((script, suite)) = contract.rsplit_once(':') else { continue };
            let path = root.join(script);
            if project.sparse_output.as_ref().is_some_and(|skip| !skip.is_match(&path)) {
                continue;
            }
            let files = script_files(output, &path, root, suite);
            let active = |job| input_importers(graph, &path, job).next().is_some();
            if let Some(job) = &target.job {
                let standalone = job.input.as_deref().is_some_and(|p| self.script_only(p));
                if (standalone && !graph.is_input_file(&path)) || active(job.job()) {
                    continue;
                }
            } else if files.clone().any(|file| {
                let job = (&file.version, file.profile.as_str());
                target.matches_job(suite, job) && active(job)
            }) {
                continue;
            }
            if !path.is_file()
                || !target.tests.iter().any(|test| plan.keep_test(self.args(), test, files.clone()))
            {
                continue;
            }
            let omitted = match &omitted {
                Some(graph) => graph,
                None => omitted.insert(input_graph(project, excluded)?),
            };
            if !target.has_excluded_importer(project, omitted, &path, suite)? {
                continue;
            }
            eyre::bail!("Cannot rerun {} without a matching compilation input", script);
        }
        Ok(())
    }

    /// Resolve one active build, ignoring artifacts cached for other inputs.
    fn script_build<'a>(
        &self,
        output: &'a ProjectCompileOutput,
        source: &Path,
        suite: &str,
        target: Option<&ScriptTarget>,
        phase: ScriptPhase,
    ) -> ScriptBuild<'a> {
        let root = &self.paths.root;
        let path = root.join(source);
        let saved = target.and_then(|t| t.job.as_ref());
        let builds = script_files(output, &path, root, suite).filter_map(|file| {
            let job = (&file.version, file.profile.as_str());
            let alias = self.script_names.get(&file.file);
            let actual =
                alias.cloned().or_else(|| ConfigurableArtifacts::contract_name(&file.file))?;
            let by_name = saved.is_none() && actual == suite;
            if !by_name && !target.is_some_and(|t| t.matches_job(suite, job)) {
                return None;
            }
            let selected = self.selected_name(source, suite, job)?;
            let mut inputs = input_importers(output.graph(), &path, job);
            let input = if phase == ScriptPhase::Discovery {
                // Only verify reachability here. Final root selection uses the saved hint.
                inputs.next()?;
                saved.and_then(|j| j.input.clone())
            } else {
                let (path, _) =
                    inputs.min_by_key(|(p, depth)| (self.script_only(p), *depth, *p))?;
                Some(source_name(path, root).to_owned())
            };
            let selected_as = saved
                .and_then(|j| j.selected_as.clone())
                .or_else(|| (selected != actual).then(|| selected.to_owned()));
            let build = ScriptArtifact {
                version: file.version.clone(),
                profile: file.profile.clone(),
                input,
                selected_as,
            };
            Some(ScriptBuild::Bound(actual, build, file))
        });
        match builds.at_most_one() {
            Ok(build) => build.unwrap_or(ScriptBuild::Missing),
            Err(_) => ScriptBuild::Ambiguous,
        }
    }

    /// Standalone coverage jobs may already own the shortened suite key.
    pub(in crate::cmd::test) fn record_script<'a>(
        &self,
        output: &ProjectCompileOutput,
        record: &mut RerunFailures,
        contract: &'a str,
    ) -> Option<Cow<'a, str>> {
        let (source, suite) = contract.rsplit_once(':')?;
        let source = Path::new(source);
        if !self.script_only(source) {
            return None;
        }
        let mut key = Cow::Borrowed(contract);
        let job = match self.rerun_failures.as_ref().and_then(|plan| plan.job(contract)) {
            Some(job) => job.clone(),
            None => match self.script_build(output, source, suite, None, ScriptPhase::Final) {
                ScriptBuild::Bound(_, job, _) => job,
                _ => return Some(key),
            },
        };
        if let Some(old) = record.scripts.get(contract)
            && old.job() != job.job()
        {
            let name = original_name(suite);
            let name =
                suite_name(name, job.job(), old.version != job.version, old.profile != job.profile);
            key = Cow::Owned(format!("{}:{name}", source.display()));
        }
        record.scripts.insert(key.as_ref().to_owned(), job);
        Some(key)
    }

    /// Match failures against the current artifact names at discovery and after filtering.
    pub(in crate::cmd::test) fn bind_script_jobs(
        &mut self,
        output: &ProjectCompileOutput,
        phase: ScriptPhase,
    ) -> Result<(Vec<eyre::Report>, bool)> {
        let mut stale = Vec::new();
        let Some(old) = self.rerun_failures.take() else { return Ok((stale, false)) };
        // Rebuild the flat view lazily from the new suite names.
        let mut plan = RerunPlan { scripts: BTreeMap::new(), pairs: OnceLock::new(), ..old };
        for (contract, target) in old.scripts {
            let Some((source, suite)) = contract.rsplit_once(':') else { continue };
            let build = self.script_build(output, Path::new(source), suite, Some(&target), phase);
            let ScriptTarget { job, mut tests } = target;
            if let ScriptBuild::Bound(actual, job, file) = build {
                for name in tests.extract_if(.., |test| !test.contains('(')).collect_vec() {
                    tests.extend(plan.signatures(self.args(), &name, std::iter::once(file)));
                }
                if !tests.is_empty() {
                    let target = plan.scripts.entry(format!("{source}:{actual}")).or_default();
                    target.job = Some(job);
                    target.tests.append(&mut tests);
                }
                continue;
            }

            let path = self.paths.root.join(source);
            let mut files = script_files(output, &path, &self.paths.root, suite);
            tests.retain(|test| plan.keep_test(self.args(), test, files.clone()));
            if tests.is_empty() {
                continue;
            }
            match job {
                Some(job)
                    if phase == ScriptPhase::Discovery
                        && !output.graph().is_input_file(&path)
                        && job.input.as_deref().is_some_and(|p| self.script_only(p))
                        && path.is_file() =>
                {
                    let record = &mut plan.deferred;
                    for test in tests {
                        record.failures.push(RerunFailure { contract: contract.clone(), test });
                    }
                    record.scripts.insert(contract, job);
                }
                _ if files.next().is_none() => (),
                _ if matches!(build, ScriptBuild::Ambiguous) => eyre::bail!(
                    "Ambiguous script failure {contract}. Run the original test selection again to record the compiler version and profile."
                ),
                Some(ScriptArtifact { version, profile, .. }) => stale.push(eyre::eyre!(
                    "Cannot rerun {contract} with compiler {version} and profile {profile}"
                )),
                None => stale.push(eyre::eyre!("Cannot rerun {contract} without a matching build")),
            }
        }
        let skipped = phase == ScriptPhase::Discovery && !plan.deferred.failures.is_empty();
        self.rerun_failures = Some(plan);
        Ok((stale, skipped))
    }

    pub(in crate::cmd::test) fn take_deferred(&mut self) -> RerunFailures {
        let Some(plan) = &mut self.rerun_failures else { return Default::default() };
        std::mem::take(&mut plan.deferred)
    }

    pub(super) fn saved_job(&self, id: &ArtifactId) -> Option<&ScriptArtifact> {
        self.rerun_failures.as_ref()?.job(&id.identifier())
    }

    pub(super) fn rerun_test(&self, contract_id: &str, func: &Function, signature: &str) -> bool {
        let Some(record) = &self.rerun_failures else { return true };
        if let Some(target) = record.scripts.get(contract_id) {
            return target.tests.contains(signature);
        }
        record.ordinary_for_contract(contract_id).any(|failure| {
            (failure.test == signature || failure.test == func.name)
                && self.matches_rerun_contract(&failure.contract, contract_id)
        })
    }
}
