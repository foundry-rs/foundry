//! Anvil specific [`evm2::Inspector`] implementation.

use crate::eth::macros::node_info;
use alloy_primitives::{Address, Log, LogData, U256};
use alloy_rpc_types::trace::geth::{CallConfig, CallFrame, CallLogFrame};
use alloy_sol_types::{SolEvent, SolInterface, SolValue};
use evm2::{
    EvmTypes, Inspector, InspectorConfig,
    interpreter::{GasTracker, InstrStop, Interpreter, Message, MessageKind, MessageResult},
};
use evm2_inspectors::{
    tracing::{
        TracingInspector, TracingInspectorConfig,
        types::{CallLog, TraceMemberOrder},
    },
    transfer::{TRANSFER_EVENT_TOPIC, TRANSFER_LOG_EMITTER},
};
use foundry_common::{ErrorExt, fmt::ConsoleFmt, shell};
use foundry_evm_core::{
    abi::console, constants::HARDHAT_CONSOLE_ADDRESS, decode::decode_console_logs,
};
use foundry_evm_traces::{
    CallTraceDecoder, SparsedTraceArena, TraceRequirements, TransientStorageTracer,
    render_trace_arena_with_depth,
};
use std::sync::Arc;

/// The [`evm2::Inspector`] used when transacting in the evm.
#[derive(Clone, Debug, Default)]
pub struct AnvilInspector {
    /// Collects all traces
    pub tracer: Option<TracingInspector>,
    /// Collects transient storage accesses alongside `tracer` when printing traces.
    transient_storage_tracer: Option<TransientStorageTracer>,
    /// Collects all `console.sol` logs
    pub log_collector: Option<LogCollector>,
    /// Collects canonical and synthetic transfer logs for an `eth_simulateV1` response.
    simulation_logs: Option<SimulationLogCollector>,
    /// Handler logs attached while no call frame was active.
    ///
    /// evm2-inspectors 1.0.0 drops root logs when the root is an error, so these are retained
    /// separately and reapplied after `geth_call_traces` for callTracer/withLog.
    handler_logs: Vec<CallLog>,
    /// Number of frames the tracer has entered.
    ///
    /// The tracer must not see step hooks outside a frame. It does see log hooks there: Tempo
    /// emits logs before the root frame starts and after it ends, and each one takes a log index.
    tracer_depth: usize,
    /// Output of finished transactions that waits for the caller to print it.
    deferred_output: Vec<TxOutput>,
}

/// Traces or `console.sol` logs of a transaction, rendered for printing.
#[derive(Clone, Debug)]
pub enum TxOutput {
    Traces(String),
    ConsoleLogs(Vec<String>),
}

impl TxOutput {
    /// Prints the output.
    pub fn print(&self) {
        match self {
            Self::Traces(traces) => {
                node_info!(Traces = %format!("\n{traces}"));
            }
            Self::ConsoleLogs(logs) => {
                for log in logs {
                    tracing::info!(target: crate::logging::EVM_CONSOLE_LOG_TARGET, "{}", log);
                }
            }
        }
    }
}

/// Collects `LOG` opcode logs and Hardhat-style `console.sol` calls.
#[derive(Clone, Debug, Default)]
pub struct LogCollector {
    /// The collected logs.
    pub logs: Vec<Log>,
}

impl LogCollector {
    fn hardhat_log(&mut self, data: &[u8]) -> alloy_sol_types::Result<()> {
        let decoded = console::hh::ConsoleCalls::abi_decode(data)?;
        for line in decoded.fmt(Default::default()).lines() {
            self.logs.push(Log::new_unchecked(
                HARDHAT_CONSOLE_ADDRESS,
                vec![console::ds::log::SIGNATURE_HASH],
                line.abi_encode().into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
struct SimulationLog {
    log: Log,
    canonical: bool,
}

/// Collects simulation response logs without inserting synthetic logs into EVM state.
#[derive(Clone, Debug, Default)]
struct SimulationLogCollector {
    logs: Vec<SimulationLog>,
    checkpoints: Vec<usize>,
    trace_transfers: bool,
    journal_log_count: usize,
}

impl SimulationLogCollector {
    fn push_log(&mut self, log: Log, canonical: bool) {
        self.logs.push(SimulationLog { log, canonical });
    }

    fn sync_journal_logs(&mut self, logs: &[Log]) {
        self.journal_log_count = self.journal_log_count.min(logs.len());
        for log in &logs[self.journal_log_count..] {
            self.push_log(log.clone(), true);
        }
        self.journal_log_count = logs.len();
    }

    fn push_transfer(&mut self, from: Address, to: Address, value: U256) {
        if !self.trace_transfers || value.is_zero() {
            return;
        }
        self.push_log(
            Log {
                address: TRANSFER_LOG_EMITTER,
                data: LogData::new_unchecked(
                    vec![TRANSFER_EVENT_TOPIC, from.into_word(), to.into_word()],
                    value.abi_encode().into(),
                ),
            },
            false,
        );
    }

    fn frame_start(&mut self) {
        self.checkpoints.push(self.logs.len());
    }

    fn frame_end(&mut self, success: bool, journal_log_count: usize) {
        let checkpoint = self.checkpoints.pop().expect("execution frame checkpoint exists");
        if !success {
            self.logs.truncate(checkpoint);
        }
        self.journal_log_count = journal_log_count;
    }

    fn append_remaining_canonical_logs(&mut self, canonical_logs: &[Log]) {
        let mut canonical_logs = canonical_logs.iter();
        for collected in self.logs.iter().filter(|log| log.canonical) {
            let canonical =
                canonical_logs.next().expect("collected canonical log exists in result");
            assert_eq!(&collected.log, canonical, "collected canonical logs preserve ordering");
        }
        for log in canonical_logs {
            self.push_log(log.clone(), true);
        }
    }
}

/// Configuration for per-transaction inspector lifecycle.
#[derive(Clone, Debug)]
pub struct InspectorTxConfig {
    /// Whether to print traces to stdout.
    pub print_traces: bool,
    /// Whether to print logs to stdout.
    pub print_logs: bool,
    /// Decoder for populating trace labels.
    pub call_trace_decoder: Arc<CallTraceDecoder>,
    /// Whether to keep the output until the caller takes it, e.g. to print it once a mined block
    /// is committed.
    pub defer_output: bool,
}

impl AnvilInspector {
    /// Finish a transaction: print traces/logs and reset for the next tx.
    ///
    /// Mined transactions do not keep their traces: trace requests replay them.
    pub fn finish_transaction(&mut self, config: &InspectorTxConfig) {
        let mut output = Vec::new();
        if config.print_traces
            && let Some(tracer) = self.tracer.clone()
        {
            output.push(TxOutput::Traces(render_traces(
                tracer,
                self.transient_storage_tracer.as_mut().map(std::mem::take),
                config.call_trace_decoder.clone(),
            )));
        }
        if config.print_logs
            && let Some(collector) = &self.log_collector
        {
            output.push(TxOutput::ConsoleLogs(decode_console_logs(&collector.logs)));
        }
        if config.defer_output {
            self.deferred_output.extend(output);
        } else {
            output.iter().for_each(TxOutput::print);
        }

        self.reset_transaction();
    }

    /// Takes the output that [`Self::finish_transaction`] deferred.
    pub fn take_deferred_output(&mut self) -> Vec<TxOutput> {
        std::mem::take(&mut self.deferred_output)
    }

    /// Discards a transaction's traces/logs and resets the inspector without printing them.
    pub fn discard_transaction(&mut self) {
        self.reset_transaction();
    }

    /// Resets per-transaction collectors for the next transaction.
    fn reset_transaction(&mut self) {
        // Reuse the installed tracer, with its config, for the next tx.
        if let Some(tracer) = &mut self.tracer {
            tracer.fuse();
        }
        // A failed transaction can stop inside a frame.
        self.tracer_depth = 0;
        if let Some(transient) = &mut self.transient_storage_tracer {
            *transient = TransientStorageTracer::default();
        }
        self.handler_logs.clear();

        // Preserve the installed collector: handling console calls can affect execution even
        // when their output is suppressed. Only the captured logs belong to the finished tx.
        if let Some(collector) = &mut self.log_collector {
            collector.logs.clear();
        }
    }

    /// Builds a callTracer frame aligned with the transaction's committed logs.
    ///
    /// Tempo can roll back sibling call logs before fee settlement while the synthetic root stays
    /// successful, so the pinned builder may still expose those discarded logs. Filter the frame
    /// to the committed receipt logs, then restore depth-0 handler logs that a reverted root would
    /// otherwise drop.
    pub fn into_geth_call_traces(
        mut self,
        opts: CallConfig,
        gas_limit: u64,
        gas_used: u64,
        committed_logs: &[Log],
    ) -> CallFrame {
        let tracer = self.tracer.take().expect("call tracer").with_transaction_gas_limit(gas_limit);
        let mut frame = tracer.into_geth_builder().geth_call_traces(opts, gas_used);
        let with_log = opts.with_log.unwrap_or_default();
        if with_log {
            // Indices owned by depth-0 handler logs must stay on the root even when a rolled-back
            // child emitted an identical payload before fee settlement reused that index.
            let handler_indices = self
                .handler_logs
                .iter()
                .filter(|log| call_log_matches_committed(log, committed_logs))
                .map(|log| log.index)
                .collect::<Vec<_>>();
            retain_committed_call_logs(&mut frame, committed_logs, &handler_indices, true);
            self.retain_handler_logs_on_frame(
                &mut frame,
                opts.only_top_call.unwrap_or_default(),
                committed_logs,
            );
        }
        frame
    }

    /// Reapplies depth-0 handler logs after `geth_call_traces` strips them from a failed root.
    fn retain_handler_logs_on_frame(
        &self,
        frame: &mut CallFrame,
        only_top_call: bool,
        committed_logs: &[Log],
    ) {
        if self.handler_logs.is_empty() {
            return;
        }
        for log in &self.handler_logs {
            if !call_log_matches_committed(log, committed_logs) {
                continue;
            }
            if frame.logs.iter().any(|existing| {
                existing.index == Some(log.index)
                    && existing.address == Some(log.address)
                    && existing.topics.as_deref() == Some(log.raw_log.topics())
                    && existing.data.as_ref() == Some(&log.raw_log.data)
            }) {
                continue;
            }
            // onlyTopCall drops child frames, so the builder normalizes root log positions to 0.
            let position = if only_top_call { 0 } else { log.position };
            frame.logs.push(CallLogFrame {
                address: Some(log.address),
                topics: Some(log.raw_log.topics().to_vec()),
                data: Some(log.raw_log.data.clone()),
                position: Some(position),
                index: Some(log.index),
            });
        }
        frame.logs.sort_by_key(|log| log.index.unwrap_or(u64::MAX));
    }

    /// Called after the inspecting the evm
    ///
    /// This will log all `console.sol` logs
    pub fn print_logs(&self) {
        if let Some(collector) = &self.log_collector {
            TxOutput::ConsoleLogs(decode_console_logs(&collector.logs)).print();
        }
    }

    /// Consumes the type and prints the traces.
    pub fn into_print_traces(mut self, decoder: Arc<CallTraceDecoder>) {
        if let Some(a) = self.tracer.take() {
            TxOutput::Traces(render_traces(a, self.transient_storage_tracer.take(), decoder))
                .print();
        }
    }

    /// Called after the inspecting the evm
    /// This will log all traces
    pub fn print_traces(&self, decoder: Arc<CallTraceDecoder>) {
        if let Some(a) = self.tracer.clone() {
            TxOutput::Traces(render_traces(a, self.transient_storage_tracer.clone(), decoder))
                .print();
        }
    }

    /// Configures the `TracingInspector` [`evm2::Inspector`].
    pub fn with_tracing_config(mut self, config: TracingInspectorConfig) -> Self {
        self.tracer = Some(TracingInspector::new(config));
        self
    }

    /// Configures the `Tracer` [`evm2::Inspector`] with a log collector.
    pub fn with_log_collector(mut self) -> Self {
        self.log_collector = Some(LogCollector::default());
        self
    }

    /// Collects canonical and synthetic transfer logs for an `eth_simulateV1` response.
    pub fn with_simulation_logs(mut self, trace_transfers: bool) -> Self {
        self.simulation_logs =
            Some(SimulationLogCollector { trace_transfers, ..Default::default() });
        self
    }

    /// Takes the collected `eth_simulateV1` response logs.
    pub fn take_simulation_logs(
        &mut self,
        canonical_logs: &[Log],
        success: bool,
    ) -> Option<Vec<Log>> {
        self.simulation_logs.take().map(|mut collector| {
            if !success {
                // A top-level revert discards its logs without an enclosing frame callback. Logs
                // emitted after execution, such as Tempo fee transfers, survive in the receipt.
                collector.logs.clear();
            }
            collector.append_remaining_canonical_logs(canonical_logs);
            collector.logs.into_iter().map(|log| log.log).collect()
        })
    }

    /// Configures the `Tracer` [`evm2::Inspector`] with a trace printer.
    ///
    /// Text traces record every step, without snapshots, since the decoder may print opcodes.
    /// JSON traces show every step with its stack, memory and bytecode.
    pub fn with_trace_printer(self) -> Self {
        self.trace_printer(true)
    }

    /// Like [`Self::with_trace_printer`], but text traces record only the storage steps a state
    /// diff needs when `decoder` prints no opcodes, since text traces then show only calls, logs
    /// and storage changes.
    pub fn with_trace_printer_for(self, decoder: &CallTraceDecoder) -> Self {
        self.trace_printer(!decoder.opcodes.is_empty())
    }

    fn trace_printer(mut self, all_steps: bool) -> Self {
        let config = if shell::is_json() {
            TracingInspectorConfig::all().with_state_diffs()
        } else {
            TraceRequirements::none()
                .with_calls(true)
                .with_state_changes(true)
                .with_state_diff_all_steps(all_steps)
                .into_config()
                .expect("the trace printer records calls")
        };
        self.tracer = Some(TracingInspector::new(config));
        self.transient_storage_tracer = Some(TransientStorageTracer::default());
        self
    }
}

/// Renders a transaction's traces on the current Tokio runtime.
fn render_traces(
    tracer: TracingInspector,
    transient: Option<TransientStorageTracer>,
    decoder: Arc<CallTraceDecoder>,
) -> String {
    let arena = tokio::task::block_in_place(move || {
        tokio::runtime::Handle::current().block_on(async move {
            let mut arena = tracer.into_traces();
            decoder.populate_traces(arena.nodes_mut()).await;
            arena
        })
    });

    let mut traces = SparsedTraceArena {
        arena,
        ignored: Default::default(),
        diagnostics: Default::default(),
        transient_storage: transient.map(|t| t.changes).unwrap_or_default(),
        debug_steps: None,
    };
    render_trace_arena_with_depth(&mut traces, false, true, None)
}

impl<T: EvmTypes> Inspector<T> for AnvilInspector {
    fn initialize_interp(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        if let Some(collector) = &mut self.simulation_logs {
            collector.sync_journal_logs(interp.host().logs());
        }
        if let Some(tracer) = &mut self.tracer {
            Inspector::<T>::initialize_interp(tracer, interp);
        }
    }

    fn inspector_config(&self) -> InspectorConfig {
        // The simulation log collector syncs journal logs on every step.
        if self.simulation_logs.is_some() {
            return InspectorConfig::new();
        }
        // Only the tracer uses the step hooks.
        Inspector::<T>::inspector_config(&self.tracer)
    }

    fn step(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        if let Some(collector) = &mut self.simulation_logs {
            collector.sync_journal_logs(interp.host().logs());
        }
        if let Some(tracer) = self.tracer.as_mut().filter(|_| self.tracer_depth > 0) {
            Inspector::<T>::step(tracer, interp);
            if let Some(transient) = &mut self.transient_storage_tracer {
                transient.start_step(interp, tracer);
            }
        }
    }

    fn step_end(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        if let Some(tracer) = self.tracer.as_mut().filter(|_| self.tracer_depth > 0) {
            Inspector::<T>::step_end(tracer, interp);
            if let Some(transient) = &mut self.transient_storage_tracer {
                transient.end_step(interp);
            }
        }
        if let Some(collector) = &mut self.simulation_logs {
            collector.sync_journal_logs(interp.host().logs());
        }
    }

    fn log(&mut self, log: &Log, host: &mut T::Host<'_>) {
        let mut handler_log = None;
        if let Some(tracer) = &mut self.tracer {
            // Tempo (and similar handlers) emit logs before the root frame starts and after it
            // ends. evm2-inspectors 1.0.0 still counts those for the receipt index but drops them
            // from every frame. Attach them to the root so callTracer/withLog matches a Tempo
            // node once alloy-rs/evm2#1165 lands the same behavior upstream.
            if self.tracer_depth == 0 && tracer.config().record_logs {
                let index = host.logs().len();
                let root = &mut tracer.traces_mut().nodes_mut()[0];
                // The Geth builder inserts a synthetic SELFDESTRUCT child after ordinary children.
                // Fee settlement runs after that opcode, so count it in the log position.
                let position =
                    root.children.len() as u64 + u64::from(root.is_selfdestruct());
                let call_log =
                    CallLog::from(log.clone()).with_position(position).with_index(index as u64);
                root.ordering.push(TraceMemberOrder::Log(root.logs.len()));
                root.logs.push(call_log.clone());
                tracer.set_next_log_index(index + 1);
                handler_log = Some(call_log);
            } else {
                Inspector::<T>::log(tracer, log, host);
            }
        }
        if let Some(call_log) = handler_log {
            self.handler_logs.push(call_log);
        }
        if let Some(collector) = &mut self.log_collector {
            collector.logs.push(log.clone());
        }
        if let Some(collector) = &mut self.simulation_logs {
            collector.push_log(log.clone(), true);
            // The hook runs before the log is recorded.
            collector.journal_log_count = host.logs().len() + 1;
        }
    }

    fn call(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        message: &mut Message<T>,
    ) -> Option<MessageResult<T>> {
        if let Some(collector) = &mut self.simulation_logs {
            collector.sync_journal_logs(interp.host().logs());
            collector.frame_start();
            // CALLCODE keeps the value in the calling account, so it is not a transfer.
            if message.kind == MessageKind::Call {
                collector.push_transfer(message.caller, message.destination, message.value);
            }
        }
        if let Some(tracer) = &mut self.tracer {
            self.tracer_depth += 1;
            let result = Inspector::<T>::call(tracer, interp, message);
            if let Some(transient) = &mut self.transient_storage_tracer {
                transient.enter_node(tracer.traces().nodes().len() - 1);
            }
            if result.is_some() {
                return result;
            }
        }
        if let Some(collector) = &mut self.log_collector
            && message.destination == HARDHAT_CONSOLE_ADDRESS
            && let Err(err) = collector.hardhat_log(message.input.as_bytes(interp.memory()))
        {
            return Some(MessageResult::<T> {
                stop: InstrStop::Revert,
                gas: GasTracker::new_with_execution_gas_and_reservoir(
                    message.gas_limit,
                    message.reservoir,
                ),
                output: err.abi_encode_revert(),
                ..Default::default()
            });
        }
        None
    }

    fn call_end(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        message: &Message<T>,
        result: &mut MessageResult<T>,
    ) {
        if let Some(tracer) = &mut self.tracer {
            self.tracer_depth = self.tracer_depth.saturating_sub(1);
            Inspector::<T>::call_end(tracer, interp, message, result);
            if let Some(transient) = &mut self.transient_storage_tracer {
                transient.exit_node();
            }
        }
        if let Some(collector) = &mut self.simulation_logs {
            let logs = interp.host().logs();
            collector.sync_journal_logs(logs);
            collector.frame_end(result.is_success(), logs.len());
        }
    }

    fn create(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        message: &mut Message<T>,
    ) -> Option<MessageResult<T>> {
        if let Some(collector) = &mut self.simulation_logs {
            collector.sync_journal_logs(interp.host().logs());
            collector.frame_start();
            collector.push_transfer(message.caller, message.destination, message.value);
        }
        if let Some(tracer) = &mut self.tracer {
            self.tracer_depth += 1;
            let result = Inspector::<T>::create(tracer, interp, message);
            if let Some(transient) = &mut self.transient_storage_tracer {
                transient.enter_node(tracer.traces().nodes().len() - 1);
            }
            return result;
        }
        None
    }

    fn create_end(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        message: &Message<T>,
        result: &mut MessageResult<T>,
    ) {
        if let Some(tracer) = &mut self.tracer {
            self.tracer_depth = self.tracer_depth.saturating_sub(1);
            Inspector::<T>::create_end(tracer, interp, message, result);
            if let Some(transient) = &mut self.transient_storage_tracer {
                transient.exit_node();
            }
        }
        if let Some(collector) = &mut self.simulation_logs {
            let logs = interp.host().logs();
            collector.sync_journal_logs(logs);
            collector
                .frame_end(result.is_success() && result.created_address.is_some(), logs.len());
        }
    }

    fn selfdestruct(
        &mut self,
        contract: &Address,
        target: &Address,
        value: &U256,
        host: &mut T::Host<'_>,
    ) {
        if let Some(tracer) = &mut self.tracer {
            Inspector::<T>::selfdestruct(tracer, contract, target, value, host);
        }
        if let Some(collector) = &mut self.simulation_logs {
            collector.push_transfer(*contract, *target, *value);
        }
    }
}

/// Drops call-frame logs that are not in the committed receipt/journal.
///
/// `handler_indices` are depth-0 settlements. Only the root frame may keep those indices, so a
/// rolled-back child that emitted the same payload cannot keep a duplicate at the fee log index.
fn retain_committed_call_logs(
    frame: &mut CallFrame,
    committed_logs: &[Log],
    handler_indices: &[u64],
    is_root: bool,
) {
    frame.logs.retain(|log| {
        if !call_log_frame_matches_committed(log, committed_logs) {
            return false;
        }
        match log.index {
            Some(index) if handler_indices.contains(&index) => is_root,
            _ => true,
        }
    });
    for child in &mut frame.calls {
        retain_committed_call_logs(child, committed_logs, handler_indices, false);
    }
}

fn call_log_matches_committed(log: &CallLog, committed_logs: &[Log]) -> bool {
    committed_logs.get(log.index as usize).is_some_and(|committed| {
        committed.address == log.address
            && committed.topics() == log.raw_log.topics()
            && committed.data.data == log.raw_log.data
    })
}

fn call_log_frame_matches_committed(log: &CallLogFrame, committed_logs: &[Log]) -> bool {
    let Some(index) = log.index else {
        return false;
    };
    committed_logs.get(index as usize).is_some_and(|committed| {
        log.address == Some(committed.address)
            && log.topics.as_deref() == Some(committed.topics())
            && log.data.as_ref() == Some(&committed.data.data)
    })
}
