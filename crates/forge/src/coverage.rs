//! Coverage reports.

use crate::result::{TestKind, TestOutcome, TestResult, TestStatus};
use alloy_primitives::map::{HashMap, HashSet};
use comfy_table::{
    Attribute, Cell, Color, Row, Table,
    presets::{ASCII_FULL, ASCII_MARKDOWN},
};
use foundry_common::{fs, shell};
use foundry_compilers::artifacts::Source;
use foundry_evm::core::bytecode::InstIter;
use semver::Version;
use serde::{Serialize, ser::SerializeSeq};
use std::{
    collections::{BTreeMap, hash_map},
    io::Write,
    path::{Component, Path, PathBuf},
};

pub use foundry_evm::coverage::*;

/// A coverage reporter.
pub trait CoverageReporter {
    /// Returns a debug string for the reporter.
    fn name(&self) -> &'static str;

    /// Returns `true` if the reporter needs source maps for the final report.
    fn needs_source_maps(&self) -> bool {
        false
    }

    /// Runs the reporter.
    fn report(&mut self, report: &CoverageReport) -> eyre::Result<()>;
}

/// A simple summary reporter that prints the coverage results in a table.
pub struct CoverageSummaryReporter {
    /// The summary table.
    table: Table,
    /// The total coverage of the entire project.
    total: CoverageSummary,
}

impl Default for CoverageSummaryReporter {
    fn default() -> Self {
        let mut table = Table::new();
        if shell::is_markdown() {
            table.load_style(ASCII_MARKDOWN);
        } else {
            table.load_style(ASCII_FULL.with_rounded_corners());
        }

        table.set_header(vec![
            Cell::new("File"),
            Cell::new("% Lines"),
            Cell::new("% Statements"),
            Cell::new("% Branches"),
            Cell::new("% Funcs"),
        ]);

        Self { table, total: CoverageSummary::new() }
    }
}

impl CoverageSummaryReporter {
    fn add_row(&mut self, name: impl Into<Cell>, summary: CoverageSummary) {
        let mut row = Row::new();
        row.add_cell(name.into())
            .add_cell(format_cell(summary.line_hits, summary.line_count))
            .add_cell(format_cell(summary.statement_hits, summary.statement_count))
            .add_cell(format_cell(summary.branch_hits, summary.branch_count))
            .add_cell(format_cell(summary.function_hits, summary.function_count));
        self.table.add_row(row);
    }
}

impl CoverageReporter for CoverageSummaryReporter {
    fn name(&self) -> &'static str {
        "summary"
    }

    fn report(&mut self, report: &CoverageReport) -> eyre::Result<()> {
        for (path, summary) in report.summary_by_file() {
            self.total.merge(&summary);
            self.add_row(path.display(), summary);
        }

        self.add_row("Total", self.total.clone());
        sh_println!("\n{}", self.table)?;
        Ok(())
    }
}

fn format_cell(hits: usize, total: usize) -> Cell {
    if total == 0 {
        return Cell::new(format!("N/A ({hits}/{total})"))
            .fg(Color::Grey)
            .add_attribute(Attribute::Dim);
    }

    let percentage = hits as f64 / total as f64;
    Cell::new(format!("{:.2}% ({hits}/{total})", percentage * 100.)).fg(match percentage {
        _ if percentage < 0.5 => Color::Red,
        _ if percentage < 0.75 => Color::Yellow,
        _ => Color::Green,
    })
}

/// Writes the coverage report in [LCOV]'s [tracefile format].
///
/// [LCOV]: https://github.com/linux-test-project/lcov
/// [tracefile format]: https://man.archlinux.org/man/geninfo.1.en#TRACEFILE_FORMAT
pub struct LcovReporter {
    path: PathBuf,
    version: Version,
}

impl LcovReporter {
    /// Create a new LCOV reporter.
    pub const fn new(path: PathBuf, version: Version) -> Self {
        Self { path, version }
    }
}

impl CoverageReporter for LcovReporter {
    fn name(&self) -> &'static str {
        "lcov"
    }

    fn report(&mut self, report: &CoverageReport) -> eyre::Result<()> {
        let mut out = std::io::BufWriter::new(fs::create_file(&self.path)?);

        let mut fn_index = 0usize;
        for (path, items) in report.items_by_file() {
            let summary = CoverageSummary::from_items(&items);

            writeln!(out, "TN:")?;
            writeln!(out, "SF:{}", path.display())?;

            // First pass: collect line hits for DA records.
            // Track both which lines have been recorded and the max hits per line.
            let mut line_hits: HashMap<u32, u32> = HashMap::default();
            for item in &items {
                if matches!(item.kind, CoverageItemKind::Line | CoverageItemKind::Statement) {
                    let line = item.loc.lines.start;
                    line_hits
                        .entry(line)
                        .and_modify(|h| *h = (*h).max(item.hits))
                        .or_insert(item.hits);
                }
            }
            // A taken branch evaluated its line, so the line is not left unhit, which `genhtml`
            // rejects. A condition that the optimizer proved has no code of its own. `LH` counts
            // the line items of those lines as hit too, to match the `DA` records.
            let mut raised_lines = HashSet::new();
            for item in &items {
                if matches!(item.kind, CoverageItemKind::Branch { .. })
                    && let Some(hits) = line_hits.get_mut(&item.loc.lines.start)
                {
                    if *hits == 0 && item.hits > 0 {
                        raised_lines.insert(item.loc.lines.start);
                    }
                    *hits = (*hits).max(item.hits);
                }
            }
            let raised_line_hits = items
                .iter()
                .filter(|item| {
                    matches!(item.kind, CoverageItemKind::Line)
                        && item.hits == 0
                        && raised_lines.contains(&item.loc.lines.start)
                })
                .count();

            let mut recorded_lines = HashSet::new();

            for item in items {
                let line = item.loc.lines.start;
                // `lines` is half-open, so we need to subtract 1 to get the last included line.
                let end_line = item.loc.lines.end - 1;
                let hits = item.hits;
                match item.kind {
                    CoverageItemKind::Function { ref name } => {
                        // Free (file-level) functions have no contract scope; emit the bare
                        // name rather than a leading-dot `.name`.
                        let name = if item.loc.contract_name.is_empty() {
                            name.to_string()
                        } else {
                            format!("{}.{name}", item.loc.contract_name)
                        };
                        if self.version >= Version::new(2, 2, 0) {
                            // v2.2 changed the FN format.
                            writeln!(out, "FNL:{fn_index},{line},{end_line}")?;
                            writeln!(out, "FNA:{fn_index},{hits},{name}")?;
                            fn_index += 1;
                        } else if self.version >= Version::new(2, 0, 0) {
                            // v2.0 added end_line to FN.
                            writeln!(out, "FN:{line},{end_line},{name}")?;
                            writeln!(out, "FNDA:{hits},{name}")?;
                        } else {
                            writeln!(out, "FN:{line},{name}")?;
                            writeln!(out, "FNDA:{hits},{name}")?;
                        }
                    }
                    // Add lines / statement hits only once.
                    CoverageItemKind::Line | CoverageItemKind::Statement
                        if recorded_lines.insert(line) =>
                    {
                        writeln!(out, "DA:{line},{}", line_hits[&line])?;
                    }
                    CoverageItemKind::Branch { branch_id, path_id, .. } => {
                        // Per LCOV spec: "-" means the expression was never evaluated (line not
                        // executed), "0" means branch exists but was never taken.
                        // Check if the line containing this branch was hit.
                        let line_was_hit = line_hits.get(&line).is_some_and(|&h| h > 0);
                        let hits_str = if hits > 0 {
                            hits.to_string()
                        } else if line_was_hit {
                            "0".to_string()
                        } else {
                            "-".to_string()
                        };
                        writeln!(out, "BRDA:{line},{branch_id},{path_id},{hits_str}")?;
                    }
                    _ => {}
                }
            }

            // Function summary
            writeln!(out, "FNF:{}", summary.function_count)?;
            writeln!(out, "FNH:{}", summary.function_hits)?;

            // Line summary
            writeln!(out, "LF:{}", summary.line_count)?;
            writeln!(out, "LH:{}", summary.line_hits + raised_line_hits)?;

            // Branch summary
            writeln!(out, "BRF:{}", summary.branch_count)?;
            writeln!(out, "BRH:{}", summary.branch_hits)?;

            writeln!(out, "end_of_record")?;
        }

        out.flush()?;
        sh_println!("Wrote LCOV report.")?;

        Ok(())
    }
}

/// Writes per-test coverage attribution as JSON.
pub struct CoverageAttributionReporter {
    path: PathBuf,
}

/// A hit map resolved to the contract coverage metadata it belongs to.
pub struct ResolvedHitMap {
    pub contract_id: ContractId,
    pub is_deployed_code: bool,
}

pub type ResolvedHitMaps = alloy_primitives::map::B256HashMap<ResolvedHitMap>;

impl CoverageAttributionReporter {
    /// Create a new attribution reporter.
    pub const fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Writes per-test coverage attribution for the provided outcome.
    pub fn report(
        &self,
        report: &CoverageReport,
        outcome: &TestOutcome,
        resolved_hit_maps: &ResolvedHitMaps,
    ) -> eyre::Result<()> {
        let payload = AttributionReport {
            version: 1,
            tests: AttributionTests { report, outcome, resolved_hit_maps },
        };
        let mut out = std::io::BufWriter::new(fs::create_file(&self.path)?);
        serde_json::to_writer(&mut out, &payload)?;
        writeln!(out)?;
        out.flush()?;

        sh_println!("Wrote coverage attribution report.")?;

        Ok(())
    }
}

/// Top-level JSON payload for per-test coverage attribution.
#[derive(Serialize)]
struct AttributionReport<'a> {
    version: u8,
    tests: AttributionTests<'a>,
}

/// Coverage attributed to a single executed test.
#[derive(Serialize)]
struct AttributionTest {
    suite: String,
    test: String,
    status: &'static str,
    kind: &'static str,
    covered: Vec<AttributionItem>,
}

/// A source range covered by a test, with hit counts and item metadata.
#[derive(Serialize)]
struct AttributionItem {
    source: String,
    contract: String,
    kind: &'static str,
    /// The start of a 1-based, half-open line range.
    line_start: u32,
    /// The end of a 1-based, half-open line range.
    line_end: u32,
    /// The start of a 0-based, half-open byte range.
    byte_start: u32,
    /// The end of a 0-based, half-open byte range.
    byte_end: u32,
    hits: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    function: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    branch_id: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path_id: Option<u32>,
}

/// Serializer state for streaming attribution entries from test results.
struct AttributionTests<'a> {
    report: &'a CoverageReport,
    outcome: &'a TestOutcome,
    resolved_hit_maps: &'a ResolvedHitMaps,
}

impl Serialize for AttributionTests<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let len = self.outcome.results.values().map(|suite| suite.test_results.len()).sum();
        let mut seq = serializer.serialize_seq(Some(len))?;

        for (suite, suite_result) in &self.outcome.results {
            for (test, result) in &suite_result.test_results {
                seq.serialize_element(&AttributionTest {
                    suite: suite.clone(),
                    test: test.clone(),
                    status: test_status_name(result.status),
                    kind: test_kind_name(&result.kind),
                    covered: attributed_items(self.report, self.resolved_hit_maps, result),
                })?;
            }
        }

        seq.end()
    }
}

fn attributed_items(
    report: &CoverageReport,
    resolved_hit_maps: &ResolvedHitMaps,
    result: &TestResult,
) -> Vec<AttributionItem> {
    type AttributionItemKey = (
        String,
        String,
        &'static str,
        u32,
        u32,
        u32,
        u32,
        Option<String>,
        Option<u32>,
        Option<u32>,
    );

    let mut items = BTreeMap::<AttributionItemKey, AttributionItem>::new();
    let Some(hit_maps) = result.line_coverage.as_ref() else { return Vec::new() };

    for (code_hash, map) in &hit_maps.0 {
        let Some(resolved) = resolved_hit_maps.get(code_hash) else { continue };

        for (item, hits) in
            report.hit_items_for_hit_map(&resolved.contract_id, map, resolved.is_deployed_code)
        {
            let Some(source_path) =
                report.get_source_path(&resolved.contract_id.build_id, item.loc.source_id)
            else {
                continue;
            };

            let source = source_path.display().to_string();
            let contract = item.loc.contract_name.to_string();
            let (kind, function, branch_id, path_id) = coverage_item_kind_fields(&item.kind);
            let line_start = item.loc.lines.start;
            let line_end = item.loc.lines.end;
            let byte_start = item.loc.bytes.start;
            let byte_end = item.loc.bytes.end;
            let key = (
                source.clone(),
                contract.clone(),
                kind,
                line_start,
                line_end,
                byte_start,
                byte_end,
                function.clone(),
                branch_id,
                path_id,
            );

            items.entry(key).and_modify(|item| item.hits += hits).or_insert(AttributionItem {
                source,
                contract,
                kind,
                line_start,
                line_end,
                byte_start,
                byte_end,
                hits,
                function,
                branch_id,
                path_id,
            });
        }
    }

    items.into_values().collect()
}

fn coverage_item_kind_fields(
    kind: &CoverageItemKind,
) -> (&'static str, Option<String>, Option<u32>, Option<u32>) {
    match kind {
        CoverageItemKind::Line => ("line", None, None, None),
        CoverageItemKind::Statement => ("statement", None, None, None),
        CoverageItemKind::Branch { branch_id, path_id, .. } => {
            ("branch", None, Some(*branch_id), Some(*path_id))
        }
        CoverageItemKind::Function { name } => ("function", Some(name.to_string()), None, None),
    }
}

const fn test_status_name(status: TestStatus) -> &'static str {
    match status {
        TestStatus::Success => "success",
        TestStatus::Failure => "failure",
        TestStatus::Skipped => "skipped",
    }
}

const fn test_kind_name(kind: &TestKind) -> &'static str {
    match kind {
        TestKind::Unit { .. } => "unit",
        TestKind::Fuzz { .. } => "fuzz",
        TestKind::Invariant { .. } => "invariant",
        TestKind::Table { .. } => "table",
        TestKind::Symbolic { .. } => "symbolic",
        TestKind::Replay { .. } => "replay",
    }
}

/// A super verbose reporter for debugging coverage while it is still unstable.
pub struct DebugReporter;

impl CoverageReporter for DebugReporter {
    fn name(&self) -> &'static str {
        "debug"
    }

    fn report(&mut self, report: &CoverageReport) -> eyre::Result<()> {
        for (path, items) in report.items_by_file() {
            let src = Source::read(path)?.content;
            sh_println!("{}:", path.display())?;
            for item in items {
                sh_println!("- {}", item.fmt_with_source(Some(&src)))?;
            }
            sh_println!()?;
        }

        for (contract_id, (cta, rta)) in &report.anchors {
            if cta.anchors.is_empty() && rta.anchors.is_empty() {
                continue;
            }

            let anchors = cta
                .anchors
                .iter()
                .map(|anchor| (false, anchor))
                .chain(rta.anchors.iter().map(|anchor| (true, anchor)))
                .filter_map(|(is_runtime, anchor)| {
                    let item = report
                        .analyses
                        .get(&contract_id.build_id)
                        .and_then(|items| items.get(anchor.item_id))?;
                    // Source filters retain analyses to keep anchor item IDs stable, so debug
                    // output must apply the same reportable-source filter as other reporters.
                    report
                        .get_source_path(&contract_id.build_id, item.loc.source_id)
                        .is_some()
                        .then_some((is_runtime, anchor, item))
                })
                .collect::<Vec<_>>();
            if anchors.is_empty() {
                continue;
            }

            sh_println!("Anchors for {contract_id}:")?;
            for (is_runtime, anchor, item) in anchors {
                let kind = if is_runtime { " runtime" } else { "creation" };
                sh_println!("- {kind} {anchor}: {item}")?;
            }
            sh_println!()?;
        }

        Ok(())
    }
}

pub struct BytecodeReporter {
    root: PathBuf,
    destdir: PathBuf,
}

impl BytecodeReporter {
    pub const fn new(root: PathBuf, destdir: PathBuf) -> Self {
        Self { root, destdir }
    }
}

impl CoverageReporter for BytecodeReporter {
    fn name(&self) -> &'static str {
        "bytecode"
    }

    fn needs_source_maps(&self) -> bool {
        true
    }

    fn report(&mut self, report: &CoverageReport) -> eyre::Result<()> {
        use std::fmt::Write;

        fs::create_dir_all(&self.destdir)?;

        let no_source_elements = Vec::new();
        let mut line_number_cache = LineNumberCache::new(self.root.clone());
        let listing_paths = listing_paths(report, &self.root);

        for ((contract_id, is_deployed_code), hits) in &report.bytecode_hits {
            let mut formatted = String::new();

            let source_elements = report
                .source_maps
                .get(contract_id)
                .map(|sm| if *is_deployed_code { &sm.1 } else { &sm.0 })
                .unwrap_or(&no_source_elements);

            let ops = InstIter::new(hits.bytecode()).with_pc();
            for ((pc, inst), source_element) in std::iter::zip(ops, source_elements) {
                let hits =
                    hits.get(pc as u32).map(|h| format!("[{h:03}]")).unwrap_or("     ".to_owned());
                let source_id = source_element.index();
                let source_path = source_id
                    .and_then(|i| report.get_source_path(&contract_id.build_id, i as usize));

                let code = format!("{pc:08x}: {inst}");
                let start = source_element.offset() as usize;
                let end = (source_element.offset() + source_element.length()) as usize;

                if let Some(source_path) = source_path {
                    let (sline, spos) = line_number_cache.get_position(source_path, start)?;
                    let (eline, epos) = line_number_cache.get_position(source_path, end)?;
                    writeln!(
                        formatted,
                        "{} {:40} // {}: {}:{}-{}:{} ({}-{})",
                        hits,
                        code,
                        source_path.display(),
                        sline,
                        spos,
                        eline,
                        epos,
                        start,
                        end
                    )?;
                } else if let Some(source_id) = source_id {
                    writeln!(formatted, "{hits} {code:40} // SRCID{source_id}: ({start}-{end})")?;
                } else {
                    writeln!(formatted, "{hits} {code:40}")?;
                }
            }
            let mut listing = self.destdir.join(&listing_paths[contract_id]).into_os_string();
            listing.push(if *is_deployed_code { ".asm" } else { ".creation.asm" });
            let listing = PathBuf::from(listing);
            if let Some(parent) = listing.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(listing, formatted)?;
        }

        Ok(())
    }
}

/// Returns each contract's bytecode listing path relative to the report directory, without the
/// extension.
///
/// A contract is listed under its name. Contracts that share a name are listed under their source
/// path instead (`<source path>/<name>`, as in the artifacts directory). The name is the artifact
/// name, which already carries a version or profile suffix when one source is compiled several
/// times, so the extension is appended rather than set.
fn listing_paths<'a>(report: &'a CoverageReport, root: &Path) -> HashMap<&'a ContractId, PathBuf> {
    let mut by_name = HashMap::<_, Vec<_>>::default();
    // Creation and runtime code of a contract share its listing path.
    for (contract_id, _) in report.bytecode_hits.keys() {
        let contract_ids = by_name.entry(&contract_id.contract_name).or_default();
        if !contract_ids.contains(&contract_id) {
            contract_ids.push(contract_id);
        }
    }

    let mut paths = HashMap::default();
    for (name, contract_ids) in by_name {
        if let [contract_id] = contract_ids[..] {
            paths.insert(contract_id, PathBuf::from(&**name));
            continue;
        }

        for contract_id in contract_ids {
            let source = report
                .get_source_path(&contract_id.build_id, contract_id.source_id)
                .map(|path| path.strip_prefix(root).unwrap_or(path))
                .unwrap_or_else(|| Path::new("unknown"));
            let source = source
                .components()
                .filter(|component| matches!(component, Component::Normal(_)))
                .collect::<PathBuf>();
            paths.insert(contract_id, source.join(&**name));
        }
    }
    paths
}

/// Cache line number offsets for source files
struct LineNumberCache {
    root: PathBuf,
    line_offsets: HashMap<PathBuf, Vec<usize>>,
}

impl LineNumberCache {
    pub fn new(root: PathBuf) -> Self {
        Self { root, line_offsets: HashMap::default() }
    }

    pub fn get_position(&mut self, path: &Path, offset: usize) -> eyre::Result<(usize, usize)> {
        let line_offsets = match self.line_offsets.entry(path.to_path_buf()) {
            hash_map::Entry::Occupied(o) => o.into_mut(),
            hash_map::Entry::Vacant(v) => {
                // Source map offsets refer to the LF-normalized source.
                let text = Source::read(&self.root.join(path))?.content;
                let mut line_offsets = vec![0];
                for line in text.lines() {
                    let line_offset = line.as_ptr() as usize - text.as_ptr() as usize;
                    line_offsets.push(line_offset);
                }
                v.insert(line_offsets)
            }
        };
        let lo = match line_offsets.binary_search(&offset) {
            Ok(lo) => lo,
            Err(lo) => lo - 1,
        };
        let pos = offset - line_offsets.get(lo).unwrap() + 1;
        Ok((lo, pos))
    }
}

/// Writes the uncovered coverage items of each source file as JSON.
pub struct GapsReporter {
    root: PathBuf,
    path: PathBuf,
}

impl GapsReporter {
    /// Create a new gaps reporter.
    pub const fn new(root: PathBuf, path: PathBuf) -> Self {
        Self { root, path }
    }
}

impl CoverageReporter for GapsReporter {
    fn name(&self) -> &'static str {
        "gaps"
    }

    fn report(&mut self, report: &CoverageReport) -> eyre::Result<()> {
        let mut files = BTreeMap::new();
        for (path, items) in report.items_by_file() {
            if items.iter().all(|item| item.hits > 0) {
                continue;
            }

            // Item offsets refer to the source the compiler read, with CRLF normalized to LF.
            let src = Source::read(&self.root.join(path))?.content;
            let functions = items
                .iter()
                .filter_map(|item| match &item.kind {
                    CoverageItemKind::Function { name } => Some((&item.loc.bytes, name)),
                    _ => None,
                })
                .collect::<Vec<_>>();
            let mut uncovered = items
                .iter()
                .filter(|item| item.hits == 0)
                .map(|item| {
                    let (kind, name, branch_id, path_id) = coverage_item_kind_fields(&item.kind);
                    let function = name.or_else(|| {
                        functions
                            .iter()
                            .find(|(bytes, _)| {
                                bytes.start <= item.loc.bytes.start
                                    && item.loc.bytes.end <= bytes.end
                            })
                            .map(|(_, name)| name.to_string())
                    });
                    let snippet = src
                        .get(item.loc.bytes())
                        .and_then(|text| text.lines().next())
                        .unwrap_or_default()
                        .trim_end();
                    // A line item reuses the location of the first item on its line, so keep only
                    // that line. `lines` is half-open, so subtract 1 to get the last included line.
                    let (line_end, byte_end) = if matches!(item.kind, CoverageItemKind::Line) {
                        (item.loc.lines.start, item.loc.bytes.start + snippet.len() as u32)
                    } else {
                        (item.loc.lines.end - 1, item.loc.bytes.end)
                    };
                    GapItem {
                        kind,
                        contract: item.loc.contract_name.to_string(),
                        function,
                        line_start: item.loc.lines.start,
                        line_end,
                        byte_start: item.loc.bytes.start,
                        byte_end,
                        snippet: snippet.to_string(),
                        branch_id,
                        path_id,
                    }
                })
                .collect::<Vec<_>>();
            // Drop statements that only repeat a line item.
            let lines = uncovered
                .iter()
                .filter(|item| item.kind == "line")
                .map(|item| (item.byte_start, item.byte_end))
                .collect::<HashSet<_>>();
            uncovered.retain(|item| {
                item.kind != "statement" || !lines.contains(&(item.byte_start, item.byte_end))
            });
            files.insert(path, uncovered);
        }

        let mut out = std::io::BufWriter::new(fs::create_file(&self.path)?);
        serde_json::to_writer_pretty(&mut out, &GapsReport { version: 1, files })?;
        writeln!(out)?;
        out.flush()?;

        sh_println!("Wrote coverage gaps report.")?;

        Ok(())
    }
}

/// Top-level JSON payload for the coverage gaps report.
#[derive(Serialize)]
struct GapsReport<'a> {
    version: u8,
    files: BTreeMap<&'a Path, Vec<GapItem>>,
}

/// An uncovered coverage item.
#[derive(Serialize)]
struct GapItem {
    kind: &'static str,
    contract: String,
    /// The function that contains the item.
    #[serde(skip_serializing_if = "Option::is_none")]
    function: Option<String>,
    /// The first line of the item, 1-based.
    line_start: u32,
    /// The last line of the item, 1-based and inclusive.
    line_end: u32,
    /// The start of a 0-based byte range in the LF-normalized source.
    byte_start: u32,
    /// The end of the byte range, exclusive.
    byte_end: u32,
    /// The first source line of the item.
    snippet: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    branch_id: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path_id: Option<u32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_summary_cell_is_not_applicable() {
        assert_eq!(
            format_cell(0, 0),
            Cell::new("N/A (0/0)").fg(Color::Grey).add_attribute(Attribute::Dim)
        );
    }
}
