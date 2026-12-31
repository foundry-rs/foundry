use super::*;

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
    pub(super) fn execute_invariant_check(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &PathState,
        invariant_address: Address,
        invariant: &Function,
        after_invariant: Option<&Function>,
        completed_paths: &mut usize,
    ) -> Result<Vec<InvariantCheckOutcome>, SymbolicError> {
        let mut call =
            self.prepare_invariant_call(executor, state.clone(), invariant_address, invariant)?;

        let cut_loops = self.cut_loops.len();
        let mut checks = Vec::new();
        while let Some(outcome) =
            self.execute_sequence_call_next(executor, &mut call, completed_paths)?
        {
            let failed = outcome.failed();
            let check = InvariantCheckOutcome { failed, state: outcome.state };
            if failed {
                return Ok(vec![check]);
            }
            checks.push(check);
        }
        let Some(after_invariant) = after_invariant.filter(|_| !checks.is_empty()) else {
            return Ok(checks);
        };

        let mut after_checks = Vec::new();
        for after_state in self.states_after_check(executor, state, checks, cut_loops) {
            let mut after_call = self.prepare_invariant_call(
                executor,
                after_state,
                invariant_address,
                after_invariant,
            )?;
            while let Some(outcome) =
                self.execute_sequence_call_next(executor, &mut after_call, completed_paths)?
            {
                let failed = outcome.failed();
                let check = InvariantCheckOutcome { failed, state: outcome.state };
                if failed {
                    return Ok(vec![check]);
                }
                after_checks.push(check);
            }
        }
        Ok(after_checks)
    }

    /// Returns the states from which a run goes on after a check of `state` whose paths passed with
    /// the outcomes `checks`. The check started when `cut_loops` loops had been cut.
    ///
    /// Concrete invariant checks do not commit what they change, so the run goes on from `state`
    /// itself. If a path of the check recorded something that the replay needs, it goes on from
    /// each of these paths instead. They miss the part of `state` in which `symbolic.loop` dropped
    /// a path of the check, so the run then goes on from `state` as well.
    pub(super) fn states_after_check(
        &self,
        executor: &ExecutorView<'_>,
        state: &PathState,
        mut checks: Vec<InvariantCheckOutcome>,
        cut_loops: usize,
    ) -> Vec<PathState> {
        if !checks.iter().any(|check| check.state.check_binds_later_steps(state, executor)) {
            return vec![state.clone()];
        }
        let rest = (self.cut_loops.len() > cut_loops).then(|| {
            let mut rest = state.clone();
            // The replay of a sequence whose checks use these values is not supported.
            for check in &checks {
                if check.state.svm_returns.len() > rest.svm_returns.len() {
                    rest.svm_returns.clone_from(&check.state.svm_returns);
                }
            }
            rest
        });
        let bound = checks.iter_mut().map(|check| {
            let mut next = state.clone();
            next.take_noncommitting_check_state(&mut check.state);
            next
        });
        bound.chain(rest).collect()
    }

    fn prepare_invariant_call(
        &mut self,
        executor: &ExecutorView<'_>,
        mut state: PathState,
        invariant_address: Address,
        invariant: &Function,
    ) -> Result<SequenceCall, SymbolicError> {
        state.invariant_predicate = true;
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
        let mut completed_paths = 0;

        let mut initial_state = PathState::empty(
            &mut self.cx,
            input.invariant_address,
            input.handler_sender,
            input.ffi_enabled,
        );
        initial_state.apply_executor_env(&mut self.cx, &input.executor)?;
        initial_state.world.set_storage_layout(self.config.storage_layout);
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
            let mut handler = match self.prepare_sequence_call(
                &input.executor,
                initial_state.clone(),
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
                        match self.materialize_sequence(std::slice::from_ref(&step), &state, false)
                        {
                            Ok((mut sequence, storage)) => {
                                let step =
                                    sequence.pop().expect("one handler template produces one step");
                                candidates.push(SymbolicInvariantCandidate {
                                    invariant_idx,
                                    step,
                                    storage,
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
        // Each sequence call runs with a fresh block hash overlay.
        state.block.block_hashes.clear();
        // Forge drops an origin that equals the one of the transaction that ran, so whether a
        // symbolic one still replaces the origin of this call stays open.
        if state.pranks.origin_override.as_ref().is_some_and(|origin| origin.as_const().is_none()) {
            return Err(SymbolicError::Unsupported("symbolic tx.origin left by an earlier call"));
        }
        state.origin_word = SymExpr::constant(&mut self.cx, address_word(sender));
        let callvalue = SymExpr::zero(&mut self.cx);
        state.frame =
            CallFrame::new(&mut self.cx, target, target, sender, callvalue, false, calldata);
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

    /// Returns the invariant counterexample of the sequence `steps` that ends in `state`.
    pub(super) fn invariant_counterexample(
        &mut self,
        kind: SymbolicInvariantCounterexampleKind,
        steps: &[SequenceStepTemplate],
        state: &PathState,
        completed_paths: usize,
    ) -> Result<SymbolicInvariantRunResult, SymbolicError> {
        let (sequence, storage) = self.materialize_sequence(steps, state, true)?;
        Ok(SymbolicInvariantRunResult::Counterexample {
            kind,
            sequence,
            storage,
            stats: self.stats_with_paths(completed_paths),
        })
    }

    pub(super) fn materialize_sequence(
        &mut self,
        steps: &[SequenceStepTemplate],
        state: &PathState,
        counterexample: bool,
    ) -> Result<(Vec<SymbolicInvariantStep>, Vec<SymbolicStorageAssignment>), SymbolicError> {
        // Invariant replay does not answer `svm.*` calls, so it cannot reproduce such a sequence.
        if !state.svm_returns.is_empty() {
            return Err(SymbolicError::Unsupported("symbolic invariant replay of svm values"));
        }
        let model = self.witness_model(state, counterexample)?;
        let sequence = steps
            .iter()
            .map(|step| {
                let args = step.calldata.model_to_args(&mut self.cx, &model)?;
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
        let storage = state.world.replay_storage_assignments(&self.cx, &model, false)?;
        Ok((sequence, storage))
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
