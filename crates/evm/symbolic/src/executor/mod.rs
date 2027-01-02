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
mod loop_invariant;
mod loop_merge;
mod merge;
mod opcodes;
mod run;
mod summary;

pub(crate) use loop_invariant::LoopInvariantState;
pub(crate) use loop_merge::LoopMerge;
pub(crate) use summary::{SummaryCache, SummaryExtractionCtx};

const LEGACY_FAILED_UNMODELED: &str =
    "legacy_assertions failed() touches state Forge does not give it";
const NETWORK_PRECOMPILE_REASON: &str = "network precompile not modeled";
const KNOWN_CODE_GAS_LIMIT_REASON: &str =
    "explicit gas limit of a call into known code (pass --ignore-out-of-gas to ignore gas)";
const EXPECT_REVERT_MISMATCH_REASON: &str = "symbolic vm.expectRevert mismatch data";

#[derive(Debug)]
struct CallOutcome {
    status: CallStatus,
    state: PathState,
}

impl CallOutcome {
    /// Returns whether Forge reports this root call as failed. A revert or halt that met a pending
    /// `vm.expectRevert` counts as a success.
    const fn failed(&self) -> bool {
        match self.status {
            CallStatus::Success => false,
            CallStatus::Revert | CallStatus::ExceptionalHalt => !self.state.test_revert_expected,
            CallStatus::Failure => true,
        }
    }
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

enum CallPathBudget<'a> {
    /// A top-level sequence step; each completed path increments the shared counter.
    Sequence(&'a mut usize),
    /// A nested external call; carries completed top-level paths plus outcomes already collected
    /// by enclosing external calls without incrementing the top-level counter.
    External(usize),
}

impl CallPathBudget<'_> {
    const fn is_sequence(&self) -> bool {
        matches!(self, Self::Sequence(_))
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
            return Err(SymbolicError::PathLimit(path_limit));
        }
        if let Self::Sequence(completed_paths) = self {
            **completed_paths += 1;
        }
        Ok(())
    }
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
enum InvariantCheckOutcome {
    /// A path failed.
    Failed(SymbolicInvariantRunResult),
    /// No path failed, unless its counterexample was set aside because it needs unwritten storage
    /// or because real hashes refute its model.
    Completed {
        /// The states of the paths that passed.
        checks: Vec<PathState>,
        /// Whether a path would fail if its reads of unwritten storage could differ. No run takes
        /// such a path, so the check holds there.
        refuted: bool,
    },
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
                    match self.branch_feasibility_with_state(&mut state) {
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
            self.start_timeout_if_unset();
            self.check_timeout()?;
            trace!("escalating deferred hard arithmetic branch to SMT solver");
            if self.branch_is_sat_or_defer(&state, &state.constraints)? {
                return Ok(Some(FeasiblePath { state, from_deferred: true }));
            }
        }
    }

    fn join_call_outcome(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &PathState,
        failure_world: &SymbolicWorld,
        mut outcome: CallOutcome,
        failed_callee: Option<&SymExpr>,
        assume_no_revert: Option<&AssumeNoRevert>,
    ) -> Result<JoinedCallOutcome, SymbolicError> {
        let mut parent = state.clone();
        parent.first_failed_callee =
            parent.first_failed_callee.or_else(|| outcome.state.first_failed_callee.clone());
        parent.first_reverted_callee =
            parent.first_reverted_callee.or_else(|| outcome.state.first_reverted_callee.clone());
        parent.take_call_outcome_state(&mut outcome.state);
        let isolated =
            state.starts_isolated_transaction(executor) && outcome.state.call_depth_base > 0;
        // An isolated call is its own transaction, so the origin it left ends with it, as does the
        // base fee that it ran without.
        if isolated {
            parent.pranks.origin_override = state.pranks.origin_override.clone();
            if !parent.block.basefee_set {
                parent.block.basefee = state.block.basefee.clone();
            }
        }
        parent.settle_block_hashes(state, outcome.status == CallStatus::Success, isolated);
        parent.end_call_prank();
        // Like Forge's `call_end`, a frame that ends with its own `vm.expectRevert` still pending
        // reverts. If a deeper revert already matched a counted expectation, Forge's depth check
        // passed and the reason is the unmet one. A frame that returned keeps its state, like a
        // call that succeeds under the caller's `vm.expectRevert`; in internal expect-revert mode
        // it returns and leaves the expectation pending for the caller.
        if let Some(expected) = outcome.state.expected_revert.take() {
            const DEPTH_REASON: &str =
                "call didn't revert at a lower depth than cheatcode call depth";
            // Like Forge, `vm.assumeNoRevert` handles a revert first, which leaves the expectation
            // pending for later calls and the calls they make. That is not modeled.
            if assume_no_revert.is_some() && outcome.status == CallStatus::Revert {
                self.defer_incomplete("symbolic vm.expectRevert pending after vm.assumeNoRevert");
            }
            match outcome.status {
                // Like Forge's `create_end`, a CREATE always settles the expectation.
                CallStatus::Success
                    if executor.internal_expect_revert && !outcome.state.frame.is_constructor =>
                {
                    // The reverter history belongs to the expectation, which the child reset.
                    parent.expected_revert = Some(expected);
                    parent.first_failed_callee = outcome.state.first_failed_callee.clone();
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
                // Forge's depth check passes, so a matching revert is handled like a failed call
                // below. A mismatch reverts with Forge's `CheatcodeError`, which the caller can
                // catch. Like Forge, `vm.assumeNoRevert` handles the revert first.
                CallStatus::Revert
                    if parent.expected_revert.is_none()
                        && (expected.deeper_frame_ran()
                            || expected.matched_any()
                            || executor.internal_expect_revert) =>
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
                        outcome.state.first_failed_callee.as_ref().or(failed_callee),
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
                        parent.first_failed_callee = outcome.state.first_failed_callee.clone();
                    } else if parent.constraints.len() != constraints {
                        return Err(SymbolicError::Unsupported(
                            "ambiguous symbolic vm.expectRevert match",
                        ));
                    } else {
                        outcome.state.frame.return_data = self
                            .expected_revert_mismatch_data(
                                executor,
                                &expected,
                                reverter,
                                InstrStop::Revert,
                                &outcome.state.frame.return_data,
                            )?
                            .ok_or(SymbolicError::Unsupported(EXPECT_REVERT_MISMATCH_REASON))?;
                        parent.expected_revert_failed = true;
                    }
                }
                CallStatus::Revert
                    if !executor.internal_expect_revert && !expected.matched_any() =>
                {
                    outcome.state.frame.return_data =
                        error_string_return_data(&mut self.cx, DEPTH_REASON);
                }
                // Forge settles the expectation at a halt like at a revert. That is not modeled.
                CallStatus::ExceptionalHalt => {
                    self.defer_incomplete(
                        "symbolic vm.expectRevert pending at an exceptional halt",
                    );
                }
                CallStatus::Revert | CallStatus::Failure => {}
            }
        }
        if let Some(assumption) = &mut parent.assume_no_revert_next_call {
            // CREATE leaves the assumption pending, but nested CALL reverts still establish its
            // first reverter. The CREATE revert itself is not a call_end event.
            assumption.reverted_by = assumption
                .reverted_by
                .take()
                .or_else(|| outcome.state.first_reverted_callee.clone());
        }
        if outcome.state.frame.is_constructor
            && let Some(child_assumption) = outcome.state.assume_no_revert_next_call.take()
        {
            if parent.assume_no_revert_next_call.is_some() || assume_no_revert.is_some() {
                return Err(SymbolicError::Unsupported("symbolic vm.assumeNoRevert overlap"));
            }
            parent.assume_no_revert_next_call = Some(child_assumption);
        }
        if outcome.status != CallStatus::Success {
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
            // Like Forge, the parent keeps the queue changes a failed call made. Changes to count
            // 0 expectations, such as declaring, filling, or dropping one, stay unsupported.
            if outcome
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
        }

        // Like Forge, a revert under `vm.assumeNoRevert` skips `vm.expectRevert`, and a matching
        // revert returns `FOUNDRY::ASSUME`, which discards the run only if it reaches the top. Its
        // filters match the first call that reverted in the call, not the callee.
        if let Some(assumption) = assume_no_revert
            && matches!(outcome.status, CallStatus::Revert)
        {
            let reverter = assumption
                .reverted_by
                .as_ref()
                .or(outcome.state.first_reverted_callee.as_ref())
                .unwrap_or(&outcome.state.address_word);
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
        parent.first_failed_callee = parent.first_failed_callee.or_else(|| failed_callee.cloned());

        if let Some(mut expected) = parent.expected_revert.clone() {
            // Like Forge, a call that succeeds under `vm.expectRevert` keeps its state, but the
            // caller sees a `CheatcodeError` revert, except in internal expect-revert mode, which
            // leaves the expectation pending for a later revert. A revert with the wrong reason
            // fails the path.
            if outcome.status == CallStatus::Success {
                let unmet_expected_revert = (!executor.internal_expect_revert).then(|| {
                    parent.expected_revert = None;
                    "next call did not revert as expected"
                });
                return Ok(JoinedCallOutcome::Success {
                    parent,
                    child: outcome.state,
                    unmet_expected_revert,
                });
            }
            // The error of the cheatcode that failed the call is not modeled, so it meets no
            // reason.
            if outcome.status == CallStatus::Failure && expected.has_reason() {
                return Ok(JoinedCallOutcome::Failure(parent));
            }
            let first_failed_callee = parent.first_failed_callee.clone();
            let reverter = expected.reverted_by(failed_callee, first_failed_callee.as_ref());
            if !self.expected_revert_matches(
                &mut parent,
                &expected,
                reverter,
                &outcome.state.frame.return_data,
            )? {
                // The caller can catch the error of a mismatch. `deployCode` and CREATE pass no
                // failed callee for a rejected runtime, which Forge does not name a revert.
                if outcome.status == CallStatus::Revert
                    && failed_callee.is_some()
                    && let Ok(Some(return_data)) = self.expected_revert_mismatch_data(
                        executor,
                        &expected,
                        reverter,
                        InstrStop::Revert,
                        &outcome.state.frame.return_data,
                    )
                {
                    parent.expected_revert = None;
                    parent.expected_revert_failed = true;
                    outcome.state.frame.return_data = return_data;
                    return Ok(JoinedCallOutcome::Revert { parent, child: outcome.state });
                }
                if self.fuzz_reverter_ignored(executor, &parent) {
                    parent.expected_revert = None;
                    return Ok(JoinedCallOutcome::Revert { parent, child: outcome.state });
                }
                return Ok(JoinedCallOutcome::Failure(parent));
            }
            parent.expected_revert = (!expected.consume_one()).then_some(expected);
            // The calls that later ones make can meet what is left of the callee's own count. That
            // is not modeled.
            if state.expected_revert.is_none() && parent.expected_revert.is_some() {
                self.defer_incomplete("symbolic vm.expectRevert pending after a nested revert");
            }
            return Ok(JoinedCallOutcome::ExpectedRevert(parent));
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
        let mut outcomes = Vec::new();
        let mut outcomes_before_deferred = None;
        let path_limit = self.config.path_width() as usize;
        let depth_limit = self.config.execution_depth() as usize;
        let sequence = budget.is_sequence();
        let deferred_mode =
            if sequence { DeferredPathMode::Drain } else { self.nested_deferred_mode };
        let yields = deferred_mode == DeferredPathMode::Yield;

        loop {
            if self.cx.symbols_exhausted() {
                worklist.clear();
                deferred_worklist.clear();
                break;
            }
            // Let callers inspect a completed outcome before spending the remaining budget on a
            // deferred sibling. A later proof pass reconstructs and drains all nested paths.
            if sequence && !outcomes.is_empty() {
                break;
            }
            if yields && outcomes_before_deferred.is_some_and(|count| outcomes.len() > count) {
                if !worklist.is_empty() || !deferred_worklist.is_empty() {
                    self.defer_hard_arithmetic();
                }
                break;
            }
            let Some(next) =
                self.pop_next_feasible_path(worklist, deferred_worklist, deferred_mode)?
            else {
                break;
            };
            if next.from_deferred && yields {
                outcomes_before_deferred = Some(outcomes.len());
            }
            let mut state = next.state;
            if budget.used_paths(outcomes.len()) >= path_limit {
                return Err(SymbolicError::PathLimit(path_limit));
            }
            if let Some(pending) = state.pending_loop_outcome.take() {
                budget.record_completion(outcomes.len(), path_limit)?;
                let status = match pending {
                    PendingLoopOutcome::Halt => {
                        self.successful_call_status(executor, sequence, &mut state)?
                    }
                    PendingLoopOutcome::Revert => {
                        state.leave_loops(false);
                        Self::failed_call_status(sequence, &state, CallStatus::Revert)
                    }
                };
                outcomes.push(CallOutcome { status, state });
                continue;
            }
            let completed_paths = budget.used_paths(outcomes.len());
            let _path_span = sequence.then(|| {
                trace_span!("symbolic_path", completed_paths, worklist_size = worklist.len())
                    .entered()
            });
            if sequence {
                trace!(completed_paths, worklist_size = worklist.len(), "exploring symbolic path");
            }
            let mocked_code = state.mocked_code.clone();
            let code = mocked_code.as_ref().unwrap_or(code);

            loop {
                if self.cx.symbols_exhausted() {
                    worklist.clear();
                    deferred_worklist.clear();
                    return Ok(outcomes);
                }
                self.check_timeout()?;
                if state.depth >= depth_limit {
                    self.drop_path_at_depth_limit()?;
                    break;
                }
                state.depth += 1;

                let op = if sequence {
                    code.opcode(&mut self.cx, state.pc)?
                } else {
                    match code.guarded_opcode(&mut self.cx, state.pc)? {
                        GuardedOpcode::End => None,
                        GuardedOpcode::Concrete(op) => Some(op),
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
                                    self.successful_call_status(executor, sequence, &mut halted)?;
                                outcomes.push(CallOutcome { status, state: halted });
                            }

                            if !in_bounds_sat {
                                break;
                            }
                            state.constraints = in_bounds_constraints;
                            Some(opcode)
                        }
                    }
                };
                let outcome = match op {
                    Some(op) => {
                        let _step_span = sequence
                            .then(|| trace_span!("symbolic_step", pc = state.pc, op).entered());
                        self.bounded_step(
                            executor,
                            code,
                            &mut state,
                            &mut *worklist,
                            budget.used_paths(outcomes.len()),
                            op,
                        )?
                    }
                    None if state.mock_reverts => self.classify_revert(executor, &mut state)?,
                    None => StepOutcome::Halt,
                };
                self.check_timeout()?;
                if !self.completed_path_is_feasible(executor, &mut state, outcome)? {
                    break;
                }
                match outcome {
                    StepOutcome::Continue => {}
                    StepOutcome::Halt
                    | StepOutcome::Revert
                    | StepOutcome::ExceptionalHalt
                    | StepOutcome::Failure => {
                        budget.record_completion(outcomes.len(), path_limit)?;
                        let status = match outcome {
                            StepOutcome::Halt => {
                                // Running past the end of code stops like STOP, with no output.
                                if op.is_none() {
                                    state.return_data = SymReturnData::empty(&mut self.cx);
                                }
                                self.successful_call_status(executor, sequence, &mut state)?
                            }
                            StepOutcome::Revert => {
                                state.leave_loops(false);
                                Self::failed_call_status(sequence, &state, CallStatus::Revert)
                            }
                            StepOutcome::ExceptionalHalt => {
                                state.leave_loops(false);
                                // An exceptional halt returns no output.
                                state.return_data = SymReturnData::empty(&mut self.cx);
                                self.halted_call_status(executor, sequence, &mut state, op)?
                            }
                            _ if self.fuzz_reverter_ignored(executor, &state) => CallStatus::Revert,
                            _ => CallStatus::Failure,
                        };
                        outcomes.push(CallOutcome { status, state });
                        break;
                    }
                    StepOutcome::AssumeRejected | StepOutcome::Skipped | StepOutcome::Forked => {
                        // A discarded path can still have read state unavailable to `failed()`.
                        if state.world.legacy_failed_unmodeled {
                            return Err(SymbolicError::Unsupported(LEGACY_FAILED_UNMODELED));
                        }
                        break;
                    }
                }
            }
        }

        Ok(outcomes)
    }

    /// Returns whether an assertion failed in this sequence call and fails it even if the call went
    /// on. Forge judges a predicate and `afterInvariant` only by how they end.
    const fn has_failed_assertion(state: &PathState) -> bool {
        state.assertion_failed && !state.invariant_predicate
    }

    /// Like Forge, a sequence call that reverts still fails if an assertion failed in it or it
    /// restored away a failure with `vm.revertToState`.
    const fn failed_call_status(
        sequence: bool,
        state: &PathState,
        status: CallStatus,
    ) -> CallStatus {
        if sequence && (Self::has_failed_assertion(state) || state.state_snapshot_failure) {
            CallStatus::Failure
        } else {
            status
        }
    }

    /// Like Forge, a sequence call fails if an assertion failed or the global fail slot is set,
    /// and Forge's cheatcode inspector reverts one that leaves an expectation unmet.
    fn successful_call_status(
        &mut self,
        executor: &ExecutorView<'_>,
        sequence: bool,
        state: &mut PathState,
    ) -> Result<CallStatus, SymbolicError> {
        state.leave_loops(true);
        if self.equivalence.is_some()
            || !sequence
            // Forge decodes any normal return from `failed()`, even after a caught assertion.
            || state.world.in_legacy_failed_call()
        {
            Ok(CallStatus::Success)
        } else if state.invariant_assume {
            if Self::has_failed_assertion(state)
                || !self.assume_global_fail_slot_clear(executor, state)?
            {
                Ok(CallStatus::Failure)
            } else if !state.settle_expectations() {
                state.returned_unmet = true;
                Ok(Self::failed_call_status(sequence, state, CallStatus::Revert))
            } else {
                Ok(CallStatus::Success)
            }
        } else if Self::has_failed_assertion(state) || self.global_fail_slot_set(executor, state)? {
            Ok(CallStatus::Failure)
        } else if !state.settle_expectations() {
            state.returned_unmet = true;
            Ok(Self::failed_call_status(sequence, state, CallStatus::Revert))
        } else {
            Ok(CallStatus::Success)
        }
    }

    /// Like Forge, a sequence call that itself ends in `INVALID`, the failed `assert` of Solidity
    /// before 0.8, fails an assertion, unless an expectation turns the halt into a revert.
    fn halted_call_status(
        &mut self,
        executor: &ExecutorView<'_>,
        sequence: bool,
        state: &mut PathState,
        op: Option<u8>,
    ) -> Result<CallStatus, SymbolicError> {
        let status = if self.equivalence.is_some() || !sequence {
            CallStatus::ExceptionalHalt
        } else if let Some(expected) = state.expected_revert.take() {
            if expected.has_reason() && expected.accepts_own_frame(executor) {
                // Forge compares the reason with the name of the halt, which is not modeled.
                self.defer_incomplete("symbolic vm.expectRevert pending at an exceptional halt");
            } else {
                self.settle_sequence_revert(executor, state, expected)?;
            }
            CallStatus::ExceptionalHalt
        } else if state.settle_expectations() && op == Some(opcode::INVALID) {
            CallStatus::Failure
        } else {
            CallStatus::ExceptionalHalt
        };
        Ok(Self::failed_call_status(sequence, state, status))
    }

    /// Settles the `vm.expectRevert` that is pending when a sequence call fails, as Forge's
    /// `call_end` does. A failure that meets it counts as a success without effects and leaves an
    /// expectation with a repeat count pending for the next call. Any other failure drops it.
    fn settle_sequence_revert(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        mut expected: ExpectedRevert,
    ) -> Result<(), SymbolicError> {
        let constraints = state.constraints.len();
        if self.root_revert_matches(executor, state, &expected)? {
            state.test_revert_expected = true;
            state.expected_revert = (!expected.consume_one()).then_some(expected);
        } else if state.constraints.len() != constraints {
            // The path continues where the revert does not meet the expectation.
            self.defer_incomplete("ambiguous symbolic vm.expectRevert match");
        }
        Ok(())
    }

    /// Returns whether a failure of the root frame meets `expected`.
    fn root_revert_matches(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        expected: &ExpectedRevert,
    ) -> Result<bool, SymbolicError> {
        if !expected.accepts_own_frame(executor) {
            return Ok(false);
        }
        // A revert of the root frame itself has the called contract as its reverter.
        let callee = state.address_word.clone();
        let first_failed_callee = state.first_failed_callee.clone();
        let reverter =
            expected.reverted_by(Some(&callee), first_failed_callee.as_ref().or(Some(&callee)));
        let return_data = state.return_data.clone();
        self.expected_revert_matches(state, expected, reverter, &return_data)
    }
}

/// Returns a copy of `state` that runs the opcode it just stepped past again.
fn rerun_current_step(state: &PathState) -> PathState {
    let mut rerun = state.clone();
    rerun.pc = rerun.pc.saturating_sub(1);
    rerun.depth = rerun.depth.saturating_sub(1);
    rerun
}
