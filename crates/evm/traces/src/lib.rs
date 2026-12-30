//! # foundry-evm-traces
//!
//! EVM trace identifying and decoding.

#![cfg_attr(not(test), warn(unused_crate_dependencies))]
#![cfg_attr(docsrs, feature(doc_cfg))]

#[macro_use]
extern crate foundry_common;

#[macro_use]
extern crate tracing;

use evm2::interpreter::op;
use evm2_inspectors::ColorChoice;
use foundry_common::{
    contracts::{ContractsByAddress, ContractsByArtifact},
    shell,
};
use foundry_config::{Chain, Config};
use foundry_evm_core::utils::opcodes;
use foundry_evm_hardforks::{FoundryHardfork, TempoHardfork};
use foundry_evm_networks::NetworkConfigs;
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    collections::BTreeMap,
    fmt::{self, Write},
    ops::{Deref, DerefMut},
};

use alloy_primitives::{Address, Bytes, U256, map::HashMap};
use tempo_contracts::precompiles::TIP20_CHANNEL_RESERVE_ADDRESS;

/// Network context used to identify and decode execution traces.
#[derive(Clone, Copy, Debug)]
pub struct TraceContext {
    chain: Chain,
    networks: NetworkConfigs,
    hardfork: Option<FoundryHardfork>,
}

impl TraceContext {
    pub const fn new(
        chain: Chain,
        networks: NetworkConfigs,
        hardfork: Option<FoundryHardfork>,
    ) -> Self {
        Self { chain, networks, hardfork }
    }

    pub const fn chain(self) -> Chain {
        self.chain
    }

    pub const fn networks(self) -> NetworkConfigs {
        self.networks
    }

    pub const fn hardfork(self) -> Option<FoundryHardfork> {
        self.hardfork
    }

    pub const fn with_hardfork(mut self, hardfork: Option<FoundryHardfork>) -> Self {
        self.hardfork = hardfork;
        self
    }

    /// Completes metadata for a remotely executed trace before decoding.
    /// Locally executed traces must use [`Self::hardfork`] directly, including `None`, so a
    /// configured hardfork cannot replace an explicit execution-spec override.
    pub fn decoding_hardfork(self, config: &Config) -> Option<FoundryHardfork> {
        let execution_network = self.networks.execution_network();
        let mut hardfork = self
            .hardfork
            .or(config.hardfork)
            .filter(|hardfork| hardfork.namespace() == execution_network.hardfork_namespace());
        if hardfork.is_none() && execution_network.is_tempo() {
            hardfork = Some(config.evm_spec_id::<TempoHardfork>().into());
        }
        #[cfg(feature = "monad")]
        if hardfork.is_none() && execution_network.is_monad() {
            hardfork = Some(config.evm_spec_id::<foundry_evm_hardforks::MonadHardfork>().into());
        }
        hardfork
    }
}

pub use evm2_inspectors::tracing::{
    CallTraceArena, FourByteInspector, GethTraceBuilder, ParityTraceBuilder, StackSnapshotType,
    TraceWriter, TracingInspector, TracingInspectorConfig,
    types::{
        CallKind, CallLog, CallTrace, CallTraceNode, CallTraceStep, CallTraceStepExtra,
        DecodedCallData, DecodedCallLog, DecodedCallTrace, DecodedInternalCall, DecodedTraceStep,
        OpNaming, RecordedMemory, SelfdestructTrace, StorageChange, StorageChangeReason,
        TraceMemberOrder,
    },
};

/// Call trace address identifiers.
///
/// Identifiers figure out what ABIs and labels belong to all the addresses of the trace.
pub mod identifier;
use identifier::LocalTraceIdentifier;

mod decoder;
pub use decoder::{CallTraceDecoder, CallTraceDecoderBuilder, DecodedEvent};

pub mod debug;
pub use debug::DebugTraceIdentifier;

pub mod folded_stack_trace;

pub mod backtrace;
pub mod speedscope;

pub mod erc8021;

mod transient;
pub use transient::{
    TransientStorage, TransientStorageChange, TransientStorageChangeReason, TransientStorageTracer,
};

pub type Traces = Vec<(TraceKind, SparsedTraceArena)>;

/// Presentation-only detail for an otherwise empty EVM revert.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum RevertDiagnostic {
    /// A call targeted an address without code.
    CallToNonContract(Address),
    /// A delegate call targeted an address without code.
    DelegateCallToNonContract(Address),
}

impl fmt::Display for RevertDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CallToNonContract(addr) => write!(f, "call to non-contract address {addr}"),
            Self::DelegateCallToNonContract(addr) => write!(
                f,
                "delegatecall to non-contract address {addr} (usually an unliked library)"
            ),
        }
    }
}

/// Trace arena keeping track of ignored trace items.
#[derive(Debug, Clone, Deserialize)]
pub struct SparsedTraceArena {
    /// Full trace arena.
    #[serde(flatten)]
    pub arena: CallTraceArena,
    /// Ranges of trace steps to ignore in format (start_node, start_step) -> (end_node, end_step).
    /// See `foundry_cheatcodes::utils::IgnoredTraces` for more information.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub ignored: HashMap<(usize, usize), (usize, usize)>,
    /// Presentation-only revert diagnostics, keyed by trace node index.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub diagnostics: HashMap<usize, RevertDiagnostic>,
    /// Transient storage accesses (`TLOAD` / `TSTORE`) recorded per trace node index.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub transient_storage: TransientStorage,
    /// The opcode steps recorded for the debugger, if a debug recorder ran.
    #[serde(skip)]
    pub debug_steps: Option<debug::DebugRecording>,
}

#[derive(Serialize)]
struct ResolvedArena<'a> {
    #[serde(flatten)]
    arena: &'a CallTraceArena,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    ignored: &'a HashMap<(usize, usize), (usize, usize)>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    transient_storage: &'a TransientStorage,
}

impl Serialize for SparsedTraceArena {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        ResolvedArena {
            arena: &self.resolve_diagnostics(),
            ignored: &self.ignored,
            transient_storage: &self.transient_storage,
        }
        .serialize(serializer)
    }
}

impl SparsedTraceArena {
    /// Decodes calls and opcode lines with the transient accesses recorded for each node.
    pub async fn decode(&mut self, decoder: &CallTraceDecoder) {
        decoder.prefetch_signatures(self.arena.nodes()).await;
        decoder
            .populate_traces_with_transient(self.arena.nodes_mut(), &self.transient_storage)
            .await;
    }

    /// Applies presentation-only diagnostics to the provided arena.
    fn apply_diagnostics(&self, arena: &mut CallTraceArena) {
        for (&node_idx, diagnostic) in &self.diagnostics {
            if let Some(node) = arena.nodes_mut().get_mut(node_idx) {
                node.trace.decoded.get_or_insert_default().return_data =
                    Some(diagnostic.to_string());
            }
        }
    }

    /// Applies presentation-only diagnostics without consuming ignored trace ranges.
    fn resolve_diagnostics(&self) -> Cow<'_, CallTraceArena> {
        if self.diagnostics.is_empty() {
            Cow::Borrowed(&self.arena)
        } else {
            let mut arena = self.arena.clone();
            self.apply_diagnostics(&mut arena);
            Cow::Owned(arena)
        }
    }

    /// Goes over entire trace arena and removes ignored trace items.
    fn resolve_arena(&self) -> Cow<'_, CallTraceArena> {
        if self.ignored.is_empty() {
            self.resolve_diagnostics()
        } else {
            let mut arena = self.arena.clone();

            fn clear_node(
                nodes: &mut [CallTraceNode],
                node_idx: usize,
                ignored: &HashMap<(usize, usize), (usize, usize)>,
                cur_ignore_end: &mut Option<(usize, usize)>,
            ) {
                let mut internal_calls = Vec::new();
                let mut items_to_remove = Vec::new();
                // Item 0 is an additional None item before the ordering to handle the beginning
                // of the trace. The ordering of this node only changes after the loop.
                for item_idx in 0..=nodes[node_idx].ordering.len() {
                    let item = item_idx.checked_sub(1).map(|idx| nodes[node_idx].ordering[idx]);
                    if let Some(end_node) = ignored.get(&(node_idx, item_idx)) {
                        *cur_ignore_end = Some(*end_node);
                    }

                    let mut remove = cur_ignore_end.is_some() & item.is_some();

                    match item {
                        // we only remove calls if they did not start/pause tracing
                        Some(TraceMemberOrder::Call(child_idx)) => {
                            clear_node(
                                nodes,
                                nodes[node_idx].children[child_idx],
                                ignored,
                                cur_ignore_end,
                            );
                            remove &= cur_ignore_end.is_some();
                        }
                        // we only remove decoded internal calls if they did not start/pause tracing
                        Some(TraceMemberOrder::Step(step_idx)) => {
                            // If this is an internal call beginning, track it in `internal_calls`
                            if let Some(DecodedTraceStep::InternalCall(_, end_step_idx)) =
                                nodes[node_idx].trace.steps[step_idx].decoded()
                            {
                                internal_calls.push((item_idx, remove, *end_step_idx));
                                // we decide if we should remove it later
                                remove = false;
                            }
                            // Handle ends of internal calls
                            internal_calls.retain(|(start_item_idx, remove_start, end_idx)| {
                                if *end_idx != step_idx {
                                    return true;
                                }
                                // only remove start if end should be removed as well
                                if *remove_start && remove {
                                    items_to_remove.push(*start_item_idx);
                                } else {
                                    remove = false;
                                }

                                false
                            });
                        }
                        _ => {}
                    }

                    if remove {
                        items_to_remove.push(item_idx);
                    }

                    if let Some((end_node, end_step_idx)) = cur_ignore_end
                        && node_idx == *end_node
                        && item_idx == *end_step_idx
                    {
                        *cur_ignore_end = None;
                    }
                }

                // Internal call starts are queued at the end of the call, possibly out of order.
                items_to_remove.sort_unstable();
                let mut removed = items_to_remove.into_iter();
                let Some(mut read) = removed.next() else { return };

                // Each one-based index points just past the removed item in the ordering.
                // Move only the visible runs between removals, then shift the tail once.
                let ordering = &mut nodes[node_idx].ordering;
                let mut write = read - 1;
                for next in removed {
                    let end = next - 1;
                    if read < end {
                        ordering.copy_within(read..end, write);
                        write += end - read;
                    }
                    read = next;
                }
                ordering.drain(write..read);
            }

            clear_node(arena.nodes_mut(), 0, &self.ignored, &mut None);

            self.apply_diagnostics(&mut arena);

            Cow::Owned(arena)
        }
    }

    /// Makes a single top-level call that ran below the transaction the root node, one level up.
    ///
    /// A transaction handler can run the top-level calls one level below the transaction, such as
    /// Tempo's for the calls of an AA transaction. The tracer then keeps an empty root node above
    /// them. With more than one top-level call, that root groups the calls and stays.
    ///
    /// The debug recorder already records the steps of a single such call one level up, so only
    /// its frames move here.
    pub fn lift_single_top_level_call(&mut self) {
        let nodes = self.arena.nodes_mut();
        if nodes.len() < 2 || nodes[0].children.len() != 1 || nodes[0].trace != CallTrace::default()
        {
            return;
        }
        nodes.remove(0);
        for node in nodes {
            node.idx -= 1;
            node.parent = node.parent.and_then(|parent| parent.checked_sub(1));
            node.children.iter_mut().for_each(|child| *child -= 1);
            node.trace.depth -= 1;
        }
        self.ignored = std::mem::take(&mut self.ignored)
            .into_iter()
            .map(|((start_node, start_step), (end_node, end_step))| {
                ((start_node.saturating_sub(1), start_step), (end_node.saturating_sub(1), end_step))
            })
            .collect();
        self.diagnostics = std::mem::take(&mut self.diagnostics)
            .into_iter()
            .filter_map(|(node_idx, diagnostic)| Some((node_idx.checked_sub(1)?, diagnostic)))
            .collect();
        self.transient_storage = std::mem::take(&mut self.transient_storage)
            .into_iter()
            .filter_map(|(node_idx, changes)| Some((node_idx.checked_sub(1)?, changes)))
            .collect();
        if let Some(debug_steps) = &mut self.debug_steps {
            debug_steps.frames.remove(0);
            debug_steps.frames.iter_mut().for_each(|frame| frame.depth -= 1);
        }
    }

    /// Returns the arena with only the data that a gas report reads.
    ///
    /// A gas report keeps every sampled run of a test until its suite is reported. Logs, the
    /// return data of calls and spare node capacity are not read, and they add up over the
    /// samples. The output of a create stays, because it is the runtime code that identifies the
    /// created contract.
    pub fn into_gas_report_arena(self) -> CallTraceArena {
        let mut arena = self.arena;
        let nodes = arena.nodes_mut();
        for node in nodes.iter_mut() {
            node.logs = Vec::new();
            node.ordering = Vec::new();
            if !node.trace.kind.is_any_create() {
                node.trace.output = Bytes::new();
            }
        }
        nodes.shrink_to_fit();
        arena
    }
}

impl Deref for SparsedTraceArena {
    type Target = CallTraceArena;

    fn deref(&self) -> &Self::Target {
        &self.arena
    }
}

impl DerefMut for SparsedTraceArena {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.arena
    }
}

/// Decode a collection of call traces.
///
/// The traces will be decoded using the given decoder, if possible.
pub async fn decode_trace_arena(arena: &mut CallTraceArena, decoder: &CallTraceDecoder) {
    decoder.prefetch_signatures(arena.nodes()).await;
    decoder.populate_traces(arena.nodes_mut()).await;
}

/// Render a collection of call traces to a string.
pub fn render_trace_arena(arena: &SparsedTraceArena) -> String {
    render_trace_arena_inner(arena, false, false)
}

/// Prunes trace depth if depth is provided as an argument.
pub fn prune_trace_depth(arena: &mut CallTraceArena, depth: usize) {
    for node in arena.nodes_mut() {
        if usize::from(node.trace.depth) >= depth {
            node.ordering.clear();
        }
    }
}

/// Returns a serializable trace arena containing only nodes visible at `depth`.
pub fn trace_arena_at_depth(arena: &SparsedTraceArena, depth: usize) -> SparsedTraceArena {
    let mut resolved = arena.resolve_arena().into_owned();
    let mut transient_storage = arena.transient_storage.clone();
    if !arena.ignored.is_empty() {
        transient::retain_visible(&resolved, &mut transient_storage);
    }
    let nodes = resolved.nodes_mut();
    let mut reachable = vec![false; nodes.len()];
    let mut pending = vec![0];
    while let Some(node_idx) = pending.pop() {
        if reachable[node_idx] {
            continue;
        }
        reachable[node_idx] = true;
        let node = &nodes[node_idx];
        if usize::from(node.trace.depth) < depth {
            pending.extend(node.ordering.iter().filter_map(|item| match item {
                TraceMemberOrder::Call(child_idx) => Some(node.children[*child_idx]),
                _ => None,
            }));
        }
    }

    let mut remapped = vec![None; nodes.len()];
    for (next_idx, node) in nodes.iter_mut().filter(|node| reachable[node.idx]).enumerate() {
        remapped[node.idx] = Some(next_idx);
        if usize::from(node.trace.depth) >= depth {
            node.ordering.clear();
            node.children.clear();
        } else {
            let mut child_positions = vec![None; node.children.len()];
            let mut children = Vec::with_capacity(node.children.len());
            for (old_position, child) in node.children.iter().copied().enumerate() {
                if reachable[child] {
                    child_positions[old_position] = Some(children.len());
                    children.push(child);
                }
            }
            node.children = children;
            node.ordering = std::mem::take(&mut node.ordering)
                .into_iter()
                .filter_map(|item| match item {
                    TraceMemberOrder::Call(child_idx) => {
                        Some(TraceMemberOrder::Call(child_positions[child_idx]?))
                    }
                    item => Some(item),
                })
                .collect();
        }
    }

    nodes.retain(|node| reachable[node.idx]);
    for node in nodes {
        node.idx = remapped[node.idx].expect("retained trace node has a remapped index");
        node.parent = node.parent.and_then(|parent| remapped[parent]);
        for child in &mut node.children {
            *child = remapped[*child].expect("retained trace child has a remapped index");
        }
    }

    let transient_storage = transient_storage
        .into_iter()
        .filter_map(|(node_idx, changes)| Some((remapped.get(node_idx).copied()??, changes)))
        .collect();

    SparsedTraceArena {
        arena: resolved,
        ignored: Default::default(),
        diagnostics: Default::default(),
        transient_storage,
        debug_steps: None,
    }
}

/// Render a collection of call traces to a string optionally including contract creation bytecodes
/// and in JSON format.
pub fn render_trace_arena_inner(
    arena: &SparsedTraceArena,
    with_bytecodes: bool,
    with_storage_changes: bool,
) -> String {
    render_projected(arena, with_bytecodes, with_storage_changes, None)
}

/// Renders calls through the requested depth, borrowing the original steps when no projection is
/// needed.
pub fn render_trace_arena_with_depth(
    arena: &mut SparsedTraceArena,
    with_bytecodes: bool,
    with_storage_changes: bool,
    depth: Option<usize>,
) -> String {
    if with_storage_changes
        && !arena.transient_storage.is_empty()
        && depth.is_none()
        && arena.ignored.is_empty()
        && arena.diagnostics.is_empty()
        && !shell::is_json()
    {
        return transient::with_annotations(&mut arena.arena, &arena.transient_storage, |trace| {
            render_text(Cow::Borrowed(trace), with_bytecodes, true)
        });
    }
    render_projected(arena, with_bytecodes, with_storage_changes, depth)
}

fn render_projected(
    arena: &SparsedTraceArena,
    with_bytecodes: bool,
    with_storage_changes: bool,
    depth: Option<usize>,
) -> String {
    if shell::is_json()
        && let Some(depth) = depth
    {
        let projected = trace_arena_at_depth(arena, depth);
        return serde_json::to_string(&projected).expect("Failed to serialize traces");
    }
    let mut resolved = arena.resolve_arena();
    let mut changes = Cow::Borrowed(&arena.transient_storage);
    if !arena.ignored.is_empty() && !changes.is_empty() {
        transient::retain_visible(&resolved, changes.to_mut());
    }
    if shell::is_json() {
        return serde_json::to_string(&ResolvedArena {
            arena: &resolved,
            ignored: &HashMap::default(),
            transient_storage: &changes,
        })
        .expect("Failed to serialize traces");
    }

    if let Some(depth) = depth {
        prune_trace_depth(resolved.to_mut(), depth);
    }

    if with_storage_changes && !changes.is_empty() {
        transient::annotate(resolved.to_mut(), &changes, |_, _, _, _| {});
    }
    render_text(resolved, with_bytecodes, with_storage_changes)
}

fn render_text(
    mut resolved: Cow<'_, CallTraceArena>,
    with_bytecodes: bool,
    with_storage_changes: bool,
) -> String {
    let mut tempo_changes = None;
    if with_storage_changes {
        tempo_changes = tempo_channel_storage_decodes(&resolved);

        let needs_dedup = resolved.as_ref().nodes().iter().any(|node| {
            node.trace.steps.iter().any(|step| {
                step.storage_change.is_some()
                    && matches!(step.decoded(), Some(DecodedTraceStep::Line(_)))
            })
        });
        if needs_dedup {
            // Remove storage text that is already represented by an opcode line.
            for node in resolved.to_mut().nodes_mut() {
                for step in &mut node.trace.steps {
                    if step.storage_change.is_some()
                        && matches!(step.decoded(), Some(DecodedTraceStep::Line(_)))
                    {
                        step.storage_change = None;
                    }
                }
            }
        }
    }

    let mut w = TraceWriter::new(Vec::<u8>::new())
        .color_cheatcodes(true)
        .use_colors(convert_color_choice(shell::color_choice()))
        .write_bytecodes(with_bytecodes)
        .with_storage_changes(with_storage_changes);
    w.write_arena(resolved.as_ref()).expect("Failed to write traces");
    let mut rendered =
        String::from_utf8(w.into_writer()).expect("trace writer wrote invalid UTF-8");
    if let Some(tempo_changes) = tempo_changes {
        if !rendered.ends_with('\n') {
            rendered.push('\n');
        }
        rendered.push_str(&tempo_changes);
    }

    rendered
}

fn tempo_channel_storage_decodes(arena: &CallTraceArena) -> Option<String> {
    let decoded_changes = arena
        .nodes()
        .iter()
        .filter(|node| node.trace.address == TIP20_CHANNEL_RESERVE_ADDRESS)
        .flat_map(compact_channel_storage_changes)
        .collect::<Vec<_>>();

    if decoded_changes.is_empty() {
        return None;
    }

    let mut rendered = String::new();
    rendered.push_str("Decoded TIP20ChannelReserve storage:\n");
    for (slot, before, after) in decoded_changes {
        writeln!(
            rendered,
            "  @ {}: {} -> {}",
            format_storage_word(slot),
            format_channel_state(before),
            format_channel_state(after),
        )
        .unwrap();
    }
    Some(rendered)
}

fn compact_channel_storage_changes(node: &CallTraceNode) -> Vec<(U256, U256, U256)> {
    let mut changes_map = BTreeMap::new();
    for step in &node.trace.steps {
        if let Some(change) = &step.storage_change
            && change.had_value.is_some()
        {
            let (_first, last) = changes_map.entry(change.key).or_insert((&**change, &**change));
            *last = &**change;
        }
    }

    changes_map
        .into_iter()
        .filter_map(|(key, (first, last))| {
            let before = first.had_value.unwrap_or_default();
            let after = last.value;
            (before != after).then_some((key, before, after))
        })
        .collect()
}

fn format_channel_state(value: U256) -> String {
    let (
        settled,
        deposit,
        close_requested_at,
        uses_logical_receive_policy_sender,
        has_opening_commitment,
    ) = decode_channel_state(value);
    format!(
        "{{settled: {settled}, deposit: {deposit}, closeRequestedAt: {close_requested_at}, \
         usesLogicalReceivePolicySender: {uses_logical_receive_policy_sender}, \
         hasOpeningCommitment: {has_opening_commitment}}}"
    )
}

/// Decodes the packed TIP-1034 `ChannelState` slot, with the flags TIP-1166 documents in bits
/// 224..239: `usesLogicalReceivePolicySender` (T12) and `hasOpeningCommitment` (T15). Slots
/// written before those hardforks read the flags as false.
fn decode_channel_state(value: U256) -> (U256, U256, u32, bool, bool) {
    let mask96 = (U256::ONE << 96) - U256::ONE;
    let mask32 = (U256::ONE << 32) - U256::ONE;
    let settled: U256 = value & mask96;
    let deposit: U256 = (value >> 96usize) & mask96;
    let close_requested_at_word: U256 = (value >> 192usize) & mask32;
    let close_requested_at = close_requested_at_word.to::<u32>();
    let uses_logical_receive_policy_sender = value.byte(28) != 0;
    let has_opening_commitment = value.byte(29) != 0;
    (
        settled,
        deposit,
        close_requested_at,
        uses_logical_receive_policy_sender,
        has_opening_commitment,
    )
}

fn format_storage_word(value: U256) -> String {
    if value < U256::from(1_000_000u64) { value.to_string() } else { format!("{value:#x}") }
}

const fn convert_color_choice(choice: shell::ColorChoice) -> ColorChoice {
    match choice {
        shell::ColorChoice::Auto => ColorChoice::Auto,
        shell::ColorChoice::Always => ColorChoice::Always,
        shell::ColorChoice::Never => ColorChoice::Never,
    }
}

/// Specifies the kind of trace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TraceKind {
    Deployment,
    Setup,
    Execution,
}

impl TraceKind {
    /// Returns `true` if the trace kind is [`Deployment`].
    ///
    /// [`Deployment`]: TraceKind::Deployment
    #[must_use]
    pub const fn is_deployment(self) -> bool {
        matches!(self, Self::Deployment)
    }

    /// Returns `true` if the trace kind is [`Setup`].
    ///
    /// [`Setup`]: TraceKind::Setup
    #[must_use]
    pub const fn is_setup(self) -> bool {
        matches!(self, Self::Setup)
    }

    /// Returns `true` if the trace kind is [`Execution`].
    ///
    /// [`Execution`]: TraceKind::Execution
    #[must_use]
    pub const fn is_execution(self) -> bool {
        matches!(self, Self::Execution)
    }
}

/// Given a list of traces and artifacts, it returns a map connecting address to abi
pub fn load_contracts<'a>(
    traces: impl IntoIterator<Item = &'a CallTraceArena>,
    known_contracts: &ContractsByArtifact,
) -> ContractsByAddress {
    let mut local_identifier = LocalTraceIdentifier::new(known_contracts);
    let decoder = CallTraceDecoder::new();
    let mut contracts = ContractsByAddress::new();
    for trace in traces {
        for address in decoder.identify_addresses(trace, &mut local_identifier) {
            if let (Some(contract), Some(abi)) = (address.contract, address.abi) {
                contracts.insert(address.address, (contract, abi.into_owned()));
            }
        }
    }
    contracts
}

/// Different kinds of internal functions tracing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InternalTraceMode {
    #[default]
    None,
    /// Traces internal functions without decoding inputs/outputs from memory.
    Simple,
    /// Same as `Simple`, but also tracks memory snapshots.
    Full,
}

/// Opcode step recording granularity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StepRecording {
    /// No opcode steps.
    #[default]
    None,
    /// Record only JUMP/JUMPDEST steps.
    Jumps,
    /// Record all opcode steps.
    All,
}

impl StepRecording {
    const fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::All, _) | (_, Self::All) => Self::All,
            (Self::Jumps, _) | (_, Self::Jumps) => Self::Jumps,
            (Self::None, Self::None) => Self::None,
        }
    }
}

/// Trace data requirements composed across independent feature axes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TraceRequirements {
    calls: bool,
    steps: StepRecording,
    memory_snapshots: bool,
    stack_snapshots: bool,
    returndata_snapshots: bool,
    immediate_bytes: bool,
    state_diff: bool,
    bytecode: bool,
    debug_recording: bool,
}

impl TraceRequirements {
    pub const fn none() -> Self {
        Self {
            calls: false,
            steps: StepRecording::None,
            memory_snapshots: false,
            stack_snapshots: false,
            returndata_snapshots: false,
            immediate_bytes: false,
            state_diff: false,
            bytecode: false,
            debug_recording: false,
        }
    }

    pub const fn with_calls(mut self, yes: bool) -> Self {
        self.calls |= yes;
        self
    }

    pub const fn merge(mut self, other: Self) -> Self {
        self.calls |= other.calls;
        self.steps = self.steps.merge(other.steps);
        self.memory_snapshots |= other.memory_snapshots;
        self.stack_snapshots |= other.stack_snapshots;
        self.returndata_snapshots |= other.returndata_snapshots;
        self.immediate_bytes |= other.immediate_bytes;
        self.state_diff |= other.state_diff;
        self.bytecode |= other.bytecode;
        self.debug_recording |= other.debug_recording;
        self
    }

    pub const fn with_steps(mut self, steps: StepRecording) -> Self {
        self.steps = self.steps.merge(steps);
        self
    }

    pub const fn with_memory_snapshots(mut self, yes: bool) -> Self {
        self.memory_snapshots |= yes;
        self
    }

    pub const fn with_stack_snapshots(mut self, yes: bool) -> Self {
        self.stack_snapshots |= yes;
        self
    }

    pub const fn with_debug(mut self, yes: bool) -> Self {
        if yes {
            self.calls = true;
            self.steps = StepRecording::All;
            self.memory_snapshots = true;
            self.stack_snapshots = true;
            self.returndata_snapshots = true;
            self.immediate_bytes = true;
            self.state_diff = true;
            self.bytecode = true;
        }
        self
    }

    /// Records the debugger's opcode steps with a debug recorder instead of the tracer.
    ///
    /// The tracer keeps the call trace and the bytecode of each call; the steps go straight into
    /// one step table, see [`debug::DebugRecording`].
    pub const fn with_debug_recording(mut self, yes: bool) -> Self {
        if yes {
            self.calls = true;
            self.bytecode = true;
            self.debug_recording = true;
        }
        self
    }

    /// Whether a debug recorder records the opcode steps.
    pub const fn debug_recording(&self) -> bool {
        self.debug_recording
    }

    pub const fn with_decode_internal(self, mode: InternalTraceMode) -> Self {
        match mode {
            InternalTraceMode::None => self,
            InternalTraceMode::Simple => {
                self.with_calls(true).with_steps(StepRecording::Jumps).with_stack_snapshots(true)
            }
            InternalTraceMode::Full => self
                .with_calls(true)
                .with_steps(StepRecording::Jumps)
                .with_memory_snapshots(true)
                .with_stack_snapshots(true),
        }
    }

    pub const fn with_all_steps(self, yes: bool) -> Self {
        if yes { self.with_calls(true).with_steps(StepRecording::All) } else { self }
    }

    pub const fn with_state_changes(mut self, yes: bool) -> Self {
        self.state_diff |= yes;
        if yes {
            self.calls = true;
        }
        self
    }

    /// Records every step alongside a state diff, for outputs that show all of them.
    pub const fn with_state_diff_all_steps(mut self, yes: bool) -> Self {
        if yes && self.state_diff {
            self.steps = StepRecording::All;
        }
        self
    }

    pub const fn with_verbosity(self, verbosity: u8) -> Self {
        match verbosity {
            0..3 => self,
            3..=4 => self.with_calls(true),
            _ if matches!(self.steps, StepRecording::All) || self.debug_recording => {
                self.with_calls(true)
            }
            _ => self.with_state_changes(true),
        }
    }

    pub fn into_config(self) -> Option<TracingInspectorConfig> {
        if !self.calls && self.steps == StepRecording::None && !self.state_diff {
            return None;
        }

        // State diffs read only storage and transient storage steps, and backtraces the step that
        // ends each frame. Internal call decoding needs every step between its jumps.
        let steps = if self.state_diff && self.steps == StepRecording::Jumps {
            StepRecording::All
        } else {
            self.steps
        };
        TracingInspectorConfig {
            record_steps: self.state_diff || steps != StepRecording::None,
            record_inputs: true,
            record_bytecode: self.bytecode,
            step_limit: None,
            record_memory_snapshots: self.memory_snapshots,
            record_stack_snapshots: if self.stack_snapshots {
                StackSnapshotType::Full
            } else {
                StackSnapshotType::None
            },
            record_logs: true,
            record_state_diff: self.state_diff,
            record_returndata_snapshots: self.returndata_snapshots,
            record_opcodes_filter: match steps {
                StepRecording::All => None,
                StepRecording::None => self.state_diff.then(|| {
                    opcodes([
                        op::SLOAD,
                        op::SSTORE,
                        op::TLOAD,
                        op::TSTORE,
                        op::STOP,
                        op::RETURN,
                        op::REVERT,
                        op::INVALID,
                        op::SELFDESTRUCT,
                    ])
                }),
                StepRecording::Jumps => Some(opcodes([op::JUMP, op::JUMPDEST])),
            },
            record_precompile_calls: false,
            record_immediate_bytes: self.immediate_bytes,
            record_step_deltas: false,
        }
        .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_network::TransactionBuilder;
    use evm2::{
        bytecode::Bytecode,
        evm::{AccountInfo, InMemoryDB},
        interpreter::{InstrStop, opcode::OpCode},
    };
    use foundry_evm_core::evm::{
        EvmEnv, EvmFactoryFor, FoundryEvmFactory, FoundryEvmNetwork, FoundryTxConversion, SpecFor,
        TransactionRequestFor, TypesFor,
    };
    use snapbox::{assert_data_eq, str};

    /// Traces a call to a contract whose sub-call reverts without data on `FEN`'s default spec, and
    /// renders the decoded trace.
    async fn render_reverting_subcall<FEN: FoundryEvmNetwork>() -> String
    where
        TransactionRequestFor<FEN>: Default,
    {
        let (caller, target, reverter) = (
            Address::with_last_byte(0xCA),
            Address::with_last_byte(0xC0),
            Address::with_last_byte(0xC1),
        );
        // `call(gas(), reverter, 0, 0, 0, 0, 0); stop`.
        let mut code = [0x60, 0x00].repeat(5);
        code.push(0x73);
        code.extend_from_slice(reverter.as_slice());
        code.extend([0x5a, 0xf1, 0x00]);
        let mut db = InMemoryDB::default();
        db.insert_account_info(&caller, AccountInfo::default().with_balance(U256::from(1e18)));
        for (address, code) in [(target, &code[..]), (reverter, &[0x60, 0x00, 0x60, 0x00, 0xfd])] {
            let code = Bytecode::new_legacy(Bytes::copy_from_slice(code));
            db.insert_account_info(&address, AccountInfo::default().with_code(code));
        }
        let factory = EvmFactoryFor::<FEN>::default();
        let spec = SpecFor::<FEN>::default();
        let env = EvmEnv::new(spec, factory.version(spec, 31337), Default::default());
        let mut evm = factory.create_evm(db, env);
        evm.set_inspector(TracingInspector::new(TracingInspectorConfig::default_parity()));
        let request = TransactionRequestFor::<FEN>::default()
            .with_from(caller)
            .with_to(target)
            .with_nonce(0)
            .with_chain_id(31337)
            .with_gas_limit(1_000_000)
            .with_max_fee_per_gas(0)
            .with_max_priority_fee_per_gas(0);
        let tx = TypesFor::<FEN>::tx_from_request(request).unwrap();
        assert!(evm.transact(&tx).unwrap().commit().status);

        let mut arena = evm.clear_inspector_as::<TracingInspector>().unwrap().into_traces();
        decode_trace_arena(&mut arena, &CallTraceDecoder::new().clone()).await;
        render_trace_arena(&SparsedTraceArena {
            arena,
            ignored: Default::default(),
            diagnostics: Default::default(),
            transient_storage: Default::default(),
            debug_steps: None,
        })
    }

    async fn tracing_suite<FEN: FoundryEvmNetwork>()
    where
        TransactionRequestFor<FEN>: Default,
    {
        assert_data_eq!(
            render_reverting_subcall::<FEN>().await,
            str![[r#"
  [..] 0x00000000000000000000000000000000000000C0::fallback()
    ├─ [..] 0x00000000000000000000000000000000000000C1::fallback()
    │   └─ ← [Revert] EvmError: Revert
    └─ ← [Stop]

"#]]
        );
    }

    #[tokio::test]
    async fn tracing() {
        tracing_suite::<foundry_evm_core::evm::EthEvmNetwork>().await;
        tracing_suite::<foundry_evm_core::evm::TempoEvmNetwork>().await;
        #[cfg(feature = "optimism")]
        tracing_suite::<foundry_evm_core::evm::OpEvmNetwork>().await;
        #[cfg(feature = "base")]
        tracing_suite::<foundry_evm_core::evm::BaseEvmNetwork>().await;
        #[cfg(feature = "monad")]
        tracing_suite::<foundry_evm_core::evm::MonadEvmNetwork>().await;
    }

    #[test]
    fn trace_context_uses_the_execution_network_hardfork_namespace() {
        let config = Config {
            hardfork: Some(FoundryHardfork::Ethereum(
                foundry_evm_hardforks::EthereumHardfork::Cancun,
            )),
            ..Default::default()
        };
        let context = TraceContext::new(Chain::tempo_mainnet(), NetworkConfigs::with_tempo(), None);

        assert!(matches!(context.decoding_hardfork(&config), Some(FoundryHardfork::Tempo(_))));
    }

    #[test]
    fn trace_depth_projection_removes_and_reindexes_nodes() {
        let mut arena = CallTraceArena::default();
        arena.nodes_mut().extend([
            CallTraceNode {
                parent: Some(0),
                children: vec![2],
                idx: 1,
                trace: CallTrace { depth: 1, ..Default::default() },
                ordering: vec![TraceMemberOrder::Call(0)],
                ..Default::default()
            },
            CallTraceNode {
                parent: Some(1),
                idx: 2,
                trace: CallTrace { depth: 2, ..Default::default() },
                ..Default::default()
            },
            CallTraceNode {
                parent: Some(0),
                idx: 3,
                trace: CallTrace { depth: 1, ..Default::default() },
                ..Default::default()
            },
        ]);
        let root = &mut arena.nodes_mut()[0];
        root.children = vec![1, 3];
        root.ordering = vec![TraceMemberOrder::Call(0), TraceMemberOrder::Call(1)];
        let write = TransientStorageChange {
            step_idx: 0,
            key: U256::ZERO,
            value: U256::ONE,
            had_value: Some(U256::ZERO),
            reason: TransientStorageChangeReason::Tstore,
        };
        let arena = SparsedTraceArena {
            arena,
            ignored: Default::default(),
            diagnostics: Default::default(),
            transient_storage: BTreeMap::from([(2, vec![]), (3, vec![write])]),
            debug_steps: None,
        };

        let json = serde_json::to_value(&arena).unwrap();
        assert_eq!(json["transient_storage"]["3"][0]["reason"], "TSTORE");
        let encoded = ron::to_string(&arena).unwrap();
        let arena = ron::from_str(&encoded).unwrap();
        let arena = trace_arena_at_depth(&arena, 1);
        assert_eq!(arena.transient_storage, BTreeMap::from([(2, vec![write])]));

        assert_eq!(arena.nodes().len(), 3);
        assert_eq!(arena.nodes()[0].children, [1, 2]);
        assert_eq!(arena.nodes()[1].idx, 1);
        assert!(arena.nodes()[1].children.is_empty());
        assert!(arena.nodes()[1].ordering.is_empty());
        assert_eq!(arena.nodes()[2].idx, 2);
        assert_eq!(arena.nodes()[2].parent, Some(0));
        assert!(arena.ignored.is_empty());
    }

    #[test]
    fn decodes_tip1034_packed_channel_state() {
        let settled = U256::from(123u64);
        let deposit = U256::from(456u64);
        let close_requested_at = U256::from(1_780_495_200u64);
        let packed = settled | (deposit << 96usize) | (close_requested_at << 192usize);

        // Pre-T12 slots leave bits 224..255 zero, so both flags read as false.
        assert_eq!(decode_channel_state(packed), (settled, deposit, 1_780_495_200, false, false));
        assert_eq!(
            format_channel_state(packed),
            "{settled: 123, deposit: 456, closeRequestedAt: 1780495200, \
             usesLogicalReceivePolicySender: false, hasOpeningCommitment: false}"
        );

        // TIP-1166: `usesLogicalReceivePolicySender` is bits 224..231 and `hasOpeningCommitment`
        // is bits 232..239, each 0 or 1. Set them one at a time so a swapped layout fails.
        let receive_policy_sender = packed | (U256::ONE << 224usize);
        assert_eq!(
            decode_channel_state(receive_policy_sender),
            (settled, deposit, 1_780_495_200, true, false)
        );
        let opening_commitment = packed | (U256::ONE << 232usize);
        assert_eq!(
            decode_channel_state(opening_commitment),
            (settled, deposit, 1_780_495_200, false, true)
        );
        assert_eq!(
            format_channel_state(receive_policy_sender | opening_commitment),
            "{settled: 123, deposit: 456, closeRequestedAt: 1780495200, \
             usesLogicalReceivePolicySender: true, hasOpeningCommitment: true}"
        );
    }

    fn storage_step(op: OpCode) -> CallTraceStep {
        CallTraceStep {
            pc: 0,
            op,
            op_naming: OpNaming::Table,
            stack: None,
            push_stack: None,
            memory: None,
            gas_remaining: 0,
            gas_refund_counter: 0,
            gas_cost: 0,
            state_gas_reservoir: None,
            storage_change: None,
            status: Some(InstrStop::Stop),
            extra: None,
        }
    }

    #[test]
    fn transient_summary_does_not_change_subsequent_renders() {
        let mut arena = CallTraceArena::default();
        let root = &mut arena.nodes_mut()[0];
        root.ordering.push(TraceMemberOrder::Step(0));
        let mut step = storage_step(OpCode::TSTORE);
        step.extra = CallTraceStepExtra { state_gas_cost: Some(1), ..Default::default() }.boxed();
        root.trace.steps.push(step);
        let write = TransientStorageChange {
            step_idx: 0,
            key: U256::ONE,
            value: U256::from(2),
            had_value: Some(U256::ZERO),
            reason: TransientStorageChangeReason::Tstore,
        };
        let mut traces = SparsedTraceArena {
            arena,
            ignored: Default::default(),
            diagnostics: Default::default(),
            transient_storage: BTreeMap::from([(0, vec![write])]),
            debug_steps: None,
        };
        let original = traces.arena.clone();
        let plain = render_trace_arena(&traces);
        let verbose = render_trace_arena_with_depth(&mut traces, false, true, None);
        assert!(verbose.contains("transient @ 1: 0 → 2"));
        assert_eq!(traces.arena.nodes(), original.nodes());
        assert_eq!(render_trace_arena(&traces), plain);
    }

    #[test]
    fn tempo_storage_decodes_do_not_insert_extra_blank_line() {
        let mut arena = CallTraceArena::default();
        let root = &mut arena.nodes_mut()[0];
        root.ordering.push(TraceMemberOrder::Step(0));
        root.trace = CallTrace {
            address: TIP20_CHANNEL_RESERVE_ADDRESS,
            success: true,
            steps: vec![CallTraceStep {
                storage_change: Some(Box::new(StorageChange {
                    key: U256::ONE,
                    value: U256::from(2),
                    had_value: Some(U256::ONE),
                    reason: StorageChangeReason::SSTORE,
                })),
                ..storage_step(OpCode::SSTORE)
            }],
            ..Default::default()
        };

        let rendered = render_trace_arena_inner(
            &SparsedTraceArena {
                arena,
                ignored: Default::default(),
                diagnostics: Default::default(),
                transient_storage: Default::default(),
                debug_steps: None,
            },
            false,
            true,
        );

        assert!(rendered.contains("\nDecoded TIP20ChannelReserve storage:\n"));
        assert!(!rendered.contains("\n\nDecoded TIP20ChannelReserve storage:\n"));
    }

    #[test]
    fn revert_diagnostic_only_changes_resolved_trace() {
        let traces = SparsedTraceArena {
            arena: CallTraceArena::default(),
            ignored: Default::default(),
            diagnostics: HashMap::from_iter([(
                0,
                RevertDiagnostic::CallToNonContract(alloy_primitives::Address::ZERO),
            )]),
            transient_storage: Default::default(),
            debug_steps: None,
        };

        let resolved = traces.resolve_arena();
        assert_eq!(
            resolved.nodes()[0].trace.decoded.as_ref().unwrap().return_data.as_deref(),
            Some("call to non-contract address 0x0000000000000000000000000000000000000000")
        );
        assert!(resolved.nodes()[0].trace.output.is_empty());
        assert!(traces.arena.nodes()[0].trace.decoded.is_none());
        assert!(traces.arena.nodes()[0].trace.output.is_empty());
    }

    #[test]
    fn serialization_resolves_diagnostics_without_consuming_ignored_ranges() {
        let mut arena = CallTraceArena::default();
        let root = &mut arena.nodes_mut()[0];
        root.logs = vec![CallLog::default(), CallLog::default(), CallLog::default()];
        root.ordering =
            vec![TraceMemberOrder::Log(0), TraceMemberOrder::Log(1), TraceMemberOrder::Log(2)];

        let traces = SparsedTraceArena {
            arena,
            ignored: HashMap::from_iter([((0, 1), (0, 2))]),
            diagnostics: HashMap::from_iter([(
                0,
                RevertDiagnostic::CallToNonContract(alloy_primitives::Address::ZERO),
            )]),
            transient_storage: Default::default(),
            debug_steps: None,
        };

        let serialized = ron::to_string(&traces).unwrap();
        let deserialized: SparsedTraceArena = ron::from_str(&serialized).unwrap();
        assert_eq!(
            deserialized.arena.nodes()[0].ordering,
            [TraceMemberOrder::Log(0), TraceMemberOrder::Log(1), TraceMemberOrder::Log(2)]
        );
        assert_eq!(deserialized.ignored, traces.ignored);
        assert!(deserialized.diagnostics.is_empty());
        assert_eq!(
            deserialized.arena.nodes()[0].trace.decoded.as_ref().unwrap().return_data.as_deref(),
            Some("call to non-contract address 0x0000000000000000000000000000000000000000")
        );
        assert!(deserialized.arena.nodes()[0].trace.output.is_empty());

        let resolved = deserialized.resolve_arena();
        assert_eq!(resolved.nodes()[0].ordering, [TraceMemberOrder::Log(2)]);
        assert_eq!(
            resolved.nodes()[0].trace.decoded.as_ref().unwrap().return_data.as_deref(),
            Some("call to non-contract address 0x0000000000000000000000000000000000000000")
        );
        assert!(render_trace_arena(&deserialized).contains("call to non-contract address"));
    }

    #[test]
    fn resolve_arena_preserves_order_around_ignored_internal_calls() {
        let mut arena = CallTraceArena::default();
        let root = &mut arena.nodes_mut()[0];
        root.ordering = (0..7).map(TraceMemberOrder::Step).collect();
        root.trace.steps = vec![storage_step(OpCode::JUMP); 7];
        *root.trace.steps[1].decoded_mut() = DecodedTraceStep::InternalCall(
            DecodedInternalCall { func_name: "f".into(), args: None, return_data: None },
            3,
        );
        let traces = SparsedTraceArena {
            arena,
            ignored: HashMap::from_iter([((0, 2), (0, 4)), ((0, 6), (0, 6))]),
            diagnostics: Default::default(),
            transient_storage: Default::default(),
            debug_steps: None,
        };

        assert_eq!(
            traces.resolve_arena().nodes()[0].ordering,
            [TraceMemberOrder::Step(0), TraceMemberOrder::Step(4), TraceMemberOrder::Step(6)]
        );
    }

    #[test]
    fn verbosity_0_through_2_is_noop() {
        for v in 0..=2 {
            assert_eq!(
                TraceRequirements::none().with_verbosity(v),
                TraceRequirements::none(),
                "v={v}"
            );
            assert_eq!(
                TraceRequirements::none().with_calls(true).with_verbosity(v),
                TraceRequirements::none().with_calls(true),
                "v={v}"
            );
            assert_eq!(
                TraceRequirements::none().with_debug(true).with_verbosity(v),
                TraceRequirements::none().with_debug(true),
                "v={v}"
            );
        }
    }

    #[test]
    fn verbosity_3_and_4_raises_to_call() {
        for v in 3..=4 {
            assert_eq!(
                TraceRequirements::none().with_verbosity(v),
                TraceRequirements::none().with_calls(true),
                "v={v}"
            );
            assert_eq!(
                TraceRequirements::none().with_debug(true).with_verbosity(v),
                TraceRequirements::none().with_debug(true),
                "v={v}"
            );
            assert_eq!(
                TraceRequirements::none().with_state_changes(true).with_verbosity(v),
                TraceRequirements::none().with_state_changes(true),
                "v={v}"
            );
        }
    }

    #[test]
    fn verbosity_5_raises_to_record_state_diff() {
        let state_changes = TraceRequirements::none().with_state_changes(true);

        assert_eq!(TraceRequirements::none().with_verbosity(5), state_changes);
        assert_eq!(TraceRequirements::none().with_calls(true).with_verbosity(5), state_changes);
        let cfg = TraceRequirements::none()
            .with_calls(true)
            .with_steps(StepRecording::Jumps)
            .with_verbosity(5)
            .into_config()
            .unwrap();
        assert!(cfg.record_state_diff);
        assert!(cfg.record_opcodes_filter.is_none());
        assert_eq!(
            TraceRequirements::none().with_debug(true).with_verbosity(5),
            TraceRequirements::none().with_debug(true)
        );
        assert_eq!(
            TraceRequirements::none().with_state_changes(true).with_verbosity(5),
            state_changes
        );
    }

    #[test]
    fn config_at_verbosity_0_is_none() {
        assert!(TraceRequirements::none().with_verbosity(0).into_config().is_none());
    }

    #[test]
    fn config_at_verbosity_3_records_calls_only() {
        let cfg = TraceRequirements::none().with_verbosity(3).into_config().unwrap();
        assert!(!cfg.record_steps, "verbosity 3 should not record steps");
        assert!(!cfg.record_state_diff, "verbosity 3 should not record state diff");
        assert!(cfg.record_logs, "verbosity 3 should record logs");
    }

    #[test]
    fn config_at_verbosity_5_records_steps_and_state_diff() {
        let cfg = TraceRequirements::none().with_verbosity(5).into_config().unwrap();
        assert!(cfg.record_steps, "verbosity 5 must record steps for backtraces");
        assert!(cfg.record_state_diff, "verbosity 5 must record state diff");
        assert!(cfg.record_logs, "verbosity 5 must record logs");
        // RecordStateDiff should NOT enable expensive debug-level features.
        assert!(!cfg.record_memory_snapshots, "verbosity 5 should not record memory snapshots");
        assert_eq!(
            cfg.record_stack_snapshots,
            StackSnapshotType::None,
            "verbosity 5 should not record stack snapshots"
        );
        // State diff reads storage and transient storage opcodes, and backtraces the opcode that
        // ends each frame.
        assert_eq!(
            cfg.record_opcodes_filter,
            Some(opcodes([
                op::SLOAD,
                op::SSTORE,
                op::TLOAD,
                op::TSTORE,
                op::STOP,
                op::RETURN,
                op::REVERT,
                op::INVALID,
                op::SELFDESTRUCT,
            ])),
            "verbosity 5 records only the opcodes state diffs and backtraces read"
        );
    }

    #[test]
    fn config_debug_mode_unchanged() {
        // Debug mode must still enable full recording for the debugger.
        let cfg = TraceRequirements::none().with_debug(true).into_config().unwrap();
        assert!(cfg.record_steps);
        assert!(cfg.record_memory_snapshots, "Debug must record memory snapshots");
        assert_eq!(
            cfg.record_stack_snapshots,
            StackSnapshotType::Full,
            "Debug must record full stack snapshots"
        );
        assert!(cfg.record_returndata_snapshots, "Debug must record returndata");
        assert!(cfg.record_immediate_bytes, "Debug must record immediate bytes");
        assert!(cfg.record_opcodes_filter.is_none(), "Debug must record all opcodes (no filter)");
        assert!(cfg.record_state_diff, "Debug should record storage accesses for the debugger");
    }

    #[test]
    fn requirements_preserve_internal_decode_with_state_diff() {
        let cfg = TraceRequirements::none()
            .with_decode_internal(InternalTraceMode::Full)
            .with_state_changes(true)
            .into_config()
            .unwrap();

        assert!(cfg.record_steps, "requirements should record opcode steps");
        assert!(cfg.record_memory_snapshots, "Full internal decoding needs memory snapshots");
        assert_eq!(
            cfg.record_stack_snapshots,
            StackSnapshotType::Full,
            "internal decoding needs stack snapshots"
        );
        assert!(cfg.record_state_diff, "state changes should be recorded");
        assert!(cfg.record_opcodes_filter.is_none(), "state diff needs unfiltered opcodes");
    }

    #[test]
    fn requirements_all_steps_avoid_debug_snapshots() {
        let cfg =
            TraceRequirements::none().with_all_steps(true).with_verbosity(5).into_config().unwrap();

        assert!(cfg.record_steps, "all steps must record opcode steps");
        assert!(cfg.record_opcodes_filter.is_none(), "all steps must record every opcode step");
        assert!(!cfg.record_memory_snapshots, "all steps should not record memory snapshots");
        assert_eq!(
            cfg.record_stack_snapshots,
            StackSnapshotType::None,
            "all steps should not record stack snapshots"
        );
        assert!(!cfg.record_returndata_snapshots, "all steps should not record returndata");
        assert!(!cfg.record_immediate_bytes, "all steps should not record immediate bytes");
        assert!(!cfg.record_state_diff, "all steps should not record state diffs");
    }
}
