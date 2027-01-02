use super::*;

/// Maximum number of Phase 2 refinement rounds when a handler mutates a preserved setup field.
const MAX_INDUCTIVE_PRESERVED_REFINEMENT_ROUNDS: usize = 8;

/// One preserved byte-range field in an inductive pre-state account's concrete `setUp()` storage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PreservedSetupField {
    slot: U256,
    mask: U256,
    concrete_masked: U256,
}

type PreservedFieldsByAccount = HashMap<Address, Vec<PreservedSetupField>>;

struct MaterializedSequence {
    steps: Vec<SymbolicInvariantStep>,
    storage: Vec<SymbolicStorageAssignment>,
    inductive_prestate: Option<Box<SymbolicInductivePrestate>>,
}

fn record_candidate_limitation(
    limitation: &mut Option<SymbolicInvariantSearchLimitation>,
    error: SymbolicError,
) -> bool {
    let search_exhausted = matches!(
        error,
        SymbolicError::Timeout(_) | SymbolicError::Solver(_) | SymbolicError::SolverQueryLimit(_)
    );
    if search_exhausted {
        *limitation = Some(error.into());
    } else {
        limitation.get_or_insert_with(|| error.into());
    }
    search_exhausted
}

impl SymbolicExecutor {
    /// Checks `invariant`, and then `after_invariant`, on `state`, which the sequence `steps`
    /// reached.
    #[expect(clippy::too_many_arguments)]
    pub(super) fn execute_invariant_check(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &PathState,
        steps: &[SequenceStepTemplate],
        invariant_address: Address,
        invariant: &Function,
        after_invariant: Option<&Function>,
        inductive_step: bool,
        completed_paths: &mut usize,
    ) -> Result<InvariantCheckOutcome, SymbolicError> {
        let kind = SymbolicInvariantCounterexampleKind::Predicate;
        let mut call = self.prepare_invariant_call(
            executor,
            state.clone(),
            invariant_address,
            invariant,
            false,
        )?;

        let cut_loops = self.cut_loops.len();
        let mut checks = Vec::new();
        let mut refuted = false;
        while let Some(mut outcome) =
            self.execute_sequence_call_next(executor, &mut call, completed_paths)?
        {
            if !outcome.failed() {
                checks.push(outcome.state);
            } else if !self.base_reads_agree(executor, &mut outcome.state)? {
                refuted = true;
            } else if let Some(counterexample) = self.invariant_counterexample(
                kind,
                steps,
                &outcome.state,
                inductive_step,
                *completed_paths,
            )? {
                return Ok(InvariantCheckOutcome::Failed(counterexample));
            }
        }
        let Some(after_invariant) = after_invariant.filter(|_| !checks.is_empty()) else {
            return Ok(InvariantCheckOutcome::Completed { checks, refuted });
        };

        let mut after_checks = Vec::new();
        for after_state in self.states_after_check(executor, state, checks, cut_loops) {
            let mut after_call = self.prepare_invariant_call(
                executor,
                after_state,
                invariant_address,
                after_invariant,
                false,
            )?;
            while let Some(mut outcome) =
                self.execute_sequence_call_next(executor, &mut after_call, completed_paths)?
            {
                if !outcome.failed() {
                    after_checks.push(outcome.state);
                } else if !self.base_reads_agree(executor, &mut outcome.state)? {
                    refuted = true;
                } else if let Some(counterexample) = self.invariant_counterexample(
                    kind,
                    steps,
                    &outcome.state,
                    inductive_step,
                    *completed_paths,
                )? {
                    return Ok(InvariantCheckOutcome::Failed(counterexample));
                }
            }
        }
        Ok(InvariantCheckOutcome::Completed { checks: after_checks, refuted })
    }

    /// Returns the states from which a run goes on after a check of `state` whose paths passed in
    /// the states `checks`. The check started when `cut_loops` loops had been cut.
    ///
    /// Concrete invariant checks do not commit what they change, so the run goes on from `state`
    /// itself. If a path of the check recorded something that the replay needs, it goes on from
    /// each of these paths instead. They miss the part of `state` in which `symbolic.loop` dropped
    /// a path of the check, so the run then goes on from `state` as well.
    pub(super) fn states_after_check(
        &self,
        executor: &ExecutorView<'_>,
        state: &PathState,
        mut checks: Vec<PathState>,
        cut_loops: usize,
    ) -> Vec<PathState> {
        if !checks.iter().any(|check| check.check_binds_later_steps(state, executor)) {
            return vec![state.clone()];
        }
        let rest = (self.cut_loops.len() > cut_loops).then(|| {
            let mut rest = state.clone();
            // The replay of a sequence whose checks use these values is not supported.
            for check in &checks {
                if check.svm_returns.len() > rest.svm_returns.len() {
                    rest.svm_returns.clone_from(&check.svm_returns);
                }
            }
            rest
        });
        let bound = checks.iter_mut().map(|check| {
            let mut next = state.clone();
            next.take_noncommitting_check_state(check);
            next
        });
        bound.chain(rest).collect()
    }

    /// Executes `invariant` in pre-state assumption mode on `state`, returning one clone of
    /// `state` per feasible succeeding path with the predicate's path constraints and storage
    /// replay metadata merged in.
    ///
    /// Failing and reverting paths are discarded because they violate the inductive hypothesis.
    pub(super) fn execute_invariant_assume(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &PathState,
        invariant_address: Address,
        invariant: &Function,
        completed_paths: &mut usize,
    ) -> Result<Vec<PathState>, SymbolicError> {
        let mut call = self.prepare_invariant_call(
            executor,
            state.clone(),
            invariant_address,
            invariant,
            true,
        )?;
        let mut assumed = Vec::new();
        while let Some(mut outcome) =
            self.execute_sequence_call_next(executor, &mut call, completed_paths)?
        {
            if !outcome.failed() {
                let mut assumed_state = state.clone();
                assumed_state.take_noncommitting_check_state(&mut outcome.state);
                assumed.push(assumed_state);
            }
        }
        Ok(assumed)
    }

    /// Runs the 2-phase `k`-induction proof engine for a stateful invariant.
    ///
    /// - **Phase 1 (Base Case):** verifies `invariant` holds on concrete `setUp()` state and every
    ///   bounded sequence of length `1..k - 1`, and checks `afterInvariant` (if present) as a
    ///   terminal check at any base-case length `>= input.min_depth`.
    /// - **Phase 2 (Inductive Step):** constructs an arbitrary symbolic pre-state over all
    ///   discovered targets and setup-deployed contracts, assumes `invariant` holds in the
    ///   pre-state (requiring at least one feasible pre-state), runs `k` symbolic transition steps
    ///   (assuming `invariant` at intermediate steps `1..k - 1`), and checks `invariant` (and
    ///   `afterInvariant` if present) after step `k`.
    pub(super) fn run_invariant_inductive(
        &mut self,
        input: &SymbolicInvariantRunInput<'_>,
        senders: &[Address],
        completed_paths: &mut usize,
    ) -> Result<SymbolicInvariantRunResult, SymbolicError> {
        if input.inductive_k == 0 {
            return Err(SymbolicError::Unsupported("symbolic.inductive_k must be at least 1"));
        }
        self.loop_invariant.set_reverts_observable(true);

        let path_limit = self.config.path_width() as usize;
        self.folded_slots = FoldedSlots::register(&mut self.cx, &input.executor, self.deadline);

        // Phase 1: Base case from concrete `setUp()` covering depths `0..k - 1`.
        let mut base_state = PathState::empty(
            &mut self.cx,
            input.invariant_address,
            input.sender,
            input.ffi_enabled,
        );
        base_state.apply_executor_env(&mut self.cx, &input.executor)?;
        base_state.world.set_storage_layout(self.config.storage_layout);
        base_state.world.set_unbounded(self.config.unbounded);

        let set_up_after_invariant = input.after_invariant.filter(|_| input.min_depth == 0);
        if let InvariantCheckOutcome::Failed(counterexample) = self.execute_invariant_check(
            &input.executor,
            &base_state,
            &[],
            input.invariant_address,
            input.invariant,
            set_up_after_invariant,
            false,
            completed_paths,
        )? {
            return Ok(counterexample);
        }

        let mut reaches_new_target = false;
        let mut base_frontier = vec![SequencePath { state: base_state, steps: Vec::new() }];
        for depth in 0..input.inductive_k.saturating_sub(1) {
            self.check_timeout()?;
            let mut next_frontier = Vec::new();
            for sequence in base_frontier {
                self.check_timeout()?;
                for (target_idx, target) in input.targets.iter().enumerate() {
                    for (sender_idx, sender) in senders.iter().copied().enumerate() {
                        self.check_timeout()?;
                        let prefix = format!("base_{depth}_{target_idx}_{sender_idx}");
                        let calldatas = SymbolicCalldata::variants_with_prefix(
                            &target.function,
                            &self.config,
                            &mut self.cx,
                            &prefix,
                        )?;
                        for calldata in calldatas {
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
                            let call_data = step.calldata.call_data(&mut self.cx);
                            let constraints = step.calldata.constraints().to_vec();
                            let mut call_state = sequence.state.clone();
                            call_state
                                .unbounded_input_lengths
                                .extend(step.calldata.unbounded_input_lengths());
                            let mut call = self.prepare_sequence_call(
                                &input.executor,
                                call_state,
                                target.address,
                                sender,
                                call_data,
                                constraints,
                            )?;

                            while let Some(mut outcome) = self.execute_sequence_call_next(
                                &input.executor,
                                &mut call,
                                completed_paths,
                            )? {
                                let mut steps = sequence.steps.clone();
                                steps.push(step.clone());
                                if !reaches_new_target
                                    && !matches!(outcome.status, CallStatus::Failure)
                                {
                                    let touched =
                                        outcome.state.touched_accounts(&input.executor, sender);
                                    reaches_new_target = self.may_add_target_for_inductive(
                                        input,
                                        &outcome.state,
                                        &touched,
                                    )?;
                                }

                                let failed = outcome.failed();
                                if (matches!(outcome.status, CallStatus::Failure)
                                    || (input.fail_on_revert && failed))
                                    && !self
                                        .base_reads_agree(&input.executor, &mut outcome.state)?
                                {
                                    continue;
                                }
                                let post_state = match outcome.status {
                                    CallStatus::Failure => {
                                        if let Some(counterexample) = self
                                            .invariant_counterexample(
                                                SymbolicInvariantCounterexampleKind::Handler,
                                                &steps,
                                                &outcome.state,
                                                false,
                                                *completed_paths,
                                            )?
                                        {
                                            return Ok(counterexample);
                                        }
                                        continue;
                                    }
                                    CallStatus::Revert | CallStatus::ExceptionalHalt => {
                                        if input.fail_on_revert && failed {
                                            if let Some(counterexample) = self
                                                .invariant_counterexample(
                                                    SymbolicInvariantCounterexampleKind::Predicate,
                                                    &steps,
                                                    &outcome.state,
                                                    false,
                                                    *completed_paths,
                                                )?
                                            {
                                                return Ok(counterexample);
                                            }
                                            continue;
                                        }
                                        self.apply_reverted_top_level_effects(
                                            &sequence.state,
                                            outcome.state,
                                        )
                                    }
                                    CallStatus::Success => outcome.state,
                                };

                                let cut_loops = self.cut_loops.len();
                                let checks = match self.execute_invariant_check(
                                    &input.executor,
                                    &post_state,
                                    &steps,
                                    input.invariant_address,
                                    input.invariant,
                                    None,
                                    false,
                                    completed_paths,
                                )? {
                                    InvariantCheckOutcome::Failed(counterexample) => {
                                        return Ok(counterexample);
                                    }
                                    InvariantCheckOutcome::Completed { checks, .. } => checks,
                                };
                                for state in self.states_after_check(
                                    &input.executor,
                                    &post_state,
                                    checks,
                                    cut_loops,
                                ) {
                                    // If a concrete campaign can end at this depth, also verify
                                    // `afterInvariant` as a terminal check without carrying its
                                    // paths into longer sequences.
                                    if steps.len() >= input.min_depth
                                        && let Some(after_invariant) = input.after_invariant
                                    {
                                        let mut after_call = self.prepare_invariant_call(
                                            &input.executor,
                                            state.clone(),
                                            input.invariant_address,
                                            after_invariant,
                                            false,
                                        )?;
                                        while let Some(mut after_outcome) = self
                                            .execute_sequence_call_next(
                                                &input.executor,
                                                &mut after_call,
                                                completed_paths,
                                            )?
                                        {
                                            if after_outcome.failed()
                                                && self.base_reads_agree(
                                                    &input.executor,
                                                    &mut after_outcome.state,
                                                )?
                                                && let Some(counterexample) = self
                                                    .invariant_counterexample(
                                                    SymbolicInvariantCounterexampleKind::Predicate,
                                                    &steps,
                                                    &after_outcome.state,
                                                    false,
                                                    *completed_paths,
                                                )?
                                            {
                                                return Ok(counterexample);
                                            }
                                        }
                                    }
                                    next_frontier
                                        .push(SequencePath { state, steps: steps.clone() });
                                }

                                if *completed_paths >= path_limit {
                                    let err = SymbolicError::PathLimit(path_limit);
                                    return Ok(SymbolicInvariantRunResult::Incomplete {
                                        kind: err.stop_reason(),
                                        reason: err.to_string(),
                                        stats: self.stats_with_paths(*completed_paths),
                                    });
                                }
                            }
                        }
                    }
                }
            }
            if next_frontier.is_empty() {
                break;
            }
            base_frontier = next_frontier;
        }

        if let Some(counterexample) = self.unwritten_storage_sequence.take() {
            return Ok(counterexample);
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

        // Phase 2: Inductive step (`k` transitions from an arbitrary invariant-satisfying state).
        if input.executor.active_fork_id.is_some() {
            return Err(SymbolicError::Unsupported(
                "inductive invariant proving on forked state is not supported",
            ));
        }

        let (accounts, mut preserved_fields) = discover_inductive_accounts_and_preserved_fields(
            &input.executor,
            input.invariant_address,
            &input.targets,
        )?;

        let phase1_cut_loops_len = self.cut_loops.len();
        let phase1_dropped_paths = self.dropped_paths;
        let phase1_completed_paths = *completed_paths;

        let max_refinement_rounds = (preserved_fields.values().map(Vec::len).sum::<usize>() + 1)
            .max(MAX_INDUCTIVE_PRESERVED_REFINEMENT_ROUNDS);
        for _refinement_round in 0..max_refinement_rounds {
            self.check_timeout()?;
            self.deferred_incomplete = None;
            self.cut_loops.truncate(phase1_cut_loops_len);
            self.dropped_paths = phase1_dropped_paths;
            *completed_paths = phase1_completed_paths;
            reaches_new_target = false;

            let mut pre_state = PathState::empty(
                &mut self.cx,
                input.invariant_address,
                input.sender,
                input.ffi_enabled,
            );
            pre_state.apply_executor_env(&mut self.cx, &input.executor)?;
            pre_state.world.set_storage_layout(self.config.storage_layout);
            pre_state.world.set_unbounded(self.config.unbounded);
            configure_inductive_prestate(
                &mut self.cx,
                &mut pre_state,
                &accounts,
                &preserved_fields,
            );

            let assumed_prestates = self.execute_invariant_assume(
                &input.executor,
                &pre_state,
                input.invariant_address,
                input.invariant,
                completed_paths,
            )?;
            if assumed_prestates.is_empty() {
                let (kind, reason) = self.deferred_incomplete().unwrap_or_else(|| {
                    (
                        SymbolicStopReason::Stuck,
                        "inductive pre-state invariant assumption is unsatisfiable (vacuous)"
                            .to_string(),
                    )
                });
                return Ok(SymbolicInvariantRunResult::Incomplete {
                    kind,
                    reason,
                    stats: self.stats_with_paths(*completed_paths),
                });
            }

            let mut inductive_frontier = assumed_prestates
                .into_iter()
                .map(|state| SequencePath { state, steps: Vec::new() })
                .collect::<Vec<_>>();
            let mut invalidated = HashSet::<(Address, U256, U256)>::default();

            'steps: for step_idx in 0..input.inductive_k {
                self.check_timeout()?;
                let is_final_step = step_idx + 1 == input.inductive_k;
                let mut next_frontier = Vec::new();
                for sequence in inductive_frontier {
                    self.check_timeout()?;
                    for (target_idx, target) in input.targets.iter().enumerate() {
                        for (sender_idx, sender) in senders.iter().copied().enumerate() {
                            self.check_timeout()?;
                            let prefix = format!("inductive_{step_idx}_{target_idx}_{sender_idx}");
                            let calldatas = SymbolicCalldata::variants_with_prefix(
                                &target.function,
                                &self.config,
                                &mut self.cx,
                                &prefix,
                            )?;
                            for calldata in calldatas {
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
                                let call_data = step.calldata.call_data(&mut self.cx);
                                let constraints = step.calldata.constraints().to_vec();
                                let mut call_state = sequence.state.clone();
                                call_state
                                    .unbounded_input_lengths
                                    .extend(step.calldata.unbounded_input_lengths());
                                let mut call = self.prepare_sequence_call(
                                    &input.executor,
                                    call_state,
                                    target.address,
                                    sender,
                                    call_data,
                                    constraints,
                                )?;

                                while let Some(mut outcome) = self.execute_sequence_call_next(
                                    &input.executor,
                                    &mut call,
                                    completed_paths,
                                )? {
                                    let mut steps = sequence.steps.clone();
                                    steps.push(step.clone());
                                    if !reaches_new_target
                                        && !matches!(outcome.status, CallStatus::Failure)
                                    {
                                        let touched =
                                            outcome.state.touched_accounts(&input.executor, sender);
                                        reaches_new_target = self.may_add_target_for_inductive(
                                            input,
                                            &outcome.state,
                                            &touched,
                                        )?;
                                    }

                                    let failed = outcome.failed();
                                    // A call reverted only for an unmet expectation keeps its
                                    // writes.
                                    let status =
                                        if outcome.state.returned_unmet && !input.fail_on_revert {
                                            CallStatus::Success
                                        } else {
                                            outcome.status
                                        };
                                    match status {
                                        CallStatus::Failure => {
                                            if self.base_reads_agree(
                                                &input.executor,
                                                &mut outcome.state,
                                            )? && let Some(counterexample) = self
                                                .invariant_counterexample(
                                                    SymbolicInvariantCounterexampleKind::Handler,
                                                    &steps,
                                                    &outcome.state,
                                                    true,
                                                    *completed_paths,
                                                )?
                                            {
                                                return Ok(counterexample);
                                            }
                                        }
                                        CallStatus::Revert | CallStatus::ExceptionalHalt => {
                                            if input.fail_on_revert && failed {
                                                if self.base_reads_agree(
                                                    &input.executor,
                                                    &mut outcome.state,
                                                )? && let Some(counterexample) = self
                                                    .invariant_counterexample(
                                                    SymbolicInvariantCounterexampleKind::Predicate,
                                                    &steps,
                                                    &outcome.state,
                                                    true,
                                                    *completed_paths,
                                                )? {
                                                    return Ok(counterexample);
                                                }
                                                continue;
                                            }
                                            // Reverted calls roll back normal EVM state writes
                                            // (including `vm.deal`/`vm.setNonce`, which Forge's
                                            // `replay_persistent_writes` drops on a failed root
                                            // frame), while inspector/block effects (`vm.warp`,
                                            // `vm.roll`, mocks, pranks, snapshots) survive reverts.
                                            // Always check for unmodeled state changes, recheck
                                            // `invariant`/`afterInvariant` when any surviving state
                                            // changed (or `afterInvariant` exists), and keep
                                            // changed reverted states for `k > 1`.
                                            let reverted_state = self
                                                .apply_reverted_top_level_effects(
                                                    &sequence.state,
                                                    outcome.state,
                                                );
                                            if let Some(reason) = reverted_state
                                                .unmodeled_inductive_state_change(
                                                    &sequence.state,
                                                    &input.executor,
                                                )
                                            {
                                                self.defer_incomplete(reason);
                                            }
                                            let state_changed =
                                                reverted_state.call_changed_state(&sequence.state);
                                            if is_final_step
                                                && (state_changed
                                                    || input.after_invariant.is_some())
                                            {
                                                if let InvariantCheckOutcome::Failed(
                                                    counterexample,
                                                ) = self.execute_invariant_check(
                                                    &input.executor,
                                                    &reverted_state,
                                                    &steps,
                                                    input.invariant_address,
                                                    input.invariant,
                                                    input.after_invariant,
                                                    true,
                                                    completed_paths,
                                                )? {
                                                    return Ok(counterexample);
                                                }
                                            } else if !is_final_step && state_changed {
                                                for assumed in self.execute_invariant_assume(
                                                    &input.executor,
                                                    &reverted_state,
                                                    input.invariant_address,
                                                    input.invariant,
                                                    completed_paths,
                                                )? {
                                                    next_frontier.push(SequencePath {
                                                        state: assumed,
                                                        steps: steps.clone(),
                                                    });
                                                }
                                            }
                                        }
                                        CallStatus::Success => {
                                            let post_state = outcome.state;
                                            if let Some(reason) = post_state
                                                .unmodeled_inductive_state_change(
                                                    &sequence.state,
                                                    &input.executor,
                                                )
                                            {
                                                self.defer_incomplete(reason);
                                            }
                                            self.collect_invalidated_preserved_fields(
                                                &post_state,
                                                &preserved_fields,
                                                &mut invalidated,
                                            )?;
                                            if is_final_step {
                                                if let InvariantCheckOutcome::Failed(
                                                    counterexample,
                                                ) = self.execute_invariant_check(
                                                    &input.executor,
                                                    &post_state,
                                                    &steps,
                                                    input.invariant_address,
                                                    input.invariant,
                                                    input.after_invariant,
                                                    true,
                                                    completed_paths,
                                                )? {
                                                    return Ok(counterexample);
                                                }
                                            } else {
                                                for assumed in self.execute_invariant_assume(
                                                    &input.executor,
                                                    &post_state,
                                                    input.invariant_address,
                                                    input.invariant,
                                                    completed_paths,
                                                )? {
                                                    next_frontier.push(SequencePath {
                                                        state: assumed,
                                                        steps: steps.clone(),
                                                    });
                                                }
                                            }
                                        }
                                    }

                                    if *completed_paths >= path_limit {
                                        let err = SymbolicError::PathLimit(path_limit);
                                        return Ok(SymbolicInvariantRunResult::Incomplete {
                                            kind: err.stop_reason(),
                                            reason: err.to_string(),
                                            stats: self.stats_with_paths(*completed_paths),
                                        });
                                    }
                                    if !invalidated.is_empty() {
                                        break 'steps;
                                    }
                                }
                            }
                        }
                    }
                }

                if next_frontier.is_empty() {
                    break;
                }
                inductive_frontier = next_frontier;
            }

            if !invalidated.is_empty() {
                for (address, slot, mask) in invalidated {
                    if let Some(fields) = preserved_fields.get_mut(&address) {
                        fields.retain(|field| !(field.slot == slot && field.mask == mask));
                    }
                }
                continue;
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
                    reason: "symbolic invariant execution does not model targets discovered \
                             during the run"
                        .to_string(),
                    stats: self.stats_with_paths(*completed_paths),
                });
            }

            self.check_timeout()?;
            if let Some(counterexample) = self.unwritten_storage_sequence.take() {
                return Ok(counterexample);
            }
            return Ok(SymbolicInvariantRunResult::Safe(self.stats_with_paths(*completed_paths)));
        }

        Ok(SymbolicInvariantRunResult::Incomplete {
            kind: SymbolicStopReason::Stuck,
            reason:
                "inductive pre-state preserved setup slots did not stabilize within refinement \
                     limit"
                    .to_string(),
            stats: self.stats_with_paths(*completed_paths),
        })
    }

    fn prepare_invariant_call(
        &mut self,
        executor: &ExecutorView<'_>,
        mut state: PathState,
        invariant_address: Address,
        invariant: &Function,
        assume: bool,
    ) -> Result<SequenceCall, SymbolicError> {
        state.invariant_predicate = true;
        state.invariant_assume = assume;
        let calldata = SymbolicCalldata::selector_only(&mut self.cx, invariant)?;
        let call_data = calldata.call_data(&mut self.cx);
        let constraints = calldata.into_constraints();
        // Forge calls invariant predicates and `afterInvariant` from `CALLER`, whatever sender
        // the test configures.
        self.prepare_sequence_call(
            executor,
            state,
            invariant_address,
            CALLER,
            call_data,
            constraints,
        )
    }

    pub(super) fn search_invariant_candidates_inner(
        &mut self,
        input: &SymbolicInvariantCandidateInput<'_>,
        candidates: &mut Vec<SymbolicInvariantCandidate>,
        limitation: &mut Option<SymbolicInvariantSearchLimitation>,
    ) -> Result<(), SymbolicError> {
        if input.invariants.is_empty() {
            return Err(SymbolicError::Unsupported("symbolic invariant has no predicates"));
        }
        self.loop_invariant.set_reverts_observable(true);
        let mut completed_paths = 0;

        let mut initial_state = PathState::empty(
            &mut self.cx,
            input.invariant_address,
            input.handler_sender,
            input.ffi_enabled,
        );
        initial_state.apply_executor_env(&mut self.cx, &input.executor)?;
        initial_state.world.set_storage_layout(self.config.storage_layout);
        initial_state.world.set_unbounded(self.config.unbounded);
        self.folded_slots = FoldedSlots::register(&mut self.cx, &input.executor, self.deadline);

        let calldatas = SymbolicCalldata::variants_with_prefix(
            &input.target.function,
            &self.config,
            &mut self.cx,
            "frontier_handler",
        )?;
        'variants: for calldata in calldatas {
            self.check_timeout()?;
            let step = SequenceStepTemplate {
                sender: input.handler_sender,
                address: input.target.address,
                contract_name: input.target.contract_name.clone(),
                function: input.target.function.clone(),
                calldata,
            };
            let call_data = step.calldata.call_data(&mut self.cx);
            let constraints = step.calldata.constraints().to_vec();
            let mut handler_state = initial_state.clone();
            handler_state.unbounded_input_lengths.extend(step.calldata.unbounded_input_lengths());
            let mut handler = match self.prepare_sequence_call(
                &input.executor,
                handler_state,
                input.target.address,
                input.handler_sender,
                call_data,
                constraints,
            ) {
                Ok(call) => call,
                Err(error) => {
                    if record_candidate_limitation(limitation, error) {
                        break;
                    }
                    continue;
                }
            };
            let mut stop_after_handler = false;
            loop {
                let outcome = match self.execute_sequence_call_next(
                    &input.executor,
                    &mut handler,
                    &mut completed_paths,
                ) {
                    Ok(Some(outcome)) => outcome,
                    Ok(None) => break,
                    Err(error) => {
                        stop_after_handler = record_candidate_limitation(limitation, error);
                        break;
                    }
                };
                if !matches!(outcome.status, CallStatus::Success) {
                    continue;
                }
                let handler_state = outcome.state;
                for (invariant_idx, invariant) in input.invariants.iter().enumerate() {
                    self.check_timeout()?;
                    let mut predicate = match self.prepare_invariant_call(
                        &input.executor,
                        handler_state.clone(),
                        input.invariant_address,
                        invariant,
                        false,
                    ) {
                        Ok(call) => call,
                        Err(error) => {
                            if record_candidate_limitation(limitation, error) {
                                break 'variants;
                            }
                            continue;
                        }
                    };
                    let mut stop_after_predicate = false;
                    let mut candidate_states = Vec::new();
                    loop {
                        let mut predicate_outcome = match self.execute_sequence_call_next(
                            &input.executor,
                            &mut predicate,
                            &mut completed_paths,
                        ) {
                            Ok(Some(outcome)) => outcome,
                            Ok(None) => break,
                            Err(error) => {
                                stop_after_predicate =
                                    record_candidate_limitation(limitation, error);
                                break;
                            }
                        };
                        if predicate_outcome.failed() {
                            candidate_states.push(predicate_outcome.state);
                            continue;
                        }
                        let Some(after_invariant) = input.after_invariant else {
                            continue;
                        };

                        // Concrete invariant checks do not commit predicate state before invoking
                        // `afterInvariant`. Retain the predicate's path state while restoring the
                        // unchanged post-handler world.
                        let mut after_state = handler_state.clone();
                        after_state.take_noncommitting_check_state(&mut predicate_outcome.state);
                        let mut after = match self.prepare_invariant_call(
                            &input.executor,
                            after_state,
                            input.invariant_address,
                            after_invariant,
                            false,
                        ) {
                            Ok(call) => call,
                            Err(error) => {
                                if record_candidate_limitation(limitation, error) {
                                    stop_after_predicate = true;
                                    break;
                                }
                                continue;
                            }
                        };
                        loop {
                            match self.execute_sequence_call_next(
                                &input.executor,
                                &mut after,
                                &mut completed_paths,
                            ) {
                                Ok(Some(outcome)) if outcome.failed() => {
                                    candidate_states.push(outcome.state);
                                }
                                Ok(Some(_)) => {}
                                Ok(None) => break,
                                Err(error) => {
                                    stop_after_predicate =
                                        record_candidate_limitation(limitation, error);
                                    break;
                                }
                            }
                        }
                        if stop_after_predicate {
                            break;
                        }
                    }

                    for state in candidate_states {
                        match self.witness_model(&state, false).and_then(|model| {
                            self.materialize_sequence(
                                std::slice::from_ref(&step),
                                &state,
                                model,
                                false,
                                false,
                            )
                        }) {
                            Ok((mut materialized, _)) => {
                                let step = materialized
                                    .steps
                                    .pop()
                                    .expect("one handler template produces one step");
                                candidates.push(SymbolicInvariantCandidate {
                                    invariant_idx,
                                    step,
                                    storage: materialized.storage,
                                });
                            }
                            Err(error) => {
                                if record_candidate_limitation(limitation, error) {
                                    break 'variants;
                                }
                            }
                        }
                    }
                    if stop_after_predicate {
                        break 'variants;
                    }
                }
            }
            if stop_after_handler {
                break;
            }
        }

        Ok(())
    }

    pub(super) fn prepare_sequence_call(
        &mut self,
        executor: &ExecutorView<'_>,
        mut state: PathState,
        target: Address,
        sender: Address,
        calldata: SymCalldata,
        constraints: Vec<SymBoolExpr>,
    ) -> Result<SequenceCall, SymbolicError> {
        state.world.clear_transaction_scoped_state(&mut self.cx, executor);
        state.mapping_hook_keccak_preimages.clear();
        let code_address = self.call_code_account(executor, &mut state, target)?;
        let code = state.world.extcode(&mut self.cx, executor, code_address)?;
        state.call_depth = 0;
        state.call_depth_base = 0;
        // Like a nested call, each sequence call has the full loop bound.
        state.loops = PathLoops::default();
        state.assertion_failed = false;
        state.state_snapshot_failure = false;
        // Like Forge, a `vm.assumeNoRevert` ends with the root call.
        state.assume_no_revert_next_call = None;
        // Forge drops an origin that equals the one of the transaction that ran, so whether a
        // symbolic one still replaces the origin of this call stays open.
        if state.pranks.origin_override.as_ref().is_some_and(|origin| origin.as_const().is_none()) {
            return Err(SymbolicError::Unsupported("symbolic tx.origin left by an earlier call"));
        }
        state.origin_word = SymExpr::constant(&mut self.cx, address_word(sender));
        let callvalue = SymExpr::zero(&mut self.cx);
        state.frame =
            CallFrame::new(&mut self.cx, target, target, sender, callvalue, false, calldata);
        state.frame.code_address = code_address;
        state.constraints.extend(constraints);
        Ok(SequenceCall {
            code,
            worklist: self.apply_root_call_hooks(executor, state)?.into(),
            deferred_worklist: VecDeque::new(),
        })
    }

    pub(super) fn execute_sequence_call_next(
        &mut self,
        executor: &ExecutorView<'_>,
        call: &mut SequenceCall,
        completed_paths: &mut usize,
    ) -> Result<Option<CallOutcome>, SymbolicError> {
        if call.worklist.is_empty() && call.deferred_worklist.is_empty() {
            return Ok(None);
        }
        let mut outcomes = self.execute_call_path_batch(
            executor,
            &call.code,
            &mut call.worklist,
            &mut call.deferred_worklist,
            CallPathBudget::Sequence(completed_paths),
        )?;
        debug_assert!(outcomes.len() <= 1);
        Ok(outcomes.pop())
    }

    /// Builds the post-revert state of a top-level handler call, keeping inspector/block effects
    /// (`vm.warp`, `vm.roll`, mocks, pranks, snapshots) that survive a reverted root call in Forge.
    /// Matches Forge's `replay_persistent_writes`, which drops transaction-scoped persistent
    /// balance/nonce writes (`vm.deal`, `vm.setNonce`) when the root frame itself reverts.
    fn apply_reverted_top_level_effects(
        &mut self,
        pre: &PathState,
        reverted: PathState,
    ) -> PathState {
        let mut state = pre.clone();
        state.take_reverted_top_level_effects(reverted);
        state
    }

    /// Records any preserved setup field that a `SSTORE` or loop-invariant storage havoc in
    /// `state` modifies (or may alias), so Phase 2 can drop that field from the concrete preserved
    /// mask and re-verify with it symbolic.
    fn collect_invalidated_preserved_fields(
        &mut self,
        state: &PathState,
        preserved_fields: &PreservedFieldsByAccount,
        invalidated: &mut HashSet<(Address, U256, U256)>,
    ) -> Result<(), SymbolicError> {
        // An annotated loop with a symbolic-key `SSTORE` havocs the entire account storage overlay
        // and clears its write log, so treat every preserved field of that account as invalidated.
        for address in state.world.havoced_storage_accounts() {
            if let Some(fields) = preserved_fields.get(&address) {
                for &field in fields {
                    invalidated.insert((address, field.slot, field.mask));
                }
            }
        }
        let writes = state.world.storage_writes().to_vec();
        for write in writes {
            let address = write.address();
            let Some(fields) = preserved_fields.get(&address) else { continue };
            for &field in fields {
                if invalidated.contains(&(address, field.slot, field.mask)) {
                    continue;
                }
                let key = write.key().clone();
                let key_match = match key.as_const() {
                    Some(slot) if slot != field.slot => continue,
                    Some(_) => None,
                    None => {
                        let eq = SymBoolExpr::eq_word_const(&mut self.cx, &key, field.slot);
                        if eq.as_const() == Some(false) {
                            continue;
                        }
                        Some(eq)
                    }
                };
                let mask_expr = SymExpr::constant(&mut self.cx, field.mask);
                let masked_val =
                    SymExpr::binop(&mut self.cx, SymBinOp::And, write.value().clone(), mask_expr);
                let changed =
                    SymBoolExpr::eq_word_const(&mut self.cx, &masked_val, field.concrete_masked)
                        .not(&mut self.cx);
                if changed.as_const() == Some(false) {
                    continue;
                }
                let mut check_constraints = state.constraints.clone();
                if let Some(guard) = write.guard() {
                    check_constraints.push(guard.clone());
                }
                if let Some(eq) = key_match {
                    check_constraints.push(eq);
                }
                check_constraints.push(changed);
                let may_change = match self.is_sat_with_state(state, &check_constraints) {
                    Ok(sat) => sat,
                    Err(SymbolicError::SolverUnknown) => true,
                    Err(err) => return Err(err),
                };
                if may_change {
                    invalidated.insert((address, field.slot, field.mask));
                }
            }
        }
        Ok(())
    }

    /// Returns the invariant counterexample of the sequence `steps` that ends in `state`.
    ///
    /// Returns `None` if the model of `state` breaks a constraint with real hashes, which leaves
    /// the run incomplete, or if it needs unwritten storage, which the replay reads as zero. The
    /// run then looks for another one, and reports the first that needs unwritten storage only if
    /// it finds none.
    pub(super) fn invariant_counterexample(
        &mut self,
        kind: SymbolicInvariantCounterexampleKind,
        steps: &[SequenceStepTemplate],
        state: &PathState,
        inductive_step: bool,
        completed_paths: usize,
    ) -> Result<Option<SymbolicInvariantRunResult>, SymbolicError> {
        let model = match self.witness_model(state, true) {
            Ok(model) => model,
            // Other sequences may still fail with a model that validates.
            Err(SymbolicError::InvalidKeccakModel) => {
                self.defer_over_hard_arithmetic(DeferredIncomplete::InvalidKeccakModel);
                return Ok(None);
            }
            Err(err) => return Err(err),
        };
        let (MaterializedSequence { steps: sequence, storage, inductive_prestate }, model) =
            match self.materialize_sequence(steps, state, model, true, inductive_step) {
                Ok(materialized) => materialized,
                // Other sequences may still fail with a model that fits within the replay byte
                // budget and valid UTF-8 constraints.
                Err(SymbolicError::ReplayLengthLimit(reason)) => {
                    self.defer_incomplete(reason);
                    return Ok(None);
                }
                Err(SymbolicError::InvalidUtf8StringModel) => {
                    self.defer_incomplete("symbolic string counterexample is not valid UTF-8");
                    return Ok(None);
                }
                Err(err) => return Err(err),
            };
        let needs_unwritten_storage =
            !inductive_step && self.model_needs_unwritten_storage(state, &model);
        let counterexample = SymbolicInvariantRunResult::Counterexample {
            kind,
            sequence,
            storage,
            inductive_prestate,
            inductive_step,
            from_loop_invariant: state.from_loop_invariant_havoc,
            needs_unwritten_storage: needs_unwritten_storage
                && !self.folded_slots.may_miss_alias(&self.cx),
            stats: self.stats_with_paths(completed_paths),
        };
        if needs_unwritten_storage {
            self.unwritten_storage_sequence.get_or_insert(counterexample);
            return Ok(None);
        }
        Ok(Some(counterexample))
    }

    fn materialize_sequence(
        &mut self,
        steps: &[SequenceStepTemplate],
        state: &PathState,
        model: SymbolicModel,
        counterexample: bool,
        inductive_step: bool,
    ) -> Result<(MaterializedSequence, SymbolicModel), SymbolicError> {
        // Invariant replay does not answer `svm.*` calls, so it cannot reproduce such a sequence.
        if !state.svm_returns.is_empty() {
            return Err(SymbolicError::Unsupported("symbolic invariant replay of svm values"));
        }
        let step_calldatas = steps.iter().map(|step| &step.calldata).collect::<Vec<_>>();
        let (model, sequence) = self.materialize_with_replay_retry(
            state,
            &step_calldatas,
            model,
            counterexample,
            |this, model| {
                let model =
                    this.refine_unbounded_string_utf8_model(state, &step_calldatas, model)?;
                let sequence = steps
                    .iter()
                    .map(|step| {
                        let args = step.calldata.model_to_args(&mut this.cx, &model)?;
                        let calldata = Bytes::from(step.function.abi_encode_input(&args)?);
                        Ok(SymbolicInvariantStep {
                            sender: step.sender,
                            address: step.address,
                            contract_name: step.contract_name.clone(),
                            function_name: step.function.name.clone(),
                            signature: step.function.signature(),
                            args,
                            calldata,
                        })
                    })
                    .collect::<Result<Vec<_>, SymbolicError>>()?;
                Ok((model, sequence))
            },
        )?;
        let storage = state.world.replay_storage_assignments(&self.cx, &model, false)?;
        let inductive_prestate = if inductive_step {
            state
                .world
                .replay_inductive_prestate(&self.cx, &model, &state.constraints)?
                .map(Box::new)
        } else {
            None
        };
        Ok((MaterializedSequence { steps: sequence, storage, inductive_prestate }, model))
    }

    /// Checks whether any account touched by an inductive handler step would be added to Forge's
    /// dynamic invariant targets.
    fn may_add_target_for_inductive<'b>(
        &mut self,
        input: &SymbolicInvariantRunInput<'_>,
        state: &PathState,
        accounts: impl IntoIterator<Item = &'b Address>,
    ) -> Result<bool, SymbolicError> {
        self.may_add_target_in(
            &input.executor,
            input.invariant_address,
            input.dynamic_targets,
            &input.excluded_targets,
            state,
            accounts,
        )
    }

    /// Records that a call depends on its `msg.sender`.
    pub(super) fn observe_caller(&mut self, state: &PathState) {
        // The sender of predicates and `afterInvariant` is always `CALLER`.
        if !state.invariant_predicate {
            self.observe_sender(&state.caller_word);
        }
    }

    /// Records that a call reads the address `word`, which it may get from the sender of a handler
    /// call.
    pub(super) fn observe_sender(&mut self, word: &SymExpr) {
        // `CALLER` is the origin of predicates and `afterInvariant`, unless an earlier handler call
        // left a prank active. Forge then restores the origin of that call.
        if let Some(sender) = self.unobserved_sender
            && word
                .as_const()
                .is_some_and(|word| [sender, CALLER].map(address_word).contains(&word))
        {
            self.unobserved_sender = None;
        }
    }

    /// Records that a call depends on the storage of `account`. An earlier call of the sequence
    /// may have deleted it if the account sent that call without having code.
    pub(super) fn observe_account_storage(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        account: SymExpr,
    ) -> Result<(), SymbolicError> {
        if self.unobserved_sender.is_some()
            && state
                .extcode_size_word(&mut self.cx, executor, account)?
                .as_const()
                // One byte can be the code that a mock gave the account since.
                .is_none_or(|size| size <= U256::ONE)
        {
            self.unobserved_sender = None;
        }
        Ok(())
    }
}

/// Computes the 256-bit mask covering `num_bytes` bytes starting at LSB byte offset `byte_offset`.
fn byte_range_mask(byte_offset: usize, num_bytes: usize) -> Option<U256> {
    if num_bytes == 0 || byte_offset.checked_add(num_bytes)? > 32 {
        return None;
    }
    if byte_offset == 0 && num_bytes == 32 {
        return Some(U256::MAX);
    }
    let width_mask = (U256::ONE << (num_bytes * 8)) - U256::ONE;
    Some(width_mask << (byte_offset * 8))
}

/// Exact `StdInvariant` dynamic array storage variable names from `forge-std`.
fn is_std_invariant_array_var(label: &str) -> bool {
    matches!(
        label,
        "_excludedContracts"
            | "_excludedSenders"
            | "_excludedArtifacts"
            | "_targetedArtifacts"
            | "_targetedArtifactSelectors"
            | "_targetedContracts"
            | "_targetedSelectors"
            | "_targetedSenders"
            | "_targetedInterfaces"
    )
}

/// Discovers all non-system contract accounts (always including `invariant_address`) and computes
/// their initial candidate preserved byte-range fields strictly from compiler storage layouts.
fn discover_inductive_accounts_and_preserved_fields(
    executor: &ExecutorView<'_>,
    invariant_address: Address,
    targets: &[SymbolicInvariantTarget],
) -> Result<(Vec<Address>, PreservedFieldsByAccount), SymbolicError> {
    let mut deployed_contracts = HashSet::default();
    for &address in &executor.account_addresses {
        if is_inductive_system_account(address, executor) {
            continue;
        }
        if executor
            .backend
            .basic(address)?
            .and_then(|account| account.code)
            .is_some_and(|code| !code.is_empty())
        {
            deployed_contracts.insert(address);
        }
    }
    for target in targets {
        if !is_inductive_system_account(target.address, executor) {
            deployed_contracts.insert(target.address);
        }
    }
    if !is_inductive_system_account(invariant_address, executor) {
        deployed_contracts.insert(invariant_address);
    }

    let mut accounts = deployed_contracts.iter().copied().collect::<Vec<_>>();
    accounts.sort_unstable();

    let mut preserved_fields = HashMap::default();
    for &address in &accounts {
        let is_invariant_contract = address == invariant_address;
        let explicit_overwrite = !is_invariant_contract
            && executor
                .arbitrary_storage_targets
                .iter()
                .any(|&(target, overwrite)| target == address && overwrite);
        let fields = if explicit_overwrite {
            Vec::new()
        } else {
            preserved_setup_fields(executor, address, is_invariant_contract, &deployed_contracts)?
        };
        if !fields.is_empty() {
            preserved_fields.insert(address, fields);
        }
    }

    Ok((accounts, preserved_fields))
}

/// Configures an inductive pre-state on `state`: symbolizes storage on all discovered accounts
/// (preserving only the verified byte-range masks in `preserved_fields`), symbolizes non-system
/// ETH balances, and symbolizes mutable block environment fields.
fn configure_inductive_prestate(
    cx: &mut SymCx,
    state: &mut PathState,
    accounts: &[Address],
    preserved_fields: &PreservedFieldsByAccount,
) {
    for &address in accounts {
        let mut slot_masks = HashMap::<U256, (U256, U256)>::default();
        if let Some(fields) = preserved_fields.get(&address) {
            for field in fields {
                slot_masks
                    .entry(field.slot)
                    .and_modify(|(mask, concrete)| {
                        *mask |= field.mask;
                        *concrete |= field.concrete_masked;
                    })
                    .or_insert((field.mask, field.concrete_masked));
            }
        }
        state.world.enable_inductive_storage(address, slot_masks);
    }

    state.world.enable_inductive_balances();
    state.world.enable_inductive_nonces();

    let ts_sym = cx.intern("inductive_block_timestamp");
    let num_sym = cx.intern("inductive_block_number");
    let basefee_sym = cx.intern("inductive_block_basefee");
    let prevrandao_sym = cx.intern("inductive_block_prevrandao");
    let gaslimit_sym = cx.intern("inductive_block_gaslimit");
    let coinbase_sym = cx.intern("inductive_block_coinbase");
    let blob_basefee_sym = cx.intern("inductive_block_blob_basefee");
    let chain_id_sym = cx.intern("inductive_chain_id");
    let gas_price_sym = cx.intern("inductive_gas_price");

    let ts_expr = SymExpr::get_var(cx, ts_sym);
    let num_expr = SymExpr::get_var(cx, num_sym);
    let basefee_expr = SymExpr::get_var(cx, basefee_sym);
    let prevrandao_expr = SymExpr::get_var(cx, prevrandao_sym);
    let gaslimit_expr = SymExpr::get_var(cx, gaslimit_sym);
    let coinbase_expr = SymExpr::get_var(cx, coinbase_sym);
    let blob_basefee_expr = SymExpr::get_var(cx, blob_basefee_sym);
    let chain_id_expr = SymExpr::get_var(cx, chain_id_sym);
    let gas_price_expr = SymExpr::get_var(cx, gas_price_sym);

    state.block.timestamp = ts_expr.clone();
    state.block.number = num_expr.clone();
    state.block.basefee = basefee_expr.clone();
    state.block.difficulty = prevrandao_expr;
    state.block.gaslimit = gaslimit_expr.clone();
    state.block.coinbase_word = Some(coinbase_expr.clone());
    state.block.blob_basefee = blob_basefee_expr.clone();
    state.block.chain_id = chain_id_expr.clone();
    state.gas_price = gas_price_expr.clone();

    let u64_max = U256::from(u64::MAX);
    // `COINBASE` is a 160-bit address in EVM; `CHAINID` is `u64` and `GASPRICE` is `u128` in revm.
    state.constraints.push(SymBoolExpr::cmp_word_const(
        cx,
        SymCmpOp::Ult,
        &coinbase_expr,
        U256::ONE << 160,
    ));
    state.constraints.push(SymBoolExpr::cmp_word_const(cx, SymCmpOp::Ule, &chain_id_expr, u64_max));
    state.constraints.push(SymBoolExpr::cmp_word_const(
        cx,
        SymCmpOp::Ule,
        &gas_price_expr,
        U256::from(u128::MAX),
    ));

    // Prefer realistic 64-bit block/tx values during witness generation so concrete `revm` replay
    // avoids artificial overflow or gas-limit rejections while preserving full soundness.
    state.witness_preferences.push(SymBoolExpr::cmp_word_const(
        cx,
        SymCmpOp::Ule,
        &ts_expr,
        u64_max,
    ));
    state.witness_preferences.push(SymBoolExpr::cmp_word_const(
        cx,
        SymCmpOp::Ule,
        &num_expr,
        u64_max,
    ));
    state.witness_preferences.push(SymBoolExpr::cmp_word_const(
        cx,
        SymCmpOp::Ule,
        &basefee_expr,
        u64_max,
    ));
    state.witness_preferences.push(SymBoolExpr::cmp_word_const(
        cx,
        SymCmpOp::Ule,
        &gaslimit_expr,
        u64_max,
    ));
    state.witness_preferences.push(SymBoolExpr::cmp_word_const(
        cx,
        SymCmpOp::Uge,
        &gaslimit_expr,
        U256::from(30_000_000u64),
    ));
    state.witness_preferences.push(SymBoolExpr::cmp_word_const(
        cx,
        SymCmpOp::Ule,
        &blob_basefee_expr,
        u64_max,
    ));
    state.witness_preferences.push(SymBoolExpr::cmp_word_const(
        cx,
        SymCmpOp::Ule,
        &gas_price_expr,
        u64_max,
    ));

    state.world.set_inductive_block_symbols(InductiveBlockSymbols {
        timestamp: ts_sym,
        number: num_sym,
        basefee: basefee_sym,
        prevrandao: prevrandao_sym,
        gaslimit: gaslimit_sym,
        coinbase: coinbase_sym,
        blob_basefee: blob_basefee_sym,
        chain_id: chain_id_sym,
        gas_price: gas_price_sym,
    });
}

/// Computes candidate concrete `setUp()` byte ranges of `address` strictly from its compiler
/// storage layout: exact `IS_TEST`/`StdInvariant` harness fields (masked only to their own byte
/// offsets so packed user variables stay symbolic) and `t_contract(...)` fields holding
/// setup-deployed addresses (later invalidated automatically if any Phase 2 `SSTORE` mutates them).
fn preserved_setup_fields(
    executor: &ExecutorView<'_>,
    address: Address,
    is_invariant_contract: bool,
    deployed_contracts: &HashSet<Address>,
) -> Result<Vec<PreservedSetupField>, SymbolicError> {
    let mut preserved = Vec::new();
    let Some(known_contracts) = executor.known_contracts else {
        return Ok(preserved);
    };
    let Some(code) = executor.backend.basic(address)?.and_then(|account| account.code) else {
        return Ok(preserved);
    };
    if code.is_empty() {
        return Ok(preserved);
    }
    let Some((_, contract)) =
        known_contracts.find_by_deployed_code_exact(code.original_byte_slice())
    else {
        return Ok(preserved);
    };
    let Some(layout) = &contract.storage_layout else {
        return Ok(preserved);
    };

    let has_is_test_abi = contract.abi.functions.contains_key("IS_TEST");
    let has_std_invariant_abi = contract.abi.functions.contains_key("targetContracts");

    for entry in &layout.storage {
        let Ok(slot) = entry.slot.parse::<U256>() else { continue };
        let Ok(byte_offset) = usize::try_from(entry.offset) else { continue };
        let Some(num_bytes) = layout
            .types
            .get(&entry.storage_type)
            .and_then(|ty| ty.number_of_bytes.parse::<usize>().ok())
        else {
            continue;
        };
        let Some(mask) = byte_range_mask(byte_offset, num_bytes) else { continue };

        if is_invariant_contract {
            if entry.label == "IS_TEST"
                && entry.storage_type == "t_bool"
                && num_bytes == 1
                && has_is_test_abi
            {
                let concrete = executor.backend.storage(address, slot)?;
                if ((concrete >> (byte_offset * 8)) & U256::from(0xff)) == U256::ONE {
                    preserved.push(PreservedSetupField {
                        slot,
                        mask,
                        concrete_masked: concrete & mask,
                    });
                }
                continue;
            }
            if has_std_invariant_abi
                && is_std_invariant_array_var(&entry.label)
                && entry.storage_type.starts_with("t_array(")
                && byte_offset == 0
                && num_bytes == 32
            {
                let concrete = executor.backend.storage(address, slot)?;
                preserved.push(PreservedSetupField {
                    slot,
                    mask,
                    concrete_masked: concrete & mask,
                });
                continue;
            }
        }

        if entry.storage_type.starts_with("t_contract(") && num_bytes == 20 {
            let concrete = executor.backend.storage(address, slot)?;
            let addr_word = (concrete >> (byte_offset * 8)) & mask_bits(U256::MAX, 160);
            if !addr_word.is_zero() && deployed_contracts.contains(&word_to_address(addr_word)) {
                preserved.push(PreservedSetupField {
                    slot,
                    mask,
                    concrete_masked: concrete & mask,
                });
            }
        }
    }

    Ok(preserved)
}
