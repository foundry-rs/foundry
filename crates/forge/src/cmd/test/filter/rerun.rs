//! Read previously failed tests before merging project filters.

use super::{FilterArgs, RerunFailure};
use foundry_common::{fs, sh_warn};
use foundry_config::Config;
use itertools::Itertools;
use regex::Regex;
use serde::{Deserialize, Serialize};

/// Persisted `forge test --rerun` failures.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(in crate::cmd::test) struct RerunFailures {
    pub version: u8,
    pub failures: Vec<RerunFailure>,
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
