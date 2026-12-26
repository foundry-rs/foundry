//! Configuration for invariant testing

use crate::fuzz::{FuzzCorpusConfig, FuzzDictionaryConfig};
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{Error, Visitor},
};
use std::{fmt, num::NonZeroUsize, ops::RangeInclusive, path::PathBuf, str::FromStr};

/// Worker selection mode for invariant campaign sharding.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InvariantWorkers {
    /// Automatically derive invariant workers from the active `--jobs` / rayon thread pool.
    #[default]
    Auto,
    /// Explicit user override for invariant campaign sharding.
    Fixed(NonZeroUsize),
}

impl Serialize for InvariantWorkers {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Auto => serializer.serialize_str("auto"),
            Self::Fixed(workers) => workers.get().serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for InvariantWorkers {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(InvariantWorkersVisitor)
    }
}

impl FromStr for InvariantWorkers {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let value = value.trim();
        if value.eq_ignore_ascii_case("auto") {
            return Ok(Self::Auto);
        }

        let workers = value.parse::<usize>().map_err(|err| err.to_string())?;
        fixed_workers(workers)
    }
}

struct InvariantWorkersVisitor;

impl Visitor<'_> for InvariantWorkersVisitor {
    type Value = InvariantWorkers;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("`auto` or a positive integer worker count")
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
    where
        E: Error,
    {
        value.parse().map_err(E::custom)
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
    where
        E: Error,
    {
        let workers = usize::try_from(value).map_err(E::custom)?;
        fixed_workers(workers).map_err(E::custom)
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
    where
        E: Error,
    {
        let workers =
            usize::try_from(value).map_err(|_| E::custom("invariant workers must be positive"))?;
        fixed_workers(workers).map_err(E::custom)
    }
}

fn fixed_workers(workers: usize) -> Result<InvariantWorkers, String> {
    NonZeroUsize::new(workers)
        .map(InvariantWorkers::Fixed)
        .ok_or_else(|| "invariant workers must be greater than 0".to_string())
}

/// Per-run invariant depth selection mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InvariantDepthMode {
    /// Execute every invariant run up to the configured `depth`.
    #[default]
    Fixed,
    /// Sample every invariant run depth uniformly between `min_depth` and `depth`.
    #[serde(alias = "uniform")]
    Random,
}

impl FromStr for InvariantDepthMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "fixed" => Ok(Self::Fixed),
            "random" | "uniform" => Ok(Self::Random),
            value => {
                Err(format!("unknown invariant depth mode `{value}`, expected `fixed` or `random`"))
            }
        }
    }
}

/// Invariant testing configuration: the `[invariant]` section.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvariantConfig {
    /// Number of runs to execute for each invariant test group.
    ///
    /// Each run starts from the state after `setUp` and executes a sequence of up to `depth`
    /// calls, checking the invariants as it goes. With `timeout` set, the campaign runs until the
    /// timeout instead. See also `fuzz.runs`.
    pub runs: u32,
    /// Number of calls executed in one run to try to break the invariants.
    ///
    /// With `depth_mode = "random"`, this is the maximum depth of a run.
    pub depth: u32,
    /// Minimum run depth when `depth_mode = "random"`.
    ///
    /// Values below 1 are treated as 1, and when it is not below `depth`, every run uses `depth`.
    /// Ignored with `depth_mode = "fixed"`.
    pub min_depth: u32,
    /// How each invariant run chooses how many calls to execute.
    ///
    /// - `"fixed"`: every run executes `depth` calls.
    /// - `"random"` (alias `"uniform"`): each run samples its depth uniformly between `min_depth`
    ///   and `depth`, so a campaign mixes short and long sequences.
    pub depth_mode: InvariantDepthMode,
    /// Number of workers an invariant campaign is sharded across, or `"auto"`.
    ///
    /// `"auto"` divides the available test threads (see `--jobs`) among the invariant campaigns
    /// that run at the same time and, unless `timeout` is set, caps the count so each worker gets
    /// enough runs. A positive integer sets the worker count explicitly; `0` is rejected. Each
    /// worker executes its share of `runs` with its own random stream derived from `fuzz.seed`.
    pub workers: InvariantWorkers,
    /// Whether a reverting handler call fails the invariant test.
    ///
    /// When `true`, the run stops at the first call that reverts and the test fails with that call
    /// sequence as its counterexample. When `false`, reverting calls are counted in the metrics
    /// and the run continues.
    pub fail_on_revert: bool,
    /// Whether to inject reentrant calls into targeted contracts during invariant runs, to test
    /// for reentrancy.
    ///
    /// When enabled, external calls to a targeted (handler) contract can be overridden with a
    /// fuzzed call to one of the targets' functions, simulating a malicious contract that reenters
    /// when it receives a call, such as through its `receive` function. Branch frontier capture
    /// (`frontier_dir`) does not support it: such campaigns run without writing frontier
    /// artifacts, with a warning.
    pub call_override: bool,
    /// Fuzz dictionary settings, flattened into this section.
    #[serde(flatten)]
    pub dictionary: FuzzDictionaryConfig,
    /// Maximum number of attempts to shrink a failing call sequence.
    ///
    /// Shrinking removes and simplifies calls to find the shortest sequence that still fails. `0`
    /// disables shrinking. The same limit bounds minimizing the argument values of stateless fuzz
    /// test counterexamples, so set it under `[invariant]` for fuzz tests too.
    pub shrink_run_limit: u32,
    /// Maximum number of `vm.assume` rejections allowed in a single invariant run before the test
    /// fails.
    pub max_assume_rejects: u32,
    /// Number of invariant runs whose traces are kept for the gas report.
    ///
    /// The samples are split across the campaign's workers.
    pub gas_report_samples: u32,
    /// Fuzz corpus settings, flattened into this section.
    #[serde(flatten)]
    pub corpus: FuzzCorpusConfig,
    /// Whether `corpus_random_sequence_weight` was supplied by a config provider.
    #[serde(default, skip_serializing)]
    #[doc(hidden)]
    pub corpus_random_sequence_weight_configured: bool,
    /// Whether `workers` was supplied by a config provider.
    #[serde(default, skip_serializing)]
    #[doc(hidden)]
    pub workers_configured: bool,
    /// Directory where invariant failures are recorded and replayed.
    ///
    /// When an invariant test fails, its call sequence is saved under `failures/<contract>` in
    /// this directory and replayed first the next time the test runs, so the test keeps failing
    /// until the bug is fixed. `forge clean` removes the directory.
    pub failure_persist_dir: Option<PathBuf>,
    /// Whether to collect and display per-selector metrics (calls, reverts and discards) in the
    /// test report.
    pub show_metrics: bool,
    /// Time limit, in seconds, for each invariant campaign; when set, the campaign runs until it
    /// elapses.
    ///
    /// A timed campaign keeps executing runs until the deadline instead of stopping after `runs`,
    /// and is then reported with the runs it completed. The timeout also bounds shrinking: once
    /// the campaign ends, shrinking the failures it found stops at most `timeout` seconds after
    /// the campaign deadline, so a timed invariant test finishes within about twice its timeout. A
    /// failure whose shrinking runs out of time is reported with the shortest call sequence
    /// confirmed so far.
    ///
    /// ```toml
    /// [invariant]
    /// timeout = 300
    /// ```
    pub timeout: Option<u32>,
    /// Whether to display counterexamples as Solidity calls.
    pub show_solidity: bool,
    /// Maximum time, in seconds, that may elapse between generated calls.
    ///
    /// When set above 0, `block.timestamp` advances by a random amount, from 0 up to this value,
    /// before each generated call, and the delays add up over a run. When unset or 0, calls do
    /// not advance time.
    pub max_time_delay: Option<u32>,
    /// Maximum number of blocks that may elapse between generated calls.
    ///
    /// When set above 0, `block.number` advances by a random amount, from 0 up to this value,
    /// before each generated call, and the delays add up over a run. When unset or 0, calls do
    /// not advance the block number.
    pub max_block_delay: Option<u32>,
    /// Number of calls to execute between invariant assertions.
    ///
    /// - `0`: only assert after the last call of each run (fastest, but may not identify the exact
    ///   call that broke the invariant).
    /// - `1`: assert after every call (most precise).
    /// - `N`: assert after every `N`th call and always after the last call.
    ///
    /// For example, `check_interval = 10` asserts after calls 10, 20, 30 and so on, and after the
    /// last call.
    pub check_interval: u32,
    /// Gas limit for every call the invariant campaign makes after `setUp` and target selection.
    ///
    /// It applies to handler calls, invariant checks, `afterInvariant`, and their replays and
    /// shrinks. When unset, the campaign uses the project `gas_limit`. The setting never raises
    /// the limit above `gas_limit`, and `setUp` always runs under `gas_limit`. A handler call
    /// whose minimum gas is above the limit runs with that minimum instead: at the intrinsic
    /// charge, network charges included, it has no gas left and reverts; at an EIP-7623 calldata
    /// floor above the intrinsic charge, it keeps the difference and can still run, so large
    /// fuzzed arrays do not stop the campaign.
    ///
    /// Set it when a handler loops over a fuzzed bound: under a very large `gas_limit`, one such
    /// call can run until the campaign timeout and the whole budget is lost. Echidna and Medusa
    /// default to 12,500,000 gas per transaction.
    ///
    /// ```toml
    /// [invariant]
    /// call_gas_limit = 30_000_000
    /// ```
    pub call_gas_limit: Option<u64>,
    /// Maximum `tx.gasprice`, in wei, of generated handler calls.
    ///
    /// When set above 0, each generated call reads a random gas price, up to this value, through
    /// the `GASPRICE` opcode, like Echidna's `maxGasprice`. Calls still run without fees, so
    /// senders need no balance for gas. The price applies only to that call: invariant checks
    /// and later calls read the configured `gas_price`. A price set with `vm.txGasPrice` takes
    /// precedence. Counterexamples, persisted failures, and the corpus record each call's price
    /// and replay it, even after this setting is removed.
    ///
    /// ```toml
    /// [invariant]
    /// max_gas_price = 1_000_000_000_000
    /// ```
    pub max_gas_price: Option<u64>,
    /// Percentage of generated handler calls that run with one of their calls short of gas.
    ///
    /// It finds bugs where a contract ignores that a call it made ran out of gas, such as a
    /// `try`/`catch` around the call or an unchecked low-level call, and then continues with
    /// inconsistent state. The campaign first runs such a handler call normally. It then picks one
    /// of the calls the handler made to another contract and runs the handler call again with
    /// that call limited to less gas than it used. The second run counts only when the limited
    /// call still succeeds although a call below it ran out of gas, which means a contract
    /// absorbed the failure. Otherwise the normal run counts, so a call that only reverts for
    /// lack of gas never fails the test.
    ///
    /// Only the direct calls of the handler are limited, not the handler itself, cheatcodes,
    /// static calls or contract creations, and not the calls of a contract that the handler
    /// creates. A call that transfers value keeps the stipend that the network adds to it. A
    /// helper between the handler and the contracts under test, such as an actor proxy that
    /// returns the result of a failed call, counts as a contract that absorbed the failure. When
    /// the fuzzed contract is not a handler, the calls that it makes itself are the ones limited.
    ///
    /// Counterexamples, persisted failures, and the corpus record the limited call and its gas
    /// limit, and a replay applies that limit as it is. Each such handler call executes twice, so
    /// higher values lower the campaign throughput. A handler call that uses a cheatcode with
    /// effects outside the EVM, such as `vm.writeLine`, `vm.ffi` or `vm.setEnv`, runs once and
    /// is not limited. `0` disables the feature, values above 100 are treated as 100, and
    /// campaigns with `call_override` ignore it.
    ///
    /// ```toml
    /// [invariant]
    /// gas_starvation_weight = 10
    /// ```
    pub gas_starvation_weight: u32,
}

impl Default for InvariantConfig {
    fn default() -> Self {
        Self {
            runs: 256,
            depth: 500,
            min_depth: 1,
            depth_mode: InvariantDepthMode::default(),
            workers: InvariantWorkers::default(),
            fail_on_revert: false,
            call_override: false,
            dictionary: FuzzDictionaryConfig { dictionary_weight: 80, ..Default::default() },
            shrink_run_limit: 5000,
            max_assume_rejects: 65536,
            gas_report_samples: 256,
            corpus: FuzzCorpusConfig::default(),
            corpus_random_sequence_weight_configured: false,
            workers_configured: false,
            failure_persist_dir: None,
            show_metrics: true,
            timeout: None,
            show_solidity: false,
            max_time_delay: None,
            max_block_delay: None,
            check_interval: 1,
            call_gas_limit: None,
            max_gas_price: None,
            gas_starvation_weight: 0,
        }
    }
}

impl InvariantConfig {
    /// Creates invariant configuration to write failures in `{PROJECT_ROOT}/cache/fuzz` dir.
    pub fn new(cache_dir: PathBuf) -> Self {
        Self { failure_persist_dir: Some(cache_dir), ..Default::default() }
    }

    /// Returns the numbers of calls after which a run can end: only `depth` in fixed mode, and
    /// every number from `min_depth` to `depth` in random mode.
    pub fn run_depths(&self) -> RangeInclusive<u32> {
        match self.depth_mode {
            InvariantDepthMode::Fixed => self.depth..=self.depth,
            InvariantDepthMode::Random => {
                let max_depth = self.depth.max(1);
                self.min_depth.clamp(1, max_depth)..=max_depth
            }
        }
    }

    /// Returns true if generated invariant calls may advance block time or height.
    pub const fn has_delay(&self) -> bool {
        matches!(self.max_block_delay, Some(delay) if delay > 0)
            || matches!(self.max_time_delay, Some(delay) if delay > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invariant_workers_accept_auto_and_fixed_counts() {
        assert_eq!("AUTO".parse::<InvariantWorkers>().unwrap(), InvariantWorkers::Auto);
        assert_eq!(
            serde_json::from_str::<InvariantWorkers>(r#""auto""#).unwrap(),
            InvariantWorkers::Auto
        );
        assert_eq!(
            serde_json::from_str::<InvariantWorkers>(r#"4"#).unwrap(),
            InvariantWorkers::Fixed(NonZeroUsize::new(4).unwrap())
        );
        assert_eq!(
            serde_json::from_str::<InvariantWorkers>(r#""4""#).unwrap(),
            InvariantWorkers::Fixed(NonZeroUsize::new(4).unwrap())
        );
    }

    #[test]
    fn invariant_workers_default_to_auto() {
        assert_eq!(InvariantWorkers::default(), InvariantWorkers::Auto);
        assert_eq!(InvariantConfig::default().workers, InvariantWorkers::Auto);
    }

    #[test]
    fn invariant_workers_reject_zero() {
        let err = serde_json::from_str::<InvariantWorkers>(r#"0"#).unwrap_err();
        assert!(err.to_string().contains("greater than 0"));
    }

    #[test]
    fn invariant_config_zero_delays_are_disabled() {
        let mut config = InvariantConfig { max_block_delay: Some(0), ..Default::default() };
        assert!(!config.has_delay());

        config.max_block_delay = None;
        config.max_time_delay = Some(0);
        assert!(!config.has_delay());

        config.max_time_delay = Some(1);
        assert!(config.has_delay());
    }

    #[test]
    fn invariant_config_equality_includes_corpus_random_sequence_provenance() {
        let explicit = InvariantConfig {
            corpus_random_sequence_weight_configured: true,
            ..InvariantConfig::default()
        };

        assert_ne!(InvariantConfig::default(), explicit);
    }

    #[test]
    fn invariant_depth_mode_accepts_fixed_and_random() {
        assert_eq!("fixed".parse::<InvariantDepthMode>().unwrap(), InvariantDepthMode::Fixed);
        assert_eq!("uniform".parse::<InvariantDepthMode>().unwrap(), InvariantDepthMode::Random);
        assert_eq!(
            serde_json::from_str::<InvariantDepthMode>(r#""random""#).unwrap(),
            InvariantDepthMode::Random
        );
        assert_eq!(
            serde_json::from_str::<InvariantDepthMode>(r#""uniform""#).unwrap(),
            InvariantDepthMode::Random
        );
    }
}
