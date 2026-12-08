//! [soldb](https://github.com/walnuthq/soldb) frontend.
//!
//! Converts a recorded call trace into a soldb transaction trace and the local artifacts' source
//! maps into soldb debug info, then runs a soldb session over them or writes them as a bundle that
//! soldb's own tools read.

use alloy_primitives::{Address, B256, Bytes, hex, keccak256, map::HashSet};
use evm2::interpreter::{InstrStop, opcode::OpCode};
use eyre::{OptionExt, Result};
use foundry_common::{
    ContractsByArtifact, Shell,
    fs::{self, write_json_file},
};
use foundry_compilers::{
    ArtifactId,
    artifacts::sourcemap::{Jump, SourceElement, SourceMap},
    multi::MultiCompilerLanguage,
};
use foundry_evm_core::{Breakpoints, ic::PcIcMap};
use foundry_evm_traces::{
    CallTrace, CallTraceArena, CallTraceNode, CallTraceStep, TraceMemberOrder,
    debug::{
        ArtifactData, ContractSources, DebugRecording, RecordedFrame, SourceData, StepConverter,
        quantity, step_record,
    },
};
use foundry_tui::{TuiMode, restore_terminal_on_panic, tui_mode};
use serde_json::{Map, Value, json};
use soldb_core::{
    ContractCreation, EvmWord, ExecutionCall, StepRecord, StepTable, TraceArtifacts,
    TraceCapabilities, TransactionTrace,
};
use soldb_debugger::{CodeGenerator, ContractDebugInfo, SourceCache, StorageLayout};
use soldb_ethdebug::{EthdebugInfo, Instruction, SourceLocation, SourceMapContext, SourceMapJump};
use soldb_repl::{BreakpointTarget, DebuggerCommand, DebuggerState, Output, Renderer, Session};
use soldb_tui::Exit;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, btree_map},
    io::{self, IsTerminal, Write},
    ops::Range,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

/// The frames that run a breakpoint location, as the steps they span and their depth.
type BreakpointFrames = Vec<(Range<usize>, u64)>;

/// The frames that run each breakpoint's code address and program counter.
type BreakpointSteps = BTreeMap<(Address, usize), BreakpointFrames>;

/// A soldb session over the recorded call traces.
#[derive(Debug)]
pub(crate) struct SoldbDebugger {
    trace: TransactionTrace,
    contracts: Vec<ContractDebugInfo>,
    /// The program counter of each `vm.breakpoint` location and the frames that run it.
    breakpoints: Vec<(u64, BreakpointFrames)>,
}

impl SoldbDebugger {
    /// Converts `arenas`, whose node contracts are identified by `contract_identities`.
    ///
    /// The steps are the ones `recordings` hold, one per arena, or the arenas' own steps when
    /// `recordings` is empty.
    pub(crate) fn new(
        mut arenas: Vec<CallTraceArena>,
        recordings: Vec<DebugRecording>,
        contract_identities: &[Vec<Option<ContractIdentity<'_>>>],
        sources: &ContractSources,
        known_contracts: &ContractsByArtifact,
        breakpoints: &Breakpoints,
    ) -> Result<Self> {
        let mut source_cache = SourceCache::default();
        let contracts = executed_programs(&arenas, contract_identities, sources, known_contracts)
            .iter()
            .filter_map(|program| contract_debug_info(program, &mut source_cache))
            .collect();
        let (trace, breakpoints) = transaction_trace(&mut arenas, recordings, breakpoints)?;
        let breakpoints = breakpoints
            .into_iter()
            .filter(|(_, frames)| !frames.is_empty())
            .map(|((_, pc), frames)| (pc as u64, frames))
            .collect();
        Ok(Self { trace, contracts, breakpoints })
    }

    /// Runs the session.
    ///
    /// If the full-screen view can run, it opens first. Then commands are read from stdin, one per
    /// line, until `quit` or the end of the input, with a prompt if stdin is a terminal.
    pub(crate) fn try_run(self) -> Result<()> {
        let mut state = DebuggerState::new();
        state.load_trace_with_debug_info(self.trace, self.contracts)?;
        // soldb breakpoints match a program counter in any contract, so each one is limited to
        // the own steps of the frames that run the `vm.breakpoint` location: the steps they span
        // at their depth, which leaves out their subcalls.
        for (pc, frames) in self.breakpoints {
            let condition = frames
                .iter()
                .map(|(steps, depth)| {
                    format!("step >= {} && step < {} && depth == {depth}", steps.start, steps.end)
                })
                .collect::<Vec<_>>()
                .join(" || ");
            state.set_conditional_breakpoint_target(&BreakpointTarget::Pc(pc), Some(&condition));
        }
        let mut session = Session::new(state);
        let renderer = Renderer::new(Shell::get().out_supports_color());
        // The prompt goes to stderr, so it shows even when stdout is piped.
        let prompt = io::stdin().is_terminal();

        emit(&renderer, vec![session.loaded()])?;
        emit(&renderer, session.initial_stop())?;
        if tui_mode().is_interactive() && open_tui(&mut session)? == Flow::Quit {
            return Ok(());
        }
        if prompt {
            sh_eprintln!("Type `help` for the command list, `tui` for the full-screen view.")?;
        }

        let mut line = String::new();
        loop {
            if prompt {
                sh_eprint!("soldb> ")?;
                io::stderr().flush()?;
            }
            line.clear();
            if io::stdin().read_line(&mut line)? == 0 {
                break;
            }
            match emit(&renderer, session.execute(DebuggerCommand::parse(&line)))? {
                Flow::Continue => {}
                Flow::Tui if open_tui(&mut session)? == Flow::Continue => {}
                Flow::Tui | Flow::Quit => break,
            }
        }
        Ok(())
    }
}

/// What the session asks the frontend to do after a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Flow {
    Continue,
    Tui,
    Quit,
}

/// Prints the session's answers.
fn emit(renderer: &Renderer, outputs: Vec<Output>) -> Result<Flow> {
    let mut flow = Flow::Continue;
    for output in outputs {
        match output {
            Output::Tui => flow = Flow::Tui,
            Output::Quit => flow = Flow::Quit,
            _ => {}
        }
        sh_print!("{}", renderer.render(&output))?;
    }
    Ok(flow)
}

/// Opens the full-screen view until the user leaves it.
fn open_tui(session: &mut Session) -> Result<Flow> {
    if let TuiMode::Fallback(reason) = tui_mode() {
        sh_warn!("cannot open the full-screen view: {}", reason.as_str())?;
        return Ok(Flow::Continue);
    }
    match restore_terminal_on_panic(|| soldb_tui::run(session)) {
        Ok(Exit::Repl) => Ok(Flow::Continue),
        Ok(Exit::Quit) => Ok(Flow::Quit),
        Err(error) if error.kind() == io::ErrorKind::Unsupported => {
            sh_warn!("cannot open the full-screen view: {error}")?;
            Ok(Flow::Continue)
        }
        Err(error) => Err(error.into()),
    }
}

/// Converts `arenas` into a soldb trace: their steps in execution order, with each call and
/// creation recorded at the steps it spans.
///
/// The steps are the ones `recordings` hold, one per arena, or the arenas' own steps when
/// `recordings` is empty. Also returns the steps that run each `breakpoints` location. The steps
/// move out of `arenas`, so each one is dropped once converted.
fn transaction_trace(
    arenas: &mut [CallTraceArena],
    recordings: Vec<DebugRecording>,
    breakpoints: &Breakpoints,
) -> Result<(TransactionTrace, BreakpointSteps)> {
    let nodes = arenas.iter().flat_map(|arena| arena.nodes());
    let (steps, frames) =
        nodes.fold((0, 0), |(steps, frames), node| (steps + node.trace.steps.len(), frames + 1));
    let mut builder = TraceBuilder {
        calls: Vec::with_capacity(frames),
        creations: Vec::with_capacity(frames),
        breakpoints: breakpoints.values().map(|location| (*location, Vec::new())).collect(),
        ..Default::default()
    };
    if recordings.is_empty() {
        builder.steps = StepTable::with_capacity(steps);
        for arena in &mut *arenas {
            builder.visit(arena.nodes_mut(), 0, None);
        }
    } else {
        eyre::ensure!(recordings.len() == arenas.len(), "a debug trace has no recorded steps");
        let offsets;
        (builder.steps, offsets) = recorded_steps(&recordings)?;
        for ((arena, recording), offset) in arenas.iter_mut().zip(&recordings).zip(offsets) {
            let nodes = arena.nodes_mut();
            eyre::ensure!(
                recording.frames.len() == nodes.len()
                    && recording
                        .frames
                        .iter()
                        .zip(&*nodes)
                        .all(|(frame, node)| frame.depth == usize::from(node.trace.depth)),
                "the recorded steps do not match the call trace"
            );
            builder.visit_recorded(nodes, 0, None, &recording.frames, offset);
        }
    }
    let TraceBuilder { steps, calls, creations, breakpoints, .. } = builder;

    // The arenas run in order, such as the deployment, the setup, and the test, so the last one
    // is the call being debugged.
    let root = &arenas.last().ok_or_eyre("debug arena is empty")?.nodes()[0].trace;
    let create = root.kind.is_any_create();
    let trace = TransactionTrace {
        tx_hash: None,
        from_addr: hex::encode_prefixed(root.caller),
        to_addr: (!create).then(|| hex::encode_prefixed(root.address)),
        value: quantity(root.value),
        input_data: hex::encode_prefixed(&root.data),
        gas_used: arenas
            .iter()
            .fold(0u64, |gas, arena| gas.saturating_add(arena.nodes()[0].trace.gas_used)),
        output: hex::encode_prefixed(&root.output),
        success: arenas.iter().all(|arena| arena.nodes()[0].trace.success),
        error: arenas.iter().find_map(|arena| status_error(arena.nodes()[0].trace.status)),
        debug_trace_available: true,
        contract_address: create.then(|| hex::encode_prefixed(root.address)),
        backend: Some("foundry".to_string()),
        capabilities: TraceCapabilities {
            opcode_steps: true,
            stack: true,
            memory: true,
            storage: true,
            storage_diff: true,
            call_trace: true,
            contract_creation: true,
            transient_storage: true,
            return_data: true,
            ..Default::default()
        },
        artifacts: TraceArtifacts { calls, creations, ..Default::default() },
        steps,
    };
    Ok((trace, breakpoints))
}

/// Collects the soldb steps, calls, and creations of a trace in execution order.
#[derive(Default)]
struct TraceBuilder {
    steps: StepTable,
    calls: Vec<ExecutionCall>,
    creations: Vec<ContractCreation>,
    /// Converts the return data and storage of the steps.
    converter: StepConverter,
    /// The frames that run each `vm.breakpoint` location, as code address and program counter.
    breakpoints: BreakpointSteps,
}

impl TraceBuilder {
    /// Records node `idx` and its subcalls. `parent` is the id of the enclosing call.
    fn visit(&mut self, nodes: &mut [CallTraceNode], idx: usize, parent: Option<usize>) {
        let node = &mut nodes[idx];
        let ordering = std::mem::take(&mut node.ordering);
        let children = std::mem::take(&mut node.children);
        let mut steps = std::mem::take(&mut node.trace.steps);
        let runs_steps = !steps.is_empty();
        let trace = &node.trace;
        let address = trace.address;
        let depth = trace.depth as u64 + 1;
        let entry_step = self.steps.len();
        let (creation, call) = self.open_frame(trace, parent, entry_step);

        // The ordering lists the steps in recording order.
        let mut next_step = 0;
        let mut hits = Vec::new();
        for order in ordering {
            match order {
                TraceMemberOrder::Step(_) => {
                    if next_step < steps.len() {
                        let (done, rest) = steps.split_at_mut(next_step + 1);
                        let step = &mut done[next_step];
                        let pc = step.pc as usize;
                        if self.breakpoints.contains_key(&(address, pc)) && !hits.contains(&pc) {
                            hits.push(pc);
                        }
                        self.push_step(step, rest.first(), depth);
                        // Free the converted snapshots now, not when the frame ends.
                        step.stack = None;
                        step.memory = None;
                        next_step += 1;
                    }
                }
                TraceMemberOrder::Call(child) => {
                    self.visit(nodes, children[child], call.or(parent));
                }
                TraceMemberOrder::Log(_) => {}
            }
        }

        self.close_frame(creation, call, self.steps.len(), runs_steps);
        self.record_hits(address, hits, entry_step..self.steps.len(), depth);
    }

    /// Records node `idx` and its subcalls, whose steps `frames` locate in the step table from
    /// `offset`. `parent` is the id of the enclosing call.
    fn visit_recorded(
        &mut self,
        nodes: &mut [CallTraceNode],
        idx: usize,
        parent: Option<usize>,
        frames: &[RecordedFrame],
        offset: usize,
    ) {
        let node = &mut nodes[idx];
        let ordering = std::mem::take(&mut node.ordering);
        let children = std::mem::take(&mut node.children);
        let address = node.trace.address;
        let frame = frames[idx];
        let (creation, call) = self.open_frame(&node.trace, parent, offset + frame.entry_step);

        // The frame's own steps are the ones between its subcalls.
        let mut next_step = offset + frame.entry_step;
        let mut runs_steps = false;
        let mut hits = Vec::new();
        for order in ordering {
            if let TraceMemberOrder::Call(child) = order {
                let child = children[child];
                let own = next_step..offset + frames[child].entry_step;
                runs_steps |= !own.is_empty();
                self.find_hits(address, own, &mut hits);
                self.visit_recorded(nodes, child, call.or(parent), frames, offset);
                next_step = offset + frames[child].exit_step;
            }
        }
        let own = next_step..offset + frame.exit_step;
        runs_steps |= !own.is_empty();
        self.find_hits(address, own, &mut hits);

        let steps = offset + frame.entry_step..offset + frame.exit_step;
        self.close_frame(creation, call, steps.end, runs_steps);
        self.record_hits(address, hits, steps, frame.depth as u64 + 1);
    }

    /// Adds the program counters of the `steps` that run a breakpoint location of `address` to
    /// `hits`.
    fn find_hits(&self, address: Address, steps: Range<usize>, hits: &mut Vec<usize>) {
        if self.breakpoints.range((address, 0)..=(address, usize::MAX)).next().is_none() {
            return;
        }
        for index in steps {
            let pc = self.steps.step(index).pc() as usize;
            if self.breakpoints.contains_key(&(address, pc)) && !hits.contains(&pc) {
                hits.push(pc);
            }
        }
    }

    /// Records that the frame of `address` that spans `steps` at `depth` runs the breakpoint
    /// locations at the program counters `hits`.
    fn record_hits(&mut self, address: Address, hits: Vec<usize>, steps: Range<usize>, depth: u64) {
        for pc in hits {
            if let Some(frames) = self.breakpoints.get_mut(&(address, pc)) {
                frames.push((steps.clone(), depth));
            }
        }
    }

    /// Records the call or creation `trace` that starts at `entry_step`, and returns its
    /// creation or call id.
    fn open_frame(
        &mut self,
        trace: &CallTrace,
        parent: Option<usize>,
        entry_step: usize,
    ) -> (Option<usize>, Option<usize>) {
        let depth = trace.depth as u64 + 1;
        let entry_step = Some(entry_step);
        let error = status_error(trace.status);
        // The code the frame runs, as `executed_programs` hashes it, so each frame maps through
        // its own program when several run at one address.
        let code_hash = trace.bytecode.as_ref().map(|code| keccak256(code).to_string());
        let creation = trace.kind.is_any_create().then_some(self.creations.len());
        let mut call = None;
        if creation.is_some() {
            self.creations.push(ContractCreation {
                id: self.creations.len(),
                parent_id: parent,
                depth,
                entry_step,
                exit_step: None,
                create_type: trace.kind.to_string(),
                caller: hex::encode_prefixed(trace.caller),
                address: Some(hex::encode_prefixed(trace.address)),
                value: quantity(trace.value),
                init_code: hex::encode_prefixed(&trace.data),
                gas_limit: trace.gas_limit,
                gas_used: Some(trace.gas_used),
                output: Some(hex::encode_prefixed(&trace.output)),
                success: Some(trace.success),
                error,
                code_hash,
            });
        } else {
            // A delegated call runs `address`'s code against the storage of `caller`.
            let to = if trace.kind.is_delegate() { trace.caller } else { trace.address };
            call = Some(self.calls.len());
            self.calls.push(ExecutionCall {
                id: self.calls.len(),
                parent_id: parent,
                depth,
                entry_step,
                exit_step: None,
                call_type: trace.kind.to_string(),
                from: hex::encode_prefixed(trace.caller),
                to: hex::encode_prefixed(to),
                bytecode_address: hex::encode_prefixed(trace.address),
                value: quantity(trace.value),
                input: hex::encode_prefixed(&trace.data),
                gas_limit: trace.gas_limit,
                gas_used: Some(trace.gas_used),
                output: Some(hex::encode_prefixed(&trace.output)),
                success: Some(trace.success),
                error,
                code_hash,
            });
        }
        (creation, call)
    }

    /// Records that the creation or call that `open_frame` returned ends before `exit_step`, and
    /// whether it `runs_steps` of its own.
    ///
    /// SolDB finds the frame that runs a step by the step it was entered at. A frame that runs no
    /// step of its own but whose subcalls do, such as `vm.deployCode` around the creation it
    /// makes, would share its entry step with its first subcall and take the subcall's steps, so
    /// it records no entry step.
    fn close_frame(
        &mut self,
        creation: Option<usize>,
        call: Option<usize>,
        exit_step: usize,
        runs_steps: bool,
    ) {
        let (entry, exit) = if let Some(id) = creation {
            let creation = &mut self.creations[id];
            (&mut creation.entry_step, &mut creation.exit_step)
        } else if let Some(id) = call {
            let call = &mut self.calls[id];
            (&mut call.entry_step, &mut call.exit_step)
        } else {
            return;
        };
        if !runs_steps && entry.is_some_and(|entry| entry < exit_step) {
            *entry = None;
        }
        *exit = Some(exit_step);
    }

    /// Records `step`. `next` is the following step of the same frame, if any.
    fn push_step(&mut self, step: &CallTraceStep, next: Option<&CallTraceStep>, depth: u64) {
        let stack = step.stack.as_deref().unwrap_or_default();
        // The tracer shares one buffer between steps that leave memory unchanged, so this only
        // bumps a reference count.
        let memory = step.memory.as_ref().map(|memory| memory.as_bytes().0.clone());
        // The full stack snapshots do not record pushes, but an `SLOAD` or `TLOAD` leaves its
        // value on top of the next step's stack.
        let loaded = next.and_then(|next| next.stack.as_deref()?.last().copied());
        let had_value = step
            .storage_change
            .as_ref()
            .filter(|_| step.op == OpCode::SSTORE)
            .and_then(|change| change.had_value);
        let storage = self.converter.storage(step.op.get(), stack, loaded, had_value);
        // The converter spells out the buffer of the first step and of every change, including
        // to an empty one; `None` keeps the previous step's.
        let return_data = self.converter.return_data(step.returndata());
        self.steps.append(
            StepRecord {
                pc: step.pc as u64,
                op: step.op.get(),
                gas: step.gas_remaining,
                gas_cost: step.gas_cost,
                depth,
                error: status_error(step.status),
                memory,
                storage: Some(storage.storage),
                storage_diff: storage.storage_diff,
                transient_storage: storage.transient_storage,
                return_data,
            },
            stack.iter().map(|word| EvmWord(word.to_be_bytes())),
        );
    }
}

/// The step table that holds the steps of `recordings`, and where each recording's steps start in
/// it.
///
/// The recorders of one session append to one table in execution order, so it is taken as it is
/// when the recordings cover it in order. Otherwise their steps are copied into a new table.
fn recorded_steps(recordings: &[DebugRecording]) -> Result<(StepTable, Vec<usize>)> {
    let first = &recordings[0].sink;
    let mut offsets = Vec::with_capacity(recordings.len());
    let mut next = 0;
    for recording in recordings {
        if !recording.sink.same(first)
            || (!recording.steps.is_empty() && recording.steps.start != next)
        {
            offsets.clear();
            break;
        }
        offsets.push(next);
        next = recording.steps.end.max(next);
    }
    let mut shared = first.lock();
    let len = shared.as_ref().ok_or_eyre("the recorded steps are in use")?.len();
    if offsets.len() == recordings.len() && next == len {
        return Ok((shared.take().unwrap_or_default(), offsets));
    }
    drop(shared);

    offsets.clear();
    let mut table = StepTable::with_capacity(recordings.iter().map(|r| r.steps.len()).sum());
    for recording in recordings {
        offsets.push(table.len());
        let source = recording.sink.lock();
        let source = source.as_ref().ok_or_eyre("the recorded steps are in use")?;
        for index in recording.steps.clone() {
            let step = source.step(index);
            table.append(step_record(&step), step.stack().iter());
        }
    }
    Ok((table, offsets))
}

/// The contract a frame runs.
#[derive(Clone, Debug)]
pub(crate) enum ContractIdentity<'a> {
    /// A local artifact, which tells apart contracts that share a name.
    Local(&'a ArtifactId),
    /// A contract known only by name, such as one from Etherscan.
    External(String),
}

impl ContractIdentity<'_> {
    /// The name of the contract.
    fn name(&self) -> &str {
        match self {
            Self::Local(id) => &id.name,
            Self::External(name) => name,
        }
    }
}

/// A program the trace executes and the local artifact that describes it.
struct ExecutedProgram<'a> {
    address: Address,
    name: &'a str,
    code: &'a Bytes,
    /// The hash of `code`, which tells apart programs run at one address.
    code_hash: B256,
    /// The hash of the deployed code: `code_hash` for deployed code, and for creation code the
    /// hash of the code it returned, so a contract's two programs share a bundle entry.
    deployed_hash: B256,
    /// Whether the program is creation code.
    init: bool,
    artifact: &'a ArtifactData,
    /// Solc indexes source maps by instruction counter, but Vyper indexes by program counter.
    solc: bool,
    source_map: Option<&'a SourceMap>,
    pc_ic_map: Option<&'a PcIcMap>,
    /// The compiler's ETHDebug program, when the build has one with usable instructions.
    ethdebug: Option<&'a Value>,
    /// The sources of the build that compiled the program, by source id.
    build_sources: &'a HashMap<u32, Arc<SourceData>>,
    /// The contract's storage layout, as solc writes it.
    storage_layout: Option<Value>,
}

/// The programs `arenas` run that local artifacts describe, once per address and environment.
///
/// Frames that run one code at one address map to one program. If they run different artifacts,
/// e.g. contracts sharing a runtime created at one address around a state revert, none is used.
fn executed_programs<'a>(
    arenas: &'a [CallTraceArena],
    contract_identities: &'a [Vec<Option<ContractIdentity<'a>>>],
    sources: &'a ContractSources,
    known_contracts: &ContractsByArtifact,
) -> Vec<ExecutedProgram<'a>> {
    let mut programs = Vec::<Option<ExecutedProgram<'a>>>::new();
    let mut indices = HashMap::<(Address, bool, B256), usize>::new();
    for (node, identity) in arenas
        .iter()
        .zip(contract_identities)
        .flat_map(|(arena, identities)| arena.nodes().iter().zip(identities))
    {
        let trace = &node.trace;
        let init = trace.kind.is_any_create();
        if let Some(identity) = identity
            && let name = identity.name()
            && let Some(code) = &trace.bytecode
            && let code_hash = keccak256(code)
            && let Some(sources_for_name) = sources.get_sources(name)
            && let Some((artifact, source)) = select_artifact(identity, sources_for_name, init)
            && let Some(build_sources) = sources.sources_by_id.get(&artifact.build_id)
        {
            let key = (trace.address, init, code_hash);
            if let Some(&index) = indices.get(&key) {
                let program = &mut programs[index];
                if program.as_ref().is_some_and(|program| !std::ptr::eq(program.artifact, artifact))
                {
                    *program = None;
                }
                continue;
            }
            let (source_map, pc_ic_map, ethdebug) = if init {
                (
                    artifact.source_map.as_ref(),
                    artifact.pc_ic_map.as_ref(),
                    artifact.ethdebug.as_ref(),
                )
            } else {
                (
                    artifact.source_map_runtime.as_ref(),
                    artifact.pc_ic_map_runtime.as_ref(),
                    artifact.ethdebug_runtime.as_ref(),
                )
            };
            let storage_layout = match identity {
                ContractIdentity::Local(id) => known_contracts
                    .get(*id)
                    .and_then(|contract| contract.storage_layout.as_deref())
                    .and_then(|layout| serde_json::to_value(layout).ok()),
                ContractIdentity::External(_) => None,
            };
            indices.insert(key, programs.len());
            let mut program = ExecutedProgram {
                address: trace.address,
                name,
                code,
                code_hash,
                deployed_hash: if init { keccak256(&trace.output) } else { code_hash },
                init,
                artifact,
                solc: matches!(source.language, MultiCompilerLanguage::Solc(_)),
                source_map,
                pc_ic_map,
                ethdebug,
                build_sources,
                storage_layout,
            };
            // Without usable ETHDebug instructions, soldb reads the source map instead.
            if program.ethdebug.is_some_and(|ethdebug| ethdebug_info(&program, ethdebug).is_none())
            {
                program.ethdebug = None;
            }
            programs.push(Some(program));
        }
    }
    programs.into_iter().flatten().collect()
}

/// Selects the artifact of `identity` among the `candidates` of its name, which must have a source
/// map or an ETHDebug program for the runtime or, if `init`, the creation code.
fn select_artifact<'a>(
    identity: &ContractIdentity<'_>,
    candidates: impl Iterator<Item = (&'a ArtifactData, &'a SourceData)>,
    init: bool,
) -> Option<(&'a ArtifactData, &'a SourceData)> {
    let mut candidates = candidates.filter(|(artifact, _)| {
        if init {
            artifact.source_map.is_some() || artifact.ethdebug.is_some()
        } else {
            artifact.source_map_runtime.is_some() || artifact.ethdebug_runtime.is_some()
        }
    });
    let ContractIdentity::Local(id) = identity else { return candidates.next() };
    // Known contracts keep the compiler's source path or strip the project root from it.
    let path = id.source.as_path();
    candidates.find(|(artifact, source)| {
        artifact.build_id == id.build_id && (artifact.source == path || source.path == path)
    })
}

/// The soldb debug info of `program`, from its ETHDebug program when the build has one and from its
/// source map otherwise.
fn contract_debug_info(
    program: &ExecutedProgram<'_>,
    source_cache: &mut SourceCache,
) -> Option<ContractDebugInfo> {
    let (info, code_generator) = match program.ethdebug {
        // ETHDebug comes from the IR pipeline, whose stack layout soldb does not infer.
        Some(ethdebug) => (ethdebug_info(program, ethdebug)?, Some(CodeGenerator::ViaIr)),
        None => {
            // The code generator decides whether soldb can infer local variables from the stack.
            let code_generator =
                program.artifact.via_ir.filter(|_| program.solc).map(|via_ir| {
                    if via_ir { CodeGenerator::ViaIr } else { CodeGenerator::Legacy }
                });
            (source_map_info(program)?, code_generator)
        }
    };
    let source_contents = info
        .sources
        .keys()
        .filter_map(|id| {
            let source = program.build_sources.get(&u32::try_from(*id).ok()?)?;
            Some((*id, source.source.to_string()))
        })
        .collect();
    let storage_layout =
        program.storage_layout.as_ref().and_then(|layout| StorageLayout::parse(layout).ok());
    Some(
        ContractDebugInfo::with_source_cache(
            Some(&hex::encode_prefixed(program.address)),
            program.name,
            info,
            source_contents,
            source_cache,
        )
        .with_code_generator(code_generator)
        .with_code_hash(Some(&program.code_hash.to_string()))
        .with_storage_layout(storage_layout),
    )
}

/// Reads the compiler's ETHDebug `program`. Its source ids are the build's.
fn ethdebug_info(program: &ExecutedProgram<'_>, ethdebug: &Value) -> Option<EthdebugInfo> {
    let mut info = EthdebugInfo::from_artifacts(
        program.name,
        if program.init { "create" } else { "call" },
        &compilation(program.build_sources),
        ethdebug,
    )
    .ok()?;
    let used_sources = info
        .instructions
        .iter()
        .filter_map(|instruction| instruction.source_location())
        .map(|location| location.source_id)
        .collect::<BTreeSet<_>>();
    info.sources.retain(|id, _| used_sources.contains(id));
    (!info.instructions.is_empty()).then_some(info)
}

/// Adapts the source map of `program` to its instructions, in the ETHDebug shape soldb reads.
fn source_map_info(program: &ExecutedProgram<'_>) -> Option<EthdebugInfo> {
    let source_map = program.source_map?;
    let mut instructions = Vec::new();
    let mut used_sources = BTreeSet::new();
    let mut pc = 0;
    while let Some(&byte) = program.code.get(pc) {
        let op = OpCode::new(byte);
        let index = if program.solc {
            program.pc_ic_map.and_then(|map| map.get(pc as u32))
        } else {
            Some(pc as u32)
        };
        if let Some(element) = index.and_then(|index| source_map.get(index as usize)) {
            let context = instruction_context(element, program.build_sources, &mut used_sources);
            instructions.extend(Instruction::from_bytecode(program.code, pc, context));
        }
        pc += 1 + op.map_or(0, |op| op.info().immediate_size() as usize);
    }
    if instructions.is_empty() {
        return None;
    }

    Some(EthdebugInfo {
        compilation: Value::Null,
        contract_name: program.name.to_string(),
        environment: if program.init { "create" } else { "call" }.to_string(),
        instructions,
        sources: used_sources
            .into_iter()
            .filter_map(|id| {
                let source = program.build_sources.get(&id)?;
                Some((u64::from(id), source.path.to_string_lossy().into_owned()))
            })
            .collect(),
        variable_locations: BTreeMap::new(),
    })
}

/// The ETHDebug `compilation` record of a build: its sources by id and path.
fn compilation(build_sources: &HashMap<u32, Arc<SourceData>>) -> Value {
    let sources = build_sources
        .iter()
        .map(|(id, source)| json!({ "id": id, "path": source.path.to_string_lossy() }))
        .collect::<Vec<_>>();
    json!({ "compilation": { "sources": sources } })
}

/// Checks that a SolDB bundle can be written to `dir`, before the run that records it.
pub fn ensure_dump_dir(dir: &Path) -> Result<()> {
    // Before 1.9, `--dump` wrote a single file, which a later run would otherwise fail on only
    // after recording the trace.
    if dir.exists() && !dir.is_dir() {
        eyre::bail!(
            "--dump now takes a directory, but {} is not one; remove it or pass a directory path",
            dir.display()
        );
    }
    // The bundle copies the compiler's sources under their project paths, and they can differ
    // from the files on disk, so a directory with files, such as the project root, could have its
    // files replaced.
    if std::fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_some()) {
        eyre::bail!(
            "cannot write the SolDB bundle to {}: the directory is not empty",
            dir.display()
        );
    }
    Ok(())
}

/// Writes a bundle that soldb's own tools read, for example
/// `soldb profile --trace-file <dir>/trace.json --contracts <dir>/contracts.json`.
///
/// The bundle holds the transaction trace, a contracts mapping, and one directory per contract
/// address with the legacy source maps and bytecode `solc --combined-json` writes, plus the
/// ETHDebug programs when the build has them, which soldb prefers. The sources are under their
/// project paths, where soldb looks for them.
pub(crate) fn write_bundle(
    dir: &Path,
    mut arenas: Vec<CallTraceArena>,
    recordings: Vec<DebugRecording>,
    contract_identities: &[Vec<Option<ContractIdentity<'_>>>],
    sources: &ContractSources,
    known_contracts: &ContractsByArtifact,
) -> Result<()> {
    ensure_dump_dir(dir)?;
    // The creation and the runtime of each deployed code, with the artifact each came from. A
    // creation or runtime that two artifacts claim has no reliable source map.
    let mut programs = BTreeMap::<(Address, B256, bool), (&ArtifactData, CombinedJson)>::new();
    let mut written_sources = HashSet::<PathBuf>::default();
    let mut conflicting = HashSet::<(Address, B256, bool)>::default();
    for program in executed_programs(&arenas, contract_identities, sources, known_contracts) {
        // soldb reads legacy source maps by instruction counter, which Vyper's are not.
        if !program.solc {
            continue;
        }
        let key = (program.address, program.deployed_hash, program.init);
        let (artifact, contract) = programs.entry(key).or_insert_with(|| {
            let path = |id: &u32| {
                program.build_sources.get(id).map(|source| source.path.to_string_lossy())
            };
            let max_id = program.build_sources.keys().max().copied().unwrap_or_default();
            let contract = CombinedJson {
                name: program.name.to_string(),
                key: format!(
                    "{}:{}",
                    path(&program.artifact.file_id).unwrap_or_default(),
                    program.name
                ),
                // Ids without a build source stay unreadable placeholders.
                source_list: (0..=max_id)
                    .map(|id| path(&id).map_or_else(|| format!("<missing-{id}>"), Into::into))
                    .collect(),
                fields: Map::new(),
                ethdebug: Vec::new(),
                compilation: compilation(program.build_sources),
            };
            (program.artifact, contract)
        });
        if !std::ptr::eq(*artifact, program.artifact) {
            conflicting.insert(key);
        }
        let (source_map_key, bytecode_key, program_suffix) = if program.init {
            ("srcmap", "bin", "_ethdebug.json")
        } else {
            ("srcmap-runtime", "bin-runtime", "_ethdebug-runtime.json")
        };
        if let Some(source_map) = program.source_map {
            let source_map = source_map
                .iter()
                .map(|element| {
                    format!(
                        "{}:{}:{}:{}:{}",
                        element.offset(),
                        element.length(),
                        element.index_i32(),
                        element.jump().to_str(),
                        element.modifier_depth()
                    )
                })
                .collect::<Vec<_>>()
                .join(";");
            contract.fields.insert(source_map_key.to_string(), source_map.into());
        }
        contract.fields.insert(bytecode_key.to_string(), hex::encode(program.code).into());
        if let Some(ethdebug) = program.ethdebug {
            contract.ethdebug.push((format!("{}{program_suffix}", program.name), ethdebug.clone()));
        }
        if let Some(layout) = &program.storage_layout {
            contract.fields.insert("storage-layout".to_string(), layout.clone());
        }

        for source in program.build_sources.values() {
            // Only project-relative paths are copied, so nothing is written outside `dir`.
            let relative = source.path.is_relative()
                && source
                    .path
                    .components()
                    .all(|component| matches!(component, Component::Normal(_)));
            if relative && written_sources.insert(source.path.clone()) {
                let path = dir.join(&source.path);
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(path, source.source.as_bytes())?;
            }
        }
    }

    programs.retain(|key, _| !conflicting.contains(key));
    // One entry per deployed code, so code replaced at an address keeps its own source maps. The
    // entry holds one artifact. A constructor can return the runtime code of another artifact; the
    // entry then keeps the runtime, the code at the address, and drops the creation. The runtime
    // sorts first, since `false < true`.
    let mut contracts = BTreeMap::<(Address, B256), (&ArtifactData, CombinedJson)>::new();
    for ((address, code_hash, _), (artifact, contract)) in programs {
        match contracts.entry((address, code_hash)) {
            btree_map::Entry::Vacant(entry) => {
                entry.insert((artifact, contract));
            }
            btree_map::Entry::Occupied(mut entry) => {
                let (runtime_artifact, runtime) = entry.get_mut();
                if std::ptr::eq(*runtime_artifact, artifact) {
                    runtime.fields.extend(contract.fields);
                    runtime.ethdebug.extend(contract.ethdebug);
                }
            }
        }
    }
    let mut programs_at = HashMap::<Address, usize>::new();
    for (address, _) in contracts.keys() {
        *programs_at.entry(*address).or_default() += 1;
    }
    let mut mapping = Vec::new();
    for ((address, code_hash), (_, contract)) in contracts {
        let debug_dir = if programs_at[&address] > 1 {
            format!("{}-{}", hex::encode_prefixed(address), hex::encode(&code_hash[..4]))
        } else {
            hex::encode_prefixed(address)
        };
        let contract_dir = dir.join(&debug_dir);
        fs::create_dir_all(&contract_dir)?;
        write_json_file(
            &contract_dir.join("combined.json"),
            &json!({
                "sourceList": contract.source_list,
                "contracts": { contract.key: contract.fields },
            }),
        )?;
        if !contract.ethdebug.is_empty() {
            write_json_file(&contract_dir.join("ethdebug.json"), &contract.compilation)?;
            for (file_name, program) in contract.ethdebug {
                write_json_file(&contract_dir.join(file_name), &program)?;
            }
        }
        mapping.push(json!({
            "address": hex::encode_prefixed(address),
            "name": contract.name,
            "debug_dir": debug_dir,
            "code_hash": code_hash.to_string(),
        }));
    }
    write_json_file(&dir.join("contracts.json"), &json!({ "contracts": mapping }))?;
    let (trace, _) = transaction_trace(&mut arenas, recordings, &Breakpoints::default())?;
    write_json_file(&dir.join("trace.json"), &trace)?;
    Ok(())
}

/// One contract of a bundle's `combined.json`.
struct CombinedJson {
    name: String,
    /// The contract's key, `<source path>:<name>`.
    key: String,
    source_list: Vec<String>,
    /// The source maps, bytecode, and storage layout, under solc's field names.
    fields: Map<String, Value>,
    /// The ETHDebug programs, by the file names soldb looks for.
    ethdebug: Vec<(String, Value)>,
    /// The ETHDebug `compilation` record the programs' source ids refer to.
    compilation: Value,
}

/// The ETHDebug context of one source map element: its source range, if the build has the
/// source, and the `invoke` or `return` marker of a jump into or out of a function.
fn instruction_context(
    element: &SourceElement,
    build_sources: &HashMap<u32, Arc<SourceData>>,
    used_sources: &mut BTreeSet<u32>,
) -> SourceMapContext {
    // Compiler-generated code points at sources that are not in the build.
    let code = element.index().filter(|index| build_sources.contains_key(index)).map(|index| {
        used_sources.insert(index);
        SourceLocation {
            source_id: u64::from(index),
            offset: u64::from(element.offset()),
            length: u64::from(element.length()),
        }
    });
    SourceMapContext {
        code,
        jump: match element.jump() {
            Jump::In => SourceMapJump::Into,
            Jump::Out => SourceMapJump::Out,
            Jump::Regular => SourceMapJump::Regular,
        },
        modifier_depth: element.modifier_depth().into(),
    }
}

/// The error a failed step or call ended with.
fn status_error(status: Option<InstrStop>) -> Option<String> {
    status.filter(|status| !status.is_success()).map(|status| format!("{status:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::U256;
    use foundry_compilers::artifacts::sourcemap;
    use foundry_evm_traces::{CallKind, CallTraceStepExtra, OpNaming};
    use soldb_ethdebug::SourceMapEnvironment;

    /// A step as debug mode records it: the full stack, without pushes.
    fn step(pc: u32, op: OpCode, stack: &[u64]) -> CallTraceStep {
        CallTraceStep {
            pc,
            op,
            op_naming: OpNaming::Table,
            stack: Some(stack.iter().map(|word| U256::from(*word)).collect()),
            push_stack: None,
            memory: None,
            gas_remaining: 0,
            gas_refund_counter: 0,
            gas_cost: 0,
            state_gas_reservoir: None,
            storage_change: None,
            status: (op == OpCode::STOP).then_some(InstrStop::Stop),
            extra: None,
        }
    }

    #[test]
    fn converts_steps_calls_and_storage_in_execution_order() {
        let (caller, proxy, implementation) =
            (Address::repeat_byte(1), Address::repeat_byte(0xa), Address::repeat_byte(0xb));
        let mut arena = CallTraceArena::default();
        {
            let root = &mut arena.nodes_mut()[0];
            root.trace = CallTrace {
                caller,
                address: proxy,
                kind: CallKind::Call,
                success: true,
                steps: vec![
                    step(0, OpCode::PUSH1, &[]),
                    step(2, OpCode::SLOAD, &[0]),
                    step(3, OpCode::DELEGATECALL, &[0x29]),
                    step(4, OpCode::STOP, &[]),
                ],
                ..Default::default()
            };
            root.children.push(1);
            root.ordering = vec![
                TraceMemberOrder::Step(0),
                TraceMemberOrder::Step(1),
                TraceMemberOrder::Step(2),
                TraceMemberOrder::Call(0),
                TraceMemberOrder::Step(3),
            ];
        }
        // A delegated call records the storage context as its caller.
        arena.nodes_mut().push(CallTraceNode {
            parent: Some(0),
            idx: 1,
            trace: CallTrace {
                caller: proxy,
                address: implementation,
                kind: CallKind::DelegateCall,
                depth: 1,
                success: true,
                steps: vec![step(0, OpCode::SSTORE, &[0x2a, 0]), step(1, OpCode::STOP, &[])],
                ..Default::default()
            },
            ordering: vec![TraceMemberOrder::Step(0), TraceMemberOrder::Step(1)],
            ..Default::default()
        });

        let breakpoints = Breakpoints::from_iter([('a', (proxy, 3)), ('b', (implementation, 9))]);
        let (trace, breakpoints) =
            transaction_trace(&mut [arena], Vec::new(), &breakpoints).unwrap();
        assert_eq!(
            breakpoints,
            BTreeMap::from([((proxy, 3), vec![(0..6, 1)]), ((implementation, 9), Vec::new())])
        );

        let steps = trace
            .steps
            .iter()
            .map(|step| (step.pc(), step.mnemonic().to_string(), step.depth()))
            .collect::<Vec<_>>();
        assert_eq!(
            steps,
            [
                (0, "PUSH1".to_string(), 1),
                (2, "SLOAD".to_string(), 1),
                (3, "DELEGATECALL".to_string(), 1),
                (0, "SSTORE".to_string(), 2),
                (1, "STOP".to_string(), 2),
                (4, "STOP".to_string(), 1),
            ]
        );
        let storage_diff =
            |index: usize| serde_json::to_value(trace.steps.step(index).storage_diff()).unwrap();
        assert_eq!(storage_diff(1), json!({ "0x0": { "before": null, "after": "0x29" } }));
        assert_eq!(storage_diff(3), json!({ "0x0": { "before": null, "after": "0x2a" } }));
        assert_eq!(storage_diff(4), json!({}));

        let calls = trace
            .artifacts
            .calls
            .iter()
            .map(|call| {
                (
                    call.parent_id,
                    call.entry_step,
                    call.exit_step,
                    call.call_type.as_str(),
                    call.to.as_str(),
                    call.bytecode_address.as_str(),
                )
            })
            .collect::<Vec<_>>();
        let (proxy, implementation) =
            (hex::encode_prefixed(proxy), hex::encode_prefixed(implementation));
        assert_eq!(
            calls,
            [
                (None, Some(0), Some(6), "CALL", proxy.as_str(), proxy.as_str()),
                (
                    Some(0),
                    Some(3),
                    Some(5),
                    "DELEGATECALL",
                    proxy.as_str(),
                    implementation.as_str()
                ),
            ]
        );
        assert_eq!(trace.to_addr.as_deref(), Some(proxy.as_str()));
        assert_eq!(trace.from_addr, hex::encode_prefixed(caller));
    }

    /// `PUSH1 0x80; JUMPDEST; STOP` as contract `C` at `0x0c..0c`. The last source map element
    /// points at a generated source.
    fn executed_c() -> (ContractSources, CallTraceArena, Vec<Option<ContractIdentity<'static>>>) {
        const CODE: [u8; 4] = [0x60, 0x80, 0x5b, 0x00];
        let mut sources = ContractSources::default();
        sources.sources_by_id.entry("build".to_string()).or_default().insert(
            0,
            Arc::new(SourceData {
                source: Arc::new("contract C {}".to_string()),
                language: Default::default(),
                path: PathBuf::from("src/C.sol"),
                functions: Default::default(),
                call_sites: Default::default(),
                contract_bases: Vec::new(),
                contract_libraries: Vec::new(),
                source_edits: Vec::new(),
            }),
        );
        sources.artifacts_by_name.insert(
            "C".to_string(),
            vec![ArtifactData {
                source_map: None,
                source_map_runtime: Some(sourcemap::parse("0:8:0:-;9:3:0:i;1:2:1:o").unwrap()),
                pc_ic_map: None,
                pc_ic_map_runtime: Some(PcIcMap::new(&CODE)),
                build_id: "build".to_string(),
                file_id: 0,
                source: PathBuf::from("src/C.sol"),
                via_ir: Some(false),
                functions: Default::default(),
                functions_runtime: Default::default(),
                selectors: Default::default(),
                ethdebug: None,
                ethdebug_runtime: None,
            }],
        );
        let mut arena = CallTraceArena::default();
        let root = &mut arena.nodes_mut()[0].trace;
        root.address = Address::repeat_byte(0xc);
        root.bytecode = Some(Bytes::from_static(&CODE));
        root.steps = vec![step(0, OpCode::PUSH1, &[]), step(2, OpCode::JUMPDEST, &[0x80])];
        arena.nodes_mut()[0].ordering = vec![TraceMemberOrder::Step(0), TraceMemberOrder::Step(1)];
        (sources, arena, vec![Some(ContractIdentity::External("C".to_string()))])
    }

    #[test]
    fn adapts_source_maps_to_ethdebug_instructions() {
        let (sources, arena, names) = executed_c();
        let address = Address::repeat_byte(0xc);

        let arenas = [arena];
        let names = [names];
        let programs = executed_programs(&arenas, &names, &sources, &Default::default());
        let contract = contract_debug_info(&programs[0], &mut SourceCache::default()).unwrap();

        assert_eq!(contract.address, Some(hex::encode_prefixed(address)));
        assert_eq!(contract.code_generator, Some(CodeGenerator::Legacy));
        assert_eq!(contract.info.environment, "call");
        assert_eq!(contract.info.sources, BTreeMap::from([(0, "src/C.sol".to_string())]));
        let instructions = contract
            .info
            .instructions
            .iter()
            .map(|instruction| {
                json!({
                    "offset": instruction.offset,
                    "mnemonic": instruction.mnemonic(),
                    "arguments": instruction.arguments(),
                    "context": serde_json::to_value(instruction).unwrap()["context"],
                })
            })
            .collect::<Vec<_>>();
        assert_eq!(
            Value::Array(instructions),
            json!([
                {
                    "offset": 0,
                    "mnemonic": "PUSH1",
                    "arguments": ["0x80"],
                    "context": {
                        "modifierDepth": 0,
                        "code": { "source": { "id": 0 }, "range": { "offset": 0, "length": 8 } },
                    },
                },
                {
                    "offset": 2,
                    "mnemonic": "JUMPDEST",
                    "arguments": [],
                    "context": {
                        "modifierDepth": 0,
                        "code": { "source": { "id": 0 }, "range": { "offset": 9, "length": 3 } },
                        "invoke": {},
                    },
                },
                {
                    "offset": 3,
                    "mnemonic": "STOP",
                    "arguments": [],
                    "context": { "modifierDepth": 0, "return": {} },
                },
            ])
        );
    }

    #[test]
    fn keeps_all_root_calls_and_breakpoints() {
        let (_, mut deployment, _) = executed_c();
        deployment.nodes_mut()[0].trace.kind = CallKind::Create;
        deployment.nodes_mut()[0].trace.gas_used = 10;
        deployment.nodes_mut()[0].trace.success = true;
        let (_, mut set_up, _) = executed_c();
        set_up.nodes_mut()[0].trace.gas_used = 20;
        set_up.nodes_mut()[0].trace.success = true;
        let (_, mut test, _) = executed_c();
        test.nodes_mut()[0].trace.gas_used = 30;
        test.nodes_mut()[0].trace.status = Some(InstrStop::Revert);
        let breakpoints = Breakpoints::from_iter([('a', (Address::repeat_byte(0xc), 2))]);
        let (trace, hits) =
            transaction_trace(&mut [deployment, set_up, test], Vec::new(), &breakpoints).unwrap();
        soldb_debugger::check_root_calls(&trace).unwrap();
        assert_eq!(trace.gas_used, 60);
        // The header describes the test call, not the deployment.
        assert_eq!(trace.to_addr, Some(hex::encode_prefixed(Address::repeat_byte(0xc))));
        assert_eq!(trace.contract_address, None);
        assert!(!trace.success);
        assert_eq!(trace.error.as_deref(), Some("Revert"));
        assert_eq!(trace.steps.len(), 6);
        assert_eq!(trace.artifacts.creations[0].entry_step, Some(0));
        assert_eq!(trace.artifacts.creations[0].exit_step, Some(2));
        assert_eq!(trace.artifacts.calls[0].entry_step, Some(2));
        assert_eq!(trace.artifacts.calls[1].entry_step, Some(4));
        assert_eq!(trace.artifacts.calls[1].exit_step, Some(6));
        assert!(trace.artifacts.calls.iter().all(|call| call.parent_id.is_none()));
        assert_eq!(hits[&(Address::repeat_byte(0xc), 2)], [(0..2, 1), (2..4, 1), (4..6, 1)]);
        assert!(transaction_trace(&mut [], Vec::new(), &Breakpoints::default()).is_err());
    }

    #[test]
    fn records_transient_storage_and_return_data() {
        let mut builder = TraceBuilder::default();
        let store = step(0, OpCode::TSTORE, &[42, 7]);
        let load = step(1, OpCode::TLOAD, &[7]);
        let mut stop = step(2, OpCode::STOP, &[42]);
        stop.extra = CallTraceStepExtra {
            returndata: Bytes::from_static(&[0xab, 0xcd]),
            ..Default::default()
        }
        .boxed();
        builder.push_step(&store, Some(&load), 1);
        builder.push_step(&load, Some(&stop), 1);
        builder.push_step(&stop, None, 1);
        builder.push_step(&stop, None, 1);
        builder.push_step(&store, None, 1);
        let expected = BTreeMap::from([("0x7".to_string(), "0x2a".to_string())]);
        assert_eq!(*builder.steps.step(0).transient_storage(), expected);
        assert_eq!(*builder.steps.step(1).transient_storage(), expected);
        assert!(builder.steps.step(2).transient_storage().is_empty());
        assert!(builder.steps.step(0).return_data().is_none());
        assert_eq!(builder.steps.step(2).return_data(), Some("abcd"));
        assert!(builder.steps.step(4).return_data().is_none());
        assert_eq!(
            builder.steps.step(2).return_data().unwrap().as_ptr(),
            builder.steps.step(3).return_data().unwrap().as_ptr(),
        );
    }

    #[test]
    fn writes_a_bundle_soldb_loads() {
        let (sources, arena, names) = executed_c();
        let dir = tempfile::tempdir().unwrap();

        write_bundle(dir.path(), vec![arena], Vec::new(), &[names], &sources, &Default::default())
            .unwrap();

        let address = hex::encode_prefixed(Address::repeat_byte(0xc));
        let mapping = soldb_ethdebug::read_json_file(&dir.path().join("contracts.json")).unwrap();
        let code_hash = keccak256([0x60, 0x80, 0x5b, 0x00]).to_string();
        assert_eq!(
            mapping,
            json!({ "contracts": [{
                "address": address,
                "name": "C",
                "debug_dir": address,
                "code_hash": code_hash,
            }] })
        );
        let program = soldb_ethdebug::load_debug_program_with_sources(
            &dir.path().join(&address),
            "C",
            SourceMapEnvironment::Runtime,
            &[],
        )
        .unwrap()
        .unwrap();
        assert!(program.legacy);
        assert!(program.missing_sources.is_empty());
        assert_eq!(program.source_contents, BTreeMap::from([(0, "contract C {}".to_string())]));
        let offsets = program.info.instructions.iter().map(|i| i.offset).collect::<Vec<_>>();
        assert_eq!(offsets, [0, 2, 3]);
        let trace = std::fs::read_to_string(dir.path().join("trace.json")).unwrap();
        let trace = serde_json::from_str::<TransactionTrace>(&trace).unwrap();
        assert_eq!(trace.steps.len(), 2);

        // A second bundle would replace the files of the first, as it would a project's sources.
        let (sources, arena, names) = executed_c();
        let error = write_bundle(
            dir.path(),
            vec![arena],
            Vec::new(),
            &[names],
            &sources,
            &Default::default(),
        )
        .unwrap_err();
        assert!(error.to_string().ends_with("the directory is not empty"));
    }

    #[test]
    fn selects_artifact_by_exact_source_path() {
        // A project at `/work/lib/x` whose `src/Token.sol` also ends `lib/x/src/Token.sol`.
        let artifact = |source: &str| ArtifactData {
            source_map: None,
            source_map_runtime: Some(sourcemap::parse("0:1:0:-").unwrap()),
            pc_ic_map: None,
            pc_ic_map_runtime: None,
            build_id: "build".to_string(),
            file_id: 0,
            source: PathBuf::from(format!("/work/lib/x/{source}")),
            via_ir: Some(false),
            functions: Default::default(),
            functions_runtime: Default::default(),
            selectors: Default::default(),
            ethdebug: None,
            ethdebug_runtime: None,
        };
        let source_data = |path: &str| SourceData {
            source: Arc::new(String::new()),
            language: Default::default(),
            path: PathBuf::from(path),
            functions: Default::default(),
            call_sites: Default::default(),
            contract_bases: Vec::new(),
            contract_libraries: Vec::new(),
            source_edits: Vec::new(),
        };
        let artifacts = [artifact("lib/x/src/Token.sol"), artifact("src/Token.sol")];
        let sources = [source_data("lib/x/src/Token.sol"), source_data("src/Token.sol")];
        let id = |source: &str| ArtifactId {
            path: PathBuf::from("out/Token.sol/Token.json"),
            name: "Token".to_string(),
            source: PathBuf::from(source),
            version: "0.8.30".parse().unwrap(),
            build_id: "build".to_string(),
            profile: "default".to_string(),
        };

        // Known contracts keep the absolute source path, or strip the project root.
        for source in ["/work/lib/x/src/Token.sol", "src/Token.sol"] {
            let id = id(source);
            let (_, selected) = select_artifact(
                &ContractIdentity::Local(&id),
                artifacts.iter().zip(&sources),
                false,
            )
            .unwrap();
            assert_eq!(selected.path, Path::new("src/Token.sol"));
        }
    }

    #[test]
    fn prefers_ethdebug_programs() {
        let (mut sources, arena, names) = executed_c();
        // The program maps only the `JUMPDEST`, which the source map maps differently.
        let program = json!({
            "environment": "call",
            "instructions": [{
                "offset": 2,
                "operation": { "mnemonic": "JUMPDEST" },
                "context": { "code": { "source": { "id": 0 }, "range": { "offset": 0, "length": 13 } } },
            }],
        });
        sources.artifacts_by_name.get_mut("C").unwrap()[0].ethdebug_runtime = Some(program);

        let (arenas, names) = (vec![arena], vec![names]);
        let programs = executed_programs(&arenas, &names, &sources, &Default::default());
        let contract = contract_debug_info(&programs[0], &mut SourceCache::default()).unwrap();
        assert_eq!(contract.code_generator, Some(CodeGenerator::ViaIr));
        let offsets = contract.info.instructions.iter().map(|i| i.offset).collect::<Vec<_>>();
        assert_eq!(offsets, [2]);
        assert_eq!(contract.info.sources, BTreeMap::from([(0, "src/C.sol".to_string())]));

        let dir = tempfile::tempdir().unwrap();
        write_bundle(dir.path(), arenas, Vec::new(), &names, &sources, &Default::default())
            .unwrap();
        let address = hex::encode_prefixed(Address::repeat_byte(0xc));
        let program = soldb_ethdebug::load_debug_program_with_sources(
            &dir.path().join(&address),
            "C",
            SourceMapEnvironment::Runtime,
            &[],
        )
        .unwrap()
        .unwrap();
        assert!(!program.legacy);
        assert!(program.missing_sources.is_empty());
        let offsets = program.info.instructions.iter().map(|i| i.offset).collect::<Vec<_>>();
        assert_eq!(offsets, [2]);

        // A program without instructions falls back to the source map.
        let (mut sources, arena, names) = executed_c();
        sources.artifacts_by_name.get_mut("C").unwrap()[0].ethdebug_runtime =
            Some(json!({ "environment": "call", "instructions": [] }));
        let (arenas, names) = (vec![arena], vec![names]);
        let programs = executed_programs(&arenas, &names, &sources, &Default::default());
        let contract = contract_debug_info(&programs[0], &mut SourceCache::default()).unwrap();
        assert_eq!(contract.code_generator, Some(CodeGenerator::Legacy));
        let offsets = contract.info.instructions.iter().map(|i| i.offset).collect::<Vec<_>>();
        assert_eq!(offsets, [0, 2, 3]);

        let dir = tempfile::tempdir().unwrap();
        write_bundle(dir.path(), arenas, Vec::new(), &names, &sources, &Default::default())
            .unwrap();
        let program = soldb_ethdebug::load_debug_program_with_sources(
            &dir.path().join(&address),
            "C",
            SourceMapEnvironment::Runtime,
            &[],
        )
        .unwrap()
        .unwrap();
        assert!(program.legacy);
        let offsets = program.info.instructions.iter().map(|i| i.offset).collect::<Vec<_>>();
        assert_eq!(offsets, [0, 2, 3]);
    }
}
