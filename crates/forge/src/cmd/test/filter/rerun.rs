//! Recover failed script builds and bind them to the suites in each compilation.

use super::{
    ArtifactId, ArtifactOutput, ConfigurableArtifacts, FilterArgs, Function, ProjectCompileOutput,
    ProjectPathsAwareFilter, RerunFailure, TestFilter, input_importers, original_name, source_name,
    suite_name,
};
use eyre::Result;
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
        let job = match self.rerun_failures.as_ref().and_then(|plan| plan.job(contract)) {
            Some(job) => job.clone(),
            None => match self.script_build(output, source, suite, None, ScriptPhase::Final) {
                ScriptBuild::Bound(_, job, _) => job,
                _ => return true,
            },
        };
        record.scripts.insert(contract.to_owned(), job);
        true
    }

    /// Match failures against the current artifact names at discovery and after filtering.
    pub(in crate::cmd::test) fn bind_script_jobs(
        &mut self,
        output: &ProjectCompileOutput,
        phase: ScriptPhase,
    ) -> Result<()> {
        let Some(old) = self.rerun_failures.take() else { return Ok(()) };
        // Rebuild the flat view lazily from the new suite names.
        let mut plan = RerunPlan { scripts: BTreeMap::new(), pairs: OnceLock::new(), ..old };
        for (contract, target) in old.scripts {
            let Some((source, suite)) = contract.rsplit_once(':') else { continue };
            let build = self.script_build(output, Path::new(source), suite, Some(&target), phase);
            let mut tests = target.tests;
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

            if matches!(build, ScriptBuild::Ambiguous) {
                eyre::bail!(
                    "Ambiguous script failure {contract}. Run the original test selection again to record the compiler version and profile."
                );
            }
            eyre::bail!("Cannot rerun {contract} without a matching build");
        }
        self.rerun_failures = Some(plan);
        Ok(())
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
