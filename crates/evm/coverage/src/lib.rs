//! # foundry-evm-coverage
//!
//! EVM bytecode coverage analysis.

#![cfg_attr(not(test), warn(unused_crate_dependencies))]
#![cfg_attr(docsrs, feature(doc_cfg))]

#[macro_use]
extern crate tracing;

use alloy_primitives::{
    Bytes,
    map::{
        B256HashMap, HashMap,
        rustc_hash::{FxHashMap, FxHashSet},
    },
};
use analysis::SourceAnalysis;
use eyre::Result;
use foundry_common::sh_warn;
use foundry_compilers::artifacts::{CoverageAlias, sourcemap::SourceMap};
use instrumented::{CounterHits, InstrumentedBuild, InstrumentedSource, ItemCount};
use semver::Version;
use std::{
    collections::BTreeMap,
    fmt,
    num::NonZeroU32,
    ops::{Deref, DerefMut, Range},
    path::{Path, PathBuf},
    sync::Arc,
};

pub mod analysis;
pub mod anchors;
pub mod instrumented;
pub mod llvm;

mod edge;
pub use edge::{
    CmpOperands, EdgeCovConfig, EdgeCovHit, EdgeCovInspector, EdgeCovKind, EdgeCoverage,
    EdgeIndexMap, EdgeKey, MAX_EDGE_COUNT,
};

mod inspector;
pub use inspector::LineCoverageCollector;

/// A coverage report.
///
/// A coverage report contains coverage items and opcodes corresponding to those items (called
/// "anchors"). A single coverage item may be referred to by multiple anchors.
#[derive(Clone, Debug, Default)]
pub struct CoverageReport {
    /// A map of compiler build IDs and source IDs to source paths.
    pub source_paths: HashMap<String, HashMap<usize, PathBuf>>,
    /// A map of compiler build IDs and source paths to source IDs.
    pub source_paths_to_ids: HashMap<String, HashMap<PathBuf, usize>>,
    /// All coverage items for the codebase, keyed by the compiler build ID.
    pub analyses: HashMap<String, SourceAnalysis>,
    /// All item anchors for the codebase, keyed by their contract ID.
    ///
    /// `(id, (creation, runtime))`
    pub anchors: HashMap<ContractId, (ItemAnchors, ItemAnchors)>,
    /// Execution-based anchors for coverage items without source-mapped bytecode.
    execution_anchors: HashMap<ContractId, ContractExecutionAnchors>,
    /// All the bytecode hits for the codebase, keyed by contract and by whether the hits are of
    /// its deployed (runtime) code or of its creation code: the two are different bytecode.
    pub bytecode_hits: HashMap<(ContractId, bool), HitMap>,
    /// The bytecode -> source mappings.
    pub source_maps: HashMap<ContractId, (SourceMap, SourceMap)>,
    /// The compiler-instrumented builds by build ID. The hit maps of these builds count counters
    /// instead of program counters.
    instrumented: HashMap<String, InstrumentedBuildReport>,
    /// The counter aliases of the code objects of instrumented builds.
    aliases: HashMap<(ContractId, bool), Vec<CoverageAlias>>,
    /// The LLVM coverage of the instrumented builds, once finalized.
    llvm: Option<Arc<LlvmCoverage>>,
}

/// The LLVM function records of the instrumented builds, and their coverage mapping.
#[derive(Debug)]
pub struct LlvmCoverage {
    /// The function records, as [`CoverageReport::llvm_inputs`] returns them.
    pub inputs: Vec<llvm::FunctionInput>,
    /// The coverage mapping of `inputs`.
    pub mapping: llvm::CoverageMapping,
}

/// An instrumented build with the count of each of its items, by item ID. An item that counts
/// nothing of its own, such as a line, has none.
#[derive(Clone, Debug)]
struct InstrumentedBuildReport {
    build: InstrumentedBuild,
    counts: Vec<Option<ItemCount>>,
}

impl CoverageReport {
    /// Add a source file path.
    pub fn add_source(&mut self, build_id: String, source_id: usize, path: PathBuf) {
        self.source_paths.entry(build_id.clone()).or_default().insert(source_id, path.clone());
        self.source_paths_to_ids.entry(build_id).or_default().insert(path, source_id);
    }

    /// Get the source ID for a specific source file path.
    pub fn get_source_id(&self, build_id: &str, path: &Path) -> Option<usize> {
        self.source_paths_to_ids.get(build_id)?.get(path).copied()
    }

    /// Get the source path for a source ID in a compiler build.
    pub fn get_source_path(&self, build_id: &str, source_id: usize) -> Option<&Path> {
        self.source_paths.get(build_id)?.get(&source_id).map(PathBuf::as_path)
    }

    /// Add the source maps.
    pub fn add_source_maps(
        &mut self,
        source_maps: impl IntoIterator<Item = (ContractId, (SourceMap, SourceMap))>,
    ) {
        self.source_maps.extend(source_maps);
    }

    /// Add a [`SourceAnalysis`] to this report.
    pub fn add_analysis(&mut self, build_id: String, analysis: SourceAnalysis) {
        self.analyses.insert(build_id, analysis);
    }

    /// Adds a compiler-instrumented build. Its items count the hits that
    /// [`add_hit_map`](Self::add_hit_map) adds to the build, once
    /// [`finalize_instrumented`](Self::finalize_instrumented) evaluates them.
    pub fn add_instrumented_build(&mut self, build_id: String, build: InstrumentedBuild) {
        let (items, counts) = build.items();
        self.analyses.insert(build_id.clone(), SourceAnalysis::from_items(items));
        let counts = counts.into_iter().map(Some).collect();
        self.instrumented.insert(build_id, InstrumentedBuildReport { build, counts });
    }

    /// Sets the hits of the items of the instrumented builds from the hit maps added so far, adds
    /// their line items, which follow `llvm-cov`'s line rules, and builds their LLVM coverage.
    pub fn finalize_instrumented(&mut self) {
        let inputs = self.llvm_inputs();
        let mapping = llvm::CoverageMapping::new(inputs.iter().cloned());
        // A source in several builds has one set of lines, from the records of all builds.
        let mut files_with_lines = FxHashSet::default();
        let mut build_ids = self.instrumented.keys().cloned().collect::<Vec<_>>();
        build_ids.sort_unstable();
        for build_id in &build_ids {
            let Some(report) = self.instrumented.get_mut(build_id) else { continue };
            let Some(analysis) = self.analyses.get(build_id) else { continue };
            let mut items = Vec::new();
            let mut counts = Vec::new();
            for source_items in analysis
                .all_items()
                .iter()
                .zip(&report.counts)
                .collect::<Vec<_>>()
                .chunk_by(|a, b| a.0.loc.source_id == b.0.loc.source_id)
            {
                let source_id = source_items[0].0.loc.source_id;
                for &(item, count) in source_items {
                    // Lines are rebuilt below, so that finalizing twice adds none twice.
                    if matches!(item.kind, CoverageItemKind::Line) {
                        continue;
                    }
                    let mut item = item.clone();
                    item.hits = count.map_or(0, |count| report.build.total_item_hits(count));
                    items.push(item);
                    counts.push(*count);
                }
                let Some(source) = report.build.sources.get(&(source_id as u32)) else { continue };
                if !files_with_lines.insert(source.filename()) {
                    continue;
                }
                for item in line_items(source, source_id, &mapping) {
                    items.push(item);
                    counts.push(None);
                }
            }
            self.analyses.insert(build_id.clone(), SourceAnalysis::from_items(items));
            report.counts = counts;
        }
        self.llvm = Some(Arc::new(LlvmCoverage { inputs, mapping }));
    }

    /// The LLVM coverage of the instrumented builds, once
    /// [`finalize_instrumented`](Self::finalize_instrumented) built it.
    pub fn llvm(&self) -> Option<&LlvmCoverage> {
        self.llvm.as_deref()
    }

    /// The function records of the instrumented builds for the LLVM coverage mapping, with their
    /// counters, in the order of the builds' IDs.
    ///
    /// A function that several builds define is one record with the hits of all of them: the
    /// counters add up and the executed MC/DC test vectors join. Records of one name with
    /// different hashes do not have the same layout, so only the first counts.
    pub fn llvm_inputs(&self) -> Vec<llvm::FunctionInput> {
        let builds = self
            .instrumented
            .iter()
            .map(|(build_id, report)| (build_id.as_str(), report.build.function_inputs()))
            .collect();
        merge_llvm_inputs(builds, true)
    }

    /// Returns the line items that the hit maps of one test hit, with the build of each. They
    /// follow the line rules of [`finalize_instrumented`](Self::finalize_instrumented), which
    /// [`hit_items_for_hit_map`](Self::hit_items_for_hit_map) cannot apply to one code object.
    pub fn instrumented_line_hits<'a>(
        &self,
        hit_maps: impl IntoIterator<Item = (&'a ContractId, &'a HitMap, bool)>,
    ) -> Vec<(&'a str, CoverageItem)> {
        let mut hits = BTreeMap::<&str, CounterHits>::new();
        for (contract_id, hit_map, is_deployed_code) in hit_maps {
            if !self.instrumented.contains_key(&contract_id.build_id) {
                continue;
            }
            let aliases = self
                .aliases
                .get(&(contract_id.clone(), is_deployed_code))
                .map_or(&[][..], Vec::as_slice);
            hits.entry(contract_id.build_id.as_str()).or_default().add(
                hit_map.counters(),
                hit_map.mcdc_vectors(),
                aliases,
            );
        }
        let builds = hits
            .iter()
            .map(|(&build_id, hits)| {
                (build_id, self.instrumented[build_id].build.function_inputs_for(hits, false))
            })
            .collect();
        let mapping = llvm::CoverageMapping::new(merge_llvm_inputs(builds, false));
        let mut files = FxHashSet::default();
        let mut lines = Vec::new();
        for &build_id in hits.keys() {
            let build = &self.instrumented[build_id].build;
            for items in self.analyses[build_id]
                .all_items()
                .chunk_by(|a, b| a.loc.source_id == b.loc.source_id)
            {
                let source_id = items[0].loc.source_id;
                let Some(source) = build.sources.get(&(source_id as u32)) else { continue };
                if files.insert(source.filename()) {
                    lines.extend(
                        line_items(source, source_id, &mapping)
                            .filter(|item| item.hits > 0)
                            .map(|item| (build_id, item)),
                    );
                }
            }
        }
        lines
    }

    /// The `llvm-cov` summary of each source file of the instrumented builds, by path.
    pub fn llvm_file_summaries(&self) -> Vec<(PathBuf, llvm::FileSummary)> {
        let Some(llvm) = self.llvm() else { return Vec::new() };
        llvm.mapping
            .unique_source_files()
            .into_iter()
            .map(|filename| {
                (PathBuf::from(filename), llvm::FileSummary::new(&llvm.mapping, filename))
            })
            .collect()
    }

    /// The LCOV tracefile of the instrumented builds, as `llvm-cov export -format=lcov` prints it.
    pub fn llvm_lcov(&self) -> String {
        self.llvm().map(|llvm| llvm::export_lcov(&llvm.mapping)).unwrap_or_default()
    }

    /// Sets the counter aliases of a code object of an instrumented build.
    pub fn add_coverage_aliases(
        &mut self,
        contract_id: ContractId,
        is_deployed_code: bool,
        aliases: Vec<CoverageAlias>,
    ) {
        if !aliases.is_empty() {
            self.aliases.insert((contract_id, is_deployed_code), aliases);
        }
    }

    /// Returns whether the report holds compiler-instrumented builds.
    pub fn is_instrumented(&self) -> bool {
        !self.instrumented.is_empty()
    }

    /// Add anchors to this report.
    ///
    /// `(id, (creation, runtime))`
    pub fn add_anchors(
        &mut self,
        anchors: impl IntoIterator<Item = (ContractId, (ItemAnchors, ItemAnchors))>,
    ) {
        self.anchors.extend(anchors);
    }

    /// Adds execution-based anchors for a contract.
    pub fn add_execution_anchors(
        &mut self,
        contract_id: ContractId,
        anchors: Vec<ExecutionAnchor>,
        function_selectors: impl IntoIterator<Item = [u8; 4]>,
        has_receive: bool,
        fallback_payable: bool,
    ) {
        if anchors.is_empty() {
            return;
        }
        self.execution_anchors.insert(
            contract_id,
            ContractExecutionAnchors {
                anchors,
                function_selectors: function_selectors.into_iter().collect(),
                has_receive,
                fallback_payable,
            },
        );
    }

    /// Returns an iterator over coverage summaries by source file path.
    pub fn summary_by_file(&self) -> impl Iterator<Item = (&Path, CoverageSummary)> {
        self.items_by_file().map(|(path, items)| {
            let summary = CoverageSummary::from_items(&items);
            (path, summary)
        })
    }

    /// Returns coverage items by source file path, merging duplicate items from compiler builds.
    pub fn items_by_file(&self) -> impl Iterator<Item = (&Path, Vec<CoverageItem>)> {
        let mut by_file = BTreeMap::<&Path, BTreeMap<CoverageItemKey<'_>, CoverageItem>>::new();
        for (build_id, items) in &self.analyses {
            for source_items in
                items.all_items().chunk_by(|a, b| a.loc.source_id == b.loc.source_id)
            {
                if let Some(path) = self.get_source_path(build_id, source_items[0].loc.source_id) {
                    let file_items = by_file.entry(path).or_default();
                    for item in source_items {
                        file_items
                            .entry(CoverageItemKey::new(item))
                            .and_modify(|merged| {
                                merged.hits = merged.hits.saturating_add(item.hits)
                            })
                            .or_insert_with(|| item.clone());
                    }
                }
            }
        }
        by_file.into_iter().map(|(path, items)| (path, items.into_values().collect()))
    }

    /// Processes data from a [`HitMap`] and sets hit counts for coverage items in this coverage
    /// map.
    ///
    /// This function should only be called *after* all the relevant sources have been processed and
    /// added to the map (see [`add_source`](Self::add_source)).
    pub fn add_hit_map(
        &mut self,
        contract_id: &ContractId,
        hit_map: &HitMap,
        is_deployed_code: bool,
    ) -> Result<()> {
        if let Some(report) = self.instrumented.get_mut(&contract_id.build_id) {
            let aliases = self
                .aliases
                .get(&(contract_id.clone(), is_deployed_code))
                .map_or(&[][..], Vec::as_slice);
            report.build.add_hits(hit_map.counters(), hit_map.mcdc_vectors(), aliases);
            return Ok(());
        }

        // Add bytecode level hits.
        match self.bytecode_hits.get_mut(&(contract_id.clone(), is_deployed_code)) {
            Some(hits) => hits.merge(hit_map),
            None => {
                self.bytecode_hits.insert((contract_id.clone(), is_deployed_code), hit_map.clone());
            }
        }

        // Add source level hits.
        let mut items =
            self.analyses.get_mut(&contract_id.build_id).map(SourceAnalysis::all_items_mut);
        if let Some(anchors) = self.anchors.get(contract_id) {
            let anchors = if is_deployed_code { &anchors.1 } else { &anchors.0 };
            for (anchor, hits) in anchors.hits(hit_map) {
                items
                    .as_deref_mut()
                    .and_then(|items| items.get_mut(anchor.item_id as usize))
                    .expect("Anchor refers to non-existent coverage item")
                    .hits += hits.get();
            }
        }
        if let Some(anchors) = self.execution_anchors.get(contract_id) {
            for anchor in &anchors.anchors {
                let hits = anchors.hits(hit_map, anchor.kind, is_deployed_code);
                items
                    .as_deref_mut()
                    .and_then(|items| items.get_mut(anchor.item_id as usize))
                    .expect("Anchor refers to non-existent coverage item")
                    .hits += hits;
            }
        }

        Ok(())
    }

    /// Returns the coverage items hit by a [`HitMap`] without mutating this report.
    ///
    /// Instrumented builds leave out their lines, which
    /// [`instrumented_line_hits`](Self::instrumented_line_hits) returns.
    pub fn hit_items_for_hit_map<'a>(
        &'a self,
        contract_id: &ContractId,
        hit_map: &HitMap,
        is_deployed_code: bool,
    ) -> Vec<(&'a CoverageItem, u32)> {
        if let Some(report) = self.instrumented.get(&contract_id.build_id) {
            let aliases = self
                .aliases
                .get(&(contract_id.clone(), is_deployed_code))
                .map_or(&[][..], Vec::as_slice);
            let mut counters = hit_map.counters().collect::<FxHashMap<_, _>>();
            for &[dropped, kept] in aliases {
                let hits = counters.get(&kept).copied().unwrap_or(0);
                counters.insert(dropped, hits);
            }
            let hits = |counter| counters.get(&counter).map_or(0, |&hits| u64::from(hits));
            return self.analyses[&contract_id.build_id]
                .all_items()
                .iter()
                .zip(&report.counts)
                .filter_map(|(item, &count)| Some((item, report.build.item_hits(count?, &hits))))
                .filter(|&(_, hits)| hits > 0)
                .collect();
        }
        let Some(anchors) = self.anchors.get(contract_id) else { return Vec::new() };
        let anchors = if is_deployed_code { &anchors.1 } else { &anchors.0 };

        let mut hits_by_item = BTreeMap::<u32, u32>::new();
        for (anchor, hits) in anchors.hits(hit_map) {
            *hits_by_item.entry(anchor.item_id).or_default() += hits.get();
        }
        if let Some(anchors) = self.execution_anchors.get(contract_id) {
            for anchor in &anchors.anchors {
                let hits = anchors.hits(hit_map, anchor.kind, is_deployed_code);
                if hits > 0 {
                    *hits_by_item.entry(anchor.item_id).or_default() += hits;
                }
            }
        }

        let Some(items) = self.analyses.get(&contract_id.build_id) else {
            return Vec::new();
        };
        hits_by_item
            .into_iter()
            .filter_map(|(item_id, hits)| {
                let item = items.get(item_id)?;
                Some((item, hits))
            })
            .collect()
    }

    /// Retains all the sources specified by `predicate`.
    ///
    /// This function should only be called after all the sources were used, otherwise, the output
    /// will be missing the ones that are dependent on them.
    pub fn retain_sources(&mut self, mut predicate: impl FnMut(&Path) -> bool) {
        self.source_paths.retain(|_, paths| {
            paths.retain(|_, path| predicate(path));
            !paths.is_empty()
        });

        let source_paths = &self.source_paths;
        for (build_id, report) in &mut self.instrumented {
            for (source_id, source) in &mut report.build.sources {
                source.reportable &= source_paths
                    .get(build_id)
                    .is_some_and(|paths| paths.contains_key(&(*source_id as usize)));
            }
        }
        self.source_paths_to_ids.retain(|build_id, paths| {
            paths.retain(|_, source_id| {
                source_paths.get(build_id).is_some_and(|paths| paths.contains_key(source_id))
            });
            !paths.is_empty()
        });
    }
}

/// A collection of [`HitMap`]s.
#[derive(Clone, Debug, Default)]
pub struct HitMaps(pub B256HashMap<HitMap>);

impl HitMaps {
    /// Merges two `Option<HitMaps>`.
    pub fn merge_opt(a: &mut Option<Self>, b: Option<Self>) {
        match (a, b) {
            (_, None) => {}
            (a @ None, Some(b)) => *a = Some(b),
            (Some(a), Some(b)) => a.merge(b),
        }
    }

    /// Merges two `HitMaps`.
    pub fn merge(&mut self, other: Self) {
        // Most code hashes are usually in both collections, so reserve only for the difference.
        let additional = other.len().saturating_sub(self.len());
        self.reserve(additional);
        for (code_hash, other) in other.0 {
            self.entry(code_hash).and_modify(|e| e.merge(&other)).or_insert(other);
        }
    }

    /// Merges two `HitMaps`.
    pub fn merged(mut self, other: Self) -> Self {
        self.merge(other);
        self
    }
}

impl Deref for HitMaps {
    type Target = B256HashMap<HitMap>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for HitMaps {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

#[derive(Clone, Copy, Debug)]
enum CallData {
    Empty,
    Short,
    Selector([u8; 4]),
}

impl CallData {
    fn new(input: &[u8]) -> Self {
        if input.is_empty() {
            Self::Empty
        } else if let Some(selector) = input.get(..4) {
            Self::Selector(selector.try_into().unwrap())
        } else {
            Self::Short
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct CallHits {
    without_value: u32,
    with_value: u32,
}

impl CallHits {
    const fn hit(&mut self, with_value: bool) {
        if with_value {
            self.with_value += 1;
        } else {
            self.without_value += 1;
        }
    }

    const fn merge(&mut self, other: Self) {
        self.without_value += other.without_value;
        self.with_value += other.with_value;
    }

    const fn total(self, payable: bool) -> u32 {
        self.without_value + if payable { self.with_value } else { 0 }
    }
}

/// Hit data for an address.
///
/// Contains low-level data about hit counters for the instructions in the bytecode of a contract.
#[derive(Clone, Debug)]
pub struct HitMap {
    hits: FxHashMap<u32, u32>,
    /// Hits by program counter, not yet flushed into `hits`.
    pending: Vec<u32>,
    /// Program counters hit in `pending`.
    pcs: Vec<u32>,
    bytecode: Bytes,
    /// The executed test vectors of the MC/DC decisions of a compiler-instrumented code object:
    /// `(decision ID, test vector index)`.
    mcdc: FxHashSet<(u32, u32)>,
    creations: u32,
    empty_calls: CallHits,
    short_calls: CallHits,
    selector_calls: FxHashMap<[u8; 4], CallHits>,
}

impl HitMap {
    /// Create a new hitmap with the given bytecode.
    #[inline]
    pub fn new(bytecode: Bytes) -> Self {
        Self {
            bytecode,
            hits: Default::default(),
            pending: Vec::new(),
            pcs: Vec::new(),
            mcdc: Default::default(),
            creations: 0,
            empty_calls: Default::default(),
            short_calls: Default::default(),
            selector_calls: Default::default(),
        }
    }

    /// Returns the bytecode.
    #[inline]
    pub const fn bytecode(&self) -> &Bytes {
        &self.bytecode
    }

    /// Returns the number of hits for the given program counter.
    #[inline]
    pub fn get(&self, pc: u32) -> Option<NonZeroU32> {
        NonZeroU32::new(self.hits.get(&pc).copied().unwrap_or(0))
    }

    /// Increase the hit counter by 1 for the given program counter.
    #[inline]
    pub fn hit(&mut self, pc: u32) {
        self.hits(pc, 1)
    }

    /// Increase the hit counter by `hits` for the given program counter.
    #[inline]
    pub fn hits(&mut self, pc: u32, hits: u32) {
        *self.hits.entry(pc).or_default() += hits;
    }

    /// Records a hit, visible after [`Self::flush`].
    ///
    /// Saturates, so a counter never returns to zero and adds its PC to `pcs` again.
    #[inline]
    pub(crate) fn record(&mut self, pc: usize) {
        if let Some(hits) = self.pending.get_mut(pc) {
            if *hits == 0 {
                self.pcs.push(pc as u32);
            }
            *hits = hits.saturating_add(1);
        } else {
            self.grow_pending(pc);
        }
    }

    /// Creates the hit map of a compiler-instrumented code object from the hits of its counters
    /// and the test vectors its MC/DC decisions executed.
    ///
    /// The hit map counts counters instead of program counters.
    pub fn from_counters(
        bytecode: Bytes,
        counters: impl IntoIterator<Item = (u32, u32)>,
        mcdc: impl IntoIterator<Item = (u32, u32)>,
    ) -> Self {
        let mut map = Self::new(bytecode);
        map.hits.extend(counters);
        map.mcdc.extend(mcdc);
        map
    }

    /// Returns an iterator over the hits of the counters of a compiler-instrumented code object.
    #[inline]
    pub fn counters(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.iter()
    }

    /// Returns an iterator over the executed MC/DC test vectors of a compiler-instrumented code
    /// object, as `(decision ID, test vector index)`.
    #[inline]
    pub fn mcdc_vectors(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.mcdc.iter().copied()
    }

    /// Grows `pending` to include `pc`.
    #[cold]
    #[inline(never)]
    fn grow_pending(&mut self, pc: usize) {
        self.pending.resize(self.bytecode.len().max(pc + 1), 0);
        self.record(pc);
    }

    /// Moves the recorded hits into `hits`.
    pub(crate) fn flush(&mut self) {
        let pending = std::mem::take(&mut self.pending);
        let pcs = std::mem::take(&mut self.pcs);
        self.reserve_new(pcs.len());
        for pc in pcs {
            self.hits(pc, pending[pc as usize]);
        }
    }

    fn call(&mut self, call: CallData, with_value: bool) {
        let hits = match call {
            CallData::Empty => &mut self.empty_calls,
            CallData::Short => &mut self.short_calls,
            CallData::Selector(selector) => self.selector_calls.entry(selector).or_default(),
        };
        hits.hit(with_value);
    }

    const fn creation(&mut self) {
        self.creations += 1;
    }

    /// Reserve space for additional hits.
    #[inline]
    pub fn reserve(&mut self, additional: usize) {
        self.hits.reserve(additional);
    }

    /// Reserves space for `incoming` program counters, most of which are usually present.
    ///
    /// Reserving space for all of them doubles the capacity of a map that already has them. A
    /// coverage run keeps one map per contract for each test, so the spare capacity adds up.
    fn reserve_new(&mut self, incoming: usize) {
        self.reserve(incoming.saturating_sub(self.len()));
    }

    /// Merge another hitmap into this, assuming the bytecode is consistent
    pub fn merge(&mut self, other: &Self) {
        self.reserve_new(other.len());
        for (pc, hits) in other.iter() {
            self.hits(pc, hits);
        }
        self.mcdc.extend(&other.mcdc);
        self.creations += other.creations;
        self.empty_calls.merge(other.empty_calls);
        self.short_calls.merge(other.short_calls);
        for (&selector, &hits) in &other.selector_calls {
            self.selector_calls.entry(selector).or_default().merge(hits);
        }
    }

    /// Returns an iterator over all the program counters and their hit counts.
    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.hits.iter().map(|(&pc, &hits)| (pc, hits))
    }

    /// Returns the number of program counters hit in the hitmap.
    #[inline]
    pub fn len(&self) -> usize {
        self.hits.len()
    }

    /// Returns `true` if the hitmap is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.hits.is_empty()
    }
}

/// A unique identifier for a contract.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ContractId {
    pub version: Version,
    pub build_id: String,
    pub source_id: usize,
    pub contract_name: Arc<str>,
}

impl fmt::Display for ContractId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Contract \"{}\" (solc {}, source ID {})",
            self.contract_name, self.version, self.source_id
        )
    }
}

/// An item anchor describes what instruction marks a [CoverageItem] as covered.
#[derive(Clone, Debug)]
pub struct ItemAnchor {
    /// The program counter for the opcode of this anchor.
    pub instruction: u32,
    /// The item ID this anchor points to.
    pub item_id: u32,
}

const _: () = assert!(std::mem::size_of::<ItemAnchor>() == 8);

/// Item anchors for one contract's creation or runtime bytecode.
#[derive(Clone, Debug, Default)]
pub struct ItemAnchors {
    /// Anchors into the source analysis.
    pub anchors: Vec<ItemAnchor>,
    /// Sparse map from anchor indices to the conditional jumps whose taken edges they represent.
    /// Indices distinguish anchors even when they share an item or destination.
    pub jumps: FxHashMap<usize, u32>,
    /// Sparse map from anchor indices of a branch's two paths to the `(pc, conditional)` jumps
    /// that enter the branch's fall-through from elsewhere, such as a loop's back edge into a loop
    /// head that it falls into. Their executions do not count as the fall-through's: all of an
    /// unconditional jump's, and a conditional jump's minus its own fall-through's.
    pub entries: FxHashMap<usize, Vec<(u32, bool)>>,
}

impl ItemAnchors {
    fn hits<'a>(
        &'a self,
        hit_map: &'a HitMap,
    ) -> impl Iterator<Item = (&'a ItemAnchor, NonZeroU32)> {
        let get = |pc| hit_map.get(pc).map_or(0, NonZeroU32::get);
        self.anchors.iter().enumerate().filter_map(move |(index, anchor)| {
            let entries = self.entries.get(&index).map_or(0u32, |jumps| {
                jumps.iter().fold(0u32, |sum, &(jump, conditional)| {
                    let taken = if conditional {
                        get(jump).saturating_sub(get(jump + 1))
                    } else {
                        get(jump)
                    };
                    sum.saturating_add(taken)
                })
            });
            let hits = if let Some(&jump) = self.jumps.get(&index) {
                // A destination can also be reached through the other branch. Count executions
                // of the jump minus its fall-through instruction instead of destination hits.
                let fallthrough = get(jump + 1).saturating_sub(entries);
                NonZeroU32::new(get(jump).saturating_sub(fallthrough))?
            } else {
                NonZeroU32::new(get(anchor.instruction).saturating_sub(entries))?
            };
            Some((anchor, hits))
        })
    }
}

impl fmt::Display for ItemAnchor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "IC {} -> Item {}", self.instruction, self.item_id)
    }
}

/// An execution-based anchor for a coverage item without source-mapped bytecode.
#[derive(Clone, Copy, Debug)]
pub struct ExecutionAnchor {
    /// The item ID this anchor points to.
    pub item_id: u32,
    /// The execution path that marks the item as covered.
    pub kind: ExecutionAnchorKind,
}

/// The execution path associated with an execution-based anchor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecutionAnchorKind {
    /// A successful contract creation.
    Constructor,
    /// An empty calldata call routed to `receive`.
    Receive,
    /// A call routed to `fallback`.
    Fallback,
}

#[derive(Clone, Debug)]
struct ContractExecutionAnchors {
    anchors: Vec<ExecutionAnchor>,
    function_selectors: FxHashSet<[u8; 4]>,
    has_receive: bool,
    fallback_payable: bool,
}

impl ContractExecutionAnchors {
    fn hits(&self, hit_map: &HitMap, kind: ExecutionAnchorKind, is_deployed_code: bool) -> u32 {
        match (kind, is_deployed_code) {
            (ExecutionAnchorKind::Constructor, false) => hit_map.creations,
            (ExecutionAnchorKind::Receive, true) => hit_map.empty_calls.total(true),
            (ExecutionAnchorKind::Fallback, true) => {
                let empty_calls = if self.has_receive {
                    0
                } else {
                    hit_map.empty_calls.total(self.fallback_payable)
                };
                empty_calls
                    + hit_map.short_calls.total(self.fallback_payable)
                    + hit_map
                        .selector_calls
                        .iter()
                        .filter(|(selector, _)| !self.function_selectors.contains(*selector))
                        .map(|(_, hits)| hits.total(self.fallback_payable))
                        .sum::<u32>()
            }
            _ => 0,
        }
    }
}

#[derive(Clone, Debug)]
pub enum CoverageItemKind {
    /// An executable line in the code.
    Line,
    /// A statement in the code.
    Statement,
    /// A branch in the code.
    Branch {
        /// The ID that identifies the branch.
        ///
        /// There may be multiple items with the same branch ID - they belong to the same branch,
        /// but represent different paths.
        branch_id: u32,
        /// The path ID for this branch.
        ///
        /// The first path has ID 0, the next ID 1, and so on.
        path_id: u32,
        /// If true, then the branch anchor is the first opcode within the branch source range.
        is_first_opcode: bool,
    },
    /// A function in the code.
    Function {
        /// The name of the function.
        name: Box<str>,
    },
}

impl PartialEq for CoverageItemKind {
    fn eq(&self, other: &Self) -> bool {
        self.ord_key() == other.ord_key()
    }
}

impl Eq for CoverageItemKind {}

impl PartialOrd for CoverageItemKind {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for CoverageItemKind {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.ord_key().cmp(&other.ord_key())
    }
}

impl CoverageItemKind {
    fn ord_key(&self) -> impl Ord + use<> {
        match *self {
            Self::Line => 0,
            Self::Statement => 1,
            Self::Branch { .. } => 2,
            Self::Function { .. } => 3,
        }
    }
}

#[derive(Clone, Debug)]
pub struct CoverageItem {
    /// The coverage item kind.
    pub kind: CoverageItemKind,
    /// The location of the item in the source code.
    pub loc: SourceLocation,
    /// An alternative source location used only to find the item's bytecode anchor.
    pub anchor_loc: Option<SourceLocation>,
    /// The number of times this item was hit.
    pub hits: u32,
}

/// The source condition and payload of a direct, argument-free custom-error revert.
#[derive(Clone, Debug)]
pub(crate) struct RevertGuard {
    pub condition: SourceLocation,
    pub statement: SourceLocation,
    pub function: SourceLocation,
    pub selector: [u8; 4],
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum CoverageItemKindKey<'a> {
    Line,
    Statement,
    Branch { branch_id: u32, path_id: u32 },
    Function(&'a str),
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct CoverageItemKey<'a> {
    line_start: u32,
    line_end: u32,
    kind_order: u8,
    byte_start: u32,
    byte_end: u32,
    contract_name: &'a str,
    kind: CoverageItemKindKey<'a>,
}

impl<'a> CoverageItemKey<'a> {
    fn new(item: &'a CoverageItem) -> Self {
        let (kind_order, kind) = match &item.kind {
            CoverageItemKind::Line => (0, CoverageItemKindKey::Line),
            CoverageItemKind::Statement => (1, CoverageItemKindKey::Statement),
            CoverageItemKind::Branch { branch_id, path_id, .. } => {
                (2, CoverageItemKindKey::Branch { branch_id: *branch_id, path_id: *path_id })
            }
            CoverageItemKind::Function { name } => {
                (3, CoverageItemKindKey::Function(name.as_ref()))
            }
        };

        Self {
            line_start: item.loc.lines.start,
            line_end: item.loc.lines.end,
            kind_order,
            byte_start: item.loc.bytes.start,
            byte_end: item.loc.bytes.end,
            contract_name: item.loc.contract_name.as_ref(),
            kind,
        }
    }
}

impl PartialEq for CoverageItem {
    fn eq(&self, other: &Self) -> bool {
        self.ord_key() == other.ord_key()
    }
}

impl Eq for CoverageItem {}

impl PartialOrd for CoverageItem {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for CoverageItem {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.ord_key().cmp(&other.ord_key())
    }
}

impl fmt::Display for CoverageItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.fmt_with_source(None).fmt(f)
    }
}

impl CoverageItem {
    fn ord_key(&self) -> impl Ord + use<> {
        (
            self.loc.source_id,
            self.loc.lines.start,
            self.loc.lines.end,
            self.kind.ord_key(),
            self.loc.bytes.start,
            self.loc.bytes.end,
        )
    }

    pub fn fmt_with_source(&self, src: Option<&str>) -> impl fmt::Display {
        solar::data_structures::fmt::from_fn(move |f| {
            match &self.kind {
                CoverageItemKind::Line => {
                    write!(f, "Line")?;
                }
                CoverageItemKind::Statement => {
                    write!(f, "Statement")?;
                }
                CoverageItemKind::Branch { branch_id, path_id, .. } => {
                    write!(f, "Branch (branch: {branch_id}, path: {path_id})")?;
                }
                CoverageItemKind::Function { name } => {
                    write!(f, r#"Function "{name}""#)?;
                }
            }
            write!(f, " (location: ({}), hits: {})", self.loc, self.hits)?;

            if let Some(src) = src
                && let Some(src) = src.get(self.loc.bytes())
            {
                write!(f, " -> ")?;

                let max_len = 64;
                let max_half = max_len / 2;

                if src.len() > max_len {
                    write!(f, "\"{}", src[..max_half].escape_debug())?;
                    write!(f, "...")?;
                    write!(f, "{}\"", src[src.len() - max_half..].escape_debug())?;
                } else {
                    write!(f, "{src:?}")?;
                }
            }

            Ok(())
        })
    }
}

/// A source location.
#[derive(Clone, Debug)]
pub struct SourceLocation {
    /// The source ID.
    pub source_id: usize,
    /// The contract this source range is in.
    pub contract_name: Arc<str>,
    /// Byte range.
    pub bytes: Range<u32>,
    /// Line range. Indices are 1-based.
    pub lines: Range<u32>,
}

impl fmt::Display for SourceLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "source ID: {}, lines: {:?}, bytes: {:?}", self.source_id, self.lines, self.bytes)
    }
}

impl SourceLocation {
    /// Returns the byte range as usize.
    pub const fn bytes(&self) -> Range<usize> {
        self.bytes.start as usize..self.bytes.end as usize
    }

    /// Returns the length of the byte range.
    pub fn len(&self) -> u32 {
        self.bytes.len() as u32
    }

    /// Returns true if the byte range is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Coverage summary for a source file.
#[derive(Clone, Debug, Default)]
pub struct CoverageSummary {
    /// The number of executable lines in the source file.
    pub line_count: usize,
    /// The number of lines that were hit.
    pub line_hits: usize,
    /// The number of statements in the source file.
    pub statement_count: usize,
    /// The number of statements that were hit.
    pub statement_hits: usize,
    /// The number of branches in the source file.
    pub branch_count: usize,
    /// The number of branches that were hit.
    pub branch_hits: usize,
    /// The number of functions in the source file.
    pub function_count: usize,
    /// The number of functions hit.
    pub function_hits: usize,
}

impl CoverageSummary {
    /// Creates a new, empty coverage summary.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a coverage summary from a collection of coverage items.
    pub fn from_items<'a>(items: impl IntoIterator<Item = &'a CoverageItem>) -> Self {
        let mut summary = Self::new();
        summary.add_items(items);
        summary
    }

    /// Adds another coverage summary to this one.
    pub const fn merge(&mut self, other: &Self) {
        let Self {
            line_count,
            line_hits,
            statement_count,
            statement_hits,
            branch_count,
            branch_hits,
            function_count,
            function_hits,
        } = self;
        *line_count += other.line_count;
        *line_hits += other.line_hits;
        *statement_count += other.statement_count;
        *statement_hits += other.statement_hits;
        *branch_count += other.branch_count;
        *branch_hits += other.branch_hits;
        *function_count += other.function_count;
        *function_hits += other.function_hits;
    }

    /// Adds a coverage item to this summary.
    pub const fn add_item(&mut self, item: &CoverageItem) {
        match item.kind {
            CoverageItemKind::Line => {
                self.line_count += 1;
                if item.hits > 0 {
                    self.line_hits += 1;
                }
            }
            CoverageItemKind::Statement => {
                self.statement_count += 1;
                if item.hits > 0 {
                    self.statement_hits += 1;
                }
            }
            CoverageItemKind::Branch { .. } => {
                self.branch_count += 1;
                if item.hits > 0 {
                    self.branch_hits += 1;
                }
            }
            CoverageItemKind::Function { .. } => {
                self.function_count += 1;
                if item.hits > 0 {
                    self.function_hits += 1;
                }
            }
        }
    }

    /// Adds multiple coverage items to this summary.
    pub fn add_items<'a>(&mut self, items: impl IntoIterator<Item = &'a CoverageItem>) {
        for item in items {
            self.add_item(item);
        }
    }
}

/// Merges the function records of builds, as [`CoverageReport::llvm_inputs`] describes, in the
/// order of the builds' IDs. `warn` reports the records that builds define differently.
fn merge_llvm_inputs(
    mut builds: Vec<(&str, Vec<llvm::FunctionInput>)>,
    warn: bool,
) -> Vec<llvm::FunctionInput> {
    builds.sort_by_key(|&(build_id, _)| build_id);
    let mut inputs = Vec::<llvm::FunctionInput>::new();
    let mut by_name = FxHashMap::<String, usize>::default();
    for input in builds.into_iter().flat_map(|(_, inputs)| inputs) {
        let Some(&index) = by_name.get(&input.name) else {
            by_name.insert(input.name.clone(), inputs.len());
            inputs.push(input);
            continue;
        };
        let first = &mut inputs[index];
        // The hits of a record without counters of its own, such as a modifier's, are those of
        // the builds' expansions of it, so the builds differ in more than their hits.
        if first.summed && input.summed {
            if let Some(merged) = llvm::merge_summed(first, &input) {
                *first = merged;
            } else if first.counts.is_empty() != input.counts.is_empty() {
                // A record with expansions has what one without has, and more.
                if first.counts.is_empty() {
                    *first = input;
                }
            } else if warn {
                let _ = sh_warn!(
                    "builds define `{}` with different expansions, so only the hits of one \
                     build count",
                    first.name
                );
            }
            continue;
        }
        if first.hash != input.hash || first.counts.len() != input.counts.len() {
            if warn {
                let _ = sh_warn!(
                    "builds define `{}` differently, so only the hits of the first build count",
                    input.name
                );
            }
            continue;
        }
        for (count, other) in first.counts.iter_mut().zip(&input.counts) {
            *count = count.saturating_add(*other);
        }
        if first.bitmap.len() < input.bitmap.len() {
            first.bitmap.resize(input.bitmap.len(), 0);
        }
        for (byte, other) in first.bitmap.iter_mut().zip(&input.bitmap) {
            *byte |= other;
        }
    }
    inputs.sort_by(|a, b| (&a.filenames[0], &a.name).cmp(&(&b.filenames[0], &b.name)));
    inputs
}

/// The line items of a source from an LLVM coverage mapping, which follow `llvm-cov`'s line rules.
fn line_items<'a>(
    source: &'a InstrumentedSource,
    source_id: usize,
    mapping: &llvm::CoverageMapping,
) -> impl Iterator<Item = CoverageItem> + 'a {
    let stats = mapping.coverage_for_file(&source.filename()).line_stats_from(1);
    stats.into_iter().filter(|stats| stats.mapped).map(move |stats| CoverageItem {
        kind: CoverageItemKind::Line,
        loc: SourceLocation {
            source_id,
            contract_name: Arc::from(""),
            bytes: source.line_bytes(stats.line),
            lines: stats.line..stats.line + 1,
        },
        anchor_loc: None,
        hits: u32::try_from(stats.execution_count).unwrap_or(u32::MAX),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_jump_hits_distinguish_shared_items_and_destinations() {
        let anchors = ItemAnchors {
            anchors: vec![
                ItemAnchor { instruction: 20, item_id: 0 },
                ItemAnchor { instruction: 20, item_id: 0 },
                ItemAnchor { instruction: 20, item_id: 0 },
            ],
            jumps: [(1, 4), (2, 10)].into_iter().collect(),
            ..Default::default()
        };
        for (jump_hits, fallthrough_hits, taken_hits) in
            [(3, 2, 1), (3, 0, 3), (3, 3, 0), (0, 0, 0)]
        {
            let mut hit_map = HitMap::new(Bytes::new());
            hit_map.hits(20, 5);
            hit_map.hits(4, jump_hits);
            hit_map.hits(5, fallthrough_hits);
            hit_map.hits(10, 2);
            hit_map.hits(11, 2);

            let hits = anchors.hits(&hit_map).map(|(_, hits)| hits.get()).collect::<Vec<_>>();
            let expected = if taken_hits == 0 { vec![5] } else { vec![5, taken_hits] };
            assert_eq!(hits, expected);
        }
    }

    #[test]
    fn entries_into_the_fallthrough_are_not_its_hits() {
        // A branch at pc 4 falls into a loop head at pc 5, which a back edge at pc 30 and a
        // conditional jump at pc 40 also enter.
        let anchors = ItemAnchors {
            anchors: vec![
                ItemAnchor { instruction: 5, item_id: 0 },
                ItemAnchor { instruction: 12, item_id: 1 },
            ],
            jumps: [(1, 4)].into_iter().collect(),
            entries: [(0, vec![(30, false), (40, true)]), (1, vec![(30, false), (40, true)])]
                .into_iter()
                .collect(),
        };
        let mut hit_map = HitMap::new(Bytes::new());
        // The branch runs 5 times: twice into the loop, which iterates 3 and 1 times.
        hit_map.hits(4, 5);
        hit_map.hits(5, 8);
        hit_map.hits(30, 4);
        // The conditional jump runs 3 times and jumps twice.
        hit_map.hits(40, 3);
        hit_map.hits(41, 1);
        let hits = anchors.hits(&hit_map).map(|(_, hits)| hits.get()).collect::<Vec<_>>();
        assert_eq!(hits, [2, 3]);
    }

    #[test]
    fn ordinary_anchors_do_not_allocate_jump_metadata() {
        let anchors = ItemAnchors {
            anchors: vec![ItemAnchor { instruction: 20, item_id: 0 }],
            ..Default::default()
        };
        assert_eq!(anchors.jumps.capacity(), 0);
        let mut hit_map = HitMap::new(Bytes::new());
        assert_eq!(anchors.hits(&hit_map).count(), 0);
        hit_map.hits(20, 3);
        assert_eq!(anchors.hits(&hit_map).next().unwrap().1.get(), 3);
    }

    #[test]
    fn saturated_pending_hits_flush_once() {
        let mut hit_map = HitMap::new(Bytes::from_static(&[0]));
        hit_map.record(0);
        hit_map.pending[0] = u32::MAX;
        hit_map.record(0);
        hit_map.record(0);
        hit_map.flush();
        assert_eq!(hit_map.iter().collect::<Vec<_>>(), [(0, u32::MAX)]);
    }

    #[test]
    fn counter_hit_maps_merge_hits_and_test_vectors() {
        let mut hit_map = HitMap::from_counters(Bytes::from_static(&[0]), [(7, 2)], [(1, 0)]);
        let other = HitMap::from_counters(Bytes::from_static(&[0]), [(7, 3), (9, 1)], [(1, 2)]);
        hit_map.merge(&other);
        let mut counters = hit_map.counters().collect::<Vec<_>>();
        counters.sort_unstable();
        assert_eq!(counters, [(7, 5), (9, 1)]);
        let mut vectors = hit_map.mcdc_vectors().collect::<Vec<_>>();
        vectors.sort_unstable();
        assert_eq!(vectors, [(1, 0), (1, 2)]);
    }
}
