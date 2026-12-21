//! Recover failed script builds and bind them to the suites in each compilation.

use super::{
    ArtifactOutput, ConfigurableArtifacts, FilterArgs, ProjectCompileOutput,
    ProjectPathsAwareFilter, RerunFailure, TestFilter, input_importers, original_name, source_name,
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
    scripts: BTreeMap<String, ScriptArtifact>,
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
        let tests = record.failures.iter().map(|failure| failure.test.as_str());
        let pattern = tests.unique().map(regex::escape).join("|");
        self.test_pattern = Regex::new(&pattern).ok();
        Some(record)
    }
}

impl ProjectPathsAwareFilter {
    /// Filter saved suite names before a smaller build can drop their compiler suffixes.
    pub(in crate::cmd::test) fn select_rerun_failures(
        &mut self,
        mut record: RerunFailures,
        pattern: Option<&Regex>,
    ) {
        let mut failures = Vec::with_capacity(record.failures.len());
        let mut scripts = Vec::new();
        // Forge records failures in suite order, so check the path once per group.
        for group in record.failures.chunk_by_mut(|a, b| a.contract == b.contract) {
            let contract = &group[0].contract;
            let Some((source, suite)) = contract.rsplit_once(':') else { continue };
            let source = Path::new(source);
            let saved = record.scripts.get(contract);
            let name = saved.and_then(|job| job.selected_as.as_deref()).unwrap_or(suite);
            if !self.matches_contract(name) {
                continue;
            }
            if !self.script_only(source) {
                failures.extend(group.iter_mut().map(std::mem::take));
            } else if self.matches_path(source) {
                let relative = source.is_absolute().then(|| {
                    format!("{}:{suite}", source_name(source, &self.paths.root).display())
                });
                for failure in group {
                    let test = &failure.test;
                    if !test.contains('(')
                        || self.matches_test(test) && pattern.is_none_or(|p| p.is_match(test))
                    {
                        if let Some(id) = &relative {
                            failure.contract.clone_from(id);
                        }
                        scripts.push(std::mem::take(failure));
                    }
                }
            }
        }
        // Merge nonadjacent script entries without reordering ordinary failures.
        scripts.sort_unstable();
        scripts.dedup();
        let first_script = failures.len();
        failures.extend(scripts);
        self.set_rerun_failures(failures);
        self.first_script = first_script;
        self.script_pattern = pattern.cloned();
    }

    pub(in crate::cmd) fn has_script_targets(&self) -> bool {
        self.rerun_failures().is_some_and(|pairs| self.first_script < pairs.len())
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
