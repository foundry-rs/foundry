use super::{cheatcodes::MAX_FREE_ADDRESS_ALIAS_CANDIDATES, *};
use alloy_sol_types::{SolType, sol_data};
use foundry_cheatcodes_spec::Vm::{VmCalls, labelCall};
use foundry_common::ErrorExt;
use foundry_evm_networks::{
    arbitrum::{ARB_BLOCK_NUMBER_SELECTOR, ARB_SYS_ADDRESS, is_arbitrum_chain},
    hyperevm::{is_hyperevm_chain, is_read_precompile},
};
use std::collections::BTreeSet;

impl SymbolicExecutor {
    pub(super) fn targets_cheatcode(&mut self, state: &PathState) -> bool {
        self.equivalence.is_none()
            && state.stack.peek(1).is_ok_and(|word| {
                let target = word.clone().address_operand(&mut self.cx);
                state
                    .constrained_word(&mut self.cx, &target)
                    .map(word_to_address)
                    .is_some_and(|to| to == CHEATCODE_ADDRESS || to == SYMBOLIC_VM_COMPAT_ADDRESS)
            })
    }

    pub(super) fn call(
        &mut self,
        executor: &ExecutorView<'_>,
        code: &SymCode,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        used_paths: usize,
        kind: CallKind,
    ) -> Result<StepOutcome, SymbolicError> {
        let target = state.stack.peek(1).ok().and_then(|word| {
            let target = word.clone().address_operand(&mut self.cx);
            state.constrained_word(&mut self.cx, &target).map(word_to_address)
        });
        let is_cheatcode_call = self.equivalence.is_none()
            && matches!(kind, CallKind::Call | CallKind::StaticCall)
            && match target {
                Some(CHEATCODE_ADDRESS) => true,
                Some(SYMBOLIC_VM_COMPAT_ADDRESS) => {
                    let input = if matches!(kind, CallKind::Call) { 3 } else { 2 };
                    let offset = state.stack.peek(input)?.clone();
                    let size = state.stack.peek(input + 1)?.clone();
                    let max_size = state.constrained_usize(&mut self.cx, &size);
                    // A selector that is not known stops the call below.
                    self.is_symbolic_vm_input(state, &offset, max_size.unwrap_or(usize::MAX))
                        .unwrap_or(false)
                }
                _ => false,
            };
        let delegates = matches!(kind, CallKind::DelegateCall);
        // Whether the frame's own caller set the prank decides who calls the delegate.
        if delegates && let Some(pranked) = state.next_call_prank_condition(&mut self.cx, delegates)
        {
            self.observe_caller(state);
            if state.constrained_bool(&mut self.cx, &pranked).is_none() {
                self.fork_current_step_on_condition(state, worklist, pranked);
                return Ok(StepOutcome::Forked);
            }
        }
        let parts = [AccountPart::Code, AccountPart::Storage];
        if !is_cheatcode_call
            && let Ok(target) = state.stack.peek(1).cloned()
            && self.fork_on_late_state(executor, state, worklist, &target, &parts)
        {
            return Ok(StepOutcome::Forked);
        }
        let pranked =
            !is_cheatcode_call && state.next_call_prank(&mut self.cx, delegates).is_some();
        let prank_writes = pranked.then(|| {
            (
                self.call_writes_pranked_caller(executor, state, kind),
                self.call_writes_pranked_origin(state),
            )
        });
        let free_write_targets = if is_cheatcode_call {
            self.cx.start_recording_concrete_ite_split();
            let result = self.free_address_write_targets(executor, state, kind, true, prank_writes);
            let recorded_split = self.cx.finish_recording_concrete_ite_split();
            if let Some(cond) = recorded_split
                && state.constrained_bool(&mut self.cx, &cond).is_none()
            {
                self.fork_current_step_on_condition(state, worklist, cond);
                return Ok(StepOutcome::Forked);
            }
            result?
        } else {
            self.free_address_write_targets(executor, state, kind, false, prank_writes)?
        };
        self.guard_free_address_words(state, &free_write_targets);
        let pre_call_state = (!state.function_mocks.is_empty()
            || !free_write_targets.is_empty()
            || !state.expected_calls.is_empty()
            || !state.call_mocks.is_empty())
        .then(|| state.clone());
        let call_pc = state.pc.saturating_sub(1);
        // A word the fork decides in place leaves the remaining words to decide.
        for (write_target, candidates) in &free_write_targets {
            if self.branch_free_address_write_if_needed(
                executor,
                state,
                worklist,
                pre_call_state.as_ref().expect("free address writes require pre-call state"),
                call_pc,
                write_target,
                candidates,
            )? {
                return Ok(StepOutcome::Forked);
            }
        }
        // The fork may have fixed a word.
        state.settle_fixed_addresses(&mut self.cx, executor)?;
        if let Some((writes_caller, writes_origin)) = prank_writes {
            let prank_pre_state = state.clone();
            self.cx.start_recording_concrete_ite_split();
            state.resolve_prank_addresses(
                &mut self.cx,
                executor,
                delegates,
                writes_caller,
                writes_origin,
            );
            if self.fork_on_recorded_split(Some(&prank_pre_state), worklist) {
                return Ok(StepOutcome::Forked);
            }
        }
        let cheatcode_pre_state = is_cheatcode_call.then(|| state.clone());
        let symbolic_call_pre_state = (!is_cheatcode_call
            && state.world.has_symbolic_address_aliases())
        .then(|| state.clone());

        let has_value = matches!(kind, CallKind::Call | CallKind::CallCode);
        let in_offset_idx = if has_value { 3 } else { 2 };
        let in_offset = state.stack.peek(in_offset_idx)?.clone();
        let in_size = state.stack.peek(in_offset_idx + 1)?.clone();
        let out_offset = state.stack.peek(in_offset_idx + 2)?.clone();
        let out_size = state.stack.peek(in_offset_idx + 3)?.clone();
        // evm2 rejects a value in a static frame before memory expands, so the memory guards cannot
        // drop that halt as out of gas.
        if state.is_static && matches!(kind, CallKind::Call) {
            let value = state.stack.peek(2)?.clone();
            self.ensure_gas_modeled(&value)?;
            let no_value = match state.constrained_word(&mut self.cx, &value) {
                Some(value) => SymBoolExpr::constant(&mut self.cx, value.is_zero()),
                None => SymBoolExpr::eq_word_const(&mut self.cx, &value, U256::ZERO),
            };
            if let Some(outcome) = self.apply_memory_access_guard(state, worklist, no_value)? {
                return Ok(outcome);
            }
        }
        if let Some(outcome) =
            self.guard_memory_range(executor, state, worklist, &in_offset, &in_size)?
        {
            return Ok(outcome);
        }
        if let Some(outcome) =
            self.guard_memory_range(executor, state, worklist, &out_offset, &out_size)?
        {
            return Ok(outcome);
        }

        let gas = state.stack.pop()?;
        // Before EIP-150 a limit above the gas that is left, such as the result of `GAS`, halts
        // the caller.
        let caps_gas = executor.spec_id >= SpecId::TANGERINE;
        if self.symbolic_gas() {
            // An equivalence check compares explicit limits as inputs of the call.
            if !caps_gas && !self.ignores_out_of_gas() && !self.has_explicit_gas_limit(&gas) {
                return Err(SymbolicError::Unsupported(
                    "call with all of the gas left before EIP-150 (pass --ignore-out-of-gas to \
                     ignore gas)",
                ));
            }
        } else if !caps_gas {
            self.ensure_no_gas_limit(&gas)?;
            return Err(SymbolicError::Unsupported("call with all of the gas left before EIP-150"));
        } else if state.expected_calls.iter().any(ExpectedCall::has_gas_filter) {
            // An expected gas limit needs the gas of each call.
            self.ensure_no_gas_limit(&gas)?;
        }
        let target = state.stack.pop()?;
        self.ensure_gas_modeled(&target)?;
        let target = target.address_operand(&mut self.cx);
        // A target the path fixes runs as that account. A guarded alias that holds state stands
        // for the fixed account, so it stays on the symbolic call path.
        let target = self.fixed_address_word(state, target)?;
        let target_address = state.world.resolve_address(&target);
        let value = match (kind, target_address) {
            (CallKind::Call, Some(to))
                if self.equivalence.is_none()
                    && (to == CHEATCODE_ADDRESS || to == SYMBOLIC_VM_COMPAT_ADDRESS) =>
            {
                let value = state.stack.pop()?;
                let value =
                    state.expect_constrained_word(&mut self.cx, value, "symbolic CALL value")?;
                SymExpr::constant(&mut self.cx, value)
            }
            (CallKind::Call | CallKind::CallCode, _) => state.stack.pop()?,
            (CallKind::StaticCall | CallKind::DelegateCall, _) => SymExpr::zero(&mut self.cx),
        };
        self.ensure_gas_modeled(&value)?;
        let Some((in_offset, in_size)) = self.pop_call_range(state, "symbolic CALL input size")?
        else {
            return Ok(StepOutcome::Revert);
        };
        let Some((out_offset, out_size)) =
            self.pop_call_range(state, "symbolic CALL output size")?
        else {
            return Ok(StepOutcome::Revert);
        };

        in_size.expand_memory(&mut self.cx, &mut state.memory, in_offset.clone());
        out_size.expand_memory(&mut self.cx, &mut state.memory, out_offset.clone());

        let call_input = in_size.read_from_memory(&mut self.cx, state, in_offset.clone());
        // Gas is not modeled, so calldata derived from `GAS` / `gasleft()` must fail closed instead
        // of handing the callee a fabricated gas value.
        if !self.symbolic_gas() && call_input.contains_gasleft(&mut self.cx) {
            return Err(SymbolicError::Unsupported("GAS/gasleft() not modeled"));
        }
        let call_input = in_size.calldata(&mut self.cx, call_input);

        if let Some(to) = target_address {
            let code_address = if self.function_mock_may_match(executor, state, to, &call_input)? {
                let callee = self.call_code_account(executor, state, to)?;
                let pre_call_state =
                    pre_call_state.as_ref().expect("function mocks require pre-call state");
                let conditions = self.function_mock_conditions(state, callee, &call_input);
                if self.branch_on_conditions(
                    state,
                    worklist,
                    pre_call_state,
                    call_pc,
                    conditions,
                )? {
                    return Ok(StepOutcome::Forked);
                }
                self.function_mock_target(executor, state, callee, &call_input)?.unwrap_or(to)
            } else {
                to
            };
            let has_call_hooks = !state.expected_calls.is_empty() || !state.call_mocks.is_empty();
            if has_call_hooks && state.constrained_word(&mut self.cx, &value).is_none() {
                let pre_call_state =
                    pre_call_state.as_ref().expect("call mocks require pre-call state");
                for candidate in
                    self.call_value_candidates(state, code_address, &gas, &call_input)?
                {
                    let eq = SymBoolExpr::eq_word_const(&mut self.cx, &value, candidate);
                    // Only a value that is not this candidate tries the next one.
                    match self.branch_on_condition(state, worklist, pre_call_state, call_pc, eq)? {
                        (true, true) => return Ok(StepOutcome::Forked),
                        (false, true) => {}
                        _ => break,
                    }
                }
            }
            let concrete_value = self.transfer_value(state, kind, &value);
            if has_call_hooks {
                let conditions = self.call_match_conditions(
                    state,
                    code_address,
                    concrete_value,
                    &gas,
                    &call_input,
                )?;
                let pre_call_state =
                    pre_call_state.as_ref().expect("call mocks require pre-call state");
                if self.branch_on_conditions(
                    state,
                    worklist,
                    pre_call_state,
                    call_pc,
                    conditions,
                )? {
                    return Ok(StepOutcome::Forked);
                }
            }
            return self.call_concrete_target(
                executor,
                code,
                state,
                worklist,
                used_paths,
                call_pc,
                kind,
                to,
                Some(target),
                cheatcode_pre_state.as_ref(),
                value,
                gas,
                in_offset,
                in_size,
                out_offset,
                out_size,
            );
        }

        self.call_symbolic_target(
            executor,
            code,
            state,
            worklist,
            used_paths,
            call_pc,
            kind,
            target,
            symbolic_call_pre_state.as_ref(),
            value,
            gas,
            in_offset,
            in_size,
            out_offset,
            out_size,
        )
    }

    /// Pops the offset and size of a CALL memory range, or returns `None` when the size does not
    /// fit a `usize`, which reverts the call.
    fn pop_call_range(
        &mut self,
        state: &mut PathState,
        reason: &'static str,
    ) -> Result<Option<(SymExpr, BoundedCopySize)>, SymbolicError> {
        let offset = state.stack.pop()?;
        self.ensure_gas_modeled(&offset)?;
        let size = state.stack.pop()?;
        self.ensure_gas_modeled(&size)?;
        let size = match state.constrained_usize_checked(&mut self.cx, &size) {
            Some(Ok(size)) => BoundedCopySize::Concrete(size),
            Some(Err(_)) => return Ok(None),
            None if self.config.unbounded_dynamic_lengths
                || state.memory.has_symbolic_len_writes() =>
            {
                BoundedCopySize::UnboundedSymbolic(size)
            }
            None => {
                let max_limit = self.config.max_calldata_bytes as usize;
                let max_size = self.solver_upper_bound_usize(state, &size, max_limit, reason)?;
                BoundedCopySize::Symbolic { size, max_size }
            }
        };
        Ok(Some((offset, size)))
    }

    /// Finishes recording address alias and concrete ITE splits and, when one was recorded,
    /// forks the current step from `pre_state` on it. Returns whether it forked.
    fn fork_on_recorded_split(
        &mut self,
        pre_state: Option<&PathState>,
        worklist: &mut VecDeque<PathState>,
    ) -> bool {
        let recorded_alias_split = self.cx.finish_recording_address_alias_split();
        let recorded_split = self.cx.finish_recording_concrete_ite_split();
        let Some(pre_state) = pre_state else { return false };
        if let Some((canonical, existing_words)) = recorded_alias_split {
            self.fork_current_step_on_address_aliases(
                pre_state,
                worklist,
                canonical,
                existing_words,
            );
            return true;
        }
        if let Some(cond) = recorded_split
            && pre_state.constrained_bool(&mut self.cx, &cond).is_none()
        {
            self.fork_current_step_on_condition(pre_state, worklist, cond);
            return true;
        }
        false
    }

    /// Branches the call on each condition in turn, as [`Self::branch_on_condition`] does,
    /// returning whether it forked.
    fn branch_on_conditions(
        &mut self,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        pre_call_state: &PathState,
        call_pc: usize,
        conditions: Vec<SymBoolExpr>,
    ) -> Result<bool, SymbolicError> {
        for condition in conditions {
            if self.branch_on_condition(state, worklist, pre_call_state, call_pc, condition)?
                == (true, true)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Constrains `state` to the one feasible side of `condition`, or queues both sides of the
    /// call from `pre_call_state` when both are feasible. Returns whether the match and the
    /// mismatch are feasible.
    fn branch_on_condition(
        &mut self,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        pre_call_state: &PathState,
        call_pc: usize,
        condition: SymBoolExpr,
    ) -> Result<(bool, bool), SymbolicError> {
        let (match_constraints, match_sat) =
            self.constraints_with_condition(state, condition.clone())?;
        let mismatch_condition = condition.not(&mut self.cx);
        let (mismatch_constraints, mismatch_sat) =
            self.constraints_with_condition(state, mismatch_condition)?;
        match (match_sat, mismatch_sat) {
            (true, true) => {
                for constraints in [match_constraints, mismatch_constraints] {
                    let mut branch = pre_call_state.clone();
                    branch.pc = call_pc;
                    branch.constraints = constraints;
                    worklist.push_back(branch);
                }
            }
            (true, false) => state.constraints = match_constraints,
            (false, true) => state.constraints = mismatch_constraints,
            (false, false) => {}
        }
        Ok((match_sat, mismatch_sat))
    }

    /// Counts a call for the `vm.expectCall` expectations it matches. Returns whether the path goes
    /// on: a test call that exceeds an exact count fails, while a sequence call reverts at its end.
    fn observe_expected_call(
        &mut self,
        state: &mut PathState,
        callee: Address,
        value: Option<U256>,
        gas: &SymExpr,
        calldata: &SymCalldata,
    ) -> Result<bool, SymbolicError> {
        // Forge drops the expectations of a storage hook callback with it, without checking them.
        if state.expected_calls.is_empty() || state.storage_hook_active {
            return Ok(true);
        }
        // Like Forge, the call counts for every expectation it matches.
        let mut observed = true;
        let mut matched = Vec::<ExpectedCall>::new();
        for mut expected in std::mem::take(&mut state.expected_calls) {
            if let Some(constraints) = self
                .expected_call_match_constraints(state, &expected, callee, value, gas, calldata)?
            {
                state.constraints = constraints;
                observed &= expected.observe();
                // A call that matches two expectations with data of the same length shows that both
                // have the same callee and data, which Forge registers as one.
                if let Some(first) =
                    matched.iter().find(|first| first.data.len() == expected.data.len())
                {
                    expected.callee = first.callee.clone();
                    expected.data = first.data.clone();
                    register_expected_call(&mut state.expected_calls, &mut self.cx, expected);
                    continue;
                }
                matched.push(expected.clone());
            }
            state.expected_calls.push(expected);
        }
        Ok(observed || state.root_calldata.is_none())
    }

    fn take_call_mock(
        &mut self,
        state: &mut PathState,
        callee: Address,
        value: Option<U256>,
        calldata: &SymCalldata,
    ) -> Result<Option<(SymReturnData, bool)>, SymbolicError> {
        let Some((idx, constraints)) = self.select_call_mock(state, callee, value, calldata)?
        else {
            return Ok(None);
        };
        state.constraints = constraints;
        Ok(state.call_mocks[idx].next_outcome())
    }

    /// Selects the most specific `vm.mockCall` matching this call, the latest of equally specific
    /// ones, with the constraints of the match, before deciding whether it answers the call, as
    /// Forge does.
    fn select_call_mock(
        &mut self,
        state: &PathState,
        callee: Address,
        value: Option<U256>,
        calldata: &SymCalldata,
    ) -> Result<Option<(usize, Vec<SymBoolExpr>)>, SymbolicError> {
        let mut best = None;
        for (idx, mock) in state.call_mocks.iter().enumerate() {
            if let Some(constraints) =
                self.call_mock_match_constraints(state, mock, callee, value, calldata)?
                && best
                    .as_ref()
                    .is_none_or(|(_, best_specificity, _)| mock.specificity() >= *best_specificity)
            {
                best = Some((idx, mock.specificity(), constraints));
            }
        }
        Ok(best.map(|(idx, _, constraints)| (idx, constraints)))
    }

    /// Returns whether a `vm.mockCall` answers this call.
    fn has_call_mock(
        &mut self,
        state: &PathState,
        callee: Address,
        value: &SymExpr,
        calldata: &SymCalldata,
    ) -> Result<bool, SymbolicError> {
        let value = state.constrained_word(&mut self.cx, value);
        Ok(self
            .select_call_mock(state, callee, value, calldata)?
            .is_some_and(|(idx, _)| state.call_mocks[idx].answers()))
    }

    /// Returns the value that `vm.mockCall` and `vm.expectCall` value filters match. Like Forge's
    /// `CallInputs::transfer_value`, a DELEGATECALL has none.
    fn transfer_value(
        &mut self,
        state: &PathState,
        kind: CallKind,
        value: &SymExpr,
    ) -> Option<U256> {
        if matches!(kind, CallKind::DelegateCall) {
            return None;
        }
        state.constrained_word(&mut self.cx, value)
    }

    fn function_mock_target(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        callee: Address,
        calldata: &SymCalldata,
    ) -> Result<Option<Address>, SymbolicError> {
        for idx in function_mock_order(state) {
            if let Some(condition) = state.function_mocks[idx].match_condition(
                &mut self.cx,
                &state.world,
                callee,
                calldata,
            ) && let Some(constraints) = self.constraints_for_condition(state, condition)?
            {
                state.constraints = constraints;
                // The code would log, revert, and create contracts as the representative account.
                if state.world.stands_for_free_address(callee) {
                    self.defer_incomplete("symbolic vm.mockFunction callee");
                }
                let target = state.function_mocks[idx].target();
                self.ensure_own_code(
                    executor,
                    state,
                    target,
                    "vm.mockFunction target whose code a symbolic address may hold",
                )?;
                return Ok(Some(target));
            }
        }
        Ok(None)
    }

    /// Returns the account whose code `vm.mockFunction` runs for a call to `to` with `calldata`.
    fn function_mock(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        to: Address,
        calldata: &SymCalldata,
    ) -> Result<Option<Address>, SymbolicError> {
        if !self.function_mock_may_match(executor, state, to, calldata)? {
            return Ok(None);
        }
        let callee = self.call_code_account(executor, state, to)?;
        self.function_mock_target(executor, state, callee, calldata)
    }

    /// Whether a function mock can match a call to `to` with `calldata` on this path, so its key,
    /// the call's code address, is needed.
    fn function_mock_may_match(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        to: Address,
        calldata: &SymCalldata,
    ) -> Result<bool, SymbolicError> {
        if state.function_mocks.is_empty() {
            return Ok(false);
        }
        let code_address = self.call_code_address(executor, state, to)?;
        for idx in 0..state.function_mocks.len() {
            if let Some(condition) = state.function_mocks[idx].code_match_condition(
                &mut self.cx,
                &state.world,
                &code_address,
                calldata,
            ) && self.constraints_with_condition(state, condition)?.1
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Returns the code address of a call to `to`, which `vm.mockFunction` is keyed by: the
    /// delegate of an EIP-7702 delegated `to`, as in evm2, which may be symbolic, or `to` itself.
    fn call_code_address(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        to: Address,
    ) -> Result<SymExpr, SymbolicError> {
        if executor.eip7702_delegations
            && let Some(delegate) =
                state.world.extcode(&mut self.cx, executor, to)?.eip7702_delegate(&mut self.cx)?
        {
            let delegate = delegate.right_aligned_word(&mut self.cx, 0, 20);
            if let Some(address) = delegate.as_const() {
                self.ensure_own_code(
                    executor,
                    state,
                    word_to_address(address),
                    "EIP-7702 delegation to an account whose code a symbolic address may hold",
                )?;
            }
            return Ok(delegate);
        }
        Ok(SymExpr::constant(&mut self.cx, address_word(to)))
    }

    /// Fails with `reason` where the run may have written code through a symbolic address that
    /// names `account` before it came to know the account, or created a contract there. A call that
    /// runs the code of another account than its target finds out too late to fork on it.
    fn ensure_own_code(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &PathState,
        account: Address,
        reason: &'static str,
    ) -> Result<(), SymbolicError> {
        let word = state.world.word_for_address(&mut self.cx, account);
        let named = state.late_state_condition(&mut self.cx, executor, &word, &[AccountPart::Code]);
        let created = state.created_contract_word(&mut self.cx, &word);
        if named.is_some() || created.is_some_and(|created| created != word) {
            return Err(SymbolicError::Unsupported(reason));
        }
        Ok(())
    }

    /// Returns the code address of a call to `to`, whose code runs unless a mock redirects it.
    pub(super) fn call_code_account(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        to: Address,
    ) -> Result<Address, SymbolicError> {
        let address = self.call_code_address(executor, state, to)?;
        address
            .as_const()
            .map(word_to_address)
            .ok_or(SymbolicError::Unsupported("symbolic EIP-7702 delegation"))
    }

    fn expected_call_match_constraints(
        &mut self,
        state: &PathState,
        expected: &ExpectedCall,
        callee: Address,
        value: Option<U256>,
        gas: &SymExpr,
        calldata: &SymCalldata,
    ) -> Result<Option<Vec<SymBoolExpr>>, SymbolicError> {
        match expected.match_condition(&mut self.cx, &state.world, callee, value, gas, calldata)? {
            Some(condition) => self.constraints_for_condition(state, condition),
            None => Ok(None),
        }
    }

    fn call_mock_match_constraints(
        &mut self,
        state: &PathState,
        mock: &CallMock,
        callee: Address,
        value: Option<U256>,
        calldata: &SymCalldata,
    ) -> Result<Option<Vec<SymBoolExpr>>, SymbolicError> {
        match mock.match_condition(&mut self.cx, &state.world, callee, value, calldata) {
            Some(condition) => self.constraints_for_condition(state, condition),
            None => Ok(None),
        }
    }

    /// Returns whether `expected_revert_matches` holds.
    pub(super) fn expected_revert_matches(
        &mut self,
        state: &mut PathState,
        expected: &ExpectedRevert,
        reverter: Option<&SymExpr>,
        return_data: &SymReturnData,
    ) -> Result<bool, SymbolicError> {
        let Some(condition) = expected.match_condition(&mut self.cx, reverter, return_data) else {
            return Ok(false);
        };

        let (match_constraints, match_sat) =
            self.constraints_with_condition(state, condition.clone())?;
        if !match_sat {
            return Ok(false);
        }

        let mismatch_condition = condition.not(&mut self.cx);
        let (mismatch_constraints, mismatch_sat) =
            self.constraints_with_condition(state, mismatch_condition)?;
        if mismatch_sat {
            state.constraints = mismatch_constraints;
            return Ok(false);
        }

        state.constraints = match_constraints;
        Ok(true)
    }

    /// Returns the data of the `CheatcodeError` that Forge reverts with when a call that ends with
    /// `status` and `return_data` does not meet `expected`, or `None` when it does. The error is
    /// `Unsupported` when the data depends on symbolic values.
    pub(super) fn expected_revert_mismatch_data(
        &mut self,
        executor: &ExecutorView<'_>,
        expected: &ExpectedRevert,
        reverter: Option<&SymExpr>,
        status: InstrStop,
        return_data: &SymReturnData,
    ) -> Result<Option<SymReturnData>, SymbolicError> {
        if return_data.len_word.as_const().is_none() {
            return Err(SymbolicError::Unsupported(EXPECT_REVERT_MISMATCH_REASON));
        }
        let retdata =
            return_data.read_concrete(&mut self.cx, EXPECT_REVERT_MISMATCH_REASON)?.into();
        let no_contracts = None;
        let known_contracts =
            executor.cheatcodes.map_or(&no_contracts, |cheats| &cheats.config.available_artifacts);
        let error = expected
            .mismatch_error(reverter, status, &retdata, known_contracts)
            .ok_or(SymbolicError::Unsupported(EXPECT_REVERT_MISMATCH_REASON))?;
        Ok(error.map(|error| SymReturnData::from_concrete_bytes(&mut self.cx, error.abi_encode())))
    }

    /// Returns a concrete call input that Forge's console decodes or rejects like `input`, which
    /// is `size` bytes long.
    ///
    /// The console rejects an unknown selector whatever follows it. Symbolic arguments of a known
    /// function are assumed to be encoded correctly, so zeros stand for their symbolic bytes, which
    /// decode unless the input is too short for the function. Zeros stand for all arguments of an
    /// input with an unbounded length.
    fn concrete_console_input(
        &mut self,
        state: &mut PathState,
        input: &SymBytes,
        size: &BoundedCopySize,
    ) -> Result<Vec<u8>, SymbolicError> {
        let mut concrete = match input.concrete_bytes(&mut self.cx, "symbolic console input") {
            Ok(input) => input,
            // The decoder below cannot read a buffer without a bound, so only its selector counts.
            Err(_) if input.has_symbolic_len() => {
                let selector = input.right_aligned_word(&mut self.cx, 0, 4);
                let Some(selector) = self.constrained_word_with_solver(state, &selector)? else {
                    return Err(SymbolicError::Unsupported("symbolic console selector"));
                };
                let mut concrete = vec![0; 4 + MAX_CONSOLE_ARGS * 32];
                concrete[..4].copy_from_slice(&selector.to_be_bytes::<32>()[28..]);
                concrete
            }
            Err(_) => {
                // The size decides below how much of the input the console sees.
                let input = input.without_size();
                let selector = input.right_aligned_word(&mut self.cx, 0, 4);
                let selector = match self.constrained_word_with_solver(state, &selector)? {
                    Some(selector) => selector,
                    None => {
                        // Few selectors name a console function, so the path follows the revert.
                        // Zero names none.
                        self.defer_incomplete("symbolic console selector");
                        U256::ZERO
                    }
                };
                let mut concrete = Vec::with_capacity(input.len());
                for offset in 0..input.len() {
                    let byte = input.byte(&mut self.cx, offset);
                    let mut known = byte.as_const();
                    // Solidity copies the input with its size before the call, so a byte can be
                    // constant only where the console sees it.
                    if let BoundedCopySize::Symbolic { size, .. } = size
                        && known.is_none()
                    {
                        let offset = SymExpr::constant(&mut self.cx, U256::from(offset));
                        let seen =
                            SymBoolExpr::cmp(&mut self.cx, SymCmpOp::Ult, offset, size.clone());
                        if let Some(constraints) = self.constraints_for_condition(state, seen)? {
                            let mut seen = state.clone();
                            seen.constraints = constraints;
                            known = self.constrained_word_with_solver(&seen, &byte)?;
                        }
                    }
                    concrete.push(known.map_or(0, |byte| byte.to::<u8>()));
                }
                for (byte, selector) in concrete.iter_mut().zip(&selector.to_be_bytes::<32>()[28..])
                {
                    *byte = *selector;
                }
                concrete
            }
        };
        // `input` is padded up to the bound of a symbolic size. The console accepts it from the
        // shortest size that it decodes, and the path follows the revert of a shorter one.
        if let BoundedCopySize::Symbolic { size, .. } | BoundedCopySize::UnboundedSymbolic(size) =
            size
            && let Some(min_size) = (0..=concrete.len())
                .find(|&size| console::hh::ConsoleCalls::abi_decode(&concrete[..size]).is_ok())
        {
            let short = SymBoolExpr::cmp_word_const(
                &mut self.cx,
                SymCmpOp::Ult,
                size,
                U256::from(min_size),
            );
            if let Some(constraints) = self.constraints_for_condition(state, short)? {
                self.defer_incomplete("symbolic console input size");
                state.constraints = constraints;
                concrete.truncate(min_size - 1);
            }
        }
        Ok(concrete)
    }

    /// Finishes a call that runs no callee code, such as a mock, a precompile, an account without
    /// code or a failed value transfer, applying a pending `vm.expectRevert` as Forge's
    /// `call_end` does. Like `join_call_outcome`, a mismatch reverts with an error that the caller
    /// can catch, or fails the path when that error is not modeled.
    ///
    /// Like `join_call_outcome`, a revert under `vm.assumeNoRevert` skips `vm.expectRevert`, and
    /// a matching revert returns `FOUNDRY::ASSUME`.
    #[expect(clippy::too_many_arguments)]
    fn finish_codeless_call(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        kind: CallKind,
        status: CallStatus,
        mut return_data: SymReturnData,
        reverter: Address,
        out_offset: SymExpr,
        out_size: &BoundedCopySize,
    ) -> Result<StepOutcome, SymbolicError> {
        let mut success = status == CallStatus::Success;
        // Like Forge, a call that does not revert checks a pending `vm.expectEmit` unless
        // `vm.expectRevert` handles it.
        let unmet_expected_emit = !matches!(status, CallStatus::Revert)
            && (state.expected_revert.is_none() || (success && executor.internal_expect_revert))
            && state.check_expected_emit_after_call(kind);
        let assumption = state.assume_no_revert_next_call.take();
        let assumed_revert = status == CallStatus::Revert && assumption.is_some();
        let reverter_word = state.world.word_for_address(&mut self.cx, reverter);
        if status == CallStatus::Revert {
            state.first_reverted_callee.get_or_insert_with(|| reverter_word.clone());
            state.reverter.get_or_insert(reverter);
        }
        if let Some(assumption) = &assumption
            && assumed_revert
            && self.assume_no_revert_matches(
                state,
                assumption,
                assumption.reverted_by.as_ref().unwrap_or(&reverter_word),
                &return_data,
            )?
        {
            return_data = SymReturnData::from_concrete_bytes(&mut self.cx, MAGIC_ASSUME.to_vec());
        }
        // The call ran a frame deeper, so a revert of the caller can meet its expectation.
        if assumed_revert && let Some(expected) = &mut state.expected_revert {
            expected.mark_deeper_frame_ran();
        }
        // Like Forge, internal `expectRevert` mode keeps waiting after a successful call.
        if !assumed_revert
            && let Some(mut expected) = state.expected_revert.clone()
            && !(success && executor.internal_expect_revert)
        {
            if success {
                state.expected_revert = None;
                return_data =
                    error_string_return_data(&mut self.cx, "next call did not revert as expected");
                success = false;
            } else {
                // Like Forge, the reverter is the first call that failed since `vm.expectRevert`,
                // which is this call unless an earlier one failed.
                let callee = Some(&reverter_word);
                let first_failed_callee = state.first_failed_callee.clone();
                let reverter =
                    expected.reverted_by(callee, first_failed_callee.as_ref().or(callee));
                success = self.expected_revert_matches(state, &expected, reverter, &return_data)?;
                if success {
                    let done = expected.consume_one();
                    state.expected_revert = (!done).then_some(expected);
                    return_data = SymReturnData::from_concrete_bytes(
                        &mut self.cx,
                        DUMMY_CALL_OUTPUT.to_vec(),
                    );
                } else if status == CallStatus::Revert
                    // Forge describes empty data by how the call failed, which is not known here.
                    && !return_data.len_word.as_const().is_some_and(|len| len.is_zero())
                    && let Ok(Some(error)) = self.expected_revert_mismatch_data(
                        executor,
                        &expected,
                        reverter,
                        InstrStop::Revert,
                        &return_data,
                    )
                {
                    state.expected_revert = None;
                    state.expected_revert_failed = true;
                    return_data = error;
                } else if self.fuzz_reverter_ignored(executor, state) {
                    state.expected_revert = None;
                } else {
                    return Ok(StepOutcome::Failure);
                }
            }
        } else if !success && !assumed_revert {
            // Like Forge, a failure not consumed here can be the reverter of a pending
            // `vm.expectRevert`.
            state.first_failed_callee.get_or_insert(reverter_word);
        }
        // Like Forge, the failure is a bare string; `classify_revert` reads it from the pending
        // expectation when the revert reaches the top frame.
        if unmet_expected_emit {
            success = false;
            return_data = self.unmet_expected_emit_return_data();
        }
        state.return_data = return_data;
        state.copy_call_output_offset(&mut self.cx, out_offset, out_size)?;
        let success = SymExpr::constant(&mut self.cx, U256::from(success));
        state.stack.push(success)?;
        Ok(StepOutcome::Continue)
    }

    /// Returns whether a revert matches `vm.assumeNoRevert`, or `Unsupported` when both outcomes
    /// are feasible.
    pub(super) fn assume_no_revert_matches(
        &mut self,
        state: &PathState,
        assumption: &AssumeNoRevert,
        reverter: &SymExpr,
        return_data: &SymReturnData,
    ) -> Result<bool, SymbolicError> {
        let Some(filters) = &assumption.filters else {
            return Ok(true);
        };

        let conditions = filters
            .iter()
            .filter_map(|filter| filter.match_condition(&mut self.cx, Some(reverter), return_data))
            .collect::<Vec<_>>();
        if conditions.is_empty() {
            return Ok(false);
        }

        let condition = SymBoolExpr::or(&mut self.cx, conditions);
        let (_, match_sat) = self.constraints_with_condition(state, condition.clone())?;
        if !match_sat {
            return Ok(false);
        }

        let mismatch_condition = condition.not(&mut self.cx);
        let (_, mismatch_sat) = self.constraints_with_condition(state, mismatch_condition)?;
        if mismatch_sat {
            return Err(SymbolicError::Unsupported("ambiguous symbolic vm.assumeNoRevert match"));
        }

        Ok(true)
    }

    pub(super) fn constraints_for_condition(
        &mut self,
        state: &PathState,
        condition: SymBoolExpr,
    ) -> Result<Option<Vec<SymBoolExpr>>, SymbolicError> {
        let (constraints, sat) = self.constraints_with_condition(state, condition)?;
        Ok(sat.then_some(constraints))
    }

    pub(super) fn constraints_with_condition(
        &mut self,
        state: &PathState,
        condition: SymBoolExpr,
    ) -> Result<(Vec<SymBoolExpr>, bool), SymbolicError> {
        match condition.as_const() {
            Some(sat) => Ok((state.constraints.clone(), sat)),
            None => {
                let mut constraints = state.constraints.clone();
                constraints.push(condition);
                let sat = self.is_sat_with_state(state, &constraints)?;
                Ok((constraints, sat))
            }
        }
    }

    /// Runs `op` as [`Self::step`] does, drops `state` if it needs something that is not modeled,
    /// and applies `symbolic.loop` to the paths that `op` leaves, which are `state`, if it
    /// continues, and those it queued.
    pub(super) fn bounded_step(
        &mut self,
        executor: &ExecutorView<'_>,
        code: &SymCode,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        used_paths: usize,
        op: u8,
    ) -> Result<StepOutcome, SymbolicError> {
        let pc = state.pc;
        if self.config.loop_bound.is_some() && op == opcode::JUMPDEST {
            // A path that passes a place again on its way forward is still in the same iteration.
            let visit = (state.depth, state.loops.forks.len());
            state.loops.passed.entry(state.place(code)).or_insert(visit);
        }
        let queued = worklist.len();
        let outcome = match self.step(executor, code, state, worklist, used_paths, op) {
            Err(SymbolicError::Unsupported(reason)) => {
                // Nothing is missing if the path turns out to be infeasible.
                if self.deferred_path_is_feasible(state)?
                    && self.base_reads_agree(executor, state)?
                {
                    self.drop_unsupported_path(reason)?;
                }
                StepOutcome::AssumeRejected
            }
            outcome => outcome?,
        };
        self.defer_missed_created_address();
        let Some(bound) = self.config.loop_bound else { return Ok(outcome) };

        // A branch that can go only one way, such as an overflow check that never fails, unrolls
        // no loop, so the queued paths are checked now instead of when they are explored.
        let mut paths = Vec::new();
        for mut path in worklist.split_off(queued) {
            if path.take_deferred_feasibility_check() {
                match self.branch_feasibility_with_state(&mut path) {
                    Ok(BranchFeasibility::Sat) => {}
                    Ok(BranchFeasibility::Unsat) => continue,
                    Ok(BranchFeasibility::NeedsSolver) => path.defer_feasibility_check(),
                    Err(SymbolicError::SolverUnknown) => {
                        self.defer_solver_unknown();
                        continue;
                    }
                    Err(err) => return Err(err),
                }
            }
            paths.push(path);
        }
        let continues = matches!(outcome, StepOutcome::Continue);
        // The path that a `vm.assume` rejects continues with its check still deferred, only to be
        // dropped.
        let continued = usize::from(continues && !state.has_deferred_feasibility_check());
        let fork = (paths.len() + continued > 1).then(|| {
            let undecided = paths
                .iter()
                .filter(|path| path.has_deferred_feasibility_check())
                .map(|path| path.constraints.clone())
                .collect::<Vec<_>>();
            let feasible = paths.len() + continued - undecided.len();
            Arc::new(Mutex::new(ForkCoverage::new(feasible, undecided)))
        });
        for mut path in paths {
            path.loops.forks.extend(fork.clone());
            if self.take_loop_jump(&mut path, code, pc, bound)? {
                worklist.push_back(path);
            }
        }
        if continues {
            state.loops.forks.extend(fork);
            if !self.take_loop_jump(state, code, pc, bound)? {
                return Ok(StepOutcome::AssumeRejected);
            }
        }
        Ok(outcome)
    }

    /// Returns whether a path may go on after a step at `source_pc`, which it may not when it
    /// repeated a loop more than `bound` times, and records the forks in the loop of a path that
    /// may not.
    fn take_loop_jump(
        &mut self,
        state: &mut PathState,
        code: &SymCode,
        source_pc: usize,
        bound: u32,
    ) -> Result<bool, SymbolicError> {
        if state.pc >= source_pc {
            return Ok(true);
        }
        let place = state.place(code);
        let key = PathState::loop_key(&place);
        let loops = &mut state.loops;
        let forks = loops.forks.len();
        // A jump back repeats a loop if the path passed its destination in the current iterations
        // of the loops around it. A call, which leaves the address after it on the stack, is
        // recursive if one of its callers, whose places are prefixes of this one, passed the
        // destination. Other jumps back reach code that only lies earlier, such as a function, its
        // caller, or the place where the arms of a branch meet. A loop condition makes them once
        // more than the loop body, so counting them would drop a path that leaves the loop after
        // `bound` iterations.
        let shortest = if key[1..].contains(&(source_pc + 1)) { 1 } else { place.len() };
        let passed = (shortest..=place.len())
            .filter_map(|len| Some((len, *loops.passed.get(&place[..len])?)))
            .collect::<Vec<_>>();
        // The next iteration passes the places after the destination again.
        if let Some(index) = loops.passed.get_index_of(&place) {
            loops.passed.truncate(index);
        }
        loops.passed.insert(place.clone(), (state.depth, forks));
        let (Some(&(outermost, (outermost_step, _))), Some(&(len, (first_step, last_forks)))) =
            (passed.first(), passed.last())
        else {
            return Ok(true);
        };

        let mut jumps = loops.jumps.remove(&key).unwrap_or_else(|| LoopJumps {
            first_step,
            recursion: (len < place.len())
                .then(|| (PathState::loop_key(&place[..outermost]), outermost_step)),
            first_forks: last_forks..forks,
            ..Default::default()
        });
        // An iteration in which the path did not fork, as in a loop with a constant number of
        // iterations, adds no paths to bound.
        if last_forks != forks {
            jumps.counted.push(last_forks..forks);
            if jumps.counted.len() > bound as usize {
                // The solver may not have decided every arm yet, and the path did not fork where
                // the other arm is infeasible. Only a path that the bound may drop asks, as such
                // arms often need hard arithmetic.
                let mut counted = Vec::with_capacity(jumps.counted.len());
                for iteration in jumps.counted {
                    if self.any_forked(state, &state.loops.forks[iteration.clone()])? {
                        counted.push(iteration);
                    }
                }
                jumps.counted = counted;
            }
            if jumps.counted.len() > bound as usize {
                let first_step = jumps.first_step;
                let first_forks = jumps.first_forks.len();
                let forks = state.loops.forks[jumps.first_forks.start..].to_vec();
                let mut ran = state.loops.arms.clone();
                for merged in &state.loops.merged_arms {
                    ran.extend(&merged.arms);
                }
                let [arms, tried_arms] = [&ran, &state.loops.tried_arms].map(|arms| {
                    let mut arms = arms.since(first_step);
                    arms.retain(|&(_, start)| !code.only_reverts(&mut self.cx, start));
                    arms.into_iter().map(|(arm, _)| arm).collect()
                });
                state.loops.jumps.insert(key.clone(), jumps);
                let recursions = state.loops.recursions();
                // A call that via-IR makes as a tail call repeats the addresses of its caller, so
                // only the other calls show that the loop is a recursion.
                let outermost_step = recursions
                    .iter()
                    .filter(|recursion| key.starts_with(&recursion.outermost))
                    .map(|recursion| recursion.first_step)
                    .fold(first_step, usize::min);
                self.cut_loops.push(CutLoop {
                    forks,
                    first_forks,
                    first_step,
                    outermost_step,
                    recursions,
                    arms,
                    tried_arms,
                });
                if let Some(ctx) = &mut self.summary_extraction {
                    ctx.loop_truncated = true;
                }
                if self.config.unbounded && self.deferred_path_is_feasible(state)? {
                    self.defer_incomplete("loop bound exceeded in unbounded proof mode");
                }
                return Ok(false);
            }
        }
        jumps.total += 1;
        if jumps.total > bound {
            jumps.forks_past_bound = forks;
        }
        state.loops.jumps.insert(key, jumps);
        Ok(true)
    }

    /// Returns whether more than one arm of any of the `forks` of a path is feasible, which asks
    /// the solver about arms that it has not decided yet.
    fn any_forked(
        &mut self,
        state: &PathState,
        forks: &[Arc<Mutex<ForkCoverage>>],
    ) -> Result<bool, SymbolicError> {
        for fork in forks {
            loop {
                let mut arms = fork.lock().unwrap();
                if arms.feasible > 1 {
                    return Ok(true);
                }
                let Some(constraints) = arms.undecided.pop() else { break };
                drop(arms);
                let feasible = self.loop_check(|this| this.is_sat_with_state(state, &constraints));
                let feasible = match feasible {
                    // Counts as a fork, so that the bound still ends the loop.
                    Err(SymbolicError::SolverUnknown) => {
                        self.defer_solver_unknown();
                        true
                    }
                    feasible => feasible?,
                };
                fork.lock().unwrap().feasible += usize::from(feasible);
            }
        }
        Ok(false)
    }

    /// Returns whether `symbolic.loop` dropped a path that may run code which no other path ran.
    pub(super) fn has_uncovered_loop(&mut self) -> bool {
        let cut_loops = std::mem::take(&mut self.cut_loops);
        let covered = cut_loops.iter().all(|cut_loop| {
            cut_loop.is_covered(|path, condition| {
                let mut constraints = path.constraints.clone();
                constraints.push(condition.clone());
                let can_take = self.loop_check(|this| {
                    this.solver.is_sat_with_replayable_storage(
                        &mut this.cx,
                        &constraints,
                        &path.replayable_storage,
                        &mut path.witness.clone(),
                    )
                });
                matches!(can_take, Ok(true))
            })
        });
        self.cut_loops = cut_loops;
        !covered
    }

    /// Asks the solver about paths for `symbolic.loop`, unless such checks used up their timeout.
    fn loop_check(
        &mut self,
        check: impl FnOnce(&mut Self) -> Result<bool, SymbolicError>,
    ) -> Result<bool, SymbolicError> {
        if self.timeout().is_some_and(|timeout| self.loop_check_time >= timeout) {
            return Err(SymbolicError::SolverUnknown);
        }
        let start = Instant::now();
        let feasible = check(self);
        self.loop_check_time += start.elapsed();
        feasible
    }

    pub(super) fn handle_log(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        log: SymbolicLog,
    ) -> Result<StepOutcome, SymbolicError> {
        // Like Forge's `observe_log`, a log changes nothing once every expectation is found.
        if state.expected_emits.iter().all(|expected| expected.found()) {
            state.record_log(&mut self.cx, log)?;
            return Ok(StepOutcome::Continue);
        }
        // A log matching a `count = 0` expectation reverts the emitting frame first.
        let mut forbidden = Vec::new();
        for expected in &state.expected_emits {
            if let Some(template) = expected.template()
                && expected.is_forbidden()
                && !expected.found()
            {
                forbidden.push(expected.match_condition(&mut self.cx, template, &log).ok_or(
                    SymbolicError::Unsupported(
                        "symbolic vm.expectEmit count 0 with symbolic log size",
                    ),
                )?);
            }
        }
        let forbidden = SymBoolExpr::or(&mut self.cx, forbidden);
        let (forbidden_constraints, forbidden_sat) =
            self.constraints_with_condition(state, forbidden.clone())?;
        let allowed = forbidden.not(&mut self.cx);
        let allowed_constraints =
            if forbidden_sat { self.constraints_for_condition(state, allowed)? } else { None };

        // Like Forge, a log without topics cannot fill the template of a non-anonymous
        // expectation and reverts the emitting frame.
        let index = state.expected_emit_to_observe();
        if let Some(index) = index
            && let expected = &state.expected_emits[index]
            && expected.template().is_none()
            && !expected.is_anonymous()
            && !log.has_topics()
        {
            if forbidden_sat && allowed_constraints.is_some() {
                return Err(SymbolicError::Unsupported(
                    "symbolic vm.expectEmit count 0 with an anonymous log",
                ));
            }
            if forbidden_sat {
                return self.revert_expect_emit(
                    executor,
                    state,
                    "log emitted but expected 0 times",
                );
            }
            // Like Forge, the expectation it could not fill is dropped.
            state.expected_emits.remove(index);
            return self.revert_expect_emit(
                executor,
                state,
                "use vm.expectEmitAnonymous to match anonymous events",
            );
        }

        if !forbidden_sat {
            self.observe_expected_log(state, worklist, index, log)?;
            return Ok(StepOutcome::Continue);
        }
        if let Some(constraints) = allowed_constraints {
            let mut allowed_state = state.clone();
            allowed_state.constraints = constraints;
            self.observe_expected_log(&mut allowed_state, worklist, index, log)?;
            worklist.push_back(allowed_state);
        }
        state.constraints = forbidden_constraints;
        self.revert_expect_emit(executor, state, "log emitted but expected 0 times")
    }

    /// Fills or checks the expectation at `index` with `log`, as Forge's `observe_log` does, and
    /// records the log. A feasible mismatch of a checked log continues on its own path.
    fn observe_expected_log(
        &mut self,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        index: Option<usize>,
        log: SymbolicLog,
    ) -> Result<(), SymbolicError> {
        let Some(index) = index else {
            state.record_log(&mut self.cx, log)?;
            return Ok(());
        };
        let mut expected = state.expected_emits.remove(index);
        let Some(template) = expected.template().cloned() else {
            expected.set_template(log.clone());
            state.expected_emits.insert(index, expected);
            state.record_log(&mut self.cx, log)?;
            return Ok(());
        };

        // Like Forge, a log that does not match keeps the expectation pending for a later log, at
        // the front of the queue.
        let condition = match expected.match_condition(&mut self.cx, &template, &log) {
            Some(condition) => condition,
            None => {
                // The log may still match, so its mismatch path alone cannot prove the test.
                self.defer_incomplete("symbolic vm.expectEmit with symbolic log size");
                SymBoolExpr::constant(&mut self.cx, false)
            }
        };
        let (match_constraints, match_sat) =
            self.constraints_with_condition(state, condition.clone())?;
        if !match_sat {
            state.expected_emits.insert(0, expected);
            state.record_log(&mut self.cx, log)?;
            return Ok(());
        }
        let mismatch = condition.not(&mut self.cx);
        if let Some(constraints) = self.constraints_for_condition(state, mismatch)? {
            let mut mismatch_state = state.clone();
            mismatch_state.constraints = constraints;
            mismatch_state.expected_emits.insert(0, expected.clone());
            mismatch_state.record_log(&mut self.cx, log.clone())?;
            worklist.push_back(mismatch_state);
        }
        state.constraints = match_constraints;
        if expected.consume_one() {
            state.expected_emits.push(expected);
        } else {
            state.expected_emits.insert(0, expected);
        }
        state.record_log(&mut self.cx, log)?;
        Ok(())
    }

    /// Return data of a call that failed the pending `vm.expectEmit`: an ABI-encoded string
    /// without an error selector, like Forge's `UnmetEmit`. Forge's message depends on the logs,
    /// so a placeholder stands in and defers incomplete: a caller that inspects it cannot prove a
    /// path, while an uncaught failure still gives a counterexample.
    fn unmet_expected_emit_return_data(&mut self) -> SymReturnData {
        self.defer_incomplete("symbolic vm.expectEmit failure message");
        let message = sol_data::String::abi_encode("log != expected log");
        SymReturnData::from_concrete_bytes(&mut self.cx, message)
    }

    /// Reverts the current frame with a `vm.expectEmit` failure, as Forge does for the emitting
    /// frame.
    fn revert_expect_emit(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        reason: &str,
    ) -> Result<StepOutcome, SymbolicError> {
        state.return_data = error_string_return_data(&mut self.cx, reason);
        self.classify_revert(executor, state)
    }

    /// Returns whether a CALL or STATICCALL of [`SYMBOLIC_VM_COMPAT_ADDRESS`] with this input runs
    /// a symbolic-VM operation. Any other input runs the code there, as Forge treats the address as
    /// an ordinary account.
    fn is_symbolic_vm_input(
        &mut self,
        state: &PathState,
        offset: &SymExpr,
        max_size: usize,
    ) -> Result<bool, SymbolicError> {
        if max_size < 4 {
            return Ok(false);
        }
        // The existing symbolic-offset path checks whether the selector is pinned.
        let Some(offset) = offset.as_const() else { return Ok(true) };
        let offset = usize::try_from(offset)
            .map_err(|_| SymbolicError::Unsupported("symbolic compatibility CALL input offset"))?;
        let selector: [u8; 4] = state
            .memory
            .read_concrete(&mut self.cx, offset, 4)?
            .try_into()
            .map_err(|_| SymbolicError::Unsupported("symbolic compatibility selector"))?;
        Ok(SymbolicVmCheatcode::from_selector(selector).is_some())
    }

    #[expect(clippy::too_many_arguments)]
    fn call_concrete_target(
        &mut self,
        executor: &ExecutorView<'_>,
        code: &SymCode,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        used_paths: usize,
        call_pc: usize,
        kind: CallKind,
        to: Address,
        target_word: Option<SymExpr>,
        cheatcode_pre_state: Option<&PathState>,
        value: SymExpr,
        gas: SymExpr,
        in_offset: SymExpr,
        in_size: BoundedCopySize,
        out_offset: SymExpr,
        out_size: BoundedCopySize,
    ) -> Result<StepOutcome, SymbolicError> {
        // Like Forge, only a CALL or STATICCALL reaches a cheatcode. A DELEGATECALL or CALLCODE
        // runs the cheatcode account's one-byte code instead.
        let reaches_cheatcodes =
            self.equivalence.is_none() && matches!(kind, CallKind::Call | CallKind::StaticCall);
        let max_in_size = in_size.parts(&mut self.cx).1;
        let calls_compatibility_address =
            reaches_cheatcodes && to == SYMBOLIC_VM_COMPAT_ADDRESS && max_in_size >= 4;
        let compatibility_cheatcode = calls_compatibility_address
            && self.is_symbolic_vm_input(state, &in_offset, max_in_size)?;
        if (reaches_cheatcodes && to == CHEATCODE_ADDRESS) || compatibility_cheatcode {
            if let Some(ctx) = &mut self.summary_extraction {
                return Err(ctx.abort("cheatcode CALL in callee summary"));
            }
            // Forge rejects the call if the account or the one whose code runs has no access.
            if to == CHEATCODE_ADDRESS
                && ![state.address, state.code_address]
                    .into_iter()
                    .all(|account| state.has_cheatcode_access(executor, account))
            {
                self.defer_incomplete(
                    "cheatcode call on a fork without access (see vm.allowCheatcodes)",
                );
                return Ok(StepOutcome::AssumeRejected);
            }
            let prev_deferred = self.deferred_incomplete;
            let prev_deadline = self.deadline;
            let prev_stateless_retry_safe = self.stateless_retry_safe;
            let prev_cut_loops_len = self.cut_loops.len();
            let prev_worklist_len = worklist.len();
            let fallback_in_offset = in_offset.clone();
            let fallback_in_size = in_size.clone();
            self.cx.start_recording_concrete_ite_split();
            let result = (|| -> Result<StepOutcome, SymbolicError> {
                if !state
                    .constrained_word(&mut self.cx, &value)
                    .is_some_and(|value| value.is_zero())
                {
                    return Err(SymbolicError::Unsupported("value-bearing cheatcode CALL"));
                }
                let (in_size_word, in_size, has_symbolic_in_size) = in_size.parts(&mut self.cx);
                let has_symbolic_input_offset = in_offset.as_const().is_none();
                let concrete_in_offset = (!has_symbolic_input_offset)
                    .then(|| in_offset.as_usize_or("symbolic cheatcode CALL input offset"))
                    .transpose()?;
                // Forge fails a cheatcode call whose calldata its ABI decoder rejects.
                let concrete_input = concrete_in_offset
                    .filter(|_| to == CHEATCODE_ADDRESS && !has_symbolic_in_size)
                    .and_then(|offset| {
                        state.memory.read_concrete(&mut self.cx, offset, in_size).ok()
                    });
                if let Some(input) = &concrete_input
                    && let Err(error) = decode_cheatcode_call(input)
                {
                    let return_data = error_string_return_data(&mut self.cx, &error.to_string());
                    revert_cheatcode_call(&mut self.cx, state, out_offset, &out_size, return_data)?;
                    return Ok(StepOutcome::Continue);
                }
                if in_size < 4 {
                    return Err(SymbolicError::Unsupported("short cheatcode CALL"));
                }
                // After an allocation of symbolic size the input offset is symbolic, but the input
                // is still the `in_size` bytes there: read them with the offset bounds.
                let symbolic_offset_input = has_symbolic_input_offset.then(|| {
                    let minimum_offset = state.lower_bound_usize(&in_offset);
                    let maximum_offset = state.upper_bound_usize(&mut self.cx, &in_offset);
                    state.memory.read_bytes_offset_with_bounds(
                        &mut self.cx,
                        in_offset.clone(),
                        in_size,
                        minimum_offset,
                        maximum_offset,
                    )
                });
                let selector = if let Some(input) = &symbolic_offset_input {
                    let selector = input.right_aligned_word(&mut self.cx, 0, 4);
                    self.constrained_word_with_solver(state, &selector)?
                        .map(|selector| selector.to_be_bytes::<32>()[28..].try_into().unwrap())
                        .ok_or(SymbolicError::Unsupported("symbolic cheatcode selector"))?
                } else {
                    state
                        .memory
                        .read_concrete(
                            &mut self.cx,
                            concrete_in_offset
                                .expect("ordinary cheatcode input offset is concrete"),
                            4,
                        )?
                        .try_into()
                        .map_err(|_| SymbolicError::Unsupported("symbolic cheatcode selector"))?
                };
                // Forge calls `failed()` with the cheatcode state from before the test, so only
                // cheatcodes that read none of it answer there as they do on this path.
                if state.world.in_legacy_failed_call()
                    && (compatibility_cheatcode
                        || !VmCalls::name_by_selector(selector).is_some_and(|name| {
                            matches!(name, "load" | "assume" | "skip" | "bound")
                                || name.starts_with("assert")
                        }))
                {
                    return Err(SymbolicError::Unsupported(LEGACY_FAILED_UNMODELED));
                }
                let full_word_array_assertion =
                    to == CHEATCODE_ADDRESS && is_full_word_array_assertion(selector);
                // These handlers prove that a symbolic input size holds their arguments, so a
                // shorter input, which Forge rejects, is not assumed away.
                let proves_input_size = full_word_array_assertion
                    || (to == CHEATCODE_ADDRESS && selector == labelCall::SELECTOR);
                let min_size = if to == CHEATCODE_ADDRESS {
                    foundry_cheatcode_min_input_size(selector)
                } else {
                    symbolic_vm_cheatcode_min_input_size(selector)
                };
                if has_symbolic_in_size {
                    let min_size = min_size
                        .ok_or(SymbolicError::Unsupported("symbolic cheatcode CALL input size"))?;
                    if min_size > in_size {
                        return Err(SymbolicError::Unsupported(
                            "symbolic cheatcode CALL input size",
                        ));
                    }
                    // Forge reverts a call too short to decode, so a shorter size is not assumed
                    // away.
                    if !proves_input_size
                        && !self.proves_expr_at_least(state, &in_size_word, min_size)?
                    {
                        return Err(SymbolicError::Unsupported(
                            "symbolic cheatcode CALL input size",
                        ));
                    }
                } else if concrete_input.is_none() && !full_word_array_assertion {
                    // The decoder needs concrete bytes at a concrete offset. Without it, never read
                    // arguments past the input, which Forge rejects as too short to decode, and at
                    // a symbolic offset only accept an input known to hold every argument.
                    if min_size.is_some_and(|min_size| in_size < min_size) {
                        return Err(SymbolicError::Unsupported("short cheatcode CALL"));
                    }
                    if has_symbolic_input_offset && min_size.is_none() {
                        return Err(SymbolicError::Unsupported(
                            "symbolic cheatcode CALL input offset",
                        ));
                    }
                }

                // The handlers decode the input from memory at a concrete offset. The callee cannot
                // see the caller's memory, so an input read at a symbolic offset is decoded from a
                // scratch memory that holds it at offset 0; the array assertions read the offset.
                let scratch_input =
                    symbolic_offset_input.filter(|_| !full_word_array_assertion).map(|input| {
                        let mut scratch = SymMemory::default();
                        scratch.store_bytes(&mut self.cx, 0, input);
                        scratch
                    });
                let input_offset =
                    if scratch_input.is_some() { Some(0) } else { concrete_in_offset };

                if to == CHEATCODE_ADDRESS {
                    if let Some(input_offset) = input_offset
                        && let Some(outcome) = self.branch_assume_cheatcode_if_needed(
                            state,
                            worklist,
                            selector,
                            scratch_input.as_ref(),
                            input_offset,
                            out_offset.clone(),
                            &out_size,
                        )?
                    {
                        return Ok(outcome);
                    }

                    if let Some(concrete_in_offset) = concrete_in_offset
                        && let Some(outcome) = self.branch_accesses_cheatcode_if_needed(
                            state,
                            worklist,
                            selector,
                            concrete_in_offset,
                            out_offset.clone(),
                            &out_size,
                        )?
                    {
                        return Ok(outcome);
                    }

                    if let Some(concrete_in_offset) = concrete_in_offset
                        && let Some(outcome) = self.deploy_code_cheatcode_if_needed(
                            executor,
                            state,
                            worklist,
                            used_paths,
                            // Like Forge, a STATICCALL makes the cheatcode call static too.
                            state.is_static || matches!(kind, CallKind::StaticCall),
                            selector,
                            &gas,
                            concrete_in_offset,
                            &in_size_word,
                            in_size,
                            out_offset.clone(),
                            &out_size,
                        )?
                    {
                        return Ok(outcome);
                    }

                    if let Some(concrete_in_offset) = concrete_in_offset
                        && let Some(outcome) = self.bound_cheatcode_if_needed(
                            state,
                            worklist,
                            selector,
                            concrete_in_offset,
                            out_offset.clone(),
                            &out_size,
                        )?
                    {
                        return Ok(outcome);
                    }

                    if let Some(input_offset) = input_offset
                        && let Some(outcome) = self.branch_cheatcode_argument_check_if_needed(
                            executor,
                            state,
                            worklist,
                            selector,
                            scratch_input.as_ref(),
                            input_offset,
                            &out_offset,
                            &out_size,
                        )?
                    {
                        return Ok(outcome);
                    }
                }

                let caller_memory =
                    scratch_input.map(|scratch| std::mem::replace(&mut state.memory, scratch));
                let (in_offset, concrete_in_offset) = if caller_memory.is_some() {
                    (SymExpr::zero(&mut self.cx), Some(0))
                } else {
                    (in_offset, concrete_in_offset)
                };
                if selector == Vm::loopInvariantCall::SELECTOR {
                    let args_offset = concrete_in_offset
                        .ok_or(SymbolicError::Unsupported("symbolic loopInvariant input offset"))?
                        + 4;
                    let cond_word = read_abi_word_arg(&mut self.cx, &state.memory, args_offset, 0)?;
                    if let Some(memory) = caller_memory {
                        state.memory = memory;
                    }
                    return self.handle_loop_invariant_call(
                        executor, code, state, worklist, used_paths, call_pc, cond_word,
                        out_offset, &out_size,
                    );
                }
                let outcome = if to == CHEATCODE_ADDRESS {
                    self.handle_foundry_cheatcode(
                        executor,
                        state,
                        selector,
                        &in_offset,
                        &in_size_word,
                        in_size,
                    )
                } else {
                    self.handle_symbolic_vm_cheatcode(
                        executor,
                        state,
                        selector,
                        concrete_in_offset.expect("symbolic vm input offset is concrete"),
                    )
                    .inspect(|outcome| {
                        if let CheatcodeOutcome::ContinueData(ret) = outcome {
                            state.svm_returns.push(ret.clone());
                        }
                    })
                };
                if let Some(memory) = caller_memory {
                    state.memory = memory;
                }
                let return_data = match outcome? {
                    CheatcodeOutcome::Continue(ret) => SymReturnData::from_words(&mut self.cx, ret),
                    CheatcodeOutcome::ContinueData(ret) => ret,
                    CheatcodeOutcome::Revert(ret) => {
                        revert_cheatcode_call(&mut self.cx, state, out_offset, &out_size, ret)?;
                        return Ok(StepOutcome::Continue);
                    }
                    CheatcodeOutcome::Fork { mut passing, revert } => {
                        // The cheatcode only read memory, so the passing branch gets the caller's.
                        passing.memory = state.memory.clone();
                        let empty = SymReturnData::empty(&mut self.cx);
                        complete_cheatcode_call(
                            &mut self.cx,
                            &mut passing,
                            out_offset.clone(),
                            &out_size,
                            empty,
                        )?;
                        worklist.push_back(*passing);
                        match revert {
                            Some(ret) => {
                                revert_cheatcode_call(
                                    &mut self.cx,
                                    state,
                                    out_offset,
                                    &out_size,
                                    ret,
                                )?;
                                return Ok(StepOutcome::Continue);
                            }
                            None => SymReturnData::from_words(&mut self.cx, Vec::new()),
                        }
                    }
                    CheatcodeOutcome::Choices(choices) => {
                        let mut choices = choices.into_iter();
                        let (constraints, return_data) = choices.next().expect("nonempty choices");
                        // Only `svm.createCalldata` returns choices, and replay answers it on each
                        // path with that path's own return data.
                        for (choice_constraints, choice_return_data) in choices {
                            let mut choice = state.clone();
                            choice.constraints.extend(choice_constraints);
                            choice.svm_returns.push(choice_return_data.clone());
                            complete_cheatcode_call(
                                &mut self.cx,
                                &mut choice,
                                out_offset.clone(),
                                &out_size,
                                choice_return_data,
                            )?;
                            worklist.push_back(choice);
                        }
                        state.constraints.extend(constraints);
                        state.svm_returns.push(return_data.clone());
                        return_data
                    }
                };
                if to == CHEATCODE_ADDRESS && is_random_cheatcode(selector) {
                    state.random_returns.push(return_data.clone());
                }

                state.return_data = return_data;
                state.copy_call_output_offset(&mut self.cx, out_offset, &out_size)?;
                state.stack.push(SymExpr::one(&mut self.cx))?;
                Ok(StepOutcome::Continue)
            })();
            let recorded_alias_split = self.cx.finish_recording_address_alias_split();
            let mut recorded_split = self.cx.finish_recording_concrete_ite_split();
            let Some(pre_state) = cheatcode_pre_state else { return result };
            // A fork reruns the call from `pre_state`, so the attempt leaves nothing behind.
            let restore = |this: &mut Self, worklist: &mut VecDeque<PathState>| {
                this.deferred_incomplete = prev_deferred;
                this.set_deadline(prev_deadline);
                this.stateless_retry_safe = prev_stateless_retry_safe;
                this.cut_loops.truncate(prev_cut_loops_len);
                worklist.truncate(prev_worklist_len);
            };
            if let Some((canonical, existing_words)) = recorded_alias_split {
                restore(self, worklist);
                self.fork_current_step_on_address_aliases(
                    pre_state,
                    worklist,
                    canonical,
                    existing_words,
                );
                return Ok(StepOutcome::Forked);
            }
            if recorded_split.is_none() && matches!(result, Err(SymbolicError::Unsupported(_))) {
                recorded_split = self.split_call_input_ite_word(
                    pre_state,
                    &fallback_in_offset,
                    &fallback_in_size,
                );
            }
            if let Some(cond) = recorded_split
                && pre_state.constrained_bool(&mut self.cx, &cond).is_none()
            {
                restore(self, worklist);
                self.fork_current_step_on_condition(pre_state, worklist, cond);
                return Ok(StepOutcome::Forked);
            }
            return result;
        }

        // A call from Forge's `failed()` would see the cheatcode state `setUp` and the test left,
        // such as pranks, broadcasts, mocks, and expectations, which is not modeled here.
        if state.world.in_legacy_failed_call() {
            return Err(SymbolicError::Unsupported("legacy_assertions failed() call"));
        }

        // Forge only treats calls whose destination is the console address as console calls, so
        // DELEGATECALL and CALLCODE run the console's empty code instead, like any other call.
        if self.equivalence.is_none()
            && to == HARDHAT_CONSOLE_ADDRESS
            && matches!(kind, CallKind::Call | CallKind::StaticCall)
        {
            if let Some(ctx) = &mut self.summary_extraction {
                return Err(ctx.abort("console CALL in callee summary"));
            }
            // Forge's console inspector reverts a call it cannot decode.
            let input = in_size.read_from_memory(&mut self.cx, state, in_offset);
            let input = self.concrete_console_input(state, &input, &in_size)?;
            let error = console::hh::ConsoleCalls::abi_decode(&input).err();
            state.return_data = match &error {
                Some(error) => {
                    state.record_cheatcode_revert(&mut self.cx, HARDHAT_CONSOLE_ADDRESS);
                    SymReturnData::from_concrete_bytes(
                        &mut self.cx,
                        error.abi_encode_revert().into(),
                    )
                }
                None => SymReturnData::empty(&mut self.cx),
            };
            state.copy_call_output_offset(&mut self.cx, out_offset, &out_size)?;
            state.stack.push(SymExpr::constant(&mut self.cx, U256::from(error.is_none())))?;
            return Ok(StepOutcome::Continue);
        }

        let call_input = in_size.read_from_memory(&mut self.cx, state, in_offset.clone());
        let calldata = in_size.calldata(&mut self.cx, call_input.clone());
        // `vm.mockFunction` swaps the code that runs, and the concrete inspector matches
        // `vm.expectCall` against that address, so resolve the redirect before observing.
        let function_mock = self.function_mock(executor, state, to, &calldata)?;
        let code_address = function_mock.unwrap_or(to);
        if !state.expected_calls.is_empty() {
            let concrete_value = self.transfer_value(state, kind, &value);
            if !self.observe_expected_call(state, code_address, concrete_value, &gas, &calldata)? {
                return Ok(StepOutcome::Failure);
            }
        }
        let delegates = matches!(kind, CallKind::DelegateCall);
        let (pranked_caller, pranked_origin) = state.next_call_prank_words(&mut self.cx, delegates);
        let (call_caller, call_caller_word, callee_pranks) =
            state.prank_next_call(&mut self.cx, delegates);
        // An isolated CALL is its own transaction, so it bumps the caller's nonce even when the
        // call fails. Concrete Forge answers a mocked call before isolating it.
        let isolated =
            matches!(kind, CallKind::Call) && state.starts_isolated_transaction(executor);
        // Like Forge's `CallInputs::transfer_to`, also the account a codeless call reverts as.
        let transfer_to = if matches!(kind, CallKind::DelegateCall | CallKind::CallCode) {
            state.address
        } else {
            to
        };
        // Forge itself answers `ArbSys.arbBlockNumber()` on Arbitrum chains, even if a test puts
        // code there, unless that code delegates to another account. It neither isolates such a
        // call nor moves its value.
        let chain_id = state.block.chain_id.as_const();
        if self.equivalence.is_none()
            && transfer_to == ARB_SYS_ADDRESS
            && code_address == ARB_SYS_ADDRESS
            && chain_id.is_none_or(|chain_id| is_arbitrum_chain(chain_id.saturating_to()))
            && (function_mock.is_some()
                || self.call_code_account(executor, state, to)? == ARB_SYS_ADDRESS)
            && !self.has_call_mock(state, code_address, &value, &calldata)?
        {
            let selector = SymBytes::concrete(&mut self.cx, ARB_BLOCK_NUMBER_SELECTOR.to_vec());
            if let Some(answered) = calldata.prefix_condition(&mut self.cx, &selector) {
                if chain_id.is_none() || answered.as_const() != Some(true) {
                    self.defer_incomplete(NETWORK_PRECOMPILE_REASON);
                    return Ok(StepOutcome::AssumeRejected);
                }
                // On a fork, `NUMBER` reads the L1 block instead. Forge answers with 64 bits.
                let max = SymExpr::constant(&mut self.cx, U256::from(u64::MAX));
                let number = match executor.fork_block_number {
                    Some(number) => SymExpr::constant(&mut self.cx, U256::from(number)),
                    None => {
                        let number = state.block.number.clone();
                        let fits = SymBoolExpr::cmp(
                            &mut self.cx,
                            SymCmpOp::Ule,
                            number.clone(),
                            max.clone(),
                        );
                        SymExpr::ite(&mut self.cx, fits, number, max)
                    }
                };
                let return_data = SymReturnData::from_words(&mut self.cx, vec![number]);
                return self.finish_codeless_call(
                    executor,
                    state,
                    kind,
                    CallStatus::Success,
                    return_data,
                    transfer_to,
                    out_offset,
                    &out_size,
                );
            }
        }
        if matches!(kind, CallKind::Call | CallKind::CallCode) {
            if let Some(ctx) = &mut self.summary_extraction
                && state.constrained_word(&mut self.cx, &value) != Some(U256::ZERO)
            {
                return Err(ctx.abort("value-bearing nested CALL in callee summary"));
            }
            if isolated && !self.has_call_mock(state, code_address, &value, &calldata)? {
                state.world.increment_nonce(&mut self.cx, executor, call_caller)?;
                state.link_account_constraints();
            }
            if let Some(outcome) = self.prepare_value_transfer(
                executor,
                state,
                worklist,
                kind,
                call_caller,
                transfer_to,
                value.clone(),
                out_offset.clone(),
                &out_size,
            )? {
                return Ok(outcome);
            }
        }
        if !state.call_mocks.is_empty() {
            let concrete_value = self.transfer_value(state, kind, &value);
            if let Some((return_data, reverts)) =
                self.take_call_mock(state, code_address, concrete_value, &calldata)?
            {
                // Unlike the EVM, Forge emits no log for the ether it moves in a mocked call.
                if !reverts && matches!(kind, CallKind::Call | CallKind::CallCode) {
                    let value = state.moved_value(&mut self.cx, call_caller, transfer_to, value);
                    state.world.transfer(
                        &mut self.cx,
                        executor,
                        call_caller,
                        transfer_to,
                        value,
                        true,
                    )?;
                }
                return self.finish_codeless_call(
                    executor,
                    state,
                    kind,
                    if reverts { CallStatus::Revert } else { CallStatus::Success },
                    return_data,
                    transfer_to,
                    out_offset,
                    &out_size,
                );
            }
        }

        // A call beyond the call depth limit fails before it transfers value or runs
        // any code, including a precompile.
        if state.at_call_depth_limit() {
            let return_data = SymReturnData::empty(&mut self.cx);
            return self.finish_codeless_call(
                executor,
                state,
                kind,
                CallStatus::Revert,
                return_data,
                transfer_to,
                out_offset,
                &out_size,
            );
        }

        let runs_precompile = executor.precompiles.contains(code_address);
        if runs_precompile && let Some(ctx) = &mut self.summary_extraction {
            return Err(ctx.abort("precompile CALL in callee summary"));
        }
        // An equivalence check abstracts a precompile that is not modeled as unknown code below.
        if self.equivalence.is_none() {
            if runs_precompile && !is_ethereum_precompile(code_address) {
                self.defer_incomplete(NETWORK_PRECOMPILE_REASON);
                return Ok(StepOutcome::AssumeRejected);
            }
            if code_address == P256VERIFY_ADDRESS && state.block.p256_changed {
                self.defer_incomplete(NETWORK_PRECOMPILE_REASON);
            }
        }
        if runs_precompile && is_ethereum_precompile(code_address) {
            self.ensure_no_gas_limit(&gas)?;
            if self.has_explicit_gas_limit(&gas) {
                self.defer_incomplete(KNOWN_CODE_GAS_LIMIT_REASON);
            }
            let input_len = in_size.size_word(&mut self.cx);
            let input = in_size.read_from_memory(&mut self.cx, state, in_offset);
            if input.has_symbolic_len() {
                return Err(SymbolicError::Unsupported(
                    "unbounded symbolic-length precompile input",
                ));
            }
            let number = precompile_number(code_address);
            if number == Some(10) {
                let input_bytes = input.materialize(&mut self.cx);
                return self.execute_kzg_precompile_call(
                    executor,
                    state,
                    worklist,
                    kind,
                    to,
                    call_caller,
                    value,
                    out_offset,
                    &out_size,
                    input_bytes,
                    input_len,
                );
            }
            let gas = self.precompile_gas(executor, state, kind, &value);
            // A path can pin a symbolic input to one value, as `if (a == 1)` does before
            // `sha256(abi.encode(a))`: run the precompile on that value so the result is exact
            // and a counterexample replays, instead of an opaque term over the pinned bytes.
            let pinned_input = input_len
                .as_const()
                .and_then(|len| usize::try_from(len).ok())
                .filter(|len| *len <= input.len())
                .and_then(|len| {
                    let bytes = input.materialize(&mut self.cx);
                    let symbolic = bytes[..len].iter().any(|byte| byte.as_const().is_none());
                    constrained_bytes_at(&mut self.cx, state, &bytes, 0, len)
                        .map(|pinned| (pinned, symbolic))
                });
            if pinned_input.is_none()
                && let Some(number @ 6..=8) = number
            {
                return self.execute_bn254_precompile_call(
                    executor,
                    state,
                    worklist,
                    kind,
                    to,
                    call_caller,
                    value,
                    out_offset,
                    &out_size,
                    number,
                    input,
                    input_len,
                );
            }
            let outcome = match &pinned_input {
                Some((pinned, _)) => {
                    execute_precompile(&mut self.cx, executor, code_address, pinned, gas)
                }
                None => execute_symbolic_precompile(
                    &mut self.cx,
                    executor,
                    code_address,
                    input.clone(),
                    input_len.clone(),
                    gas,
                )?,
            };
            // A malformed signature returns no data, which replay reproduces exactly, while a
            // well-formed one keeps the opaque recovery model. Prefer a malformed witness.
            if pinned_input.is_none() && number == Some(1) {
                let sized = SymBytes::sized(&mut self.cx, input.clone(), input_len.clone(), 128);
                let malformed =
                    ecrecover_signature_well_formed(&mut self.cx, &sized).not(&mut self.cx);
                // The parts of a signature from `vm.sign` are well formed.
                if malformed.as_const().is_none()
                    && symbolic_signer(&mut self.cx, &sized)?.is_none()
                {
                    state.witness_preferences.push(malformed);
                }
            }
            // An earlier call over the same symbolic input keeps its opaque term, so tie that term
            // to the result: repeated-call equality must survive the guard that pinned the input.
            // A constant input has no such term.
            if let Some((_, true)) = &pinned_input
                && let Some(concrete) = &outcome
                && let Ok(Some(symbolic)) = execute_symbolic_precompile(
                    &mut self.cx,
                    executor,
                    code_address,
                    input,
                    input_len,
                    gas,
                )
            {
                let len_eq = SymBoolExpr::eq(
                    &mut self.cx,
                    symbolic.len_word.clone(),
                    concrete.len_word.clone(),
                );
                let mut ties = vec![len_eq];
                for offset in (0..concrete.len()).step_by(32) {
                    let modeled = symbolic.bytes.word_at(&mut self.cx, offset);
                    let actual = concrete.bytes.word_at(&mut self.cx, offset);
                    ties.push(SymBoolExpr::eq(&mut self.cx, modeled, actual));
                }
                state
                    .constraints
                    .extend(ties.into_iter().filter(|equal| equal.as_const() != Some(true)));
            }
            // A symbolic SHA256 hash compared with the output of a constant input is decided by
            // its input. Only constant inputs are recorded.
            if let Some((pinned, false)) = &pinned_input
                && let Some(concrete) = &outcome
                && number == Some(2)
            {
                let hash = concrete.bytes.word_at(&mut self.cx, 0);
                if let Some(hash) = hash.as_const()
                    && !self.cx.has_concrete_sha256_preimage(hash)
                {
                    let preimage = pinned
                        .iter()
                        .map(|&byte| SymExpr::constant(&mut self.cx, U256::from(byte)))
                        .collect();
                    self.cx.record_concrete_sha256_preimage(hash, preimage);
                }
            }
            return self.apply_precompile_outcome(
                executor,
                state,
                kind,
                to,
                call_caller,
                value,
                out_offset,
                &out_size,
                outcome,
            );
        }
        if let Some(target) = &target_word {
            self.defer_unlisted_precompile(executor, state, target)?;
        }

        // Like the concrete inspector, a mock target's own delegation is not resolved.
        let code_address = match function_mock {
            Some(mock) => {
                // The mocked function uses the storage of `to`, which may have no code itself.
                let account = SymExpr::constant(&mut self.cx, address_word(to));
                self.observe_account_storage(executor, state, account)?;
                mock
            }
            None => self.call_code_account(executor, state, to)?,
        };
        if self.equivalence.is_some()
            && (runs_precompile
                || state.world.is_unknown_account(&mut self.cx, executor, code_address)?)
        {
            let target = target_word
                .or_else(|| state.world.symbolic_word_for_address(to))
                .unwrap_or_else(|| SymExpr::constant(&mut self.cx, address_word(to)));
            let input_len = in_size.size_word(&mut self.cx);
            return self.call_unknown_code(
                executor,
                state,
                kind,
                to,
                call_caller,
                target,
                value,
                gas,
                call_input,
                input_len,
                out_offset,
                &out_size,
            );
        }

        if self.equivalence.is_none() && state.world.is_unknown_code_placeholder(code_address) {
            if let Some(ctx) = &mut self.summary_extraction {
                return Err(ctx.abort("symbolic CALL target in callee summary"));
            }
            let is_pranked = |target: &SymExpr| {
                state.world.is_pranked_address(target)
                    || pranked_caller
                        .iter()
                        .chain(&pranked_origin)
                        .any(|word| target.symbolic_address_equivalent(word))
            };
            let pranked_target = target_word.as_ref().is_some_and(is_pranked)
                || state.world.placeholder_word(code_address).is_some_and(|word| is_pranked(&word));
            if self.config.unbounded {
                self.defer_incomplete(
                    "symbolic CALL target may reach unknown external code in unbounded proof mode",
                );
                return Ok(StepOutcome::AssumeRejected);
            }
            // Without a fork, an account that the run does not know is codeless in a concrete run
            // too, so only the calls that `call_symbolic_target` also refuses need the check.
            let sends_value = matches!(kind, CallKind::Call | CallKind::CallCode)
                && state.constrained_word(&mut self.cx, &value).is_none_or(|word| !word.is_zero());
            if !self.config.symbolic_call_targets
                && !pranked_target
                && (sends_value || !executor.unknown_accounts_are_empty(&state.block.chain_id))
            {
                let observed_size = target_word
                    .as_ref()
                    .and_then(|word| state.world.observed_extcodesize(word))
                    .or_else(|| {
                        state
                            .world
                            .placeholder_word(code_address)
                            .and_then(|word| state.world.observed_extcodesize(&word))
                    });
                let observed_codeless = if let Some(size) = observed_size {
                    if state.constrained_word(&mut self.cx, &size) == Some(U256::ZERO) {
                        true
                    } else {
                        let nonzero = SymBoolExpr::eq_word_const(&mut self.cx, &size, U256::ZERO)
                            .not(&mut self.cx);
                        let mut check = state.constraints.clone();
                        check.push(nonzero);
                        !self.is_sat_with_state(state, &check)?
                    }
                } else {
                    false
                };
                if !observed_codeless {
                    self.defer_incomplete("symbolic CALL target has unknown code");
                    return Ok(StepOutcome::AssumeRejected);
                }
            }
        }

        let child_code = state.world.extcode(&mut self.cx, executor, code_address)?;
        // Forge asks the endpoint of a HyperEVM fork for the result of a read precompile, unless a
        // test puts code there. The `STOP` of `vm.mockCall` does not count.
        if executor.active_fork_id.is_some()
            && is_read_precompile(function_mock.unwrap_or(to))
            && matches!(child_code.bytes().as_concrete_slice(), Some([] | [0]))
            && chain_id.is_none_or(|chain_id| is_hyperevm_chain(chain_id.saturating_to()))
        {
            self.defer_incomplete(NETWORK_PRECOMPILE_REASON);
            return Ok(StepOutcome::AssumeRejected);
        }
        if child_code.is_empty() {
            if let Some(ctx) = &mut self.summary_extraction {
                return Err(ctx.abort("codeless external CALL in callee summary"));
            }
            // A program that names the compatibility address means its helpers. A call to one that
            // does not exist would do nothing, and a test could pass without its symbolic values.
            if calls_compatibility_address && target_word.is_some() {
                return Err(SymbolicError::Unsupported("unknown svm.* helper"));
            }
            self.apply_call_value_transfer(executor, state, kind, to, call_caller, value)?;
            let return_data = SymReturnData::empty(&mut self.cx);
            return self.finish_codeless_call(
                executor,
                state,
                kind,
                CallStatus::Success,
                return_data,
                transfer_to,
                out_offset,
                &out_size,
            );
        }

        // A mocked call and one to an account without code use no gas.
        self.ensure_no_gas_limit(&gas)?;
        // The callee runs as if it got all the gas it needs. If it runs out of its limit instead,
        // it halts, unless it notices.
        let gas_limited = self.has_explicit_gas_limit(&gas);
        if gas_limited && child_code.observes_gas() {
            self.defer_incomplete(KNOWN_CODE_GAS_LIMIT_REASON);
        }
        let callee_address_word = state
            .world
            .symbolic_word_for_address(to)
            .or_else(|| {
                target_word
                    .as_ref()
                    .filter(|expr| state.world.resolve_address(expr) == Some(to))
                    .cloned()
            })
            .unwrap_or_else(|| SymExpr::constant(&mut self.cx, address_word(to)));
        let (address, storage_address, caller, callvalue, is_static, address_word, caller_word) =
            match kind {
                CallKind::Call => (
                    to,
                    to,
                    call_caller,
                    value.clone(),
                    state.is_static,
                    callee_address_word,
                    call_caller_word,
                ),
                CallKind::StaticCall => (
                    to,
                    to,
                    call_caller,
                    SymExpr::zero(&mut self.cx),
                    true,
                    callee_address_word,
                    call_caller_word,
                ),
                CallKind::DelegateCall => (
                    state.address,
                    state.storage_address,
                    call_caller,
                    state.callvalue.clone(),
                    state.is_static,
                    state.address_word.clone(),
                    call_caller_word,
                ),
                CallKind::CallCode => (
                    state.address,
                    state.storage_address,
                    call_caller,
                    value.clone(),
                    state.is_static,
                    state.address_word.clone(),
                    call_caller_word,
                ),
            };
        let mut frame = CallFrame::new(
            &mut self.cx,
            address,
            storage_address,
            caller,
            callvalue,
            is_static,
            calldata,
        );
        frame.address_word = address_word;
        frame.caller_word = caller_word;
        frame.code_address = code_address;
        if executor.is_create2_deployer(code_address) {
            // A delegated deployer creates from the calling account.
            let creator = if matches!(kind, CallKind::DelegateCall | CallKind::CallCode) {
                state.address
            } else {
                call_caller
            };
            frame.shares_access = state.grants_cheatcode_access(executor, creator);
        }

        let original_world = state.world.clone();
        let mut child = state.child(frame);
        child.pranks = callee_pranks;
        if isolated {
            child.start_isolated_transaction(&mut self.cx);
        }
        self.apply_call_value_transfer(executor, &mut child, kind, to, call_caller, value)?;
        let outcomes = if let Some(summary_outcomes) = self.try_apply_summary(
            executor,
            state,
            &mut child,
            &child_code,
            &call_input,
            &in_size,
            kind,
            code_address,
            used_paths,
        )? {
            summary_outcomes
        } else if let Some(ctx) = &mut self.summary_extraction {
            return Err(ctx.abort("un-summarized nested CALL in callee summary"));
        } else {
            self.execute_external_call(executor, child, &child_code, used_paths)?
        };
        if outcomes.is_empty() {
            return Ok(StepOutcome::AssumeRejected);
        }

        let assume_no_revert = state.assume_no_revert_next_call.take();
        let mut parents = VecDeque::with_capacity(outcomes.len());
        for mut outcome in outcomes {
            let child_summary_trace = outcome.state.summary_trace.clone();
            // The caller cannot tell a halt from a revert without data.
            if gas_limited
                && match outcome.status {
                    CallStatus::Success | CallStatus::Failure => true,
                    CallStatus::Revert => {
                        outcome.state.return_data.len_word.as_const() != Some(U256::ZERO)
                    }
                    CallStatus::ExceptionalHalt => false,
                }
            {
                self.defer_incomplete(KNOWN_CODE_GAS_LIMIT_REASON);
            }
            let callee = outcome.state.address_word.clone();
            if matches!(outcome.status, CallStatus::Revert) {
                outcome.state.first_reverted_callee.get_or_insert_with(|| callee.clone());
                outcome.state.reverter.get_or_insert(outcome.state.address);
            }
            let failed_callee = (!matches!(outcome.status, CallStatus::Success)).then_some(callee);
            let (mut parent, success) = match self.join_call_outcome(
                executor,
                state,
                &original_world,
                outcome,
                failed_callee.as_ref(),
                assume_no_revert.as_ref(),
            )? {
                JoinedCallOutcome::Failure(parent) => {
                    *state = parent;
                    return Ok(StepOutcome::Failure);
                }
                JoinedCallOutcome::ExceptionalHalt(mut parent) => {
                    if let (Some(parent_trace), Some(child_trace)) =
                        (&mut parent.summary_trace, &child_summary_trace)
                    {
                        parent_trace.merge_pre_reads_from(child_trace);
                    }
                    parent.return_data = if parent.check_expected_emit_after_call(kind) {
                        self.unmet_expected_emit_return_data()
                    } else {
                        SymReturnData::empty(&mut self.cx)
                    };
                    (parent, false)
                }
                JoinedCallOutcome::ExpectedRevert(mut parent) => {
                    if let (Some(parent_trace), Some(child_trace)) =
                        (&mut parent.summary_trace, &child_summary_trace)
                    {
                        parent_trace.merge_pre_reads_from(child_trace);
                    }
                    parent.return_data = SymReturnData::from_concrete_bytes(
                        &mut self.cx,
                        DUMMY_CALL_OUTPUT.to_vec(),
                    );
                    (parent, true)
                }
                JoinedCallOutcome::Success { mut parent, child, unmet_expected_revert } => {
                    if child.summary_trace.is_some() {
                        parent.summary_trace = child.summary_trace;
                    }
                    parent.world = child.world;
                    if isolated {
                        parent.world.end_isolated_transaction(&original_world);
                    }
                    let unmet_expected_emit = unmet_expected_revert.is_none()
                        && parent.check_expected_emit_after_call(kind);
                    parent.return_data = match unmet_expected_revert {
                        Some(reason) => error_string_return_data(&mut self.cx, reason),
                        None if unmet_expected_emit => self.unmet_expected_emit_return_data(),
                        None => child.frame.return_data,
                    };
                    (parent, unmet_expected_revert.is_none() && !unmet_expected_emit)
                }
                JoinedCallOutcome::Revert { mut parent, child } => {
                    if let (Some(parent_trace), Some(child_trace)) =
                        (&mut parent.summary_trace, &child.summary_trace)
                    {
                        parent_trace.merge_pre_reads_from(child_trace);
                    }
                    parent.return_data = child.frame.return_data;
                    (parent, false)
                }
            };
            parent.copy_call_output_offset(&mut self.cx, out_offset.clone(), &out_size)?;
            parent.stack.push(SymExpr::constant(&mut self.cx, U256::from(success)))?;
            parents.push_back(parent);
        }

        Ok(self.resume_parent_paths(state, worklist, parents))
    }

    #[expect(clippy::too_many_arguments)]
    fn execute_kzg_precompile_call(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        kind: CallKind,
        to: Address,
        call_caller: Address,
        value: SymExpr,
        out_offset: SymExpr,
        out_size: &BoundedCopySize,
        input: Vec<SymExpr>,
        input_len: SymExpr,
    ) -> Result<StepOutcome, SymbolicError> {
        let gas = self.precompile_gas(executor, state, kind, &value);
        if let Some(outcome) =
            kzg_constrained_outcome(&mut self.cx, executor, state, &input, &input_len, gas)?
        {
            return self.apply_precompile_outcome(
                executor,
                state,
                kind,
                to,
                call_caller,
                value,
                out_offset,
                out_size,
                outcome,
            );
        }

        let success_condition = kzg_success_witness_condition(&mut self.cx, &input, &input_len);
        let failure_condition =
            kzg_failure_witness_condition(&mut self.cx, state, &input, &input_len);
        let modeled_condition = SymBoolExpr::or(
            &mut self.cx,
            vec![success_condition.clone(), failure_condition.clone()],
        );
        let modeled_condition = modeled_condition.not(&mut self.cx);
        let (_, residual_sat) = self.constraints_with_condition(state, modeled_condition)?;
        if residual_sat {
            self.defer_incomplete(KZG_RESIDUAL_REASON);
        }

        let (success_constraints, success_sat) =
            self.constraints_with_condition(state, success_condition)?;

        let (failure_constraints, failure_sat) =
            self.constraints_with_condition(state, failure_condition)?;

        let outcome = match (success_sat, failure_sat) {
            (true, failure_sat) => {
                if failure_sat {
                    let mut failure = state.clone();
                    failure.constraints = failure_constraints;
                    if let Some(outcome) = self.queue_failed_precompile_call(
                        executor,
                        state,
                        worklist,
                        failure,
                        kind,
                        to,
                        call_caller,
                        value.clone(),
                        out_offset.clone(),
                        out_size,
                    )? {
                        return Ok(outcome);
                    }
                }
                state.constraints = success_constraints;
                Some(SymReturnData::from_concrete_bytes(&mut self.cx, KZG_RETURN_VALUE.to_vec()))
            }
            (false, true) => {
                state.constraints = failure_constraints;
                None
            }
            (false, false) => return Err(SymbolicError::Unsupported(KZG_RESIDUAL_REASON)),
        };
        self.apply_precompile_outcome(
            executor,
            state,
            kind,
            to,
            call_caller,
            value,
            out_offset,
            out_size,
            outcome,
        )
    }

    /// Reports a call to `target` incomplete if the path leaves open whether it names a precompile
    /// that the network does not list, or `P256VERIFY` after its rules may have changed. A
    /// contract's CREATE2 address names neither.
    fn defer_unlisted_precompile(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &PathState,
        target: &SymExpr,
    ) -> Result<(), SymbolicError> {
        if self.equivalence.is_some()
            || target.as_const().is_some()
            || target.address_keccak().is_some()
        {
            return Ok(());
        }
        let p256 =
            SymBoolExpr::eq_word_const(&mut self.cx, target, address_word(P256VERIFY_ADDRESS));
        if executor.unlisted_precompiles
            || (state.block.p256_changed && self.constraints_with_condition(state, p256)?.1)
        {
            self.defer_incomplete(NETWORK_PRECOMPILE_REASON);
        }
        Ok(())
    }

    /// Calls the BN254 precompile `number` with symbolic input, which forks into a successful and
    /// a failed call.
    #[expect(clippy::too_many_arguments)]
    fn execute_bn254_precompile_call(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        kind: CallKind,
        to: Address,
        call_caller: Address,
        value: SymExpr,
        out_offset: SymExpr,
        out_size: &BoundedCopySize,
        number: u8,
        input: SymBytes,
        input_len: SymExpr,
    ) -> Result<StepOutcome, SymbolicError> {
        let mut output = None;
        if let Some(call) = symbolic_bn254_precompile(&mut self.cx, number, input, input_len)? {
            let (success_constraints, success_sat) =
                self.constraints_with_condition(state, call.succeeds.clone())?;
            let fails = call.succeeds.not(&mut self.cx);
            let (failure_constraints, failure_sat) =
                self.constraints_with_condition(state, fails)?;

            let mut failure = state.clone();
            failure.constraints = failure_constraints;
            // A point that the solver only assumes to be off its curve may be on it in replay.
            failure.witness_preferences.push(call.in_field.not(&mut self.cx));
            if success_sat {
                if failure_sat
                    && let Some(outcome) = self.queue_failed_precompile_call(
                        executor,
                        state,
                        worklist,
                        failure,
                        kind,
                        to,
                        call_caller,
                        value.clone(),
                        out_offset.clone(),
                        out_size,
                    )?
                {
                    return Ok(outcome);
                }
                state.constraints = success_constraints;
                output = Some(call.output);
            } else {
                *state = failure;
            }
        }
        self.apply_precompile_outcome(
            executor,
            state,
            kind,
            to,
            call_caller,
            value,
            out_offset,
            out_size,
            output,
        )
    }

    /// Queues `failure`, the path on which the precompile call of `state` fails. If that path ends
    /// at the call, it replaces `state` instead, and this returns its outcome.
    #[expect(clippy::too_many_arguments)]
    fn queue_failed_precompile_call(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        mut failure: PathState,
        kind: CallKind,
        to: Address,
        call_caller: Address,
        value: SymExpr,
        out_offset: SymExpr,
        out_size: &BoundedCopySize,
    ) -> Result<Option<StepOutcome>, SymbolicError> {
        match self.apply_precompile_outcome(
            executor,
            &mut failure,
            kind,
            to,
            call_caller,
            value,
            out_offset,
            out_size,
            None,
        )? {
            StepOutcome::Continue => {
                worklist.push_back(failure);
                Ok(None)
            }
            outcome => {
                *state = failure;
                Ok(Some(outcome))
            }
        }
    }

    /// Returns the gas a `gasleft()` call gives a precompile, with the value transfer stipend when
    /// the call may send value.
    fn precompile_gas(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &PathState,
        kind: CallKind,
        value: &SymExpr,
    ) -> u64 {
        let sends_value = matches!(kind, CallKind::Call | CallKind::CallCode)
            && state.constrained_word(&mut self.cx, value).is_none_or(|value| !value.is_zero());
        precompile_call_gas(executor.gas_limit, sends_value)
    }

    #[expect(clippy::too_many_arguments)]
    /// Applies a precompile call result to the current symbolic state.
    fn apply_precompile_outcome(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        kind: CallKind,
        to: Address,
        call_caller: Address,
        value: SymExpr,
        out_offset: SymExpr,
        out_size: &BoundedCopySize,
        outcome: Option<SymReturnData>,
    ) -> Result<StepOutcome, SymbolicError> {
        let reverter = if matches!(kind, CallKind::DelegateCall | CallKind::CallCode) {
            state.address
        } else {
            to
        };
        let (status, return_data) = match outcome {
            Some(return_data) => {
                self.apply_call_value_transfer(executor, state, kind, to, call_caller, value)?;
                (CallStatus::Success, return_data)
            }
            None => {
                // Forge matches a pending `vm.expectEmit` with the log of the undone transfer.
                if state.observes_transfer_logs(executor) {
                    let mut undone = state.clone();
                    self.apply_call_value_transfer(
                        executor,
                        &mut undone,
                        kind,
                        to,
                        call_caller,
                        value,
                    )?;
                    state.expected_emits = undone.expected_emits;
                }
                (CallStatus::ExceptionalHalt, SymReturnData::empty(&mut self.cx))
            }
        };
        self.finish_codeless_call(
            executor,
            state,
            kind,
            status,
            return_data,
            reverter,
            out_offset,
            out_size,
        )
    }

    fn apply_call_value_transfer(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        kind: CallKind,
        to: Address,
        from: Address,
        value: SymExpr,
    ) -> Result<(), SymbolicError> {
        let to = match kind {
            CallKind::Call => to,
            CallKind::CallCode => state.address,
            CallKind::DelegateCall | CallKind::StaticCall => return Ok(()),
        };
        let value = state.moved_value(&mut self.cx, from, to, value);
        state.world.transfer(&mut self.cx, executor, from, to, value.clone(), true)?;
        self.log_transfer(executor, state, from, to, value)
    }

    /// Emits the log of an ether transfer (EIP-7708). A transfer of no ether or from an account to
    /// itself emits none.
    pub(super) fn log_transfer(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        from: Address,
        to: Address,
        value: SymExpr,
    ) -> Result<(), SymbolicError> {
        if from == to || !state.observes_transfer_logs(executor) {
            return Ok(());
        }
        let from = state.world.word_for_address(&mut self.cx, from).address_operand(&mut self.cx);
        let to = state.world.word_for_address(&mut self.cx, to).address_operand(&mut self.cx);
        let mut unlogged = vec![SymBoolExpr::eq_word_const(&mut self.cx, &value, U256::ZERO)];
        // A pranked sender may name a target that the run did not know when it forked the sender.
        if state.world.is_pranked_address(&from) {
            unlogged.push(SymBoolExpr::eq(&mut self.cx, from.clone(), to.clone()));
        }
        let unlogged = SymBoolExpr::or(&mut self.cx, unlogged);
        match state.constrained_bool(&mut self.cx, &unlogged) {
            Some(true) => return Ok(()),
            Some(false) => {}
            // An equivalence check decides this when it compares the logs.
            None if self.equivalence.is_some() => {}
            None if !self.constraints_with_condition(state, unlogged)?.1 => {}
            None => {
                return Err(SymbolicError::Unsupported(
                    "log of an ether transfer that may be zero or to its sender",
                ));
            }
        }
        let mut log = SymbolicLog::transfer(&mut self.cx, from, to, value);
        log.unknown_world =
            self.equivalence.is_some().then(|| state.world.unknown_world(&mut self.cx));
        // The transfer is one part of a step, so no other path can go on from here.
        let mut other_paths = VecDeque::new();
        let outcome = self.handle_log(executor, state, &mut other_paths, log)?;
        if !matches!(outcome, StepOutcome::Continue) || !other_paths.is_empty() {
            return Err(SymbolicError::Unsupported(
                "vm.expectEmit that may match the log of an ether transfer",
            ));
        }
        Ok(())
    }

    #[expect(clippy::too_many_arguments)]
    fn prepare_value_transfer(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        kind: CallKind,
        from: Address,
        to: Address,
        value: SymExpr,
        out_offset: SymExpr,
        out_size: &BoundedCopySize,
    ) -> Result<Option<StepOutcome>, SymbolicError> {
        if state.constrained_word(&mut self.cx, &value).is_some_and(|value| value.is_zero()) {
            return Ok(None);
        }

        // A sender balance below `value` fails the call with an `OutOfFunds` revert.
        let balance = state.balance(&mut self.cx, executor, from)?;
        let can_transfer = SymBoolExpr::cmp(&mut self.cx, SymCmpOp::Uge, balance, value);
        if can_transfer.as_const() == Some(true) {
            return Ok(None);
        }

        let cannot_transfer = can_transfer.clone().not(&mut self.cx);
        let success_constraints = self.constraints_for_condition(state, can_transfer)?;
        let Some(failure_constraints) = self.constraints_for_condition(state, cannot_transfer)?
        else {
            let Some(constraints) = success_constraints else {
                return Ok(Some(StepOutcome::AssumeRejected));
            };
            state.constraints = constraints;
            return Ok(None);
        };
        let mut failure = state.clone();
        failure.constraints = failure_constraints;
        let return_data = SymReturnData::empty(&mut self.cx);
        let outcome = self.finish_codeless_call(
            executor,
            &mut failure,
            kind,
            CallStatus::Revert,
            return_data,
            to,
            out_offset,
            out_size,
        )?;
        match success_constraints {
            Some(constraints) if matches!(outcome, StepOutcome::Continue) => {
                worklist.push_back(failure);
                state.constraints = constraints;
                Ok(None)
            }
            // Without a feasible transfer, or when the failure ends execution, the failure
            // continues on this path.
            _ => {
                *state = failure;
                Ok(Some(outcome))
            }
        }
    }

    pub(super) fn prepare_create_value_transfer(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        from: Address,
        value: SymExpr,
    ) -> Result<bool, SymbolicError> {
        if state.constrained_word(&mut self.cx, &value).is_some_and(|value| value.is_zero()) {
            return Ok(true);
        }

        let balance = state.balance(&mut self.cx, executor, from)?;
        let can_pay = SymBoolExpr::cmp(&mut self.cx, SymCmpOp::Uge, balance, value);
        match can_pay.as_const() {
            Some(true) => Ok(true),
            Some(false) => {
                self.fail_create_before_frame(executor, state)?;
                Ok(false)
            }
            None => {
                let mut success_constraints = state.constraints.clone();
                success_constraints.push(can_pay.clone());
                let success_sat = self.is_sat_with_state(state, &success_constraints)?;

                let mut failure_constraints = state.constraints.clone();
                failure_constraints.push(can_pay.not(&mut self.cx));
                let failure_sat = self.is_sat_with_state(state, &failure_constraints)?;

                match (success_sat, failure_sat) {
                    (true, failure_sat) => {
                        if failure_sat {
                            let mut failure = state.clone();
                            failure.constraints = failure_constraints;
                            self.fail_create_before_frame(executor, &mut failure)?;
                            worklist.push_back(failure);
                        }
                        state.constraints = success_constraints;
                        Ok(true)
                    }
                    (false, true) => {
                        state.constraints = failure_constraints;
                        self.fail_create_before_frame(executor, state)?;
                        Ok(false)
                    }
                    (false, false) => Ok(false),
                }
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn call_symbolic_target(
        &mut self,
        executor: &ExecutorView<'_>,
        code: &SymCode,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        used_paths: usize,
        call_pc: usize,
        kind: CallKind,
        target: SymExpr,
        symbolic_call_pre_state: Option<&PathState>,
        value: SymExpr,
        gas: SymExpr,
        in_offset: SymExpr,
        in_size: BoundedCopySize,
        out_offset: SymExpr,
        out_size: BoundedCopySize,
    ) -> Result<StepOutcome, SymbolicError> {
        if let Some(ctx) = &mut self.summary_extraction {
            return Err(ctx.abort("symbolic CALL target in callee summary"));
        }
        if state.world.in_legacy_failed_call() {
            return Err(SymbolicError::Unsupported("legacy_assertions failed() call"));
        }
        let mut candidates = state.world.symbolic_call_targets(&mut self.cx, executor)?;
        let sends_value = matches!(kind, CallKind::Call | CallKind::CallCode)
            && state.constrained_word(&mut self.cx, &value).is_none_or(|word| !word.is_zero());
        let delegates = matches!(kind, CallKind::DelegateCall);
        let (caller, origin) = state.next_call_prank_words(&mut self.cx, delegates);
        let pranked_target = state.world.is_pranked_address(&target)
            || caller.iter().chain(&origin).any(|word| target.symbolic_address_equivalent(word));
        // An equivalence check abstracts a target that is no known contract as one unknown
        // function of the call's inputs, which also covers precompiles and cheatcode addresses.
        if self.equivalence.is_none() {
            candidates.push(SYMBOLIC_VM_COMPAT_ADDRESS);
            if matches!(kind, CallKind::DelegateCall | CallKind::CallCode) {
                candidates.push(CHEATCODE_ADDRESS);
            } else if target.address_keccak().is_none() {
                // No hash is assumed to name Forge's console.
                candidates.push(HARDHAT_CONSOLE_ADDRESS);
            }
            candidates.extend(&executor.precompile_addresses);
        }
        // Only the real cheatcode address uses Forge's decoder. The compatibility address is an
        // ordinary call target unless its selector names a symbolic-VM operation.
        let cheatcode_condition = (self.equivalence.is_none()
            && matches!(kind, CallKind::Call | CallKind::StaticCall))
        .then(|| {
            let address = SymExpr::constant(&mut self.cx, address_word(CHEATCODE_ADDRESS));
            SymBoolExpr::eq(&mut self.cx, target.clone(), address)
        });
        // Known concrete accounts, including codeless ones, need candidate branches whenever a
        // symbolic CALL transfers value, covering targets equal to a stateless prank word even
        // when built via arithmetic or `Ite`, or when `expectCall`/`mockFunction` hooks may
        // observe a codeless callee. Such an account is only a candidate where the target may be
        // none of the other candidates.
        if self.equivalence.is_none()
            && ((matches!(kind, CallKind::Call) && sends_value)
                || !state.expected_calls.is_empty()
                || !state.function_mocks.is_empty())
        {
            let mut known = state
                .world
                .concrete_alias_candidates(executor)
                .into_iter()
                .filter(|address| *address != CHEATCODE_ADDRESS && !candidates.contains(address))
                .collect::<Vec<_>>();
            if !known.is_empty() {
                let mut outside_constraints = state.constraints.clone();
                for address in &candidates {
                    let condition =
                        state.world.symbolic_address_condition(&mut self.cx, &target, *address);
                    outside_constraints.push(condition.not(&mut self.cx));
                }
                outside_constraints.extend(
                    cheatcode_condition
                        .iter()
                        .cloned()
                        .map(|condition| condition.not(&mut self.cx)),
                );
                // Where the target can only be one of the candidates, no known account needs a
                // branch. Above the cap, only the known accounts the target can equal count.
                if self.is_sat_with_state(state, &outside_constraints)? {
                    if known.len() > MAX_FREE_ADDRESS_ALIAS_CANDIDATES {
                        let mut feasible = Vec::new();
                        for address in known {
                            let mut constraints = outside_constraints.clone();
                            constraints.push(SymBoolExpr::eq_word_const(
                                &mut self.cx,
                                &target,
                                address_word(address),
                            ));
                            if self.is_sat_with_state(state, &constraints)? {
                                feasible.push(address);
                            }
                        }
                        known = feasible;
                    }
                    if known.len() > MAX_FREE_ADDRESS_ALIAS_CANDIDATES {
                        let Some(fixed) = self.constrained_word_with_solver(state, &target)? else {
                            return Err(SymbolicError::Unsupported(
                                "symbolic CALL target with too many alias candidates",
                            ));
                        };
                        let eq = SymBoolExpr::eq_word_const(&mut self.cx, &target, fixed);
                        state.constraints.push(eq);
                        if word_to_address(fixed) != CHEATCODE_ADDRESS {
                            candidates.push(word_to_address(fixed));
                        }
                    } else {
                        candidates.extend(known);
                    }
                }
            }
        }
        candidates.sort();
        candidates.dedup();

        let candidate_constraints = candidates
            .iter()
            .map(|address| state.world.symbolic_address_condition(&mut self.cx, &target, *address))
            .collect::<Vec<_>>();
        let mut outside_constraints = state.constraints.clone();
        outside_constraints.extend(
            candidate_constraints
                .iter()
                .chain(cheatcode_condition.iter())
                .cloned()
                .map(|condition| condition.not(&mut self.cx)),
        );
        let outside_sat = self.is_sat_with_state(state, &outside_constraints)?;

        // Calls to an unsplit prank word (`msg.sender` / `tx.origin`) enter `call_symbolic_target`
        // only because the stateless-prank fast path deferred concrete caller resolution; allow
        // them even when `symbolic_call_targets` is false so callbacks and refunds to a pranked
        // caller keep working (at the cost of candidate fan-out at the callback site rather than
        // at the outer call). Any other target needs the option where an unknown account may answer
        // the codeless call below, and where the call sends value.
        if !self.config.symbolic_call_targets
            && !pranked_target
            && self.equivalence.is_none()
            && outside_sat
            && (sends_value || !executor.unknown_accounts_are_empty(&state.block.chain_id))
        {
            return Err(SymbolicError::Unsupported(
                "symbolic CALL target without `symbolic.symbolic_call_targets`",
            ));
        }
        // In unbounded proof mode, never silently model an unknown external target as an empty
        // no-code account: defer `Incomplete` and skip the empty-account outside branch while
        // still checking known contract candidates for counterexamples.
        let model_outside = outside_sat && (self.equivalence.is_some() || !self.config.unbounded);
        if outside_sat && !model_outside {
            self.defer_incomplete(
                "symbolic CALL target may reach unknown external code in unbounded proof mode",
            );
        }

        let call_input = in_size.read_from_memory(&mut self.cx, state, in_offset.clone());
        let calldata = in_size.calldata(&mut self.cx, call_input.clone());
        let mut parents = VecDeque::new();
        if model_outside {
            self.defer_unlisted_precompile(executor, state, &target)?;
            let mut branch = state.clone();
            branch.constraints = outside_constraints;

            // The codeless call answers no mock and counts for no expected call.
            let hooked = branch.call_hook_condition(&mut self.cx, &target, &calldata);
            if self.constraints_with_condition(&branch, hooked)?.1 {
                self.defer_incomplete("mocked or expected symbolic CALL target");
            }

            let (call_caller, _, _) = branch.prank_next_call(&mut self.cx, delegates);
            if matches!(kind, CallKind::Call) && branch.starts_isolated_transaction(executor) {
                branch.world.increment_nonce(&mut self.cx, executor, call_caller)?;
                branch.link_account_constraints();
            }
            let mut outcome = None;
            if branch.at_call_depth_limit() {
                // Beyond the call depth limit the call fails before it transfers value. A
                // pending revert cheatcode would match against a symbolic reverter.
                if branch.expected_revert.is_some() || branch.assume_no_revert_next_call.is_some() {
                    return Err(SymbolicError::Unsupported(
                        "revert cheatcode on a symbolic CALL target beyond the call depth limit",
                    ));
                }
                branch.return_data = SymReturnData::empty(&mut self.cx);
                branch.copy_call_output_offset(&mut self.cx, out_offset.clone(), &out_size)?;
                branch.stack.push(SymExpr::zero(&mut self.cx))?;
                outcome = Some(StepOutcome::Continue);
            } else if self.equivalence.is_some() {
                // A target that is none of the known contracts is unknown code.
                self.cx.start_recording_concrete_ite_split();
                let to = branch.symbolic_address_slot(&mut self.cx, target.clone());
                if self.fork_on_recorded_split(symbolic_call_pre_state, worklist) {
                    return Ok(StepOutcome::Forked);
                }
                if matches!(kind, CallKind::Call) {
                    outcome = self.prepare_value_transfer(
                        executor,
                        &mut branch,
                        &mut parents,
                        kind,
                        call_caller,
                        to,
                        value.clone(),
                        out_offset.clone(),
                        &out_size,
                    )?;
                }
                if outcome.is_none() {
                    let input = in_size.read_from_memory(&mut self.cx, &branch, in_offset.clone());
                    let input_len = in_size.size_word(&mut self.cx);
                    outcome = Some(self.call_unknown_code(
                        executor,
                        &mut branch,
                        kind,
                        to,
                        call_caller,
                        target,
                        value.clone(),
                        gas.clone(),
                        input,
                        input_len,
                        out_offset.clone(),
                        &out_size,
                    )?);
                }
            } else if matches!(kind, CallKind::Call | CallKind::CallCode) && sends_value {
                let transfer_to = if matches!(kind, CallKind::Call) {
                    // A failed transfer would report this placeholder, not the symbolic target, as
                    // the reverter.
                    if branch.expected_revert.as_ref().is_some_and(ExpectedRevert::has_reverter) {
                        return Err(SymbolicError::Unsupported(
                            "symbolic vm.expectRevert reverter on symbolic CALL target",
                        ));
                    }
                    self.cx.start_recording_concrete_ite_split();
                    let to = branch.symbolic_address_slot(&mut self.cx, target);
                    if self.fork_on_recorded_split(symbolic_call_pre_state, worklist) {
                        return Ok(StepOutcome::Forked);
                    }
                    to
                } else {
                    branch.address
                };
                outcome = self.prepare_value_transfer(
                    executor,
                    &mut branch,
                    &mut parents,
                    kind,
                    call_caller,
                    transfer_to,
                    value.clone(),
                    out_offset.clone(),
                    &out_size,
                )?;
                if outcome.is_none() {
                    self.apply_call_value_transfer(
                        executor,
                        &mut branch,
                        kind,
                        transfer_to,
                        call_caller,
                        value.clone(),
                    )?;
                }
            }
            let outcome = match outcome {
                Some(outcome) => outcome,
                None => {
                    // A successful call has no reverter to match.
                    let return_data = SymReturnData::empty(&mut self.cx);
                    let reverter = branch.address;
                    self.finish_codeless_call(
                        executor,
                        &mut branch,
                        kind,
                        CallStatus::Success,
                        return_data,
                        reverter,
                        out_offset.clone(),
                        &out_size,
                    )?
                }
            };
            match outcome {
                StepOutcome::Continue => parents.push_back(branch),
                StepOutcome::AssumeRejected => {}
                outcome => {
                    *state = branch;
                    return Ok(outcome);
                }
            }
        }

        if let Some(cheatcode_condition) = cheatcode_condition {
            let mut cheatcode_branch = state.clone();
            cheatcode_branch.constraints.push(cheatcode_condition);
            if self.is_sat_with_state(&cheatcode_branch, &cheatcode_branch.constraints)? {
                if call_input.has_symbolic_len() {
                    return Err(SymbolicError::Unsupported("symbolic cheatcode CALL target"));
                }
                // The decoder error only depends on the selector, except for shorter calldata, so a
                // symbolic size must cover the bytes decoded here.
                let input = if call_input.len() < 4 {
                    call_input.clone()
                } else {
                    call_input.slice_concrete(&mut self.cx, 0, 4)
                };
                let input = input.concrete_bytes(&mut self.cx, "symbolic cheatcode selector")?;
                if !self.proves_expr_at_least(
                    &cheatcode_branch,
                    &calldata.size_word(),
                    input.len(),
                )? {
                    return Err(SymbolicError::Unsupported("symbolic cheatcode CALL input size"));
                }
                if let Ok(selector) = <[u8; 4]>::try_from(input.as_slice())
                    && VmCalls::signature_by_selector(selector).is_some()
                {
                    return Err(SymbolicError::Unsupported("symbolic cheatcode CALL target"));
                }
                let Err(error) = decode_cheatcode_call(&input) else {
                    return Err(SymbolicError::Unsupported("symbolic cheatcode CALL target"));
                };
                // Like Forge, a cheatcode call leaves `vm.expectRevert` and `vm.assumeNoRevert`
                // pending.
                let return_data = error_string_return_data(&mut self.cx, &error.to_string());
                revert_cheatcode_call(
                    &mut self.cx,
                    &mut cheatcode_branch,
                    out_offset.clone(),
                    &out_size,
                    return_data,
                )?;
                parents.push_back(cheatcode_branch);
            }
        }

        for (to, constraint) in candidates.into_iter().zip(candidate_constraints) {
            let mut branch = state.clone();
            branch.constraints.push(constraint);
            if !self.is_sat_with_state(&branch, &branch.constraints)? {
                continue;
            }
            // Forge treats the compatibility address as an ordinary account, so only a call that
            // names it concretely reaches the symbolic-VM operations.
            if self.equivalence.is_none()
                && to == SYMBOLIC_VM_COMPAT_ADDRESS
                && matches!(kind, CallKind::Call | CallKind::StaticCall)
                && (call_input.has_symbolic_len() || call_input.len() >= 4)
            {
                if call_input.has_symbolic_len() {
                    return Err(SymbolicError::Unsupported("symbolic cheatcode CALL target"));
                }
                let selector = call_input
                    .slice_concrete(&mut self.cx, 0, 4)
                    .concrete_bytes(&mut self.cx, "symbolic compatibility selector")?;
                if let Ok(selector) = <[u8; 4]>::try_from(selector.as_slice())
                    && SymbolicVmCheatcode::from_selector(selector).is_some()
                {
                    return Err(SymbolicError::Unsupported("symbolic cheatcode CALL target"));
                }
            }

            // Decide mock matches before executing either the mocked or real call.
            for mut branch in self.split_symbolic_target_candidate(
                executor, branch, kind, to, &value, &gas, &calldata,
            )? {
                let mut branch_worklist = VecDeque::new();
                match self.call_concrete_target(
                    executor,
                    code,
                    &mut branch,
                    &mut branch_worklist,
                    used_paths.saturating_add(parents.len()),
                    call_pc,
                    kind,
                    to,
                    None,
                    None,
                    value.clone(),
                    gas.clone(),
                    in_offset.clone(),
                    in_size.clone(),
                    out_offset.clone(),
                    out_size.clone(),
                )? {
                    StepOutcome::Continue => {
                        parents.push_back(branch);
                        parents.extend(branch_worklist);
                    }
                    StepOutcome::AssumeRejected => {}
                    outcome => {
                        *state = branch;
                        return Ok(outcome);
                    }
                }
            }
        }

        Ok(self.resume_parent_paths(state, worklist, parents))
    }

    /// Decides mock and expectation matches before executing a symbolic-target candidate.
    #[expect(clippy::too_many_arguments)]
    fn split_symbolic_target_candidate(
        &mut self,
        executor: &ExecutorView<'_>,
        mut branch: PathState,
        kind: CallKind,
        to: Address,
        value: &SymExpr,
        gas: &SymExpr,
        call_input: &SymCalldata,
    ) -> Result<Vec<PathState>, SymbolicError> {
        let callee = if self.function_mock_may_match(executor, &mut branch, to, call_input)? {
            Some(self.call_code_account(executor, &mut branch, to)?)
        } else {
            None
        };
        let mut branches = vec![branch];
        if let Some(callee) = callee {
            for condition in self.function_mock_conditions(&branches[0], callee, call_input) {
                branches = self.split_branches_on(branches, condition)?;
            }
        }

        let path_limit = self.config.path_width() as usize;
        let mut out = Vec::new();
        for mut branch in branches {
            let code_address = match callee {
                Some(callee) => self
                    .function_mock_target(executor, &mut branch, callee, call_input)?
                    .unwrap_or(to),
                None => to,
            };

            let mut value_branches = vec![branch];
            if value_branches[0].constrained_word(&mut self.cx, value).is_none() {
                let candidates =
                    self.call_value_candidates(&value_branches[0], code_address, gas, call_input)?;
                for candidate in candidates {
                    let eq = SymBoolExpr::eq_word_const(&mut self.cx, value, candidate);
                    value_branches = self.split_branches_on(value_branches, eq)?;
                }
            }

            for branch in value_branches {
                let concrete_value = self.transfer_value(&branch, kind, value);
                let mut match_branches = vec![branch];
                let conditions = self.call_match_conditions(
                    &match_branches[0],
                    code_address,
                    concrete_value,
                    gas,
                    call_input,
                )?;
                for condition in conditions {
                    match_branches = self.split_branches_on(match_branches, condition)?;
                }
                if out.len() + match_branches.len() > path_limit {
                    return Err(SymbolicError::PathLimit(path_limit));
                }
                out.extend(match_branches);
            }
        }
        Ok(out)
    }

    /// Splits branches on a match condition, retaining feasible outcomes.
    fn split_branches_on(
        &mut self,
        branches: Vec<PathState>,
        condition: SymBoolExpr,
    ) -> Result<Vec<PathState>, SymbolicError> {
        let path_limit = self.config.path_width() as usize;
        let mismatch_condition = condition.clone().not(&mut self.cx);
        let mut next = Vec::with_capacity(branches.len());
        for branch in branches {
            let (match_constraints, match_sat) =
                self.constraints_with_condition(&branch, condition.clone())?;
            let (mismatch_constraints, mismatch_sat) =
                self.constraints_with_condition(&branch, mismatch_condition.clone())?;
            match (match_sat, mismatch_sat) {
                (true, true) => {
                    let mut match_branch = branch.clone();
                    match_branch.constraints = match_constraints;
                    next.push(match_branch);
                    let mut mismatch_branch = branch;
                    mismatch_branch.constraints = mismatch_constraints;
                    next.push(mismatch_branch);
                }
                (true, false) | (false, true) => {
                    let mut branch = branch;
                    branch.constraints =
                        if match_sat { match_constraints } else { mismatch_constraints };
                    next.push(branch);
                }
                (false, false) => {}
            }
            if next.len() > path_limit {
                return Err(SymbolicError::PathLimit(path_limit));
            }
        }
        Ok(next)
    }

    /// Function mock conditions in match-precedence order.
    fn function_mock_conditions(
        &mut self,
        state: &PathState,
        callee: Address,
        calldata: &SymCalldata,
    ) -> Vec<SymBoolExpr> {
        function_mock_order(state)
            .into_iter()
            .filter_map(|idx| {
                state.function_mocks[idx].match_condition(
                    &mut self.cx,
                    &state.world,
                    callee,
                    calldata,
                )
            })
            .collect()
    }

    /// Values that can satisfy a call expectation or mock.
    fn call_value_candidates(
        &mut self,
        state: &PathState,
        code_address: Address,
        gas: &SymExpr,
        call_input: &SymCalldata,
    ) -> Result<Vec<U256>, SymbolicError> {
        let mut candidates = BTreeSet::new();
        for expected in &state.expected_calls {
            let Some(expected_value) = expected.value() else { continue };
            if self
                .expected_call_match_constraints(
                    state,
                    expected,
                    code_address,
                    Some(expected_value),
                    gas,
                    call_input,
                )?
                .is_some()
            {
                candidates.insert(expected_value);
            }
        }
        for mock in &state.call_mocks {
            let Some(mock_value) = mock.value() else { continue };
            if self
                .call_mock_match_constraints(
                    state,
                    mock,
                    code_address,
                    Some(mock_value),
                    call_input,
                )?
                .is_some()
            {
                candidates.insert(mock_value);
            }
        }
        Ok(candidates.into_iter().collect())
    }

    /// Expected call and call mock conditions in match-precedence order.
    fn call_match_conditions(
        &mut self,
        state: &PathState,
        code_address: Address,
        value: Option<U256>,
        gas: &SymExpr,
        calldata: &SymCalldata,
    ) -> Result<Vec<SymBoolExpr>, SymbolicError> {
        let mut conditions = Vec::new();
        for expected in &state.expected_calls {
            if let Some(condition) = expected.match_condition(
                &mut self.cx,
                &state.world,
                code_address,
                value,
                gas,
                calldata,
            )? {
                conditions.push(condition);
            }
        }
        let mut mocks = (0..state.call_mocks.len()).collect::<Vec<_>>();
        mocks.sort_by_key(|idx| {
            let (len, has_value) = state.call_mocks[*idx].specificity();
            (std::cmp::Reverse(len), std::cmp::Reverse(has_value), std::cmp::Reverse(*idx))
        });
        for idx in mocks {
            if let Some(condition) = state.call_mocks[idx].match_condition(
                &mut self.cx,
                &state.world,
                code_address,
                value,
                calldata,
            ) {
                conditions.push(condition);
            }
        }
        Ok(conditions)
    }

    /// Applies the mocks and expectations that match the call which starts the frame of `state`.
    /// Forge's inspector applies them to a call from outside the EVM as to a nested one. Returns a
    /// path for each feasible combination of matches that does not run a precompile.
    pub(super) fn apply_root_call_hooks(
        &mut self,
        executor: &ExecutorView<'_>,
        state: PathState,
    ) -> Result<Vec<PathState>, SymbolicError> {
        // Forge calls `failed()` with the cheatcode state from before the test.
        if state.world.in_legacy_failed_call() {
            return Ok(vec![state]);
        }
        let to = state.address;
        let has_hooks = !state.expected_calls.is_empty()
            || !state.call_mocks.is_empty()
            || !state.function_mocks.is_empty();
        if !has_hooks && !executor.precompiles.contains(to) {
            return Ok(vec![state]);
        }
        let value = state.callvalue.clone();
        let calldata = state.calldata.clone();
        // Only the gas filter of a `vm.expectCall` that may match reads the gas, and rejects it.
        let gas = SymExpr::gas_left(&mut self.cx, state.next_symbol);
        let candidates = self.split_symbolic_target_candidate(
            executor,
            state,
            CallKind::Call,
            to,
            &value,
            &gas,
            &calldata,
        )?;
        let mut paths = Vec::with_capacity(candidates.len());
        for mut state in candidates {
            let function_mock = self.function_mock(executor, &mut state, to, &calldata)?;
            let code_address = function_mock.unwrap_or(to);
            let value = self.transfer_value(&state, CallKind::Call, &value);
            // A call that exceeds an exact count fails when it ends.
            self.observe_expected_call(&mut state, code_address, value, &gas, &calldata)?;
            if let Some(mock) = self.take_call_mock(&mut state, code_address, value, &calldata)? {
                (state.return_data, state.mock_reverts) = mock;
                state.mocked_code = Some(SymCode::empty(&mut self.cx));
            } else if executor.precompiles.contains(code_address) {
                // Only this path ends, as other targets may still have a counterexample.
                self.defer_incomplete(if is_ethereum_precompile(code_address) {
                    "symbolic root call to a precompile"
                } else {
                    NETWORK_PRECOMPILE_REASON
                });
                continue;
            } else if let Some(mock) = function_mock {
                // The mocked function uses the storage of `to`, which may have no code itself.
                let account = SymExpr::constant(&mut self.cx, address_word(to));
                self.observe_account_storage(executor, &mut state, account)?;
                // Like the concrete inspector, a mock target's own delegation is not resolved.
                state.mocked_code = Some(state.world.extcode(&mut self.cx, executor, mock)?);
                state.code_address = mock;
            }
            paths.push(state);
        }
        Ok(paths)
    }

    pub(super) fn ensure_gas_modeled(&self, expr: &SymExpr) -> Result<(), SymbolicError> {
        if !self.symbolic_gas() && expr.contains_gasleft() {
            Err(SymbolicError::Unsupported("GAS/gasleft() not modeled"))
        } else {
            Ok(())
        }
    }

    /// Rejects an explicit gas limit of a call whose callee may use it up, since the gas that the
    /// callee uses is not modeled. An equivalence check has its own rules for gas.
    pub(super) fn ensure_no_gas_limit(&self, gas: &SymExpr) -> Result<(), SymbolicError> {
        if gas.is_raw_gasleft() || self.symbolic_gas() {
            Ok(())
        } else {
            Err(SymbolicError::Unsupported("explicit CALL gas limit not modeled"))
        }
    }
}

/// The most arguments that a console function takes.
const MAX_CONSOLE_ARGS: usize = 4;
const KZG_POINT_EVALUATION_INPUT_LEN: usize = 192;
const KZG_VERSIONED_HASH_OFFSET: usize = 0;
const KZG_Z_OFFSET: usize = 32;
const KZG_Y_OFFSET: usize = 64;
const KZG_COMMITMENT_OFFSET: usize = 96;
const KZG_PROOF_OFFSET: usize = 144;

const KZG_BLS_MODULUS: [u8; 32] =
    hex!("73eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000001");

/// Versioned hash version for KZG commitments.
const KZG_VERSIONED_HASH_VERSION: u8 = 0x01;

/// `U256(FIELD_ELEMENTS_PER_BLOB).to_be_bytes() ++ BLS_MODULUS.to_bytes32()`.
const KZG_RETURN_VALUE: [u8; 64] = hex!(
    "0000000000000000000000000000000000000000000000000000000000001000"
    "73eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000001"
);

const KZG_SUCCESS_INPUT: [u8; KZG_POINT_EVALUATION_INPUT_LEN] = hex!(
    "01e798154708fe7789429634053cbf9f99b619f9f084048927333fce637f549b"
    "73eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000000"
    "1522a4a7f34e1ea350ae07c29c96c7e79655aa926122e95fe69fcbd932ca49e9"
    "8f59a8d2a1a625a17f3fea0fe5eb8c896db3764f3185481bc22f91b4aaffcca25f26936857bc3a7c2539ea8ec3a952b7"
    "a62ad71d14c5719385c0686f1871430475bf3a00f0aa3f7b8dd99a9abc2160744faf0070725e00b60ad9a026a15b1a8c"
);

const KZG_INVALID_PROOF: [u8; 48] = [0xff; 48];
const KZG_ZERO_COMMITMENT: [u8; 48] = [0x00; 48];
const KZG_ONE_COMMITMENT: [u8; 48] = [0x01; 48];
const KZG_RESIDUAL_REASON: &str = "symbolic KZG point-evaluation precompile residual not modeled";

fn kzg_constrained_outcome(
    cx: &mut SymCx,
    executor: &ExecutorView<'_>,
    state: &PathState,
    input: &[SymExpr],
    input_len: &SymExpr,
    gas: u64,
) -> Result<Option<Option<SymReturnData>>, SymbolicError> {
    let Some(input_len) = state.constrained_usize(cx, input_len) else {
        return Ok(None);
    };
    if input_len != KZG_POINT_EVALUATION_INPUT_LEN {
        return Ok(Some(None));
    }
    if input_len > input.len() {
        return Err(SymbolicError::Unsupported("out-of-bounds symbolic precompile input"));
    }

    if let Some(input) = constrained_bytes_at(cx, state, input, 0, input_len) {
        let address = Address::with_last_byte(10);
        return Ok(Some(execute_precompile(cx, executor, address, &input, gas)));
    }

    if constrained_byte(cx, state, &input[0])
        .is_some_and(|version| version != KZG_VERSIONED_HASH_VERSION)
    {
        return Ok(Some(None));
    }

    if constrained_bytes_at(cx, state, input, KZG_Z_OFFSET, KZG_BLS_MODULUS.len())
        .is_some_and(|z| z == KZG_BLS_MODULUS)
        || constrained_bytes_at(cx, state, input, KZG_Y_OFFSET, KZG_BLS_MODULUS.len())
            .is_some_and(|y| y == KZG_BLS_MODULUS)
        || constrained_bytes_at(cx, state, input, KZG_PROOF_OFFSET, KZG_INVALID_PROOF.len())
            .is_some_and(|proof| proof == KZG_INVALID_PROOF)
    {
        return Ok(Some(None));
    }

    if let Some(commitment) = constrained_bytes_at(cx, state, input, KZG_COMMITMENT_OFFSET, 48) {
        let expected_hash = kzg_to_versioned_hash(&commitment);
        for (idx, expected) in expected_hash.into_iter().enumerate() {
            if constrained_byte(cx, state, &input[idx]).is_some_and(|actual| actual != expected) {
                return Ok(Some(None));
            }
        }
    }

    Ok(None)
}

fn kzg_success_witness_condition(
    cx: &mut SymCx,
    input: &[SymExpr],
    input_len: &SymExpr,
) -> SymBoolExpr {
    let len = expr_eq_condition(cx, input_len, KZG_POINT_EVALUATION_INPUT_LEN);
    let bytes = bytes_eq_condition(cx, input, KZG_VERSIONED_HASH_OFFSET, &KZG_SUCCESS_INPUT);
    SymBoolExpr::and(cx, vec![len, bytes])
}

fn kzg_failure_witness_condition(
    cx: &mut SymCx,
    state: &PathState,
    input: &[SymExpr],
    input_len: &SymExpr,
) -> SymBoolExpr {
    let len_192 = expr_eq_condition(cx, input_len, KZG_POINT_EVALUATION_INPUT_LEN);
    let len_ne_192 = expr_ne_condition(cx, input_len, KZG_POINT_EVALUATION_INPUT_LEN);
    let bad_version = byte_ne_condition(cx, input, 0, KZG_VERSIONED_HASH_VERSION);
    let bad_z = bytes_eq_condition(cx, input, KZG_Z_OFFSET, &KZG_BLS_MODULUS);
    let bad_y = bytes_eq_condition(cx, input, KZG_Y_OFFSET, &KZG_BLS_MODULUS);
    let bad_proof = bytes_eq_condition(cx, input, KZG_PROOF_OFFSET, &KZG_INVALID_PROOF);
    let mut conditions = vec![
        len_ne_192,
        SymBoolExpr::and(cx, vec![len_192.clone(), bad_version]),
        SymBoolExpr::and(cx, vec![len_192.clone(), bad_z]),
        SymBoolExpr::and(cx, vec![len_192.clone(), bad_y]),
        SymBoolExpr::and(cx, vec![len_192.clone(), bad_proof]),
    ];

    if let Some(commitment) = constrained_bytes_at(cx, state, input, KZG_COMMITMENT_OFFSET, 48) {
        let expected_hash = kzg_to_versioned_hash(&commitment);
        let mismatch = bytes_ne_condition(cx, input, KZG_VERSIONED_HASH_OFFSET, &expected_hash);
        conditions.push(SymBoolExpr::and(cx, vec![len_192.clone(), mismatch]));
    }

    let expected_hash = &KZG_SUCCESS_INPUT[KZG_VERSIONED_HASH_OFFSET..KZG_Z_OFFSET];
    let commitment = &KZG_SUCCESS_INPUT[KZG_COMMITMENT_OFFSET..KZG_PROOF_OFFSET];
    let commitment_eq = bytes_eq_condition(cx, input, KZG_COMMITMENT_OFFSET, commitment);
    let hash_byte_mismatch = byte_eq_condition(cx, input, 1, expected_hash[1] ^ 1);
    conditions.push(SymBoolExpr::and(cx, vec![len_192.clone(), commitment_eq, hash_byte_mismatch]));

    for commitment in [&KZG_ZERO_COMMITMENT, &KZG_ONE_COMMITMENT] {
        let expected_hash = kzg_to_versioned_hash(commitment);
        let commitment_eq = bytes_eq_condition(cx, input, KZG_COMMITMENT_OFFSET, commitment);
        let mismatch = bytes_ne_condition(cx, input, KZG_VERSIONED_HASH_OFFSET, &expected_hash);
        conditions.push(SymBoolExpr::and(cx, vec![len_192.clone(), commitment_eq, mismatch]));
    }

    SymBoolExpr::or(cx, conditions)
}

fn expr_eq_condition(cx: &mut SymCx, expr: &SymExpr, value: usize) -> SymBoolExpr {
    SymBoolExpr::eq_word_const(cx, expr, U256::from(value))
}

fn expr_ne_condition(cx: &mut SymCx, expr: &SymExpr, value: usize) -> SymBoolExpr {
    expr_eq_condition(cx, expr, value).not(cx)
}

fn byte_eq_condition(cx: &mut SymCx, input: &[SymExpr], offset: usize, value: u8) -> SymBoolExpr {
    match input.get(offset) {
        Some(expr) => expr_eq_condition(cx, expr, value as usize),
        None => SymBoolExpr::constant(cx, false),
    }
}

fn byte_ne_condition(cx: &mut SymCx, input: &[SymExpr], offset: usize, value: u8) -> SymBoolExpr {
    match input.get(offset) {
        Some(expr) => expr_ne_condition(cx, expr, value as usize),
        None => SymBoolExpr::constant(cx, false),
    }
}

fn bytes_eq_condition(
    cx: &mut SymCx,
    input: &[SymExpr],
    offset: usize,
    bytes: &[u8],
) -> SymBoolExpr {
    let Some(input) = offset.checked_add(bytes.len()).and_then(|end| input.get(offset..end)) else {
        return SymBoolExpr::constant(cx, false);
    };
    let conditions = input
        .iter()
        .zip(bytes)
        .map(|(expr, byte)| expr_eq_condition(cx, expr, *byte as usize))
        .collect();
    SymBoolExpr::and(cx, conditions)
}

fn bytes_ne_condition(
    cx: &mut SymCx,
    input: &[SymExpr],
    offset: usize,
    bytes: &[u8],
) -> SymBoolExpr {
    let Some(input) = offset.checked_add(bytes.len()).and_then(|end| input.get(offset..end)) else {
        return SymBoolExpr::constant(cx, false);
    };
    let conditions = input
        .iter()
        .zip(bytes)
        .map(|(expr, byte)| expr_ne_condition(cx, expr, *byte as usize))
        .collect();
    SymBoolExpr::or(cx, conditions)
}

fn constrained_bytes_at(
    cx: &mut SymCx,
    state: &PathState,
    input: &[SymExpr],
    offset: usize,
    len: usize,
) -> Option<Vec<u8>> {
    input
        .get(offset..offset.checked_add(len)?)?
        .iter()
        .map(|byte| constrained_byte(cx, state, byte))
        .collect()
}

/// Indices of the function mocks in match-precedence order: the latest first, mocks of the full
/// calldata before mocks of the selector.
fn function_mock_order(state: &PathState) -> Vec<usize> {
    let mut order = (0..state.function_mocks.len()).rev().collect::<Vec<_>>();
    order.sort_by_key(|&idx| state.function_mocks[idx].matches_selector());
    order
}

fn constrained_byte(cx: &mut SymCx, state: &PathState, byte: &SymExpr) -> Option<u8> {
    state.constrained_word(cx, byte).and_then(|byte| u8::try_from(byte).ok())
}

/// Returns `KZG_VERSIONED_HASH_VERSION ++ sha256(commitment)[1..]`.
fn kzg_to_versioned_hash(commitment: &[u8]) -> [u8; 32] {
    let mut hash = evm2::precompiles::crypto().sha256(commitment);
    hash[0] = KZG_VERSIONED_HASH_VERSION;
    hash
}
