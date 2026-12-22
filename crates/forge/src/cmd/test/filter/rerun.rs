//! Recover failed script builds and bind them to the suites in each compilation.

use super::{
    ArtifactOutput, ConfigurableArtifacts, FilterArgs, Function, ProjectCompileOutput,
    ProjectPathsAwareFilter, RerunFailure, TestFilter, input_importers, original_name, source_name,
    suite_name,
};
use foundry_common::{fs, sh_warn};
use foundry_compilers::{ArtifactFile, artifacts::ConfigurableContractArtifact};
use foundry_config::Config;
use itertools::Itertools;
use regex::Regex;
use semver::Version;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// Persisted `forge test --rerun` failures.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(in crate::cmd::test) struct RerunFailures {
    pub version: u8,
    pub failures: Vec<RerunFailure>,
    /// A filtered build may omit both suffixes from a script's suite name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) scripts: BTreeMap<String, ScriptArtifact>,
}

type ScriptFile = ArtifactFile<ConfigurableContractArtifact>;

/// Identifies an imported contract independently of the other jobs in the build.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct ScriptArtifact {
    version: Version,
    profile: String,
    /// The input that built this script when the failure was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    input: Option<PathBuf>,
    /// Name matched during discovery if the final build dropped a suffix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    selected_as: Option<String>,
    /// Keep distinct record keys when different builds take turns using the bare name.
    #[serde(skip)]
    recorded_as: Option<String>,
}

impl ScriptArtifact {
    pub(super) fn job(&self) -> (&Version, &str) {
        (&self.version, &self.profile)
    }
}

/// A legacy suite may identify the job by either or both filename suffixes.
fn matches_legacy_job(suite: &str, job: (&Version, &str)) -> bool {
    let name = original_name(suite);
    name == suite
        || [(false, true), (true, false), (true, true)]
            .into_iter()
            .any(|(v, p)| suite_name(name, job, v, p) == suite)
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
) -> impl Iterator<Item = &'a ScriptFile> + use<'a> {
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
        let tests = record.failures.iter().map(|failure| failure.test.as_str());
        let pattern = tests.unique().map(regex::escape).join("|");
        self.test_pattern = Regex::new(&pattern).ok();
        Some(record)
    }
}

impl ProjectPathsAwareFilter {
    fn script_name(&self, file: &ScriptFile) -> Option<String> {
        self.script_names
            .get(&file.file)
            .cloned()
            .or_else(|| ConfigurableArtifacts::contract_name(&file.file))
    }

    /// Resolve one active build, ignoring artifacts cached for other inputs.
    fn script_build(
        &self,
        output: &ProjectCompileOutput,
        source: &Path,
        suite: &str,
        saved: Option<&ScriptArtifact>,
    ) -> Option<ScriptArtifact> {
        let root = &self.paths.root;
        let path = root.join(source);
        let best_input = |job| {
            let inputs = input_importers(output.graph(), &path, job);
            let (path, _) = inputs.min_by_key(|(p, depth)| (self.script_only(p), *depth, *p))?;
            Some(source_name(path, root).to_owned())
        };
        // A bound job already identifies the build. Refresh its importer only on failure.
        if let Some(saved) = saved {
            return Some(ScriptArtifact { input: Some(best_input(saved.job())?), ..saved.clone() });
        }
        let builds = script_files(output, &path, root, suite).filter_map(|file| {
            let job = (&file.version, file.profile.as_str());
            let actual = self.script_name(file)?;
            if actual != suite {
                return None;
            }
            let selected = self.selected_name(source, suite, job)?;
            Some(ScriptArtifact {
                version: file.version.clone(),
                profile: file.profile.clone(),
                input: Some(best_input(job)?),
                selected_as: (selected != suite).then(|| selected.to_owned()),
                recorded_as: None,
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
    ) -> Option<String> {
        let (source, suite) = contract.rsplit_once(':')?;
        let source = Path::new(source);
        if !self.script_only(source) {
            return None;
        }
        let saved = self.rerun_failures.as_ref().and_then(|record| record.scripts.get(contract));
        let key = saved.and_then(|job| job.recorded_as.as_deref()).unwrap_or(contract);
        if let Some(job) = self.script_build(output, source, suite, saved) {
            record.scripts.insert(key.to_owned(), job);
        }
        Some(key.to_owned())
    }

    /// Bind script failures once the full test build has resolved its suite names.
    /// Keep excluded and unresolved failures separate from the runnable selection.
    pub(in crate::cmd::test) fn bind_script_jobs(
        &mut self,
        output: &ProjectCompileOutput,
        pattern: Option<&Regex>,
    ) -> (RerunFailures, Vec<String>) {
        let mut pending = RerunFailures::default();
        let mut problems = Vec::new();
        if self.rerun_scripts().next().is_none() {
            return (pending, problems);
        }

        let mut record = self.rerun_failures.take().unwrap();
        let mut bound = RerunFailures::default();
        let root = &self.paths.root;
        let selected =
            |test: &str| self.matches_test(test) && pattern.is_none_or(|p| p.is_match(test));
        // Legacy records can contain non-adjacent failures for the same suite.
        record.failures.sort_unstable();
        record.failures.dedup();
        for group in record.failures.chunk_by(|a, b| a.contract == b.contract) {
            let contract = &group[0].contract;
            let Some((source, suite)) = contract.rsplit_once(':') else { continue };
            let source = Path::new(source);
            if !self.script_only(source) {
                bound.failures.extend_from_slice(group);
                continue;
            }

            let saved = record.scripts.get(contract);
            let name = saved.and_then(|job| job.selected_as.as_deref()).unwrap_or(suite);
            let mut keep = |test: String| {
                if let Some(job) = saved {
                    pending.scripts.entry(contract.clone()).or_insert_with(|| job.clone());
                }
                pending.failures.push(RerunFailure { contract: contract.clone(), test });
            };
            let include = self.matches_path(source) && self.matches_contract(name);
            let mut tests = Vec::new();
            for failure in group {
                if include && (!failure.test.contains('(') || selected(&failure.test)) {
                    tests.push(&failure.test);
                } else {
                    keep(failure.test.clone());
                }
            }
            if tests.is_empty() {
                continue;
            }

            let path = root.join(source);
            let builds = script_files(output, &path, root, suite).filter_map(|file| {
                let job = (&file.version, file.profile.as_str());
                let matches = match saved {
                    Some(saved) => saved.job() == job,
                    None => matches_legacy_job(suite, job),
                };
                if !matches {
                    return None;
                }
                input_importers(output.graph(), &path, job).next()?;
                Some((self.script_name(file)?, file))
            });
            let (actual, file) = match builds.at_most_one() {
                Ok(Some(build)) => build,
                other => {
                    problems.push(if other.is_err() {
                        format!("Ambiguous script failure {contract}. Run the original test selection again to record the compiler version and profile.")
                    } else {
                        format!("Cannot rerun {contract} without a matching build")
                    });
                    tests.into_iter().cloned().for_each(keep);
                    continue;
                }
            };
            let id = format!("{}:{actual}", source_name(source, root).display());
            for test in tests {
                if test.contains('(') {
                    bound.failures.push(RerunFailure { contract: id.clone(), test: test.clone() });
                } else if let Some(functions) =
                    file.artifact.abi.as_ref().and_then(|abi| abi.function(test))
                {
                    // Expand legacy names against the chosen build's overloads only.
                    for test in functions.iter().map(Function::signature) {
                        if selected(&test) {
                            bound.failures.push(RerunFailure { contract: id.clone(), test });
                        } else {
                            keep(test);
                        }
                    }
                }
            }
            let recorded_as = (id != *contract).then(|| contract.clone());
            bound.scripts.insert(
                id,
                ScriptArtifact {
                    version: file.version.clone(),
                    profile: file.profile.clone(),
                    input: None,
                    selected_as: saved.and_then(|job| job.selected_as.clone()),
                    recorded_as,
                },
            );
        }
        self.set_rerun_record(bound);
        (pending, problems)
    }
}
