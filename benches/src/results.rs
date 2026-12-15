use crate::{RepoConfig, symbolic::Sidecar};
use eyre::{Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
    process::Command,
    thread,
};

/// Hyperfine benchmark result
#[derive(Debug, Deserialize, Serialize)]
pub struct HyperfineResult {
    #[serde(skip_serializing)]
    pub command: String,
    pub mean: f64,
    pub stddev: Option<f64>,
    pub median: f64,
    pub user: f64,
    pub system: f64,
    pub min: f64,
    pub max: f64,
    pub times: Vec<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_codes: Option<Vec<i32>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parameters: Option<HashMap<String, serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbolic: Option<SymbolicBenchmarkSummary>,
    #[serde(skip)]
    pub symbolic_sidecar: Option<Sidecar>,
}

/// Aggregated symbolic counters for one benchmark run.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct SymbolicBenchmarkSummary {
    pub tests: usize,
    pub passed: usize,
    pub failed: usize,
    pub incomplete: usize,
    pub paths: u64,
    pub solver_queries: u64,
    pub smt_queries: u64,
    pub sat_queries: u64,
    pub model_queries: u64,
    pub sat_cache_hits: u64,
    pub model_cache_hits: u64,
    pub heuristic_witnesses: u64,
    pub solver_time_ms: u64,
    pub smt_input_bytes: u64,
    pub smt_max_query_bytes: u64,
    pub smt_build_time_ms: u64,
    pub smt_max_query_time_ms: u64,
}

/// Hyperfine JSON output format
#[derive(Debug, Deserialize, Serialize)]
pub struct HyperfineOutput {
    pub results: Vec<HyperfineResult>,
}

impl HyperfineOutput {
    /// Parses the output of `hyperfine --export-json`. Hyperfine 2 sets `schema_version` to 2 and
    /// moves the statistics under `summary` and each run's times under `measurements`.
    pub fn parse(json: &str) -> Result<Self> {
        let mut value = serde_json::from_str::<serde_json::Value>(json)?;
        match value.get("schema_version") {
            None => Ok(serde_json::from_value(value)?),
            Some(version) if *version == 1 => Ok(serde_json::from_value(value)?),
            Some(version) if *version == 2 => {
                let results =
                    serde_json::from_value::<Vec<HyperfineResultV2>>(value["results"].take())?;
                Ok(Self { results: results.into_iter().map(Into::into).collect() })
            }
            Some(version) => bail!("unsupported hyperfine JSON schema_version {version}"),
        }
    }
}

/// A result in hyperfine's schema version 2.
#[derive(Deserialize)]
struct HyperfineResultV2 {
    command: String,
    measurements: Vec<HyperfineMeasurementV2>,
    summary: HyperfineSummaryV2,
}

#[derive(Deserialize)]
struct HyperfineMeasurementV2 {
    time_wall_clock: HyperfineQuantityV2,
    exit_code: Option<i32>,
}

#[derive(Deserialize)]
struct HyperfineQuantityV2 {
    value: f64,
}

#[derive(Deserialize)]
struct HyperfineSummaryV2 {
    time_wall_clock: HyperfineStatsV2,
    time_user: HyperfineStatsV2,
    time_system: HyperfineStatsV2,
}

#[derive(Deserialize)]
struct HyperfineStatsV2 {
    mean: f64,
    stddev: Option<f64>,
    median: f64,
    min: f64,
    max: f64,
}

impl From<HyperfineResultV2> for HyperfineResult {
    fn from(result: HyperfineResultV2) -> Self {
        let HyperfineResultV2 { command, measurements, summary } = result;
        let wall_clock = summary.time_wall_clock;
        Self {
            command,
            mean: wall_clock.mean,
            stddev: wall_clock.stddev,
            median: wall_clock.median,
            user: summary.time_user.mean,
            system: summary.time_system.mean,
            min: wall_clock.min,
            max: wall_clock.max,
            times: measurements.iter().map(|m| m.time_wall_clock.value).collect(),
            exit_codes: measurements.iter().map(|m| m.exit_code).collect(),
            // Version 2 nests each parameter value, and foundry-bench passes no parameters.
            parameters: None,
            symbolic: None,
            symbolic_sidecar: None,
        }
    }
}

/// Aggregated benchmark results
#[derive(Debug, Default)]
pub struct BenchmarkResults {
    /// Map of benchmark_name -> version -> repo -> result
    pub data: HashMap<String, HashMap<String, HashMap<String, HyperfineResult>>>,
    /// Track the baseline version for comparison
    pub baseline_version: Option<String>,
    /// Map of version name -> full version details
    pub version_details: HashMap<String, String>,
}

/// Common benchmark result format.
#[derive(Debug, Serialize)]
pub struct CommonBenchmarkResult {
    pub schema_version: u8,
    pub repo: String,
    pub commit: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    pub runner: RunnerMetadata,
    pub benchmarks: Vec<CommonBenchmark>,
}

#[derive(Debug, Serialize)]
pub struct RunnerMetadata {
    pub os: &'static str,
    pub arch: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    pub logical_cpus: usize,
}

impl Default for RunnerMetadata {
    fn default() -> Self {
        Self {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            image: std::env::var("ImageOS").ok(),
            logical_cpus: thread::available_parallelism().map_or(1, |n| n.get()),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct CommonBenchmark {
    pub name: String,
    pub wall_time: Metric,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub counters: BTreeMap<String, Metric>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub solver: BTreeMap<String, Metric>,
}

#[derive(Debug, Serialize)]
pub struct Metric {
    pub value: f64,
    pub unit: &'static str,
    pub statistic: &'static str,
}

impl BenchmarkResults {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_baseline_version(&mut self, version: String) {
        self.baseline_version = Some(version);
    }

    pub fn add_result(
        &mut self,
        benchmark: &str,
        version: &str,
        repo: &str,
        result: HyperfineResult,
    ) {
        self.data
            .entry(benchmark.to_string())
            .or_default()
            .entry(version.to_string())
            .or_default()
            .insert(repo.to_string(), result);
    }

    pub fn add_version_details(&mut self, version: &str, details: String) {
        self.version_details.insert(version.to_string(), details);
    }

    /// Generate a JSON summary mapping `"benchmark/repo"` to its full
    /// [`HyperfineResult`], including wall-time statistics and, when available,
    /// aggregated symbolic solver counters.
    ///
    /// Consumed by the nightly regression comparison script.
    pub fn generate_json_summary(&self, versions: &[String]) -> HashMap<String, &HyperfineResult> {
        let mut summary = HashMap::new();
        for (benchmark_name, version_data) in &self.data {
            for version in versions {
                if let Some(repo_data) = version_data.get(version) {
                    for (repo_name, result) in repo_data {
                        let key = format!("{benchmark_name}/{repo_name}");
                        summary.insert(key, result);
                    }
                }
            }
        }
        summary
    }

    /// Generate one version's results in the common benchmark schema.
    pub fn generate_common_result(
        &self,
        version: &str,
        repo: String,
        commit: String,
        pr: Option<u64>,
    ) -> CommonBenchmarkResult {
        let mut benchmarks = Vec::new();
        for (benchmark_name, version_data) in &self.data {
            if let Some(repo_data) = version_data.get(version) {
                for (repo_name, result) in repo_data {
                    let mut counters = BTreeMap::new();
                    let mut solver = BTreeMap::new();
                    if let Some(symbolic) = &result.symbolic {
                        for (name, value) in [
                            ("tests", symbolic.tests as f64),
                            ("passed", symbolic.passed as f64),
                            ("failed", symbolic.failed as f64),
                            ("incomplete", symbolic.incomplete as f64),
                            ("symbolic_paths", symbolic.paths as f64),
                        ] {
                            counters.insert(name.to_string(), Metric::total(value, "count"));
                        }
                        for (name, value, unit) in [
                            ("queries", symbolic.solver_queries as f64, "count"),
                            ("smt_queries", symbolic.smt_queries as f64, "count"),
                            ("sat_queries", symbolic.sat_queries as f64, "count"),
                            ("model_queries", symbolic.model_queries as f64, "count"),
                            ("sat_cache_hits", symbolic.sat_cache_hits as f64, "count"),
                            ("model_cache_hits", symbolic.model_cache_hits as f64, "count"),
                            ("heuristic_witnesses", symbolic.heuristic_witnesses as f64, "count"),
                            ("time", symbolic.solver_time_ms as f64 / 1000.0, "second"),
                        ] {
                            if value != 0.0 {
                                solver.insert(name.to_string(), Metric::total(value, unit));
                            }
                        }
                        if let Some(metrics) = result
                            .symbolic_sidecar
                            .as_ref()
                            .and_then(|sidecar| {
                                sidecar
                                    .samples
                                    .iter()
                                    .find(|sample| sample.wall_time_seconds == result.median)
                            })
                            .map(|sample| &sample.run.metrics)
                        {
                            for (name, value, unit, divisor) in [
                                ("smt_input_size", metrics.smt_input_bytes, "byte", 1.0),
                                ("smt_build_time", metrics.smt_build_time_ms, "second", 1000.0),
                            ] {
                                if let Some(value) = value {
                                    solver.insert(
                                        name.to_string(),
                                        Metric::total(value as f64 / divisor, unit),
                                    );
                                }
                            }
                            for (name, value, unit, divisor) in [
                                ("smt_max_query_size", metrics.smt_max_query_bytes, "byte", 1.0),
                                (
                                    "smt_max_query_time",
                                    metrics.smt_max_query_time_ms,
                                    "second",
                                    1000.0,
                                ),
                            ] {
                                if let Some(value) = value {
                                    solver.insert(
                                        name.to_string(),
                                        Metric::max(value as f64 / divisor, unit),
                                    );
                                }
                            }
                        }
                    }
                    benchmarks.push(CommonBenchmark {
                        name: format!("{benchmark_name}/{repo_name}"),
                        wall_time: Metric::mean(result.mean, "second"),
                        counters,
                        solver,
                    });
                }
            }
        }
        benchmarks.sort_unstable_by(|a, b| a.name.cmp(&b.name));

        CommonBenchmarkResult {
            schema_version: 1,
            repo,
            commit,
            pr,
            runner: RunnerMetadata::default(),
            benchmarks,
        }
    }

    pub fn generate_markdown(&self, versions: &[String], repos: &[RepoConfig]) -> String {
        let mut output = String::new();

        // Header
        output.push_str("# Foundry Benchmark Results\n\n");
        output.push_str(&format!(
            "**Date**: {}\n\n",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
        ));

        // Summary
        output.push_str("## Summary\n\n");
        // Count actual repos that have results
        let mut repos_with_results = std::collections::HashSet::new();
        for version_data in self.data.values() {
            for repo_data in version_data.values() {
                for repo_name in repo_data.keys() {
                    repos_with_results.insert(repo_name.clone());
                }
            }
        }
        output.push_str(&format!(
            "Benchmarked {} Foundry versions across {} repositories.\n\n",
            versions.len(),
            repos_with_results.len()
        ));

        // Repositories tested
        output.push_str("### Repositories Tested\n\n");
        for (i, repo) in repos.iter().enumerate() {
            output.push_str(&format!(
                "{}. [{}/{}](https://github.com/{}/{})\n",
                i + 1,
                repo.org,
                repo.repo,
                repo.org,
                repo.repo
            ));
        }
        output.push('\n');

        // Versions tested
        output.push_str("### Foundry Versions\n\n");
        for version in versions {
            if let Some(details) = self.version_details.get(version) {
                output.push_str(&format!("- **{version}**: {}\n", details.trim()));
            } else {
                output.push_str(&format!("- {version}\n"));
            }
        }
        output.push('\n');

        // Results for each benchmark type
        for (benchmark_name, version_data) in &self.data {
            output.push_str(&self.generate_benchmark_table(
                benchmark_name,
                version_data,
                versions,
                repos,
            ));
        }

        // System info
        output.push_str("## System Information\n\n");
        output.push_str(&format!("- **OS**: {}\n", std::env::consts::OS));
        output.push_str(&format!(
            "- **CPU**: {}\n",
            thread::available_parallelism().map_or(1, |n| n.get())
        ));
        output.push_str(&format!(
            "- **Rustc**: {}\n",
            get_rustc_version().unwrap_or_else(|_| "unknown".to_string())
        ));

        output
    }

    /// Generate a complete markdown table for a single benchmark type
    ///
    /// This includes the section header, table header, separator, and all rows
    fn generate_benchmark_table(
        &self,
        benchmark_name: &str,
        version_data: &HashMap<String, HashMap<String, HyperfineResult>>,
        versions: &[String],
        repos: &[RepoConfig],
    ) -> String {
        let mut output = String::new();

        // Section header
        output.push_str(&format!("## {}\n\n", format_benchmark_name(benchmark_name)));

        // Create table header
        output.push_str("| Repository |");
        for version in versions {
            output.push_str(&format!(" {version} |"));
        }
        output.push('\n');

        // Table separator
        output.push_str("|------------|");
        for _ in versions {
            output.push_str("----------|");
        }
        output.push('\n');

        // Table rows
        output.push_str(&generate_table_rows(version_data, versions, repos));
        output.push('\n');

        output
    }
}

impl Metric {
    const fn mean(value: f64, unit: &'static str) -> Self {
        Self { value, unit, statistic: "mean" }
    }

    const fn total(value: f64, unit: &'static str) -> Self {
        Self { value, unit, statistic: "total" }
    }

    const fn max(value: f64, unit: &'static str) -> Self {
        Self { value, unit, statistic: "max" }
    }
}

/// Generate table rows for benchmark results
///
/// This function creates the markdown table rows for each repository,
/// showing the benchmark results for each version.
fn generate_table_rows(
    version_data: &HashMap<String, HashMap<String, HyperfineResult>>,
    versions: &[String],
    repos: &[RepoConfig],
) -> String {
    let mut output = String::new();

    for repo in repos {
        output.push_str(&format!("| {} |", repo.name));

        for version in versions {
            let cell_content = get_benchmark_cell_content(version_data, version, &repo.name);
            output.push_str(&format!(" {cell_content} |"));
        }

        output.push('\n');
    }

    output
}

/// Get the content for a single benchmark table cell
///
/// Returns the formatted duration or "N/A" if no data is available.
/// The nested if-let statements handle the following cases:
/// 1. Check if version data exists
/// 2. Check if repository data exists for this version
fn get_benchmark_cell_content(
    version_data: &HashMap<String, HashMap<String, HyperfineResult>>,
    version: &str,
    repo_name: &str,
) -> String {
    // Check if we have data for this version
    if let Some(repo_data) = version_data.get(version) &&
    // Check if we have data for this repository
        let Some(result) = repo_data.get(repo_name)
    {
        if let Some(symbolic) = &result.symbolic {
            let status = format_symbolic_status(symbolic);
            let has_smt_size_metrics = symbolic.smt_queries == 0
                || symbolic.smt_input_bytes != 0
                || symbolic.smt_max_query_bytes != 0;
            let smt_input_bytes = if has_smt_size_metrics {
                format_bytes(symbolic.smt_input_bytes)
            } else {
                "n/a".to_string()
            };
            let smt_max_query_bytes = if has_smt_size_metrics {
                format_bytes(symbolic.smt_max_query_bytes)
            } else {
                "n/a".to_string()
            };
            return format!(
                "{}<br/>{}, solver {}ms<br/>SMT: {} queries, {} total, {} max",
                format_duration_seconds(result.mean),
                status,
                symbolic.solver_time_ms,
                symbolic.smt_queries,
                smt_input_bytes,
                smt_max_query_bytes
            );
        }
        return format_duration_seconds(result.mean);
    }

    "N/A".to_string()
}

/// Insert `version` before the extension of the `--json-output` filename, e.g.
/// `summary.json` + `local` -> `summary-local.json`.
pub fn versioned_summary_filename(json_output: &Path, version: &str) -> String {
    let stem =
        json_output.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let stem = if stem.is_empty() { "summary" } else { &stem };
    match json_output.extension() {
        Some(ext) => format!("{stem}-{version}.{}", ext.to_string_lossy()),
        None => format!("{stem}-{version}"),
    }
}

pub fn format_benchmark_name(name: &str) -> String {
    match name {
        "forge_test" => "Forge Test",
        "forge_test_filtered" => "Forge Test (Warm Cache)",
        "forge_build_no_cache" => "Forge Build (No Cache)",
        "forge_build_with_cache" => "Forge Build (With Cache)",
        "forge_fuzz_test" => "Forge Fuzz Test",
        "forge_coverage" => "Forge Coverage",
        "forge_isolate_test" => "Forge Test (Isolated)",
        "forge_symbolic_test" => "Forge Symbolic Test",
        _ => name,
    }
    .to_string()
}

fn format_symbolic_status(symbolic: &SymbolicBenchmarkSummary) -> String {
    let mut parts = Vec::new();
    if symbolic.passed != 0 {
        parts.push(format!("{} pass", symbolic.passed));
    }
    if symbolic.incomplete != 0 {
        parts.push(format!("{} incomplete", symbolic.incomplete));
    }
    if symbolic.failed != 0 {
        parts.push(format!("{} fail", symbolic.failed));
    }
    if parts.is_empty() { format!("{} tests", symbolic.tests) } else { parts.join(", ") }
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    let bytes = bytes as f64;
    if bytes < KIB {
        format!("{bytes:.0} B")
    } else if bytes < MIB {
        format!("{:.1} KiB", bytes / KIB)
    } else {
        format!("{:.1} MiB", bytes / MIB)
    }
}

pub fn format_duration_seconds(seconds: f64) -> String {
    if seconds < 0.001 {
        format!("{:.2} ms", seconds * 1000.0)
    } else if seconds < 1.0 {
        format!("{seconds:.3} s")
    } else if seconds < 60.0 {
        format!("{seconds:.2} s")
    } else {
        let minutes = (seconds / 60.0).floor();
        let remaining_seconds = seconds % 60.0;
        format!("{minutes:.0}m {remaining_seconds:.1}s")
    }
}

pub fn get_rustc_version() -> Result<String> {
    let output = Command::new("rustc").arg("--version").output()?;

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hyperfine_result(command: &str, mean: f64) -> HyperfineResult {
        HyperfineResult {
            command: command.to_string(),
            mean,
            stddev: Some(0.02),
            median: mean,
            user: mean * 0.9,
            system: mean * 0.1,
            min: mean - 0.05,
            max: mean + 0.05,
            times: vec![mean - 0.01, mean, mean + 0.01],
            exit_codes: None,
            parameters: None,
            symbolic: None,
            symbolic_sidecar: None,
        }
    }

    #[test]
    fn versioned_summary_filename_inserts_version() {
        assert_eq!(
            versioned_summary_filename(Path::new("forge_test_bench.json"), "local"),
            "forge_test_bench-local.json"
        );
        assert_eq!(
            versioned_summary_filename(Path::new("summary.json"), "stable"),
            "summary-stable.json"
        );
        assert_eq!(versioned_summary_filename(Path::new("summary"), "nightly"), "summary-nightly");
    }

    #[test]
    fn json_summaries_are_isolated_by_version() {
        let mut results = BenchmarkResults::new();
        results.add_result("forge_test", "master", "solady", hyperfine_result("forge test", 1.0));
        results.add_result("forge_test", "local", "solady", hyperfine_result("forge test", 2.0));

        let dir = tempfile::tempdir().unwrap();
        let output = Path::new("summary.json");
        for version in ["master", "local"] {
            let summary = results.generate_json_summary(&[version.to_string()]);
            let path = dir.path().join(versioned_summary_filename(output, version));
            std::fs::write(path, serde_json::to_vec(&summary).unwrap()).unwrap();
        }

        let master: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("summary-master.json")).unwrap())
                .unwrap();
        let local: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("summary-local.json")).unwrap())
                .unwrap();
        assert_eq!(master["forge_test/solady"]["mean"], 1.0);
        assert_eq!(local["forge_test/solady"]["mean"], 2.0);
    }

    #[test]
    fn json_summary_includes_symbolic_counters() {
        let mut results = BenchmarkResults::new();

        // A symbolic run carries the aggregated solver counters.
        let mut symbolic_run = hyperfine_result("forge test --symbolic --json", 1.2345);
        symbolic_run.symbolic = Some(SymbolicBenchmarkSummary {
            tests: 3,
            passed: 3,
            failed: 0,
            incomplete: 0,
            paths: 42,
            solver_queries: 100,
            smt_queries: 80,
            sat_queries: 5,
            model_queries: 2,
            sat_cache_hits: 1,
            model_cache_hits: 0,
            heuristic_witnesses: 0,
            solver_time_ms: 1234,
            smt_input_bytes: 5000,
            smt_max_query_bytes: 900,
            smt_build_time_ms: 12,
            smt_max_query_time_ms: 34,
        });
        results.add_result("forge_symbolic_test", "local", "solady", symbolic_run);

        // A plain run has no symbolic block, so `symbolic` is skipped.
        results.add_result("forge_test", "local", "solady", hyperfine_result("forge test", 2.5));

        let summary = results.generate_json_summary(&["local".to_string()]);
        let json = serde_json::to_string_pretty(&summary).unwrap();

        // The serialized entry omits `command` but keeps every timing field.
        assert!(!json.contains("\"command\""));
        assert!(json.contains("\"times\""));

        // Symbolic run exposes wall-time stats and every solver counter.
        let symbolic = &summary["forge_symbolic_test/solady"];
        assert_eq!(symbolic.mean, 1.2345);
        let counters = symbolic.symbolic.as_ref().expect("symbolic counters present");
        assert_eq!(counters.solver_queries, 100);
        assert_eq!(counters.smt_input_bytes, 5000);
        assert_eq!(counters.passed, 3);

        // Plain run keeps timing stats but omits the symbolic block.
        let plain = &summary["forge_test/solady"];
        assert_eq!(plain.mean, 2.5);
        assert!(plain.symbolic.is_none());

        let common = results.generate_common_result(
            "local",
            "foundry-rs/foundry".to_string(),
            "0123456789abcdef".to_string(),
            None,
        );
        let common = serde_json::to_value(common).unwrap();
        assert_eq!(common["schema_version"], 1);
        assert_eq!(common["repo"], "foundry-rs/foundry");
        assert_eq!(common["benchmarks"][0]["name"], "forge_symbolic_test/solady");
        assert_eq!(common["benchmarks"][0]["wall_time"]["unit"], "second");
        assert_eq!(common["benchmarks"][0]["solver"]["queries"]["value"], 100.0);
        assert!(common.get("pr").is_none());
    }

    #[test]
    fn parses_hyperfine_json_schemas() {
        let legacy = r#"{"results": [{"command": "forge test", "mean": 2.0, "stddev": 0.1,
            "median": 1.9, "user": 1.5, "system": 0.3, "min": 1.8, "max": 2.2,
            "times": [1.8, 2.2], "exit_codes": [0, 0]}]}"#;
        let result = HyperfineOutput::parse(legacy).unwrap().results.remove(0);
        assert_eq!(result.command, "forge test");
        assert_eq!(
            (result.mean, result.stddev, result.median, result.min, result.max),
            (2.0, Some(0.1), 1.9, 1.8, 2.2)
        );
        assert_eq!((result.user, result.system), (1.5, 0.3));
        assert_eq!(result.times, [1.8, 2.2]);
        assert_eq!(result.exit_codes, Some(vec![0, 0]));

        // Trimmed from `hyperfine --runs 1 --export-json` 2.0.0 output.
        let current = r#"{"schema_version": 2,
            "metadata": {"hyperfine_version": "2.0.0", "start_time": "2026-12-15T17:26:21Z",
                "platform": {"os": "Linux", "architecture": "x86_64"}},
            "primary_metric": "time_wall_clock",
            "results": [{"command": "true",
                "measurements": [{
                    "time_wall_clock": {"value": 0.0023, "unit": "second"},
                    "time_user": {"value": 0.0009, "unit": "second"},
                    "time_system": {"value": 0.0, "unit": "second"},
                    "exit_code": 0}],
                "summary": {
                    "time_system": {"unit": "second", "count": 1, "mean": 0.0, "stddev": null,
                        "median": 0.0, "min": 0.0, "max": 0.0},
                    "time_user": {"unit": "second", "count": 1, "mean": 0.0009, "stddev": null,
                        "median": 0.0009, "min": 0.0009, "max": 0.0009},
                    "time_wall_clock": {"unit": "second", "count": 1, "mean": 0.0023,
                        "stddev": null, "median": 0.0023, "min": 0.0023, "max": 0.0023}}}]}"#;
        let result = HyperfineOutput::parse(current).unwrap().results.remove(0);
        assert_eq!(result.command, "true");
        assert_eq!(
            (result.mean, result.stddev, result.median, result.min, result.max),
            (0.0023, None, 0.0023, 0.0023, 0.0023)
        );
        assert_eq!((result.user, result.system), (0.0009, 0.0));
        assert_eq!(result.times, [0.0023]);
        assert_eq!(result.exit_codes, Some(vec![0]));

        for (version, error) in [("3", "3"), (r#""2""#, r#""2""#)] {
            let json = format!(r#"{{"schema_version": {version}, "results": []}}"#);
            assert_eq!(
                HyperfineOutput::parse(&json).unwrap_err().to_string(),
                format!("unsupported hyperfine JSON schema_version {error}")
            );
        }
    }
}
