//! Recover failed script builds and bind them to the suites in each compilation.

use super::{
    ArtifactOutput, ConfigurableArtifacts, FilterArgs, ProjectCompileOutput,
    ProjectPathsAwareFilter, RerunFailure, TestFilter, input_importers, original_name, source_name,
};
use foundry_common::{fs, get_contract_name, sh_warn};
use foundry_compilers::{ArtifactFile, artifacts::ConfigurableContractArtifact};
use foundry_config::Config;
use itertools::Itertools;
use regex::Regex;
use semver::Version;
use serde::{Deserialize, Serialize};
use std::{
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
}

#[derive(Clone, Debug, Default)]
struct ScriptTarget {
    tests: BTreeSet<String>,
}

impl RerunPlan {
    fn matches_signature(&self, args: &FilterArgs, signature: &str) -> bool {
        args.matches_test(signature)
            && self.script_pattern.as_ref().is_none_or(|p| p.is_match(signature))
    }

    pub(super) fn matches_test(&self, failure: &RerunFailure, name: &str, signature: &str) -> bool {
        if failure.test == signature {
            return true;
        }
        // Only the ABI can distinguish overloads in older script records.
        // Ordinary failures still override --match-test.
        failure.test == name
            && self.script_pattern.as_ref().is_none_or(|pattern| {
                !self.scripts.contains_key(&failure.contract) || pattern.is_match(signature)
            })
    }

    fn failures(&self) -> &[RerunFailure] {
        if self.scripts.is_empty() {
            return &self.ordinary;
        }
        self.pairs.get_or_init(|| {
            let scripts = self.scripts.values().map(|target| target.tests.len()).sum::<usize>();
            let mut pairs = Vec::with_capacity(self.ordinary.len() + scripts);
            pairs.extend_from_slice(&self.ordinary);
            for (contract, target) in &self.scripts {
                for test in &target.tests {
                    pairs.push(RerunFailure { contract: contract.clone(), test: test.clone() });
                }
            }
            pairs
        })
    }

    /// Group by bare contract name so absolute paths and shortened script IDs still match.
    pub(super) fn failures_for_contract(
        &self,
        contract_id: &str,
    ) -> impl Iterator<Item = &RerunFailure> {
        let failures = self.failures();
        let by_contract = self.by_contract.get_or_init(|| {
            let mut index = HashMap::<_, Vec<_>>::new();
            // Allocate one name per adjacent suite, keeping all its failure indices.
            let mut start = 0;
            for group in failures.chunk_by(|a, b| a.contract == b.contract) {
                let name = original_name(get_contract_name(&group[0].contract));
                let end = start + group.len();
                index.entry(name.to_owned()).or_default().extend(start..end);
                start = end;
            }
            index
        });
        let name = original_name(get_contract_name(contract_id));
        by_contract.get(name).into_iter().flatten().map(move |&i| &failures[i])
    }
}

type ScriptFile = ArtifactFile<ConfigurableContractArtifact>;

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

impl Default for RerunFailures {
    fn default() -> Self {
        Self { version: 1, failures: Vec::new(), scripts: BTreeMap::new() }
    }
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
        // Only the prefilter shares names. Exact matches still use every suite below.
        let pattern = record
            .failures
            .iter()
            .map(|failure| failure.test.as_str())
            .unique()
            .map(regex::escape)
            .join("|");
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
        mut record: RerunFailures,
        pattern: Option<&regex::Regex>,
    ) {
        let mut plan = RerunPlan { script_pattern: pattern.cloned(), ..Default::default() };
        let mut scripts = BTreeMap::<_, ScriptTarget>::new();
        // Forge writes failures in suite order. The map also merges nonadjacent records.
        for group in record.failures.chunk_by_mut(|a, b| a.contract == b.contract) {
            let mut failures = group.iter_mut().map(std::mem::take);
            let failure = failures.next().unwrap();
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
                plan.ordinary.extend(failures);
                continue;
            }
            if !self.matches_path(source) {
                continue;
            }
            let mut tests = std::iter::once(failure.test)
                .chain(failures.map(|f| f.test))
                .filter(|test| !test.contains('(') || plan.matches_signature(self.args(), test));
            let Some(test) = tests.next() else { continue };
            let contract = if source.is_relative() {
                failure.contract
            } else {
                format!("{}:{suite}", source_name(source, &self.paths.root).display())
            };
            let target = scripts.entry(contract).or_default();
            target.tests.insert(test);
            target.tests.extend(tests);
        }
        self.rerun_failures = Some(RerunPlan { scripts, ..plan });
    }

    pub(in crate::cmd) fn has_script_targets(&self) -> bool {
        self.rerun_failures.as_ref().is_some_and(|plan| !plan.scripts.is_empty())
    }

    /// Resolve one active build, ignoring artifacts cached for other inputs.
    fn script_build(
        &self,
        output: &ProjectCompileOutput,
        source: &Path,
        suite: &str,
    ) -> Option<ScriptArtifact> {
        let root = &self.paths.root;
        let path = root.join(source);
        let builds = script_files(output, &path, root, suite).filter_map(|file| {
            let job = (&file.version, file.profile.as_str());
            let alias = self.script_names.get(&file.file);
            let actual =
                alias.cloned().or_else(|| ConfigurableArtifacts::contract_name(&file.file))?;
            if actual != suite {
                return None;
            }
            let selected = self.selected_name(source, suite, job)?;
            let inputs = input_importers(output.graph(), &path, job);
            let (path, _) = inputs.min_by_key(|(p, depth)| (self.script_only(p), *depth, *p))?;
            Some(ScriptArtifact {
                version: file.version.clone(),
                profile: file.profile.clone(),
                input: Some(source_name(path, root).to_owned()),
                selected_as: (selected != suite).then(|| selected.to_owned()),
            })
        });
        builds.at_most_one().ok().flatten()
    }

    /// Scripts need full signatures even if their compilation job is ambiguous.
    pub(in crate::cmd::test) fn record_script(
        &self,
        output: &ProjectCompileOutput,
        record: &mut RerunFailures,
        contract: &str,
    ) -> bool {
        let Some((source, suite)) = contract.rsplit_once(':') else { return false };
        let source = Path::new(source);
        if !self.script_only(source) {
            return false;
        }
        if let Some(job) = self.script_build(output, source, suite) {
            record.scripts.insert(contract.to_owned(), job);
        }
        true
    }
}
