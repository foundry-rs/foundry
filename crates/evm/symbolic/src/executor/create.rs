use super::*;

impl SymbolicExecutor {
    pub(super) fn create(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        used_paths: usize,
        kind: CreateKind,
    ) -> Result<StepOutcome, SymbolicError> {
        if state.is_static {
            state.return_data = SymReturnData::empty(&mut self.cx);
            return Ok(StepOutcome::ExceptionalHalt);
        }
        if state.world.in_legacy_failed_call() {
            return Err(SymbolicError::Unsupported(LEGACY_FAILED_UNMODELED));
        }

        // A free pranked creator first forks over the accounts the run knows now, while any
        // guarded prank words settle first.
        let pranked_words = self.create_prank_targets(executor, state, Vec::new());
        if !pranked_words.is_empty() {
            self.guard_free_address_words(state, &pranked_words);
            let pre_create_state = state.clone();
            let create_pc = state.pc.saturating_sub(1);
            for (word, candidates) in &pranked_words {
                if self.branch_free_address_write_if_needed(
                    executor,
                    state,
                    worklist,
                    &pre_create_state,
                    create_pc,
                    word,
                    candidates,
                )? {
                    return Ok(StepOutcome::Forked);
                }
            }
            // The fork may have fixed a word.
            state.settle_fixed_addresses(&mut self.cx, executor)?;
        }
        if state.next_call_prank(&mut self.cx, false).is_some() {
            let prank_pre_state = state.clone();
            self.cx.start_recording_concrete_ite_split();
            state.resolve_prank_addresses(
                &mut self.cx,
                executor,
                false,
                true,
                self.equivalence.is_some(),
            );
            let recorded_alias_split = self.cx.finish_recording_address_alias_split();
            let recorded_split = self.cx.finish_recording_concrete_ite_split();
            if let Some((canonical, existing_words)) = recorded_alias_split {
                self.fork_current_step_on_address_aliases(
                    &prank_pre_state,
                    worklist,
                    canonical,
                    existing_words,
                );
                return Ok(StepOutcome::Forked);
            }
            if let Some(cond) = recorded_split
                && prank_pre_state.constrained_bool(&mut self.cx, &cond).is_none()
            {
                self.fork_current_step_on_condition(&prank_pre_state, worklist, cond);
                return Ok(StepOutcome::Forked);
            }
        }

        let offset = state.stack.peek(1)?.clone();
        let size = state.stack.peek(2)?.clone();
        // EIP-3860: like revm, initcode above the limit halts the creating frame before the
        // offset converts or memory expands, so the memory guard cannot drop that halt as out of
        // gas.
        match state.constrained_usize_checked(&mut self.cx, &size) {
            Some(Ok(size)) if size > executor.max_initcode_size => {
                state.return_data = SymReturnData::empty(&mut self.cx);
                return Ok(StepOutcome::ExceptionalHalt);
            }
            // A symbolic size that may exceed the limit reports incomplete. A size beyond the host
            // word runs out of gas before the limit check.
            None if executor.max_initcode_size < usize::MAX => {
                let mut over_limit = state.constraints.clone();
                over_limit.extend(
                    [(SymCmpOp::Ugt, executor.max_initcode_size), (SymCmpOp::Ule, usize::MAX)].map(
                        |(op, bound)| {
                            SymBoolExpr::cmp_word_const(&mut self.cx, op, &size, U256::from(bound))
                        },
                    ),
                );
                if self.is_sat_with_state(state, &over_limit)? {
                    return Err(SymbolicError::Unsupported(
                        "symbolic CREATE initcode size beyond the EIP-3860 limit",
                    ));
                }
            }
            _ => {}
        }
        if let Some(outcome) = self.guard_memory_range(executor, state, worklist, &offset, &size)? {
            return Ok(outcome);
        }

        let start = state.world.has_symbolic_address_aliases().then(|| state.clone());
        let value = state.stack.pop()?;
        let offset = state.stack.pop()?;
        let size = state.stack.pop()?;
        let size = match state.constrained_usize_checked(&mut self.cx, &size) {
            Some(Ok(size)) => BoundedCopySize::Concrete(size),
            Some(Err(_)) => {
                state.return_data = SymReturnData::empty(&mut self.cx);
                return Ok(StepOutcome::Revert);
            }
            None => {
                let max_limit = self.config.max_calldata_bytes as usize;
                let max_size = self.solver_upper_bound_usize(
                    state,
                    &size,
                    max_limit,
                    "symbolic CREATE initcode size",
                )?;
                BoundedCopySize::Symbolic { size, max_size }
            }
        };
        let salt =
            if matches!(kind, CreateKind::Create2) { Some(state.stack.pop()?) } else { None };

        size.expand_memory(&mut self.cx, &mut state.memory, offset.clone());

        // With `always_use_create_2_factory`, Forge sends a CREATE2 from a root frame, or from a
        // frame with a prank at its own depth, to the CREATE2 factory as a call, which this does
        // not model.
        if matches!(kind, CreateKind::Create2)
            && executor.always_use_create_2_factory
            && state.uses_create2_factory()
        {
            return Err(SymbolicError::Unsupported(
                "CREATE2 through the CREATE2 factory with `always_use_create_2_factory`",
            ));
        }

        // Like Forge, a prank sets the creator: the constructor's `msg.sender`, the account whose
        // nonce derives the address and increments, and the account that pays the value. The
        // CREATE consumes the pending prank, so a later prank can replace it.
        state.resolve_prank_addresses(
            &mut self.cx,
            executor,
            false,
            true,
            self.equivalence.is_some(),
        );
        let (creator, creator_word, callee_pranks) = state.prank_next_call(&mut self.cx, false);
        // The nonce and balance of a symbolic pranked creator would ignore the accounts it can
        // alias.
        if creator != state.address
            && state.constrained_word(&mut self.cx, &creator_word).map(word_to_address)
                != Some(creator)
        {
            return Err(SymbolicError::Unsupported("symbolic CREATE prank"));
        }

        // A create beyond the call depth limit fails before it increments the creator's
        // nonce or transfers value. Concrete Forge settles a pending revert cheatcode against
        // such a create differently from a joined create outcome, depending on its config.
        if state.at_call_depth_limit() {
            if state.expected_revert.is_some() || state.assume_no_revert_next_call.is_some() {
                return Err(SymbolicError::Unsupported(
                    "revert cheatcode on a CREATE beyond the call depth limit",
                ));
            }
            state.return_data = SymReturnData::empty(&mut self.cx);
            state.stack.push(SymExpr::zero(&mut self.cx))?;
            return Ok(StepOutcome::Continue);
        }

        let bytes = if let BoundedCopySize::Concrete(len) = &size
            && let Some(offset) = state.constrained_usize(&mut self.cx, &offset)
        {
            state.memory.read_bytes(&mut self.cx, offset, *len)
        } else {
            size.read_from_memory(&mut self.cx, state, offset)
        };
        let size = size.size_word(&mut self.cx);
        let initcode = SymCode::with_size_word(&mut self.cx, bytes, size);
        if let Some(start) = &start
            && self.fork_on_late_state(
                executor,
                start,
                worklist,
                &creator_word,
                &[AccountPart::Nonce],
            )
        {
            return Ok(StepOutcome::Forked);
        }
        let nonce = state.world.nonce(executor, creator)?;
        if !self.prepare_create_value_transfer(executor, state, worklist, creator, value.clone())? {
            return Ok(StepOutcome::Continue);
        }

        // EIP-2681: a creator nonce at `u64::MAX` fails the create after the balance check.
        if nonce == u64::MAX {
            self.fail_create_before_frame(executor, state)?;
            return Ok(StepOutcome::Continue);
        }

        // A create that fails before this point leaves no address behind.
        let (created_word, created) = match kind {
            CreateKind::Create => create_address_word(&mut self.cx, state, creator, nonce),
            CreateKind::Create2 => create2_address_word(
                &mut self.cx,
                state,
                creator,
                salt.expect("CREATE2 salt exists"),
                &initcode,
            )?,
        };

        if let Some(mut start) = start {
            // The value transfer above may have queued its failure.
            start.constraints.clone_from(&state.constraints);
            let parts = [AccountPart::Code, AccountPart::Nonce, AccountPart::Storage];
            if self.fork_on_late_state(executor, &start, worklist, &created_word, &parts) {
                return Ok(StepOutcome::Forked);
            }
        }

        let taken = state.world.has_unknown_code_or_nonce(
            &mut self.cx,
            executor,
            created_word.clone(),
            created,
        )?;
        state.link_account_constraints();

        let mut failure_world = state.world.clone();
        failure_world.increment_nonce(executor, creator)?;

        if failure_world.has_code_or_nonce(&mut self.cx, executor, created)? {
            state.world = failure_world;
            self.fail_create_before_frame(executor, state)?;
            return Ok(StepOutcome::Continue);
        }

        // An address collides with another account the run created only when the address words
        // are equal, which compares their preimages. Each collision fails on its own path, where
        // the address names the account already there.
        let collisions = failure_world.hashed_address_collisions(
            &mut self.cx,
            executor,
            &created_word,
            created,
            matches!(kind, CreateKind::Create).then_some(creator),
        )?;
        let mut failures = Vec::new();
        let mut collides = false;
        let mut success_constraints = state.constraints.clone();
        for (collision, account) in collisions {
            success_constraints.push(collision.clone().not(&mut self.cx));
            let mut failure = state.clone();
            failure.constraints.push(collision);
            if self.is_sat_with_state(state, &failure.constraints)? {
                // A creation succeeds at an account that holds only a balance or storage and keeps
                // it, which the created account does not model.
                if !failure_world.has_code_or_nonce(&mut self.cx, executor, account)? {
                    self.defer_incomplete(
                        "creation at an address that may already hold a balance or storage",
                    );
                    continue;
                }
                collides = true;
                failure.world = failure_world.clone();
                match failure.alias_collided_address(&created_word, account) {
                    Ok(()) => {
                        self.fail_create_before_frame(executor, &mut failure)?;
                        failures.push(failure);
                    }
                    // Only this collision path is beyond the model.
                    Err(SymbolicError::Unsupported(reason)) => self.defer_incomplete(reason),
                    Err(err) => return Err(err),
                }
            }
        }
        if collides && !self.is_sat_with_state(state, &success_constraints)? {
            // Every path collides, and a deferred one leaves nothing to continue.
            let Some(failure) = failures.pop() else { return Ok(StepOutcome::Forked) };
            *state = failure;
            worklist.extend(failures);
            return Ok(StepOutcome::Continue);
        }
        worklist.extend(failures);
        state.constraints = success_constraints;

        // In an equivalence check, the address may also have code or a nonce from before the run
        // or from a call into unknown code.
        let free = taken.clone().not(&mut self.cx);
        if let Some(constraints) = self.constraints_for_condition(state, taken)? {
            let mut failure = state.clone();
            failure.constraints = constraints;
            failure.world = failure_world.clone();
            self.fail_create_before_frame(executor, &mut failure)?;
            let Some(constraints) = self.constraints_for_condition(state, free)? else {
                *state = failure;
                return Ok(StepOutcome::Continue);
            };
            worklist.push_back(failure);
            state.constraints = constraints;
        }

        let calldata = SymBytes::empty(&mut self.cx);
        let calldata = SymCalldata::from_bytes(&mut self.cx, calldata);
        let mut frame =
            CallFrame::new(&mut self.cx, created, created, creator, value.clone(), false, calldata);
        frame.address_word = created_word.clone();
        frame.caller_word = creator_word;
        frame.is_constructor = true;
        // Isolation runs a CREATE, but not a CREATE2, as its own transaction.
        let isolated =
            matches!(kind, CreateKind::Create) && state.starts_isolated_transaction(executor);
        let mut child = state.child(frame);
        child.pranks = callee_pranks;
        state.share_cheatcode_access(executor, creator, &mut child);
        child.world = failure_world.clone();
        if isolated {
            child.world.start_isolated_transaction();
            child.call_depth_base = child.call_depth;
        }
        child.world.mark_current_transaction_created(&mut self.cx, executor, created)?;
        child.world.set_nonce(created, 1);
        child.world.transfer(&mut self.cx, executor, creator, created, value.clone(), false)?;
        self.log_transfer(executor, &mut child, creator, created, value)?;

        let outcomes = self.execute_external_call(executor, child, &initcode, used_paths)?;
        if outcomes.is_empty() {
            return Ok(StepOutcome::AssumeRejected);
        }

        let mut parents = VecDeque::with_capacity(outcomes.len());
        for mut outcome in outcomes {
            // Forge records a CREATE as the reverter only when it reverts, not when it halts, such
            // as on the runtime code checks below.
            let failed_callee =
                matches!(outcome.status, CallStatus::Revert).then(|| created_word.clone());
            let runtime = &outcome.state.frame.return_data;
            let spec_id = executor.spec_id;
            if matches!(outcome.status, CallStatus::Success)
                && (runtime_exceeds_code_size_limit(executor.max_code_size, spec_id, runtime)
                    || runtime_has_rejected_prefix(&mut self.cx, spec_id, runtime)?)
            {
                outcome.status = CallStatus::Revert;
                outcome.state.frame.return_data = SymReturnData::empty(&mut self.cx);
            }
            if !matches!(outcome.status, CallStatus::Success)
                && state.expected_revert.as_ref().is_some_and(ExpectedRevert::repeats_with_reverter)
            {
                return Err(SymbolicError::Unsupported(
                    "symbolic vm.expectRevert reverter count on CREATE",
                ));
            }
            // Like Forge's `create_end`, a CREATE leaves `vm.assumeNoRevert` for the next call.
            match self.join_call_outcome(
                executor,
                state,
                &failure_world,
                outcome,
                failed_callee.as_ref(),
                None,
            )? {
                JoinedCallOutcome::Failure(mut parent) => {
                    parent.return_data = SymReturnData::empty(&mut self.cx);
                    *state = parent;
                    return Ok(StepOutcome::Failure);
                }
                JoinedCallOutcome::ExceptionalHalt(mut parent) => {
                    parent.return_data = SymReturnData::empty(&mut self.cx);
                    parent.stack.push(SymExpr::zero(&mut self.cx))?;
                    parents.push_back(parent);
                }
                JoinedCallOutcome::ExpectedRevert(mut parent) => {
                    parent.return_data = SymReturnData::empty(&mut self.cx);
                    let address = address_word(DUMMY_CREATE_ADDRESS);
                    parent.stack.push(SymExpr::constant(&mut self.cx, address))?;
                    parents.push_back(parent);
                }
                JoinedCallOutcome::Success { mut parent, child, mut unmet_expected_revert } => {
                    // Like Forge's `create_end`, a CREATE settles a `vm.expectRevert` that
                    // internal mode leaves pending after a successful call.
                    if parent.expected_revert.take().is_some() {
                        unmet_expected_revert = Some("next call did not revert as expected");
                    }
                    parent.return_data = SymReturnData::empty(&mut self.cx);
                    let runtime = &child.frame.return_data;
                    parent.world = child.world;
                    if isolated {
                        parent.world.end_isolated_transaction(&failure_world);
                    }
                    if !parent.world.is_destroyed(created) {
                        parent.world.install_code(created, runtime.to_code(&mut self.cx)?);
                    }
                    // Under an unmet `vm.expectRevert`, the caller sees a failed CREATE, but the
                    // code stays deployed and `expectCreate` does not count it.
                    if let Some(reason) = unmet_expected_revert {
                        parent.return_data = error_string_return_data(&mut self.cx, reason);
                        parent.stack.push(SymExpr::zero(&mut self.cx))?;
                        parents.push_back(parent);
                    } else {
                        parent.stack.push(created_word.clone())?;
                        parents
                            .extend(self.observe_expected_create(parent, creator, kind, runtime)?);
                    }
                }
                JoinedCallOutcome::Revert { mut parent, child } => {
                    parent.return_data = child.frame.return_data;
                    parent.stack.push(SymExpr::zero(&mut self.cx))?;
                    parents.push_back(parent);
                }
            }
        }

        Ok(self.resume_parent_paths(state, worklist, parents))
    }

    pub(super) fn execute_external_call(
        &mut self,
        executor: &ExecutorView<'_>,
        initial: PathState,
        code: &SymCode,
        used_paths: usize,
    ) -> Result<Vec<CallOutcome>, SymbolicError> {
        // Nested frames must not leak `constrained_word` split recordings into an outer cheatcode.
        let saved_ite_split = self.cx.suspend_recording_concrete_ite_split();
        // Each nested frame recurses on the native stack, so grow it on demand.
        let result =
            stacker::maybe_grow(CALL_FRAME_STACK_RED_ZONE, CALL_FRAME_STACK_GROWTH, || {
                let mut worklist = VecDeque::from([initial]);
                let mut deferred_worklist = VecDeque::new();
                self.execute_call_path_batch(
                    executor,
                    code,
                    &mut worklist,
                    &mut deferred_worklist,
                    CallPathBudget::External(used_paths),
                )
            });
        self.cx.restore_recording_concrete_ite_split(saved_ite_split);
        result
    }

    /// Fails a CREATE before its frame runs, such as on an insufficient balance or an address
    /// collision.
    pub(super) fn fail_create_before_frame(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
    ) -> Result<(), SymbolicError> {
        state.return_data = self.create_failure_before_frame_data(executor, state)?;
        state.stack.push(SymExpr::zero(&mut self.cx))?;
        Ok(())
    }

    /// Returns the data a CREATE or `vm.deployCode` that fails before its frame runs returns.
    /// Like Forge's `create_end`, a pending `vm.expectRevert` is consumed with a depth error
    /// when no frame ran below the one that set it. Reports `Unsupported` where Forge would
    /// instead match the failure like a revert.
    pub(super) fn create_failure_before_frame_data(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
    ) -> Result<SymReturnData, SymbolicError> {
        Ok(match state.expected_revert.take() {
            None => SymReturnData::empty(&mut self.cx),
            // Here Forge's depth check is skipped or already passed, so it matches the failure
            // like a revert.
            Some(expected)
                if executor.internal_expect_revert
                    || expected.matched_any()
                    || expected.deeper_frame_ran() =>
            {
                return Err(SymbolicError::Unsupported(
                    "symbolic vm.expectRevert on CREATE that fails before running",
                ));
            }
            Some(_) => error_string_return_data(
                &mut self.cx,
                "call didn't revert at a lower depth than cheatcode call depth",
            ),
        })
    }
}

pub(super) fn runtime_exceeds_code_size_limit(
    max_code_size: usize,
    spec_id: SpecId,
    runtime: &SymReturnData,
) -> bool {
    spec_id >= SpecId::SPURIOUS_DRAGON
        && runtime.len_word.as_const().is_some()
        && runtime.len() > max_code_size
}

pub(super) fn runtime_has_rejected_prefix(
    cx: &mut SymCx,
    spec_id: SpecId,
    runtime: &SymReturnData,
) -> Result<bool, SymbolicError> {
    if spec_id < SpecId::LONDON || runtime.len() == 0 {
        return Ok(false);
    }
    let first_byte = runtime
        .byte(cx, 0)
        .as_const()
        .ok_or(SymbolicError::Unsupported("CREATE with symbolic runtime prefix not modeled"))?;
    Ok(first_byte == U256::from(0xef))
}
