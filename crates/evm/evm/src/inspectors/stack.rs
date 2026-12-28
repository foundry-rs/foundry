use super::{
    Cheatcodes, CheatsConfig, ChiselState, CmpOperands, CustomPrintTracer, DebugRecorder,
    EdgeCovConfig, EdgeCovInspector, EdgeCovKind, EdgeCoverage, Fuzzer, LineCoverageCollector,
    LogCollector, RevertDiagnostic, ScriptExecutionInspector, TempoLabels, TracingInspector,
};
use alloy_consensus::transaction::Recovered;
use alloy_network::TransactionBuilder;
use alloy_primitives::{
    Address, B256, Bytes, Log, TxKind, U256, keccak256,
    map::{AddressHashMap, AddressMap, AddressSet, HashSet},
};
use evm2::{
    EvmFeatures, ExecutedTx, ExecutionError, Inspector, InspectorConfig, OpcodeSet,
    TxResultWithState,
    ethereum::intrinsic_and_floor_gas,
    evm::{DbResult, PendingState, PrewarmSet, State},
    interpreter::{GasTracker, Host, InstrStop, MessageKind, op},
    registry::HandlerError,
};
use eyre::WrapErr;
use foundry_cheatcodes::{
    CheatcodeAnalysis, CheatcodesBackend, CheatcodesExecutor, Wallets, message_result,
};
use foundry_common::{compile::Analysis, sh_warn};
use foundry_config::FuzzCorpusConfig;
use foundry_evm_core::{
    backend::{Backend, DatabaseError, transaction_error},
    constants::{CHEATCODE_ADDRESS, DEFAULT_CREATE2_DEPLOYER_CODEHASH},
    evm::{
        BlockEnvFor, DestructedAccount, EthEvmNetwork, EvmEnvFor, EvmFactoryFor, ExecutedNested,
        FoundryEvmExt, FoundryEvmFactory, FoundryEvmFor, FoundryEvmNetwork, FoundryExecutionHooks,
        FoundryTxConversion, InterpreterFor, MessageFor, MessageResultFor, PersistentWrite,
        PreparedTx, SnapshotRestores, TransactionRequestFor, TxFor, TxResultFor, TypesFor,
        destructed_accounts, evm_env, loaded_slots, merge_pending_changes,
        merge_untracked_pending_changes_with_warmth, put_transient, release_inspector,
        take_transient, warm_accounts, warm_set,
    },
    precompiles::P256_VERIFY,
    utils::tx_warm_addresses,
};
use foundry_evm_coverage::HitMaps;
use foundry_evm_networks::{arbitrum, hyperevm};
use foundry_evm_traces::{SparsedTraceArena, TraceRequirements, TransientStorageTracer};
use std::{
    mem,
    ops::{Deref, DerefMut},
    sync::{Arc, atomic::AtomicBool},
    time::Instant,
};

use crate::executors::{EarlyExit, EvmExecutionCancellation};

#[derive(Clone, Debug)]
#[must_use = "builders do nothing unless you call `build` on them"]
pub struct InspectorStackBuilder<BLOCK: Clone> {
    /// Solar compiler instance, to grant syntactic and semantic analysis capabilities.
    pub analysis: Option<Analysis>,
    /// The block environment.
    ///
    /// Used in the cheatcode handler to overwrite the block environment separately from the
    /// execution block environment.
    pub block: Option<BLOCK>,
    /// The gas price.
    ///
    /// Used in the cheatcode handler to overwrite the gas price separately from the gas price
    /// in the execution environment.
    pub gas_price: Option<u128>,
    /// The cheatcodes config.
    pub cheatcodes: Option<Arc<CheatsConfig>>,
    /// The fuzzer inspector and its state, if it exists.
    pub fuzzer: Option<Fuzzer>,
    /// Whether to enable tracing and revert diagnostics.
    pub trace_requirements: TraceRequirements,
    /// Whether logs should be collected.
    /// - None for no log collection.
    /// - Some(true) for realtime console.log-ing.
    /// - Some(false) for log collection.
    pub logs: Option<bool>,
    /// Whether line coverage info should be collected.
    pub line_coverage: Option<bool>,
    /// Whether to print all opcode traces into the console. Useful for debugging the EVM.
    pub print: Option<bool>,
    /// The chisel state inspector.
    pub chisel_state: Option<ChiselState>,
    /// Whether to enable call isolation.
    /// In isolation mode all top-level calls are executed as a separate transaction in a separate
    /// EVM context, enabling more precise gas accounting and transaction state changes.
    pub enable_isolation: bool,
    /// Whether to prefetch the remote state of calls into fork contracts.
    pub fork_prefetch: bool,
    /// Concrete Tempo label inspector selected by the Tempo executor builder.
    tempo_labels: Option<Box<TempoLabels>>,
    /// Explicitly resolved additional cheatcode addresses.
    pub extra_cheatcode_addresses: &'static [Address],
    /// The wallets to set in the cheatcodes context.
    pub wallets: Option<Wallets>,
    /// The CREATE2 deployer address.
    pub create2_deployer: Address,
}

impl<BLOCK: Clone> Default for InspectorStackBuilder<BLOCK> {
    fn default() -> Self {
        Self {
            analysis: None,
            block: None,
            gas_price: None,
            cheatcodes: None,
            fuzzer: None,
            trace_requirements: TraceRequirements::none(),
            logs: None,
            line_coverage: None,
            print: None,
            chisel_state: None,
            enable_isolation: false,
            fork_prefetch: false,
            tempo_labels: None,
            extra_cheatcode_addresses: &[],
            wallets: None,
            create2_deployer: Default::default(),
        }
    }
}

impl<BLOCK: Clone> InspectorStackBuilder<BLOCK> {
    /// Create a new inspector stack builder.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the solar compiler instance that grants syntactic and semantic analysis capabilities
    #[inline]
    pub fn set_analysis(mut self, analysis: Analysis) -> Self {
        self.analysis = Some(analysis);
        self
    }

    /// Set the block environment.
    #[inline]
    pub fn block(mut self, block: BLOCK) -> Self {
        self.block = Some(block);
        self
    }

    /// Set the gas price.
    #[inline]
    pub const fn gas_price(mut self, gas_price: u128) -> Self {
        self.gas_price = Some(gas_price);
        self
    }

    /// Enable cheatcodes with the given config.
    #[inline]
    pub fn cheatcodes(mut self, config: Arc<CheatsConfig>) -> Self {
        self.cheatcodes = Some(config);
        self
    }

    /// Set the wallets.
    #[inline]
    pub fn wallets(mut self, wallets: Wallets) -> Self {
        self.wallets = Some(wallets);
        self
    }

    /// Set the fuzzer inspector.
    #[inline]
    pub fn fuzzer(mut self, fuzzer: Fuzzer) -> Self {
        self.fuzzer = Some(fuzzer);
        self
    }

    /// Set the Chisel inspector.
    #[inline]
    pub fn chisel_state(mut self, final_pc: Option<usize>) -> Self {
        self.chisel_state = Some(ChiselState::new(final_pc));
        self
    }

    /// Set the log collector, and whether to print the logs directly to stdout.
    #[inline]
    pub const fn logs(mut self, live_logs: bool) -> Self {
        self.logs = Some(live_logs);
        self
    }

    /// Set whether to collect line coverage information.
    #[inline]
    pub const fn line_coverage(mut self, yes: bool) -> Self {
        self.line_coverage = Some(yes);
        self
    }

    /// Set whether to enable the trace printer.
    #[inline]
    pub const fn print(mut self, yes: bool) -> Self {
        self.print = Some(yes);
        self
    }

    /// Set trace data requirements.
    #[inline]
    pub const fn trace_requirements(mut self, requirements: TraceRequirements) -> Self {
        self.trace_requirements = self.trace_requirements.merge(requirements);
        self
    }

    /// Set whether to enable the call isolation.
    /// For description of call isolation, see [`InspectorStack::enable_isolation`].
    #[inline]
    pub const fn enable_isolation(mut self, yes: bool) -> Self {
        self.enable_isolation = yes;
        self
    }

    /// Set whether to prefetch the remote state of calls into fork contracts.
    #[inline]
    pub const fn fork_prefetch(mut self, yes: bool) -> Self {
        self.fork_prefetch = yes;
        self
    }

    /// Installs the Tempo label inspector.
    #[inline]
    pub(crate) fn tempo_labels(mut self, inspector: TempoLabels) -> Self {
        self.tempo_labels = Some(Box::new(inspector));
        self
    }

    /// Sets explicitly resolved additional cheatcode addresses.
    #[inline]
    pub const fn extra_cheatcode_addresses(mut self, addresses: &'static [Address]) -> Self {
        self.extra_cheatcode_addresses = addresses;
        self
    }

    #[inline]
    pub const fn create2_deployer(mut self, create2_deployer: Address) -> Self {
        self.create2_deployer = create2_deployer;
        self
    }

    /// Builds the stack of inspectors to use when transacting/committing on the EVM.
    pub fn build<FEN: FoundryEvmNetwork>(self) -> InspectorStack<FEN>
    where
        BLOCK: Into<BlockEnvFor<FEN>>,
    {
        let mut stack = InspectorStack::new();
        if let Some(config) = self.cheatcodes {
            let mut cheatcodes = Cheatcodes::new(config);
            cheatcodes.set_extra_cheatcode_addresses(self.extra_cheatcode_addresses);
            if let Some(analysis) = self.analysis {
                cheatcodes.core.set_analysis(CheatcodeAnalysis::new(analysis));
            }
            if let Some(wallets) = self.wallets {
                cheatcodes.core.set_wallets(wallets);
            }
            stack.set_cheatcodes(cheatcodes);
        }

        if let Some(fuzzer) = self.fuzzer {
            stack.set_fuzzer(fuzzer);
        }
        if let Some(chisel_state) = self.chisel_state {
            stack.set_chisel(chisel_state);
        }
        stack.collect_line_coverage(self.line_coverage.unwrap_or(false));
        stack.collect_logs(self.logs);
        stack.print(self.print.unwrap_or(false));
        stack.tracing_requirements(self.trace_requirements);

        stack.enable_isolation(self.enable_isolation);
        stack.fork_prefetch(self.fork_prefetch);
        stack.inner.tempo_labels = self.tempo_labels;
        stack.set_extra_cheatcode_addresses(self.extra_cheatcode_addresses);
        stack.set_create2_deployer(self.create2_deployer);

        // Install the environment after all inspectors.
        if let Some(block) = self.block {
            stack.set_block(block.into());
        }
        if let Some(gas_price) = self.gas_price {
            stack.set_gas_price(gas_price);
        }

        stack
    }
}

/// Helper macro to call the same method on multiple inspectors without resorting to dynamic
/// dispatch.
#[macro_export]
macro_rules! call_inspectors {
    ([$($inspector:expr),+ $(,)?], |$id:ident $(,)?| $body:expr $(,)?) => {
        $(
            if let Some($id) = $inspector {
                $crate::utils::cold_path();
                $body;
            }
        )+
    };
    (#[ret] [$($inspector:expr),+ $(,)?], |$id:ident $(,)?| $body:expr $(,)?) => {{
        $(
            if let Some($id) = $inspector {
                $crate::utils::cold_path();
                if let Some(result) = $body {
                    return result;
                }
            }
        )+
    }};
}

/// Runs an end hook on `$result` and returns whether it changed the frame's outcome from `$stop`:
/// a different status or a revert with a different message.
macro_rules! changed {
    ($result:ident, $stop:ident, $call:expr) => {{
        // Only a revert compares its output, so other outcomes skip the copy.
        let previous_output = ($stop == InstrStop::Revert).then(|| $result.output.clone());
        $call;
        $result.stop != $stop
            || previous_output.is_some_and(|previous_output| $result.output != previous_output)
    }};
}

/// The collected results of [`InspectorStack`].
pub struct InspectorData<FEN: FoundryEvmNetwork> {
    pub logs: Vec<Log>,
    pub labels: Arc<AddressHashMap<String>>,
    pub traces: Option<SparsedTraceArena>,
    pub line_coverage: Option<HitMaps>,
    pub edge_coverage: Option<EdgeCoverage>,
    pub evm_cmp_values: Option<Vec<CmpOperands>>,
    pub cheatcodes: Option<Box<Cheatcodes<FEN>>>,
    pub chisel_state: Option<(Vec<U256>, Vec<u8>)>,
    pub reverter: Option<Address>,
}

/// The root frame of a nested transaction that runs within a frame of the running transaction,
/// such as an isolated call, the transaction of `vm.executeTransaction` or a transaction replayed
/// by `vm.transact`.
///
/// A root frame that duplicates the surrounding frame skips the inspectors' call hooks, which the
/// surrounding frame already ran, and starts at its depth, so the frames it starts keep their depth
/// in the surrounding trace. An observed root frame is a new call one level below it.
#[derive(Clone, Copy, Debug)]
struct InnerRoot {
    /// Depth of the surrounding frame.
    depth: u16,
    /// Sender of the nested transaction.
    caller: Address,
    /// Origin the nested transaction reads instead of its sender, such as the running
    /// transaction's origin for an isolated call.
    origin: Option<Address>,
    /// Whether the root frame is a new call observed by the inspectors, such as a replayed
    /// transaction's, rather than a duplicate of the surrounding frame.
    observe: bool,
}

/// The opcodes at which execution cancellation is polled: every loop runs a jump, and every
/// recursion runs a call or create.
const CANCELLATION_POLL_OPCODES: OpcodeSet = {
    let mut set = OpcodeSet::EMPTY;
    set.insert(op::JUMP);
    set.insert(op::JUMPI);
    set.insert(op::CALL);
    set.insert(op::CALLCODE);
    set.insert(op::DELEGATECALL);
    set.insert(op::STATICCALL);
    set.insert(op::CREATE);
    set.insert(op::CREATE2);
    set
};

/// How many cancellation polls pass between reads of a campaign deadline.
const DEADLINE_POLL_INTERVAL: u8 = 16;

/// Bit of [`InspectorStackInner::stepped`]: a step inspector other than the cheatcodes stepped the
/// running instruction and has a `step_end` hook.
const STEPPED_STATIC: u8 = 1 << 0;

/// Bit of [`InspectorStackInner::stepped`]: the cheatcodes stepped the running instruction.
const STEPPED_CHEAT: u8 = 1 << 1;

/// An inspector that calls multiple inspectors in sequence.
///
/// If a call to an inspector returns a value (indicating a stop or revert) the remaining inspectors
/// are not called.
///
/// Stack is divided into [Cheatcodes] and `InspectorStackInner`. This is done to allow assembling
/// [`InspectorStackRefMut`] inside [Cheatcodes] to allow usage of it as an evm2 [`Inspector`].
/// This gives us ability to create and execute separate EVM frames from inside cheatcodes while
/// still having access to entire stack of inspectors and correctly handling traces, logs,
/// debugging info collection, etc.
///
/// The stack observes an execution through [`InspectorStack::as_inspector`], which pairs it with
/// the backend the execution runs over.
#[derive(Clone, Debug)]
pub struct InspectorStack<FEN: FoundryEvmNetwork = EthEvmNetwork> {
    pub cheatcodes: Option<Box<Cheatcodes<FEN>>>,
    pub inner: InspectorStackInner,
}

#[cfg(test)]
#[derive(Clone, Debug)]
struct EarlyExitTestGate {
    entered: std::sync::mpsc::Sender<()>,
    release: Arc<std::sync::Mutex<std::sync::mpsc::Receiver<()>>>,
    target_pc: usize,
    notified: Arc<std::sync::atomic::AtomicBool>,
}

#[derive(Clone, Copy, Debug)]
struct PendingCallTrace {
    trace_idx: usize,
    executed_address: Option<Address>,
}

/// All used inspectors besides [Cheatcodes].
///
/// See [`InspectorStack`].
#[derive(Default, Clone, Debug)]
pub struct InspectorStackInner {
    // Inspectors.
    // These are boxed to reduce the size of the struct and slightly improve performance of the
    // `if let Some` checks.
    pub chisel_state: Option<Box<ChiselState>>,
    pub debug_recorder: Option<Box<DebugRecorder>>,
    pub edge_coverage: Option<Box<EdgeCovInspector>>,
    pub fuzzer: Option<Box<Fuzzer>>,
    pub line_coverage: Option<Box<LineCoverageCollector>>,
    pub log_collector: Option<Box<LogCollector>>,
    pub printer: Option<Box<CustomPrintTracer>>,
    pub revert_diag: Option<Box<RevertDiagnostic>>,
    pub script_execution_inspector: Option<Box<ScriptExecutionInspector>>,
    pub tempo_labels: Option<Box<TempoLabels>>,
    pub tracer: Option<Box<TracingInspector>>,
    pub transient_storage_tracer: Option<Box<TransientStorageTracer>>,

    // FoundryInspectorExt and other internal data.
    /// Whether to collect sancov edge coverage from instrumented native crates.
    pub sancov_edges: bool,
    /// Whether to capture sancov trace-cmp operands for dictionary injection.
    pub sancov_trace_cmp: bool,
    /// Whether the EVM executes the compiler-instrumented `EDGECOV` and `CMPLOG` opcodes, which
    /// are undefined otherwise.
    pub edgecov_opcode: bool,
    /// Whether to collect `EDGECOV` hits as the call's edge coverage.
    pub instrumented_edges: bool,
    /// Whether to collect comparison operands from `CMPLOG` probes instead of the cmp-log
    /// inspector.
    pub instrumented_cmp_log: bool,
    pub enable_isolation: bool,
    /// Whether calls into fork contracts prefetch the remote state they are about to read, see
    /// [`Backend::prefetch_call`](foundry_evm_core::backend::Backend::prefetch_call).
    pub fork_prefetch: bool,
    /// Additional addresses installed and recognized as cheatcode contracts.
    pub extra_cheatcode_addresses: &'static [Address],
    pub create2_deployer: Address,
    /// Flag marking if we are in a nested transaction duplicating a frame of the running one.
    pub in_inner_context: bool,
    /// Depth of the frame the running nested transaction duplicates.
    inner_root_depth: Option<u16>,
    /// The root frame of the nested transaction about to start.
    pending_inner_root: Option<InnerRoot>,
    /// Synthetic CREATE depth corresponding to an outer top-level deployment.
    synthetic_create_depth: Option<u16>,
    /// Active fork and cheatcode fork epoch when the running isolated call started.
    isolated_source_fork: Option<(Option<U256>, Option<u64>)>,
    /// Warmth of the running isolated call when it succeeded after switching forks, even back to
    /// the one it started on, captured before its transaction ended: its whole warm set, and the
    /// accounts and slots it accessed or fork switches carried, without its transaction's base.
    isolated_switch_warmth: Option<(PrewarmSet, AddressMap<HashSet<U256>>)>,
    /// Whether the frame that just ended ran on a frame EVM with an in-flight environment change,
    /// whose hooks already ran there. See `InspectorStackRefMut::env_handoff`.
    env_handoff_ended: bool,
    /// Accounts the running nested transaction, from `executeTransaction` or an isolated call,
    /// self-destructed, including the ones it created. Captured when its root frame ends, before
    /// the transaction destroys them. An isolated call that replaces the running state, such as by
    /// switching forks, still destroys them at once.
    executed_destructs: Option<AddressMap<DestructedAccount>>,
    /// Address that reverted the call, if any.
    pub reverter: Option<Address>,
    /// Gas tracker of the transaction's root frame, captured before settlement.
    ///
    /// Handlers that bill the whole gas limit overwrite the receipt afterwards. This is the
    /// execution gas measured before that replacement.
    pub root_frame_gas: Option<GasTracker>,
    /// LIFO stack tracking the effective address of traced calls delegated to the EVM provider.
    pending_call_traces: Vec<PendingCallTrace>,
    /// Pending CREATE2 deployer validation error, returned after the create hooks of the other
    /// inspectors so the trace stays balanced.
    pending_create2_error: Option<Bytes>,
    /// Counter for CREATE2 salt in `--batch` CREATE rewrites.
    pub batch_create_counter: u64,
    /// Whether the one-shot `--batch` rewrite warning has already been emitted.
    pub batch_rewrite_warned: bool,
    /// Per-inspector random seed mixed into `--batch` CREATE2 salts, ensuring re-runs
    /// at identical on-chain state still produce distinct salts. Lazily initialized.
    pub batch_rewrite_process_salt: Option<u64>,
    /// Shared cancellation state for interruptible EVM execution.
    execution_cancellation: Option<EvmExecutionCancellation>,
    /// Counts cancellation polls; the deadline is read once every [`DEADLINE_POLL_INTERVAL`].
    cancellation_poll_counter: u8,
    /// Whether this inspector halted the current execution due to cancellation.
    execution_cancelled: bool,
    #[cfg(test)]
    early_exit_test_gate: Option<EarlyExitTestGate>,
    has_static_step_inspectors: bool,
    has_static_step_end_inspectors: bool,
    /// The opcodes the cheatcode step hooks run at, see [`Cheatcodes::hook_steps`]. Refreshed
    /// where evm2 reads the inspector config again, when a frame starts and when a message
    /// returns into it, since only cheatcode calls change it.
    cheat_steps: OpcodeSet,
    /// Whether the cheatcodes step `JUMPI` only to record it, see [`Cheatcodes::record_branch`].
    cheat_records_branches: bool,
    /// The opcodes the other step inspectors step, see [`Self::static_steps`]. Refreshed with
    /// [`Self::cheat_steps`].
    static_steps: OpcodeSet,
    /// The opcodes of [`Self::static_steps`] that an inspector with a `step_end` hook steps.
    static_end_steps: OpcodeSet,
    /// The opcodes at which a step hook runs: every stepped opcode but the ones that only poll
    /// the cancellation. Refreshed with [`Self::cheat_steps`].
    hooked_steps: OpcodeSet,
    /// The opcodes that the line coverage fast path in `step_hooks` leaves to the other hooks: all
    /// of them unless line coverage is the only step inspector without a `step_end` hook.
    /// Refreshed with [`Self::cheat_steps`].
    line_coverage_slow_steps: OpcodeSet,
    /// Which hooks stepped the running instruction, as [`STEPPED_STATIC`] and [`STEPPED_CHEAT`].
    stepped: u8,
    /// [`Self::stepped`] of the instruction that made each message in flight. The frames of a
    /// message overwrite [`Self::stepped`], and the instruction's `step_end` must run the static
    /// hooks only if its `step` ran them.
    suspended_stepped: Vec<u8>,
}

/// Mutable references to both parts of [InspectorStack] and the backend the execution runs over,
/// implementing the evm2 [`Inspector`]. Obtained via [`InspectorStack::as_inspector`].
pub struct InspectorStackRefMut<'a, FEN: FoundryEvmNetwork = EthEvmNetwork> {
    pub cheatcodes: Option<&'a mut Cheatcodes<FEN>>,
    pub inner: &'a mut InspectorStackInner,
    /// The backend the execution runs over.
    ///
    /// Cheatcodes and call isolation are only active with a backend.
    pub backend: &'a mut dyn CheatcodesBackend<FEN>,
}

impl<FEN: FoundryEvmNetwork> CheatcodesExecutor<FEN> for InspectorStackInner {
    fn exec_message(
        &mut self,
        cheats: &mut Cheatcodes<FEN>,
        backend: &mut dyn CheatcodesBackend<FEN>,
        evm: &mut FoundryEvmFor<'_, FEN>,
        message: &mut MessageFor<FEN>,
    ) -> Result<MessageResultFor<FEN>, ExecutionError> {
        let previous = self.synthetic_create_depth;
        // A `deployCode` create called from the test contract duplicates a top-level deployment,
        // so isolate it as well.
        self.synthetic_create_depth = (message.depth == 2).then_some(2);
        let env = evm_env(evm);
        let result = self.execute_on_frame_evm(Some(cheats), backend, evm, env, message);
        self.synthetic_create_depth = previous;
        result
    }

    fn nested_transaction(
        &mut self,
        cheats: &mut Cheatcodes<FEN>,
        backend: &mut dyn CheatcodesBackend<FEN>,
        evm: &mut FoundryEvmFor<'_, FEN>,
        depth: u16,
        tx: &Recovered<TxFor<FEN>>,
        env: Option<EvmEnvFor<FEN>>,
    ) -> eyre::Result<TxResultFor<FEN>> {
        let mut env = env.unwrap_or_else(|| evm_env(evm));
        env.initial_call_depth = depth - TypesFor::<FEN>::tx_call_depth_offset(tx);
        TypesFor::<FEN>::sync_transaction(evm);
        let mut child = backend.backend().lifecycle().nested_evm(evm, tx, Some(env), None);
        let previous = self.enter_inner_context(InnerRoot {
            depth,
            caller: tx.signer(),
            origin: None,
            observe: false,
        });
        // `ORIGIN` reads the nested transaction's signer, not the origin of an isolated call the
        // transaction runs in.
        let origin_override = cheats.origin_override.take();
        let create2_redirects = cheats.pending_create2_redirects.len();
        // The root frame skips the cheatcode hooks, so a call into the CREATE2 deployer recorded
        // outside the transaction must not authorize its create.
        cheats.create2_deployer_call = None;
        // The nested transaction has its own journal.
        let snapshot_restores = mem::take(&mut cheats.snapshot_restores);
        // The nested transaction's persistent writes refer to its own journal, so they are kept
        // apart. Its root frame skips the cheatcode hooks, so they are handled below.
        let outer_writes = mem::take(&mut cheats.persistent_writes);
        let frame_rollback = cheats.frame_rollback.take();
        let outer_destructs = self.executed_destructs.replace(AddressMap::default());
        // The nested transaction's calls do not apply access lists to the running one.
        let applied_access_list = cheats.applied_access_list.take();
        child.set_inspector(InspectorStackRefMut {
            cheatcodes: Some(&mut *cheats),
            inner: &mut *self,
            backend: &mut *backend,
        });
        let executed = child.transact(tx).map(ExecutedTx::detach);
        // SAFETY: The nested EVM runs over the lifecycle's owned databases.
        let mut child = unsafe { release_inspector(child) };
        cheats.pending_create2_redirects.truncate(create2_redirects);
        cheats.applied_access_list = applied_access_list;
        let destructed = mem::replace(&mut self.executed_destructs, outer_destructs);
        let result = match executed {
            Ok(TxResultWithState { result, pending_state, .. }) => {
                // A failed transaction keeps its nonce increment.
                merge_untracked_pending_changes_with_warmth(
                    evm.state_mut(),
                    &mut child,
                    pending_state,
                    destructed.unwrap_or_default(),
                )
                .map(|persistent| (result, persistent))
                .map_err(Into::into)
            }
            Err(err) => Err(transaction_error(err)),
        };
        drop(child);
        // The merged changes include the writes of a successful transaction; a failed one rolled
        // them back, so they are replayed over its merged changes. The writes it accepted
        // outside its journal are dropped with its state.
        let writes = mem::replace(&mut cheats.persistent_writes, outer_writes);
        cheats.frame_rollback = frame_rollback;
        let result = result.and_then(|(result, mut persistent)| {
            if !result.is_success() {
                let writes = writes
                    .into_iter()
                    .filter(|&(_, len, _)| len != 0)
                    .map(|(.., write)| write)
                    .collect::<Vec<_>>();
                let applied = PersistentWrite::apply_all(&writes, evm.state_mut())?;
                persistent.extend(
                    writes.into_iter().filter(|write| !write.is_balance_or_nonce()).chain(applied),
                );
            }
            cheats.record_persistent(usize::from(depth).saturating_sub(1), evm.state(), persistent);
            Ok(result)
        });
        // The nested transaction's changes are not the running transaction's execution.
        TypesFor::<FEN>::refresh_transaction(evm);
        cheats.snapshot_restores = snapshot_restores;
        cheats.origin_override = origin_override;
        self.exit_inner_context(previous);
        result
    }

    fn transact(
        &mut self,
        cheats: &mut Cheatcodes<FEN>,
        backend: &mut dyn CheatcodesBackend<FEN>,
        evm: &mut FoundryEvmFor<'_, FEN>,
        depth: u16,
        fork_id: Option<U256>,
        transaction: B256,
    ) -> eyre::Result<TxResultFor<FEN>> {
        let (prepared, mut replay) = backend.backend().prepare_transact(
            fork_id,
            transaction,
            evm,
            depth + 1,
            cheats.isolation_env.as_ref(),
        )?;
        let fork_id = replay.backend().active_fork_id();
        let mut overrides = Default::default();
        cheats.env_overrides.swap(fork_id, &mut overrides);
        // The mined transaction starts with its own block's coinbase and its access list.
        let tx_warm_addresses = mem::replace(
            &mut cheats.tx_warm_addresses,
            tx_warm_addresses(&prepared.env(), prepared.access_list()),
        );
        let executed = self.replay(cheats, &mut replay, evm, depth, prepared, false);
        cheats.tx_warm_addresses = tx_warm_addresses;
        cheats.env_overrides.swap(fork_id, &mut overrides);
        drop(replay);
        let mut executed = executed.wrap_err("backend: failed committing transaction")?;
        cheats.record_persistent(
            usize::from(depth).saturating_sub(1),
            evm.state(),
            executed.take_persistent(),
        );
        Ok(backend.backend_mut().store_executed(evm, executed))
    }

    fn transact_from_tx(
        &mut self,
        cheats: &mut Cheatcodes<FEN>,
        backend: &mut dyn CheatcodesBackend<FEN>,
        evm: &mut FoundryEvmFor<'_, FEN>,
        depth: u16,
        tx: &Recovered<TxFor<FEN>>,
        env: Option<EvmEnvFor<FEN>>,
    ) -> eyre::Result<TxResultFor<FEN>> {
        let mut env = env.unwrap_or_else(|| evm_env(evm));
        env.initial_call_depth = depth + 1 - TypesFor::<FEN>::tx_call_depth_offset(tx);
        let (prepared, mut replay) = backend.backend().prepare_nested(tx.clone(), evm, Some(env));
        let mut executed = self.replay(cheats, &mut replay, evm, depth, prepared, true)?;
        drop(replay);
        let caller_depth = usize::from(depth).saturating_sub(1);
        cheats.record_persistent(caller_depth, evm.state(), executed.take_persistent());
        cheats.record_accepted(caller_depth, executed.take_accepted());
        Ok(backend.backend_mut().store_executed(evm, executed))
    }

    fn console_log(&mut self, msg: &str) {
        if let Some(collector) = &mut self.log_collector {
            collector.console_log(msg);
        }
    }

    fn tracing_inspector(&mut self) -> Option<&mut TracingInspector> {
        self.tracer.as_deref_mut()
    }
}

impl<FEN: FoundryEvmNetwork> Default for InspectorStack<FEN> {
    fn default() -> Self {
        Self::new()
    }
}

impl<FEN: FoundryEvmNetwork> InspectorStack<FEN> {
    /// Creates a new inspector stack.
    ///
    /// Note that the stack is empty by default, and you must add inspectors to it.
    /// This is done by calling the `set_*` methods on the stack directly, or by building the stack
    /// with [`InspectorStack`].
    #[inline]
    pub fn new() -> Self {
        Self { cheatcodes: None, inner: InspectorStackInner::default() }
    }

    /// Set the cancellation state checked during EVM execution.
    #[inline]
    pub(crate) fn set_early_exit(&mut self, early_exit: EarlyExit) {
        self.set_execution_cancellation(EvmExecutionCancellation::early_exit(early_exit));
    }

    /// Stops EVM execution at `deadline`, or earlier on the process-wide early-exit signal.
    #[inline]
    pub fn set_execution_deadline(&mut self, early_exit: EarlyExit, deadline: Instant) {
        self.set_execution_cancellation(EvmExecutionCancellation::campaign(
            early_exit,
            Arc::new(AtomicBool::new(false)),
            Some(deadline),
        ));
    }

    /// Set the complete cancellation state checked during EVM execution.
    #[inline]
    pub(crate) fn set_execution_cancellation(&mut self, cancellation: EvmExecutionCancellation) {
        self.execution_cancellation = Some(cancellation);
    }

    /// Returns whether this inspector halted execution due to cancellation.
    #[inline]
    pub(crate) const fn execution_cancelled(&self) -> bool {
        self.inner.execution_cancelled
    }

    #[cfg(test)]
    pub(crate) fn set_early_exit_test_gate(
        &mut self,
        entered: std::sync::mpsc::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
        target_pc: usize,
    ) {
        self.early_exit_test_gate = Some(EarlyExitTestGate {
            entered,
            release: Arc::new(std::sync::Mutex::new(release)),
            target_pc,
            notified: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        });
    }

    /// Sets the block for the relevant inspectors.
    #[inline]
    pub fn set_block(&mut self, block: BlockEnvFor<FEN>) {
        if let Some(cheatcodes) = &mut self.cheatcodes {
            cheatcodes.block = Some(block);
        }
    }

    /// Sets the gas price for the relevant inspectors.
    #[inline]
    pub fn set_gas_price(&mut self, gas_price: u128) {
        if let Some(cheatcodes) = &mut self.cheatcodes {
            cheatcodes.gas_price = Some(gas_price);
        }
    }

    /// Set the cheatcodes inspector.
    #[inline]
    pub fn set_cheatcodes(&mut self, cheatcodes: Cheatcodes<FEN>) {
        self.cheatcodes = Some(cheatcodes.into());
    }

    /// Set the fuzzer inspector.
    #[inline]
    pub fn set_fuzzer(&mut self, fuzzer: Fuzzer) {
        self.fuzzer = Some(fuzzer.into());
    }

    /// Set the Chisel inspector.
    #[inline]
    pub fn set_chisel(&mut self, chisel: ChiselState) {
        self.chisel_state = Some(chisel.into());
        self.refresh_static_opcode_dispatch();
    }

    /// Set whether to enable the line coverage collector.
    #[inline]
    pub fn collect_line_coverage(&mut self, yes: bool) {
        self.line_coverage = yes.then(Default::default);
        self.refresh_static_step_dispatch();
    }

    /// Set whether to enable the edge coverage collector with default config.
    #[inline]
    pub fn collect_edge_coverage(&mut self, yes: bool) {
        self.edge_coverage = yes.then(|| EdgeCovInspector::default().into());
        self.refresh_static_step_dispatch();
    }

    /// Enable edge coverage with an explicit configuration.
    #[inline]
    pub fn collect_edge_coverage_with_edge_config(&mut self, config: EdgeCovConfig) {
        self.edge_coverage = Some(EdgeCovInspector::with_config(config).into());
        self.refresh_static_step_dispatch();
    }

    /// Configure the edge coverage collector from a [`FuzzCorpusConfig`].
    ///
    /// Derives both the on/off gate and [`EdgeCovConfig`] from `corpus`.
    #[inline]
    pub fn collect_edge_coverage_with_config(&mut self, corpus: &FuzzCorpusConfig) {
        self.edge_coverage = corpus.collect_evm_edge_coverage().then(|| {
            let kind = if corpus.evm_edge_coverage_collision_free() {
                EdgeCovKind::CollisionFree
            } else {
                EdgeCovKind::Hash
            };
            let include_call_depth = corpus.evm_edge_coverage_include_call_depth();
            EdgeCovInspector::with_config(EdgeCovConfig::new(kind, include_call_depth)).into()
        });
        self.inner.instrumented_edges = corpus.collect_instrumented_edges();
        self.inner.instrumented_cmp_log = false;
        self.inner.edgecov_opcode |= self.inner.instrumented_edges;
        self.refresh_static_step_dispatch();
    }

    /// Set whether the EVM executes the compiler-instrumented `EDGECOV` and `CMPLOG` opcodes, so
    /// that instrumented code also runs outside coverage-guided campaigns.
    #[inline]
    pub const fn enable_edgecov_opcode(&mut self, yes: bool) {
        self.inner.edgecov_opcode = yes;
    }

    /// Drops the inspectors that only feed fuzz guidance and coverage reports: edge and line
    /// coverage, the fuzzer value collector, and sancov collection. Calls whose coverage and
    /// collected values are never merged back, such as invariant predicate checks, run faster
    /// without them.
    #[inline]
    pub fn disable_fuzz_instrumentation(&mut self) {
        self.line_coverage = None;
        self.edge_coverage = None;
        self.fuzzer = None;
        self.sancov_edges = false;
        self.sancov_trace_cmp = false;
        self.instrumented_edges = false;
        self.instrumented_cmp_log = false;
        self.refresh_static_step_dispatch();
    }

    /// Set whether to collect EVM comparison operands.
    #[inline]
    pub fn collect_evm_cmp_log(&mut self, yes: bool) {
        // Instrumented code logs its comparisons through `CMPLOG` probes, without an inspector
        // stepping every opcode.
        if self.inner.instrumented_edges {
            self.inner.instrumented_cmp_log = yes;
            return;
        }
        if yes {
            self.edge_coverage
                .get_or_insert_with(|| EdgeCovInspector::with_cmp_log_only().into())
                .enable_cmp_log(true);
        } else if let Some(edge_coverage) = &mut self.edge_coverage {
            edge_coverage.enable_cmp_log(false);
        }
        self.refresh_static_step_dispatch();
    }

    /// Set whether to collect sancov edge coverage from instrumented native crates.
    #[inline]
    pub const fn collect_sancov_edges(&mut self, yes: bool) {
        self.inner.sancov_edges = yes;
    }

    /// Set whether to capture sancov trace-cmp operands for dictionary injection.
    #[inline]
    pub const fn collect_sancov_trace_cmp(&mut self, yes: bool) {
        self.inner.sancov_trace_cmp = yes;
    }

    /// Set whether to record the failure identity of each call, see
    /// [`RawCallResult::failure_identity`](crate::executors::RawCallResult::failure_identity).
    ///
    /// Steps every instruction while set, so it is only meant for replays of a failure.
    #[inline]
    pub fn collect_failure_identity(&mut self, yes: bool) {
        if let Some(cheatcodes) = &mut self.cheatcodes {
            cheatcodes.failure_trace = yes.then(Default::default);
        }
    }

    /// Set whether recording failure identities is paused, see [`Self::collect_failure_identity`].
    ///
    /// Calls made while paused still skip cheatcodes with effects outside the EVM, but do not step
    /// every instruction and have no identity.
    #[inline]
    pub fn pause_failure_identity(&mut self, yes: bool) {
        if let Some(trace) = self.cheatcodes.as_mut().and_then(|c| c.failure_trace.as_mut()) {
            trace.paused = yes;
        }
    }

    /// Returns whether a call skipped a cheatcode with effects outside the EVM while recording
    /// failure identities, and clears it for the copies of this stack that share it.
    pub fn take_skipped_host_effects(&self) -> bool {
        self.cheatcodes
            .as_ref()
            .and_then(|c| c.failure_trace.as_ref())
            .is_some_and(|trace| trace.take_skipped_host_effects())
    }

    /// Set whether to record the failure provenance of each call, see
    /// [`RawCallResult::failure_provenance`](crate::executors::RawCallResult::failure_provenance).
    ///
    /// Only steps `JUMPI`, `REVERT` and `INVALID` and hashes the site of each call, so it can stay
    /// set during campaigns.
    #[inline]
    pub fn collect_failure_provenance(&mut self, yes: bool) {
        if let Some(cheatcodes) = &mut self.cheatcodes {
            cheatcodes.failure_provenance = yes.then(Default::default);
        }
    }

    /// Set whether to enable call isolation.
    #[inline]
    pub const fn enable_isolation(&mut self, yes: bool) {
        self.inner.enable_isolation = yes;
    }

    /// Set whether calls into fork contracts prefetch the remote state they are about to read.
    #[inline]
    pub const fn fork_prefetch(&mut self, yes: bool) {
        self.inner.fork_prefetch = yes;
    }

    /// Returns additional addresses installed and recognized as cheatcode contracts.
    #[inline]
    pub const fn extra_cheatcode_addresses(&self) -> &'static [Address] {
        self.inner.extra_cheatcode_addresses
    }

    /// Sets additional addresses installed and recognized as cheatcode contracts.
    #[inline]
    pub const fn set_extra_cheatcode_addresses(&mut self, addresses: &'static [Address]) {
        self.inner.extra_cheatcode_addresses = addresses;
    }

    /// Set the CREATE2 deployer address.
    #[inline]
    pub fn set_create2_deployer(&mut self, deployer: Address) {
        self.create2_deployer = deployer;
    }

    /// Set whether to enable the log collector.
    /// - None for no log collection.
    /// - Some(true) for realtime console.log-ing.
    /// - Some(false) for log collection.
    #[inline]
    pub fn collect_logs(&mut self, live_logs: Option<bool>) {
        self.log_collector = live_logs.map(|live_logs| {
            Box::new(if live_logs {
                LogCollector::LiveLogs
            } else {
                LogCollector::Capture { logs: Vec::new() }
            })
        });
    }

    /// Set whether to enable the trace printer.
    #[inline]
    pub fn print(&mut self, yes: bool) {
        self.printer = yes.then(Default::default);
        self.refresh_static_opcode_dispatch();
    }

    /// Set trace data requirements.
    #[inline]
    pub fn tracing_requirements(&mut self, requirements: TraceRequirements) {
        let config = requirements.into_config();
        self.revert_diag = config.is_some().then(RevertDiagnostic::default).map(Into::into);

        if let Some(config) = config {
            match &mut self.tracer {
                Some(tracer) => *tracer.config_mut() = config,
                None => self.tracer = Some(Box::new(TracingInspector::new(config))),
            }
        } else {
            self.tracer = None;
        }
        if requirements.debug_recording() {
            self.debug_recorder.get_or_insert_with(Default::default);
        } else {
            self.debug_recorder = None;
        }
        self.refresh_tracing();
    }

    /// Replaces the tracer, such as with one taken before changing the trace requirements.
    /// Revert diagnostics only annotate trace nodes, so they follow the tracer.
    #[inline]
    pub fn set_tracer(&mut self, tracer: Option<Box<TracingInspector>>) {
        if tracer.is_none() {
            self.revert_diag = None;
        } else if self.revert_diag.is_none() {
            self.revert_diag = Some(Default::default());
        }
        self.tracer = tracer;
        self.refresh_tracing();
    }

    fn refresh_tracing(&mut self) {
        if self.tracer.as_ref().is_some_and(|t| t.config().record_state_diff) {
            self.transient_storage_tracer.get_or_insert_with(Default::default);
        } else {
            self.transient_storage_tracer = None;
        }
        self.refresh_static_opcode_dispatch();
    }

    /// Set whether to enable script execution inspector.
    #[inline]
    pub fn script(&mut self, script_address: Address) {
        self.script_execution_inspector.get_or_insert_with(Default::default).script_address =
            script_address;
        if let Some(cheatcodes) = &mut self.cheatcodes {
            cheatcodes.script_address = Some(script_address);
        }
        self.refresh_static_step_dispatch();
    }

    /// Returns the stack as an evm2 inspector of an execution over `backend`.
    #[inline(always)]
    pub fn as_inspector<'a>(
        &'a mut self,
        backend: &'a mut dyn CheatcodesBackend<FEN>,
    ) -> InspectorStackRefMut<'a, FEN> {
        InspectorStackRefMut {
            cheatcodes: self.cheatcodes.as_deref_mut(),
            inner: &mut self.inner,
            backend,
        }
    }

    /// Collects all the data gathered during inspection into a single struct.
    pub fn collect(self) -> InspectorData<FEN> {
        let Self {
            mut cheatcodes,
            inner:
                InspectorStackInner {
                    chisel_state,
                    mut debug_recorder,
                    line_coverage,
                    edge_coverage,
                    log_collector,
                    tempo_labels,
                    tracer,
                    transient_storage_tracer,
                    revert_diag,
                    reverter,
                    ..
                },
        } = self;

        let trace_diagnostics =
            revert_diag.map(|revert_diag| revert_diag.into_diagnostics()).unwrap_or_default();
        let transient_storage =
            transient_storage_tracer.map(|transient| transient.changes).unwrap_or_default();

        let traces = tracer.map(|tracer| tracer.into_traces()).map(|arena| {
            let ignored = cheatcodes
                .as_mut()
                .map(|cheatcodes| {
                    let mut ignored = std::mem::take(&mut cheatcodes.ignored_traces.ignored);

                    // If the last pause call was not resumed, ignore the rest of the trace
                    if let Some(last_pause_call) = cheatcodes.ignored_traces.last_pause_call {
                        ignored.insert(last_pause_call, (arena.nodes().len(), 0));
                    }

                    ignored
                })
                .unwrap_or_default();

            let mut traces = SparsedTraceArena {
                arena,
                ignored,
                diagnostics: trace_diagnostics,
                transient_storage,
                debug_steps: debug_recorder.as_deref_mut().map(DebugRecorder::finish),
            };
            traces.lift_single_top_level_call();
            traces
        });

        let (edge_coverage, evm_cmp_values) = edge_coverage
            .map(|edge_coverage| {
                let (hitcount, cmp_values) = edge_coverage.into_parts();
                (Some(hitcount), (!cmp_values.is_empty()).then_some(cmp_values))
            })
            .unwrap_or_default();

        InspectorData {
            logs: log_collector.and_then(|logs| logs.into_captured_logs()).unwrap_or_default(),
            labels: {
                let mut labels =
                    cheatcodes.as_ref().map(|c| c.core.labels.clone()).unwrap_or_default();
                if let Some(tempo_labels) = tempo_labels
                    && !tempo_labels.labels.is_empty()
                {
                    Arc::make_mut(&mut labels).extend(tempo_labels.labels);
                }
                labels
            },
            traces,
            line_coverage: line_coverage.map(|line_coverage| line_coverage.finish()),
            edge_coverage,
            evm_cmp_values,
            cheatcodes,
            chisel_state: chisel_state.and_then(|state| state.state),
            reverter,
        }
    }
}

impl<FEN: FoundryEvmNetwork> InspectorStackRefMut<'_, FEN> {
    /// Whether the cheatcodes are active: installed, with a backend to run over.
    #[inline]
    fn cheats_and_backend(
        &mut self,
    ) -> Option<(&mut Cheatcodes<FEN>, &mut dyn CheatcodesBackend<FEN>, &mut InspectorStackInner)>
    {
        let cheats = self.cheatcodes.as_deref_mut()?;
        Some((cheats, &mut *self.backend, &mut *self.inner))
    }

    /// Whether a frame at `depth` runs as an isolated transaction: a top-level frame one level
    /// below the transaction's root at `root`, or a synthetic `deployCode` create rewritten to a
    /// CREATE2 factory call.
    fn isolates(&self, root: u16, depth: u16) -> bool {
        self.inner.enable_isolation
            && !self.inner.in_inner_context
            && (depth == root + 1 || self.inner.synthetic_create_depth == Some(depth))
    }

    /// Converts the result of a CREATE frame redirected to the CREATE2 factory, if `message` is
    /// one, into the result of the CREATE.
    fn finish_create2_redirect(
        &mut self,
        message: &MessageFor<FEN>,
        result: &mut MessageResultFor<FEN>,
    ) {
        if message.kind != MessageKind::Call {
            return;
        }
        let Some(cheats) = self.cheatcodes.as_deref_mut() else { return };
        if cheats.pending_create2_redirects.last().map(|(depth, ..)| *depth) != Some(message.depth)
        {
            return;
        }
        cheats.pending_create2_redirects.pop();

        if result.stop.is_success() {
            match Address::try_from(result.output.as_ref()) {
                Ok(address) => {
                    result.created_address = Some(address);
                    result.output = Bytes::new();
                }
                Err(_) => {
                    result.stop = InstrStop::Revert;
                    result.output = "invalid CREATE2 factory output".into();
                    result.gas = GasTracker::new_with_execution_gas_and_reservoir(
                        message.gas_limit,
                        message.reservoir,
                    );
                    result.created_address = None;
                }
            }
        } else {
            result.created_address = None;
        }
    }

    fn do_call_end(
        &mut self,
        interp: &mut InterpreterFor<'_, '_, FEN>,
        message: &MessageFor<FEN>,
        result: &mut MessageResultFor<FEN>,
    ) {
        let storage_hook_active =
            self.cheatcodes.as_deref().is_some_and(Cheatcodes::is_storage_hook_active);
        if !storage_hook_active && let Some(fuzzer) = &mut self.inner.fuzzer {
            Inspector::<TypesFor<FEN>>::call_end(&mut **fuzzer, interp, message, result);
        }

        let stop = result.stop;
        let backend = Some(&mut *self.backend);
        let cheats = self.cheatcodes.as_deref_mut();
        'inspectors: {
            if let Some(transient) = self.inner.transient_storage_tracer.as_deref_mut() {
                transient.exit_node();
            }
            if let Some(tracer) = &mut self.inner.tracer
                && changed!(
                    result,
                    stop,
                    Inspector::<TypesFor<FEN>>::call_end(&mut **tracer, interp, message, result)
                )
            {
                break 'inspectors;
            }
            if let Some(recorder) = &mut self.inner.debug_recorder {
                Inspector::<TypesFor<FEN>>::call_end(&mut **recorder, interp, message, result);
            }
            if let (Some(cheats), Some(backend)) = (cheats, backend)
                && changed!(result, stop, cheats.call_end_hook(interp, message, result, backend))
            {
                break 'inspectors;
            }
            if let Some(printer) = &mut self.inner.printer
                && changed!(
                    result,
                    stop,
                    Inspector::<TypesFor<FEN>>::call_end(&mut **printer, interp, message, result)
                )
            {
                break 'inspectors;
            }
            if let Some(revert_diag) = &mut self.inner.revert_diag {
                Inspector::<TypesFor<FEN>>::call_end(&mut **revert_diag, interp, message, result);
            }
        }

        // Record first address that reverted the call.
        if stop.is_frame_revert() && self.inner.reverter.is_none() {
            self.inner.reverter = Some(message.destination);
        }
    }

    fn do_create_end(
        &mut self,
        interp: &mut InterpreterFor<'_, '_, FEN>,
        message: &MessageFor<FEN>,
        result: &mut MessageResultFor<FEN>,
    ) {
        if let Some(fuzzer) = &mut self.inner.fuzzer {
            Inspector::<TypesFor<FEN>>::create_end(&mut **fuzzer, interp, message, result);
        }

        let stop = result.stop;
        let backend = Some(&mut *self.backend);
        let cheats = self.cheatcodes.as_deref_mut();
        'inspectors: {
            if let Some(line_coverage) = &mut self.inner.line_coverage
                && changed!(
                    result,
                    stop,
                    Inspector::<TypesFor<FEN>>::create_end(
                        &mut **line_coverage,
                        interp,
                        message,
                        result
                    )
                )
            {
                break 'inspectors;
            }
            if let Some(transient) = self.inner.transient_storage_tracer.as_deref_mut() {
                transient.exit_node();
            }
            if let Some(tracer) = &mut self.inner.tracer
                && changed!(
                    result,
                    stop,
                    Inspector::<TypesFor<FEN>>::create_end(&mut **tracer, interp, message, result)
                )
            {
                break 'inspectors;
            }
            if let Some(recorder) = &mut self.inner.debug_recorder {
                Inspector::<TypesFor<FEN>>::create_end(&mut **recorder, interp, message, result);
            }
            if let (Some(cheats), Some(backend)) = (cheats, backend)
                && changed!(result, stop, cheats.create_end_hook(interp, message, result, backend))
            {
                break 'inspectors;
            }
            if let Some(printer) = &mut self.inner.printer {
                Inspector::<TypesFor<FEN>>::create_end(&mut **printer, interp, message, result);
            }
        }
        // Sees the code the create finally deploys.
        if let Some(edge_coverage) = &mut self.inner.edge_coverage {
            Inspector::<TypesFor<FEN>>::create_end(&mut **edge_coverage, interp, message, result);
        }
    }

    /// Executes `message` on a frame EVM with the spec and chain ID requested while the
    /// transaction is in flight, if they differ from the running EVM's.
    ///
    /// evm2 fixes the spec and chain ID of a running EVM, so a change deferred by an in-flight
    /// operation, such as `vm.chainId` or a fork switch, or requested by `vm.setEvmVersion`,
    /// moves new frames onto a frame EVM built with it while the running frames keep theirs, so the
    /// change applies to the frames started after it. The message's hooks run on the frame EVM.
    ///
    /// Cheatcode calls run on the running EVM: they execute no code, and the cheatcodes that read
    /// or change the environment act on the running EVM and the in-flight request.
    fn env_handoff(
        &mut self,
        interp: &mut InterpreterFor<'_, '_, FEN>,
        message: &mut MessageFor<FEN>,
    ) -> Option<MessageResultFor<FEN>> {
        if message.destination == CHEATCODE_ADDRESS
            || self.inner.extra_cheatcode_addresses.contains(&message.destination)
        {
            return None;
        }
        let backend = &mut *self.backend;
        let pending =
            backend.backend().lifecycle().pending_env().map(|env| (env.spec, env.chain_id()));
        let requested = self.cheatcodes.as_deref().and_then(|cheats| cheats.execution_evm_version);
        if pending.is_none() && requested.is_none() {
            return None;
        }
        let running = evm_env(interp.host());
        // Same precedence as the next transaction's environment: `vm.setEvmVersion` overrides
        // the pending spec.
        let (pending_spec, chain_id) = pending.unwrap_or((running.spec, running.chain_id()));
        let spec = requested.unwrap_or(pending_spec);
        if spec == running.spec && chain_id == running.chain_id() {
            return None;
        }
        let mut env = EvmFactoryFor::<FEN>::default().env_with_spec(running, spec);
        env.version.chain_id = chain_id;
        // The frame EVM's hooks see an interpreter for the message, so the step that started it
        // ends here, with the caller's.
        if let Some(recorder) = self.inner.debug_recorder.as_deref_mut() {
            recorder.end_step_before_frame(interp);
        }
        // The frame EVM's hooks see their own interpreter, not the caller's memory the input of
        // a call instruction's message is a range of.
        message.input = message.input.to_bytes(interp.memory()).into();
        // The new root interpreter describes the message itself, so preserve the code issuing a
        // CREATE or a call into the CREATE2 deployer.
        let issues_create = message.kind.is_create()
            || self
                .cheatcodes
                .as_deref()
                .is_some_and(|cheats| cheats.is_create2_deployer(message.code_address));
        let creator = (issues_create && interp.message().depth < message.depth)
            .then_some(interp.message().code_address);
        let previous_creator = self
            .cheatcodes
            .as_deref_mut()
            .map(|cheats| mem::replace(&mut cheats.env_handoff_creator, creator));
        let evm = interp.host();
        let cheatcodes = self.cheatcodes.as_deref_mut();
        let result = self.inner.execute_on_frame_evm(cheatcodes, backend, evm, env, message);
        if let Some((cheats, previous)) = self.cheatcodes.as_deref_mut().zip(previous_creator) {
            cheats.env_handoff_creator = previous;
        }
        match result {
            Ok(result) => {
                // evm2 runs the end hooks right after this hook returns a result.
                self.inner.env_handoff_ended = true;
                Some(result)
            }
            Err(error) => {
                interp.fail(error);
                Some(message_result(message, InstrStop::Revert, Bytes::new()))
            }
        }
    }

    /// Executes `message`, a top-level call or create of the running transaction, as a separate
    /// nested transaction, for precise gas accounting and transaction state changes.
    ///
    /// The nested transaction runs with a zero base fee and without fee charges, with the
    /// message's gas plus the transaction's intrinsic gas. Its state changes are merged into the
    /// running transaction as journaled writes, unless a cheatcode replaced the running state
    /// inside it, such as a state snapshot restoration or a fork switch, in which case the
    /// running transaction adopts the nested EVM's whole state.
    ///
    /// `precharged_state` is the account-creation state gas the CALL or CREATE opcode that created
    /// `message` already charged. It is credited as far as the nested transaction charges it again
    /// at its top level, which can differ when a prank or broadcast changed the destination.
    fn transact_inner(
        &mut self,
        interp: &mut InterpreterFor<'_, '_, FEN>,
        message: &MessageFor<FEN>,
        precharged_state: u64,
    ) -> MessageResultFor<FEN> {
        let precharged_state = if precharged_state == 0 {
            0
        } else {
            precharged_state.min(account_creation_state_gas::<FEN>(interp, message))
        };
        let tx_origin = interp.host().tx_env().origin;
        let is_create = matches!(message.kind, MessageKind::Create | MessageKind::Create2);
        let kind = if is_create { TxKind::Create } else { TxKind::Call(message.destination) };
        let input = message.input.to_bytes(interp.memory());
        let evm = interp.host();
        let version = *evm.version();

        // Access lists do not exist before Berlin, including in isolated transactions.
        let access_list = self
            .cheatcodes
            .as_deref()
            .filter(|_| evm.spec_id() >= evm2::SpecId::BERLIN)
            .and_then(|cheats| cheats.core.access_list.clone());
        let (al_accounts, al_keys) = access_list.as_ref().map_or((0, 0), |list| {
            (list.len() as u64, list.iter().map(|item| item.storage_keys.len() as u64).sum())
        });
        let (intrinsic, floor) = intrinsic_and_floor_gas(
            &version,
            message.caller,
            kind,
            &input,
            al_accounts,
            al_keys,
            message.value,
        );

        // Preserve the frame's regular gas and reservoir across the synthetic transaction
        // boundary, funding the precharged state gas from the reservoir. Raising the limit to an
        // EIP-7623 calldata floor above the frame's gas would give the frame more gas than it was
        // forwarded, so the nested transaction skips the floor, and the floor is charged to the
        // frame below.
        let mut env = evm_env(evm);
        let outer_env = env;
        let regular_limit = message.gas_limit.saturating_add(intrinsic);
        let mut gas_limit = regular_limit;
        if version.feature(EvmFeatures::EIP8037) {
            env.version.tx_gas_limit_cap = regular_limit;
            gas_limit =
                gas_limit.saturating_add(message.reservoir).saturating_add(precharged_state);
        }
        let skip_floor = floor > regular_limit;
        if skip_floor {
            env.set_feature(EvmFeatures::EIP7623, false);
        }
        if version.feature(EvmFeatures::BLOCK_GAS_LIMIT_CHECK) {
            gas_limit = gas_limit.min(env.block.gas_limit.saturating_to());
        }
        // The root keeps its depth in the surrounding trace, with a fresh call-depth budget.
        env.initial_call_depth = message.depth;
        let outer_basefee = env.block.basefee;
        env.block.basefee = U256::ZERO;
        env.set_feature(EvmFeatures::FEE_CHARGE, false);
        // A call without a fee charge skips the sender balance check, so an
        // underfunded value transfer fails in the call and keeps the nonce increment. An
        // underfunded create keeps the check, which leaves the nonce unchanged.
        if !is_create {
            env.set_feature(EvmFeatures::BALANCE_CHECK, false);
            env.set_feature(EvmFeatures::BALANCE_TOP_UP, false);
        }

        let nonce = evm
            .state_mut()
            .account_info_untracked(&message.caller)
            .ok()
            .flatten()
            .map_or(0, |account| account.nonce);
        let mut request = TransactionRequestFor::<FEN>::default()
            .with_from(message.caller)
            .with_kind(kind)
            .with_input(input)
            .with_value(message.value)
            .with_nonce(nonce)
            .with_chain_id(env.chain_id())
            .with_gas_limit(gas_limit);
        if evm.spec_id() < evm2::SpecId::LONDON {
            request.set_gas_price(0);
        } else {
            request.set_max_fee_per_gas(0);
            request.set_max_priority_fee_per_gas(0);
        }
        if let Some(access_list) = access_list.clone() {
            request.set_access_list(access_list);
        }
        // A transaction that did not execute leaves the frame's reservoir untouched.
        let not_executed = |output: Bytes| {
            let mut outcome = message_result(message, InstrStop::Revert, output);
            outcome.gas = GasTracker::new_with_execution_gas_and_reservoir(
                message.gas_limit,
                message.reservoir,
            );
            outcome
        };
        let tx = match TypesFor::<FEN>::tx_from_request(request) {
            Ok(tx) => tx,
            Err(err) => return not_executed(err.to_string().into_bytes().into()),
        };
        env.initial_call_depth -= TypesFor::<FEN>::tx_call_depth_offset(&tx);

        let backend = &mut *self.backend;
        let source_fork = backend.backend().active_fork_id();
        let epoch = self.cheatcodes.as_deref().map(|cheats| cheats.state_epoch);
        let fork_epoch = self.cheatcodes.as_deref().map(|cheats| cheats.fork_epoch);
        TypesFor::<FEN>::sync_transaction(evm);
        let mut child = backend.backend().lifecycle().nested_evm(evm, &tx, Some(env), None);
        // The nested transaction continues the running one's network extension state, such as
        // Monad's reserve balance context and tracker.
        *child.ext_mut() = evm.ext().clone();
        child.ext_mut().set_preserve_transaction_state(true);
        // Accounts the running transaction holds created stay created in the nested one, so that
        // EIP-6780 SELFDESTRUCT still deletes them, and keep the storage it holds for them. A
        // revert past a fork switch can drop the mark the switch restored, so the accounts the
        // switch resumed created stay created too. Only accounts the running transaction loaded
        // are checked, so checking loads no others.
        let resumed =
            backend.backend().lifecycle().resumed_created().copied().collect::<AddressSet>();
        let state = evm.state_mut();
        let loaded = loaded_slots(state);
        let held = loaded
            .iter()
            .map(|(address, _)| *address)
            .filter(|address| {
                resumed.contains(address)
                    || state.account(address).is_ok_and(|account| account.is_created())
            })
            .collect::<AddressSet>();
        for address in &held {
            match child.state_mut().account(address) {
                Ok(mut account) => {
                    if account.exists() {
                        account.mark_created();
                    }
                }
                Err(_) => return not_executed(Bytes::new()),
            }
        }

        // The nested transaction reads the running transaction's origin, cheatcodes route
        // environment changes through their opcode overrides while isolated, and fork revert
        // diagnostics compare against the nested transaction's target.
        let origin = self
            .cheatcodes
            .as_deref()
            .and_then(|cheats| cheats.origin_override)
            .unwrap_or(tx_origin);
        let previous_cheats = self.cheatcodes.as_deref_mut().map(|cheats| {
            let previous = cheats.origin_override.take();
            cheats.in_isolation_context = true;
            cheats.isolation_env = Some(outer_env);
            cheats.isolation_loaded = loaded;
            let root_call_target = mem::replace(
                &mut cheats.root_call_target,
                (!is_create).then_some(message.destination),
            );
            let tx_warm_addresses = mem::replace(
                &mut cheats.tx_warm_addresses,
                tx_warm_addresses(&env, access_list.as_ref()),
            );
            (previous, root_call_target, tx_warm_addresses)
        });
        let previous_inner = self.inner.enter_inner_context(InnerRoot {
            depth: message.depth,
            caller: message.caller,
            origin: (origin != message.caller).then_some(origin),
            observe: false,
        });
        let create2_redirects =
            self.cheatcodes.as_deref().map_or(0, |cheats| cheats.pending_create2_redirects.len());
        // The nested transaction has its own journal.
        let snapshot_restores =
            self.cheatcodes.as_deref_mut().map(|cheats| mem::take(&mut cheats.snapshot_restores));

        let previous_source_fork =
            self.inner.isolated_source_fork.replace((source_fork, fork_epoch));
        // Taking warmth needs a mutable backend, which clones a borrowed one, so only take it
        // when there is any.
        let persistent_warmth = if backend.backend().lifecycle().has_persistent_warmth() {
            backend.backend_mut().take_persistent_warmth()
        } else {
            Vec::new()
        };
        // The accounts the call self-destructs keep their state until the running transaction ends,
        // unless the call replaces the running state, such as by switching forks.
        let outer_destructs = self.inner.executed_destructs.replace(AddressMap::default());
        child.set_inspector(InspectorStackRefMut {
            cheatcodes: self.cheatcodes.as_deref_mut(),
            inner: &mut *self.inner,
            backend: &mut *backend,
        });
        let executed = child.transact(&tx).map(|executed| executed.detach());
        // SAFETY: The nested EVM runs over the lifecycle's owned databases.
        let mut child = unsafe { release_inspector(child) };
        let destructed = mem::replace(&mut self.inner.executed_destructs, outer_destructs);
        self.inner.isolated_source_fork = previous_source_fork;
        if !persistent_warmth.is_empty() {
            backend.backend_mut().restore_persistent_warmth(persistent_warmth);
        }
        let switch_warmth = self.inner.isolated_switch_warmth.take();

        self.inner.exit_inner_context(previous_inner);
        if let Some(cheats) = self.cheatcodes.as_deref_mut() {
            cheats.pending_create2_redirects.truncate(create2_redirects);
        }
        // A snapshot restoration that survived the nested transaction replaced its state.
        let restored = self.cheatcodes.as_deref_mut().zip(snapshot_restores).is_some_and(
            |(cheats, restores)| mem::replace(&mut cheats.snapshot_restores, restores).kept(),
        );
        let isolation_loaded = self
            .cheatcodes
            .as_deref_mut()
            .map(|cheats| mem::take(&mut cheats.isolation_loaded))
            .unwrap_or_default();
        if let (Some(cheats), Some((previous, root_call_target, tx_warm_addresses))) =
            (self.cheatcodes.as_deref_mut(), previous_cheats)
        {
            cheats.tx_warm_addresses = tx_warm_addresses;
            cheats.origin_override = previous;
            cheats.in_isolation_context = false;
            cheats.isolation_env = None;
            cheats.root_call_target = root_call_target;
            // The running transaction only loads what is still warm of the nested one, so not the
            // slots that only reverted calls accessed.
            cheats.unrepeatable |= executed.as_ref().map_or(true, |executed| {
                executed
                    .pending_state
                    .account_changes()
                    .any(|account| account.storage.slots.values().any(|slot| !slot.is_warm))
            });
        }

        // Other errors, such as a nonce overflow, also reject transactions without value. Custom
        // handlers report their payment rejections as external errors.
        if let Err(err @ (HandlerError::InsufficientFunds { .. } | HandlerError::External(_))) =
            &executed
            && let Some(cheats) = self.cheatcodes.as_deref_mut()
        {
            cheats.record_payment_failure(message, err);
        }
        let executed = match executed {
            Ok(executed) => executed,
            // An underfunded create fails in its frame, without a nonce increment,
            // after its transaction paid the intrinsic gas.
            Err(HandlerError::InsufficientFunds { .. }) if is_create => {
                let mut outcome = not_executed(Bytes::new());
                if outcome.gas.spend(intrinsic.max(floor)).is_err() {
                    outcome.gas.spend_all();
                }
                return outcome;
            }
            // A failed fork read, such as an endpoint error, stops the running transaction as it
            // would without isolation, instead of becoming a revert the caller can handle.
            Err(HandlerError::Database(error)) if error.is_fatal() => {
                let _ = interp.fail(error);
                return not_executed(Bytes::new());
            }
            // Should we match, encode and propagate error as a revert reason?
            Err(_) => return not_executed(Bytes::new()),
        };
        let mut result = executed.result;
        if skip_floor {
            result.floor_gas = floor;
        }
        let fork_changed = backend.backend().active_fork_id() != source_fork;
        let replaced = restored
            || fork_changed
            || epoch != self.cheatcodes.as_deref().map(|cheats| cheats.state_epoch);
        // Accounts the running transaction holds cold, such as after `vm.cool` or a static call
        // cooled them, stay cold. Accounts it no longer holds, such as after a snapshot revert,
        // are imported warm.
        let state = evm.state_mut();
        let loaded = state.loaded_accounts().map(|(address, _)| *address).collect::<Vec<_>>();
        let cold = loaded
            .into_iter()
            .filter(|address| !state.account(address).is_ok_and(|account| account.is_warm()))
            .collect::<AddressSet>();
        let merged = if replaced {
            // Across another state replacement the running transaction keeps its warmth, and the
            // nested transaction's on success. A restored snapshot keeps the
            // running transaction's base warmth, a fork switch brings the nested transaction's
            // warmth, and a switch back to the starting fork keeps both.
            let warmth = if restored {
                Some(evm.state().prewarm_set().clone())
            } else if fork_changed {
                switch_warmth.map(|(warmth, _)| warmth)
            } else if let Some((_, accessed)) = switch_warmth {
                let mut warmth = warm_set(evm.state_mut());
                for (address, slots) in accessed {
                    warmth.warm_storage(&address, slots);
                }
                Some(warmth)
            } else {
                Some(warm_set(evm.state_mut()))
            };
            let warm =
                result.status.then(|| nested_warmth(child.state_mut(), &executed.pending_state));
            // Isolated calls never change the running transaction's transient storage.
            let transient = take_transient(evm.state_mut());
            child.overlay_db_mut().commit_pending(&executed.pending_state);
            // SAFETY: The nested EVM runs over the lifecycle's owned databases.
            unsafe { backend.backend().lifecycle().end_frame_evm(evm, child) };
            // The new state does not know what the running transaction loaded before the call.
            if !isolation_loaded.is_empty() {
                backend.backend_mut().record_loaded(isolation_loaded);
            }
            put_transient(evm.state_mut(), transient);
            if let Some(warmth) = warmth {
                *evm.state_mut().prewarm_set_mut() = warmth;
            } else if fork_changed && !restored {
                // Persistent slots the call had warmed when it switched forks stay warm after it
                // fails, without their accounts.
                let slots = backend.backend().lifecycle().switch_slots().clone();
                for (address, keys) in slots {
                    for key in keys {
                        let _ =
                            evm.state_mut().storage_slot(&address, key).map(|mut slot| slot.warm());
                    }
                }
            }
            // The new transaction overlay does not know which accounts the running transaction
            // holds created: the ones the call's state held created, a created account the call
            // self-destructed being kept until the running transaction ends, and the ones the
            // last fork switch resumed created. The ones held created before the call stay
            // created after a failed call that kept the running context, but not after one that
            // left it or restored a snapshot, whose state replaced them. Without the mark, a later
            // isolated call that loads them would merge them as new and wipe their storage. Its
            // database already holds their storage.
            let kept_context = !restored
                && fork_epoch == self.cheatcodes.as_deref().map(|cheats| cheats.fork_epoch);
            let created = executed
                .pending_state
                .account_changes()
                .filter(|change| {
                    change.created && (change.current.is_some() || change.selfdestructed)
                })
                .map(|change| change.address)
                .chain(backend.backend().lifecycle().resumed_created().copied())
                .chain(held.into_iter().filter(|_| kept_context))
                .collect::<AddressSet>();
            for address in &created {
                if let Ok(mut account) = evm.state_mut().account(address)
                    && account.exists()
                {
                    account.mark_created();
                }
            }
            // Unless the call switched forks, the running transaction's state stays in place: it
            // keeps the warmth it had, except for accounts it holds cold.
            let keeps_cold = restored || !fork_changed;
            if keeps_cold {
                for address in &cold {
                    evm.state_mut().set_account_warm(address, false);
                }
            }
            let cold = if keeps_cold { cold } else { AddressSet::default() };
            warm.is_none_or(|warm| {
                warm_nested(evm.state_mut(), &executed.pending_state, warm, &cold).is_ok()
            })
        } else {
            let merged = merge_pending_changes(
                evm.state_mut(),
                &executed.pending_state,
                destructed.unwrap_or_default(),
                |_| true,
                None,
            )
            .and_then(|()| {
                let warm = nested_warmth(child.state_mut(), &executed.pending_state);
                warm_nested(evm.state_mut(), &executed.pending_state, warm, &cold)
            })
            .is_ok();
            // Keep cheatcode block changes and network extension state from the nested EVM.
            evm.set_block(*child.block());
            evm.ext_mut().replace_while_executing(child.ext().clone());
            merged
        };
        // The running transaction continues from the nested one's derived state, rebased onto
        // the merged state.
        evm.ext_mut().set_preserve_transaction_state(false);
        TypesFor::<FEN>::refresh_transaction(evm);
        let mut block = *evm.block();
        block.basefee = outer_basefee;
        evm.set_block(block);

        // A failed transaction refunds its account-creation state gas, as the outer opcode does.
        let precharged_state = precharged_state.min(result.state_gas_spent());
        if let Some(cheats) = self.cheatcodes.as_deref_mut() {
            cheats
                .gas_metering
                .set_isolated_snapshot_gas_used(result.tx_gas_used(), precharged_state);
        }

        // The transaction also pays its intrinsic gas and calldata floor, which can exceed the
        // gas forwarded to the frame. The frame then consumes its whole regular budget, as on an
        // exceptional halt.
        let mut gas =
            GasTracker::new_with_execution_gas_and_reservoir(message.gas_limit, message.reservoir);
        if gas.spend_state(result.state_gas_spent() - precharged_state).is_err()
            || gas.spend(result.execution_gas_spent()).is_err()
        {
            gas.spend_all();
        }
        let mut stop = result.stop;
        if !merged {
            stop = InstrStop::Revert;
        } else if result.status {
            gas.record_refund(result.final_refunded() as i64);
        }

        // Pre-computed address for `expectRevert` reverter checks on reverted creates.
        let created_address = result
            .created_address
            .or_else(|| (is_create && stop.is_frame_revert()).then_some(message.destination));
        let mut outcome = message_result::<_, _>(message, stop, result.output);
        outcome.gas = gas;
        outcome.created_address = created_address;
        outcome
    }

    /// Invoked at the beginning of a new top-level frame, at the EVM's initial call depth.
    fn top_level_frame_start(&mut self, interp: &mut InterpreterFor<'_, '_, FEN>) {
        warm_arbitrum_system_contract::<FEN>(interp);
        warm_hyperevm_read_precompiles::<FEN>(interp);
        // A transaction that ended with an error skipped the end hooks that pop the suspended
        // steps; keep only the entry this frame's message just pushed.
        let stale = self.inner.suspended_stepped.len().saturating_sub(1);
        self.inner.suspended_stepped.drain(..stale);
        if let Some(cheatcodes) = &mut self.cheatcodes {
            cheatcodes.root_depth = usize::from(interp.host().initial_call_depth());
            // Transactions run from the test or script carry no access list.
            cheatcodes.tx_warm_addresses = tx_warm_addresses(&evm_env(interp.host()), None);
            cheatcodes.clear_storage_hook_mapping_slots();
            cheatcodes.snapshot_restores = SnapshotRestores::default();
            // A transaction that ended with an error did not drop its persistent writes.
            cheatcodes.persistent_writes.clear();
            cheatcodes.persistent_write_snapshots.clear();
        }
    }

    /// Captures the accounts a nested transaction self-destructed, including the ones it created,
    /// when its root frame ends, before the transaction destroys them. See
    /// [`destructed_accounts`].
    fn capture_executed_destructs(&mut self, interp: &mut InterpreterFor<'_, '_, FEN>) {
        if let Some(destructs) = &mut self.inner.executed_destructs {
            match destructed_accounts(interp.host().state_mut()) {
                Ok(captured) => *destructs = captured,
                Err(err) => {
                    let _ = interp.fail(err);
                }
            }
        }
    }

    /// Captures the warmth of an isolated call whose root frame succeeded on another fork than it
    /// started on, before its transaction ends and clears it.
    fn capture_switch_warmth(
        &mut self,
        interp: &mut InterpreterFor<'_, '_, FEN>,
        result: &MessageResultFor<FEN>,
    ) {
        let backend = &*self.backend;
        let switched = self.inner.isolated_source_fork.is_some_and(|(source, epoch)| {
            backend.backend().active_fork_id() != source
                || epoch != self.cheatcodes.as_deref().map(|cheats| cheats.fork_epoch)
        });
        self.inner.isolated_switch_warmth = (switched && result.is_success()).then(|| {
            let state = interp.host().state_mut();
            let mut accessed = backend.backend().lifecycle().active().carried_warmth().clone();
            for (address, slots) in warm_accounts(state) {
                accessed.entry(address).or_default().extend(slots);
            }
            (warm_set(state), accessed)
        });
    }

    /// Handles the root frame of a nested transaction, returning whether `message` is one that
    /// skips the inspectors' hooks.
    fn start_inner_root(
        &mut self,
        interp: &mut InterpreterFor<'_, '_, FEN>,
        message: &mut MessageFor<FEN>,
    ) -> bool {
        let Some(root) = self.inner.pending_inner_root.take_if(|root| {
            message.depth == root.depth + u16::from(root.observe) && root.caller == message.caller
        }) else {
            return false;
        };
        warm_arbitrum_system_contract::<FEN>(interp);
        warm_hyperevm_read_precompiles::<FEN>(interp);
        if let Some(origin) = root.origin {
            interp.host().tx_env_mut().origin = origin;
        }
        if !root.observe
            && !matches!(message.kind, MessageKind::Create | MessageKind::Create2)
            && let Some(cheatcodes) = self.cheatcodes.as_deref()
        {
            // Transaction messages use the original target, so resolve function mocks here too.
            apply_mocked_function(cheatcodes, interp, message);
        }
        !root.observe
    }

    // We take extra care in optimizing `step` and `step_end`, as they're are likely the most
    // hot functions in all of Foundry.

    #[inline(always)]
    fn step_inlined(&mut self, interp: &mut InterpreterFor<'_, '_, FEN>) {
        #[cfg(test)]
        if interp.opcode() == op::JUMPDEST
            && let Some(gate) = &self.inner.early_exit_test_gate
            && interp.pc() == gate.target_pc
            && !gate.notified.swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            let _ = gate.entered.send(());
            let _ = gate
                .release
                .lock()
                .expect("early-exit test gate lock poisoned")
                .recv_timeout(std::time::Duration::from_secs(1));
        }

        // Other inspectors may step every opcode; only the poll opcodes count as polls.
        if let Some(cancellation) = &self.inner.execution_cancellation
            && CANCELLATION_POLL_OPCODES.contains(interp.opcode())
        {
            let poll_deadline = self.inner.cancellation_poll_counter == 0;
            self.inner.cancellation_poll_counter =
                (self.inner.cancellation_poll_counter + 1) % DEADLINE_POLL_INTERVAL;
            if poll_deadline {
                // Reading the clock makes a call, which the other polls must not pay a frame for.
                return self.step_at_deadline_poll(interp);
            }
            if cancellation.should_stop(false) {
                return self.cancel_execution(interp);
            }
        }
        self.step_hooks(interp);
    }

    /// Polls the cancellation and its deadline, then runs the step hooks.
    #[cold]
    #[inline(never)]
    fn step_at_deadline_poll(&mut self, interp: &mut InterpreterFor<'_, '_, FEN>) {
        if self.inner.execution_cancellation.as_ref().is_some_and(|c| c.should_stop(true)) {
            return self.cancel_execution(interp);
        }
        self.step_hooks(interp);
    }

    /// Stops the frame because the execution was cancelled.
    #[cold]
    #[inline(never)]
    fn cancel_execution(&mut self, interp: &mut InterpreterFor<'_, '_, FEN>) {
        self.inner.execution_cancelled = true;
        if let Some(line_coverage) = self.line_coverage() {
            line_coverage.stop_before(interp);
        }
        interp.set_stop(InstrStop::Stop);
    }

    /// Runs the step hooks of the inspectors that step the instruction, if any does.
    ///
    /// The frame steps the union of every inspector's opcodes and the cancellation poll's, so the
    /// instructions stepped only for the poll return from here without a call.
    #[inline(always)]
    fn step_hooks(&mut self, interp: &mut InterpreterFor<'_, '_, FEN>) {
        let opcode = interp.opcode();
        if self.inner.hooked_steps.contains(opcode) {
            // Most `JUMPDEST`s and `JUMPI`s that line coverage steps reach only its hook. This
            // mirrors what `step_hooks_slow` does for such an opcode. While a storage hook can run,
            // the cheatcodes step every opcode, so none of them comes here.
            let inner = &mut *self.inner;
            if !inner.line_coverage_slow_steps.contains(opcode)
                && let Some(line_coverage) = inner.line_coverage.as_deref_mut()
            {
                inner.stepped = 0;
                return Inspector::<TypesFor<FEN>>::step(line_coverage, interp);
            }
            return self.step_hooks_slow(interp);
        }
        self.inner.stepped = 0;
    }

    /// Runs the step hooks of the inspectors that step the instruction.
    ///
    /// The line coverage fast path in [`Self::step_hooks`] mirrors this for the opcodes that only
    /// line coverage steps, so work added here for those opcodes must be added there too.
    #[inline(never)]
    fn step_hooks_slow(&mut self, interp: &mut InterpreterFor<'_, '_, FEN>) {
        // Most instructions stepped for the cheatcodes skip the other inspectors.
        let inner = &mut *self.inner;
        let static_stepped = inner.static_steps.contains(interp.opcode());
        let cheat_stepped = inner.cheat_steps.contains(interp.opcode());
        let static_end_stepped = inner.static_end_steps.contains(interp.opcode());
        inner.stepped = if static_end_stepped { STEPPED_STATIC } else { 0 }
            | if cheat_stepped { STEPPED_CHEAT } else { 0 };
        if static_stepped {
            let storage_hook_active =
                self.cheatcodes.as_deref().is_some_and(Cheatcodes::is_storage_hook_active);
            if !storage_hook_active {
                call_inspectors!(
                    [
                        // These are sorted in definition order.
                        &mut inner.edge_coverage,
                        &mut inner.line_coverage,
                    ],
                    |inspector| Inspector::<TypesFor<FEN>>::step(&mut **inspector, interp),
                );
            }
            // An inspector with a `step_end` hook steps only the opcodes its `step_end` runs at,
            // so that each `step` is paired.
            if static_end_stepped {
                call_inspectors!(
                    [
                        // These are sorted in definition order. Chisel dumps the running
                        // transaction, not a nested one such as `vm.executeTransaction`'s.
                        inner.chisel_state.as_mut().filter(|_| !inner.in_inner_context),
                        &mut inner.printer,
                        &mut inner.revert_diag,
                        &mut inner.script_execution_inspector,
                        &mut inner.tracer,
                        &mut inner.debug_recorder,
                    ],
                    |inspector| Inspector::<TypesFor<FEN>>::step(&mut **inspector, interp),
                );
                if let Some(tracer) = inner.tracer.as_deref()
                    && let Some(transient) = inner.transient_storage_tracer.as_deref_mut()
                {
                    transient.start_step(interp, tracer);
                }
            } else if let Some(script) = inner.script_execution_inspector.as_deref_mut() {
                Inspector::<TypesFor<FEN>>::step(script, interp);
            }
        }

        // Other inspectors may step instructions the cheatcodes do not.
        if cheat_stepped {
            if let Some((cheats, backend, _)) = self.cheats_and_backend() {
                crate::utils::cold_path();
                cheats.step_hook(interp, backend);
            }
        } else if self.inner.cheat_records_branches
            && interp.opcode() == op::JUMPI
            && let Some(cheats) = self.cheatcodes.as_deref_mut()
        {
            cheats.record_branch(interp);
        }

        // evm2 skips `step_end` if an inspector halted the frame in `step`. Only a stack with step
        // inspectors can hold a recorder, so other stacks skip the check.
        if static_end_stepped
            && let Some(recorder) = self.inner.debug_recorder.as_deref_mut()
            && interp.result().is_err()
        {
            recorder.end_step_not_run();
        }
    }

    #[inline(always)]
    fn step_end_inlined(&mut self, interp: &mut InterpreterFor<'_, '_, FEN>) {
        if self.inner.stepped != 0 {
            self.step_end_hooks(interp);
        }
    }

    /// Runs the step end hooks of the inspectors that stepped the instruction.
    #[inline(never)]
    fn step_end_hooks(&mut self, interp: &mut InterpreterFor<'_, '_, FEN>) {
        let inner = &mut *self.inner;
        if inner.stepped & STEPPED_STATIC != 0 {
            call_inspectors!(
                [
                    // These are sorted in definition order.
                    inner.chisel_state.as_mut().filter(|_| !inner.in_inner_context),
                    &mut inner.printer,
                    &mut inner.revert_diag,
                    &mut inner.tracer,
                    &mut inner.debug_recorder,
                ],
                |inspector| Inspector::<TypesFor<FEN>>::step_end(&mut **inspector, interp),
            );
            if let Some(transient) = inner.transient_storage_tracer.as_deref_mut() {
                transient.end_step(interp);
            }
        }

        if self.inner.stepped & STEPPED_CHEAT != 0
            && let Some((cheats, backend, inner)) = self.cheats_and_backend()
        {
            crate::utils::cold_path();
            let ran = interp.result().is_ok();
            cheats.step_end_hook(interp, backend, inner);
            // A failed `expectEmit` or storage hook stops the frame after the instruction, when
            // the interpreter is already at the next one.
            if ran
                && interp.result().is_err()
                && let Some(line_coverage) = self.line_coverage()
            {
                line_coverage.stop_before(interp);
            }
        }
    }

    /// Returns the line coverage inspector if it covers the running frame, which it does not for
    /// the frames that a storage hook runs.
    fn line_coverage(&mut self) -> Option<&mut LineCoverageCollector> {
        let storage_hook_active =
            self.cheatcodes.as_deref().is_some_and(Cheatcodes::is_storage_hook_active);
        self.inner.line_coverage.as_deref_mut().filter(|_| !storage_hook_active)
    }

    /// Reads the opcodes the cheatcodes and the other step inspectors step again.
    fn refresh_cheat_steps(&mut self) {
        let cheats = self.cheatcodes.as_deref();
        let hook_steps = cheats.map_or(OpcodeSet::EMPTY, Cheatcodes::hook_steps);
        let records_branches = !hook_steps.contains(op::JUMPI)
            && cheats.is_some_and(|cheats| cheats.failure_provenance.is_some());
        let inner = &mut *self.inner;
        inner.cheat_steps = hook_steps;
        inner.cheat_records_branches = records_branches;
        let (static_steps, static_end_steps, line_coverage_only) = inner.static_steps::<FEN>();
        (inner.static_steps, inner.static_end_steps) = (static_steps, static_end_steps);
        inner.hooked_steps = hook_steps.union(inner.static_steps);
        let mut slow_steps = hook_steps.union(inner.static_end_steps);
        if records_branches {
            inner.hooked_steps.insert(op::JUMPI);
            slow_steps.insert(op::JUMPI);
        }
        inner.line_coverage_slow_steps =
            if line_coverage_only { slow_steps } else { OpcodeSet::ALL };
    }

    /// Saves which hooks stepped the instruction that makes a message, before the frames of the
    /// message overwrite it. [`Self::restore_cheat_stepped`] takes it back when the message ends.
    #[inline]
    fn suspend_stepped(&mut self) {
        let inner = &mut *self.inner;
        inner.suspended_stepped.push(inner.stepped);
    }

    /// Refreshes the stepped opcodes after a message's end hooks finish mutating the inspectors'
    /// state, and restores which hooks stepped the instruction that made the message.
    ///
    /// The static hooks are paired: the instruction's `step_end` runs them only if its `step`
    /// did. The message can change the cheatcode state, so the cheatcode `step_end` hook runs
    /// whenever the cheatcodes step any instruction.
    fn restore_cheat_stepped(&mut self) {
        self.refresh_cheat_steps();
        let inner = &mut *self.inner;
        let suspended = inner.suspended_stepped.pop().unwrap_or_default();
        inner.stepped = (suspended & STEPPED_STATIC)
            | if inner.cheat_steps == OpcodeSet::EMPTY { 0 } else { STEPPED_CHEAT };
    }

    /// Rewrites a CREATE frame into a call to the CREATE2 factory if the cheatcodes request it.
    ///
    /// Returns whether the frame was rewritten. If the factory is missing or invalid, the error is
    /// returned by the create hook after the other inspectors observed the frame.
    fn redirect_create2(
        &mut self,
        interp: &mut InterpreterFor<'_, '_, FEN>,
        message: &mut MessageFor<FEN>,
    ) -> bool {
        let depth = usize::from(message.depth);
        if !self
            .cheatcodes
            .as_deref_mut()
            .is_some_and(|cheats| cheats.should_use_create2_factory(depth, message))
        {
            return false;
        }

        // The default factory runtime forwards CALLVALUE into CREATE2, so payable deploys are
        // supported on both the explicit `new C{salt, value}` path and the `--batch` path.
        let salt = match message.kind {
            MessageKind::Create2 => message.salt.into(),
            // --batch: process_salt (random per run) + counter make each deploy unique.
            // The nonce is from the EVM frame caller (script contract), not the EOA.
            MessageKind::Create => {
                if !self.inner.batch_rewrite_warned {
                    let _ = sh_warn!(
                        "--batch rewrites CREATE → CREATE2 via the Arachnid factory; \
                         deployed addresses follow the CREATE2 formula and constructor \
                         msg.sender is the factory, not the EOA."
                    );
                    self.inner.batch_rewrite_warned = true;
                }
                let chain_id = interp.host().version().chain_id;
                let Ok(Some(account)) =
                    interp.host().state_mut().account_info_untracked(&message.caller)
                else {
                    return false;
                };
                self.inner.next_batch_create_salt(chain_id, account.nonce)
            }
            _ => return false,
        };

        let create2_deployer = self.inner.create2_deployer;
        let initcode = message.input.to_bytes(interp.memory());
        let state = interp.host().state_mut();
        let Ok(mut account) = state.account(&create2_deployer) else { return false };
        let code_hash = account.code_hash();
        if code_hash == alloy_primitives::KECCAK256_EMPTY {
            self.inner.pending_create2_error =
                Some(format!("missing CREATE2 deployer: {create2_deployer}").into_bytes().into());
            return false;
        } else if code_hash != DEFAULT_CREATE2_DEPLOYER_CODEHASH {
            self.inner.pending_create2_error = Some("invalid CREATE2 deployer bytecode".into());
            return false;
        }
        let Ok(code) = account.load_code() else { return false };
        account.warm();
        drop(account);

        let mut input = Vec::with_capacity(32 + initcode.len());
        input.extend_from_slice(&B256::from(salt).0);
        input.extend_from_slice(&initcode);

        if let Some(cheats) = self.cheatcodes.as_deref_mut() {
            cheats.start_create2_redirect(interp, message);
        }
        message.kind = MessageKind::Call;
        message.destination = create2_deployer;
        message.call_target = create2_deployer;
        message.code_address = create2_deployer;
        message.code = code;
        message.input = Bytes::from(input).into();
        message.salt = B256::ZERO;
        true
    }

    /// Closes the snapshot restoration frame `message` ran in, if any, undoing the restorations
    /// made inside it if it failed.
    fn end_snapshot_frame(
        &mut self,
        interp: &mut InterpreterFor<'_, '_, FEN>,
        message: &MessageFor<FEN>,
        result: &MessageResultFor<FEN>,
    ) {
        if let Some(cheats) = self.cheatcodes.as_deref_mut() {
            let evm = interp.host();
            let features = evm.version().features;
            let failed = !result.stop.is_success();
            let end = cheats.snapshot_restores.frame_end(
                evm.state_mut(),
                &mut cheats.persistent_writes,
                message.depth,
                failed,
                features,
            );
            // A frame ends here once per hook layer, and only the layer that opened it returns
            // its checkpoint.
            if let Some(checkpoint) = end {
                cheats.frame_rollback =
                    Some((usize::from(message.depth), checkpoint.journal_len()));
            }
        }
    }
}

impl<FEN: FoundryEvmNetwork> Inspector<TypesFor<FEN>> for InspectorStackRefMut<'_, FEN> {
    #[inline]
    fn inspector_config(&self) -> InspectorConfig {
        let inner = &*self.inner;
        #[cfg(test)]
        if inner.early_exit_test_gate.is_some() {
            return InspectorConfig::new();
        }
        let mut steps = self.cheatcodes.as_deref().map_or(OpcodeSet::EMPTY, Cheatcodes::steps);
        if inner.execution_cancellation.is_some() {
            steps = steps.union(CANCELLATION_POLL_OPCODES);
        }
        // evm2 reads the config after every call, so the common case without other stepping
        // inspectors skips the union below.
        if !inner.has_static_step_inspectors && !inner.has_static_step_end_inspectors {
            return InspectorConfig::new().with_steps(steps);
        }
        InspectorConfig::new().with_steps(steps.union(inner.static_steps::<FEN>().0))
    }

    fn initialize_interp(&mut self, interp: &mut InterpreterFor<'_, '_, FEN>) {
        self.refresh_cheat_steps();
        let depth = interp.message().depth;
        if let Some(cheats) = self.cheatcodes.as_deref_mut()
            && let Some(checkpoint) = interp.host().frame_checkpoint()
        {
            cheats.snapshot_restores.frame_start(depth, checkpoint.clone());
        }

        let inner = &mut *self.inner;
        call_inspectors!(
            [
                inner.chisel_state.as_mut().filter(|_| !inner.in_inner_context),
                &mut inner.line_coverage,
                &mut inner.tracer,
            ],
            |inspector| Inspector::<TypesFor<FEN>>::initialize_interp(&mut **inspector, interp),
        );
        if let Some(cheats) = self.cheatcodes.as_deref_mut() {
            cheats.initialize_interp_hook(interp);
        }
        let inner = &mut *self.inner;
        call_inspectors!(
            [&mut inner.script_execution_inspector, &mut inner.printer],
            |inspector| Inspector::<TypesFor<FEN>>::initialize_interp(&mut **inspector, interp),
        );
    }

    fn step(&mut self, interp: &mut InterpreterFor<'_, '_, FEN>) {
        self.step_inlined(interp);
    }

    fn step_end(&mut self, interp: &mut InterpreterFor<'_, '_, FEN>) {
        self.step_end_inlined(interp);
    }

    fn frame_end(&mut self, interp: &mut InterpreterFor<'_, '_, FEN>) {
        if let Some(line_coverage) = self.line_coverage() {
            Inspector::<TypesFor<FEN>>::frame_end(line_coverage, interp);
        }
    }

    fn log(&mut self, log: &Log, host: &mut FoundryEvmFor<'_, FEN>) {
        let inner = &mut *self.inner;
        // Network transaction hooks emit logs outside any frame, such as Tempo's 2D nonce
        // increment and fee settlement. The tracer counts them in the log index but does not
        // trace them.
        call_inspectors!([&mut inner.tracer, &mut inner.log_collector], |inspector| {
            Inspector::<TypesFor<FEN>>::log(&mut **inspector, log, host)
        });
        if let Some(cheats) = self.cheatcodes.as_deref_mut()
            && cheats.has_log_hooks()
        {
            crate::utils::cold_path();
            cheats.log_hook(log);
        }
        call_inspectors!([&mut self.inner.printer], |inspector| {
            Inspector::<TypesFor<FEN>>::log(&mut **inspector, log, host)
        });
    }

    fn call(
        &mut self,
        interp: &mut InterpreterFor<'_, '_, FEN>,
        message: &mut MessageFor<FEN>,
    ) -> Option<MessageResultFor<FEN>> {
        self.suspend_stepped();
        if self.start_inner_root(interp, message) {
            return None;
        }
        if let Some(result) = self.env_handoff(interp, message) {
            return Some(result);
        }
        if let Some(provenance) =
            self.cheatcodes.as_mut().and_then(|c| c.failure_provenance.as_mut())
        {
            provenance.enter_frame::<FEN>(usize::from(message.depth), interp);
        }

        let depth = message.depth;
        // A transaction handler can run the top-level calls below the transaction, such as
        // Tempo's for the calls of an AA transaction.
        let root = interp.host().initial_call_depth();
        if depth == root && !self.inner.in_inner_context {
            self.top_level_frame_start(interp);
        }

        if let Some(revert_diag) = self.inner.revert_diag.as_deref_mut() {
            revert_diag.frame_start();
        }

        // Delegate calls run inside a call that was already simulated.
        if self.inner.fork_prefetch
            && matches!(message.kind, MessageKind::Call | MessageKind::StaticCall)
        {
            self.backend.backend().prefetch_call(
                message.caller,
                message.destination,
                message.value,
                message.input.to_bytes(interp.memory()),
                depth == root && !self.inner.in_inner_context,
            );
        }

        let storage_hook_callback = self
            .cheatcodes
            .as_deref()
            .is_some_and(|cheatcodes| cheatcodes.is_storage_hook_callback(message));
        let storage_hook_active =
            self.cheatcodes.as_deref().is_some_and(Cheatcodes::is_storage_hook_active);

        if !storage_hook_active
            && let Some(fuzzer) = &mut self.inner.fuzzer
            && let Some(output) = Inspector::<TypesFor<FEN>>::call(&mut **fuzzer, interp, message)
        {
            return Some(output);
        }

        if let Some(tracer) = self.inner.tracer.as_deref_mut() {
            crate::utils::cold_path();
            let output = Inspector::<TypesFor<FEN>>::call(tracer, interp, message);
            let trace_idx = tracer.traces().nodes().len() - 1;
            self.inner
                .pending_call_traces
                .push(PendingCallTrace { trace_idx, executed_address: None });
            if let Some(transient) = self.inner.transient_storage_tracer.as_deref_mut() {
                transient.enter_node(trace_idx);
            }
            if let Some(revert_diag) = self.inner.revert_diag.as_deref_mut() {
                revert_diag.set_trace_node(trace_idx);
            }
            if output.is_some() {
                return output;
            }
        }
        if let Some(recorder) = self.inner.debug_recorder.as_deref_mut() {
            Inspector::<TypesFor<FEN>>::call(recorder, interp, message);
        }

        let inner = &mut *self.inner;
        call_inspectors!(
            #[ret]
            [
                &mut inner.log_collector,
                &mut inner.printer,
                &mut inner.revert_diag,
                &mut inner.tempo_labels
            ],
            |inspector| Inspector::<TypesFor<FEN>>::call(&mut **inspector, interp, message)
                .map(Some),
        );

        // Storage hook callbacks are instrumentation frames, not user calls. Let evm2 execute the
        // callback after tracing it, but do not apply mocks, pranks, broadcasts, or isolation.
        if storage_hook_callback {
            if let Some(pending) = self.inner.pending_call_traces.last_mut() {
                pending.executed_address = Some(message.code_address);
            }
            return None;
        }

        // The tracer records call inputs before cheatcodes apply caller overrides such as pranks
        // and broadcasts. Keep the trace lifecycle ordering, but remember the node so its caller
        // can be synchronized with the inputs that are actually executed.
        let trace_idx = self.inner.tracer.as_ref().map(|tracer| tracer.traces().nodes().len() - 1);
        let isolate = self.isolates(root, depth);
        let precharged_state = if isolate && depth == root + 1 && message.kind == MessageKind::Call
        {
            account_creation_state_gas::<FEN>(interp, message)
        } else {
            0
        };
        let mut cheatcode_outcome = None;
        if let Some((cheats, backend, inner)) = self.cheats_and_backend() {
            apply_mocked_function(cheats, interp, message);
            cheatcode_outcome = cheats.call_with_executor(
                interp,
                message,
                backend,
                inner,
                isolate && message.kind == MessageKind::Call,
            );
        }

        if let Some(trace_idx) = trace_idx
            && let Some(tracer) = self.inner.tracer.as_deref_mut()
        {
            let caller = match message.kind {
                MessageKind::DelegateCall | MessageKind::CallCode => message.destination,
                _ => message.caller,
            };
            let node = &mut tracer.traces_mut().nodes_mut()[trace_idx];
            node.trace.caller = caller;
        }

        if let Some(output) = cheatcode_outcome {
            return Some(output);
        }

        if let Some(outcome) = handle_arbitrum_system_call::<FEN>(
            interp,
            message,
            self.backend.backend().active_fork_block_number(),
        ) {
            return Some(outcome);
        }

        if let Some(outcome) =
            handle_hyperevm_read_precompile::<FEN>(interp, message, self.backend.backend())
        {
            // The endpoint answers from its latest state, and is asked again after a rejection.
            if let Some(cheats) = self.cheatcodes.as_deref_mut() {
                cheats.unrepeatable = true;
            }
            return Some(outcome);
        }

        if let Some(pending) = self.inner.pending_call_traces.last_mut() {
            pending.executed_address = Some(message.code_address);
        }

        if isolate {
            match message.kind {
                // Isolate CALLs.
                MessageKind::Call => {
                    return Some(self.transact_inner(interp, message, precharged_state));
                }
                // Mark accounts and storage cold before STATICCALLs.
                MessageKind::StaticCall => self.cool_for_static_call(interp),
                // Process other variants as usual.
                _ => {}
            }
        }

        None
    }

    fn call_end(
        &mut self,
        interp: &mut InterpreterFor<'_, '_, FEN>,
        message: &MessageFor<FEN>,
        result: &mut MessageResultFor<FEN>,
    ) {
        // A frame handed off to a frame EVM already ran its end hooks there.
        if mem::take(&mut self.inner.env_handoff_ended) {
            self.restore_cheat_stepped();
            return;
        }
        self.end_snapshot_frame(interp, message, result);

        // The root frame of a nested transaction duplicates a frame whose hooks run in the
        // surrounding transaction.
        if self.inner.is_inner_context_root(message.depth) {
            self.capture_switch_warmth(interp, result);
            self.capture_executed_destructs(interp);
            self.restore_cheat_stepped();
            return;
        }

        if let Some(pending) = self.inner.pending_call_traces.pop()
            && let Some(tracer) = self.inner.tracer.as_deref_mut()
        {
            let trace = &mut tracer.traces_mut().nodes_mut()[pending.trace_idx].trace;
            if trace.address == P256_VERIFY {
                trace.maybe_precompile = Some(
                    pending.executed_address == Some(P256_VERIFY)
                        && interp.host().precompiles().contains(&P256_VERIFY),
                );
            }
        }

        self.do_call_end(interp, message, result);

        if let Some(trace) = self.cheatcodes.as_mut().and_then(|c| c.failure_trace.as_mut()) {
            trace.finish_frame::<FEN>(usize::from(message.depth), result);
        }
        if let Some(provenance) =
            self.cheatcodes.as_mut().and_then(|c| c.failure_provenance.as_mut())
        {
            provenance.finish_frame::<FEN>(usize::from(message.depth), interp, result);
        }
        if let Some(revert_diag) = self.inner.revert_diag.as_deref_mut() {
            revert_diag.frame_end();
        }
        self.record_root_frame_gas(interp, message, result);
        self.restore_cheat_stepped();
    }

    fn create(
        &mut self,
        interp: &mut InterpreterFor<'_, '_, FEN>,
        message: &mut MessageFor<FEN>,
    ) -> Option<MessageResultFor<FEN>> {
        self.suspend_stepped();
        if self.start_inner_root(interp, message) {
            return None;
        }
        if let Some(result) = self.env_handoff(interp, message) {
            return Some(result);
        }

        // The fuzzer tells the calls of a created contract from those of its creator, also when
        // the factory creates the contract.
        if let Some(fuzzer) = &mut self.inner.fuzzer {
            Inspector::<TypesFor<FEN>>::create(&mut **fuzzer, interp, message);
        }

        // A CREATE redirected to the CREATE2 factory is observed as a call to the factory.
        if self.redirect_create2(interp, message) {
            // The call hook suspends the step again, and `create_end` ends it through `call_end`.
            self.inner.suspended_stepped.pop();
            return self.call(interp, message);
        }
        if let Some(provenance) =
            self.cheatcodes.as_mut().and_then(|c| c.failure_provenance.as_mut())
        {
            provenance.enter_frame::<FEN>(usize::from(message.depth), interp);
        }

        let depth = message.depth;
        // A transaction handler can run the top-level calls below the transaction, such as
        // Tempo's for the calls of an AA transaction.
        let root = interp.host().initial_call_depth();
        if depth == root && !self.inner.in_inner_context {
            self.top_level_frame_start(interp);
        }

        if let Some(revert_diag) = self.inner.revert_diag.as_deref_mut() {
            revert_diag.frame_start();
        }

        if let Some(tracer) = self.inner.tracer.as_deref_mut() {
            crate::utils::cold_path();
            let output = Inspector::<TypesFor<FEN>>::create(tracer, interp, message);
            let trace_idx = tracer.traces().nodes().len() - 1;
            if let Some(transient) = self.inner.transient_storage_tracer.as_deref_mut() {
                transient.enter_node(trace_idx);
            }
            if let Some(revert_diag) = self.inner.revert_diag.as_deref_mut() {
                revert_diag.set_trace_node(trace_idx);
            }
            if output.is_some() {
                return output;
            }
        }
        if let Some(recorder) = self.inner.debug_recorder.as_deref_mut() {
            Inspector::<TypesFor<FEN>>::create(recorder, interp, message);
        }

        if let Some(line_coverage) = &mut self.inner.line_coverage
            && let Some(output) =
                Inspector::<TypesFor<FEN>>::create(&mut **line_coverage, interp, message)
        {
            return Some(output);
        }

        let trace_idx = self.inner.tracer.as_ref().map(|tracer| tracer.traces().nodes().len() - 1);
        // Pranks and broadcasts can change the creator and destination, so read the opcode's
        // charge first. A synthetic `deployCode` create carries the charge of the cheatcode.
        let precharged_state = if self.inner.synthetic_create_depth == Some(depth) {
            self.cheatcodes.as_deref().map_or(0, |cheats| cheats.deploy_code_create_state_gas)
        } else if depth == root + 1
            && message.kind == MessageKind::Create
            && self.inner.enable_isolation
            && !self.inner.in_inner_context
        {
            account_creation_state_gas::<FEN>(interp, message)
        } else {
            0
        };
        let mut cheatcode_outcome = None;
        if let Some((cheats, backend, _)) = self.cheats_and_backend() {
            cheatcode_outcome = cheats.create_hook(interp, message, backend);
        }

        if let Some(trace_idx) = trace_idx
            && let Some(tracer) = self.inner.tracer.as_deref_mut()
        {
            tracer.traces_mut().nodes_mut()[trace_idx].trace.caller = message.caller;
        }

        if let Some(output) = cheatcode_outcome {
            return Some(output);
        }

        // If the CREATE2 deployer is invalid, return the error here, after the other inspectors
        // were notified, so tracing stays balanced.
        if let Some(error) = self.inner.pending_create2_error.take() {
            if let Some(cheats) = self.cheatcodes.as_deref_mut() {
                cheats.unrun_create_depth = Some(usize::from(depth));
            }
            return Some(message_result(message, InstrStop::Revert, error));
        }

        if message.kind != MessageKind::Create2 && self.isolates(root, depth) {
            return Some(self.transact_inner(interp, message, precharged_state));
        }

        None
    }

    fn create_end(
        &mut self,
        interp: &mut InterpreterFor<'_, '_, FEN>,
        message: &MessageFor<FEN>,
        result: &mut MessageResultFor<FEN>,
    ) {
        // A frame handed off to a frame EVM already ran its end hooks there.
        if mem::take(&mut self.inner.env_handoff_ended) {
            self.restore_cheat_stepped();
            return;
        }
        // A redirected CREATE ends as the call to the factory, then becomes the CREATE result.
        if message.kind == MessageKind::Call {
            self.call_end(interp, message, result);
            if let Some(fuzzer) = &mut self.inner.fuzzer {
                Inspector::<TypesFor<FEN>>::create_end(&mut **fuzzer, interp, message, result);
            }
            self.finish_create2_redirect(message, result);
            // `call_end` recorded the factory call. Record again once the result is the CREATE.
            self.record_root_frame_gas(interp, message, result);
            return;
        }

        self.end_snapshot_frame(interp, message, result);

        if self.inner.is_inner_context_root(message.depth) {
            self.capture_switch_warmth(interp, result);
            self.capture_executed_destructs(interp);
            self.restore_cheat_stepped();
            return;
        }

        self.do_create_end(interp, message, result);

        if let Some(trace) = self.cheatcodes.as_mut().and_then(|c| c.failure_trace.as_mut()) {
            trace.finish_frame::<FEN>(usize::from(message.depth), result);
        }
        if let Some(provenance) =
            self.cheatcodes.as_mut().and_then(|c| c.failure_provenance.as_mut())
        {
            provenance.finish_frame::<FEN>(usize::from(message.depth), interp, result);
        }
        if let Some(revert_diag) = self.inner.revert_diag.as_deref_mut() {
            revert_diag.frame_end();
        }
        self.record_root_frame_gas(interp, message, result);
        self.restore_cheat_stepped();
    }

    fn selfdestruct(
        &mut self,
        contract: &Address,
        target: &Address,
        value: &U256,
        host: &mut FoundryEvmFor<'_, FEN>,
    ) {
        call_inspectors!([&mut self.inner.printer], |inspector| {
            Inspector::<TypesFor<FEN>>::selfdestruct(
                &mut **inspector,
                contract,
                target,
                value,
                host,
            )
        });
        if let Some(cheats) = self.cheatcodes.as_deref_mut() {
            cheats.selfdestruct_hook(contract, target, value);
        }
    }
}

impl<FEN: FoundryEvmNetwork> InspectorStackRefMut<'_, FEN> {
    /// Records the root frame's gas when this frame is that root.
    ///
    /// Nested transactions keep the surrounding transaction's frame. Settlement may replace the
    /// receipt gas with the gas limit; the root frame still holds the gas execution consumed.
    fn record_root_frame_gas(
        &mut self,
        interp: &mut InterpreterFor<'_, '_, FEN>,
        message: &MessageFor<FEN>,
        result: &MessageResultFor<FEN>,
    ) {
        if self.inner.in_inner_context || message.depth != interp.host().initial_call_depth() {
            return;
        }
        self.inner.root_frame_gas = Some(result.gas);
    }

    /// Cools the running transaction's loaded accounts and storage before an isolated STATICCALL,
    /// as for a separate transaction.
    ///
    /// Storage of accounts with arbitrary storage stays warm, so its generated values are kept.
    fn cool_for_static_call(&mut self, interp: &mut InterpreterFor<'_, '_, FEN>) {
        // The calling frame is the transaction's root, so its address is the recipient.
        let recipient = interp.message().destination;
        let is_precompile = interp.host().precompiles().contains(&recipient);
        let state = interp.host().state_mut();
        // Warmth carried across fork switches cools too.
        if let Some(prewarm) = self.backend.backend().lifecycle().tx_prewarm() {
            *state.prewarm_set_mut() = prewarm.clone();
        }
        // So does the persistent warmth the contexts recorded, which later switches restore.
        if self.backend.backend().lifecycle().has_persistent_warmth() {
            self.backend.backend_mut().take_persistent_warmth();
        }
        // The recipient cools like any other account the transaction loaded, unlike the addresses
        // `vm.cool` keeps warm.
        if !is_precompile
            && !self
                .cheatcodes
                .as_deref()
                .is_some_and(|cheats| cheats.tx_warm_addresses.contains(&recipient))
        {
            let backend = &mut *self.backend;
            // Only take a mutable backend, which clones a borrowed one, if the lifecycle tracks
            // the recipient's warmth.
            if backend.backend().lifecycle().tracks_prewarm(&recipient) {
                backend.backend_mut().remove_prewarm(state, &recipient);
            } else {
                state.prewarm_set_mut().remove(&recipient);
            }
        }
        // Accounts with arbitrary storage keep their warm slots, and stay warm if they have any.
        let arbitrary = self
            .cheatcodes
            .as_deref()
            .map(|cheats| {
                let loaded = state
                    .loaded_accounts()
                    .filter(|(address, _)| cheats.has_arbitrary_storage(address))
                    .map(|(address, slots)| (*address, slots.copied().collect::<Vec<_>>()))
                    .collect::<Vec<_>>();
                loaded
                    .into_iter()
                    .filter_map(|(address, mut slots)| {
                        let storage = state.storage(&address).ok()?;
                        slots.retain(|key| storage.is_warm(key));
                        (!slots.is_empty()).then_some((address, slots))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        state.cool_loaded();
        for (address, slots) in arbitrary {
            state.set_account_warm(&address, true);
            for key in slots {
                state.set_storage_warm(&address, key, true);
            }
        }
    }
}

impl<FEN: FoundryEvmNetwork> Deref for InspectorStack<FEN> {
    type Target = InspectorStackInner;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl<FEN: FoundryEvmNetwork> DerefMut for InspectorStack<FEN> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

impl InspectorStackInner {
    #[inline]
    const fn refresh_static_opcode_dispatch(&mut self) {
        self.refresh_static_step_dispatch();
        self.refresh_static_step_end_dispatch();
    }

    #[inline]
    const fn refresh_static_step_dispatch(&mut self) {
        self.has_static_step_inspectors = self.chisel_state.is_some()
            || self.edge_coverage.is_some()
            || self.line_coverage.is_some()
            || self.printer.is_some()
            || self.revert_diag.is_some()
            || self.script_execution_inspector.is_some()
            || self.tracer.is_some()
            || self.debug_recorder.is_some();
    }

    #[inline]
    const fn refresh_static_step_end_dispatch(&mut self) {
        self.has_static_step_end_inspectors = self.chisel_state.is_some()
            || self.printer.is_some()
            || self.revert_diag.is_some()
            || self.tracer.is_some()
            || self.debug_recorder.is_some();
    }

    /// Returns the union of the opcodes of every inspector the step hooks call besides the
    /// cheatcodes, the part of it that the inspectors the `step_end` hook calls step, and whether
    /// line coverage is the only step inspector without a `step_end` hook. An inspector that does
    /// not declare its opcodes steps all of them.
    fn static_steps<FEN: FoundryEvmNetwork>(&self) -> (OpcodeSet, OpcodeSet, bool) {
        if !self.has_static_step_inspectors && !self.has_static_step_end_inspectors {
            return (OpcodeSet::EMPTY, OpcodeSet::EMPTY, false);
        }
        let step_end_inspectors: [Option<&dyn Inspector<TypesFor<FEN>>>; 5] = [
            self.tracer.as_deref().map(|i| i as _),
            self.chisel_state.as_deref().map(|i| i as _),
            self.debug_recorder.as_deref().map(|i| i as _),
            self.printer.as_deref().map(|i| i as _),
            self.revert_diag.as_deref().map(|i| i as _),
        ];
        let step_inspectors: [Option<&dyn Inspector<TypesFor<FEN>>>; 3] = [
            self.edge_coverage.as_deref().map(|i| i as _),
            self.line_coverage.as_deref().map(|i| i as _),
            self.script_execution_inspector.as_deref().map(|i| i as _),
        ];
        let union = |mut steps: OpcodeSet, inspectors: &[Option<&dyn Inspector<TypesFor<FEN>>>]| {
            for inspector in inspectors.iter().flatten() {
                if steps == OpcodeSet::ALL {
                    break;
                }
                steps = steps.union(inspector.inspector_config().steps());
            }
            steps
        };
        let end_steps = union(OpcodeSet::EMPTY, &step_end_inspectors);
        // Matches the whole array, so that adding an inspector to it fails to compile until this
        // accounts for it.
        let line_coverage_only = matches!(step_inspectors, [None, Some(_), None]);
        (union(end_steps, &step_inspectors), end_steps, line_coverage_only)
    }

    /// Derive the next `--batch` CREATE2 salt and advance the per-batch counter.
    /// The per-inspector random seed is lazily initialized on first use.
    fn next_batch_create_salt(&mut self, chain_id: u64, nonce: u64) -> U256 {
        let process_salt = *self.batch_rewrite_process_salt.get_or_insert_with(rand::random);
        let counter = self.batch_create_counter;
        self.batch_create_counter = counter.wrapping_add(1);
        compute_batch_create_salt(process_salt, chain_id, nonce, counter)
    }

    /// Executes `message` of the transaction `evm` is running on a separate frame EVM with `env`,
    /// observed by the whole stack, such as for `deployCode` or an in-flight spec change.
    fn execute_on_frame_evm<FEN: FoundryEvmNetwork>(
        &mut self,
        mut cheatcodes: Option<&mut Cheatcodes<FEN>>,
        backend: &mut dyn CheatcodesBackend<FEN>,
        evm: &mut FoundryEvmFor<'_, FEN>,
        env: EvmEnvFor<FEN>,
        message: &mut MessageFor<FEN>,
    ) -> Result<MessageResultFor<FEN>, ExecutionError> {
        // SAFETY: `evm` runs over the lifecycle's owned databases, and so does the frame EVM,
        // which only lives for this call; its inspector is released before its state moves back.
        let mut frame = unsafe { backend.backend().lifecycle().begin_frame_evm(evm, env) };
        let create2_redirects =
            cheatcodes.as_deref().map_or(0, |cheats| cheats.pending_create2_redirects.len());
        frame.set_inspector(InspectorStackRefMut {
            cheatcodes: cheatcodes.as_deref_mut(),
            inner: self,
            backend,
        });
        let result = Host::execute_message(&mut frame, message);
        // SAFETY: See above.
        let frame = unsafe { release_inspector(frame) };
        // Drop redirects left behind if execution aborted before their frames ended.
        if let Some(cheats) = cheatcodes {
            cheats.pending_create2_redirects.truncate(create2_redirects);
        }
        // SAFETY: See above.
        unsafe { backend.backend().lifecycle().end_frame_evm(evm, frame) };
        result
    }

    /// Whether this frame is the root of a nested transaction, duplicating a surrounding frame.
    fn is_inner_context_root(&self, depth: u16) -> bool {
        self.in_inner_context && self.inner_root_depth == Some(depth)
    }

    /// Enters a nested transaction whose root frame duplicates a surrounding frame, returning the
    /// previous context to restore with [`Self::exit_inner_context`].
    const fn enter_inner_context(
        &mut self,
        root: InnerRoot,
    ) -> (bool, Option<u16>, Option<InnerRoot>) {
        let previous = (self.in_inner_context, self.inner_root_depth, self.pending_inner_root);
        self.in_inner_context = true;
        self.inner_root_depth = Some(root.depth);
        self.pending_inner_root = Some(root);
        previous
    }

    /// Restores the context saved by [`Self::enter_inner_context`].
    const fn exit_inner_context(&mut self, previous: (bool, Option<u16>, Option<InnerRoot>)) {
        (self.in_inner_context, self.inner_root_depth, self.pending_inner_root) = previous;
    }

    /// Executes a transaction replayed by the cheatcode call at `depth`, such as for
    /// `vm.transact`, observed by the whole stack with `cheats` active over the throwaway
    /// `backend` it was prepared with. Its root frame is a call below the cheatcode call.
    fn replay<FEN: FoundryEvmNetwork>(
        &mut self,
        cheats: &mut Cheatcodes<FEN>,
        backend: &mut dyn CheatcodesBackend<FEN>,
        evm: &mut FoundryEvmFor<'_, FEN>,
        depth: u16,
        prepared: PreparedTx<TypesFor<FEN>>,
        untracked: bool,
    ) -> eyre::Result<ExecutedNested<TypesFor<FEN>>> {
        let caller = prepared.tx().signer();
        let previous =
            self.enter_inner_context(InnerRoot { depth, caller, origin: None, observe: true });
        // The replay reads its own transaction environment, not the surrounding execution's.
        let origin_override = cheats.origin_override.take();
        let gas_price = cheats.gas_price.take();
        // Its frames neither take nor leave gas prices set for the surrounding execution's calls.
        let next_call_gas_prices = mem::take(&mut cheats.next_call_gas_prices);
        // The replayed transaction has its own journal.
        let snapshot_restores = mem::take(&mut cheats.snapshot_restores);
        let fork_id = backend.backend().active_fork_id();
        let (mut gas_price_override, mut blob_hashes_override) = (None, None);
        cheats.env_overrides.swap_transaction_overrides(
            fork_id,
            &mut gas_price_override,
            &mut blob_hashes_override,
        );
        let in_replay = mem::replace(&mut cheats.in_replay, true);
        let create2_redirects = cheats.pending_create2_redirects.len();
        let mut inspector =
            InspectorStackRefMut { cheatcodes: Some(&mut *cheats), inner: &mut *self, backend };
        let executed = prepared.execute(evm, Some(&mut inspector), untracked);
        cheats.pending_create2_redirects.truncate(create2_redirects);
        cheats.snapshot_restores = snapshot_restores;
        cheats.in_replay = in_replay;
        cheats.env_overrides.swap_transaction_overrides(
            fork_id,
            &mut gas_price_override,
            &mut blob_hashes_override,
        );
        cheats.origin_override = origin_override;
        cheats.gas_price = gas_price;
        cheats.next_call_gas_prices = next_call_gas_prices;
        self.exit_inner_context(previous);
        executed
    }
}

/// Derive the CREATE2 salt used by `--batch` CREATE rewrites.
///
/// Mixes a per-inspector random seed, the chain id, the caller nonce, and a per-batch counter
/// so that two simulations launched at the same on-chain state produce distinct salts and
/// do not collide at the Arachnid factory.
fn compute_batch_create_salt(process_salt: u64, chain_id: u64, nonce: u64, counter: u64) -> U256 {
    let mut buf = [0u8; 32];
    buf[0..8].copy_from_slice(&process_salt.to_be_bytes());
    buf[8..16].copy_from_slice(&chain_id.to_be_bytes());
    buf[16..24].copy_from_slice(&nonce.to_be_bytes());
    buf[24..32].copy_from_slice(&counter.to_be_bytes());
    keccak256(buf).into()
}

/// Redirects `message` to the implementation set with `vm.mockFunction`, if one matches.
fn apply_mocked_function<FEN: FoundryEvmNetwork>(
    cheatcodes: &Cheatcodes<FEN>,
    interp: &mut InterpreterFor<'_, '_, FEN>,
    message: &mut MessageFor<FEN>,
) {
    if let Some(mocks) = cheatcodes.core.mocked_functions.get(&message.code_address) {
        let input = message.input.as_bytes(interp.memory());
        // Check if any mock function set for call data or if catch-all mock function set
        // for selector.
        if let Some(target) =
            mocks.get(input).or_else(|| input.get(..4).and_then(|selector| mocks.get(selector)))
        {
            let target = *target;
            let code = interp
                .host()
                .state_mut()
                .account(&target)
                .and_then(|mut account| account.load_code())
                .expect("failed to load account");
            // Like the callee address, so cheatcodes such as `expectCall` observe the target.
            message.call_target = target;
            message.code_address = target;
            message.code = code;
        }
    }
}

/// Returns the accounts still warm at the end of a nested transaction detached into `pending`,
/// with their warm storage slots, which reattaching it to `child` exposes. Accesses a revert undid
/// are cold; others stay warm, such as the accounts a `vm.executeTransaction` within it touched.
fn nested_warmth(child: &mut State<'_>, pending: &PendingState) -> AddressMap<HashSet<U256>> {
    child.set_pending_state(pending.clone());
    let warm = warm_accounts(child);
    child.clear_transaction_state();
    warm
}

/// Warms in `state` the storage slots still warm in a nested transaction detached into `pending`,
/// and the accounts and slots in `warm`, its [`nested_warmth`], as accesses across an isolated call
/// boundary stay warm for the calling frame. Accounts in `cold` stay cold, but not their slots.
fn warm_nested(
    state: &mut State<'_>,
    pending: &PendingState,
    warm: AddressMap<HashSet<U256>>,
    cold: &AddressSet,
) -> DbResult<()> {
    // The running transaction holds every account the nested one loaded, cold unless warmed
    // below, so that a later failure leaves them cold.
    for change in pending.account_changes() {
        state.account(&change.address)?;
        // Slots stay warm even when their account is not in `warm`, such as a target created
        // earlier in the running transaction.
        for (key, slot) in &change.storage.slots {
            if slot.is_warm {
                state.storage_slot(&change.address, *key)?.warm();
            }
        }
    }
    for (address, slots) in warm {
        if !cold.contains(&address) {
            state.account(&address)?.warm();
        }
        for key in slots {
            state.storage_slot(&address, key)?.warm();
        }
    }
    Ok(())
}

/// Returns the EIP-8037 account-creation state gas charged before running `message`, by its CALL
/// or CREATE opcode or at the top level of a transaction: a CREATE, or a value transfer, to an
/// empty account.
fn account_creation_state_gas<FEN: FoundryEvmNetwork>(
    interp: &mut InterpreterFor<'_, '_, FEN>,
    message: &MessageFor<FEN>,
) -> u64 {
    let evm = interp.host();
    let features = evm.version().features;
    let is_create = message.kind == MessageKind::Create;
    if !features.contains(EvmFeatures::EIP8037)
        || !(is_create || !message.value.is_zero())
        || !evm
            .state_mut()
            .account(&message.destination)
            .is_ok_and(|account| account.is_empty_for_new_account_gas(features))
    {
        return 0;
    }
    let gas_params = &evm.version().gas_params;
    if is_create { gas_params.create_state_gas() } else { gas_params.new_account_state_gas() }
}

/// Warms Arbitrum's ArbSys like a precompile, as Nitro does, on Arbitrum chains.
fn warm_arbitrum_system_contract<FEN: FoundryEvmNetwork>(interp: &mut InterpreterFor<'_, '_, FEN>) {
    let evm = interp.host();
    if !arbitrum::is_arbitrum_chain(evm.version().chain_id) {
        return;
    }
    // Other selectors can still execute code at the address.
    evm.state_mut().prewarm(&arbitrum::ARB_SYS_ADDRESS);
}

/// Answers `ArbSys.arbBlockNumber()` on Arbitrum chains.
fn handle_arbitrum_system_call<FEN: FoundryEvmNetwork>(
    interp: &mut InterpreterFor<'_, '_, FEN>,
    message: &MessageFor<FEN>,
    fork_block_number: Option<u64>,
) -> Option<MessageResultFor<FEN>> {
    if message.destination != arbitrum::ARB_SYS_ADDRESS
        || message.code_address != arbitrum::ARB_SYS_ADDRESS
        || !arbitrum::is_arbitrum_chain(interp.host().version().chain_id)
        || message.input.as_bytes(interp.memory()).get(..4)
            != Some(&arbitrum::ARB_BLOCK_NUMBER_SELECTOR[..])
    {
        return None;
    }
    let evm = interp.host();

    // Forks report their L2 block, which the block env lacks on Arbitrum because `NUMBER` returns
    // the L1 block there. Without a fork the block env is read here to follow `vm.roll`.
    let block_number = fork_block_number.unwrap_or_else(|| evm.block().number.saturating_to());
    let Some((gas_cost, output)) = arbitrum::arb_block_number_call(message.gas_limit, block_number)
    else {
        let mut result = message_result(message, InstrStop::PrecompileOOG, Bytes::new());
        result.gas.spend_all();
        return Some(result);
    };

    let mut result = message_result(message, InstrStop::Return, output);
    let _ = result.gas.spend(gas_cost);
    Some(result)
}

/// Warms HyperEVM's read precompiles, as the chain does, on HyperEVM chains.
fn warm_hyperevm_read_precompiles<FEN: FoundryEvmNetwork>(
    interp: &mut InterpreterFor<'_, '_, FEN>,
) {
    let evm = interp.host();
    if !hyperevm::is_hyperevm_chain(evm.version().chain_id) {
        return;
    }
    for address in hyperevm::read_precompiles() {
        evm.state_mut().prewarm(&address);
    }
}

/// Answers HyperEVM's read precompiles from the endpoint of the active fork.
///
/// They return HyperCore state, which the fork does not have. Code at the address, such as a mock
/// a test etched, runs instead. The single `STOP` that `vm.mockCall` etches at an address without
/// code does not count, so inputs it does not mock still reach the endpoint.
fn handle_hyperevm_read_precompile<FEN: FoundryEvmNetwork>(
    interp: &mut InterpreterFor<'_, '_, FEN>,
    message: &MessageFor<FEN>,
    backend: &Backend<FEN>,
) -> Option<MessageResultFor<FEN>> {
    let address = message.call_target;
    if !hyperevm::is_read_precompile(address)
        || !matches!(message.code.original_byte_slice(), [] | [0x00])
        || !hyperevm::is_hyperevm_chain(interp.host().version().chain_id)
    {
        return None;
    }
    let input = Bytes::copy_from_slice(message.input.as_bytes(interp.memory()));
    let input_len = input.len();
    let output = match backend.hyperevm_read_precompile(address, input)? {
        // The chain has no precompile at an address that answers without data.
        Ok(Some(output)) if output.is_empty() => return None,
        Ok(Some(output)) => output,
        Ok(None) => {
            let mut result = message_result(message, InstrStop::PrecompileError, Bytes::new());
            result.gas.spend_all();
            return Some(result);
        }
        // The endpoint could not answer, which says nothing about the call, so execution stops
        // like on any other failed fork read instead of letting the caller handle a revert.
        Err(err) => {
            let err = err.wrap_err(format!("failed to read HyperEVM precompile {address}"));
            let err = DatabaseError::AnyRequest(Arc::new(err));
            let _ = interp.fail(evm2::DatabaseError::new(err, true));
            return Some(message_result(message, InstrStop::Revert, Bytes::new()));
        }
    };

    let gas_cost = hyperevm::read_precompile_gas(input_len, output.len());
    if message.gas_limit < gas_cost {
        let mut result = message_result(message, InstrStop::PrecompileOOG, Bytes::new());
        result.gas.spend_all();
        return Some(result);
    }
    let mut result = message_result(message, InstrStop::Return, output);
    let _ = result.gas.spend(gas_cost);
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executors::default_env;
    use foundry_evm_traces::InternalTraceMode;

    #[test]
    fn opcode_dispatch_defaults_to_no_static_inspectors() {
        let stack = InspectorStackInner::default();

        assert!(!stack.has_static_step_inspectors);
        assert!(!stack.has_static_step_end_inspectors);
    }

    #[test]
    fn opcode_dispatch_tracks_general_step_and_step_end_inspectors() {
        let mut stack = InspectorStack::<EthEvmNetwork>::new();

        stack.print(true);
        assert!(stack.inner.has_static_step_inspectors);
        assert!(stack.inner.has_static_step_end_inspectors);

        stack.print(false);
        assert!(!stack.inner.has_static_step_inspectors);
        assert!(!stack.inner.has_static_step_end_inspectors);

        stack.tracing_requirements(TraceRequirements::none().with_calls(true));
        assert!(stack.inner.has_static_step_inspectors);
        assert!(stack.inner.has_static_step_end_inspectors);

        stack.tracing_requirements(TraceRequirements::none());
        assert!(!stack.inner.has_static_step_inspectors);
        assert!(!stack.inner.has_static_step_end_inspectors);

        stack.set_chisel(ChiselState::new(None));
        assert!(stack.inner.has_static_step_inspectors);
        assert!(stack.inner.has_static_step_end_inspectors);
    }

    #[test]
    fn opcode_dispatch_tracks_script_and_edge_coverage_inspectors() {
        let mut stack = InspectorStack::<EthEvmNetwork>::new();

        stack.script(Address::with_last_byte(1));
        assert!(stack.inner.has_static_step_inspectors);
        assert!(!stack.inner.has_static_step_end_inspectors);

        let mut stack = InspectorStack::<EthEvmNetwork>::new();
        stack.collect_edge_coverage(true);
        assert!(stack.inner.has_static_step_inspectors);
        stack.collect_edge_coverage(false);
        assert!(!stack.inner.has_static_step_inspectors);
    }

    #[test]
    fn line_coverage_fast_path_leaves_other_hooks_their_opcodes() {
        let mut backend = Backend::spawn(None, default_env::<EthEvmNetwork>()).unwrap();
        let mut slow_steps = |stack: &mut InspectorStack| {
            stack.as_inspector(&mut backend).refresh_cheat_steps();
            stack.inner.line_coverage_slow_steps
        };
        let set = |opcodes: &[u8]| opcodes.iter().copied().collect::<OpcodeSet>();
        let mut stack = InspectorStack::<EthEvmNetwork>::new();
        assert_eq!(slow_steps(&mut stack), OpcodeSet::ALL);
        stack.collect_line_coverage(true);
        assert_eq!(slow_steps(&mut stack), OpcodeSet::EMPTY);

        // `step_end` inspectors and the cheatcodes keep the opcodes they step.
        stack.tracing_requirements(TraceRequirements::none().with_calls(true));
        assert_eq!(slow_steps(&mut stack), set(&[op::REVERT, op::EXTCODESIZE]));
        stack.set_cheatcodes(Cheatcodes::new(Default::default()));
        stack.cheatcodes.as_mut().unwrap().recording_accesses = true;
        assert_eq!(
            slow_steps(&mut stack),
            set(&[op::REVERT, op::EXTCODESIZE, op::SLOAD, op::SSTORE])
        );
        stack.cheatcodes.as_mut().unwrap().recording_accesses = false;
        stack.collect_failure_provenance(true);
        assert_eq!(
            slow_steps(&mut stack),
            set(&[op::JUMPI, op::REVERT, op::INVALID, op::EXTCODESIZE])
        );

        // Another inspector without a `step_end` hook takes every opcode.
        stack.collect_edge_coverage(true);
        assert_eq!(slow_steps(&mut stack), OpcodeSet::ALL);
        stack.collect_edge_coverage(false);
        stack.script(Address::with_last_byte(1));
        assert_eq!(slow_steps(&mut stack), OpcodeSet::ALL);
    }

    #[test]
    fn inspector_config_unions_the_opcodes_the_hooks_need() {
        let mut backend = Backend::spawn(None, default_env::<EthEvmNetwork>()).unwrap();
        let mut stack = InspectorStack::<EthEvmNetwork>::new();
        let mut steps = |stack: &mut InspectorStack| {
            stack.as_inspector(&mut backend).inspector_config().steps()
        };
        let set = |opcodes: &[u8]| opcodes.iter().copied().collect::<OpcodeSet>();

        stack.set_cheatcodes(Cheatcodes::new(Default::default()));
        assert_eq!(steps(&mut stack), OpcodeSet::EMPTY);

        // Recording failure identities steps everything, only while set and not paused.
        stack.collect_failure_identity(true);
        assert_eq!(steps(&mut stack), OpcodeSet::ALL);
        stack.pause_failure_identity(true);
        assert_eq!(steps(&mut stack), OpcodeSet::EMPTY);
        stack.collect_failure_identity(false);
        assert_eq!(steps(&mut stack), OpcodeSet::EMPTY);

        // Recording failure provenance only steps the instructions that end a frame early and the
        // branches that lead to them.
        stack.collect_failure_provenance(true);
        assert_eq!(steps(&mut stack), set(&[op::JUMPI, op::REVERT, op::INVALID]));
        stack.collect_failure_provenance(false);
        assert_eq!(steps(&mut stack), OpcodeSet::EMPTY);

        // Without other stepping inspectors, the fuzzer steps nothing and cancellation polls at
        // jumps and calls.
        let mut campaign = stack.clone();
        campaign.set_fuzzer(Fuzzer::default());
        assert_eq!(steps(&mut campaign), OpcodeSet::EMPTY);
        campaign.set_execution_cancellation(EvmExecutionCancellation::early_exit(EarlyExit::new(
            false,
        )));
        assert_eq!(
            steps(&mut campaign),
            set(&[
                op::JUMP,
                op::JUMPI,
                op::CALL,
                op::CALLCODE,
                op::DELEGATECALL,
                op::STATICCALL,
                op::CREATE,
                op::CREATE2,
            ])
        );

        // Call traces only step for the revert diagnostic.
        stack.tracing_requirements(TraceRequirements::none().with_calls(true));
        assert_eq!(steps(&mut stack), set(&[op::REVERT, op::EXTCODESIZE]));

        stack.cheatcodes.as_mut().unwrap().recording_accesses = true;
        assert_eq!(steps(&mut stack), set(&[op::REVERT, op::EXTCODESIZE, op::SLOAD, op::SSTORE]));
        stack.cheatcodes.as_mut().unwrap().recording_accesses = false;

        // Internal decoding records only jumps.
        stack.tracing_requirements(
            TraceRequirements::none().with_decode_internal(InternalTraceMode::Simple),
        );
        assert_eq!(steps(&mut stack), set(&[op::REVERT, op::EXTCODESIZE, op::JUMP, op::JUMPDEST]));

        stack.tracing_requirements(TraceRequirements::none().with_all_steps(true));
        assert_eq!(steps(&mut stack), OpcodeSet::ALL);
        // A state diff steps storage and transient storage opcodes and the opcodes that end a
        // frame, plus the revert diagnostic's.
        stack.tracing_requirements(TraceRequirements::none().with_state_changes(true));
        assert_eq!(
            steps(&mut stack),
            set(&[
                op::REVERT,
                op::EXTCODESIZE,
                op::SLOAD,
                op::SSTORE,
                op::TLOAD,
                op::TSTORE,
                op::STOP,
                op::RETURN,
                op::INVALID,
                op::SELFDESTRUCT,
            ])
        );

        // The fuzzer does not step, and cancellation polls at jumps and calls.
        stack.tracing_requirements(TraceRequirements::none().with_calls(true));
        stack.set_fuzzer(Fuzzer::default());
        assert_eq!(steps(&mut stack), set(&[op::REVERT, op::EXTCODESIZE]));
        stack.set_execution_cancellation(EvmExecutionCancellation::early_exit(EarlyExit::new(
            false,
        )));
        assert_eq!(
            steps(&mut stack),
            set(&[
                op::REVERT,
                op::EXTCODESIZE,
                op::JUMP,
                op::JUMPI,
                op::CALL,
                op::CALLCODE,
                op::DELEGATECALL,
                op::STATICCALL,
                op::CREATE,
                op::CREATE2,
            ])
        );

        // Edge coverage steps jumps and `CODECOPY`, and the script inspector steps `ADDRESS`.
        let mut campaign = InspectorStack::<EthEvmNetwork>::new();
        campaign.collect_edge_coverage(true);
        assert_eq!(steps(&mut campaign), set(&[op::JUMP, op::JUMPI, op::CODECOPY]));
        campaign.script(Address::with_last_byte(1));
        assert_eq!(steps(&mut campaign), set(&[op::JUMP, op::JUMPI, op::CODECOPY, op::ADDRESS]));

        // An inspector without its own config steps every opcode.
        stack.print(true);
        assert_eq!(steps(&mut stack), OpcodeSet::ALL);
    }

    #[test]
    fn revert_diagnostic_frames_remain_balanced() {
        let mut inspector = RevertDiagnostic::default();
        inspector.frame_start();
        inspector.set_trace_node(0);
        inspector.frame_start();
        inspector.set_trace_node(1);
        inspector.frame_end();
        inspector.frame_end();

        assert!(inspector.into_diagnostics().is_empty());
    }

    #[test]
    fn distinct_salts_across_simulations_at_same_nonce() {
        // Two "simulations" with different per-inspector seeds but identical on-chain state.
        let a = compute_batch_create_salt(0xabcd_ef01_2345_6789, 1, 5, 0);
        let b = compute_batch_create_salt(0x1122_3344_5566_7788, 1, 5, 0);
        assert_ne!(a, b);
    }

    #[test]
    fn counter_changes_salt() {
        let a = compute_batch_create_salt(1, 1, 5, 0);
        let b = compute_batch_create_salt(1, 1, 5, 1);
        assert_ne!(a, b);
    }

    #[test]
    fn chain_id_changes_salt() {
        let a = compute_batch_create_salt(1, 1, 5, 0);
        let b = compute_batch_create_salt(1, 2, 5, 0);
        assert_ne!(a, b);
    }

    #[test]
    fn deterministic_for_same_inputs() {
        let a = compute_batch_create_salt(42, 1, 5, 7);
        let b = compute_batch_create_salt(42, 1, 5, 7);
        assert_eq!(a, b);
    }

    #[test]
    fn distinct_create2_addresses_across_inspector_instances_at_same_onchain_state() {
        // Two fresh inspectors fed identical (chain_id, nonce) must produce CREATE2 addresses
        // that differ when routed through the same factory with the same init code.
        let factory = Address::with_last_byte(0x42);
        let init_code = b"\x60\x80\x60\x40".as_slice();

        let mut a = InspectorStackInner::default();
        let mut b = InspectorStackInner::default();
        let salt_a = a.next_batch_create_salt(1, 5).to_be_bytes::<32>();
        let salt_b = b.next_batch_create_salt(1, 5).to_be_bytes::<32>();

        let addr_a = factory.create2_from_code(salt_a, init_code);
        let addr_b = factory.create2_from_code(salt_b, init_code);
        assert_ne!(addr_a, addr_b);
    }
}
