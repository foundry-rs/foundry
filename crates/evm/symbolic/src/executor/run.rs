use super::*;
use foundry_evm::executors::should_ignore_revert;
use std::{
    any::Any,
    cmp::Reverse,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    sync::{Condvar, PoisonError},
};

/// How many nonces of each account the search for the contracts it created in setup tries.
const MAX_SETUP_CREATE_NONCES: u64 = 1_000;

impl SymbolicExecutor {
    /// Creates a symbolic executor from Foundry's symbolic configuration.
    ///
    /// The configured solver command is not executed here. Solver availability is
    /// checked by [`Self::run`] so construction remains cheap and side-effect free.
    ///
    /// The executor owns an isolated solver backend and symbolic world overlay. Create
    /// a fresh executor when a caller needs independent solver query accounting.
    pub fn new(config: SymbolicConfig) -> Self {
        let solver = SmtLibSubprocessSolver::from_config(&config);
        Self {
            config,
            cx: SymCx::new(),
            solver,
            deferred_incomplete: None,
            dropped_paths: 0,
            deadline: None,
            nested_deferred_mode: DeferredPathMode::Skip,
            stateless_retry_safe: true,
            folded_slots: FoldedSlots::default(),
            equivalence: None,
            equivalence_side_a_calls: None,
            loop_invariant: LoopInvariantState::default(),
            loop_merge: LoopMerge::default(),
            cut_loops: Vec::new(),
            loop_check_time: Duration::ZERO,
            summary_cache: SummaryCache::default(),
            summary_extraction: None,
            unwritten_storage_counterexample: None,
            unwritten_storage_sequence: None,
            unobserved_sender: None,
            lenient_fuzz_target: None,
            suite_used_length_keys: Vec::new(),
        }
    }

    /// Returns the wall-clock deadline of the last run, if it had one.
    pub const fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// Whether an equivalence check leaves out inputs that run out of gas.
    pub(super) fn ignores_out_of_gas(&self) -> bool {
        self.equivalence.is_some_and(|mode| mode.ignore_out_of_gas)
    }

    /// Whether `GAS` is an ordinary unconstrained symbol, as in an equivalence check.
    pub(super) const fn symbolic_gas(&self) -> bool {
        self.equivalence.is_some()
    }

    pub(super) fn reset_run_state(&mut self, use_wall_clock_deadline: bool) {
        self.solver.clear_context_caches();
        self.cx = SymCx::new();
        self.deferred_incomplete = None;
        self.dropped_paths = 0;
        self.nested_deferred_mode = DeferredPathMode::Skip;
        self.stateless_retry_safe = true;
        self.loop_invariant.reset();
        self.loop_merge.reset();
        self.cut_loops.clear();
        self.loop_check_time = Duration::ZERO;
        self.summary_cache.clear();
        self.summary_extraction = None;
        self.equivalence_side_a_calls = None;
        self.unwritten_storage_counterexample = None;
        self.unwritten_storage_sequence = None;
        self.lenient_fuzz_target = None;
        self.suite_used_length_keys.clear();
        let deadline = if use_wall_clock_deadline { self.timeout_deadline() } else { None };
        self.set_deadline(deadline);
    }

    /// Updates the run's wall-clock deadline across the executor and expression context.
    pub(super) fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
        self.cx.set_deadline(deadline);
    }

    /// Resets the state of a new run against `executor` and checks that the solver is available.
    fn begin_run(
        &mut self,
        executor: &ExecutorView<'_>,
        use_wall_clock_deadline: bool,
    ) -> Result<(), SymbolicError> {
        self.begin_run_with_cx(executor, use_wall_clock_deadline, SymCx::new())
    }

    fn begin_run_with_cx(
        &mut self,
        executor: &ExecutorView<'_>,
        use_wall_clock_deadline: bool,
        cx: SymCx,
    ) -> Result<(), SymbolicError> {
        self.reset_run_state(use_wall_clock_deadline);
        self.cx = cx;
        self.cx.set_deadline(self.deadline);
        // Record the preimages of the CREATE2 deployments and Keccak hashes setup made, so a
        // later CREATE2 address compares with theirs and a storage slot setup hashed, such as a
        // mapping entry, compares with a symbolic one.
        for (_, deployer, salt, initcode) in executor.setup_create2_deployments() {
            let salt = SymExpr::constant(&mut self.cx, (*salt).into());
            let deployer = SymExpr::constant(&mut self.cx, address_word(*deployer));
            concrete_initcode_create2_address_word(&mut self.cx, &deployer, salt, initcode);
        }
        for (&hash, input) in executor.setup_keccak_preimages().into_iter().flatten() {
            if is_create_address_input(input) {
                let bytes = input
                    .iter()
                    .map(|&byte| SymExpr::constant(&mut self.cx, U256::from(byte)))
                    .collect();
                self.cx.record_derived_address_preimage(hash.into(), bytes);
            } else {
                self.cx.record_concrete_keccak_preimage_bytes(hash.into(), input);
            }
        }
        // Record also those of the default caller, which created the test contract, and of the
        // contracts that setup created with CREATE, found by trying the nonces of each account.
        // Where the bounded search misses one, a comparison with it can end incomplete.
        let mut forge_accounts = vec![DEFAULT_CALLER_PREIMAGE];
        // On a fork, a hashed address may name an account of the chain that the run reads as empty.
        // The comparisons with the other accounts that Forge installs stay open there, so that a
        // test which depends on such a read ends incomplete.
        if executor.active_fork_id.is_none() {
            forge_accounts.extend(FORGE_ACCOUNT_PREIMAGES);
            let deployer = SymExpr::constant(&mut self.cx, address_word(HISTORY_DEPLOYER));
            create_hash_address_word(&mut self.cx, &deployer, 0);
        }
        for bytes in forge_accounts {
            let preimage = bytes
                .iter()
                .map(|&byte| SymExpr::constant(&mut self.cx, U256::from(byte)))
                .collect();
            self.cx.record_derived_address_preimage(keccak256(bytes).into(), preimage);
        }
        let mut accounts = executor.account_addresses.clone();
        accounts.sort_unstable();
        for &creator in &accounts {
            let nonce = executor.backend.basic(creator)?.map_or(0, |info| info.nonce);
            for nonce in 0..nonce.min(MAX_SETUP_CREATE_NONCES) {
                if accounts.binary_search(&creator.create(nonce)).is_ok() {
                    let creator = SymExpr::constant(&mut self.cx, address_word(creator));
                    create_hash_address_word(&mut self.cx, &creator, nonce);
                }
            }
        }
        self.solver.check_available()
    }

    /// Returns the configured timeout, if there is one.
    pub(super) fn timeout(&self) -> Option<Duration> {
        self.config
            .timeout
            .filter(|seconds| *seconds > 0)
            .map(|seconds| Duration::from_secs(seconds.into()))
    }

    /// Returns the deadline one configured timeout from now, if a timeout is configured.
    pub(super) fn timeout_deadline(&self) -> Option<Instant> {
        self.timeout().map(|timeout| Instant::now() + timeout)
    }

    pub(super) fn check_timeout(&self) -> Result<(), SymbolicError> {
        if self.cx.is_timed_out()
            || self.deadline.is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Err(SymbolicError::Timeout(self.config.timeout.unwrap_or_default()));
        }
        Ok(())
    }

    /// Defers an incomplete result until all counterexample-producing modeled paths are explored.
    pub(super) fn defer_incomplete(&mut self, reason: &'static str) {
        self.defer_over_hard_arithmetic(DeferredIncomplete::Unsupported(reason));
    }

    /// Leaves the current pass incomplete once it finds out too late that a contract which it
    /// created at a symbolic address may be at a constant one. Another pass knows this in time, see
    /// [`SymCx::repeat_pass`].
    pub(super) fn defer_missed_created_address(&mut self) {
        if self.cx.missed_created_address() {
            self.defer_incomplete("created contract at an address that was taken for another");
        }
    }

    /// Defers `reason` unless a reason other than hard arithmetic is already deferred.
    pub(super) fn defer_over_hard_arithmetic(&mut self, reason: DeferredIncomplete) {
        if self
            .deferred_incomplete
            .is_none_or(|reason| reason == DeferredIncomplete::HardArithmetic)
        {
            self.deferred_incomplete = Some(reason);
        }
    }

    /// Defers a solver-unknown result while continuing with decidable sibling paths.
    ///
    /// The run can then no longer pass, so like the deferred hard-arithmetic phase, the search
    /// for counterexamples that remains is bounded by one timeout, which started when the solver
    /// first left the query undecided.
    pub(super) fn defer_solver_unknown(&mut self) {
        self.defer_over_hard_arithmetic(DeferredIncomplete::SolverUnknown);
        if self.deadline.is_none() {
            let deadline = self.solver.unknown_deadline().or_else(|| self.timeout_deadline());
            self.set_deadline(deadline);
        }
    }

    /// Drops a path that reached the depth limit while continuing with its siblings.
    pub(super) fn drop_path_at_depth_limit(&mut self) -> Result<(), SymbolicError> {
        let limit = SymbolicError::DepthLimit(self.config.execution_depth());
        self.drop_path(DeferredIncomplete::DepthLimit, limit)
    }

    /// Drops a path that needs something that is not modeled while continuing with its siblings,
    /// which may still fail without it.
    pub(super) fn drop_unsupported_path(
        &mut self,
        reason: &'static str,
    ) -> Result<(), SymbolicError> {
        self.drop_path(DeferredIncomplete::Unsupported(reason), SymbolicError::Unsupported(reason))
    }

    /// Drops a path for `reason`, or ends the run with `err` once it dropped too many.
    ///
    /// Like after a solver-unknown result, the search for counterexamples that remains is bounded
    /// by one timeout. Without a timeout, only the path limit bounds the paths dropped here.
    fn drop_path(
        &mut self,
        reason: DeferredIncomplete,
        err: SymbolicError,
    ) -> Result<(), SymbolicError> {
        self.defer_over_hard_arithmetic(reason);
        self.start_timeout_if_unset();
        self.dropped_paths += 1;
        if self.dropped_paths >= self.config.path_width() { Err(err) } else { Ok(()) }
    }

    /// Defers an incomplete result for a hard-arithmetic branch skipped by nested execution.
    pub(super) fn defer_hard_arithmetic(&mut self) {
        self.deferred_incomplete.get_or_insert(DeferredIncomplete::HardArithmetic);
    }

    pub(super) fn is_sat_with_state(
        &mut self,
        state: &PathState,
        constraints: &[SymBoolExpr],
    ) -> Result<bool, SymbolicError> {
        let replayable_storage = state.world.replay_storage_symbols();
        self.solver.is_sat_with_replayable_storage(
            &mut self.cx,
            constraints,
            &replayable_storage,
            &mut state.witness.clone(),
        )
    }

    /// Returns the branch feasibility of `state`'s constraints.
    pub(super) fn branch_feasibility_with_state(
        &mut self,
        state: &mut PathState,
    ) -> Result<BranchFeasibility, SymbolicError> {
        let replayable_storage = state.world.replay_storage_symbols();
        self.solver.branch_feasibility_with_replayable_storage(
            &mut self.cx,
            &state.constraints,
            &replayable_storage,
            &mut state.witness,
        )
    }

    /// Starts one configured timeout unless a deadline is already set.
    pub(super) fn start_timeout_if_unset(&mut self) {
        if self.deadline.is_none() {
            let deadline = self.timeout_deadline();
            self.set_deadline(deadline);
        }
    }

    /// Whether a deterministic run that timed out with nested hard arithmetic as its only
    /// remaining limitation retries with the deferred branches drained.
    const fn retries_nested_deferred(&self, timed_out: bool) -> bool {
        self.stateless_retry_safe
            && matches!(self.deferred_incomplete, Some(DeferredIncomplete::HardArithmetic))
            && timed_out
    }

    /// Whether a deterministic run repeats because the models of failing paths broke more hash
    /// pairs than the `known` ones, and nothing else was left to decide. The feasibility checks of
    /// the next pass state the new pairs, so it no longer follows a path that they refute.
    fn retries_broken_hash_pairs(&self, known: usize) -> bool {
        self.stateless_retry_safe
            && self.deferred_incomplete == Some(DeferredIncomplete::InvalidKeccakModel)
            && self.solver.stated_broken_hash_pairs() > known
    }

    /// Checks branch feasibility, recording solver-unknown as an incomplete proof path.
    pub(super) fn branch_is_sat_or_defer(
        &mut self,
        state: &PathState,
        constraints: &[SymBoolExpr],
    ) -> Result<bool, SymbolicError> {
        match self.is_sat_with_state(state, constraints) {
            Ok(feasible) => Ok(feasible),
            Err(SymbolicError::SolverUnknown) => {
                self.defer_solver_unknown();
                Ok(false)
            }
            Err(err) => Err(err),
        }
    }

    /// Returns whether a path that kept running without a feasibility check, such as the rejected
    /// branch of `vm.assume`, is feasible once it completes with `outcome`.
    pub(super) fn completed_path_is_feasible(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        outcome: StepOutcome,
    ) -> Result<bool, SymbolicError> {
        if matches!(outcome, StepOutcome::Continue | StepOutcome::Forked) {
            return Ok(true);
        }
        // The caller decides whether the test skips.
        let ignored = matches!(outcome, StepOutcome::AssumeRejected | StepOutcome::Skipped);
        let feasible = ignored || self.deferred_path_is_feasible(state)?;
        // A path may end here, or be infeasible, only because it took an address for another. The
        // one of a call goes on in its caller.
        if state.call_depth == 0 || ignored || !feasible {
            self.check_assumed_addresses(executor, state);
            self.defer_missed_created_address();
        }
        Ok(feasible)
    }

    /// Checks that the path took no address for another, for the addresses that its hashes give in
    /// values which satisfy its other conditions. Its equalities need not show that only these
    /// values are left.
    fn check_assumed_addresses(&mut self, executor: &ExecutorView<'_>, state: &PathState) {
        let created = self.cx.assumed_created_addresses();
        let used = state.used_hashed_addresses(&mut self.cx, executor);
        let words = created.iter().chain(&used).cloned().collect::<HashSet<_>>();
        let models = if words.is_empty() {
            Vec::new()
        } else {
            self.solver.models_of_words(
                &mut self.cx,
                &state.constraints,
                &state.merged_conditions,
                &words,
                state.witness.as_deref(),
            )
        };
        state.check_created_addresses(&mut self.cx, executor, &created, used, &models);
    }

    /// Runs a path's deferred feasibility check, if it has one.
    pub(super) fn deferred_path_is_feasible(
        &mut self,
        state: &mut PathState,
    ) -> Result<bool, SymbolicError> {
        Ok(!state.take_deferred_feasibility_check()
            || self.branch_is_sat_or_defer(state, &state.constraints)?)
    }

    /// Returns whether a path that fails, or needs something that is not modeled, is feasible if
    /// its reads of unwritten storage agree.
    ///
    /// Such a read returns an unknown value at a symbolic key and the backend's at a fixed one, so
    /// a path may have assumed another value than the slot holds that both keys name. Other paths
    /// do not need this check, as they decide nothing.
    pub(super) fn base_reads_agree(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
    ) -> Result<bool, SymbolicError> {
        let links = state.world.base_read_links(&mut self.cx, executor, &state.constraints);
        if links.is_empty() {
            return Ok(true);
        }
        for link in links {
            if !state.constraints.contains(&link) {
                state.constraints.push(link);
            }
        }
        self.branch_is_sat_or_defer(state, &state.constraints)
    }

    /// Returns any deferred incomplete reason.
    pub(super) fn deferred_incomplete(&mut self) -> Option<(SymbolicStopReason, String)> {
        let cut_loop_uncovered = self.deferred_incomplete.is_none() && self.has_uncovered_loop();
        self.deferred_incomplete_message(self.deferred_incomplete, cut_loop_uncovered)
    }

    fn deferred_incomplete_message(
        &self,
        deferred: Option<DeferredIncomplete>,
        cut_loop_uncovered: bool,
    ) -> Option<(SymbolicStopReason, String)> {
        if deferred.is_none()
            && cut_loop_uncovered
            && let Some(bound) = self.config.loop_bound
        {
            return Some((
                SymbolicStopReason::Stuck,
                format!("symbolic loop bound exceeded ({bound})"),
            ));
        }
        Some(match deferred? {
            DeferredIncomplete::Unsupported(reason) => (
                SymbolicStopReason::Stuck,
                format!("unsupported symbolic execution feature: {reason}"),
            ),
            DeferredIncomplete::DepthLimit => {
                let err = SymbolicError::DepthLimit(self.config.execution_depth());
                (err.stop_reason(), err.to_string())
            }
            DeferredIncomplete::SolverUnknown => {
                (SymbolicStopReason::Timeout, "solver returned unknown".to_string())
            }
            DeferredIncomplete::HardArithmetic => (
                SymbolicStopReason::Timeout,
                "nested hard arithmetic branch requires deferred SMT solving".to_string(),
            ),
            DeferredIncomplete::InvalidKeccakModel => (
                SymbolicStopReason::Stuck,
                "unsupported symbolic execution feature: symbolic Keccak counterexample model did \
                 not validate"
                    .to_string(),
            ),
        })
    }

    /// Returns why a run that ended with `err` is incomplete. A path dropped before says more than
    /// a limit of the search that went on after it.
    pub(super) fn incomplete_reason(&self, err: &SymbolicError) -> (SymbolicStopReason, String) {
        self.incomplete_reason_for(err, self.deferred_incomplete)
    }

    fn incomplete_reason_for(
        &self,
        err: &SymbolicError,
        deferred: Option<DeferredIncomplete>,
    ) -> (SymbolicStopReason, String) {
        self.deferred_incomplete_message(deferred, false)
            .filter(|_| {
                matches!(
                    deferred,
                    Some(DeferredIncomplete::DepthLimit | DeferredIncomplete::Unsupported(_))
                )
            })
            .unwrap_or_else(|| (err.stop_reason(), err.to_string()))
    }

    /// Executes one function symbolically against an already-deployed test contract.
    ///
    /// The input executor supplies the deployed bytecode, storage backend, caller, and
    /// target address established by the normal forge test setup flow. This method
    /// does not mutate the concrete executor and does not replay failures itself; when
    /// it returns [`SymbolicRunResult::Counterexample`], callers should replay the
    /// returned arguments through the concrete executor before reporting the failure.
    ///
    /// Unsupported opcodes, unsupported ABI types, missing solver support, and resource
    /// limit exhaustion are reported as [`SymbolicRunResult::Incomplete`].
    ///
    /// Ordinary Solidity `require` reverts prune the current path, except in fuzz tests, which
    /// fail on a revert as in a fuzz campaign. Assertion failures, forge-std assertion reverts,
    /// and DSTest failure signals are reported as counterexample candidates when the failing
    /// path is satisfiable.
    pub fn run(&mut self, input: SymbolicRunInput<'_>) -> SymbolicRunResult {
        self.execute_run(input, None)
    }

    /// Searches for concrete inputs that complete after reaching a requested branch outcome.
    ///
    /// Unlike [`Self::run`], this retains replay candidates independently of the proof result, so a
    /// later unsupported path or resource limit does not discard an input found on an earlier
    /// completed path. The caller must concretely replay every candidate before using it.
    pub fn search_branch_target(
        &mut self,
        input: SymbolicRunInput<'_>,
    ) -> SymbolicBranchTargetSearchResult {
        let mut candidates = Vec::new();
        if input.branch_target.is_none() {
            return SymbolicBranchTargetSearchResult {
                candidates,
                execution: SymbolicRunResult::Incomplete {
                    kind: SymbolicStopReason::Error,
                    reason: "branch target search requires a branch target".to_string(),
                    stats: self.stats_with_paths(0),
                },
            };
        }

        let execution = self.execute_run(input, Some(&mut candidates));
        if let SymbolicRunResult::Counterexample { args, calldata, fallback, .. } = &execution {
            if let Some(SymbolicRunResult::Counterexample { args, calldata, .. }) =
                fallback.as_deref()
            {
                candidates.insert(
                    0,
                    SymbolicConcreteInput { args: args.clone(), calldata: calldata.clone() },
                );
            }
            candidates.insert(
                0,
                SymbolicConcreteInput { args: args.clone(), calldata: calldata.clone() },
            );
        }
        SymbolicBranchTargetSearchResult { candidates, execution }
    }

    /// Runs the passes, preferring a counterexample that needs no unwritten storage.
    fn execute_run(
        &mut self,
        input: SymbolicRunInput<'_>,
        branch_candidates: Option<&mut Vec<SymbolicConcreteInput>>,
    ) -> SymbolicRunResult {
        let mut result = self.execute_passes(input, branch_candidates);
        let Some(mut counterexample) = self.unwritten_storage_counterexample.take() else {
            return result;
        };
        let (SymbolicRunResult::Safe { stats, .. }
        | SymbolicRunResult::Incomplete { stats, .. }
        | SymbolicRunResult::Counterexample { stats, .. }
        | SymbolicRunResult::Skipped { stats, .. }) = &result;
        if let SymbolicRunResult::Counterexample { stats: stashed, .. } = &mut counterexample {
            *stashed = *stats;
        }
        match &mut result {
            SymbolicRunResult::Counterexample { fallback, .. } => {
                *fallback = Some(Box::new(counterexample));
                result
            }
            _ => counterexample,
        }
    }

    fn execute_passes(
        &mut self,
        input: SymbolicRunInput<'_>,
        mut branch_candidates: Option<&mut Vec<SymbolicConcreteInput>>,
    ) -> SymbolicRunResult {
        let use_wall_clock_deadline = branch_candidates.is_some()
            || self.config.unbounded_dynamic_lengths
            || self.config.unbounded
            || self.config.cse;
        if let Err(err) = self.begin_run(&input.executor, use_wall_clock_deadline) {
            return SymbolicRunResult::Incomplete {
                kind: err.stop_reason(),
                reason: err.to_string(),
                stats: self.stats_with_paths(0),
            };
        }

        let mut completed_paths = 0;
        let mut result =
            match self.run_inner(&input, branch_candidates.as_deref_mut(), &mut completed_paths) {
                Ok(result) => {
                    if branch_candidates.is_none()
                        && matches!(result, SymbolicRunResult::Incomplete { .. })
                        && self.deferred_incomplete == Some(DeferredIncomplete::DepthLimit)
                    {
                        return self.retry_with_chc_loops(&input, result, completed_paths);
                    }
                    result
                }
                Err(err) if err.is_path_limit() && branch_candidates.is_none() => {
                    let merged = self.retry_with_merged_loop_exits(&input, err, completed_paths);
                    if matches!(
                        merged,
                        SymbolicRunResult::Safe { .. } | SymbolicRunResult::Counterexample { .. }
                    ) {
                        return merged;
                    }
                    return self.retry_with_chc_loops(&input, merged, completed_paths);
                }
                Err(err @ SymbolicError::DepthLimit(_)) if branch_candidates.is_none() => {
                    let first = self.incomplete_with_paths(&err, completed_paths);
                    return self.retry_with_chc_loops(&input, first, completed_paths);
                }
                Err(err) => return self.incomplete_with_paths(&err, completed_paths),
            };

        if branch_candidates.is_some() {
            return result;
        }

        // Preserve the cheap-path priority of the first pass, then drain what it deferred. Only a
        // deterministic stateless proof retries after nested hard arithmetic was its remaining
        // limitation.
        let mut modes = [DeferredPathMode::Yield, DeferredPathMode::Drain].into_iter();
        let mut known_hash_pairs = 0;
        let mut counterexample = None;
        loop {
            if self.cx.repeat_pass() {
                // The pass starts over. Replay decides whether a counterexample of it is real.
                if matches!(result, SymbolicRunResult::Counterexample { .. }) {
                    counterexample.get_or_insert(result);
                }
                self.unwritten_storage_counterexample = None;
                completed_paths = 0;
            } else if let SymbolicRunResult::Incomplete { kind, .. } = &result {
                if self.retries_broken_hash_pairs(known_hash_pairs) {
                    known_hash_pairs = self.solver.stated_broken_hash_pairs();
                } else if self.retries_nested_deferred(*kind == SymbolicStopReason::Timeout)
                    && let Some(mode) = modes.next()
                {
                    self.nested_deferred_mode = mode;
                } else {
                    break;
                }
            } else {
                break;
            }

            let pass = self.check_timeout().and_then(|()| {
                self.deferred_incomplete = None;
                self.cut_loops.clear();
                self.run_inner(&input, None, &mut completed_paths)
            });
            result = match pass {
                Ok(result) => result,
                Err(err) => {
                    result = if err.is_path_limit() {
                        self.retry_with_merged_loop_exits(&input, err, completed_paths)
                    } else {
                        self.incomplete_with_paths(&err, completed_paths)
                    };
                    break;
                }
            };
        }
        match counterexample {
            Some(counterexample) if matches!(result, SymbolicRunResult::Incomplete { .. }) => {
                counterexample
            }
            _ => result,
        }
    }

    /// Returns corpus seed indexes that can be modeled by at least one symbolic calldata variant.
    pub fn modeled_corpus_seed_indexes(
        config: &SymbolicConfig,
        function: &Function,
        corpus_seeds: &[SymbolicConcreteInput],
    ) -> Result<Vec<usize>, SymbolicError> {
        let mut cx = SymCx::new();
        let variants = SymbolicCalldata::variants(function, config, &mut cx)?;
        let mut modeled = vec![false; corpus_seeds.len()];
        for calldata in &variants {
            for (seed, modeled) in corpus_seeds.iter().zip(&mut modeled) {
                if !*modeled {
                    *modeled = calldata.seed_model(&mut cx, seed).is_some();
                }
            }
        }
        Ok((0..modeled.len()).filter(|&idx| modeled[idx]).collect())
    }

    /// Executes a bounded symbolic invariant call sequence.
    ///
    /// Each sequence step chooses from the concrete target functions and senders supplied by
    /// Foundry's invariant target discovery. Arguments are generated through the same symbolic ABI
    /// model used by stateless symbolic tests, and the symbolic world state is preserved between
    /// steps. Returned counterexamples must still be replayed by the caller before reporting.
    ///
    /// The configured invariant depth limits the number of target calls explored before the
    /// invariant is checked. A depth of zero checks only the invariant against setup state.
    ///
    /// Without target senders, every call comes from the default sender. The run is then safe only
    /// if no explored call can tell that sender from the random ones Forge draws.
    pub fn run_invariant(
        &mut self,
        input: SymbolicInvariantRunInput<'_>,
    ) -> SymbolicInvariantRunResult {
        if let Err(err) = self.begin_run(&input.executor, true) {
            return SymbolicInvariantRunResult::Incomplete {
                kind: err.stop_reason(),
                reason: err.to_string(),
                stats: self.stats_with_paths(0),
            };
        }
        // An arbitrary pre-state may hold the sender's address where no call reads it.
        self.unobserved_sender =
            (input.senders.is_empty() && !input.inductive).then_some(input.sender);

        // Like a stateless proof, drain the deferred branches when nested hard arithmetic was the
        // only remaining limitation of a deterministic sequence search.
        let mut completed_paths = 0;
        let mut explored_depth = 0;
        let mut result =
            self.run_invariant_inner(&input, &mut completed_paths, &mut explored_depth);
        let mut modes = [DeferredPathMode::Yield, DeferredPathMode::Drain].into_iter();
        let mut counterexample = None;
        loop {
            if self.cx.repeat_pass() {
                // The pass starts over, as in `execute_passes`.
                if let Ok(found @ SymbolicInvariantRunResult::Counterexample { .. }) = result {
                    counterexample.get_or_insert(found);
                }
            } else if self.retries_nested_deferred(matches!(
                &result,
                Ok(SymbolicInvariantRunResult::Incomplete {
                    kind: SymbolicStopReason::Timeout,
                    ..
                })
            )) && let Some(mode) = modes.next()
            {
                self.nested_deferred_mode = mode;
            } else {
                break;
            }
            self.deferred_incomplete = None;
            self.cut_loops.clear();
            self.unwritten_storage_sequence = None;
            completed_paths = 0;
            explored_depth = 0;
            result = self.run_invariant_inner(&input, &mut completed_paths, &mut explored_depth);
        }

        let result = match result {
            Ok(SymbolicInvariantRunResult::Safe(stats))
                if input.senders.is_empty() && self.unobserved_sender.is_none() =>
            {
                SymbolicInvariantRunResult::Incomplete {
                    kind: SymbolicStopReason::Stuck,
                    reason: "symbolic invariant execution requires explicit target senders"
                        .to_string(),
                    stats,
                }
            }
            Ok(result) => result,
            Err(err) => {
                let (kind, mut reason) = self.incomplete_reason(&err);
                if explored_depth > 0 && matches!(err, SymbolicError::PathLimit(_)) {
                    reason =
                        format!("{reason} after fully exploring invariant depth {explored_depth}");
                }
                SymbolicInvariantRunResult::Incomplete {
                    kind,
                    reason,
                    stats: self.stats_with_paths(completed_paths),
                }
            }
        };
        let result = match counterexample {
            Some(counterexample)
                if matches!(result, SymbolicInvariantRunResult::Incomplete { .. }) =>
            {
                counterexample
            }
            _ => result,
        };
        result.or_counterexample(self.unwritten_storage_sequence.take())
    }

    /// Explores bounded symbolic call sequences once and checks one or more invariant predicates
    /// in parallel while returning an independent result for each predicate.
    ///
    /// Single-predicate suites delegate directly to [`Self::run_invariant`]. Multi-predicate
    /// suites share one handler exploration and evaluate predicates across a bounded worker pool
    /// where each predicate keeps its own solver budget and `symbolic.timeout` allowance, unless
    /// [`Self::shares_invariant_exploration`] rules that out, which runs each predicate alone.
    pub fn run_invariant_suite<'a>(
        &mut self,
        input: SymbolicInvariantSuiteRunInput<'a>,
    ) -> Vec<SymbolicInvariantRunResult> {
        match input.invariants.as_slice() {
            [] => Vec::new(),
            [invariant] => vec![self.run_invariant(SymbolicInvariantRunInput {
                executor: input.executor,
                invariant_address: input.invariant_address,
                sender: input.sender,
                invariant,
                after_invariant: input.after_invariant,
                targets: input.targets,
                senders: input.senders,
                excluded_senders: input.excluded_senders,
                depth: input.depth,
                min_depth: input.min_depth,
                check_interval: input.check_interval,
                inductive: self.config.inductive,
                inductive_k: self.config.inductive_k as usize,
                fail_on_revert: input.fail_on_revert,
                ffi_enabled: input.ffi_enabled,
                dynamic_targets: input.dynamic_targets,
                excluded_targets: input.excluded_targets,
            })],
            _ if !Self::shares_invariant_exploration(&self.config) => {
                self.suite_used_length_keys.clear();
                let mut used_length_keys = vec![HashSet::default(); input.invariants.len()];
                let results = (0..input.invariants.len())
                    .map(|idx| {
                        if input.should_stop.is_some_and(|stop| stop()) {
                            return missing_suite_result();
                        }
                        let (result, used) = self.run_suite_predicate_alone(&input, idx);
                        used_length_keys[idx] = used;
                        result
                    })
                    .collect();
                self.suite_used_length_keys = used_length_keys;
                results
            }
            _ => self.run_invariant_suite_parallel(&input),
        }
    }

    /// Returns whether the predicates of a suite can share one handler exploration under `config`.
    ///
    /// The unbounded, inductive, and summarizing modes decide each result from the state of the
    /// one executor that ran both the handlers and the predicate.
    pub const fn shares_invariant_exploration(config: &SymbolicConfig) -> bool {
        !config.unbounded && !config.inductive && !config.cse && !config.unbounded_dynamic_lengths
    }

    /// Runs the predicate at `idx` of a suite in an executor of its own, which reuses the solver
    /// sessions of this one. Also returns the keys of `symbolic.dynamic_lengths` that it used.
    fn run_suite_predicate_alone(
        &mut self,
        input: &SymbolicInvariantSuiteRunInput<'_>,
        idx: usize,
    ) -> (SymbolicInvariantRunResult, HashSet<String>) {
        let mut standalone = Self::new(self.config.clone());
        standalone.solver.set_sessions(self.solver.take_sessions());
        let result = standalone.run_invariant(SymbolicInvariantRunInput {
            executor: (input.make_executor)(),
            invariant_address: input.invariant_address,
            sender: input.sender,
            invariant: input.invariants[idx],
            after_invariant: input.after_invariant,
            targets: input.targets.clone(),
            senders: input.senders.clone(),
            excluded_senders: input.excluded_senders.clone(),
            depth: input.depth,
            min_depth: input.min_depth,
            inductive: self.config.inductive,
            inductive_k: self.config.inductive_k as usize,
            check_interval: input.check_interval,
            fail_on_revert: input.fail_on_revert,
            ffi_enabled: input.ffi_enabled,
            dynamic_targets: input.dynamic_targets,
            excluded_targets: input.excluded_targets.clone(),
        });
        self.solver.set_sessions(standalone.solver.take_sessions());
        (result, standalone.cx.used_length_keys().clone())
    }

    /// Returns the keys of `symbolic.dynamic_lengths` that set no length in the last run.
    pub fn unused_length_keys(&self) -> impl Iterator<Item = &str> {
        self.config
            .dynamic_lengths
            .keys()
            .map(String::as_str)
            .filter(|key| !self.cx.is_used_length_key(key))
    }

    /// Returns the keys of `symbolic.dynamic_lengths` that set no length for predicate `idx` in
    /// the last multi-predicate suite run, falling back to [`Self::unused_length_keys`] for
    /// single-predicate runs.
    pub fn unused_length_keys_for_suite_predicate(&self, idx: usize) -> impl Iterator<Item = &str> {
        let used = self.suite_used_length_keys.get(idx);
        self.config.dynamic_lengths.keys().map(String::as_str).filter(move |key| match used {
            Some(used) => !used.contains(*key),
            None => !self.cx.is_used_length_key(key),
        })
    }

    /// Searches for invariant-breaking inputs after one symbolic handler call.
    ///
    /// This is a best-effort candidate search from a concrete state. Returned candidates are
    /// unconfirmed until the caller replays them concretely, and an empty result does not prove
    /// any invariant.
    pub fn search_invariant_candidates(
        &mut self,
        input: SymbolicInvariantCandidateInput<'_>,
    ) -> SymbolicInvariantCandidateSearchResult {
        if let Err(error) = self.begin_run(&input.executor, true) {
            return SymbolicInvariantCandidateSearchResult {
                candidates: Vec::new(),
                limitation: Some(error.into()),
            };
        }

        let mut candidates = Vec::new();
        let mut limitation = None;
        if let Err(error) =
            self.search_invariant_candidates_inner(&input, &mut candidates, &mut limitation)
        {
            limitation = Some(error.into());
        }
        // Deferred hard-arithmetic branches are now sent to SMT before candidate search finishes.
        // Only branches that nested execution could not escalate remain incomplete.
        if limitation.is_none()
            && let Some((kind, reason)) = self.deferred_incomplete()
        {
            limitation = Some(SymbolicInvariantSearchLimitation { kind, reason });
        }

        SymbolicInvariantCandidateSearchResult { candidates, limitation }
    }

    pub(super) fn run_inner(
        &mut self,
        input: &SymbolicRunInput<'_>,
        mut branch_candidates: Option<&mut Vec<SymbolicConcreteInput>>,
        completed_paths: &mut usize,
    ) -> Result<SymbolicRunResult, SymbolicError> {
        self.loop_invariant.set_reverts_observable(input.fuzz_fail_on_revert.is_some());
        let account = input
            .executor
            .backend
            .basic(input.target)?
            .ok_or(SymbolicError::MissingAccount(input.target))?;
        let bytecode = account.code.ok_or(SymbolicError::MissingCode(input.target))?;
        let code = SymCode::from_bytecode(&mut self.cx, &bytecode);
        self.folded_slots = FoldedSlots::register(&mut self.cx, &input.executor, self.deadline);
        self.lenient_fuzz_target =
            (input.fuzz_fail_on_revert == Some(false)).then_some(input.target);
        let mut roots = Vec::new();
        for calldata in SymbolicCalldata::variants(input.function, &self.config, &mut self.cx)? {
            if self.config.unbounded && calldata.has_bounded_dynamic_length() {
                self.defer_incomplete("bounded dynamic ABI input length in unbounded proof mode");
            }
            let corpus_seed_models = input
                .corpus_seeds
                .iter()
                .filter_map(|seed| calldata.seed_model(&mut self.cx, seed).map(Arc::new))
                .collect();
            let mut root = PathState::new(
                &mut self.cx,
                input.target,
                input.sender,
                input.value,
                calldata,
                input.ffi_enabled,
            );
            root.set_corpus_seed_models(corpus_seed_models);
            root.set_branch_target(input.branch_target);
            root.apply_executor_env(&mut self.cx, &input.executor)?;
            root.world.set_storage_layout(self.config.storage_layout);
            root.world.set_unbounded(self.config.unbounded);
            root.world.clear_transaction_scoped_state(&mut self.cx, &input.executor);
            roots.extend(self.apply_root_call_hooks(&input.executor, root)?);
        }
        order_roots_by_corpus_seed_count(&mut roots, self.config.exploration_order);
        let mut worklist = roots.into_iter().collect::<VecDeque<_>>();
        let mut deferred_worklist = VecDeque::new();
        let mut reverted_paths = 0usize;
        let mut normal_paths = 0usize;
        // A skip known to be feasible, and the skips whose feasibility is checked only if no path
        // succeeds or reverts.
        let mut confirmed_skip = None;
        let mut pending_skips = Vec::new();
        let mut success_input = None;
        let path_limit = self.config.path_width() as usize;
        let depth_limit = self.config.execution_depth() as usize;

        while let Some(next) = self.pop_next_feasible_path(
            &mut worklist,
            &mut deferred_worklist,
            DeferredPathMode::Drain,
        )? {
            let mut state = next.state;
            if *completed_paths >= path_limit {
                debug!(
                    completed_paths = *completed_paths,
                    path_limit, "symbolic path limit reached"
                );
                return Err(SymbolicError::PathLimit(path_limit));
            }
            let _path_span = trace_span!(
                "symbolic_path",
                completed_paths = *completed_paths,
                worklist_size = worklist.len()
            )
            .entered();
            trace!(
                completed_paths = *completed_paths,
                worklist_size = worklist.len(),
                "exploring symbolic path"
            );
            let mocked_code = state.mocked_code.clone();
            let code = mocked_code.as_ref().unwrap_or(&code);

            loop {
                self.check_timeout()?;
                let (op, outcome) = if let Some(pending) = state.pending_loop_outcome.take() {
                    let outcome = match pending {
                        PendingLoopOutcome::Halt => StepOutcome::Halt,
                        PendingLoopOutcome::Revert => StepOutcome::Revert,
                    };
                    (None, outcome)
                } else {
                    if state.depth >= depth_limit {
                        debug!(depth = state.depth, depth_limit, "symbolic depth limit reached");
                        self.drop_path_at_depth_limit()?;
                        break;
                    }
                    state.depth += 1;

                    let op = code.opcode(&mut self.cx, state.pc)?;
                    let outcome = match op {
                        Some(op) => {
                            let _step_span =
                                trace_span!("symbolic_step", pc = state.pc, op).entered();
                            let outcome = self.bounded_step(
                                &input.executor,
                                code,
                                &mut state,
                                &mut worklist,
                                *completed_paths,
                                op,
                            )?;
                            self.check_timeout()?;
                            outcome
                        }
                        None if state.mock_reverts => {
                            self.classify_revert(&input.executor, &mut state)?
                        }
                        None => StepOutcome::Halt,
                    };
                    (op, outcome)
                };
                if !self.completed_path_is_feasible(&input.executor, &mut state, outcome)? {
                    break;
                }
                let outcome = match outcome {
                    // Like Forge, a test that ends with the global fail slot set has failed, and
                    // so has one whose `failed()` reports a failure under `legacy_assertions`.
                    StepOutcome::Halt
                        if self.global_fail_slot_set(&input.executor, &mut state)?
                            || self.legacy_failed(&input.executor, &mut state)? =>
                    {
                        StepOutcome::Failure
                    }
                    // A fuzz test fails when it reverts.
                    StepOutcome::Revert if input.fuzz_fail_on_revert.is_some() => {
                        StepOutcome::Failure
                    }
                    outcome => outcome,
                };
                if matches!(outcome, StepOutcome::Halt | StepOutcome::Revert) {
                    state.leave_loops(matches!(outcome, StepOutcome::Halt));
                }
                match outcome {
                    StepOutcome::Continue => {}
                    StepOutcome::AssumeRejected | StepOutcome::Forked => break,
                    StepOutcome::Skipped => {
                        if normal_paths == 0 && reverted_paths == 0 && confirmed_skip.is_none() {
                            let data = state
                                .return_data
                                .read_concrete(&mut self.cx, "symbolic revert data")?;
                            let reason = SkipReason::decode(&data).and_then(|reason| reason.0);
                            if state.take_deferred_feasibility_check() {
                                pending_skips.push((
                                    std::mem::take(&mut state.constraints),
                                    state.world.replay_storage_symbols(),
                                    reason,
                                ));
                            } else {
                                confirmed_skip = Some(reason);
                                pending_skips.clear();
                            }
                        }
                        break;
                    }
                    // Like in a fuzz campaign, a fuzz test also passes, however it ends, once
                    // `fail_on_revert` ignores its reverter.
                    StepOutcome::Halt
                    | StepOutcome::ExceptionalHalt
                    | StepOutcome::Failure
                    | StepOutcome::Revert
                        if self.fuzz_reverter_ignored(&input.executor, &state)
                            || matches!(outcome, StepOutcome::Halt)
                                && state.settle_expectations() =>
                    {
                        let candidate = self.collect_branch_candidate(
                            branch_candidates.as_deref_mut(),
                            input.function,
                            &state,
                        )?;
                        if input.collect_success_input
                            && state.satisfies_branch_target()
                            && state.can_materialize_seed()
                            && success_input.as_ref().is_none_or(|(depth, _)| state.depth > *depth)
                        {
                            let input = if candidate.is_some() {
                                candidate
                            } else {
                                self.root_input_unless_invalid_keccak(input.function, &state)?
                            };
                            if let Some(input) = input {
                                success_input = Some((state.depth, input));
                            }
                        }
                        *completed_paths += 1;
                        normal_paths += 1;
                        if !self.loop_invariant.is_chc_enabled() {
                            self.loop_invariant.note_first_pass_normal_path();
                        }
                        pending_skips.clear();
                        break;
                    }
                    StepOutcome::Revert => {
                        self.collect_branch_candidate(
                            branch_candidates.as_deref_mut(),
                            input.function,
                            &state,
                        )?;
                        *completed_paths += 1;
                        reverted_paths += 1;
                        pending_skips.clear();
                        break;
                    }
                    StepOutcome::Halt | StepOutcome::ExceptionalHalt | StepOutcome::Failure => {
                        if !state.satisfies_branch_target() {
                            *completed_paths += 1;
                            break;
                        }
                        if !self.base_reads_agree(&input.executor, &mut state)? {
                            break;
                        }
                        debug!(
                            constraint_count = state.constraints.len(),
                            "materializing counterexample from solver model"
                        );
                        let (SymbolicConcreteInput { args, calldata }, model) =
                            match self.materialize_root_input(input.function, &state, true) {
                                Ok(materialized) => materialized,
                                // Other paths may still fail with a model that validates or fits
                                // within the concrete replay byte budget.
                                Err(SymbolicError::InvalidKeccakModel) => {
                                    self.defer_over_hard_arithmetic(
                                        DeferredIncomplete::InvalidKeccakModel,
                                    );
                                    *completed_paths += 1;
                                    break;
                                }
                                Err(SymbolicError::ReplayLengthLimit(reason)) => {
                                    self.defer_incomplete(reason);
                                    *completed_paths += 1;
                                    break;
                                }
                                Err(SymbolicError::InvalidUtf8StringModel) => {
                                    self.defer_incomplete(
                                        "symbolic string counterexample is not valid UTF-8",
                                    );
                                    *completed_paths += 1;
                                    break;
                                }
                                Err(err) => return Err(err),
                            };
                        let mut eval_returns = |returns: &[SymReturnData]| {
                            returns
                                .iter()
                                .map(|ret| {
                                    ret.bytes.eval_model(&mut self.cx, &model).map(Bytes::from)
                                })
                                .collect::<Result<_, _>>()
                        };
                        let svm_returns = eval_returns(&state.svm_returns)?;
                        let random_returns = eval_returns(&state.random_returns)?;
                        // Symbolic keys with conflicting assignments replay without their
                        // values, leaving replay to reject the counterexample if it depends on
                        // them. Storage that an SVM helper made arbitrary was concrete when the
                        // call started, and replay answers the helper without a change to it, so
                        // replay does not set it either.
                        let generic =
                            matches!(self.config.storage_layout, SymbolicStorageLayout::Generic);
                        let executor = &input.executor;
                        let storage = state
                            .world
                            .replay_storage_assignments(&self.cx, &model, true)
                            .inspect_err(|err| debug!(%err, "skipping symbolic storage replay"))
                            .unwrap_or_default()
                            .into_iter()
                            .filter(|assignment| {
                                generic
                                    || assignment.marked_in_test
                                    || executor
                                        .arbitrary_storage_targets
                                        .iter()
                                        .any(|(target, _)| *target == assignment.address)
                                    || executor
                                        .arbitrary_storage_copies
                                        .iter()
                                        .any(|(target, _)| *target == assignment.address)
                            })
                            .collect();
                        let needs_unwritten_storage =
                            self.model_needs_unwritten_storage(&state, &model);
                        let counterexample = SymbolicRunResult::Counterexample {
                            args,
                            calldata,
                            svm_returns,
                            random_returns,
                            memory_halt_pc: state.memory_halt_pc,
                            storage,
                            // A failure in a call or create the test made can be caught, and a
                            // failed `vm.expectEmit` or `vm.expectRevert` fails the path whatever
                            // the test reverts with.
                            test_frame_failure: !matches!(
                                op,
                                Some(
                                    opcode::CALL
                                        | opcode::CALLCODE
                                        | opcode::DELEGATECALL
                                        | opcode::STATICCALL
                                        | opcode::CREATE
                                        | opcode::CREATE2
                                )
                            ) && !state.expectation_failed(),
                            from_loop_invariant: state.from_loop_invariant_havoc,
                            needs_unwritten_storage: needs_unwritten_storage
                                && !self.folded_slots.may_miss_alias(&self.cx),
                            stats: self.stats_with_paths(*completed_paths + 1),
                            fallback: None,
                        };
                        // Replay reads unwritten storage as zero, so look for another first.
                        if needs_unwritten_storage {
                            self.unwritten_storage_counterexample.get_or_insert(counterexample);
                            *completed_paths += 1;
                            break;
                        }
                        return Ok(counterexample);
                    }
                }
            }
        }

        if let Some((kind, reason)) = self.deferred_incomplete() {
            return Ok(SymbolicRunResult::Incomplete {
                kind,
                reason,
                stats: self.stats_with_paths(*completed_paths),
            });
        }

        if normal_paths == 0 && reverted_paths > 0 {
            debug!(completed_paths = *completed_paths, "all symbolic paths reverted");
            return Ok(SymbolicRunResult::Incomplete {
                kind: SymbolicStopReason::RevertAll,
                reason: "all symbolic paths reverted".to_string(),
                stats: self.stats_with_paths(*completed_paths),
            });
        }

        // Like Forge, a test is skipped when no path succeeds or reverts and a feasible path skips.
        if normal_paths == 0 {
            if confirmed_skip.is_none() {
                for (constraints, replayable_storage, reason) in pending_skips {
                    match self.solver.is_sat_with_replayable_storage(
                        &mut self.cx,
                        &constraints,
                        &replayable_storage,
                        &mut None,
                    ) {
                        Ok(true) => {
                            confirmed_skip = Some(reason);
                            break;
                        }
                        Ok(false) => {}
                        Err(SymbolicError::SolverUnknown) => self.defer_solver_unknown(),
                        Err(err) => return Err(err),
                    }
                }
            }
            if let Some(reason) = confirmed_skip {
                return Ok(SymbolicRunResult::Skipped {
                    reason,
                    stats: self.stats_with_paths(*completed_paths),
                });
            }
            // A skip feasibility check the solver left undecided reports its own reason.
            let (kind, reason) = self.deferred_incomplete().unwrap_or_else(|| {
                (SymbolicStopReason::Stuck, "no successful symbolic paths".to_string())
            });
            return Ok(SymbolicRunResult::Incomplete {
                kind,
                reason,
                stats: self.stats_with_paths(*completed_paths),
            });
        }

        self.check_timeout()?;
        debug!(completed_paths = *completed_paths, "symbolic execution safe");
        Ok(SymbolicRunResult::Safe {
            stats: self.stats_with_paths(*completed_paths),
            success_input: success_input.map(|(_, input)| input),
        })
    }

    fn collect_branch_candidate(
        &mut self,
        candidates: Option<&mut Vec<SymbolicConcreteInput>>,
        function: &Function,
        state: &PathState,
    ) -> Result<Option<SymbolicConcreteInput>, SymbolicError> {
        let Some(candidates) =
            candidates.filter(|_| state.satisfies_branch_target() && state.can_materialize_seed())
        else {
            return Ok(None);
        };
        let input = self.root_input_unless_invalid_keccak(function, state)?;
        candidates.extend(input.clone());
        Ok(input)
    }

    /// Returns a concrete input for `state`, or `None` when its only model contradicts the
    /// symbolic Keccak heuristic.
    fn root_input_unless_invalid_keccak(
        &mut self,
        function: &Function,
        state: &PathState,
    ) -> Result<Option<SymbolicConcreteInput>, SymbolicError> {
        match self.materialize_root_input(function, state, false) {
            Ok((input, _)) => Ok(Some(input)),
            Err(
                SymbolicError::InvalidKeccakModel
                | SymbolicError::ReplayLengthLimit(_)
                | SymbolicError::InvalidUtf8StringModel,
            ) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Returns a model for `state`, meeting its witness preferences when it can.
    ///
    /// For a `counterexample`, it also prefers zero for slots the backend has not loaded, which
    /// hold zero without a fork and which replay cannot set.
    pub(super) fn witness_model(
        &mut self,
        state: &PathState,
        counterexample: bool,
    ) -> Result<SymbolicModel, SymbolicError> {
        let replayable_storage = state.world.replay_storage_symbols();
        let model = (!state.witness_preferences.is_empty()).then(|| {
            let mut constraints = state.constraints.clone();
            constraints.extend(state.witness_preferences.iter().cloned());
            self.solver
                .model_with_replayable_storage(&mut self.cx, &constraints, &replayable_storage)
                .ok()
        });
        let (model, preferences) = match model.flatten() {
            Some(model) => (model, state.witness_preferences.as_slice()),
            None => (
                self.solver.model_with_replayable_storage(
                    &mut self.cx,
                    &state.constraints,
                    &replayable_storage,
                )?,
                [].as_slice(),
            ),
        };
        if !counterexample || self.cx.unloaded_storage_symbols().is_empty() {
            return Ok(model);
        }

        // A retry must pin every unloaded slot in these constraints. Pinning only the nonzero
        // ones lets the solver move a nonzero value to another unloaded slot.
        let vars = self.unloaded_storage_vars(
            state.constraints.iter().chain(preferences),
            &replayable_storage,
        );
        if !vars.iter().any(|symbol| model.get(symbol).is_some_and(|value| !value.is_zero())) {
            return Ok(model);
        }
        let zero = SymExpr::zero(&mut self.cx);
        let pins = vars
            .into_iter()
            .map(|symbol| {
                let value = SymExpr::get_var(&mut self.cx, symbol);
                SymBoolExpr::eq(&mut self.cx, value, zero.clone())
            })
            .collect::<Vec<_>>();
        // Zero storage matters more than a witness preference, since replay reads zero there.
        let mut retries = vec![preferences];
        if !preferences.is_empty() {
            retries.push(&[]);
        }
        for preferences in retries {
            let mut constraints = state.constraints.clone();
            constraints.extend_from_slice(preferences);
            constraints.extend_from_slice(&pins);
            if let Ok(model) = self.solver.model_with_replayable_storage(
                &mut self.cx,
                &constraints,
                &replayable_storage,
            ) {
                return Ok(model);
            }
        }
        Ok(model)
    }

    /// Returns whether `model` gives a nonzero value to unloaded storage in `state`'s constraints
    /// that replay does not set. Such storage is usually zero on replay.
    pub(super) fn model_needs_unwritten_storage(
        &self,
        state: &PathState,
        model: &SymbolicModel,
    ) -> bool {
        if self.cx.unloaded_storage_symbols().is_empty() {
            return false;
        }
        let replayable_storage = state.world.replay_storage_symbols();
        self.unloaded_storage_vars(&state.constraints, &replayable_storage)
            .iter()
            .any(|symbol| model.get(symbol).is_some_and(|value| !value.is_zero()))
    }

    /// Returns the unloaded storage symbols in `constraints` that replay does not set.
    fn unloaded_storage_vars<'a>(
        &self,
        constraints: impl IntoIterator<Item = &'a SymBoolExpr>,
        replayable_storage: &SymbolicVars,
    ) -> SymbolicVars {
        let mut vars = SymbolicVars::default();
        for constraint in constraints {
            constraint.collect_vars(&mut vars);
        }
        vars.retain(|symbol| {
            self.cx.unloaded_storage_symbols().contains(symbol)
                && !replayable_storage.contains(symbol)
        });
        vars
    }

    /// Refines `model` so every `UnboundedString` across `calldatas` evaluates to valid UTF-8,
    /// trying ASCII-only constraints first, then full UTF-8 at the model's length, and finally
    /// extending invalid string lengths by 1..=3 bytes so multi-byte UTF-8 sequences can fit.
    pub(super) fn refine_unbounded_string_utf8_model(
        &mut self,
        state: &PathState,
        calldatas: &[&SymbolicCalldata],
        mut model: SymbolicModel,
    ) -> Result<SymbolicModel, SymbolicError> {
        const MAX_UTF8_REFINEMENT_ROUNDS: usize = 4;

        let replayable_storage = state.world.replay_storage_symbols();
        let mut accumulated_extra = Vec::new();
        for _ in 0..MAX_UTF8_REFINEMENT_ROUNDS {
            let mut needs_refinement = false;
            let mut ascii_extra = Vec::new();
            let mut utf8_extra = Vec::new();
            for calldata in calldatas {
                if let Some([ascii, utf8]) =
                    calldata.unbounded_string_utf8_refinements(&mut self.cx, &model, 0)?
                {
                    needs_refinement = true;
                    ascii_extra.extend(ascii);
                    utf8_extra.extend(utf8);
                }
            }
            if !needs_refinement {
                return Ok(model);
            }
            let mut refined = None;
            for extra in [ascii_extra, utf8_extra] {
                let mut constraints = state.constraints.clone();
                constraints.extend(accumulated_extra.iter().cloned());
                constraints.extend(extra.iter().cloned());
                if let Ok(candidate) = self.solver.model_with_replayable_storage(
                    &mut self.cx,
                    &constraints,
                    &replayable_storage,
                ) {
                    refined = Some((candidate, extra));
                    break;
                }
            }
            if refined.is_none() {
                for extra_len in 1..=3 {
                    let mut extended_utf8 = Vec::new();
                    let mut ok = true;
                    for calldata in calldatas {
                        match calldata.unbounded_string_utf8_refinements(
                            &mut self.cx,
                            &model,
                            extra_len,
                        )? {
                            Some([_, utf8]) => extended_utf8.extend(utf8),
                            None => {
                                if calldata
                                    .unbounded_string_utf8_refinements(&mut self.cx, &model, 0)?
                                    .is_some()
                                {
                                    ok = false;
                                    break;
                                }
                            }
                        }
                    }
                    if !ok || extended_utf8.is_empty() {
                        continue;
                    }
                    let mut constraints = state.constraints.clone();
                    constraints.extend(accumulated_extra.iter().cloned());
                    constraints.extend(extended_utf8.iter().cloned());
                    if let Ok(candidate) = self.solver.model_with_replayable_storage(
                        &mut self.cx,
                        &constraints,
                        &replayable_storage,
                    ) {
                        refined = Some((candidate, extended_utf8));
                        break;
                    }
                }
            }
            let Some((candidate, chosen_extra)) = refined else {
                return Err(SymbolicError::InvalidUtf8StringModel);
            };
            accumulated_extra.extend(chosen_extra);
            model = candidate;
        }
        for calldata in calldatas {
            if calldata.unbounded_string_utf8_refinements(&mut self.cx, &model, 0)?.is_some() {
                return Err(SymbolicError::InvalidUtf8StringModel);
            }
        }
        Ok(model)
    }

    /// Runs `materialize` with `model` and, if it hits [`SymbolicError::ReplayLengthLimit`],
    /// retries once with all `calldatas` constrained to `MAX_UNBOUNDED_REPLAY_BYTES`.
    pub(super) fn materialize_with_replay_retry<T>(
        &mut self,
        state: &PathState,
        calldatas: &[&SymbolicCalldata],
        model: SymbolicModel,
        counterexample: bool,
        mut materialize: impl FnMut(&mut Self, SymbolicModel) -> Result<T, SymbolicError>,
    ) -> Result<T, SymbolicError> {
        match materialize(self, model) {
            Ok(value) => Ok(value),
            Err(err @ SymbolicError::ReplayLengthLimit(_)) => {
                // When short witness preferences were unsatisfiable, the unconstrained fallback
                // may have picked an arbitrarily large dynamic length even though a replayable
                // witness exists within `MAX_UNBOUNDED_REPLAY_BYTES`. Retry once bounded to the
                // replay limit before reporting `ReplayLengthLimit`.
                let mut replay_bounds = Vec::new();
                for calldata in calldatas {
                    replay_bounds.extend(calldata.replay_length_limit_constraints(&mut self.cx));
                }
                if replay_bounds.is_empty() {
                    return Err(err);
                }
                let mut bounded_state = state.clone();
                bounded_state.constraints.extend(replay_bounds);
                let Ok(bounded_model) = self.witness_model(&bounded_state, counterexample) else {
                    return Err(err);
                };
                materialize(self, bounded_model)
            }
            Err(err) => Err(err),
        }
    }

    /// Materializes the root call input for `state` from a solver model, and returns the model.
    fn materialize_root_input(
        &mut self,
        function: &Function,
        state: &PathState,
        counterexample: bool,
    ) -> Result<(SymbolicConcreteInput, SymbolicModel), SymbolicError> {
        let calldata = state
            .root_calldata
            .as_ref()
            .ok_or(SymbolicError::Unsupported("missing root symbolic calldata"))?;
        let model = self.witness_model(state, counterexample)?;
        self.materialize_with_replay_retry(
            state,
            &[calldata],
            model,
            counterexample,
            |this, model| {
                let model = this.refine_unbounded_string_utf8_model(state, &[calldata], model)?;
                let args = calldata.model_to_args(&mut this.cx, &model)?;
                let calldata_bytes = Bytes::from(function.abi_encode_input(&args)?);
                Ok((SymbolicConcreteInput { args, calldata: calldata_bytes }, model))
            },
        )
    }

    pub(super) fn run_invariant_inner(
        &mut self,
        input: &SymbolicInvariantRunInput<'_>,
        completed_paths: &mut usize,
        explored_depth: &mut usize,
    ) -> Result<SymbolicInvariantRunResult, SymbolicError> {
        if input.inductive {
            if input.targets.is_empty() {
                return Err(SymbolicError::Unsupported("symbolic invariant has no targets"));
            }
            let senders = invariant_senders(input.sender, &input.senders, &input.excluded_senders)?;
            return self.run_invariant_inductive(input, &senders, completed_paths);
        }
        let params = InvariantExplorationParams {
            executor: &input.executor,
            invariant_address: input.invariant_address,
            sender: input.sender,
            after_invariant: input.after_invariant,
            targets: &input.targets,
            senders: &input.senders,
            excluded_senders: &input.excluded_senders,
            depth: input.depth,
            min_depth: input.min_depth,
            check_interval: input.check_interval,
            fail_on_revert: input.fail_on_revert,
            ffi_enabled: input.ffi_enabled,
            dynamic_targets: input.dynamic_targets.as_ref(),
            excluded_targets: &input.excluded_targets,
        };
        let mut sink = SinglePredicateSink {
            executor: &input.executor,
            invariant_address: input.invariant_address,
            invariant: input.invariant,
            explored_depth,
            unchecked: false,
            counterexample: None,
        };
        let summary = self.explore_invariant_sequences(&params, &mut sink, completed_paths)?;
        if let Some(counterexample) = sink.counterexample {
            return Ok(counterexample);
        }
        if let Some((kind, reason)) = self.deferred_incomplete() {
            return Ok(SymbolicInvariantRunResult::Incomplete {
                kind,
                reason,
                stats: self.stats_with_paths(*completed_paths),
            });
        }
        if summary.reaches_new_target {
            return Ok(SymbolicInvariantRunResult::Incomplete {
                kind: SymbolicStopReason::Stuck,
                reason: "symbolic invariant execution does not model targets discovered during \
                         the run"
                    .to_string(),
                stats: self.stats_with_paths(*completed_paths),
            });
        }
        if summary.sequence_unchecked || sink.unchecked {
            return Ok(SymbolicInvariantRunResult::Incomplete {
                kind: SymbolicStopReason::Stuck,
                reason: "no successful symbolic paths".to_string(),
                stats: self.stats_with_paths(*completed_paths),
            });
        }
        if self.config.unbounded {
            return Ok(SymbolicInvariantRunResult::Incomplete {
                kind: SymbolicStopReason::Stuck,
                reason: format!(
                    "bounded invariant depth ({}) does not establish an unbounded proof in \
                     unbounded proof mode",
                    input.depth
                ),
                stats: self.stats_with_paths(*completed_paths),
            });
        }

        Ok(SymbolicInvariantRunResult::Safe(self.stats_with_paths(*completed_paths)))
    }

    /// Explores bounded invariant handler sequences once and delegates predicate checks, handler
    /// failures, and depth milestones to `sink`. Shared by both single-predicate `run_invariant`
    /// and multi-predicate `run_invariant_suite`.
    fn explore_invariant_sequences<'a>(
        &mut self,
        params: &InvariantExplorationParams<'_, 'a>,
        sink: &mut impl InvariantCheckSink<'a>,
        completed_paths: &mut usize,
    ) -> Result<InvariantExplorationSummary, SymbolicError> {
        if params.targets.is_empty() {
            return Err(SymbolicError::Unsupported("symbolic invariant has no targets"));
        }

        let senders = invariant_senders(params.sender, params.senders, params.excluded_senders)?;
        self.loop_invariant.set_reverts_observable(true);
        let after_invariant_for =
            |steps_len: usize| params.after_invariant.filter(|_| steps_len == params.depth);
        let mut initial_state = PathState::empty(
            &mut self.cx,
            params.invariant_address,
            params.sender,
            params.ffi_enabled,
        );
        initial_state.apply_executor_env(&mut self.cx, params.executor)?;
        initial_state.world.set_storage_layout(self.config.storage_layout);
        initial_state.world.set_unbounded(self.config.unbounded);
        self.folded_slots = FoldedSlots::register(&mut self.cx, params.executor, self.deadline);
        let initial = SequencePath { state: initial_state, steps: Vec::new() };

        // Like Forge, check the state right after `setUp` before any sequence call.
        if sink.should_stop()
            || self.cx.symbols_exhausted()
            || matches!(
                sink.check_state(
                    self,
                    &initial.state,
                    &initial.steps,
                    true,
                    after_invariant_for(0),
                    false,
                    completed_paths,
                )?,
                InvariantStepAction::Stop
            )
            || sink.flush_checks(self)
        {
            return Ok(InvariantExplorationSummary::stopped());
        }

        // When every state is checked alike, a sequence with a call that changed nothing finds only
        // what the sequence without it finds.
        let same_checks = params.check_interval == 1 && params.after_invariant.is_none();
        let mut completed_call = false;
        // Without `targetSender`, Forge may draw any account as the sender of the first call.
        let mut reaches_new_target = params.depth > 1
            && params.senders.is_empty()
            && self.may_add_target(
                params,
                &initial.state,
                params
                    .executor
                    .account_addresses
                    .iter()
                    .filter(|address| !params.excluded_senders.contains(address)),
            )?;
        let mut sequence_unchecked = false;
        let mut frontier = vec![initial];
        for depth in 0..params.depth {
            if sink.should_stop() {
                return Ok(InvariantExplorationSummary::stopped());
            }
            self.check_timeout()?;
            // A run can also end here. Longer runs do not make its final checks, so the paths of
            // these checks do not continue the sequences.
            if depth >= params.min_depth {
                let checked =
                    symbolic_invariant_should_check(depth, params.depth, params.check_interval);
                if !checked || params.after_invariant.is_some() {
                    for sequence in &frontier {
                        if sink.should_stop()
                            || matches!(
                                sink.check_state(
                                    self,
                                    &sequence.state,
                                    &sequence.steps,
                                    !checked,
                                    params.after_invariant,
                                    false,
                                    completed_paths,
                                )?,
                                InvariantStepAction::Stop
                            )
                        {
                            return Ok(InvariantExplorationSummary::stopped());
                        }
                    }
                    if sink.flush_checks(self) {
                        return Ok(InvariantExplorationSummary::stopped());
                    }
                }
            }
            // Sequences too short for a run have not made the checks of its end.
            let handler_complete = (same_checks || depth >= params.min_depth)
                && !sequence_unchecked
                && !reaches_new_target
                && self.deferred_incomplete().is_none();
            if sink.on_depth_ready(self, depth, handler_complete) {
                return Ok(InvariantExplorationSummary::stopped());
            }

            let mut next_frontier = Vec::new();
            for sequence in frontier {
                if sink.should_stop() {
                    return Ok(InvariantExplorationSummary::stopped());
                }
                self.check_timeout()?;
                let mut sequence_continued = false;
                for (target_idx, target) in params.targets.iter().enumerate() {
                    for (sender_idx, sender) in senders.iter().copied().enumerate() {
                        if sink.should_stop() {
                            return Ok(InvariantExplorationSummary::stopped());
                        }
                        self.check_timeout()?;
                        let prefix = format!("sequence_{depth}_{target_idx}_{sender_idx}");
                        let calldatas = SymbolicCalldata::variants_with_prefix(
                            &target.function,
                            &self.config,
                            &mut self.cx,
                            &prefix,
                        )?;
                        for calldata in calldatas {
                            if self.cx.symbols_exhausted() {
                                return Ok(InvariantExplorationSummary::stopped());
                            }
                            if self.config.unbounded && calldata.has_bounded_dynamic_length() {
                                self.defer_incomplete(
                                    "bounded dynamic ABI input length in unbounded proof mode",
                                );
                            }
                            let step = SequenceStepTemplate {
                                sender,
                                address: target.address,
                                contract_name: target.contract_name.clone(),
                                function: target.function.clone(),
                                calldata,
                            };
                            let calldata = step.calldata.call_data(&mut self.cx);
                            if self.cx.symbols_exhausted() {
                                return Ok(InvariantExplorationSummary::stopped());
                            }
                            let constraints = step.calldata.constraints().to_vec();
                            let mut call_state = sequence.state.clone();
                            call_state
                                .unbounded_input_lengths
                                .extend(step.calldata.unbounded_input_lengths());
                            let mut call = self.prepare_sequence_call(
                                params.executor,
                                call_state,
                                target.address,
                                sender,
                                calldata,
                                constraints,
                            )?;
                            if self.cx.symbols_exhausted() {
                                return Ok(InvariantExplorationSummary::stopped());
                            }

                            while let Some(mut outcome) = self.execute_sequence_call_next(
                                params.executor,
                                &mut call,
                                completed_paths,
                            )? {
                                if self.cx.symbols_exhausted() {
                                    return Ok(InvariantExplorationSummary::stopped());
                                }
                                let mut steps = sequence.steps.clone();
                                steps.push(step.clone());
                                // The targets that Forge finds after the last call of a run get no
                                // calls.
                                if !reaches_new_target
                                    && depth + 1 < params.depth
                                    && !matches!(outcome.status, CallStatus::Failure)
                                {
                                    let touched =
                                        outcome.state.touched_accounts(params.executor, sender);
                                    reaches_new_target =
                                        self.may_add_target(params, &outcome.state, &touched)?;
                                    if self.cx.symbols_exhausted() {
                                        return Ok(InvariantExplorationSummary::stopped());
                                    }
                                }

                                let failed = outcome.failed();
                                if (matches!(outcome.status, CallStatus::Failure)
                                    || (params.fail_on_revert && failed))
                                    && !self
                                        .base_reads_agree(params.executor, &mut outcome.state)?
                                {
                                    continue;
                                }
                                let post_state = match outcome.status {
                                    CallStatus::Failure => {
                                        if sink.on_handler_failure(
                                            self,
                                            SymbolicInvariantCounterexampleKind::Handler,
                                            &steps,
                                            &outcome.state,
                                            *completed_paths,
                                        )? {
                                            return Ok(InvariantExplorationSummary::stopped());
                                        }
                                        continue;
                                    }
                                    CallStatus::Revert | CallStatus::ExceptionalHalt => {
                                        if params.fail_on_revert && failed {
                                            if sink.on_handler_failure(
                                                self,
                                                SymbolicInvariantCounterexampleKind::Predicate,
                                                &steps,
                                                &outcome.state,
                                                *completed_paths,
                                            )? {
                                                return Ok(InvariantExplorationSummary::stopped());
                                            }
                                            continue;
                                        }
                                        // A top-level call that itself reverts cannot change
                                        // persistent state, but it still consumes one invariant
                                        // sequence step. Preserve the pre-call world together with
                                        // the reverted branch constraints so end-only and periodic
                                        // invariant checks observe the same call schedule as the
                                        // concrete campaign.
                                        let mut reverted_state = sequence.state.clone();
                                        reverted_state
                                            .take_reverted_top_level_effects(outcome.state);
                                        reverted_state
                                    }
                                    CallStatus::Success => outcome.state,
                                };
                                if same_checks && !post_state.call_changed_state(&sequence.state) {
                                    completed_call = true;
                                    continue;
                                }
                                // With `check_interval = 1`, Forge checks no invariant after a
                                // failed call. An expectation that the call left unmet would fail
                                // the check.
                                let after_invariant = after_invariant_for(steps.len());
                                let skip_check = failed
                                    && params.check_interval == 1
                                    && after_invariant.is_none()
                                    && !post_state.clone().settle_expectations();
                                let carry_state = steps.len() < params.depth;
                                if !skip_check
                                    && symbolic_invariant_should_check(
                                        steps.len(),
                                        params.depth,
                                        params.check_interval,
                                    )
                                {
                                    match sink.check_state(
                                        self,
                                        &post_state,
                                        &steps,
                                        true,
                                        after_invariant,
                                        carry_state,
                                        completed_paths,
                                    )? {
                                        InvariantStepAction::Stop => {
                                            return Ok(InvariantExplorationSummary::stopped());
                                        }
                                        InvariantStepAction::Continue {
                                            continued,
                                            next_states,
                                        } => {
                                            sequence_continued |= continued;
                                            for state in next_states {
                                                next_frontier.push(SequencePath {
                                                    state,
                                                    steps: steps.clone(),
                                                });
                                            }
                                        }
                                    }
                                } else {
                                    sequence_continued = true;
                                    if carry_state {
                                        next_frontier
                                            .push(SequencePath { state: post_state, steps });
                                    }
                                }
                            }
                            if self.cx.symbols_exhausted() {
                                return Ok(InvariantExplorationSummary::stopped());
                            }
                        }
                    }
                }
                // No handler call continues this sequence. The first call has to complete, as only
                // the state after `setUp` was checked. A sequence that is too short to be a run
                // never got `afterInvariant`, nor the final check unless the interval has one here.
                if !sequence_continued {
                    sequence_unchecked |= (depth == 0 && !completed_call)
                        || (depth < params.min_depth
                            && (params.after_invariant.is_some()
                                || !symbolic_invariant_should_check(
                                    depth,
                                    params.depth,
                                    params.check_interval,
                                )));
                }
            }

            if sink.flush_checks(self) {
                return Ok(InvariantExplorationSummary::stopped());
            }
            if next_frontier.is_empty() {
                break;
            }
            frontier = next_frontier;
        }

        if sink.flush_checks(self) {
            return Ok(InvariantExplorationSummary::stopped());
        }
        Ok(InvariantExplorationSummary { reaches_new_target, sequence_unchecked })
    }

    /// Explores handler sequences once via [`Self::explore_invariant_sequences`] and evaluates
    /// predicates across a bounded worker pool where each predicate receives its own solver budget
    /// and `symbolic.timeout` allowance.
    fn run_invariant_suite_parallel<'a>(
        &mut self,
        input: &SymbolicInvariantSuiteRunInput<'a>,
    ) -> Vec<SymbolicInvariantRunResult> {
        let count = input.invariants.len();
        if let Err(err) = self.begin_run_with_cx(&input.executor, true, SymCx::new_shared()) {
            return vec![
                SymbolicInvariantRunResult::Incomplete {
                    kind: err.stop_reason(),
                    reason: err.to_string(),
                    stats: SymbolicStats::default(),
                };
                count
            ];
        }
        let default_unobserved_sender = input.senders.is_empty().then_some(input.sender);
        self.unobserved_sender = default_unobserved_sender;

        let max_workers = input
            .max_workers
            .unwrap_or_else(|| thread::available_parallelism().map(usize::from).unwrap_or(1))
            .max(1);
        let params = InvariantExplorationParams {
            executor: &input.executor,
            invariant_address: input.invariant_address,
            sender: input.sender,
            after_invariant: input.after_invariant,
            targets: &input.targets,
            senders: &input.senders,
            excluded_senders: &input.excluded_senders,
            depth: input.depth,
            min_depth: input.min_depth,
            check_interval: input.check_interval,
            fail_on_revert: input.fail_on_revert,
            ffi_enabled: input.ffi_enabled,
            dynamic_targets: input.dynamic_targets.as_ref(),
            excluded_targets: &input.excluded_targets,
        };

        let mut final_results = vec![None; count];
        let mut per_predicate_used_keys = vec![HashSet::default(); count];
        let mut fallback_indices = Vec::new();
        let mut handler_budget = self.timeout();
        let mut last_producer_ok = true;

        let initial_sat_cache = self.solver.sat_cache_snapshot();
        let predicate_slots = (0..count)
            .map(|idx| {
                let mut exec = Self::new(self.config.clone());
                exec.cx = self.cx.fork_shared(idx, count);
                exec.unobserved_sender = default_unobserved_sender;
                exec.loop_invariant.set_reverts_observable(true);
                exec.solver.merge_sat_cache(&initial_sat_cache);
                let fallback_standalone = exec.cx.symbols_exhausted();
                Mutex::new(SuitePredicateState {
                    idx,
                    predicate: input.invariants[idx],
                    exec,
                    check_time: Duration::ZERO,
                    predicate_paths: 0,
                    explored_depth: 0,
                    unchecked: false,
                    observed_sender: false,
                    hit_wall_timeout: false,
                    fallback_standalone,
                    retry_hard_arithmetic: false,
                    outcome: None,
                })
            })
            .collect::<Vec<_>>();
        let pool_state = Mutex::new(SuitePoolState::default());
        let helper_panicked = AtomicBool::new(false);
        let work_cv = Condvar::new();
        let done_cv = Condvar::new();

        let helper_count = count.min(max_workers).saturating_sub(1);
        thread::scope(|scope| {
            let make_executor = input.make_executor;
            {
                let mut state = pool_state.lock().unwrap_or_else(PoisonError::into_inner);
                for _ in 0..helper_count {
                    // Gracefully fall back to fewer workers if the OS refuses thread creation.
                    if thread::Builder::new()
                        .name("sym-inv-worker".to_string())
                        .stack_size(SUITE_WORKER_STACK_SIZE)
                        .spawn_scoped(scope, || {
                            suite_worker_loop(
                                &predicate_slots,
                                &pool_state,
                                &helper_panicked,
                                &work_cv,
                                &done_cv,
                                make_executor,
                            );
                        })
                        .is_ok()
                    {
                        state.live_helpers += 1;
                    }
                }
            }
            let _shutdown = PoolShutdownGuard { state: &pool_state, work_cv: &work_cv };
            let local_executor = make_executor();
            let mut local_sessions = HashMap::default();
            let mut active_slot_indices = (0..count).collect::<Vec<_>>();

            for mode in [DeferredPathMode::Skip, DeferredPathMode::Yield, DeferredPathMode::Drain] {
                if helper_panicked.load(Ordering::Acquire)
                    || input.should_stop.is_some_and(|stop| stop())
                {
                    break;
                }
                if mode != DeferredPathMode::Skip {
                    if !self.retries_nested_deferred(last_producer_ok)
                        || handler_budget.is_some_and(|rem| rem.is_zero())
                    {
                        break;
                    }
                    active_slot_indices.retain(|&slot_idx| {
                        let pred = predicate_slots[slot_idx]
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        !pred.fallback_standalone
                            && pred.exec.stateless_retry_safe
                            && !pred.hit_wall_timeout
                            && handler_budget.is_none_or(|budget| budget > pred.check_time)
                            && pred.retry_hard_arithmetic
                    });
                    if active_slot_indices.is_empty() {
                        break;
                    }
                    self.deferred_incomplete = None;
                    self.cut_loops.clear();
                    self.dropped_paths = 0;
                    self.unobserved_sender = default_unobserved_sender;
                    self.nested_deferred_mode = mode;
                    for &slot_idx in &active_slot_indices {
                        let mut pred = predicate_slots[slot_idx]
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        pred.exec.deferred_incomplete = None;
                        pred.exec.cut_loops.clear();
                        pred.exec.dropped_paths = 0;
                        pred.exec.unobserved_sender = default_unobserved_sender;
                        pred.exec.nested_deferred_mode = mode;
                        pred.predicate_paths = 0;
                        pred.explored_depth = 0;
                        pred.unchecked = false;
                        pred.observed_sender = false;
                        pred.retry_hard_arithmetic = false;
                        pred.outcome = None;
                    }
                }

                self.set_deadline(handler_budget.map(|rem| Instant::now() + rem));

                let mut sink = ParallelSuiteSink {
                    should_stop: input.should_stop,
                    invariant_address: input.invariant_address,
                    default_unobserved_sender,
                    predicate_slots: &predicate_slots,
                    active_slot_indices: &active_slot_indices,
                    pool_state: &pool_state,
                    helper_panicked: &helper_panicked,
                    work_cv: &work_cv,
                    done_cv: &done_cv,
                    local_executor: &local_executor,
                    local_sessions: &mut local_sessions,
                    pending_items: Vec::new(),
                    last_sat_gen: self.solver.sat_cache_generation(),
                    handler_budget,
                    handler_work_start: Instant::now(),
                };

                let mut handler_paths = 0usize;
                let res = self.explore_invariant_sequences(&params, &mut sink, &mut handler_paths);
                if res.is_err() && !sink.should_stop() && !self.cx.symbols_exhausted() {
                    let _ = sink.flush_checks(self);
                }
                sink.charge_handler_time(self);
                handler_budget = sink.handler_budget;
                last_producer_ok = res.is_ok();
                let stopped = sink.should_stop();

                if stopped {
                    break;
                }

                // If the partitioned shared producer symbol table ran out of IDs, keep any
                // outcomes already produced by earlier untainted flushes and re-run remaining
                // predicates standalone with the full single-context symbol ID space.
                if self.cx.symbols_exhausted() {
                    for &slot_idx in &active_slot_indices {
                        let mut pred = predicate_slots[slot_idx]
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        if !pred.fallback_standalone
                            && let Some(outcome) = pred.outcome.take()
                        {
                            per_predicate_used_keys[pred.idx]
                                .extend(self.cx.used_length_keys().iter().cloned());
                            per_predicate_used_keys[pred.idx]
                                .extend(pred.exec.cx.used_length_keys().clone());
                            final_results[pred.idx] = Some(outcome);
                        } else if !fallback_indices.contains(&pred.idx) {
                            fallback_indices.push(pred.idx);
                        }
                    }
                    break;
                }

                let handler_stats = self.stats_with_paths(handler_paths);
                let handler_observed_sender =
                    default_unobserved_sender.is_some() && self.unobserved_sender.is_none();
                let handler_deferred = self.deferred_incomplete;
                let handler_cut_loop = self.has_uncovered_loop();
                let (producer_err, reaches_new_target, sequence_unchecked) = match res {
                    Ok(summary) => (None, summary.reaches_new_target, summary.sequence_unchecked),
                    Err(err) => (Some(err), false, false),
                };

                let cx_meta = self.cx.meta_snapshot();
                for &slot_idx in &active_slot_indices {
                    let mut pred =
                        predicate_slots[slot_idx].lock().unwrap_or_else(PoisonError::into_inner);
                    // One of the two contexts may know the hash of an address that the other one
                    // took for another. A standalone run can repeat its passes.
                    pred.exec.cx.sync_meta_from(&cx_meta);
                    check_used_addresses(&mut pred.exec.cx, &input.executor, Vec::new());
                    if pred.fallback_standalone
                        || self.cx.missed_created_address()
                        || pred.exec.cx.missed_created_address()
                    {
                        if !fallback_indices.contains(&pred.idx) {
                            fallback_indices.push(pred.idx);
                        }
                        continue;
                    }
                    per_predicate_used_keys[pred.idx]
                        .extend(self.cx.used_length_keys().iter().cloned());
                    per_predicate_used_keys[pred.idx]
                        .extend(pred.exec.cx.used_length_keys().clone());
                    pred.retry_hard_arithmetic = false;
                    let outcome = match pred.outcome.take() {
                        Some(outcome) => outcome,
                        None => {
                            let merged_deferred = merge_deferred_incomplete(
                                handler_deferred,
                                pred.exec.deferred_incomplete,
                            );
                            let mut combined_stats = handler_stats
                                .combine_with(pred.exec.stats_with_paths(pred.predicate_paths));
                            let cut_loop_uncovered =
                                handler_cut_loop || pred.exec.has_uncovered_loop();
                            if let Some(err) = &producer_err {
                                pred.hit_wall_timeout |= matches!(err, SymbolicError::Timeout(_));
                                let (kind, mut reason) =
                                    pred.exec.incomplete_reason_for(err, merged_deferred);
                                if let SymbolicError::PathLimit(limit) = *err {
                                    combined_stats.paths = combined_stats.paths.min(limit);
                                    if pred.explored_depth > 0 {
                                        reason = format!(
                                            "{reason} after fully exploring invariant depth {}",
                                            pred.explored_depth
                                        );
                                    }
                                }
                                SymbolicInvariantRunResult::Incomplete {
                                    kind,
                                    reason,
                                    stats: combined_stats,
                                }
                            } else if let Some((kind, reason)) = pred
                                .exec
                                .deferred_incomplete_message(merged_deferred, cut_loop_uncovered)
                            {
                                pred.retry_hard_arithmetic =
                                    merged_deferred == Some(DeferredIncomplete::HardArithmetic);
                                SymbolicInvariantRunResult::Incomplete {
                                    kind,
                                    reason,
                                    stats: combined_stats,
                                }
                            } else if reaches_new_target {
                                SymbolicInvariantRunResult::Incomplete {
                                    kind: SymbolicStopReason::Stuck,
                                    reason: "symbolic invariant execution does not model targets \
                                             discovered during the run"
                                        .to_string(),
                                    stats: combined_stats,
                                }
                            } else if sequence_unchecked || pred.unchecked {
                                SymbolicInvariantRunResult::Incomplete {
                                    kind: SymbolicStopReason::Stuck,
                                    reason: "no successful symbolic paths".to_string(),
                                    stats: combined_stats,
                                }
                            } else if handler_observed_sender || pred.observed_sender {
                                SymbolicInvariantRunResult::Incomplete {
                                    kind: SymbolicStopReason::Stuck,
                                    reason:
                                        "symbolic invariant execution requires explicit target \
                                             senders"
                                            .to_string(),
                                    stats: combined_stats,
                                }
                            } else {
                                SymbolicInvariantRunResult::Safe(combined_stats)
                            }
                        }
                    };
                    let unwritten_storage_sequence = pred
                        .exec
                        .unwritten_storage_sequence
                        .clone()
                        .or_else(|| self.unwritten_storage_sequence.clone());
                    final_results[pred.idx] =
                        Some(outcome.or_counterexample(unwritten_storage_sequence));
                }
            }
        });

        drop(predicate_slots);
        if let Some(payload) =
            pool_state.into_inner().unwrap_or_else(PoisonError::into_inner).helper_panic
        {
            resume_unwind(payload);
        }

        for idx in fallback_indices {
            if input.should_stop.is_some_and(|stop| stop()) {
                break;
            }
            let (res, used_length_keys) = self.run_suite_predicate_alone(input, idx);
            per_predicate_used_keys[idx] = used_length_keys;
            final_results[idx] = Some(res);
        }

        self.suite_used_length_keys = per_predicate_used_keys;
        final_results.into_iter().map(|res| res.unwrap_or_else(missing_suite_result)).collect()
    }

    /// Returns whether Forge would add one of `accounts` to the targets of an invariant without
    /// `targetContract` if a handler call touched it: a contract with project code in `state` that
    /// the filters target and `setUp` did not deploy. Code with symbolic bytes counts as such a
    /// contract.
    fn may_add_target<'b>(
        &mut self,
        params: &InvariantExplorationParams<'_, '_>,
        state: &PathState,
        accounts: impl IntoIterator<Item = &'b Address>,
    ) -> Result<bool, SymbolicError> {
        self.may_add_target_in(
            params.executor,
            params.invariant_address,
            params.dynamic_targets.copied(),
            params.excluded_targets,
            state,
            accounts,
        )
    }

    pub(super) fn may_add_target_in<'b>(
        &mut self,
        executor: &ExecutorView<'_>,
        invariant_address: Address,
        dynamic_targets: Option<DynamicTargetCtx<'_>>,
        excluded_targets: &[Address],
        state: &PathState,
        accounts: impl IntoIterator<Item = &'b Address>,
    ) -> Result<bool, SymbolicError> {
        let Some(targets) = dynamic_targets else { return Ok(false) };
        let mut world = state.world.clone();
        for &address in accounts {
            if address == invariant_address
                || targets.setup_contracts.contains_key(&address)
                || excluded_targets.contains(&address)
                || executor.is_listed_precompile(address)
                || [CHEATCODE_ADDRESS, HARDHAT_CONSOLE_ADDRESS, SYMBOLIC_VM_COMPAT_ADDRESS]
                    .contains(&address)
            {
                continue;
            }
            let code = world.extcode(&mut self.cx, executor, address)?;
            if code.is_empty() {
                continue;
            }
            let Some(bytes) = code.bytes().as_concrete_slice() else { return Ok(true) };
            if let Some((artifact, contract)) =
                targets.project_contracts.find_by_deployed_code(bytes)
                && !matches!(
                    targets.artifact_filters.get_targeted_functions(artifact, &contract.abi),
                    Ok(None)
                )
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) fn stats_with_paths(&self, paths: usize) -> SymbolicStats {
        SymbolicStats {
            paths,
            used_default_length: self.cx.used_default_length,
            summaries_built: self.summary_cache.summaries_built,
            summary_hits: self.summary_cache.summary_hits,
            ..self.solver.stats()
        }
    }

    /// Returns the incomplete result for a run that `err` stopped after `paths` completed paths.
    pub(super) fn incomplete_with_paths(
        &self,
        err: &SymbolicError,
        paths: usize,
    ) -> SymbolicRunResult {
        let (kind, reason) = self.incomplete_reason(err);
        SymbolicRunResult::Incomplete { kind, reason, stats: self.stats_with_paths(paths) }
    }

    /// Returns whether Forge's `fail_on_revert` rule ignores the first reverting callee of the
    /// running fuzz test on `state`, which makes the test pass however the path ends. A failure
    /// then only reverts its call, because the other paths of the call can still fail the test.
    pub(super) fn fuzz_reverter_ignored(
        &self,
        executor: &ExecutorView<'_>,
        state: &PathState,
    ) -> bool {
        self.lenient_fuzz_target.is_some_and(|target| {
            should_ignore_revert(false, target, state.reverter, executor.extra_cheatcode_addresses)
        })
    }
}

fn order_roots_by_corpus_seed_count(roots: &mut [PathState], order: SymbolicExplorationOrder) {
    let Some((first, rest)) = roots.split_first() else {
        return;
    };
    if rest.iter().all(|root| root.corpus_seed_model_count() == first.corpus_seed_model_count()) {
        return;
    }

    match order {
        SymbolicExplorationOrder::Bfs => {
            roots.sort_by_key(|root| Reverse(root.corpus_seed_model_count()));
        }
        SymbolicExplorationOrder::Dfs => {
            roots.sort_by_key(PathState::corpus_seed_model_count);
        }
    }
}

const fn symbolic_invariant_should_check(
    sequence_len: usize,
    depth: usize,
    check_interval: u32,
) -> bool {
    sequence_len == depth
        || (check_interval != 0 && sequence_len.is_multiple_of(check_interval as usize))
}

/// Returns the senders that a run draws its calls from.
fn invariant_senders(
    sender: Address,
    targeted: &[Address],
    excluded: &[Address],
) -> Result<Vec<Address>, SymbolicError> {
    let mut senders = if targeted.is_empty() { vec![sender] } else { targeted.to_vec() };
    senders.retain(|sender| !excluded.contains(sender));
    if senders.is_empty() {
        return Err(SymbolicError::Unsupported("symbolic invariant senders are excluded"));
    }
    Ok(senders)
}

/// Returns the result of a suite predicate that the run stopped before.
fn missing_suite_result() -> SymbolicInvariantRunResult {
    SymbolicInvariantRunResult::Incomplete {
        kind: SymbolicStopReason::Error,
        reason: "symbolic invariant suite exploration produced no result".to_string(),
        stats: SymbolicStats::default(),
    }
}

/// Symbol ID base reserved for predicate workers so fresh predicate symbols never collide with
/// handler symbols allocated from `0` by the producer.
const PREDICATE_SYMBOL_BASE: usize = 1 << 30;
/// Disjoint symbol ID stride per predicate to avoid cross-worker hash-cons contention.
const PREDICATE_SYMBOL_STRIDE: usize = 1 << 20;
const SUITE_CHECK_BATCH_SIZE: usize = 64;
const SUITE_WORKER_STACK_SIZE: usize = 8 * 1024 * 1024;

struct InvariantExplorationParams<'b, 'a> {
    executor: &'b ExecutorView<'a>,
    invariant_address: Address,
    sender: Address,
    after_invariant: Option<&'a Function>,
    targets: &'b [SymbolicInvariantTarget],
    senders: &'b [Address],
    excluded_senders: &'b [Address],
    depth: usize,
    min_depth: usize,
    check_interval: u32,
    fail_on_revert: bool,
    ffi_enabled: bool,
    dynamic_targets: Option<&'b DynamicTargetCtx<'a>>,
    excluded_targets: &'b [Address],
}

struct InvariantExplorationSummary {
    reaches_new_target: bool,
    sequence_unchecked: bool,
}

impl InvariantExplorationSummary {
    const fn stopped() -> Self {
        Self { reaches_new_target: false, sequence_unchecked: false }
    }
}

enum InvariantStepAction {
    Continue { continued: bool, next_states: Vec<PathState> },
    Stop,
}

trait InvariantCheckSink<'a> {
    fn should_stop(&self) -> bool {
        false
    }

    #[expect(clippy::too_many_arguments)]
    fn check_state(
        &mut self,
        exec: &mut SymbolicExecutor,
        state: &PathState,
        steps: &[SequenceStepTemplate],
        check_predicates: bool,
        after_invariant: Option<&'a Function>,
        carry_state: bool,
        completed_paths: &mut usize,
    ) -> Result<InvariantStepAction, SymbolicError>;

    fn on_handler_failure(
        &mut self,
        exec: &mut SymbolicExecutor,
        kind: SymbolicInvariantCounterexampleKind,
        steps: &[SequenceStepTemplate],
        state: &PathState,
        completed_paths: usize,
    ) -> Result<bool, SymbolicError>;

    fn on_depth_ready(
        &mut self,
        exec: &mut SymbolicExecutor,
        depth: usize,
        handler_complete: bool,
    ) -> bool;

    fn flush_checks(&mut self, exec: &mut SymbolicExecutor) -> bool;
}

struct SinglePredicateSink<'b, 'a, 'c> {
    executor: &'b ExecutorView<'a>,
    invariant_address: Address,
    invariant: &'a Function,
    explored_depth: &'c mut usize,
    unchecked: bool,
    counterexample: Option<SymbolicInvariantRunResult>,
}

impl<'a> InvariantCheckSink<'a> for SinglePredicateSink<'_, 'a, '_> {
    fn check_state(
        &mut self,
        exec: &mut SymbolicExecutor,
        state: &PathState,
        steps: &[SequenceStepTemplate],
        check_predicates: bool,
        after_invariant: Option<&'a Function>,
        carry_state: bool,
        completed_paths: &mut usize,
    ) -> Result<InvariantStepAction, SymbolicError> {
        let (check, after) = if check_predicates {
            (self.invariant, after_invariant)
        } else if let Some(after) = after_invariant {
            (after, None)
        } else {
            return Ok(InvariantStepAction::Continue { continued: false, next_states: Vec::new() });
        };
        let cut_loops = exec.cut_loops.len();
        let (checks, refuted) = match exec.execute_invariant_check(
            self.executor,
            state,
            steps,
            self.invariant_address,
            check,
            after,
            false,
            completed_paths,
        )? {
            InvariantCheckOutcome::Failed(counterexample) => {
                self.counterexample = Some(counterexample);
                return Ok(InvariantStepAction::Stop);
            }
            InvariantCheckOutcome::Completed { checks, refuted } => (checks, refuted),
        };
        let continued = refuted || !checks.is_empty();
        self.unchecked |= !continued;
        let next_states = if carry_state {
            exec.states_after_check(self.executor, state, checks, cut_loops)
        } else {
            Vec::new()
        };
        Ok(InvariantStepAction::Continue { continued, next_states })
    }

    fn on_handler_failure(
        &mut self,
        exec: &mut SymbolicExecutor,
        kind: SymbolicInvariantCounterexampleKind,
        steps: &[SequenceStepTemplate],
        state: &PathState,
        completed_paths: usize,
    ) -> Result<bool, SymbolicError> {
        self.counterexample =
            exec.invariant_counterexample(kind, steps, state, false, completed_paths)?;
        Ok(self.counterexample.is_some())
    }

    fn on_depth_ready(
        &mut self,
        _exec: &mut SymbolicExecutor,
        depth: usize,
        handler_complete: bool,
    ) -> bool {
        if handler_complete && !self.unchecked {
            *self.explored_depth = depth;
        }
        false
    }

    fn flush_checks(&mut self, _exec: &mut SymbolicExecutor) -> bool {
        false
    }
}

struct HandlerCheckItem<'a> {
    state: PathState,
    steps: Vec<SequenceStepTemplate>,
    check_predicates: bool,
    after_invariant: Option<&'a Function>,
    carry_state: bool,
    /// The counters when the handler exploration reached the state.
    handler_stats: SymbolicStats,
    /// What was left of the timeout then, if there is one.
    handler_budget: Option<Duration>,
}

struct SuitePredicateState<'a> {
    idx: usize,
    predicate: &'a Function,
    exec: SymbolicExecutor,
    /// The time that the checks of this predicate took.
    check_time: Duration,
    predicate_paths: usize,
    explored_depth: usize,
    unchecked: bool,
    observed_sender: bool,
    hit_wall_timeout: bool,
    fallback_standalone: bool,
    retry_hard_arithmetic: bool,
    outcome: Option<SymbolicInvariantRunResult>,
}

impl SuitePredicateState<'_> {
    const fn is_active(&self) -> bool {
        self.outcome.is_none() && !self.fallback_standalone
    }
}

struct SuiteBatchPayload<'a> {
    invariant_address: Address,
    default_unobserved_sender: Option<Address>,
    should_stop: Option<&'a (dyn Fn() -> bool + Sync)>,
    active_slots: Vec<usize>,
    next_slot: AtomicUsize,
    cx_meta: SymCxMetaSnapshot,
    sat_cache: Option<SolverCacheSnapshot>,
    folded_slots: FoldedSlots,
    /// The last loop havoc epoch that the states in `items` may use.
    havoc_epoch: u64,
    items: Vec<HandlerCheckItem<'a>>,
}

#[derive(Default)]
struct SuitePoolState<'a> {
    generation: u64,
    batch: Option<Arc<SuiteBatchPayload<'a>>>,
    live_helpers: usize,
    pending_helpers: usize,
    shutdown: bool,
    helper_panic: Option<Box<dyn Any + Send + 'static>>,
}

struct PoolShutdownGuard<'p, 'a> {
    state: &'p Mutex<SuitePoolState<'a>>,
    work_cv: &'p Condvar,
}

impl Drop for PoolShutdownGuard<'_, '_> {
    fn drop(&mut self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.shutdown = true;
        state.batch = None;
        self.work_cv.notify_all();
    }
}

fn suite_worker_loop<'a>(
    predicate_slots: &[Mutex<SuitePredicateState<'a>>],
    pool_state: &Mutex<SuitePoolState<'a>>,
    helper_panicked: &AtomicBool,
    work_cv: &Condvar,
    done_cv: &Condvar,
    make_executor: &'a (dyn Fn() -> ExecutorView<'a> + Sync),
) {
    let mut seen_gen = 0u64;
    let mut in_batch = false;
    let res = catch_unwind(AssertUnwindSafe(|| {
        let executor_view = make_executor();
        let mut sessions = HashMap::default();
        loop {
            let batch = {
                let mut state = pool_state.lock().unwrap_or_else(PoisonError::into_inner);
                while !state.shutdown && state.generation == seen_gen {
                    state = work_cv.wait(state).unwrap_or_else(PoisonError::into_inner);
                }
                if state.shutdown {
                    break;
                }
                seen_gen = state.generation;
                in_batch = true;
                Arc::clone(state.batch.as_ref().expect("batch populated before waking workers"))
            };
            run_suite_batch_worker(
                predicate_slots,
                &batch,
                helper_panicked,
                &executor_view,
                &mut sessions,
            );
            let mut state = pool_state.lock().unwrap_or_else(PoisonError::into_inner);
            in_batch = false;
            state.pending_helpers = state.pending_helpers.saturating_sub(1);
            if state.pending_helpers == 0 {
                done_cv.notify_one();
            }
        }
    }));
    let mut state = pool_state.lock().unwrap_or_else(PoisonError::into_inner);
    state.live_helpers = state.live_helpers.saturating_sub(1);
    if let Err(payload) = res {
        state.helper_panic.get_or_insert(payload);
        state.shutdown = true;
        state.batch = None;
        helper_panicked.store(true, Ordering::Release);
        work_cv.notify_all();
    }
    if in_batch || state.generation != seen_gen {
        state.pending_helpers = state.pending_helpers.saturating_sub(1);
        if state.pending_helpers == 0 {
            done_cv.notify_one();
        }
    }
}

fn run_suite_batch_worker<'a>(
    predicate_slots: &[Mutex<SuitePredicateState<'a>>],
    batch: &SuiteBatchPayload<'a>,
    helper_panicked: &AtomicBool,
    executor_view: &ExecutorView<'a>,
    sessions: &mut HashMap<String, Vec<runtime::SolverSession>>,
) {
    loop {
        if helper_panicked.load(Ordering::Acquire) || batch.should_stop.is_some_and(|stop| stop()) {
            break;
        }
        let active_idx = batch.next_slot.fetch_add(1, Ordering::Relaxed);
        let Some(&slot_idx) = batch.active_slots.get(active_idx) else {
            break;
        };
        let mut pred = predicate_slots[slot_idx].lock().unwrap_or_else(PoisonError::into_inner);
        if !pred.is_active() {
            continue;
        }
        pred.exec.folded_slots = batch.folded_slots.clone();
        pred.exec.loop_invariant.skip_havoc_epochs(batch.havoc_epoch);
        pred.exec.solver.set_sessions(std::mem::take(sessions));
        evaluate_predicate_batch(
            &mut pred,
            executor_view,
            batch.invariant_address,
            batch.default_unobserved_sender,
            batch.should_stop,
            &batch.cx_meta,
            batch.sat_cache.as_ref(),
            &batch.items,
        );
        *sessions = pred.exec.solver.take_sessions();
    }
}

struct ParallelSuiteSink<'p, 'a> {
    should_stop: Option<&'a (dyn Fn() -> bool + Sync)>,
    invariant_address: Address,
    default_unobserved_sender: Option<Address>,
    predicate_slots: &'p [Mutex<SuitePredicateState<'a>>],
    active_slot_indices: &'p [usize],
    pool_state: &'p Mutex<SuitePoolState<'a>>,
    helper_panicked: &'p AtomicBool,
    work_cv: &'p Condvar,
    done_cv: &'p Condvar,
    local_executor: &'p ExecutorView<'a>,
    local_sessions: &'p mut HashMap<String, Vec<runtime::SolverSession>>,
    pending_items: Vec<HandlerCheckItem<'a>>,
    last_sat_gen: u64,
    handler_budget: Option<Duration>,
    handler_work_start: Instant,
}

impl<'a> ParallelSuiteSink<'_, 'a> {
    fn charge_handler_time(&mut self, exec: &mut SymbolicExecutor) {
        let elapsed = self.handler_work_start.elapsed();
        self.handler_work_start = Instant::now();
        if let Some(budget) = &mut self.handler_budget {
            *budget = budget.saturating_sub(elapsed);
        }
        exec.set_deadline(self.handler_budget.map(|rem| Instant::now() + rem));
    }

    fn all_done(&self) -> bool {
        self.active_slot_indices.iter().all(|&slot_idx| {
            !self.predicate_slots[slot_idx]
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_active()
        })
    }

    fn min_active_predicate_paths(&self) -> Option<usize> {
        self.active_slot_indices
            .iter()
            .filter_map(|&slot_idx| {
                let pred =
                    self.predicate_slots[slot_idx].lock().unwrap_or_else(PoisonError::into_inner);
                pred.is_active().then_some(pred.predicate_paths)
            })
            .min()
    }
}

impl<'a> InvariantCheckSink<'a> for ParallelSuiteSink<'_, 'a> {
    fn should_stop(&self) -> bool {
        self.helper_panicked.load(Ordering::Acquire) || self.should_stop.is_some_and(|stop| stop())
    }

    fn check_state(
        &mut self,
        exec: &mut SymbolicExecutor,
        state: &PathState,
        steps: &[SequenceStepTemplate],
        check_predicates: bool,
        after_invariant: Option<&'a Function>,
        carry_state: bool,
        completed_paths: &mut usize,
    ) -> Result<InvariantStepAction, SymbolicError> {
        if self.should_stop() || exec.cx.symbols_exhausted() {
            self.pending_items.clear();
            return Ok(InvariantStepAction::Stop);
        }
        self.charge_handler_time(exec);
        self.pending_items.push(HandlerCheckItem {
            state: state.clone(),
            steps: steps.to_vec(),
            check_predicates,
            after_invariant,
            carry_state,
            handler_stats: exec.stats_with_paths(*completed_paths),
            handler_budget: self.handler_budget,
        });
        let reached_path_limit = self.min_active_predicate_paths().is_some_and(|min_pred_paths| {
            completed_paths.saturating_add(min_pred_paths) >= exec.config.path_width() as usize
        });
        if (self.pending_items.len() >= SUITE_CHECK_BATCH_SIZE || reached_path_limit)
            && self.flush_checks(exec)
        {
            return Ok(InvariantStepAction::Stop);
        }
        let next = if carry_state { vec![state.clone()] } else { Vec::new() };
        Ok(InvariantStepAction::Continue { continued: true, next_states: next })
    }

    fn on_handler_failure(
        &mut self,
        exec: &mut SymbolicExecutor,
        kind: SymbolicInvariantCounterexampleKind,
        steps: &[SequenceStepTemplate],
        state: &PathState,
        completed_paths: usize,
    ) -> Result<bool, SymbolicError> {
        if exec.cx.symbols_exhausted() {
            self.pending_items.clear();
            return Ok(true);
        }
        if self.flush_checks(exec) || self.should_stop() {
            return Ok(true);
        }
        let path_limit = exec.config.path_width() as usize;
        let handler_stats = exec.stats_with_paths(completed_paths);
        let mut ce = None;
        for &slot_idx in self.active_slot_indices {
            let mut pred =
                self.predicate_slots[slot_idx].lock().unwrap_or_else(PoisonError::into_inner);
            if !pred.is_active() {
                continue;
            }
            if completed_paths.saturating_add(pred.predicate_paths) > path_limit {
                let err = SymbolicError::PathLimit(path_limit);
                let (stop_kind, mut reason) = pred.exec.incomplete_reason(&err);
                if pred.explored_depth > 0 {
                    reason = format!(
                        "{reason} after fully exploring invariant depth {}",
                        pred.explored_depth
                    );
                }
                let mut stats =
                    handler_stats.combine_with(pred.exec.stats_with_paths(pred.predicate_paths));
                stats.paths = stats.paths.min(path_limit);
                pred.outcome =
                    Some(SymbolicInvariantRunResult::Incomplete { kind: stop_kind, reason, stats });
                continue;
            }
            let base_ce = match &ce {
                Some(existing) => existing,
                None => {
                    let built =
                        exec.invariant_counterexample(kind, steps, state, false, completed_paths)?;
                    if exec.cx.symbols_exhausted() {
                        return Ok(true);
                    }
                    let Some(built) = built else { return Ok(false) };
                    ce.insert(built)
                }
            };
            let mut pred_ce = base_ce.clone();
            if let SymbolicInvariantRunResult::Counterexample { stats, .. } = &mut pred_ce {
                *stats = stats.combine_with(pred.exec.stats_with_paths(pred.predicate_paths));
            }
            pred.outcome = Some(pred_ce);
        }
        Ok(true)
    }

    fn on_depth_ready(
        &mut self,
        exec: &mut SymbolicExecutor,
        depth: usize,
        handler_complete: bool,
    ) -> bool {
        if exec.cx.symbols_exhausted() {
            self.pending_items.clear();
            return true;
        }
        if self.flush_checks(exec) || self.should_stop() {
            return true;
        }
        if handler_complete {
            for &slot_idx in self.active_slot_indices {
                let mut pred =
                    self.predicate_slots[slot_idx].lock().unwrap_or_else(PoisonError::into_inner);
                if pred.is_active() && !pred.unchecked && pred.exec.deferred_incomplete().is_none()
                {
                    pred.explored_depth = depth;
                }
            }
        }
        self.all_done()
    }

    fn flush_checks(&mut self, exec: &mut SymbolicExecutor) -> bool {
        if self.should_stop() || exec.cx.symbols_exhausted() {
            self.pending_items.clear();
            return true;
        }
        if self.pending_items.is_empty() {
            return self.all_done();
        }
        self.charge_handler_time(exec);
        let active_slots = self
            .active_slot_indices
            .iter()
            .copied()
            .filter(|&slot_idx| {
                self.predicate_slots[slot_idx]
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .is_active()
            })
            .collect::<Vec<_>>();
        if active_slots.is_empty() {
            self.pending_items.clear();
            return true;
        }

        let items = std::mem::take(&mut self.pending_items);
        let cx_meta = exec.cx.meta_snapshot();
        let current_gen = exec.solver.sat_cache_generation();
        let sat_cache = (current_gen != self.last_sat_gen).then(|| {
            self.last_sat_gen = current_gen;
            exec.solver.sat_cache_snapshot()
        });
        let batch = Arc::new(SuiteBatchPayload {
            invariant_address: self.invariant_address,
            default_unobserved_sender: self.default_unobserved_sender,
            should_stop: self.should_stop,
            active_slots,
            next_slot: AtomicUsize::new(0),
            cx_meta,
            sat_cache,
            folded_slots: exec.folded_slots.clone(),
            havoc_epoch: exec.loop_invariant.havoc_epoch(),
            items,
        });

        let dispatched_to_helpers = if batch.active_slots.len() <= 1 {
            false
        } else {
            let mut state = self.pool_state.lock().unwrap_or_else(PoisonError::into_inner);
            if state.shutdown || state.helper_panic.is_some() {
                return true;
            }
            if state.live_helpers == 0 {
                false
            } else {
                state.batch = Some(Arc::clone(&batch));
                state.pending_helpers = state.live_helpers;
                state.generation = state.generation.wrapping_add(1);
                self.work_cv.notify_all();
                true
            }
        };

        run_suite_batch_worker(
            self.predicate_slots,
            &batch,
            self.helper_panicked,
            self.local_executor,
            self.local_sessions,
        );
        if dispatched_to_helpers {
            let mut state = self.pool_state.lock().unwrap_or_else(PoisonError::into_inner);
            while state.pending_helpers > 0 {
                state = self.done_cv.wait(state).unwrap_or_else(PoisonError::into_inner);
            }
            state.batch = None;
        }

        // Do not charge predicate evaluation wall time against the producer's handler budget.
        self.handler_work_start = Instant::now();
        exec.set_deadline(self.handler_budget.map(|rem| Instant::now() + rem));
        self.all_done() || self.should_stop()
    }
}

#[expect(clippy::too_many_arguments)]
fn evaluate_predicate_batch(
    pred: &mut SuitePredicateState<'_>,
    executor_view: &ExecutorView<'_>,
    invariant_address: Address,
    default_unobserved_sender: Option<Address>,
    should_stop: Option<&(dyn Fn() -> bool + Sync)>,
    cx_meta: &SymCxMetaSnapshot,
    sat_cache: Option<&SolverCacheSnapshot>,
    items: &[HandlerCheckItem<'_>],
) {
    if pred.exec.cx.symbols_exhausted() {
        pred.fallback_standalone = true;
        return;
    }

    let worker_symbol_base =
        PREDICATE_SYMBOL_BASE.saturating_add(pred.idx.saturating_mul(PREDICATE_SYMBOL_STRIDE));
    pred.exec.cx.sync_meta_from(cx_meta);
    if let Some(sat_cache) = sat_cache {
        pred.exec.solver.merge_sat_cache(sat_cache);
    }
    let path_limit = pred.exec.config.path_width() as usize;

    let finish_err =
        |pred: &mut SuitePredicateState<'_>, err: &SymbolicError, handler_stats: SymbolicStats| {
            let (kind, mut reason) = pred.exec.incomplete_reason(err);
            let mut stats =
                handler_stats.combine_with(pred.exec.stats_with_paths(pred.predicate_paths));
            if let SymbolicError::PathLimit(limit) = *err {
                stats.paths = stats.paths.min(limit);
                if pred.explored_depth > 0 {
                    reason = format!(
                        "{reason} after fully exploring invariant depth {}",
                        pred.explored_depth
                    );
                }
            }
            pred.hit_wall_timeout |= matches!(err, SymbolicError::Timeout(_));
            pred.outcome = Some(SymbolicInvariantRunResult::Incomplete { kind, reason, stats });
        };

    for item in items {
        if should_stop.is_some_and(|stop| stop()) {
            break;
        }
        // The predicate gets what a run of its own would have left at this state.
        let check_start = Instant::now();
        pred.exec.deadline =
            item.handler_budget.map(|budget| check_start + budget.saturating_sub(pred.check_time));
        pred.exec.cx.set_deadline(pred.exec.deadline);
        pred.exec.solver.set_shared_queries(item.handler_stats.solver_queries);
        if let Err(err) = pred.exec.check_timeout() {
            finish_err(pred, &err, item.handler_stats);
            break;
        }
        let (check_fn, after_fn) = if item.check_predicates {
            (pred.predicate, item.after_invariant)
        } else if let Some(after) = item.after_invariant {
            (after, None)
        } else {
            continue;
        };

        let base_paths = item.handler_stats.paths.saturating_add(pred.predicate_paths);
        if base_paths >= path_limit {
            finish_err(pred, &SymbolicError::PathLimit(path_limit), item.handler_stats);
            break;
        }

        let mut pred_state = item.state.clone();
        pred_state.next_symbol = pred_state.next_symbol.max(worker_symbol_base);

        let (res, used_paths) = execute_suite_predicate_check(
            &mut pred.exec,
            executor_view,
            &pred_state,
            &item.steps,
            invariant_address,
            check_fn,
            after_fn,
            base_paths,
        );
        pred.check_time += check_start.elapsed();
        if pred.exec.cx.symbols_exhausted() {
            pred.fallback_standalone = true;
            break;
        }
        pred.predicate_paths += used_paths;
        if default_unobserved_sender.is_some() && pred.exec.unobserved_sender.is_none() {
            pred.observed_sender = true;
        }

        match res {
            Ok(InvariantCheckOutcome::Failed(mut counterexample)) => {
                if let SymbolicInvariantRunResult::Counterexample { stats, .. } =
                    &mut counterexample
                {
                    *stats = item
                        .handler_stats
                        .combine_with(pred.exec.stats_with_paths(pred.predicate_paths));
                }
                pred.outcome = Some(counterexample);
                break;
            }
            Ok(InvariantCheckOutcome::Completed { checks, refuted }) => {
                pred.unchecked |= checks.is_empty() && !refuted;
                // Non-terminal predicate checks that mutate replay/alias/svm metadata couple
                // predicate branch constraints to later handler depths. Re-run just this
                // predicate standalone instead of folding branch-specific metadata across paths.
                if item.carry_state
                    && checks
                        .iter()
                        .any(|check| check.check_binds_later_steps(&pred_state, executor_view))
                {
                    pred.fallback_standalone = true;
                    break;
                }
            }
            Err(err) => {
                finish_err(pred, &err, item.handler_stats);
                break;
            }
        }
    }
}

const fn merge_deferred_incomplete(
    primary: Option<DeferredIncomplete>,
    secondary: Option<DeferredIncomplete>,
) -> Option<DeferredIncomplete> {
    match (primary, secondary) {
        (None, other) | (other, None) => other,
        (Some(DeferredIncomplete::HardArithmetic), Some(other)) => Some(other),
        (Some(first), _) => Some(first),
    }
}

#[expect(clippy::too_many_arguments)]
fn execute_suite_predicate_check(
    exec: &mut SymbolicExecutor,
    executor_view: &ExecutorView<'_>,
    pred_state: &PathState,
    steps: &[SequenceStepTemplate],
    invariant_address: Address,
    check_fn: &Function,
    after_fn: Option<&Function>,
    base_paths: usize,
) -> (Result<InvariantCheckOutcome, SymbolicError>, usize) {
    let prev_deferred = exec.deferred_incomplete.take();
    let prev_cut_loops_len = exec.cut_loops.len();
    let prev_unobserved_sender = exec.unobserved_sender;
    let prev_dropped_paths = exec.dropped_paths;
    let prev_mode = exec.nested_deferred_mode;
    let mut budget_paths = base_paths;
    let mut res = exec.execute_invariant_check(
        executor_view,
        pred_state,
        steps,
        invariant_address,
        check_fn,
        after_fn,
        false,
        &mut budget_paths,
    );
    if !exec.cx.symbols_exhausted()
        && exec.stateless_retry_safe
        && exec.deferred_incomplete == Some(DeferredIncomplete::HardArithmetic)
        && matches!(&res, Ok(InvariantCheckOutcome::Completed { .. }))
    {
        for retry_mode in [DeferredPathMode::Yield, DeferredPathMode::Drain] {
            exec.deferred_incomplete = None;
            exec.cut_loops.truncate(prev_cut_loops_len);
            exec.unobserved_sender = prev_unobserved_sender;
            exec.dropped_paths = prev_dropped_paths;
            exec.nested_deferred_mode = retry_mode;
            budget_paths = base_paths;
            res = exec.execute_invariant_check(
                executor_view,
                pred_state,
                steps,
                invariant_address,
                check_fn,
                after_fn,
                false,
                &mut budget_paths,
            );
            if exec.cx.symbols_exhausted()
                || !exec.stateless_retry_safe
                || exec.deferred_incomplete != Some(DeferredIncomplete::HardArithmetic)
                || !matches!(&res, Ok(InvariantCheckOutcome::Completed { .. }))
            {
                break;
            }
        }
        exec.nested_deferred_mode = prev_mode;
    }
    exec.deferred_incomplete = merge_deferred_incomplete(prev_deferred, exec.deferred_incomplete);
    (res, budget_paths.saturating_sub(base_paths))
}
