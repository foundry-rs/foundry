use super::{abi::*, runtime::*, *};
use evm2::interpreter::InstrStop;
use foundry_evm::{
    constants::{MAGIC_ASSUME, MAGIC_SKIP},
    decode::SkipReason,
    inspectors::cheatcodes::{DUMMY_CALL_OUTPUT, DUMMY_CREATE_ADDRESS},
};

mod calls;
mod cheatcodes;
mod constraints;
mod create;
mod equivalence;
mod invariant;
mod loop_merge;
mod merge;
mod opcodes;
mod run;

pub(crate) use loop_merge::LoopMerge;

/// Why a `failed()` call under `legacy_assertions` is not modeled as Forge makes it.
const LEGACY_FAILED_UNMODELED: &str =
    "legacy_assertions failed() touches state Forge does not give it";

#[derive(Debug)]
struct CallOutcome {
    status: CallStatus,
    state: PathState,
    /// Whether the call reverted or halted, which a sequence call can report as `Failure`.
    reverted: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CallStatus {
    Success,
    Revert,
    ExceptionalHalt,
    Failure,
}

enum JoinedCallOutcome {
    ExpectedRevert(PathState),
    /// A successful call; `unmet_expected_revert` is the reason the caller must see as a revert
    /// instead.
    Success {
        parent: PathState,
        child: PathState,
        unmet_expected_revert: Option<&'static str>,
    },
    Revert {
        parent: PathState,
        child: PathState,
    },
    ExceptionalHalt(PathState),
    Failure(PathState),
}

#[derive(Clone, Copy)]
enum CallPathKind {
    External,
    Sequence,
}

enum CallPathBudget<'a> {
    /// A top-level sequence step; each completed path increments the shared counter.
    Sequence(&'a mut usize),
    /// A nested external call; carries completed top-level paths plus outcomes already collected
    /// by enclosing external calls without incrementing the top-level counter.
    External(usize),
}

impl CallPathBudget<'_> {
    const fn kind(&self) -> CallPathKind {
        match self {
            Self::Sequence(_) => CallPathKind::Sequence,
            Self::External(_) => CallPathKind::External,
        }
    }

    const fn used_paths(&self, outcomes_len: usize) -> usize {
        match self {
            Self::Sequence(completed_paths) => **completed_paths,
            Self::External(used_paths) => used_paths.saturating_add(outcomes_len),
        }
    }

    const fn record_completion(
        &mut self,
        outcomes_len: usize,
        path_limit: usize,
    ) -> Result<(), SymbolicError> {
        if self.used_paths(outcomes_len) >= path_limit {
            return Err(SymbolicError::CallPathLimit);
        }
        if let Self::Sequence(completed_paths) = self {
            **completed_paths += 1;
        }
        Ok(())
    }
}

enum CallPathOpcode {
    Execute(u8),
    Halt,
    Discard,
}

pub(super) struct FeasiblePath {
    state: PathState,
    from_deferred: bool,
}

#[derive(Debug)]
struct SequencePath {
    state: PathState,
    steps: Vec<SequenceStepTemplate>,
}

#[derive(Debug)]
struct SequenceCall {
    code: SymCode,
    worklist: VecDeque<PathState>,
    deferred_worklist: VecDeque<PathState>,
}

#[derive(Clone, Debug)]
struct SequenceStepTemplate {
    sender: Address,
    address: Address,
    contract_name: Option<String>,
    function: Function,
    calldata: SymbolicCalldata,
}

#[derive(Debug)]
struct InvariantCheckOutcome {
    failed: bool,
    state: PathState,
}

impl SymbolicExecutor {
    pub(super) fn pop_next_path(&self, paths: &mut VecDeque<PathState>) -> Option<PathState> {
        match self.config.exploration_order {
            SymbolicExplorationOrder::Bfs => paths.pop_front(),
            SymbolicExplorationOrder::Dfs => paths.pop_back(),
        }
    }

    pub(super) fn pop_next_feasible_path(
        &mut self,
        paths: &mut VecDeque<PathState>,
        deferred_paths: &mut VecDeque<PathState>,
        deferred_mode: DeferredPathMode,
    ) -> Result<Option<FeasiblePath>, SymbolicError> {
        loop {
            while let Some(mut state) = self.pop_next_path(paths) {
                if state.take_deferred_feasibility_check() {
                    let replayable_storage = state.world.replay_storage_symbols();
                    match self.solver.branch_feasibility_with_replayable_storage(
                        &mut self.cx,
                        &state.constraints,
                        &replayable_storage,
                    ) {
                        Ok(BranchFeasibility::Sat) => {}
                        Ok(BranchFeasibility::Unsat) => continue,
                        Ok(BranchFeasibility::NeedsSolver) => {
                            if matches!(deferred_mode, DeferredPathMode::Skip) {
                                self.defer_hard_arithmetic();
                                continue;
                            }
                            trace!("queued hard arithmetic branch for deferred SMT solving");
                            deferred_paths.push_back(state);
                            continue;
                        }
                        Err(SymbolicError::SolverUnknown) => {
                            self.defer_solver_unknown();
                            continue;
                        }
                        Err(err) => return Err(err),
                    }
                }
                return Ok(Some(FeasiblePath { state, from_deferred: false }));
            }

            let Some(state) = self.pop_next_path(deferred_paths) else {
                return Ok(None);
            };
            if self.deadline.is_none() {
                self.deadline = self
                    .config
                    .timeout
                    .filter(|seconds| *seconds > 0)
                    .map(|seconds| Instant::now() + Duration::from_secs(seconds.into()));
                self.solver.set_deadline(self.deadline);
            }
            self.check_timeout()?;
            trace!("escalating deferred hard arithmetic branch to SMT solver");
            match self.is_sat_with_state(&state, &state.constraints) {
                Ok(true) => return Ok(Some(FeasiblePath { state, from_deferred: true })),
                Ok(false) => {}
                Err(SymbolicError::SolverUnknown) => self.defer_solver_unknown(),
                Err(err) => return Err(err),
            }
        }
    }

    fn join_call_outcome(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &PathState,
        failure_world: &SymbolicWorld,
        mut outcome: CallOutcome,
        failed_callee: Option<Address>,
        assume_no_revert: Option<&AssumeNoRevert>,
    ) -> Result<JoinedCallOutcome, SymbolicError> {
        reject_left_prank(executor, &outcome.state)?;
        let mut parent = state.clone();
        parent.first_failed_callee =
            parent.first_failed_callee.or(outcome.state.first_failed_callee);
        parent.first_reverted_callee =
            parent.first_reverted_callee.or(outcome.state.first_reverted_callee);
        parent.take_call_outcome_state(&mut outcome.state);
        // Like Forge's `call_end`, a frame that ends with its own `vm.expectRevert` still pending
        // reverts. If a deeper revert already matched a counted expectation, Forge's depth check
        // passed and the reason is the unmet one. A frame that returned keeps its state, like a
        // call that succeeds under the caller's `vm.expectRevert`; in internal expect-revert mode
        // it returns and leaves the expectation pending for the caller.
        if let Some(expected) = outcome.state.expected_revert.take() {
            const DEPTH_REASON: &str =
                "call didn't revert at a lower depth than cheatcode call depth";
            match outcome.status {
                // Like Forge's `create_end`, a CREATE always settles the expectation.
                CallStatus::Success
                    if executor.internal_expect_revert && !outcome.state.frame.is_constructor =>
                {
                    // The reverter history belongs to the expectation, which the child reset.
                    parent.expected_revert = Some(expected);
                    parent.first_failed_callee = outcome.state.first_failed_callee;
                    return Ok(JoinedCallOutcome::Success {
                        parent,
                        child: outcome.state,
                        unmet_expected_revert: None,
                    });
                }
                CallStatus::Success => {
                    let reason = if expected.matched_any()
                        || expected.deeper_frame_ran()
                        || executor.internal_expect_revert
                    {
                        "next call did not revert as expected"
                    } else {
                        DEPTH_REASON
                    };
                    return Ok(JoinedCallOutcome::Success {
                        parent,
                        child: outcome.state,
                        unmet_expected_revert: Some(reason),
                    });
                }
                // A frame ran deeper, so Forge's depth check passes and a matching revert is
                // handled like a failed call below. A mismatch reverts with Forge's
                // `CheatcodeError`, which the caller can catch. Like Forge, `vm.assumeNoRevert`
                // handles the revert first.
                CallStatus::Revert
                    if expected.deeper_frame_ran() && parent.expected_revert.is_none() =>
                {
                    // Forge halts a constructor whose runtime is rejected, a status this arm does
                    // not model.
                    if outcome.state.frame.is_constructor {
                        return Err(SymbolicError::Unsupported(
                            "symbolic vm.expectRevert pending in a constructor",
                        ));
                    }
                    let reverter = expected.reverted_by(
                        failed_callee,
                        outcome.state.first_failed_callee.or(failed_callee),
                    );
                    let constraints = parent.constraints.len();
                    if assume_no_revert.is_some()
                        || self.expected_revert_matches(
                            &mut parent,
                            &expected,
                            reverter,
                            &outcome.state.frame.return_data,
                        )?
                    {
                        parent.expected_revert = Some(expected);
                        parent.first_failed_callee = outcome.state.first_failed_callee;
                    } else if parent.constraints.len() != constraints {
                        return Err(SymbolicError::Unsupported(
                            "ambiguous symbolic vm.expectRevert match",
                        ));
                    } else {
                        const REASON: &str = "symbolic vm.expectRevert mismatch data";
                        let return_data = &outcome.state.frame.return_data;
                        if return_data.len_word.as_const().is_none() {
                            return Err(SymbolicError::Unsupported(REASON));
                        }
                        let retdata = return_data.read_concrete(&mut self.cx, REASON)?.into();
                        let no_contracts = None;
                        let known_contracts = executor
                            .cheatcodes
                            .map_or(&no_contracts, |cheats| &cheats.config.available_artifacts);
                        let error = expected
                            .mismatch_error(reverter, InstrStop::Revert, &retdata, known_contracts)
                            .flatten()
                            .ok_or(SymbolicError::Unsupported(REASON))?;
                        outcome.state.frame.return_data =
                            SymReturnData::from_concrete_bytes(&mut self.cx, error.abi_encode());
                    }
                }
                CallStatus::Revert
                    if !executor.internal_expect_revert && !expected.matched_any() =>
                {
                    outcome.state.frame.return_data =
                        error_string_return_data(&mut self.cx, DEPTH_REASON);
                }
                // Forge's depth check also passes for a halt, which it matches like a revert.
                CallStatus::ExceptionalHalt if expected.deeper_frame_ran() => {
                    return Err(SymbolicError::Unsupported(
                        "symbolic vm.expectRevert pending at an exceptional halt",
                    ));
                }
                CallStatus::Revert | CallStatus::ExceptionalHalt | CallStatus::Failure => {}
            }
        }
        if let Some(assumption) = &mut parent.assume_no_revert_next_call {
            // CREATE leaves the assumption pending, but nested CALL reverts still establish its
            // first reverter. The CREATE revert itself is not a call_end event.
            assumption.reverted_by = assumption.reverted_by.or(outcome.state.first_reverted_callee);
        }
        if outcome.state.frame.is_constructor
            && let Some(child_assumption) = outcome.state.assume_no_revert_next_call.take()
        {
            if parent.assume_no_revert_next_call.is_some() || assume_no_revert.is_some() {
                return Err(SymbolicError::Unsupported("symbolic vm.assumeNoRevert overlap"));
            }
            parent.assume_no_revert_next_call = Some(child_assumption);
        }
        if !matches!(outcome.status, CallStatus::Success) {
            parent.discard_failed_call_logs(
                state.recorded_logs.as_ref().map_or(0, Vec::len),
                state.recorded_logs_generation,
            );
            parent.world = failure_world.clone();
            parent.world.take_snapshots_from(&mut outcome.state.world);
            // The path keeps the failed call's constraints, so keep its replay metadata too,
            // including the symbolic address aliases the replayed writes resolve through.
            parent.world.merge_replay_metadata_from(&outcome.state.world);
            parent.replay_persistent_writes(
                &mut self.cx,
                executor,
                state.persistent_writes.len(),
            )?;
        }
        // Like Forge, the parent keeps the queue changes a failed call made. Changes to count 0
        // expectations, such as declaring, filling, or dropping one, stay unsupported.
        if !matches!(outcome.status, CallStatus::Success)
            && outcome
                .state
                .expected_emits
                .iter()
                .filter(|expected| expected.is_forbidden())
                .ne(state.expected_emits.iter().filter(|expected| expected.is_forbidden()))
        {
            return Err(SymbolicError::Unsupported(
                "symbolic vm.expectEmit count 0 across a failed call",
            ));
        }

        // Like Forge, a revert under `vm.assumeNoRevert` skips `vm.expectRevert`, and a matching
        // revert returns `FOUNDRY::ASSUME`, which discards the run only if it reaches the top. Its
        // filters match the first call that reverted in the call, not the callee.
        if let Some(assumption) = assume_no_revert
            && matches!(outcome.status, CallStatus::Revert)
        {
            let reverter = assumption
                .reverted_by
                .or(outcome.state.first_reverted_callee)
                .unwrap_or(outcome.state.address);
            if self.assume_no_revert_matches(
                &parent,
                assumption,
                reverter,
                &outcome.state.frame.return_data,
            )? {
                outcome.state.frame.return_data =
                    SymReturnData::from_concrete_bytes(&mut self.cx, MAGIC_ASSUME.to_vec());
            }
            // The call still ran deeper, which passes Forge's depth check for a revert the
            // pending expectation catches later.
            if let Some(expected) = &mut parent.expected_revert {
                expected.mark_deeper_frame_ran();
            }
            return Ok(JoinedCallOutcome::Revert { parent, child: outcome.state });
        }
        // Like Forge, the first failure inside the call precedes the call's own failure, which
        // `vm.assumeNoRevert` handles before it is recorded.
        parent.first_failed_callee = parent.first_failed_callee.or(failed_callee);

        if let Some(mut expected) = parent.expected_revert.clone() {
            // Like Forge, a call that succeeds under `vm.expectRevert` keeps its state, but the
            // caller sees a `CheatcodeError` revert. A revert with the wrong reason fails the path.
            if matches!(outcome.status, CallStatus::Success) && !executor.internal_expect_revert {
                parent.expected_revert = None;
                return Ok(JoinedCallOutcome::Success {
                    parent,
                    child: outcome.state,
                    unmet_expected_revert: Some("next call did not revert as expected"),
                });
            }
            match outcome.status {
                // Like Forge's internal expect-revert mode, a call that succeeds leaves the
                // expectation pending for a later revert.
                CallStatus::Success => {
                    return Ok(JoinedCallOutcome::Success {
                        parent,
                        child: outcome.state,
                        unmet_expected_revert: None,
                    });
                }
                CallStatus::Revert | CallStatus::ExceptionalHalt | CallStatus::Failure => {
                    let reverter = expected.reverted_by(failed_callee, parent.first_failed_callee);
                    if !self.expected_revert_matches(
                        &mut parent,
                        &expected,
                        reverter,
                        &outcome.state.frame.return_data,
                    )? {
                        return Ok(JoinedCallOutcome::Failure(parent));
                    }
                    if expected.consume_one() {
                        parent.expected_revert = None;
                    } else {
                        parent.expected_revert = Some(expected);
                    }
                    return Ok(JoinedCallOutcome::ExpectedRevert(parent));
                }
            }
        }

        Ok(match outcome.status {
            CallStatus::Success => JoinedCallOutcome::Success {
                parent,
                child: outcome.state,
                unmet_expected_revert: None,
            },
            CallStatus::Revert => JoinedCallOutcome::Revert { parent, child: outcome.state },
            CallStatus::ExceptionalHalt => JoinedCallOutcome::ExceptionalHalt(parent),
            CallStatus::Failure => JoinedCallOutcome::Failure(parent),
        })
    }

    fn resume_parent_paths(
        &self,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        mut parents: VecDeque<PathState>,
    ) -> StepOutcome {
        let Some(first) = self.pop_next_path(&mut parents) else {
            return StepOutcome::AssumeRejected;
        };
        *state = first;
        worklist.extend(parents);
        StepOutcome::Continue
    }

    fn execute_call_path_batch(
        &mut self,
        executor: &ExecutorView<'_>,
        code: &SymCode,
        worklist: &mut VecDeque<PathState>,
        deferred_worklist: &mut VecDeque<PathState>,
        mut budget: CallPathBudget<'_>,
    ) -> Result<Vec<CallOutcome>, SymbolicError> {
        let kind = budget.kind();
        let mut outcomes = Vec::new();
        let mut outcomes_before_deferred = None;
        let path_limit = self.config.path_width() as usize;
        let depth_limit = self.config.execution_depth() as usize;

        loop {
            // Let callers inspect a completed outcome before spending the remaining budget on a
            // deferred sibling. A later proof pass reconstructs and drains all nested paths.
            if matches!(kind, CallPathKind::Sequence) && !outcomes.is_empty() {
                break;
            }
            if matches!(kind, CallPathKind::External)
                && matches!(self.nested_deferred_mode, DeferredPathMode::Yield)
                && outcomes_before_deferred.is_some_and(|count| outcomes.len() > count)
            {
                if !worklist.is_empty() || !deferred_worklist.is_empty() {
                    self.defer_hard_arithmetic();
                }
                break;
            }
            let deferred_mode = match kind {
                CallPathKind::Sequence => DeferredPathMode::Drain,
                CallPathKind::External => self.nested_deferred_mode,
            };
            let Some(next) =
                self.pop_next_feasible_path(worklist, deferred_worklist, deferred_mode)?
            else {
                break;
            };
            if next.from_deferred
                && matches!(kind, CallPathKind::External)
                && matches!(deferred_mode, DeferredPathMode::Yield)
            {
                outcomes_before_deferred = Some(outcomes.len());
            }
            let mut state = next.state;
            if budget.used_paths(outcomes.len()) >= path_limit {
                return Err(SymbolicError::CallPathLimit);
            }
            if std::mem::take(&mut state.pending_storage_hook_revert) {
                budget.record_completion(outcomes.len(), path_limit)?;
                outcomes.push(CallOutcome { status: CallStatus::Revert, state, reverted: true });
                continue;
            }
            let completed_paths = budget.used_paths(outcomes.len());
            let _path_span = matches!(kind, CallPathKind::Sequence).then(|| {
                trace_span!("symbolic_path", completed_paths, worklist_size = worklist.len())
                    .entered()
            });
            if matches!(kind, CallPathKind::Sequence) {
                trace!(completed_paths, worklist_size = worklist.len(), "exploring symbolic path");
            }

            loop {
                self.check_timeout()?;
                if state.depth >= depth_limit {
                    return Err(SymbolicError::Unsupported("symbolic depth limit exceeded"));
                }
                state.depth += 1;

                let op = match kind {
                    CallPathKind::Sequence => match code.opcode(&mut self.cx, state.pc)? {
                        Some(op) => CallPathOpcode::Execute(op),
                        None => CallPathOpcode::Halt,
                    },
                    CallPathKind::External => match code.guarded_opcode(&mut self.cx, state.pc)? {
                        GuardedOpcode::End => CallPathOpcode::Halt,
                        GuardedOpcode::Concrete(op) => CallPathOpcode::Execute(op),
                        GuardedOpcode::SymbolicSize { condition, opcode } => {
                            let mut in_bounds_constraints = state.constraints.clone();
                            in_bounds_constraints.push(condition.clone());
                            let in_bounds_sat =
                                self.is_sat_with_state(&state, &in_bounds_constraints)?;

                            let mut out_of_bounds_constraints = state.constraints.clone();
                            out_of_bounds_constraints.push(condition.not(&mut self.cx));
                            if self.is_sat_with_state(&state, &out_of_bounds_constraints)? {
                                budget.record_completion(outcomes.len(), path_limit)?;
                                let mut halted = state.clone();
                                halted.constraints = out_of_bounds_constraints;
                                halted.return_data = SymReturnData::empty(&mut self.cx);
                                let status =
                                    self.successful_call_status(executor, kind, &mut halted)?;
                                outcomes.push(CallOutcome {
                                    status,
                                    state: halted,
                                    reverted: false,
                                });
                            }

                            if in_bounds_sat {
                                state.constraints = in_bounds_constraints;
                                CallPathOpcode::Execute(opcode)
                            } else {
                                CallPathOpcode::Discard
                            }
                        }
                    },
                };
                let op = match op {
                    CallPathOpcode::Execute(op) => op,
                    CallPathOpcode::Halt => {
                        if !self.completed_path_is_feasible(&mut state, StepOutcome::Halt)? {
                            break;
                        }
                        budget.record_completion(outcomes.len(), path_limit)?;
                        // Running past the end of code stops like STOP, with no output.
                        state.return_data = SymReturnData::empty(&mut self.cx);
                        let status = self.successful_call_status(executor, kind, &mut state)?;
                        outcomes.push(CallOutcome { status, state, reverted: false });
                        break;
                    }
                    CallPathOpcode::Discard => break,
                };

                let _step_span = matches!(kind, CallPathKind::Sequence)
                    .then(|| trace_span!("symbolic_step", pc = state.pc, op).entered());
                let outcome = self.step(
                    executor,
                    code,
                    &mut state,
                    &mut *worklist,
                    budget.used_paths(outcomes.len()),
                    op,
                )?;
                if !self.completed_path_is_feasible(&mut state, outcome)? {
                    break;
                }
                match outcome {
                    StepOutcome::Continue => {}
                    StepOutcome::Halt => {
                        budget.record_completion(outcomes.len(), path_limit)?;
                        let status = self.successful_call_status(executor, kind, &mut state)?;
                        outcomes.push(CallOutcome { status, state, reverted: false });
                        break;
                    }
                    StepOutcome::Revert => {
                        budget.record_completion(outcomes.len(), path_limit)?;
                        let status = Self::failed_call_status(kind, &state, CallStatus::Revert);
                        outcomes.push(CallOutcome { status, state, reverted: true });
                        break;
                    }
                    StepOutcome::ExceptionalHalt => {
                        budget.record_completion(outcomes.len(), path_limit)?;
                        // An exceptional halt returns no output.
                        state.return_data = SymReturnData::empty(&mut self.cx);
                        let status =
                            Self::failed_call_status(kind, &state, CallStatus::ExceptionalHalt);
                        outcomes.push(CallOutcome { status, state, reverted: true });
                        break;
                    }
                    StepOutcome::Failure => {
                        budget.record_completion(outcomes.len(), path_limit)?;
                        outcomes.push(CallOutcome {
                            status: CallStatus::Failure,
                            state,
                            reverted: true,
                        });
                        break;
                    }
                    StepOutcome::AssumeRejected | StepOutcome::Skipped | StepOutcome::Forked => {
                        // A `failed()` path dropped here may have read what Forge does not give it.
                        if state.world.legacy_failed_unmodeled() {
                            return Err(SymbolicError::Unsupported(LEGACY_FAILED_UNMODELED));
                        }
                        break;
                    }
                }
            }
        }

        Ok(outcomes)
    }

    /// Like Forge, a sequence call that reverts still fails if an assertion failed in it or it
    /// restored away a failure with `vm.revertToState`.
    const fn failed_call_status(
        kind: CallPathKind,
        state: &PathState,
        status: CallStatus,
    ) -> CallStatus {
        if matches!(kind, CallPathKind::Sequence)
            && (state.assertion_failed || state.state_snapshot_failure)
        {
            CallStatus::Failure
        } else {
            status
        }
    }

    /// Like Forge, a sequence call fails if an expectation is unmet, an assertion failed, or the
    /// global fail slot is set.
    fn successful_call_status(
        &mut self,
        executor: &ExecutorView<'_>,
        kind: CallPathKind,
        state: &mut PathState,
    ) -> Result<CallStatus, SymbolicError> {
        if matches!(kind, CallPathKind::External)
            || (state.expectations_satisfied()
                && !state.assertion_failed
                && !self.global_fail_slot_set(executor, state)?)
        {
            Ok(CallStatus::Success)
        } else {
            Ok(CallStatus::Failure)
        }
    }
}

/// Forge keeps a prank that a returning frame left active, which sends a later CREATE2 at that
/// frame's depth to the CREATE2 factory, while the engine drops the prank with the frame.
const fn reject_left_prank(
    executor: &ExecutorView<'_>,
    child: &PathState,
) -> Result<(), SymbolicError> {
    if executor.always_use_create_2_factory && child.prank.has_active() {
        return Err(SymbolicError::Unsupported(
            "prank left active by a returning frame with `always_use_create_2_factory`",
        ));
    }
    Ok(())
}
