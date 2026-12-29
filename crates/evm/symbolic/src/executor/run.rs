use super::*;
use foundry_evm::executors::should_ignore_revert;
use std::cmp::Reverse;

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
            depth_limited_paths: 0,
            deadline: None,
            nested_deferred_mode: DeferredPathMode::Skip,
            stateless_retry_safe: true,
            folded_slots: FoldedSlots::default(),
            equivalence: None,
            equivalence_side_a_calls: None,
            loop_merge: LoopMerge::default(),
            cut_loops: Vec::new(),
            loop_fork_check_time: Duration::ZERO,
            unwritten_storage_counterexample: None,
            unobserved_sender: None,
            lenient_fuzz_target: None,
        }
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
        self.depth_limited_paths = 0;
        self.nested_deferred_mode = DeferredPathMode::Skip;
        self.stateless_retry_safe = true;
        self.loop_merge.reset();
        self.cut_loops.clear();
        self.loop_fork_check_time = Duration::ZERO;
        self.equivalence_side_a_calls = None;
        self.unwritten_storage_counterexample = None;
        self.lenient_fuzz_target = None;
        self.deadline = if use_wall_clock_deadline { self.timeout_deadline() } else { None };
        self.cx.set_deadline(self.deadline);
    }

    /// Resets the state of a new run against `executor` and checks that the solver is available.
    fn begin_run(
        &mut self,
        executor: &ExecutorView<'_>,
        use_wall_clock_deadline: bool,
    ) -> Result<(), SymbolicError> {
        self.reset_run_state(use_wall_clock_deadline);
        // Record the preimages of the CREATE2 deployments and Keccak hashes setup made, so a
        // later CREATE2 address compares with theirs and a storage slot setup hashed, such as a
        // mapping entry, compares with a symbolic one.
        for (_, deployer, salt, initcode) in executor.setup_create2_deployments() {
            let salt = SymExpr::constant(&mut self.cx, (*salt).into());
            let deployer = SymExpr::constant(&mut self.cx, address_word(*deployer));
            concrete_initcode_create2_address_word(&mut self.cx, &deployer, salt, initcode);
        }
        for input in
            executor.setup_keccak_preimages().into_iter().flat_map(|hashes| hashes.values())
        {
            let input = input.iter().map(|&byte| SymExpr::constant(&mut self.cx, U256::from(byte)));
            let input = input.collect::<Vec<_>>();
            keccak_word(&mut self.cx, input);
        }
        // Record also those of the contracts that setup created with CREATE, found by trying the
        // nonces of each account, and of the default caller, the hash of a name, which created the
        // test contract. Where the bounded search misses one, a comparison with it can end
        // incomplete.
        let caller = b"foundry default caller";
        let preimage =
            caller.iter().map(|&byte| SymExpr::constant(&mut self.cx, U256::from(byte))).collect();
        self.cx.record_derived_address_preimage(keccak256(caller).into(), preimage);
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
        if let Some(deadline) = self.deadline
            && Instant::now() >= deadline
        {
            return Err(SymbolicError::Timeout(self.config.timeout.unwrap_or_default()));
        }
        Ok(())
    }

    /// Defers an incomplete result until all counterexample-producing modeled paths are explored.
    pub(super) fn defer_incomplete(&mut self, reason: &'static str) {
        self.defer_over_hard_arithmetic(DeferredIncomplete::Unsupported(reason));
    }

    /// Defers `reason` unless a reason other than hard arithmetic is already deferred.
    fn defer_over_hard_arithmetic(&mut self, reason: DeferredIncomplete) {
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
            self.deadline = self.solver.unknown_deadline().or_else(|| self.timeout_deadline());
            self.cx.set_deadline(self.deadline);
        }
    }

    /// Drops a path that reached the depth limit while continuing with its siblings.
    ///
    /// Like after a solver-unknown result, the search for counterexamples that remains is bounded
    /// by one timeout. Without a timeout, only the path limit bounds the paths dropped here.
    pub(super) fn drop_path_at_depth_limit(&mut self) -> Result<(), SymbolicError> {
        self.defer_over_hard_arithmetic(DeferredIncomplete::DepthLimit);
        self.start_timeout_if_unset();
        self.depth_limited_paths += 1;
        if self.depth_limited_paths >= self.config.path_width() {
            return Err(SymbolicError::DepthLimit(self.config.execution_depth()));
        }
        Ok(())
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
            self.deadline = self.timeout_deadline();
            self.cx.set_deadline(self.deadline);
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
        state: &mut PathState,
        outcome: StepOutcome,
    ) -> Result<bool, SymbolicError> {
        Ok(matches!(
            outcome,
            StepOutcome::Continue
                | StepOutcome::Forked
                | StepOutcome::AssumeRejected
                | StepOutcome::Skipped
        ) || self.deferred_path_is_feasible(state)?)
    }

    /// Runs a path's deferred feasibility check, if it has one.
    pub(super) fn deferred_path_is_feasible(
        &mut self,
        state: &mut PathState,
    ) -> Result<bool, SymbolicError> {
        Ok(!state.take_deferred_feasibility_check()
            || self.branch_is_sat_or_defer(state, &state.constraints)?)
    }

    /// Returns any deferred incomplete reason.
    pub(super) fn deferred_incomplete(&self) -> Option<(SymbolicStopReason, String)> {
        if self.deferred_incomplete.is_none()
            && let Some(bound) = self.config.loop_bound
            && !self.cut_loops.iter().all(CutLoop::is_covered)
        {
            return Some((
                SymbolicStopReason::Stuck,
                format!("symbolic loop bound exceeded ({bound})"),
            ));
        }
        Some(match self.deferred_incomplete? {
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

    /// Returns why a run that ended with `err` is incomplete. A path dropped at the depth limit
    /// before says more than a limit of the search that went on after it.
    pub(super) fn incomplete_reason(&self, err: &SymbolicError) -> (SymbolicStopReason, String) {
        self.deferred_incomplete()
            .filter(|_| self.deferred_incomplete == Some(DeferredIncomplete::DepthLimit))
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
                    stats: SymbolicStats::default(),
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
        if let Err(err) = self.begin_run(&input.executor, branch_candidates.is_some()) {
            return SymbolicRunResult::Incomplete {
                kind: err.stop_reason(),
                reason: err.to_string(),
                stats: SymbolicStats::default(),
            };
        }

        let mut completed_paths = 0;
        let mut result =
            match self.run_inner(&input, branch_candidates.as_deref_mut(), &mut completed_paths) {
                Ok(result) => result,
                Err(err) if err.is_path_limit() && branch_candidates.is_none() => {
                    return self.retry_with_merged_loop_exits(&input, err, completed_paths);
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
        while let SymbolicRunResult::Incomplete { kind, .. } = &result {
            if self.retries_broken_hash_pairs(known_hash_pairs) {
                known_hash_pairs = self.solver.stated_broken_hash_pairs();
            } else if self.retries_nested_deferred(*kind == SymbolicStopReason::Timeout)
                && let Some(mode) = modes.next()
            {
                self.nested_deferred_mode = mode;
            } else {
                break;
            }

            if let Err(err) = self.check_timeout() {
                return self.incomplete_with_paths(&err, completed_paths);
            }

            self.deferred_incomplete = None;
            self.cut_loops.clear();
            result = match self.run_inner(&input, None, &mut completed_paths) {
                Ok(result) => result,
                Err(err) => return self.incomplete_with_paths(&err, completed_paths),
            };
        }
        result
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
                stats: SymbolicStats::default(),
            };
        }
        self.unobserved_sender = input.senders.is_empty().then_some(input.sender);

        // Like a stateless proof, drain the deferred branches when nested hard arithmetic was the
        // only remaining limitation of a deterministic sequence search.
        let mut completed_paths = 0;
        let mut explored_depth = 0;
        let mut result =
            self.run_invariant_inner(&input, &mut completed_paths, &mut explored_depth);
        for mode in [DeferredPathMode::Yield, DeferredPathMode::Drain] {
            if !self.retries_nested_deferred(matches!(
                &result,
                Ok(SymbolicInvariantRunResult::Incomplete {
                    kind: SymbolicStopReason::Timeout,
                    ..
                })
            )) {
                break;
            }
            self.deferred_incomplete = None;
            self.cut_loops.clear();
            self.nested_deferred_mode = mode;
            completed_paths = 0;
            explored_depth = 0;
            result = self.run_invariant_inner(&input, &mut completed_paths, &mut explored_depth);
        }

        match result {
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
        }
    }

    /// Returns the keys of `symbolic.dynamic_lengths` that set no length in the last run.
    pub fn unused_length_keys(&self) -> impl Iterator<Item = &str> {
        self.config
            .dynamic_lengths
            .keys()
            .map(String::as_str)
            .filter(|key| !self.cx.is_used_length_key(key))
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
                if state.depth >= depth_limit {
                    debug!(depth = state.depth, depth_limit, "symbolic depth limit reached");
                    self.drop_path_at_depth_limit()?;
                    break;
                }
                state.depth += 1;

                let op = code.opcode(&mut self.cx, state.pc)?;
                let outcome = match op {
                    Some(op) => {
                        let _step_span = trace_span!("symbolic_step", pc = state.pc, op).entered();
                        self.bounded_step(
                            &input.executor,
                            code,
                            &mut state,
                            &mut worklist,
                            *completed_paths,
                            op,
                        )?
                    }
                    None if state.mock_reverts => {
                        self.classify_revert(&input.executor, &mut state)?
                    }
                    None => StepOutcome::Halt,
                };
                if !self.completed_path_is_feasible(&mut state, outcome)? {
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
                    state.loops.leave(matches!(outcome, StepOutcome::Halt));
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
                    // Like a fuzz campaign, a fuzz test passes however it ends once
                    // `fail_on_revert` ignores its reverter.
                    StepOutcome::Halt
                    | StepOutcome::ExceptionalHalt
                    | StepOutcome::Failure
                    | StepOutcome::Revert
                        if self.fuzz_reverter_ignored(&input.executor, &state) =>
                    {
                        *completed_paths += 1;
                        normal_paths += 1;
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
                    StepOutcome::Halt if state.settle_expectations() => {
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
                        pending_skips.clear();
                        break;
                    }
                    StepOutcome::Halt | StepOutcome::ExceptionalHalt | StepOutcome::Failure => {
                        if !state.satisfies_branch_target() {
                            *completed_paths += 1;
                            break;
                        }
                        debug!(
                            constraint_count = state.constraints.len(),
                            "materializing counterexample from solver model"
                        );
                        let (SymbolicConcreteInput { args, calldata }, model) =
                            match self.materialize_root_input(input.function, &state, true) {
                                Ok(materialized) => materialized,
                                // Other paths may still fail with a model that validates.
                                Err(SymbolicError::InvalidKeccakModel) => {
                                    self.defer_over_hard_arithmetic(
                                        DeferredIncomplete::InvalidKeccakModel,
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
            Err(SymbolicError::InvalidKeccakModel) => Ok(None),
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
    /// that replay does not set. Without a fork such storage is usually zero on replay.
    fn model_needs_unwritten_storage(&self, state: &PathState, model: &SymbolicModel) -> bool {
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
        let args = calldata.model_to_args(&mut self.cx, &model)?;
        let calldata_bytes = Bytes::from(function.abi_encode_input(&args)?);
        Ok((SymbolicConcreteInput { args, calldata: calldata_bytes }, model))
    }

    pub(super) fn run_invariant_inner(
        &mut self,
        input: &SymbolicInvariantRunInput<'_>,
        completed_paths: &mut usize,
        explored_depth: &mut usize,
    ) -> Result<SymbolicInvariantRunResult, SymbolicError> {
        if input.targets.is_empty() {
            return Err(SymbolicError::Unsupported("symbolic invariant has no targets"));
        }

        let mut senders =
            if input.senders.is_empty() { vec![input.sender] } else { input.senders.clone() };
        senders.retain(|sender| !input.excluded_senders.contains(sender));
        if senders.is_empty() {
            return Err(SymbolicError::Unsupported("symbolic invariant senders are excluded"));
        }
        let after_invariant_for =
            |steps_len: usize| input.after_invariant.filter(|_| steps_len == input.depth);
        let mut initial_state = PathState::empty(
            &mut self.cx,
            input.invariant_address,
            input.sender,
            input.ffi_enabled,
        );
        initial_state.apply_executor_env(&mut self.cx, &input.executor)?;
        initial_state.world.set_storage_layout(self.config.storage_layout);
        self.folded_slots = FoldedSlots::register(&mut self.cx, &input.executor, self.deadline);
        let initial = SequencePath { state: initial_state, steps: Vec::new() };

        // Like Forge, check the state right after `setUp` before any sequence call.
        let checks = self.execute_invariant_check(
            &input.executor,
            &initial.state,
            input.invariant_address,
            input.invariant,
            after_invariant_for(0),
            completed_paths,
        )?;
        // Whether a check that a pass relies on completed on no path.
        let mut unchecked = checks.is_empty();
        for outcome in checks {
            if outcome.failed {
                return self.invariant_counterexample(
                    SymbolicInvariantCounterexampleKind::Predicate,
                    &initial.steps,
                    &outcome.state,
                    *completed_paths,
                );
            }
        }

        // When every state is checked alike, a sequence with a reverted call that changed nothing
        // finds only what the sequence without it finds.
        let same_checks = input.check_interval == 1 && input.after_invariant.is_none();
        let mut completed_call = false;
        let mut reaches_new_target = false;
        let mut frontier = vec![initial];
        for depth in 0..input.depth {
            self.check_timeout()?;
            // A run can also end here. Longer runs do not make its final checks, so the paths of
            // these checks do not continue the sequences.
            if depth >= input.min_depth {
                let checked =
                    symbolic_invariant_should_check(depth, input.depth, input.check_interval);
                let (check, after_invariant) = if checked {
                    (input.after_invariant, None)
                } else {
                    (Some(input.invariant), input.after_invariant)
                };
                if let Some(check) = check {
                    for sequence in &frontier {
                        let checks = self.execute_invariant_check(
                            &input.executor,
                            &sequence.state,
                            input.invariant_address,
                            check,
                            after_invariant,
                            completed_paths,
                        )?;
                        unchecked |= checks.is_empty();
                        for outcome in checks {
                            if outcome.failed {
                                return self.invariant_counterexample(
                                    SymbolicInvariantCounterexampleKind::Predicate,
                                    &sequence.steps,
                                    &outcome.state,
                                    *completed_paths,
                                );
                            }
                        }
                    }
                }
            }
            // Sequences too short for a run have not made the checks of its end.
            if (same_checks || depth >= input.min_depth)
                && !unchecked
                && !reaches_new_target
                && self.deferred_incomplete().is_none()
            {
                *explored_depth = depth;
            }
            let mut next_frontier = Vec::new();
            for sequence in frontier {
                self.check_timeout()?;
                let previous_len = next_frontier.len();
                for (target_idx, target) in input.targets.iter().enumerate() {
                    for (sender_idx, sender) in senders.iter().copied().enumerate() {
                        self.check_timeout()?;
                        let prefix = format!("sequence_{depth}_{target_idx}_{sender_idx}");
                        let calldatas = SymbolicCalldata::variants_with_prefix(
                            &target.function,
                            &self.config,
                            &mut self.cx,
                            &prefix,
                        )?;
                        for calldata in calldatas {
                            let step = SequenceStepTemplate {
                                sender,
                                address: target.address,
                                contract_name: target.contract_name.clone(),
                                function: target.function.clone(),
                                calldata,
                            };
                            let calldata = step.calldata.call_data(&mut self.cx);
                            let constraints = step.calldata.constraints().to_vec();
                            let mut call = self.prepare_sequence_call(
                                &input.executor,
                                sequence.state.clone(),
                                target.address,
                                sender,
                                calldata,
                                constraints,
                            )?;

                            while let Some(outcome) = self.execute_sequence_call_next(
                                &input.executor,
                                &mut call,
                                completed_paths,
                            )? {
                                let mut steps = sequence.steps.clone();
                                steps.push(step.clone());
                                if let Some(targets) = &input.dynamic_targets
                                    && !reaches_new_target
                                    && !matches!(outcome.status, CallStatus::Failure)
                                {
                                    reaches_new_target = self.reaches_new_target(
                                        &input.executor,
                                        &outcome.state,
                                        input.invariant_address,
                                        targets,
                                    )?;
                                }

                                let failed = outcome.failed();
                                let post_state = match outcome.status {
                                    CallStatus::Failure => {
                                        return self.invariant_counterexample(
                                            SymbolicInvariantCounterexampleKind::Handler,
                                            &steps,
                                            &outcome.state,
                                            *completed_paths,
                                        );
                                    }
                                    CallStatus::Revert | CallStatus::ExceptionalHalt => {
                                        if input.fail_on_revert && failed {
                                            return self.invariant_counterexample(
                                                SymbolicInvariantCounterexampleKind::Predicate,
                                                &steps,
                                                &outcome.state,
                                                *completed_paths,
                                            );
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
                                        if same_checks
                                            && !reverted_state
                                                .reverted_call_changed_state(&sequence.state)
                                        {
                                            completed_call = true;
                                            continue;
                                        }
                                        reverted_state
                                    }
                                    CallStatus::Success => outcome.state,
                                };
                                // With `check_interval = 1`, Forge checks no invariant after a
                                // failed call. An expectation that the call left unmet would fail
                                // the check.
                                let after_invariant = after_invariant_for(steps.len());
                                let skip_check = failed
                                    && input.check_interval == 1
                                    && after_invariant.is_none()
                                    && !post_state.clone().settle_expectations();
                                if !skip_check
                                    && symbolic_invariant_should_check(
                                        steps.len(),
                                        input.depth,
                                        input.check_interval,
                                    )
                                {
                                    let checks = self.execute_invariant_check(
                                        &input.executor,
                                        &post_state,
                                        input.invariant_address,
                                        input.invariant,
                                        after_invariant,
                                        completed_paths,
                                    )?;
                                    unchecked |= checks.is_empty();
                                    for mut invariant_outcome in checks {
                                        if invariant_outcome.failed {
                                            return self.invariant_counterexample(
                                                SymbolicInvariantCounterexampleKind::Predicate,
                                                &steps,
                                                &invariant_outcome.state,
                                                *completed_paths,
                                            );
                                        }
                                        let mut state = post_state.clone();
                                        state.take_noncommitting_check_state(
                                            &mut invariant_outcome.state,
                                        );
                                        next_frontier
                                            .push(SequencePath { state, steps: steps.clone() });
                                    }
                                } else {
                                    next_frontier.push(SequencePath { state: post_state, steps });
                                }
                            }
                        }
                    }
                }
                // No handler call continues this sequence. The first call has to complete, as only
                // the state after `setUp` was checked. A sequence that is too short to be a run
                // never got `afterInvariant`, nor the final check unless the interval has one here.
                if next_frontier.len() == previous_len {
                    unchecked |= (depth == 0 && !completed_call)
                        || (depth < input.min_depth
                            && (input.after_invariant.is_some()
                                || !symbolic_invariant_should_check(
                                    depth,
                                    input.depth,
                                    input.check_interval,
                                )));
                }
            }

            if next_frontier.is_empty() {
                break;
            }
            frontier = next_frontier;
        }

        if let Some((kind, reason)) = self.deferred_incomplete() {
            return Ok(SymbolicInvariantRunResult::Incomplete {
                kind,
                reason,
                stats: self.stats_with_paths(*completed_paths),
            });
        }
        if reaches_new_target {
            return Ok(SymbolicInvariantRunResult::Incomplete {
                kind: SymbolicStopReason::Stuck,
                reason: "symbolic invariant execution does not model targets discovered during \
                         the run"
                    .to_string(),
                stats: self.stats_with_paths(*completed_paths),
            });
        }
        if unchecked {
            return Ok(SymbolicInvariantRunResult::Incomplete {
                kind: SymbolicStopReason::Stuck,
                reason: "no successful symbolic paths".to_string(),
                stats: self.stats_with_paths(*completed_paths),
            });
        }

        Ok(SymbolicInvariantRunResult::Safe(self.stats_with_paths(*completed_paths)))
    }

    /// Returns whether `state` reached a contract that Forge would add to the targets of an
    /// invariant without `targetContract`: one with project code that the artifact filters target
    /// and `setUp` did not deploy. Code with symbolic bytes counts as such a contract.
    fn reaches_new_target(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &PathState,
        invariant_address: Address,
        targets: &DynamicTargetCtx<'_>,
    ) -> Result<bool, SymbolicError> {
        let mut world = state.world.clone();
        for address in state.world.reached_accounts() {
            if address == invariant_address
                || targets.setup_contracts.contains_key(&address)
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
