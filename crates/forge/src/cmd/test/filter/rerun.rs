//! Recover failed script builds and bind them to the suites in each compilation.

use super::{
    ArtifactOutput, ConfigurableArtifacts, FilterArgs, ProjectCompileOutput,
    ProjectPathsAwareFilter, RerunFailure, input_importers, original_name, source_name,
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
        let pattern = record.failures.iter().map(|failure| regex::escape(&failure.test)).join("|");
        self.test_pattern = Regex::new(&pattern).ok();
        Some(record)
    }
}

impl ProjectPathsAwareFilter {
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
            let input = Some(source_name(path, root).to_owned());
            let selected_as = (selected != actual).then(|| selected.to_owned());
            let build = ScriptArtifact {
                version: file.version.clone(),
                profile: file.profile.clone(),
                input,
                selected_as,
            };
            Some(build)
        });
        builds.at_most_one().ok().flatten()
    }

    /// Persist the actual compilation job, including the import root.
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
        let key = contract.to_owned();
        if let Some(job) = self.script_build(output, source, suite) {
            record.scripts.insert(key.clone(), job);
        }
        Some(key)
    }
}
