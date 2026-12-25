use crate::executors::{
    DURATION_BETWEEN_METRICS_REPORT, EarlyExit, Executor, FuzzTestTimer, RawCallResult, RawFailure,
    campaign::{CampaignCallKind, CampaignControl, CampaignEvent, FuzzCampaign, FuzzCampaignMode},
    corpus::{
        CorpusSyncCoordinator, GlobalCorpusMetrics, ReplayTarget, StatelessReplayTarget,
        WorkerCorpus,
    },
    should_ignore_revert, worker_seed,
};
use alloy_dyn_abi::JsonAbiExt;
use alloy_json_abi::Function;
use alloy_primitives::{
    Address, Bytes, Log, U256,
    map::{AddressHashMap, HashMap},
};
use eyre::Result;
use foundry_common::{sh_eprintln, sh_warn};
use foundry_config::FuzzConfig;
use foundry_evm_core::{
    Breakpoints, constants::MAGIC_ASSUME, decode::RevertDecoder, evm::FoundryEvmNetwork,
};
use foundry_evm_coverage::HitMaps;
use foundry_evm_fuzz::{
    BaseCounterExample, BasicTxDetails, CallDetails, CounterExample, FuzzCase, FuzzError,
    FuzzFixtures, FuzzRunMetadata, FuzzTestResult,
    strategies::{EvmFuzzState, TxGenerator},
};
use foundry_evm_traces::SparsedTraceArena;
use indicatif::ProgressBar;
use proptest::test_runner::{RngAlgorithm, TestCaseError, TestRng, TestRunner};
use rayon::iter::{IntoParallelIterator, ParallelIterator};
use serde_json::json;
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

mod frontier;
mod input_to_state;
mod types;
use frontier::FuzzBranchFrontierArtifact;
pub use frontier::{FuzzBranchFrontier, comparison_result};
pub(super) use frontier::{
    FuzzFrontierRecorder, StatefulFuzzBranchFrontierArtifact, merge_frontiers,
    write_frontier_artifact,
};
pub(super) use input_to_state::input_to_state_patches;
pub use types::{CaseOutcome, CounterExampleOutcome, FuzzOutcome};

/// Corpus syncs across workers every `SYNC_INTERVAL` runs.
const SYNC_INTERVAL: u32 = 1000;

/// Minimum number of runs per worker.
/// This is mainly to reduce the overall number of rayon jobs.
const MIN_RUNS_PER_WORKER: u32 = 64;

/// How long a worker runs before it copies the code that it shares with other workers, whose
/// frames write the same refcounts. A worker that ends earlier does not earn the copy back.
const UNSHARE_CODE_AFTER: Duration = Duration::from_millis(50);

/// A transaction and the run metadata needed to replay it.
type ReplayCase = (BasicTxDetails, Option<FuzzRunMetadata>);

struct WorkerState<FEN: FoundryEvmNetwork> {
    /// Worker identifier
    id: usize,
    /// Gas usage for all cases this worker ran
    gas_by_case: Vec<(u64, u64)>,
    /// Counterexample if this worker found one
    counterexample: Option<(BasicTxDetails, RawCallResult<FEN>)>,
    /// Labels from the last successful case, even when tracing is disabled.
    labels: Arc<AddressHashMap<String>>,
    /// Traces collected by this worker
    ///
    /// Stores up to `max_traces_to_collect` which is `config.gas_report_samples / num_workers`
    traces: Vec<SparsedTraceArena>,
    /// Runtime bytecodes for the last collected trace.
    debug_bytecodes: AddressHashMap<Bytes>,
    /// Last breakpoints from this worker
    breakpoints: Option<Breakpoints>,
    /// The input of the last collected trace and the run that generated it.
    last_case: Option<ReplayCase>,
    /// Coverage collected by this worker
    coverage: Option<HitMaps>,
    /// Logs from all cases this worker ran
    logs: Vec<Log>,
    /// Deprecated cheatcodes seen by this worker
    deprecated_cheatcodes: HashMap<&'static str, Option<&'static str>>,
    /// Number of runs this worker completed
    runs: u32,
    /// Failure reason if this worker failed
    failure: Option<TestCaseError>,
    /// Fuzz run metadata that produced the failure.
    failure_run: Option<FuzzRunMetadata>,
    /// Failed corpus replays
    failed_corpus_replays: usize,
    /// Branch frontiers captured for symbolic follow-up.
    frontiers: Vec<FuzzBranchFrontier>,
}

impl<FEN: FoundryEvmNetwork> WorkerState<FEN> {
    fn new(worker_id: usize) -> Self {
        Self {
            id: worker_id,
            gas_by_case: Vec::new(),
            counterexample: None,
            labels: Default::default(),
            traces: Vec::new(),
            debug_bytecodes: HashMap::default(),
            breakpoints: None,
            last_case: None,
            coverage: None,
            logs: Vec::new(),
            deprecated_cheatcodes: HashMap::default(),
            runs: 0,
            failure: None,
            failure_run: None,
            failed_corpus_replays: 0,
            frontiers: Vec::new(),
        }
    }
}

/// Shared state for coordinating parallel fuzz workers
struct SharedFuzzState {
    state: EvmFuzzState,
    /// Total runs across workers
    total_runs: Arc<AtomicU32>,
    /// The first failure of the campaign, see [`Self::failure_order`].
    ///
    /// Each worker draws its inputs from its own seed stream, so the worker that fails first in
    /// time depends on thread scheduling. The campaign reports the failure that is first in this
    /// order instead, which only depends on the seed and on the number of workers.
    first_failure: AtomicU64,
    /// Total rejects across workers
    total_rejects: Arc<AtomicU32>,
    /// Fuzz timer
    timer: FuzzTestTimer,
    /// Whether a worker stopped because the timer expired.
    timed_out: AtomicBool,
    /// Global corpus metrics
    global_corpus_metrics: GlobalCorpusMetrics,

    /// Global test suite early exit.
    global_early_exit: EarlyExit,
}

impl SharedFuzzState {
    fn new(state: EvmFuzzState, timeout: Option<u32>, early_exit: EarlyExit) -> Self {
        Self {
            state,
            total_runs: Arc::new(AtomicU32::new(0)),
            first_failure: AtomicU64::new(u64::MAX),
            total_rejects: Arc::new(AtomicU32::new(0)),
            timer: FuzzTestTimer::new(timeout),
            timed_out: AtomicBool::new(false),
            global_corpus_metrics: GlobalCorpusMetrics::default(),
            global_early_exit: early_exit,
        }
    }

    /// Increments the number of runs and returns the new value.
    fn increment_runs(&self) -> u32 {
        self.total_runs.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Increments and returns the new value of the number of rejected tests.
    fn increment_rejects(&self) -> u32 {
        self.total_rejects.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Returns `true` if the worker should continue after its first `runs` runs.
    ///
    /// A worker stops when a recorded failure is ordered before its next run: no failure that
    /// the worker can still find replaces the recorded one.
    fn should_continue(&self, worker_id: usize, runs: u32) -> bool {
        if self.global_early_exit.should_stop()
            || self.first_failure.load(Ordering::Relaxed) < Self::failure_order(worker_id, runs)
        {
            return false;
        }
        if self.timer.is_timed_out() {
            self.timed_out.store(true, Ordering::Relaxed);
            return false;
        }
        true
    }

    /// Returns `true` if fail-fast or Ctrl-C stopped the campaign before its timeout or
    /// `planned_runs`.
    fn interrupted(&self, planned_runs: u32) -> bool {
        self.global_early_exit.should_stop()
            && !self.timed_out.load(Ordering::Relaxed)
            && self.total_runs.load(Ordering::Relaxed) < planned_runs
    }

    /// Records that the worker failed after its first `runs` runs.
    fn record_failure(&self, worker_id: usize, runs: u32) {
        self.first_failure.fetch_min(Self::failure_order(worker_id, runs), Ordering::Relaxed);
    }

    /// Returns the worker that found the first failure and the number of runs that the worker
    /// completed before the failure.
    fn first_failure(&self) -> Option<(usize, u32)> {
        let order = self.first_failure.load(Ordering::Relaxed);
        (order != u64::MAX).then_some((order as u32 as usize, (order >> 32) as u32))
    }

    /// Orders failures by the number of runs that the worker completed before the failure, then
    /// by worker ID. This is the order in which one thread finds the failures when it runs the
    /// workers in turn, one run at a time.
    const fn failure_order(worker_id: usize, runs: u32) -> u64 {
        (runs as u64) << 32 | worker_id as u64
    }
}

/// Minimizes the calldata of a failing counterexample.
///
/// The second argument replays candidate calldata and returns whether it still fails the same
/// way. Returns the minimized calldata when it differs from the counterexample's.
pub type CounterexampleMinimizer<'a> =
    &'a dyn Fn(&BaseCounterExample, &mut dyn FnMut(&Bytes) -> bool) -> Option<Bytes>;

/// Wrapper around an [`Executor`] which provides fuzzing support using [`proptest`].
///
/// After instantiation, calling `fuzz` will proceed to hammer the deployed smart contract with
/// inputs, until it finds a counterexample. The provided [`TestRunner`] contains all the
/// configuration which can be overridden via [environment variables](proptest::test_runner::Config)
pub struct FuzzedExecutor<FEN: FoundryEvmNetwork> {
    /// The EVM executor.
    executor_f: Executor<FEN>,
    /// The fuzzer
    runner: TestRunner,
    /// The account that calls tests.
    sender: Address,
    /// The fuzz configuration.
    config: FuzzConfig,
    /// The persisted counterexample to be replayed, if any.
    persisted_failure: Option<BaseCounterExample>,
    /// An existing corpus to replay before persisting into the configured corpus directory.
    corpus_replay_dir: Option<PathBuf>,
    /// The number of parallel workers.
    num_workers: usize,
}

impl<FEN: FoundryEvmNetwork> FuzzedExecutor<FEN> {
    /// Instantiates a fuzzed executor given a testrunner
    pub fn new(
        executor: Executor<FEN>,
        runner: TestRunner,
        sender: Address,
        config: FuzzConfig,
        persisted_failure: Option<BaseCounterExample>,
        corpus_replay_dir: Option<PathBuf>,
    ) -> Self {
        let run_limit = if config.run.is_some() { 1 } else { config.runs };
        let max_workers = if run_limit == 0 {
            0
        } else if config.run.is_some() {
            1
        } else {
            Ord::max(1, run_limit / MIN_RUNS_PER_WORKER)
        };
        let num_workers = Ord::min(rayon::current_num_threads(), max_workers as usize);
        Self {
            executor_f: executor,
            runner,
            sender,
            config,
            persisted_failure,
            corpus_replay_dir,
            num_workers,
        }
    }

    /// Fuzzes the provided function, assuming it is available at the contract at `address`
    ///
    /// Returns a list of all the consumed gas and calldata of every fuzz case.
    #[allow(clippy::too_many_arguments)]
    pub fn fuzz(
        &mut self,
        func: &Function,
        fuzz_fixtures: &FuzzFixtures,
        state: EvmFuzzState,
        address: Address,
        rd: &RevertDecoder,
        progress: Option<&ProgressBar>,
        early_exit: &EarlyExit,
        tokio_handle: &tokio::runtime::Handle,
        minimize: Option<CounterexampleMinimizer<'_>>,
    ) -> Result<FuzzTestResult> {
        let shared_state = SharedFuzzState::new(state, self.config.timeout, early_exit.clone());
        // Every run would append its steps to the shared step table, so the campaign runs without
        // the debug recorder and the shown case runs again with it.
        let recorder = self.executor_f.inspector_mut().debug_recorder.take();
        // Minimization replays the counterexample and needs to know whether it failed where the
        // campaign did. On a fork, the replay can read other remote state or fail to load it.
        if minimize.is_some() {
            let forked = self.executor_f.backend().is_forked_mode();
            let inspector = self.executor_f.inspector_mut();
            if forked {
                inspector.collect_failure_provenance(true);
            } else {
                inspector.collect_campaign_failure_provenance();
            }
        }

        let worker_ids = self.worker_ids();
        debug!(n = worker_ids.len(), "spawning workers");
        let final_sync = (worker_ids.len() > 1 && self.config.corpus.corpus_dir.is_some())
            .then(|| CorpusSyncCoordinator::new(worker_ids.len()));
        let run_worker = |worker_id| {
            let _guard = tokio_handle.enter();
            let _guard = info_span!("fuzz_worker", id = worker_id).entered();
            let timer = Instant::now();
            let r = self.run_worker(
                worker_id,
                func,
                fuzz_fixtures,
                address,
                rd,
                &shared_state,
                progress,
                final_sync.as_ref(),
            );
            if r.is_err()
                && let Some(final_sync) = &final_sync
            {
                final_sync.abort();
            }
            debug!("finished in {:?}", timer.elapsed());
            r
        };
        let workers = if let Some(final_sync) = &final_sync {
            // Corpus-syncing workers block until every peer reaches the barrier, so each needs its
            // own thread: on the rayon pool a waiting job can hold the thread a peer needs.
            final_sync.run_workers(
                worker_ids
                    .into_iter()
                    .map(|worker_id| (std::thread::Builder::new(), move || run_worker(worker_id))),
            )
        } else {
            worker_ids.into_par_iter().map(run_worker).collect::<Result<Vec<_>>>()
        };

        let (mut result, mut shown_case, campaign_failure) =
            self.aggregate_results(workers?, func, &shared_state);
        if let Some(minimize) = minimize
            && let Some(campaign_failure) = campaign_failure
        {
            self.executor_f.inspector_mut().collect_failure_identity(true);
            self.minimize_counterexample(
                &mut result,
                &mut shown_case,
                &campaign_failure,
                func,
                address,
                rd,
                &shared_state,
                minimize,
            );
            self.executor_f.inspector_mut().collect_failure_identity(false);
        }
        self.executor_f.inspector_mut().collect_failure_provenance(false);
        self.executor_f.inspector_mut().debug_recorder = recorder;
        if self.executor_f.inspector().debug_recorder.is_some()
            && let Some(case) = shown_case
        {
            self.record_case(&mut result, address, case)?;
        }
        Ok(result)
    }

    /// Runs `case` again and replaces the shown trace of `result` with the one it records, along
    /// with its bytecodes and breakpoints.
    fn record_case(
        &mut self,
        result: &mut FuzzTestResult,
        address: Address,
        (tx, run): ReplayCase,
    ) -> Result<()> {
        let (_, call, success) = self.replay_case(address, tx, run.as_ref())?;
        // State outside the EVM, such as files or environment variables, can change the outcome.
        if success != result.success {
            let _ = sh_warn!(
                "the debugged fuzz case {} when run again, unlike in the campaign, so the debugger \
                 may show a different path",
                if success { "passed" } else { "failed" }
            );
        }
        result.traces = call.traces;
        result.debug_bytecodes = call.debug_bytecodes;
        result.breakpoints = call.cheatcodes.map(|cheats| cheats.breakpoints.clone());
        Ok(())
    }

    /// Runs `tx` against `address` as the campaign ran the fuzz `run`, returning the resolved
    /// transaction, the call, and whether the test passed.
    fn replay_case(
        &mut self,
        address: Address,
        mut tx: BasicTxDetails,
        run: Option<&FuzzRunMetadata>,
    ) -> Result<(BasicTxDetails, RawCallResult<FEN>, bool)> {
        if let Some(cheats) = self.executor_f.inspector_mut().cheatcodes.as_mut()
            && let Some(run) = run
            && let Some(seed) = run.seed.or(self.config.seed)
        {
            let worker = run.worker.unwrap_or(0) as usize;
            cheats.core.set_seed(Self::fuzz_run_seed(seed, worker, run.run.unwrap_or(1)));
        }
        tx.sender = self.sender;
        tx.call_details.target = address;
        tx.warp = None;
        tx.roll = None;
        self.resolve_stateless_tx_with_executor(&self.executor_f, &mut tx)?;
        let mut call = self.executor_f.call_raw(
            tx.sender,
            tx.call_details.target,
            tx.call_details.calldata.clone(),
            tx.call_details.value.unwrap_or_default(),
        )?;
        let success = should_ignore_revert(
            self.config.fail_on_revert,
            address,
            call.reverter,
            self.executor_f.inspector().extra_cheatcode_addresses(),
        ) || self.executor_f.is_raw_call_mut_success(address, &mut call);
        Ok((tx, call, success))
    }

    /// Replaces the counterexample of a failed `result` with a minimized one that fails the same
    /// way, see [`RawCallResult::failure_identity`]. Keeps the counterexample when the failure
    /// cannot be identified, a replay errors, the test is stopped, or replaying it does not
    /// reproduce the campaign's failure, see [`RawCallResult::raw_failure`].
    ///
    /// Expects failure identities and provenances to be collected.
    #[expect(clippy::too_many_arguments)]
    fn minimize_counterexample(
        &mut self,
        result: &mut FuzzTestResult,
        shown_case: &mut Option<ReplayCase>,
        campaign_failure: &RawFailure,
        func: &Function,
        address: Address,
        rd: &RevertDecoder,
        shared_state: &SharedFuzzState,
        minimize: CounterexampleMinimizer<'_>,
    ) {
        // Replays stop on Ctrl-C or fail-fast, and at the test's deadline.
        let stopped =
            || shared_state.global_early_exit.should_stop() || shared_state.timer.is_timed_out();
        if result.success || result.skipped || stopped() {
            return;
        }
        let (Some(CounterExample::Single(counterexample)), Some((tx, run))) =
            (&result.counterexample, shown_case.clone())
        else {
            return;
        };
        // External state can change the outcome of the same calldata. Only identify the failure
        // when replaying it reproduces the campaign's, from the same sites.
        let Ok((_, original, false)) = self.replay_case(address, tx.clone(), run.as_ref()) else {
            return;
        };
        let Some(expected) = original.failure_identity.filter(|_| {
            original.raw_failure().as_ref() == Some(campaign_failure)
                && !original.has_state_snapshot_failure
        }) else {
            return;
        };
        let fails_same_way = |call: &RawCallResult<FEN>, success: bool| {
            !success
                && call.result.as_ref() != MAGIC_ASSUME
                && call.skip_reason().is_none()
                && call.reverter == original.reverter
                && call.failure_identity == Some(expected)
        };
        // The minimized calldata is the last accepted candidate's, so its replay is reused.
        let mut accepted = None;
        let mut still_fails = |calldata: &Bytes| {
            if stopped() {
                return false;
            }
            let mut candidate = tx.clone();
            candidate.call_details.calldata = calldata.clone();
            // Each candidate runs alone, so host effects skipped by earlier ones do not affect it.
            self.executor_f.inspector_mut().collect_failure_identity(true);
            let Ok((candidate, call, success)) = self.replay_case(address, candidate, run.as_ref())
            else {
                return false;
            };
            let fails = fails_same_way(&call, success);
            if fails {
                accepted = Some((candidate, call));
            }
            fails
        };
        let Some(calldata) = minimize(counterexample, &mut still_fails).filter(|_| !stopped())
        else {
            return;
        };
        let Some((minimized, call)) =
            accepted.filter(|(minimized, _)| minimized.call_details.calldata == calldata)
        else {
            return;
        };

        let fuzz = counterexample.fuzz;
        let args = minimized
            .call_details
            .calldata
            .get(4..)
            .map_or_else(Vec::new, |data| func.abi_decode_input(data).unwrap_or_default());
        result.reason = call.revert_reason(rd).filter(|reason| !reason.is_empty());
        result.labels.clone_from(&call.labels);
        result.traces.clone_from(&call.traces);
        result.debug_bytecodes.clone_from(&call.debug_bytecodes);
        result.breakpoints = call.cheatcodes.as_ref().map(|cheats| cheats.breakpoints.clone());
        result.fork_block_number = call.fork_block_number;
        if !self.config.show_logs {
            result.logs.clone_from(&call.logs);
        }
        result.counterexample = Some(CounterExample::Single(
            BaseCounterExample::from_fuzz_tx(&minimized, args, call.traces)
                .with_fuzz_metadata(fuzz),
        ));
        *shown_case = Some((minimized, run));
    }

    /// Replays the persisted single-call counterexample exactly once.
    ///
    /// Unlike [`Self::fuzz`], this never falls through to generated inputs if the persisted
    /// calldata now succeeds or is rejected by `vm.assume`.
    pub fn replay_persisted_failure(
        &mut self,
        func: &Function,
        address: Address,
        rd: &RevertDecoder,
    ) -> Result<FuzzTestResult> {
        let Some(failure) = self.persisted_failure.as_ref() else {
            return Ok(FuzzTestResult {
                skipped: true,
                reason: Some("no persisted fuzz failure to replay".to_string()),
                ..Default::default()
            });
        };

        let seed = failure.fuzz.seed.or(self.config.seed);
        if let Some(cheats) = self.executor_f.inspector_mut().cheatcodes.as_mut()
            && let Some(seed) = seed
        {
            let run = failure.fuzz.run.unwrap_or(1);
            let worker = failure.fuzz.worker.unwrap_or(0) as usize;
            cheats.core.set_seed(Self::fuzz_run_seed(seed, worker, run));
        }

        let mut tx = BasicTxDetails {
            warp: None,
            roll: None,
            sender: self.sender,
            call_details: CallDetails {
                target: address,
                calldata: failure.calldata.clone(),
                value: failure.value,
                gas_price: None,
                gas_starvation: None,
            },
        };
        self.resolve_stateless_tx_with_executor(&self.executor_f, &mut tx)?;
        let mut call = self.executor_f.call_raw(
            tx.sender,
            tx.call_details.target,
            tx.call_details.calldata.clone(),
            tx.call_details.value.unwrap_or_default(),
        )?;
        if call.result.as_ref() == MAGIC_ASSUME {
            return Ok(FuzzTestResult {
                skipped: true,
                reason: Some("persisted fuzz failure rejected by `vm.assume`".to_string()),
                ..Default::default()
            });
        }
        if let Some(reason) = call.skip_reason() {
            return Ok(FuzzTestResult { skipped: true, reason: reason.0, ..Default::default() });
        }

        let (breakpoints, deprecated_cheatcodes) =
            call.cheatcodes.as_ref().map_or_else(Default::default, |cheats| {
                (cheats.breakpoints.clone(), cheats.deprecated.clone())
            });
        let success = should_ignore_revert(
            self.config.fail_on_revert,
            address,
            call.reverter,
            self.executor_f.inspector().extra_cheatcode_addresses(),
        ) || self.executor_f.is_raw_call_mut_success(address, &mut call);

        let mut result = FuzzTestResult {
            success,
            labels: call.labels.clone(),
            debug_bytecodes: call.debug_bytecodes.clone(),
            breakpoints: Some(breakpoints),
            deprecated_cheatcodes,
            fork_block_number: call.fork_block_number,
            ..Default::default()
        };

        if success {
            result.first_case = FuzzCase { gas: call.gas_used, stipend: call.stipend };
            result.gas_by_case.push((call.gas_used, call.stipend));
            result.line_coverage = call.line_coverage;
            result.traces = call.traces;
        } else {
            let reason = call
                .skip_reason()
                .map(|reason| reason.to_string())
                .or_else(|| call.revert_reason(rd));
            result.reason = reason;
            let args = tx
                .call_details
                .calldata
                .get(4..)
                .map_or_else(Vec::new, |data| func.abi_decode_input(data).unwrap_or_default());
            result.traces.clone_from(&call.traces);
            result.counterexample = Some(CounterExample::Single(
                BaseCounterExample::from_fuzz_tx(&tx, args, call.traces).with_fuzz_metadata(
                    FuzzRunMetadata::new(
                        seed,
                        failure.fuzz.run,
                        Some(failure.fuzz.worker.unwrap_or(0)),
                    ),
                ),
            ));
        }
        result.logs = call.logs;

        Ok(result)
    }

    /// Granular and single-step function that runs only one fuzz and returns either a `CaseOutcome`
    /// or a `CounterExampleOutcome`
    #[expect(clippy::too_many_arguments)]
    fn single_fuzz(
        &self,
        executor: &mut Executor<FEN>,
        func: &Function,
        address: Address,
        mut tx: BasicTxDetails,
        coverage_metrics: &mut WorkerCorpus,
        frontier_recorder: &mut FuzzFrontierRecorder,
        fuzz_run: Option<&FuzzRunMetadata>,
    ) -> Result<FuzzOutcome<FEN>, TestCaseError> {
        tx.sender = self.sender;
        tx.call_details.target = address;
        tx.warp = None;
        tx.roll = None;
        self.resolve_stateless_tx_with_executor(executor, &mut tx)
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let campaign = FuzzCampaign::new(FuzzCampaignMode::Stateless);
        let mut state = (executor, tx);
        let mut cmp_values = Vec::new();
        let mut checked = None;
        campaign
            .run_sequence(
                &mut state,
                1,
                |state| (state.0, &mut state.1),
                |_| 0,
                |_| false,
                |_, event| {
                    match event {
                        CampaignEvent::Feedback(call) => {
                            cmp_values = call.evm_cmp_values.take().unwrap_or_default();
                        }
                        CampaignEvent::Check { result, kind, .. } => {
                            checked = Some((
                                result.take().expect("campaign check result is available"),
                                kind,
                            ));
                            return Ok(CampaignControl::Stop);
                        }
                        CampaignEvent::Advance | CampaignEvent::Next { .. } => {
                            unreachable!("depth-one campaigns cannot advance")
                        }
                        CampaignEvent::PostCheck => {}
                    }
                    Ok(CampaignControl::Continue)
                },
            )
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let (mut call, kind) = checked.expect("depth-one campaign emits a check event");
        let tx = state.1.clone();

        // Handle `vm.assume` before recording coverage or persisting the input.
        if kind == CampaignCallKind::AssumptionRejected {
            // Account for the attempted corpus mutation without retaining or crediting the input.
            coverage_metrics.process_inputs(&[], &[], &[], false, None);
            return Err(TestCaseError::reject(FuzzError::AssumeReject));
        }

        if call.skip_reason().is_some() {
            // Account for the attempted corpus mutation without retaining or crediting the input.
            coverage_metrics.process_inputs(&[], &[], &[], false, None);
        } else {
            let new_coverage = coverage_metrics.merge_edge_coverage(&mut call);
            // `new_coverage` is only meaningful when edge coverage is collected; otherwise
            // `merge_edge_coverage` always returns `false`, so record it as unknown for frontiers.
            let frontier_new_coverage =
                self.config.corpus.collect_edge_coverage().then_some(new_coverage);
            frontier_recorder.capture_call(
                fuzz_run,
                std::slice::from_ref(&tx),
                0,
                &cmp_values,
                frontier_new_coverage,
            );
            let patches = if new_coverage && self.config.corpus.mutates_evm_comparisons() {
                input_to_state_patches(state.0, &tx, func, &cmp_values, false)
            } else {
                Vec::new()
            };
            coverage_metrics.process_inputs(
                std::slice::from_ref(&tx),
                &[cmp_values],
                &[patches],
                new_coverage,
                None,
            );
        }

        let (breakpoints, deprecated_cheatcodes) =
            call.cheatcodes.as_ref().map_or_else(Default::default, |cheats| {
                (cheats.breakpoints.clone(), cheats.deprecated.clone())
            });

        // Consider call success if test should not fail on reverts and reverter is not the test
        // address or one of the network's cheatcode contracts.
        let success = should_ignore_revert(
            self.config.fail_on_revert,
            address,
            call.reverter,
            state.0.inspector().extra_cheatcode_addresses(),
        ) || state.0.is_raw_call_mut_success(address, &mut call);

        if success {
            Ok(FuzzOutcome::Case(CaseOutcome {
                case: FuzzCase { gas: call.gas_used, stipend: call.stipend },
                labels: call.labels,
                traces: call.traces,
                debug_bytecodes: call.debug_bytecodes,
                coverage: call.line_coverage,
                breakpoints,
                logs: call.logs,
                deprecated_cheatcodes,
            }))
        } else {
            Ok(FuzzOutcome::CounterExample(CounterExampleOutcome {
                counterexample: (tx, call),
                breakpoints,
            }))
        }
    }

    fn resolve_stateless_tx_with_executor(
        &self,
        executor: &Executor<FEN>,
        tx: &mut BasicTxDetails,
    ) -> Result<()> {
        tx.call_details.value = match tx.call_details.value {
            Some(requested) if !requested.is_zero() => {
                let value = requested.min(executor.get_balance(tx.sender)?);
                (!value.is_zero()).then_some(value)
            }
            _ => None,
        };
        Ok(())
    }

    /// Aggregates worker results, returning the shown input and its run along with the outcome
    /// of the campaign's failing call, if any.
    fn aggregate_results(
        &self,
        mut workers: Vec<WorkerState<FEN>>,
        func: &Function,
        shared_state: &SharedFuzzState,
    ) -> (FuzzTestResult, Option<ReplayCase>, Option<RawFailure>) {
        self.write_branch_frontiers(&mut workers, func);

        let mut result = FuzzTestResult::default();
        if workers.is_empty() {
            result.success = true;
            return (result, None, None);
        }

        // Find the worker of the last run, in the order of `SharedFuzzState::failure_order`. Set
        // `failed_corpus_replays`.
        let mut last_run_worker = None;
        for (i, worker) in workers.iter().enumerate() {
            if last_run_worker.is_none_or(|(runs, _)| worker.runs >= runs) {
                last_run_worker = Some((worker.runs, i));
            }

            // Only set replays from master which is responsible for replaying persisted corpus.
            if worker.id == 0 {
                result.failed_corpus_replays = worker.failed_corpus_replays;
            }
        }
        let (_, last_run_worker_idx) = last_run_worker.expect("at least one worker");
        let mut output_worker_idx = last_run_worker_idx;
        let shown_case;
        let mut campaign_failure = None;

        if let Some((failed_worker_id, failed_runs)) = shared_state.first_failure() {
            result.success = false;

            // The workers stop at different runs, so only keep the cases that are ordered before
            // the failure.
            for worker in &mut workers {
                let cases = failed_runs as usize + usize::from(worker.id < failed_worker_id);
                worker.gas_by_case.truncate(cases);
            }

            let failed_worker_idx = workers.iter().position(|w| w.id == failed_worker_id).unwrap();
            output_worker_idx = failed_worker_idx;
            let failed_worker = &mut workers[failed_worker_idx];

            let counterexample = failed_worker.counterexample.take();
            // Only classify magic skip payloads minted by the skip cheatcode.
            let skip_reason = counterexample.as_ref().and_then(|(_, call)| call.skip_reason());
            shown_case =
                counterexample.as_ref().map(|(tx, _)| (tx.clone(), failed_worker.failure_run));
            if let Some((_, call)) = &counterexample {
                result.labels.clone_from(&call.labels);
                result.traces.clone_from(&call.traces);
                result.debug_bytecodes.clone_from(&call.debug_bytecodes);
                result.breakpoints = call.cheatcodes.as_ref().map(|c| c.breakpoints.clone());
                result.fork_block_number = call.fork_block_number;
            }

            match &failed_worker.failure {
                Some(TestCaseError::Fail(reason)) => {
                    let reason = reason.to_string();
                    result.reason = (!reason.is_empty()).then_some(reason);
                    if let Some((tx, call)) = counterexample {
                        campaign_failure = call.raw_failure();
                        let args =
                            tx.call_details.calldata.get(4..).map_or_else(Vec::new, |data| {
                                func.abi_decode_input(data).unwrap_or_default()
                            });
                        let fuzz = failed_worker.failure_run.unwrap_or_default();
                        result.counterexample = Some(CounterExample::Single(
                            BaseCounterExample::from_fuzz_tx(&tx, args, call.traces)
                                .with_fuzz_metadata(FuzzRunMetadata::new(
                                    fuzz.seed.or(self.config.seed),
                                    fuzz.run,
                                    fuzz.worker,
                                )),
                        ));
                    }
                }
                Some(TestCaseError::Reject(reason)) => {
                    let reason = reason.to_string();
                    result.reason = (!reason.is_empty()).then_some(reason);
                }
                None => {}
            }
            if let Some(reason) = skip_reason {
                result.skipped = true;
                result.reason = reason.0;
            }
        } else {
            let last_run_worker = &mut workers[last_run_worker_idx];
            result.success = true;
            let planned_runs = if self.config.run.is_some() { 1 } else { self.config.runs };
            if shared_state.interrupted(planned_runs) {
                result.skipped = true;
                result.reason = Some("interrupted".to_string());
            }
            result.labels = std::mem::take(&mut last_run_worker.labels);
            // The gas report already includes the displayed trace.
            result.traces = last_run_worker.traces.pop();
            result.debug_bytecodes.clone_from(&last_run_worker.debug_bytecodes);
            result.breakpoints = last_run_worker.breakpoints.clone();
            shown_case = last_run_worker.last_case.clone();
        }

        if !self.config.show_logs {
            result.logs = workers[output_worker_idx].logs.clone();
        }

        for mut worker in workers {
            result.gas_by_case.append(&mut worker.gas_by_case);
            if self.config.show_logs {
                result.logs.append(&mut worker.logs);
            }
            result
                .gas_report_traces
                .extend(worker.traces.into_iter().map(SparsedTraceArena::into_gas_report_arena));
            HitMaps::merge_opt(&mut result.line_coverage, worker.coverage);
            result.deprecated_cheatcodes.extend(worker.deprecated_cheatcodes);
        }
        // The cases are in worker order.
        if let Some(&(gas, stipend)) = result.gas_by_case.first() {
            result.first_case = FuzzCase { gas, stipend };
        }

        (result, shown_case, campaign_failure)
    }

    fn write_branch_frontiers(&self, workers: &mut [WorkerState<FEN>], func: &Function) {
        let Some(frontier_dir) = &self.config.corpus.frontier_dir else {
            return;
        };
        let limit = self.config.corpus.frontier_limit;
        if limit == 0 {
            return;
        }

        let frontiers = frontier::merge_frontiers(
            limit,
            workers.iter_mut().flat_map(|worker| worker.frontiers.drain(..)),
        );
        if frontiers.is_empty() {
            return;
        }

        let artifact = FuzzBranchFrontierArtifact::new(func, limit, frontiers);
        if let Err(err) = frontier::write_frontier_artifact(frontier_dir, &artifact) {
            warn!(%err, path = ?frontier_dir, "failed to write fuzz branch frontier artifact");
        }
    }

    /// Runs a single fuzz worker
    #[allow(clippy::too_many_arguments)]
    fn run_worker(
        &self,
        worker_id: usize,
        func: &Function,
        fuzz_fixtures: &FuzzFixtures,
        address: Address,
        rd: &RevertDecoder,
        shared_state: &SharedFuzzState,
        progress: Option<&ProgressBar>,
        final_sync: Option<&CorpusSyncCoordinator>,
    ) -> Result<WorkerState<FEN>> {
        // Prepare
        let fuzz_seed = shared_state.state.fork();
        let generator = TxGenerator::stateless(
            fuzz_seed.clone(),
            fuzz_fixtures.clone(),
            address,
            self.sender,
            func.clone(),
            self.config.dictionary.dictionary_weight,
            self.config.corpus.payable_value_weight,
        );
        let fuzz_state = fuzz_seed.stateless_worker();
        let generator = foundry_evm_fuzz::sequence::SequenceGenerator::stateless_with_fixtures(
            generator,
            fuzz_state.clone(),
            fuzz_fixtures.clone(),
            func.clone(),
            &self.config.corpus,
        )?;

        let replay_target = ReplayTarget {
            stateless: Some(StatelessReplayTarget { function: func, address }),
            fuzzed_contracts: None,
            dynamic: None,
            senders: None,
        };
        let mut corpus = WorkerCorpus::new(
            worker_id,
            self.config.corpus.clone(),
            generator,
            self.corpus_replay_dir.as_deref(),
            // Master worker replays the persisted corpus using the executor
            (worker_id == 0).then_some(&self.executor_f),
            replay_target,
        )?;
        let mut executor = self.executor_f.clone();
        // Workers run on separate threads, so each gets its own copy of the shared cheatcode state.
        if rayon::current_num_threads() > 1
            && let Some(cheatcodes) = &mut executor.inspector_mut().cheatcodes
        {
            cheatcodes.core.unshare();
        }
        let frontier_limit = if self.config.corpus.capture_branch_frontiers() {
            self.config.corpus.frontier_limit
        } else {
            0
        };
        let mut frontier_recorder = FuzzFrontierRecorder::new(frontier_limit);

        let mut worker = WorkerState::new(worker_id);
        // We want to collect at least one trace which will be displayed to user.
        let max_traces_to_collect =
            std::cmp::max(1, self.config.gas_report_samples / self.num_workers as u32);

        let worker_runs = self.runs_per_worker(worker_id);
        debug!(worker_runs);

        let mut runner_config = self.runner.config().clone();
        runner_config.cases = worker_runs;

        let mut runner = if let Some(seed) = self.config.seed {
            let worker_seed = worker_seed(seed, worker_id as u32);
            trace!(target: "forge::test", ?worker_seed, "deterministic seed for worker {worker_id}");
            let rng = TestRng::from_seed(RngAlgorithm::ChaCha, &worker_seed.to_be_bytes::<32>());
            TestRunner::new_with_rng(runner_config, rng)
        } else {
            TestRunner::new(runner_config)
        };

        if let Some(target_run) = self.config.run {
            for _ in 1..target_run {
                if let Err(err) = corpus.new_sequence(&mut runner) {
                    worker.failure = Some(TestCaseError::fail(format!(
                        "failed to generate fuzzed input in worker {}: {err}",
                        worker.id
                    )));
                    shared_state.record_failure(worker_id, worker.runs);
                    return Ok(worker);
                }
            }
        }
        let mut generated_inputs = 0;

        let mut persisted_failure =
            self.persisted_failure.as_ref().filter(|_| worker_id == 0 && self.config.run.is_none());

        // Offset to stagger corpus syncs across workers; so that workers don't sync at the same
        // time.
        let sync_offset = (worker_id as u32).saturating_mul(100);
        let sync_threshold = SYNC_INTERVAL + sync_offset;
        let mut runs_since_sync = sync_threshold; // Always sync at the start.
        let mut last_metrics_report = Instant::now();
        let started = Instant::now();
        let mut shares_code = rayon::current_num_threads() > 1;
        // Continue while:
        // 1. Global state allows (not timed out, not at global limit, no failure ordered before the
        //    next run)
        // 2. Worker hasn't reached its specific run limit
        'stop: while shared_state.should_continue(worker_id, worker.runs)
            && worker.runs < worker_runs
        {
            if shares_code && started.elapsed() >= UNSHARE_CODE_AFTER {
                executor.backend_mut().unshare_code();
                shares_code = false;
            }

            // The number of runs that the worker completed before this one.
            let runs = worker.runs;
            // If counterexample recorded, replay it first, without incrementing runs.
            let (input, fuzz_run, is_persisted_replay) = if worker_id == 0
                && let Some(failure) = persisted_failure.take()
                && failure.calldata.get(..4).is_some_and(|selector| func.selector() == selector)
            {
                let seed = failure.fuzz.seed.or(self.config.seed);
                if let Some(cheats) = executor.inspector_mut().cheatcodes.as_mut()
                    && let Some(seed) = seed
                {
                    let run = failure.fuzz.run.unwrap_or(1);
                    let worker = failure.fuzz.worker.unwrap_or(worker_id as u32) as usize;
                    cheats.core.set_seed(Self::fuzz_run_seed(seed, worker, run));
                }

                (
                    BasicTxDetails {
                        warp: None,
                        roll: None,
                        sender: self.sender,
                        call_details: CallDetails {
                            target: address,
                            calldata: failure.calldata.clone(),
                            value: failure.value,
                            gas_price: None,
                            gas_starvation: None,
                        },
                    },
                    Some(FuzzRunMetadata::new(
                        seed,
                        failure.fuzz.run,
                        Some(failure.fuzz.worker.unwrap_or(worker_id as u32)),
                    )),
                    true,
                )
            } else {
                runs_since_sync += 1;
                if runs_since_sync >= sync_threshold {
                    let timer = Instant::now();
                    corpus.sync(
                        self.num_workers,
                        &executor,
                        replay_target,
                        &shared_state.global_corpus_metrics,
                    )?;
                    trace!("finished corpus sync in {:?}", timer.elapsed());
                    runs_since_sync = 0;
                }

                let fuzz_run = self.config.run.unwrap_or_else(|| {
                    generated_inputs += 1;
                    generated_inputs
                });
                if let Some(cheats) = executor.inspector_mut().cheatcodes.as_mut()
                    && let Some(seed) = self.config.seed
                {
                    cheats.core.set_seed(Self::fuzz_run_seed(seed, worker_id, fuzz_run));
                }

                let input = match corpus.new_sequence(&mut runner) {
                    Ok(plan) => plan.into_first(),
                    Err(err) => {
                        worker.failure = Some(TestCaseError::fail(format!(
                            "failed to generate fuzzed input in worker {}: {err}",
                            worker.id
                        )));
                        shared_state.record_failure(worker_id, runs);
                        break 'stop;
                    }
                };

                (
                    input,
                    Some(FuzzRunMetadata::new(
                        self.config.seed,
                        Some(fuzz_run),
                        Some(worker_id as u32),
                    )),
                    false,
                )
            };

            let mut inc_runs = || {
                let total_runs = shared_state.increment_runs();
                debug_assert!(
                    shared_state.timer.is_enabled()
                        || total_runs
                            <= if self.config.run.is_some() { 1 } else { self.config.runs },
                    "worker runs were not distributed correctly"
                );
                worker.runs += 1;
                if let Some(progress) = progress {
                    progress.inc(1);
                }
            };

            let case_input = input.clone();
            match self.single_fuzz(
                &mut executor,
                func,
                address,
                input,
                &mut corpus,
                &mut frontier_recorder,
                fuzz_run.as_ref(),
            ) {
                Ok(fuzz_outcome) => match fuzz_outcome {
                    FuzzOutcome::Case(case) => {
                        if is_persisted_replay {
                            continue 'stop;
                        }
                        inc_runs();

                        if worker_id == 0 && self.config.corpus.collect_edge_coverage() {
                            if let Some(progress) = progress {
                                corpus.sync_metrics(&shared_state.global_corpus_metrics);
                                progress
                                    .set_message(format!("{}", shared_state.global_corpus_metrics));
                            } else if last_metrics_report.elapsed()
                                > DURATION_BETWEEN_METRICS_REPORT
                            {
                                corpus.sync_metrics(&shared_state.global_corpus_metrics);
                                // Display metrics inline.
                                let metrics = json!({
                                    "timestamp": SystemTime::now()
                                        .duration_since(UNIX_EPOCH)?
                                        .as_secs(),
                                    "test": func.name,
                                    "metrics": shared_state.global_corpus_metrics.load(),
                                });
                                let _ = sh_eprintln!("{metrics}");
                                last_metrics_report = Instant::now();
                            }
                        }

                        worker.gas_by_case.push((case.case.gas, case.case.stipend));
                        worker.labels = case.labels;

                        if let Some(call_traces) = case.traces {
                            if worker.traces.len() == max_traces_to_collect as usize {
                                worker.traces.pop();
                            }
                            worker.traces.push(call_traces);
                            worker.debug_bytecodes = case.debug_bytecodes;
                            worker.breakpoints = Some(case.breakpoints);
                            worker.last_case = Some((case_input, fuzz_run));
                        }

                        // Always store logs from the last run in test_data.logs for display at
                        // verbosity >= 2. When show_logs is true,
                        // accumulate all logs. When false, only keep the last run's logs.
                        if self.config.show_logs {
                            worker.logs.extend(case.logs);
                        } else {
                            worker.logs = case.logs;
                        }

                        HitMaps::merge_opt(&mut worker.coverage, case.coverage);
                        worker.deprecated_cheatcodes = case.deprecated_cheatcodes;
                    }
                    FuzzOutcome::CounterExample(CounterExampleOutcome {
                        counterexample: mut outcome,
                        ..
                    }) => {
                        // Keep the lines the failing input ran, as a failing unit test does.
                        HitMaps::merge_opt(&mut worker.coverage, outcome.1.line_coverage.take());
                        if !is_persisted_replay {
                            inc_runs();
                        }
                        worker.failure_run = fuzz_run;

                        let reason = outcome.1.revert_reason(rd);
                        if self.config.show_logs {
                            worker.logs.extend(outcome.1.logs.clone());
                        } else {
                            worker.logs.clone_from(&outcome.1.logs);
                        }
                        worker.counterexample = Some(outcome);
                        worker.failure = Some(TestCaseError::fail(reason.unwrap_or_default()));
                        shared_state.record_failure(worker_id, runs);
                        break 'stop;
                    }
                },
                Err(err) => match err {
                    TestCaseError::Fail(_) => {
                        worker.failure = Some(err);
                        shared_state.record_failure(worker_id, runs);
                        break 'stop;
                    }
                    TestCaseError::Reject(_) => {
                        // The persisted replay is not part of the campaign, so its reject does
                        // not count against `max_test_rejects`.
                        if is_persisted_replay {
                            continue 'stop;
                        }
                        let max = self.config.max_test_rejects;

                        let total = shared_state.increment_rejects();

                        // Update progress bar to reflect rejected runs.
                        // TODO(dani): (pre-existing) conflicts with corpus metrics `set_message`
                        if !self.config.corpus.collect_edge_coverage()
                            && let Some(progress) = progress
                        {
                            progress.set_message(format!("([{total}] rejected)"));
                        }

                        if max > 0 && total > max {
                            worker.failure =
                                Some(TestCaseError::reject(FuzzError::TooManyRejects(max)));
                            shared_state.record_failure(worker_id, runs);
                            break 'stop;
                        }
                    }
                },
            }
        }

        if let Some(final_sync) = final_sync {
            corpus.finalize_sync(&executor, replay_target, final_sync)?;
        }

        if worker_id == 0 {
            worker.failed_corpus_replays = corpus.failed_replays;
        }
        worker.frontiers = frontier_recorder.into_frontiers();

        // Logs stats
        trace!("worker {worker_id} fuzz stats");
        fuzz_state.log_stats();

        Ok(worker)
    }

    /// Determines the number of runs per worker.
    const fn runs_per_worker(&self, worker_id: usize) -> u32 {
        let worker_id = worker_id as u32;
        let total_runs = if self.config.run.is_some() { 1 } else { self.config.runs };
        let n = self.num_workers as u32;
        let runs = total_runs / n;
        let remainder = total_runs % n;
        // Distribute the remainder evenly among the first `remainder` workers,
        // assuming `worker_id` is in `0..n`.
        if worker_id < remainder { runs + 1 } else { runs }
    }

    /// Returns the worker IDs to execute.
    fn worker_ids(&self) -> Vec<usize> {
        if self.config.run.is_some() {
            vec![self.config.worker.unwrap_or(0) as usize]
        } else {
            (0..self.num_workers).collect()
        }
    }

    /// Derives the deterministic RNG seed for cheatcode randomness in a worker-local run.
    fn fuzz_run_seed(seed: U256, worker_id: usize, run: u32) -> U256 {
        worker_seed(seed, worker_id as u32).wrapping_add(U256::from(run.saturating_sub(1)))
    }
}
