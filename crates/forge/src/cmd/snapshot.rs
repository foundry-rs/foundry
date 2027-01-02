use super::test;
use crate::result::{SuiteTestResult, TestKindReport, TestOutcome};
use alloy_primitives::{U256, map::HashMap};
use clap::{Parser, ValueHint, builder::RangedU64ValueParser};
use comfy_table::{Cell, Color, Row, Table};
use eyre::{Context, Result};
use foundry_cli::utils::STATIC_FUZZ_SEED;
use foundry_common::shell;
use itertools::Itertools;
use regex::Regex;
use std::{
    borrow::Cow,
    cmp::Ordering,
    fs,
    io::{self, BufRead},
    path::{Path, PathBuf},
    str::FromStr,
    sync::LazyLock,
};
use yansi::Paint;

/// A regex that matches a basic snapshot entry like
/// `Test:testDeposit() (gas: 58804)`
pub static RE_BASIC_SNAPSHOT_ENTRY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?P<file>.*):(?P<sig>([\w$]+)\s*\((.*?)\))\s*\((",
        r"(gas:)?\s*(?P<gas>\d+)",
        r"|(runs:\s*(?P<runs>\d+),\s*μ:\s*(?P<avg>\d+),\s*~:\s*(?P<med>\d+))",
        r"|(runs:\s*(?P<invruns>\d+),\s*calls:\s*(?P<calls>\d+),\s*reverts:\s*(?P<reverts>\d+))",
        r"|best:\s*(?P<best>-?\d+),\s*runs:\s*(?P<opt_runs>\d+),\s*calls:\s*(?P<opt_calls>\d+)",
        // Older snapshots included failed corpus replays, which are no longer written.
        r")(,\s*failed corpus replays:\s*\d+)?\)",
    ))
    .unwrap()
});

/// CLI arguments for `forge snapshot`.
#[derive(Clone, Debug, Parser)]
pub struct GasSnapshotArgs {
    /// Output a diff against a pre-existing gas snapshot.
    ///
    /// By default, the comparison is done with .gas-snapshot.
    #[arg(
        conflicts_with_all = ["snap", "list", "debug", "mutate", "showmap_out"],
        long,
        value_hint = ValueHint::FilePath,
        value_name = "SNAPSHOT_FILE",
    )]
    diff: Option<Option<PathBuf>>,

    /// Compare against a pre-existing gas snapshot, exiting with code 1 if they do not match.
    ///
    /// Outputs a diff if the gas snapshots do not match.
    ///
    /// By default, the comparison is done with .gas-snapshot.
    #[arg(
        conflicts_with_all = ["diff", "list", "debug", "mutate", "showmap_out"],
        long,
        value_hint = ValueHint::FilePath,
        value_name = "SNAPSHOT_FILE",
    )]
    check: Option<Option<PathBuf>>,

    // Hidden because there is only one option
    /// How to format the output.
    #[arg(long, hide(true))]
    format: Option<Format>,

    /// Output file for the gas snapshot.
    #[arg(
        long,
        default_value = ".gas-snapshot",
        value_hint = ValueHint::FilePath,
        value_name = "FILE",
    )]
    snap: PathBuf,

    /// Tolerates gas deviations up to the specified percentage.
    #[arg(
        long,
        value_parser = RangedU64ValueParser::<u32>::new().range(0..100),
        value_name = "SNAPSHOT_THRESHOLD"
    )]
    tolerance: Option<u32>,

    /// How to sort diff results.
    #[arg(long, value_name = "ORDER")]
    diff_sort: Option<DiffSortOrder>,

    /// All test arguments are supported
    #[command(flatten)]
    pub(crate) test: test::TestArgs,

    /// Additional configs for test results
    #[command(flatten)]
    config: GasSnapshotConfig,
}

impl GasSnapshotArgs {
    /// Returns whether `GasSnapshotArgs` was configured with `--watch`
    pub const fn is_watch(&self) -> bool {
        self.test.is_watch()
    }

    /// Returns the [`watchexec::Config`] necessary to bootstrap a new watch loop.
    pub(crate) fn watchexec_config(&self) -> Result<watchexec::Config> {
        self.test.watchexec_config()
    }

    pub async fn run(mut self) -> Result<()> {
        // Default to a static fuzz seed so gas snapshots are deterministic,
        // but allow the user to override it via `--fuzz-seed` or `FOUNDRY_FUZZ_SEED`.
        if self.test.fuzz_seed.is_none()
            && std::env::var_os("FOUNDRY_FUZZ_SEED").is_none_or(|seed| seed.is_empty())
        {
            self.test.fuzz_seed = Some(U256::from_be_bytes(STATIC_FUZZ_SEED));
        }

        let outcome = self.test.compile_and_run().await?;
        // Listing, debugging, and mutation testing leave no gas measurements to snapshot.
        if self.test.list || self.test.debug || self.test.mutate.is_some() {
            return Ok(());
        }
        if self.test.showmap_out.is_some() {
            return outcome.ensure_ok(self.test.junit || shell::is_json());
        }
        if !shell::is_quiet()
            && !outcome.allow_failure
            && self.diff.is_none()
            && self.check.is_none()
            && outcome.failed() > 0
        {
            sh_eprintln!(
                "Error: gas snapshot file \"{}\" was not written because the test run failed",
                self.snap.display()
            )?;
        }
        outcome.ensure_ok(self.test.junit || shell::is_json())?;
        let baseline = if let Some(path) = self.diff.as_ref().or(self.check.as_ref()) {
            read_gas_snapshot(path.as_ref().unwrap_or(&self.snap))?
        } else {
            GasSnapshot::default()
        };
        // Check for an empty run before --min and --max can filter out measured tests.
        if outcome.tests().next().is_none() {
            if self.diff.is_some() || self.check.is_some() {
                eyre::bail!("cannot compare gas snapshots: no tests were executed");
            }
            return Ok(());
        }
        let tests = self.config.apply(outcome, &baseline);

        if self.diff.is_some() {
            diff(tests, &baseline, self.diff_sort.unwrap_or_default())?;
        } else if self.check.is_some() {
            let code = if check(tests, &baseline, self.tolerance) { 0 } else { 1 };
            std::process::exit(code)
        } else {
            if matches!(self.format, Some(Format::Table)) {
                let table = build_gas_snapshot_table(&tests);
                sh_println!("\n{}", table)?;
            }
            write_to_gas_snapshot_file(&tests, self.snap, self.format)?;
        }
        Ok(())
    }
}

// Gas report format on stdout.
#[derive(Clone, Debug)]
pub enum Format {
    Table,
}

impl FromStr for Format {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "t" | "table" => Ok(Self::Table),
            _ => Err(format!("Unrecognized format `{s}`")),
        }
    }
}

/// Additional filters that can be applied on the test results
#[derive(Clone, Debug, Default, Parser)]
struct GasSnapshotConfig {
    /// Sort results by gas used (ascending).
    #[arg(long)]
    asc: bool,

    /// Sort results by gas used (descending).
    #[arg(conflicts_with = "asc", long)]
    desc: bool,

    /// Only include tests that used more gas that the given amount.
    #[arg(long, value_name = "MIN_GAS")]
    min: Option<u64>,

    /// Only include tests that used less gas that the given amount.
    #[arg(long, value_name = "MAX_GAS")]
    max: Option<u64>,
}

/// Sort order for diff output
#[derive(Clone, Debug, Default, clap::ValueEnum)]
enum DiffSortOrder {
    /// Sort by percentage change (smallest to largest) - default behavior
    #[default]
    Percentage,
    /// Sort by percentage change (largest to smallest)
    PercentageDesc,
    /// Sort by absolute gas change (smallest to largest)
    Absolute,
    /// Sort by absolute gas change (largest to smallest)
    AbsoluteDesc,
}

impl GasSnapshotConfig {
    const fn is_in_gas_range(&self, gas_used: u64) -> bool {
        if let Some(min) = self.min
            && gas_used < min
        {
            return false;
        }
        if let Some(max) = self.max
            && gas_used > max
        {
            return false;
        }
        true
    }

    fn apply(&self, outcome: TestOutcome, baseline: &GasSnapshot) -> Vec<GasSnapshotEntry> {
        let tests = outcome
            .into_tests()
            // Symbolic tests report no gas.
            .filter(|test| !test.result.kind.is_symbolic() && self.is_in_gas_range(test.gas_used()))
            .flat_map(expand_invariant_snapshot_entries)
            .collect_vec();
        let counts =
            tests.iter().map(|test| (test.contract_name(), test.signature.as_str())).counts();
        let mut tests = tests
            .iter()
            .map(|test| {
                let short = test.contract_name();
                // Keep qualified keys on one line and distinguish literal percent escapes.
                let qualified = if test.artifact_id.contains(['%', '\n']) {
                    Cow::Owned(test.artifact_id.replace('%', "%25").replace('\n', "%0A"))
                } else {
                    Cow::Borrowed(test.artifact_id.as_str())
                };
                // A filtered run can contain just one of the qualified entries in the baseline.
                let contract_name = if counts[&(short, test.signature.as_str())] > 1
                    || baseline
                        .get(qualified.as_ref())
                        .is_some_and(|suite| suite.contains_key(&test.signature))
                {
                    qualified.into_owned()
                } else {
                    short.to_owned()
                };
                let mut gas_used = test.result.kind.report();
                // Failed corpus replays depend on the local corpus, so they are not snapshotted.
                if let TestKindReport::Fuzz { failed_corpus_replays, .. }
                | TestKindReport::Invariant { failed_corpus_replays, .. } = &mut gas_used
                {
                    *failed_corpus_replays = 0;
                }
                GasSnapshotEntry { contract_name, signature: test.signature.clone(), gas_used }
            })
            .collect_vec();

        if self.asc {
            tests.sort_by_key(|a| a.gas_used.gas());
        } else if self.desc {
            tests.sort_by_key(|b| std::cmp::Reverse(b.gas_used.gas()))
        }

        tests
    }
}

/// Expands merged invariant campaigns into per-predicate gas snapshot rows.
fn expand_invariant_snapshot_entries(test: SuiteTestResult) -> Vec<SuiteTestResult> {
    if !test.result.kind.is_invariant() || test.result.invariant_predicate_results.len() <= 1 {
        return vec![test];
    }

    test.result
        .invariant_predicate_results
        .iter()
        .map(|predicate| {
            let mut expanded = test.clone();
            expanded.signature = format!("{}()", predicate.name);
            expanded
        })
        .collect()
}

/// A general entry in a gas snapshot file
///
/// Has the form:
///   `<signature>(gas:? 40181)` for normal tests
///   `<signature>(runs: 256, μ: 40181, ~: 40181)` for fuzz tests
///   `<signature>(runs: 256, calls: 40181, reverts: 40181)` for invariant tests
///   `<signature>(best: -2, runs: 1, calls: 2)` for optimization invariant tests
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GasSnapshotEntry {
    /// The artifact ID when the contract name and signature collide, otherwise the contract name.
    pub contract_name: String,
    pub signature: String,
    pub gas_used: TestKindReport,
}

impl FromStr for GasSnapshotEntry {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let cap = RE_BASIC_SNAPSHOT_ENTRY
            .captures(s)
            .ok_or_else(|| format!("Could not extract Snapshot Entry for {s}"))?;
        let contract_name = cap
            .name("file")
            .ok_or_else(|| format!("Could not extract Snapshot Entry for {s}"))?
            .as_str()
            .to_string();
        let signature = cap
            .name("sig")
            .ok_or_else(|| format!("Could not extract Snapshot Entry for {s}"))?
            .as_str()
            .to_string();

        let gas_used = if let Some(gas) = cap.name("gas") {
            TestKindReport::Unit { gas: parse_snapshot_value(gas.as_str(), "gas")? }
        } else if let Some(runs) = cap.name("runs") {
            let avg = cap
                .name("avg")
                .ok_or_else(|| format!("Could not extract Snapshot Entry for {s}"))?;
            let med = cap
                .name("med")
                .ok_or_else(|| format!("Could not extract Snapshot Entry for {s}"))?;
            TestKindReport::Fuzz {
                runs: parse_snapshot_value(runs.as_str(), "runs")?,
                median_gas: parse_snapshot_value(med.as_str(), "median gas")?,
                mean_gas: parse_snapshot_value(avg.as_str(), "mean gas")?,
                failed_corpus_replays: 0,
            }
        } else if let Some(best) = cap.name("best") {
            TestKindReport::Invariant {
                runs: parse_snapshot_value(&cap["opt_runs"], "runs")?,
                calls: parse_snapshot_value(&cap["opt_calls"], "calls")?,
                reverts: 0,
                failed_corpus_replays: 0,
                optimization_best_value: Some(parse_snapshot_value(best.as_str(), "best")?),
            }
        } else {
            let runs = cap
                .name("invruns")
                .ok_or_else(|| format!("Could not extract Snapshot Entry for {s}"))?;
            let calls = cap
                .name("calls")
                .ok_or_else(|| format!("Could not extract Snapshot Entry for {s}"))?;
            let reverts = cap
                .name("reverts")
                .ok_or_else(|| format!("Could not extract Snapshot Entry for {s}"))?;
            TestKindReport::Invariant {
                runs: parse_snapshot_value(runs.as_str(), "runs")?,
                calls: parse_snapshot_value(calls.as_str(), "calls")?,
                reverts: parse_snapshot_value(reverts.as_str(), "reverts")?,
                failed_corpus_replays: 0,
                optimization_best_value: None,
            }
        };

        Ok(Self { contract_name, signature, gas_used })
    }
}

fn parse_snapshot_value<T: FromStr>(value: &str, field: &str) -> Result<T, String> {
    value.parse().map_err(|_| format!("invalid {field} value `{value}` in gas snapshot"))
}

type GasSnapshot = HashMap<String, HashMap<String, TestKindReport>>;

/// Reads gas snapshot entries from a gas snapshot file.
fn read_gas_snapshot(path: impl AsRef<Path>) -> Result<GasSnapshot> {
    let path = path.as_ref();
    let mut entries = GasSnapshot::default();
    for (line_number, line) in io::BufReader::new(
        fs::File::open(path)
            .wrap_err(format!("failed to read snapshot file \"{}\"", path.display()))?,
    )
    .lines()
    .enumerate()
    {
        let line_number = line_number + 1;
        let line = line.wrap_err_with(|| {
            format!("failed to read snapshot file \"{}\" at line {line_number}", path.display())
        })?;
        let entry = GasSnapshotEntry::from_str(&line)
            .map_err(|err| eyre::eyre!(err))
            .wrap_err_with(|| {
                format!(
                    "failed to parse snapshot file \"{}\" at line {line_number}",
                    path.display()
                )
            })?;
        let previous =
            entries.entry(entry.contract_name).or_default().insert(entry.signature, entry.gas_used);
        eyre::ensure!(
            previous.is_none(),
            "duplicate entry in snapshot file \"{}\" at line {line_number}; regenerate it with `forge snapshot`",
            path.display()
        );
    }
    Ok(entries)
}

/// Writes a series of tests to a gas snapshot file after sorting them.
fn write_to_gas_snapshot_file(
    tests: &[GasSnapshotEntry],
    path: impl AsRef<Path>,
    _format: Option<Format>,
) -> Result<()> {
    let mut reports = tests
        .iter()
        .map(|test| format!("{}:{} {}", test.contract_name, test.signature, test.gas_used))
        .collect::<Vec<_>>();

    // sort all reports
    reports.sort();

    let content = reports.join("\n");
    Ok(fs::write(path, content)?)
}

fn build_gas_snapshot_table(tests: &[GasSnapshotEntry]) -> Table {
    let mut table = shell::table();

    table.set_header(vec![
        Cell::new("Contract").fg(Color::Cyan),
        Cell::new("Signature").fg(Color::Cyan),
        Cell::new("Report").fg(Color::Cyan),
    ]);

    for test in tests {
        let mut row = Row::new();
        row.add_cell(Cell::new(&test.contract_name));
        row.add_cell(Cell::new(&test.signature));
        row.add_cell(Cell::new(&test.gas_used));
        table.add_row(row);
    }

    table
}

/// A Gas snapshot entry diff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GasSnapshotDiff {
    pub signature: String,
    pub source_gas_used: TestKindReport,
    pub target_gas_used: TestKindReport,
}

impl GasSnapshotDiff {
    /// Returns the gas diff
    ///
    /// `> 0` if the source used more gas
    /// `< 0` if the target used more gas
    const fn gas_change(&self) -> i128 {
        self.source_gas_used.gas() as i128 - self.target_gas_used.gas() as i128
    }

    /// Determines the percentage change
    fn gas_diff(&self) -> f64 {
        let target_gas = self.target_gas_used.gas();
        if target_gas > 0 {
            self.gas_change() as f64 / target_gas as f64
        } else if self.source_gas_used.gas() == 0 {
            // No percentage change when both values are zero.
            0.0
        } else {
            // Preserve an unbounded increase from zero.
            f64::INFINITY
        }
    }
}

/// Compares the set of tests with an existing gas snapshot.
///
/// Returns true all tests match
fn check(tests: Vec<GasSnapshotEntry>, snaps: &GasSnapshot, tolerance: Option<u32>) -> bool {
    let mut has_diff = false;
    for test in tests {
        if let Some(target_gas) =
            snaps.get(&test.contract_name).and_then(|suite| suite.get(&test.signature))
        {
            // Rows without gas, such as invariant campaigns, have nothing to compare.
            if !test.gas_used.has_gas() && !target_gas.has_gas() {
                continue;
            }
            let source_gas = test.gas_used;
            if !within_tolerance(source_gas.gas(), target_gas.gas(), tolerance) {
                let _ = sh_eprintln!(
                    "Diff in \"{}::{}\": consumed \"{}\" gas, expected \"{}\" gas ",
                    test.contract_name,
                    test.signature,
                    source_gas,
                    target_gas
                );
                has_diff = true;
            }
        } else {
            let _ = sh_eprintln!(
                "No matching snapshot entry found for \"{}::{}\" in snapshot file",
                test.contract_name,
                test.signature
            );
            has_diff = true;
        }
    }
    !has_diff
}

/// Compare the set of tests with an existing gas snapshot.
fn diff(
    tests: Vec<GasSnapshotEntry>,
    snaps: &GasSnapshot,
    sort_order: DiffSortOrder,
) -> Result<()> {
    let mut diffs = Vec::with_capacity(tests.len());
    let mut new_tests = Vec::new();

    for test in tests {
        if let Some(target_gas_used) =
            snaps.get(&test.contract_name).and_then(|suite| suite.get(&test.signature))
        {
            // Rows without gas, such as invariant campaigns, have nothing to compare.
            if !test.gas_used.has_gas() && !target_gas_used.has_gas() {
                continue;
            }
            diffs.push(GasSnapshotDiff {
                source_gas_used: test.gas_used,
                signature: format!("{}::{}", test.contract_name, test.signature),
                target_gas_used: target_gas_used.clone(),
            });
        } else {
            // Track new tests
            new_tests.push(format!("{}::{}", test.contract_name, test.signature));
        }
    }

    let mut increased = 0;
    let mut decreased = 0;
    let mut unchanged = 0;
    let mut overall_gas_change = 0i128;
    let mut overall_gas_used = 0i128;

    // Sort based on user preference
    match sort_order {
        DiffSortOrder::Percentage => {
            // Default: sort by percentage change (smallest to largest)
            diffs.sort_by(|a, b| a.gas_diff().abs().total_cmp(&b.gas_diff().abs()));
        }
        DiffSortOrder::PercentageDesc => {
            // Sort by percentage change (largest to smallest)
            diffs.sort_by(|a, b| b.gas_diff().abs().total_cmp(&a.gas_diff().abs()));
        }
        DiffSortOrder::Absolute => {
            // Sort by absolute gas change (smallest to largest)
            diffs.sort_by_key(|d| d.gas_change().abs());
        }
        DiffSortOrder::AbsoluteDesc => {
            // Sort by absolute gas change (largest to smallest)
            diffs.sort_by_key(|d| std::cmp::Reverse(d.gas_change().abs()));
        }
    }

    for diff in &diffs {
        let gas_change = diff.gas_change();
        overall_gas_change += gas_change;
        overall_gas_used += diff.target_gas_used.gas() as i128;
        let gas_diff = diff.gas_diff();

        // Classify changes
        if gas_change > 0 {
            increased += 1;
        } else if gas_change < 0 {
            decreased += 1;
        } else {
            unchanged += 1;
        }

        // Display with icon and before/after values
        let icon = if gas_change > 0 {
            "↑".red().to_string()
        } else if gas_change < 0 {
            "↓".green().to_string()
        } else {
            "━".to_string()
        };

        sh_println!(
            "{} {} (gas: {} → {} | {} {})",
            icon,
            diff.signature,
            diff.target_gas_used.gas(),
            diff.source_gas_used.gas(),
            fmt_change(gas_change),
            fmt_pct_change(gas_diff)
        )?;
    }

    // Display new tests if any
    if !new_tests.is_empty() {
        sh_eprintln!("\n{}", "New tests:".yellow())?;
        for test in new_tests {
            sh_eprintln!("  {} {}", "+".green(), test)?;
        }
    }

    // Summary separator
    sh_eprintln!("\n{}", "-".repeat(80))?;

    let overall_gas_diff = if overall_gas_used > 0 {
        overall_gas_change as f64 / overall_gas_used as f64
    } else {
        0.0
    };

    sh_eprintln!(
        "Total tests: {}, {} {}, {} {}, {} {}",
        diffs.len(),
        "↑".red().to_string(),
        increased,
        "↓".green().to_string(),
        decreased,
        "━",
        unchanged
    )?;
    sh_eprintln!(
        "Overall gas change: {} ({})",
        fmt_change(overall_gas_change),
        fmt_pct_change(overall_gas_diff)
    )?;
    Ok(())
}

fn fmt_pct_change(change: f64) -> String {
    let change_pct = change * 100.0;
    match change.total_cmp(&0.0) {
        Ordering::Less => format!("{change_pct:.3}%").green().to_string(),
        Ordering::Equal => {
            format!("{change_pct:.3}%")
        }
        Ordering::Greater => format!("{change_pct:.3}%").red().to_string(),
    }
}

fn fmt_change(change: i128) -> String {
    match change.cmp(&0) {
        Ordering::Less => format!("{change}").green().to_string(),
        Ordering::Equal => change.to_string(),
        Ordering::Greater => format!("{change}").red().to_string(),
    }
}

/// Returns true of the difference between the gas values exceeds the tolerance
///
/// If `tolerance` is `None`, then this returns `true` if both gas values are equal
fn within_tolerance(source_gas: u64, target_gas: u64, tolerance_pct: Option<u32>) -> bool {
    if let Some(tolerance) = tolerance_pct {
        let (hi, lo) = if source_gas > target_gas {
            (source_gas, target_gas)
        } else {
            (target_gas, source_gas)
        };
        if hi == 0 {
            // No percentage difference when both values are zero.
            return true;
        }
        // Compare `(hi - lo) / hi <= tolerance / 100` without floating point, so that a deviation
        // exactly at the tolerance, including a tolerance of zero, counts as within it.
        u128::from(hi - lo) * 100 <= u128::from(tolerance) * u128::from(hi)
    } else {
        source_gas == target_gas
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::I256;

    #[test]
    fn test_tolerance() {
        assert!(within_tolerance(100, 105, Some(5)));
        assert!(within_tolerance(105, 100, Some(5)));
        assert!(!within_tolerance(100, 106, Some(5)));
        assert!(!within_tolerance(106, 100, Some(5)));
        assert!(within_tolerance(100, 100, None));
        assert!(within_tolerance(0, 0, Some(5)));
        assert!(within_tolerance(100, 100, Some(0)));
        assert!(!within_tolerance(100, 101, Some(0)));
        assert!(within_tolerance(95, 100, Some(5)));
        assert!(within_tolerance(100, 95, Some(5)));
        assert!(!within_tolerance(94, 100, Some(5)));
    }

    #[test]
    fn can_parse_basic_gas_snapshot_entry() {
        let s = "test/a:b(c)/Test.t.sol:Test:deposit() (gas: 7222)";
        let entry = GasSnapshotEntry::from_str(s).unwrap();
        assert_eq!(
            entry,
            GasSnapshotEntry {
                contract_name: "test/a:b(c)/Test.t.sol:Test".to_string(),
                signature: "deposit()".to_string(),
                gas_used: TestKindReport::Unit { gas: 7222 }
            }
        );
    }

    #[test]
    fn can_parse_fuzz_gas_snapshot_entry() {
        let s = "Test:deposit() (runs: 256, μ: 100, ~:200)";
        let entry = GasSnapshotEntry::from_str(s).unwrap();
        assert_eq!(
            entry,
            GasSnapshotEntry {
                contract_name: "Test".to_string(),
                signature: "deposit()".to_string(),
                gas_used: TestKindReport::Fuzz {
                    runs: 256,
                    median_gas: 200,
                    mean_gas: 100,
                    failed_corpus_replays: 0
                }
            }
        );
    }

    #[test]
    fn can_parse_invariant_gas_snapshot_entry() {
        let s = "Test:deposit() (runs: 256, calls: 100, reverts: 200)";
        let entry = GasSnapshotEntry::from_str(s).unwrap();
        assert_eq!(
            entry,
            GasSnapshotEntry {
                contract_name: "Test".to_string(),
                signature: "deposit()".to_string(),
                gas_used: TestKindReport::Invariant {
                    runs: 256,
                    calls: 100,
                    reverts: 200,
                    failed_corpus_replays: 0,
                    optimization_best_value: None,
                }
            }
        );
    }

    #[test]
    fn can_parse_invariant_gas_snapshot_entry2() {
        let s = "ERC20Invariants:invariantBalanceSum() (runs: 256, calls: 3840, reverts: 2388)";
        let entry = GasSnapshotEntry::from_str(s).unwrap();
        assert_eq!(
            entry,
            GasSnapshotEntry {
                contract_name: "ERC20Invariants".to_string(),
                signature: "invariantBalanceSum()".to_string(),
                gas_used: TestKindReport::Invariant {
                    runs: 256,
                    calls: 3840,
                    reverts: 2388,
                    failed_corpus_replays: 0,
                    optimization_best_value: None,
                }
            }
        );
    }

    #[test]
    fn can_parse_legacy_failed_corpus_replays() {
        let fuzz = "Test:fuzz(uint256) (runs: 256, μ: 100, ~: 90, failed corpus replays: 1)";
        assert_eq!(
            GasSnapshotEntry::from_str(fuzz).unwrap().gas_used,
            TestKindReport::Fuzz {
                runs: 256,
                mean_gas: 100,
                median_gas: 90,
                failed_corpus_replays: 0
            }
        );
        let invariant =
            "Test:invariant() (runs: 32, calls: 640, reverts: 3, failed corpus replays: 2)";
        assert_eq!(
            GasSnapshotEntry::from_str(invariant).unwrap().gas_used,
            TestKindReport::Invariant {
                runs: 32,
                calls: 640,
                reverts: 3,
                failed_corpus_replays: 0,
                optimization_best_value: None,
            }
        );
    }

    #[test]
    fn round_trips_optimization_invariant_snapshot() {
        for best in [I256::MIN, I256::ZERO, I256::MAX] {
            let report = TestKindReport::Invariant {
                runs: 1,
                calls: 2,
                reverts: 0,
                failed_corpus_replays: 0,
                optimization_best_value: Some(best),
            };
            let entry =
                format!("Test:invariant_score() {report}").parse::<GasSnapshotEntry>().unwrap();
            assert_eq!(entry.gas_used, report);
        }
    }

    #[test]
    fn rejects_overflowing_gas_snapshot_values() {
        let u64_overflow = (u64::MAX as u128 + 1).to_string();
        let usize_overflow = (usize::MAX as u128 + 1).to_string();
        let cases = [
            (
                format!("Example:testFoo() (gas: {u64_overflow})"),
                format!("invalid gas value `{u64_overflow}` in gas snapshot"),
            ),
            (
                format!("Example:testFoo() (runs: {usize_overflow}, μ: 1, ~: 1)"),
                format!("invalid runs value `{usize_overflow}` in gas snapshot"),
            ),
            (
                format!("Example:testFoo() (runs: 1, μ: {u64_overflow}, ~: 1)"),
                format!("invalid mean gas value `{u64_overflow}` in gas snapshot"),
            ),
            (
                format!("Example:testFoo() (runs: 1, μ: 1, ~: {u64_overflow})"),
                format!("invalid median gas value `{u64_overflow}` in gas snapshot"),
            ),
            (
                format!("Example:invariantFoo() (runs: {usize_overflow}, calls: 1, reverts: 1)"),
                format!("invalid runs value `{usize_overflow}` in gas snapshot"),
            ),
            (
                format!("Example:invariantFoo() (runs: 1, calls: {usize_overflow}, reverts: 1)"),
                format!("invalid calls value `{usize_overflow}` in gas snapshot"),
            ),
            (
                format!("Example:invariantFoo() (runs: 1, calls: 1, reverts: {usize_overflow})"),
                format!("invalid reverts value `{usize_overflow}` in gas snapshot"),
            ),
        ];

        for (snapshot, expected) in cases {
            assert_eq!(GasSnapshotEntry::from_str(&snapshot).unwrap_err(), expected);
        }
    }

    #[test]
    fn accepts_maximum_gas_snapshot_values() {
        let unit = format!("Example:testFoo() (gas: {})", u64::MAX);
        assert_eq!(
            GasSnapshotEntry::from_str(&unit).unwrap().gas_used,
            TestKindReport::Unit { gas: u64::MAX }
        );

        let fuzz =
            format!("Example:testFoo() (runs: {}, μ: {}, ~: {})", usize::MAX, u64::MAX, u64::MAX);
        assert_eq!(
            GasSnapshotEntry::from_str(&fuzz).unwrap().gas_used,
            TestKindReport::Fuzz {
                runs: usize::MAX,
                median_gas: u64::MAX,
                mean_gas: u64::MAX,
                failed_corpus_replays: 0,
            }
        );

        let invariant = format!(
            "Example:invariantFoo() (runs: {}, calls: {}, reverts: {})",
            usize::MAX,
            usize::MAX,
            usize::MAX
        );
        assert_eq!(
            GasSnapshotEntry::from_str(&invariant).unwrap().gas_used,
            TestKindReport::Invariant {
                runs: usize::MAX,
                calls: usize::MAX,
                reverts: usize::MAX,
                failed_corpus_replays: 0,
                optimization_best_value: None,
            }
        );
    }

    #[test]
    fn reports_snapshot_path_and_line_for_invalid_values() {
        let snapshot = tempfile::NamedTempFile::new().unwrap();
        fs::write(
            snapshot.path(),
            "Example:testFoo() (gas: 1)\nExample:testBar() (gas: 18446744073709551616)",
        )
        .unwrap();

        let error = read_gas_snapshot(snapshot.path()).unwrap_err();

        assert_eq!(
            format!("{error:#}"),
            format!(
                "failed to parse snapshot file \"{}\" at line 2: invalid gas value `18446744073709551616` in gas snapshot",
                snapshot.path().display()
            )
        );
    }
}
