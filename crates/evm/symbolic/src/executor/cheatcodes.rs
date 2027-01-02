use foundry_cheatcodes_spec::Vm::*;
use foundry_common::{contracts::ContractsByArtifact, shell, version::SEMVER_VERSION};
use foundry_evm::{
    core::{
        backend::GLOBAL_FAIL_SLOT,
        decode::ASSERTION_FAILED_PREFIX,
        eip2935::{
            HISTORY_SERVE_WINDOW, HISTORY_STORAGE_ADDRESS, HISTORY_STORAGE_CODE,
            forward_fill_start, history_storage_slot,
        },
    },
    executors::ITest,
    inspectors::cheatcodes::{
        RecordedLogsFilter, StorageHook, apply_pure_cheatcode, current_execution_context,
        native_precompile_etch_error,
    },
};
use std::sync::LazyLock;

use super::{
    CallKind,
    create::{runtime_exceeds_code_size_limit, runtime_has_rejected_prefix},
    *,
};

impl SymbolicExecutor {
    pub(super) fn handle_assertion(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        pass: SymBoolExpr,
        selector: [u8; 4],
        args_offset: Option<usize>,
    ) -> Result<CheatcodeOutcome, SymbolicError> {
        // In inductive pre-state/intermediate assumption mode, an uncaught assertion constrains
        // the assumed state directly instead of forking a failing counterexample branch whose
        // revert message payload is discarded.
        if state.invariant_assume
            && state.expected_revert.is_none()
            && (state.call_depth == 0 || !executor.assertions_revert)
        {
            return Ok(match pass.as_const() {
                Some(true) => CheatcodeOutcome::Continue(Vec::new()),
                Some(false) => {
                    state.assertion_failed = true;
                    CheatcodeOutcome::Revert(SymReturnData::empty(&mut self.cx))
                }
                None => {
                    state.constraints.push(pass);
                    state.defer_feasibility_check();
                    CheatcodeOutcome::Continue(Vec::new())
                }
            });
        }
        let fail = pass.clone().not(&mut self.cx);
        match fail.as_const() {
            Some(true) => {
                return Ok(match self.fail_assertion(executor, state, selector, args_offset)? {
                    Some(revert) => CheatcodeOutcome::Revert(revert),
                    None => CheatcodeOutcome::Continue(Vec::new()),
                });
            }
            Some(false) => return Ok(CheatcodeOutcome::Continue(Vec::new())),
            None => {}
        }

        let mut fail_constraints = state.constraints.clone();
        fail_constraints.push(fail);
        if self.is_sat_with_state(state, &fail_constraints)? {
            // A caller can catch the failure, so the passing branch continues too. Its
            // feasibility is checked when it is popped from the worklist.
            let mut passing = state.clone();
            passing.constraints.push(pass);
            passing.defer_feasibility_check();
            state.constraints = fail_constraints;
            let revert = self.fail_assertion(executor, state, selector, args_offset)?;
            return Ok(CheatcodeOutcome::Fork { passing: Box::new(passing), revert });
        }

        state.constraints.push(pass);
        Ok(CheatcodeOutcome::Continue(Vec::new()))
    }

    /// Like Forge, a failed assertion reverts the cheatcode call with the returned data, or sets
    /// the global fail slot when `assertions_revert` is off. The test checks that slot when it
    /// ends.
    fn fail_assertion(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        selector: [u8; 4],
        args_offset: Option<usize>,
    ) -> Result<Option<SymReturnData>, SymbolicError> {
        state.assertion_failed = true;
        if executor.assertions_revert {
            let message = match selector {
                assertTrue_0Call::SELECTOR | assertFalse_0Call::SELECTOR => {
                    Some(ASSERTION_FAILED_PREFIX.to_owned())
                }
                assertTrue_1Call::SELECTOR | assertFalse_1Call::SELECTOR => {
                    args_offset.and_then(|offset| {
                        read_abi_string_arg(
                            &mut self.cx,
                            &state.memory,
                            offset,
                            1,
                            "symbolic assertion message",
                        )
                        .ok()
                    })
                }
                _ => None,
            };
            let message = match message {
                Some(message) => message,
                None => {
                    // Nothing is missing if the path turns out to be infeasible, or when assuming
                    // an invariant where failing branches are discarded.
                    if !state.invariant_assume && self.base_reads_agree(executor, state)? {
                        self.defer_incomplete("symbolic assertion revert payload");
                    }
                    ASSERTION_FAILED_PREFIX.to_owned()
                }
            };
            return Ok(Some(error_string_return_data(&mut self.cx, &message)));
        }
        let failed_slot = SymExpr::constant(&mut self.cx, GLOBAL_FAIL_SLOT);
        let one = SymExpr::one(&mut self.cx);
        state.world.sstore(CHEATCODE_ADDRESS, failed_slot, one);
        Ok(None)
    }

    /// Returns whether the path can end with the global fail slot set, keeping that case. A
    /// failure that `vm.revertToState` restored away still counts, as in Forge.
    pub(super) fn global_fail_slot_set(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
    ) -> Result<bool, SymbolicError> {
        if state.state_snapshot_failure {
            return Ok(true);
        }
        let failed = state.world.global_fail_slot(&mut self.cx, executor)?;
        let failed = failed.nonzero_bool(&mut self.cx);
        let (constraints, sat) = self.constraints_with_condition(state, failed)?;
        if sat {
            state.constraints = constraints;
        }
        Ok(sat)
    }

    /// Constrains the path to a clear global fail slot (`GLOBAL_FAIL_SLOT == 0`) during inductive
    /// invariant assumption mode, returning whether such a passing slice is feasible.
    pub(super) fn assume_global_fail_slot_clear(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
    ) -> Result<bool, SymbolicError> {
        if state.state_snapshot_failure {
            return Ok(false);
        }
        let failed = state.world.global_fail_slot(&mut self.cx, executor)?;
        let clear = failed.nonzero_bool(&mut self.cx).not(&mut self.cx);
        let (constraints, sat) = self.constraints_with_condition(state, clear)?;
        if sat {
            state.constraints = constraints;
        }
        Ok(sat)
    }

    /// Constrains the path to a true `failed()` return if one is feasible.
    pub(super) fn legacy_failed(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
    ) -> Result<bool, SymbolicError> {
        let Some(target) = executor.legacy_failed_target else { return Ok(false) };
        if state.test_revert_expected {
            return Err(SymbolicError::Unsupported(
                "legacy_assertions failed() after an expected test revert",
            ));
        }
        // The path cannot distinguish setup hooks from hooks installed by the test.
        if !state.storage_load_hooks.is_empty()
            || !state.storage_store_hooks.is_empty()
            || !state.mapping_storage_store_hooks.is_empty()
        {
            return Err(SymbolicError::Unsupported(
                "legacy_assertions failed() with active storage hooks",
            ));
        }
        // Forge calls `failed()` with the block environment the test started with, on a state that
        // holds only the test contract, the cheatcode account, and the slots the test call changed.
        let mut call_state = state.clone();
        let root_calldata = call_state.root_calldata.take();
        call_state.block = SymbolicBlock::from_executor(&mut self.cx, executor);
        call_state.gas_price = SymExpr::constant(&mut self.cx, U256::from(executor.gas_price));
        call_state.pranks = SymbolicPranks::from_executor(&mut self.cx, executor)?;
        call_state.world.legacy_failed_target = Some(target);
        let calldata = SymBytes::concrete(&mut self.cx, ITest::failedCall::SELECTOR.to_vec());
        let calldata = SymCalldata::from_bytes(&mut self.cx, calldata);
        let mut call =
            self.prepare_sequence_call(executor, call_state, target, CALLER, calldata, vec![])?;
        // The call is part of the test's own check, not a path of its own.
        let mut call_paths = 0;
        while let Some(outcome) =
            self.execute_sequence_call_next(executor, &mut call, &mut call_paths)?
        {
            if outcome.state.world.legacy_failed_unmodeled {
                return Err(SymbolicError::Unsupported(LEGACY_FAILED_UNMODELED));
            }
            // Forge ignores reverts and returns too short to decode.
            if outcome.status != CallStatus::Success {
                continue;
            }
            let Some(len) = outcome.state.return_data.len_word.as_const() else {
                return Err(SymbolicError::Unsupported("symbolic failed() return data length"));
            };
            if len < U256::from(32) {
                continue;
            }
            let word = outcome.state.return_data.bytes.word_at(&mut self.cx, 0);
            let failed = word.nonzero_bool(&mut self.cx);
            if let Some(constraints) = self.constraints_for_condition(&outcome.state, failed)? {
                *state = outcome.state;
                state.world.legacy_failed_target = None;
                state.root_calldata = root_calldata;
                state.constraints = constraints;
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) fn handle_full_word_array_assertion(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        selector: [u8; 4],
        input_offset: &SymExpr,
        input_size: &SymExpr,
        maximum_input_size: usize,
    ) -> Result<CheatcodeOutcome, SymbolicError> {
        let with_message = matches!(
            selector,
            assertEq_15Call::SELECTOR
                | assertEq_17Call::SELECTOR
                | assertEq_19Call::SELECTOR
                | assertEq_21Call::SELECTOR
                | assertEq_23Call::SELECTOR
                | assertNotEq_15Call::SELECTOR
                | assertNotEq_17Call::SELECTOR
                | assertNotEq_19Call::SELECTOR
                | assertNotEq_21Call::SELECTOR
                | assertNotEq_23Call::SELECTOR
        );
        let head_size = 4 + if with_message { 3 } else { 2 } * 32;
        if maximum_input_size < head_size {
            return Err(SymbolicError::Unsupported("short symbolic array assertion CALL"));
        }

        let minimum_offset = state.lower_bound_usize(input_offset);
        let maximum_offset = state.upper_bound_usize(&mut self.cx, input_offset);
        let mut required_size = head_size;
        let mut layouts = [(0usize, 0usize); 2];

        let bounds = (input_offset, minimum_offset, maximum_offset);
        for (index, layout) in layouts.iter_mut().enumerate() {
            let offset = self
                .load_input_usize(state, bounds, 4 + index * 32)?
                .ok_or(SymbolicError::Unsupported("symbolic array assertion offset"))?;

            let length_offset = 4usize
                .checked_add(offset)
                .ok_or(SymbolicError::Unsupported("symbolic array assertion ABI decode"))?;
            let elements_offset = length_offset
                .checked_add(32)
                .ok_or(SymbolicError::Unsupported("symbolic array assertion ABI decode"))?;
            if elements_offset > maximum_input_size {
                return Err(SymbolicError::Unsupported("short symbolic array assertion CALL"));
            }
            let length = self
                .load_input_usize(state, bounds, length_offset)?
                .ok_or(SymbolicError::Unsupported("symbolic array assertion length"))?;
            let byte_length = length
                .checked_mul(32)
                .ok_or(SymbolicError::Unsupported("symbolic array assertion ABI decode"))?;
            let end = elements_offset
                .checked_add(byte_length)
                .ok_or(SymbolicError::Unsupported("symbolic array assertion ABI decode"))?;
            if end > maximum_input_size {
                return Err(SymbolicError::Unsupported("short symbolic array assertion CALL"));
            }
            required_size = required_size.max(end);
            *layout = (elements_offset, length);
        }

        // Forge decodes the message even when the assertion passes, so it must fit the input.
        if with_message {
            let length_offset = self
                .load_input_usize(state, bounds, 4 + 2 * 32)?
                .and_then(|offset| offset.checked_add(4))
                .ok_or(SymbolicError::Unsupported("symbolic array assertion message"))?;
            let data_offset = length_offset
                .checked_add(32)
                .ok_or(SymbolicError::Unsupported("symbolic array assertion message"))?;
            if data_offset > maximum_input_size {
                return Err(SymbolicError::Unsupported("short symbolic array assertion CALL"));
            }
            let end = self
                .load_input_usize(state, bounds, length_offset)?
                .and_then(|length| length.checked_add(data_offset))
                .ok_or(SymbolicError::Unsupported("symbolic array assertion message"))?;
            if end > maximum_input_size {
                return Err(SymbolicError::Unsupported("short symbolic array assertion CALL"));
            }
            required_size = required_size.max(end);
        }

        if !self.proves_expr_at_least(state, input_size, required_size)? {
            return Err(SymbolicError::Unsupported("symbolic array assertion CALL input size"));
        }

        let [(left_offset, left_len), (right_offset, right_len)] = layouts;
        let mut condition = if left_len == right_len {
            let mut equal = Vec::with_capacity(left_len);
            for element in 0..left_len {
                let offset = element
                    .checked_mul(32)
                    .ok_or(SymbolicError::Unsupported("symbolic array assertion ABI decode"))?;
                let left = state.memory.load_word_offset_with_bounds(
                    &mut self.cx,
                    input_offset,
                    left_offset
                        .checked_add(offset)
                        .ok_or(SymbolicError::Unsupported("symbolic array assertion ABI decode"))?,
                    minimum_offset,
                    maximum_offset,
                );
                let right = state.memory.load_word_offset_with_bounds(
                    &mut self.cx,
                    input_offset,
                    right_offset
                        .checked_add(offset)
                        .ok_or(SymbolicError::Unsupported("symbolic array assertion ABI decode"))?,
                    minimum_offset,
                    maximum_offset,
                );
                // Forge decodes a dirty `bool` as nonzero and a dirty `address` by its low bits.
                let (left, right) = match selector {
                    assertEq_14Call::SELECTOR
                    | assertEq_15Call::SELECTOR
                    | assertNotEq_14Call::SELECTOR
                    | assertNotEq_15Call::SELECTOR => {
                        let left = left.nonzero_bool(&mut self.cx);
                        let right = right.nonzero_bool(&mut self.cx);
                        (
                            SymExpr::bool_word(&mut self.cx, left),
                            SymExpr::bool_word(&mut self.cx, right),
                        )
                    }
                    assertEq_20Call::SELECTOR
                    | assertEq_21Call::SELECTOR
                    | assertNotEq_20Call::SELECTOR
                    | assertNotEq_21Call::SELECTOR => {
                        (left.address_operand(&mut self.cx), right.address_operand(&mut self.cx))
                    }
                    _ => (left, right),
                };
                equal.push(SymBoolExpr::eq(&mut self.cx, left, right));
            }
            SymBoolExpr::and(&mut self.cx, equal)
        } else {
            SymBoolExpr::constant(&mut self.cx, false)
        };
        if VmCalls::name_by_selector(selector) == Some("assertNotEq") {
            condition = condition.not(&mut self.cx);
        }
        self.handle_assertion(executor, state, condition, selector, None)
    }

    pub(super) fn set_expected_revert(
        &mut self,
        state: &mut PathState,
        data: ExpectedRevertData,
        reverter: Option<SymExpr>,
        count: u64,
        name: &str,
    ) -> CheatcodeOutcome {
        if state.expected_revert.is_some() || state.outer_expected_revert {
            return CheatcodeOutcome::Revert(error_string_return_data(
                &mut self.cx,
                &format!(
                    "vm.{name}: you must call another function prior to expecting a second revert"
                ),
            ));
        }
        state.expected_revert = Some(ExpectedRevert::new(data, reverter, count));
        state.first_failed_callee = None;
        CheatcodeOutcome::Continue(Vec::new())
    }

    fn expect_emit_from_args(
        &mut self,
        state: &mut PathState,
        args_offset: usize,
        checks: ExpectedEmitChecks,
        anonymous: bool,
        emitter_arg: Option<usize>,
        count_arg: Option<usize>,
    ) -> Result<CheatcodeOutcome, SymbolicError> {
        let emitter = emitter_arg
            .map(|index| read_abi_word_arg(&mut self.cx, &state.memory, args_offset, index))
            .transpose()?;
        let count = count_arg
            .map(|index| {
                read_abi_uint_arg::<u64>(
                    &mut self.cx,
                    state,
                    args_offset,
                    index,
                    "symbolic vm.expectEmit",
                )
            })
            .transpose()?
            .unwrap_or(1);
        // Like Forge, a new expectation goes before the found ones, which keep their order.
        let index = state
            .expected_emits
            .iter()
            .position(ExpectedEmit::found)
            .unwrap_or(state.expected_emits.len());
        state
            .expected_emits
            .insert(index, ExpectedEmit::new(checks, emitter, count, anonymous, state.call_depth));
        Ok(CheatcodeOutcome::Continue(Vec::new()))
    }

    #[expect(clippy::too_many_arguments)]
    pub(super) fn set_expected_call(
        &mut self,
        state: &mut PathState,
        callee: SymExpr,
        value: Option<U256>,
        gas: Option<u64>,
        min_gas: Option<u64>,
        data: SymBytes,
        count: Option<u64>,
    ) -> Result<CheatcodeOutcome, SymbolicError> {
        let expected = ExpectedCall::new(callee, value, gas, min_gas, data, count);
        let conflicts = state
            .expected_calls
            .iter()
            .filter_map(|call| call.conflict_condition(&mut self.cx, &expected))
            .collect();
        let conflict = SymBoolExpr::or(&mut self.cx, conflicts);
        let (constraints, may_conflict) =
            self.constraints_with_condition(state, conflict.clone())?;
        if !may_conflict {
            register_expected_call(&mut state.expected_calls, &mut self.cx, expected);
            return Ok(CheatcodeOutcome::Continue(Vec::new()));
        }

        let message = if count.is_some() {
            "counted expected calls can only bet set once"
        } else {
            "cannot overwrite a counted expectCall with a non-counted expectCall"
        };
        let revert = error_string_return_data(&mut self.cx, message);
        if conflict.as_const().is_some() {
            return Ok(CheatcodeOutcome::Revert(revert));
        }
        // Symbolic callees or data conflict only for some values.
        let mut passing = state.clone();
        passing.constraints.push(conflict.not(&mut self.cx));
        passing.defer_feasibility_check();
        register_expected_call(&mut passing.expected_calls, &mut self.cx, expected);
        state.constraints = constraints;
        Ok(CheatcodeOutcome::Fork { passing: Box::new(passing), revert: Some(revert) })
    }

    pub(super) fn set_expected_create(
        &mut self,
        state: &mut PathState,
        bytecode: Vec<u8>,
        deployer: SymExpr,
        kind: CreateKind,
    ) -> CheatcodeOutcome {
        state.expected_creates.push(ExpectedCreate::new(bytecode, deployer, kind));
        CheatcodeOutcome::Continue(Vec::new())
    }

    #[expect(clippy::too_many_arguments)]
    pub(super) fn deploy_code_cheatcode_if_needed(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        used_paths: usize,
        is_static: bool,
        selector: [u8; 4],
        gas: &SymExpr,
        in_offset: usize,
        input_size: &SymExpr,
        in_size: usize,
        out_offset: SymExpr,
        out_size: &BoundedCopySize,
    ) -> Result<Option<StepOutcome>, SymbolicError> {
        const REASON: &str = "symbolic vm.deployCode CALL input size";
        let args_offset = in_offset + 4;
        // Forge's overloads take the artifact, then optional constructor args and value.
        let (has_args, has_value) = match selector {
            deployCode_0Call::SELECTOR => (false, false),
            deployCode_1Call::SELECTOR => (true, false),
            deployCode_2Call::SELECTOR => (false, true),
            deployCode_3Call::SELECTOR => (true, true),
            _ => return Ok(None),
        };
        // The constructor runs with the gas of the call.
        self.ensure_no_gas_limit(gas)?;
        // Forge's decoder rejects an input that ends before an argument, so every feasible input
        // size must hold the artifact and the constructor args. Check that before reading them.
        let mut required = 4 + 32 * (1 + usize::from(has_args) + usize::from(has_value));
        for index in 0..1 + usize::from(has_args) {
            let offset = read_abi_word_arg(&mut self.cx, &state.memory, args_offset, index)?;
            let offset = state.expect_constrained_usize(&mut self.cx, offset, REASON)?;
            if offset.checked_add(4 + 32).is_none_or(|end| end > in_size) {
                return Err(SymbolicError::Unsupported(REASON));
            }
            let len = state.memory.load_word(&mut self.cx, args_offset + offset)?;
            let len = state.expect_constrained_usize(&mut self.cx, len, REASON)?;
            let end = offset
                .checked_add(4 + 32)
                .and_then(|start| start.checked_add(len))
                .ok_or(SymbolicError::Unsupported(REASON))?;
            required = required.max(end);
        }
        if required > in_size || !self.proves_expr_at_least(state, input_size, required)? {
            return Err(SymbolicError::Unsupported(REASON));
        }
        let artifact = read_abi_string_arg(
            &mut self.cx,
            &state.memory,
            args_offset,
            0,
            "symbolic vm.deployCode",
        )?;
        let constructor_args = if has_args {
            read_abi_symbolic_dynamic_bytes_arg(
                &mut self.cx,
                state,
                args_offset,
                1,
                in_size,
                "symbolic vm.deployCode args",
            )?
        } else {
            SymBytes::empty(&mut self.cx)
        };
        let value = if has_value {
            read_abi_word_arg(&mut self.cx, &state.memory, args_offset, 1 + usize::from(has_args))?
        } else {
            SymExpr::zero(&mut self.cx)
        };

        self.deploy_code_cheatcode_call(
            executor,
            state,
            worklist,
            used_paths,
            is_static,
            artifact,
            constructor_args,
            value,
            out_offset,
            out_size,
        )
        .map(Some)
    }

    #[expect(clippy::too_many_arguments)]
    pub(super) fn deploy_code_cheatcode_call(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        used_paths: usize,
        is_static: bool,
        artifact: String,
        constructor_args: SymBytes,
        value: SymExpr,
        out_offset: SymExpr,
        out_size: &BoundedCopySize,
    ) -> Result<StepOutcome, SymbolicError> {
        // Like Forge, a static cheatcode call reverts with no data before the artifact lookup.
        if is_static {
            let return_data = SymReturnData::empty(&mut self.cx);
            revert_cheatcode_call(&mut self.cx, state, out_offset, out_size, return_data)?;
            return Ok(StepOutcome::Continue);
        }

        let artifact = artifact_code(&mut self.cx, executor, "deployCode", &artifact, false)?;
        let artifact = match artifact {
            Ok(artifact) => artifact,
            Err(return_data) => {
                revert_cheatcode_call(&mut self.cx, state, out_offset, out_size, return_data)?;
                return Ok(StepOutcome::Continue);
            }
        };
        // Like Forge, initcode above the EIP-3860 limit fails the cheatcode before it takes a
        // prank or changes any state.
        if artifact
            .len()
            .checked_add(constructor_args.len())
            .is_none_or(|len| len > executor.max_initcode_size)
        {
            let return_data = error_string_return_data(
                &mut self.cx,
                "vm.deployCode: initcode size limit exceeded",
            );
            revert_cheatcode_call(&mut self.cx, state, out_offset, out_size, return_data)?;
            return Ok(StepOutcome::Continue);
        }

        // Like Forge, the CREATE applies and consumes a pending prank.
        state.resolve_prank_addresses(
            &mut self.cx,
            executor,
            false,
            true,
            self.equivalence.is_some(),
        );
        let (creator, creator_word, callee_pranks) = state.prank_deploy_code(&mut self.cx);
        // The address below derives from a concrete creator.
        if state.constrained_word(&mut self.cx, &creator_word).map(word_to_address) != Some(creator)
        {
            return Err(SymbolicError::Unsupported("symbolic vm.deployCode creator"));
        }
        let initcode = if let Some(args) = constructor_args.as_concrete_slice() {
            SymCode::concrete(&mut self.cx, [artifact.as_slice(), args].concat())
        } else {
            let artifact = SymBytes::concrete(&mut self.cx, artifact);
            let initcode = SymBytes::concat(&mut self.cx, [artifact, constructor_args]);
            SymCode::from_bytes(&mut self.cx, initcode)
        };

        // Like Forge, a creator that cannot pay the value fails the CREATE before it bumps the
        // nonce, and the cheatcode reverts with the data of a CREATE that fails before its frame.
        if state.constrained_word(&mut self.cx, &value).is_none_or(|value| !value.is_zero()) {
            let balance = state.balance(&mut self.cx, executor, creator)?;
            let invalid = SymBoolExpr::cmp(&mut self.cx, SymCmpOp::Ult, balance, value.clone());
            if self.fork_cheatcode_revert(
                state,
                worklist,
                invalid,
                &out_offset,
                out_size,
                |s, failure| s.create_failure_before_frame_data(executor, failure),
            )? {
                return Ok(StepOutcome::Continue);
            }
        }

        // The recorded split runs the cheatcode call again.
        if self.record_late_state_split(executor, state, &creator_word, &[AccountPart::Nonce]) {
            return Ok(StepOutcome::Continue);
        }
        let nonce = state.world.nonce(executor, creator)?;
        // EIP-2681: the create fails at a `u64::MAX` creator nonce, so the cheatcode reverts.
        if nonce == u64::MAX {
            let return_data = self.create_failure_before_frame_data(executor, state)?;
            revert_cheatcode_call(&mut self.cx, state, out_offset, out_size, return_data)?;
            return Ok(StepOutcome::Continue);
        }
        let created = creator.create(nonce);
        let created_word = SymExpr::constant(&mut self.cx, address_word(created));
        let parts = [AccountPart::Code, AccountPart::Nonce, AccountPart::Storage];
        if self.record_late_state_split(executor, state, &created_word, &parts) {
            return Ok(StepOutcome::Continue);
        }

        let mut failure_world = state.world.clone();
        failure_world.increment_nonce(&mut self.cx, executor, creator)?;
        // Like Forge, an address collision fails the CREATE after the nonce bump.
        let account = state.decided_address(&mut self.cx, &created_word).unwrap_or(created);
        if failure_world.has_code_or_nonce(&mut self.cx, executor, account)? {
            state.world = failure_world;
            let return_data = self.create_failure_before_frame_data(executor, state)?;
            revert_cheatcode_call(&mut self.cx, state, out_offset, out_size, return_data)?;
            return Ok(StepOutcome::Continue);
        }

        let calldata = SymBytes::empty(&mut self.cx);
        let calldata = SymCalldata::from_bytes(&mut self.cx, calldata);
        let mut frame =
            CallFrame::new(&mut self.cx, created, created, creator, value.clone(), false, calldata);
        frame.address_word = created_word.clone();
        frame.caller_word = creator_word;
        frame.is_constructor = true;
        // Isolation runs a `deployCode` from the test frame as its own transaction.
        let isolated = state.starts_isolated_transaction(executor);
        let mut child = state.child(frame);
        child.pranks = callee_pranks;
        state.share_cheatcode_access(executor, creator, &mut child);
        // Forge runs the constructor below the cheatcode call, one depth deeper than for a native
        // CREATE, in a nested EVM, so its call depth limit starts over even without isolation.
        child.call_depth += 1;
        child.call_depth_base = child.call_depth;
        child.world = failure_world.clone();
        if isolated {
            child.start_isolated_transaction(&mut self.cx);
        }
        child.world.mark_current_transaction_created(&mut self.cx, executor, created)?;
        child.world.set_nonce(created, 1);
        child.world.transfer(&mut self.cx, executor, creator, created, value.clone(), false)?;
        self.log_transfer(executor, &mut child, creator, created, value)?;

        let outcomes = self.execute_external_call(executor, child, &initcode, used_paths)?;
        if outcomes.is_empty() {
            return Ok(StepOutcome::AssumeRejected);
        }

        // Forge settles a `vm.expectRevert` from this frame at the CREATE, as for a native create.
        let expected_revert = state.expected_revert.clone();
        let expects_revert = expected_revert.is_some();
        let mut parents = VecDeque::with_capacity(outcomes.len());
        for mut outcome in outcomes {
            // Like a CREATE, a runtime over the code size limit or starting with 0xEF fails the
            // deployment. Forge reverts the cheatcode with that runtime, or with no data when the
            // CREATE ran as its own transaction or settles a `vm.expectRevert`.
            let runtime = &outcome.state.frame.return_data;
            let rejected_runtime = if !matches!(outcome.status, CallStatus::Success) {
                None
            } else if runtime_exceeds_code_size_limit(
                executor.max_code_size,
                executor.spec_id,
                runtime,
            ) {
                Some(InstrStop::CreateContractSizeLimit)
            } else if runtime_has_rejected_prefix(&mut self.cx, executor.spec_id, runtime)? {
                Some(InstrStop::CreateContractStartingWithEF)
            } else {
                None
            };
            if rejected_runtime.is_some() {
                outcome.status = CallStatus::Revert;
                if isolated || expects_revert {
                    outcome.state.frame.return_data = SymReturnData::empty(&mut self.cx);
                }
            }
            if !matches!(outcome.status, CallStatus::Success)
                && state.expected_revert.as_ref().is_some_and(ExpectedRevert::repeats_with_reverter)
            {
                return Err(SymbolicError::Unsupported(
                    "symbolic vm.expectRevert reverter count on CREATE",
                ));
            }
            // Forge records a reverting CREATE. Otherwise it records no reverter when the CREATE
            // settles a `vm.expectRevert`, and the failed cheatcode call for an outer one.
            let failed_callee = match outcome.status {
                CallStatus::Success => None,
                CallStatus::Revert if rejected_runtime.is_none() => Some(created_word.clone()),
                _ if expects_revert => None,
                CallStatus::Revert | CallStatus::ExceptionalHalt | CallStatus::Failure => {
                    Some(SymExpr::constant(&mut self.cx, address_word(CHEATCODE_ADDRESS)))
                }
            };
            // The status and data Forge matches against the expectation, when it can tell them.
            let settled_revert = match outcome.status {
                CallStatus::Revert => Some((
                    rejected_runtime.unwrap_or(InstrStop::Revert),
                    outcome.state.frame.return_data.clone(),
                )),
                _ => None,
            };
            // The CREATE ends the prank at its own depth, before the cheatcode call ends one.
            outcome.state.call_depth -= 1;
            outcome.state.end_call_prank();
            // Like Forge, a cheatcode CREATE leaves `vm.assumeNoRevert` for the next call.
            let joined = self.join_call_outcome(
                executor,
                state,
                &failure_world,
                outcome,
                failed_callee.as_ref(),
                None,
            );
            let joined = match joined? {
                // Forge matches the expectation against the status of the failed CREATE, and a
                // mismatch fails the cheatcode call with a `CheatcodeError` a caller can catch.
                JoinedCallOutcome::Failure(mut parent)
                    if let Some(expected) = &expected_revert
                        && let Some((status, return_data)) = &settled_revert =>
                {
                    let reverter = expected
                        .reverted_by(failed_callee.as_ref(), parent.first_failed_callee.as_ref());
                    if let Some(return_data) = self.expected_revert_mismatch_data(
                        executor,
                        expected,
                        reverter,
                        *status,
                        return_data,
                    )? {
                        parent.expected_revert = None;
                        parent.expected_revert_failed = true;
                        revert_cheatcode_call(
                            &mut self.cx,
                            &mut parent,
                            out_offset.clone(),
                            out_size,
                            return_data,
                        )?;
                        parents.push_back(parent);
                        continue;
                    }
                    // A reason can match the halt Forge names for a rejected runtime.
                    let mut expected = expected.clone();
                    parent.expected_revert = (!expected.consume_one()).then_some(expected);
                    JoinedCallOutcome::ExpectedRevert(parent)
                }
                joined => joined,
            };
            match joined {
                JoinedCallOutcome::Failure(parent) => {
                    *state = parent;
                    return Ok(StepOutcome::Failure);
                }
                JoinedCallOutcome::ExceptionalHalt(mut parent) => {
                    parent.return_data = SymReturnData::empty(&mut self.cx);
                    parent.copy_call_output_offset(&mut self.cx, out_offset.clone(), out_size)?;
                    parent.stack.push(SymExpr::zero(&mut self.cx))?;
                    parents.push_back(parent);
                }
                JoinedCallOutcome::ExpectedRevert(mut parent) => {
                    // Like a native CREATE, an expected revert returns Forge's dummy address.
                    let address =
                        SymExpr::constant(&mut self.cx, address_word(DUMMY_CREATE_ADDRESS));
                    let return_data = SymReturnData::from_words(&mut self.cx, vec![address]);
                    complete_cheatcode_call(
                        &mut self.cx,
                        &mut parent,
                        out_offset.clone(),
                        out_size,
                        return_data,
                    )?;
                    parents.push_back(parent);
                }
                JoinedCallOutcome::Success { mut parent, child, mut unmet_expected_revert } => {
                    // Like Forge's `create_end`, the CREATE settles a `vm.expectRevert` that
                    // internal mode leaves pending after a successful call.
                    if parent.expected_revert.take().is_some() {
                        unmet_expected_revert = Some("next call did not revert as expected");
                    }
                    parent.world = child.world;
                    if isolated {
                        parent.world.end_isolated_transaction(&failure_world);
                    }
                    if !parent.world.is_destroyed(created) {
                        parent
                            .world
                            .install_code(created, child.frame.return_data.to_code(&mut self.cx)?);
                    }
                    // Like a native CREATE, under an unmet `vm.expectRevert` the code stays
                    // deployed, but `expectCreate` does not count it and the cheatcode call
                    // reverts with a `CheatcodeError` the caller can catch.
                    if let Some(reason) = unmet_expected_revert {
                        let return_data = error_string_return_data(&mut self.cx, reason);
                        revert_cheatcode_call(
                            &mut self.cx,
                            &mut parent,
                            out_offset.clone(),
                            out_size,
                            return_data,
                        )?;
                        parents.push_back(parent);
                    } else {
                        let return_data =
                            SymReturnData::from_words(&mut self.cx, vec![created_word.clone()]);
                        complete_cheatcode_call(
                            &mut self.cx,
                            &mut parent,
                            out_offset.clone(),
                            out_size,
                            return_data,
                        )?;
                        parents.extend(self.observe_expected_create(
                            parent,
                            creator,
                            CreateKind::Create,
                            &child.frame.return_data,
                        )?);
                    }
                }
                JoinedCallOutcome::Revert { mut parent, child } => {
                    if rejected_runtime.is_some() {
                        // Like Forge, the failed cheatcode call is the reverter for
                        // `vm.assumeNoRevert` unless a call reverted earlier, also for an
                        // assumption this frame set.
                        let vm = SymExpr::constant(&mut self.cx, address_word(CHEATCODE_ADDRESS));
                        parent.first_reverted_callee.get_or_insert_with(|| vm.clone());
                        parent.reverter.get_or_insert(CHEATCODE_ADDRESS);
                        if let Some(assumption) = &mut parent.assume_no_revert_next_call {
                            assumption.reverted_by.get_or_insert(vm);
                        }
                        parent.expected_revert.clone_from(&state.expected_revert);
                        // The constructor ran a frame deeper, so a revert of this frame can meet
                        // the pending expectation.
                        if let Some(expected) = &mut parent.expected_revert {
                            expected.mark_deeper_frame_ran();
                        }
                    }
                    parent.return_data = child.frame.return_data;
                    parent.copy_call_output_offset(&mut self.cx, out_offset.clone(), out_size)?;
                    parent.stack.push(SymExpr::zero(&mut self.cx))?;
                    parents.push_back(parent);
                }
            }
        }

        Ok(self.resume_parent_paths(state, worklist, parents))
    }

    /// Settles `vm.expectCreate` for a completed create and returns the paths it continues on: one
    /// for each expectation the create may meet, and one where it meets none.
    ///
    /// Like Forge, the first expectation that matches takes the create.
    pub(super) fn observe_expected_create(
        &mut self,
        mut state: PathState,
        deployer: Address,
        kind: CreateKind,
        runtime: &SymReturnData,
    ) -> Result<Vec<PathState>, SymbolicError> {
        if state.expected_creates.is_empty() {
            return Ok(vec![state]);
        }
        let deployer = state.world.word_for_address(&mut self.cx, deployer);
        // An unrelated deployment may have symbolic immutable bytes in its runtime code.
        let conditions = state
            .expected_creates
            .iter()
            .filter_map(|expected| expected.deployer_match_condition(&mut self.cx, &deployer, kind))
            .collect::<Vec<_>>();
        let condition = SymBoolExpr::or(&mut self.cx, conditions);
        let (_, match_sat) = self.constraints_with_condition(&state, condition)?;
        if !match_sat {
            return Ok(vec![state]);
        }
        let bytecode = runtime.read_concrete(&mut self.cx, "symbolic expected create bytecode")?;
        let mut paths = Vec::new();
        for idx in 0..state.expected_creates.len() {
            let Some(condition) = state.expected_creates[idx].match_condition(
                &mut self.cx,
                &deployer,
                kind,
                &bytecode,
            ) else {
                continue;
            };
            let (match_constraints, match_sat) =
                self.constraints_with_condition(&state, condition.clone())?;
            let mismatch_condition = condition.not(&mut self.cx);
            let (mismatch_constraints, mismatch_sat) =
                self.constraints_with_condition(&state, mismatch_condition)?;

            if match_sat {
                let mut matched = state.clone();
                matched.constraints = match_constraints;
                matched.expected_creates.swap_remove(idx);
                paths.push(matched);
            }
            if !mismatch_sat {
                return Ok(paths);
            }
            state.constraints = mismatch_constraints;
        }

        paths.push(state);
        Ok(paths)
    }

    /// Returns the address words the CALL on top of the stack must decide before it runs, each
    /// with the known accounts to fork it over.
    ///
    /// `vm.etch` and the nonce cheatcodes through a free address fork over every known account
    /// and precompile, since they need concrete code and nonces. `vm.store` also decides arbitrary
    /// storage targets, where its explicit-slot mark survives a revert, and precompiles, where
    /// it reverts. `vm.resetNonce`, `vm.makePersistent`, and
    /// `vm.revokePersistent` fork the same way, since they would otherwise write an empty
    /// representative account. A call, CREATE, or `vm.deployCode` that writes the pranked
    /// caller's account state forks a free sender over the known accounts, and a call to a word
    /// another cheatcode aliased forks it over the precompiles and Forge's console. `vm.deal` and
    /// the rest of a `vm.store` write each account under a guard instead. A word written that way
    /// is decided only once a call targets it, a pranked call or CREATE takes it as caller or
    /// origin, or a cheatcode other than these writes and their reads takes it.
    pub(super) fn free_address_write_targets(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        kind: CallKind,
        is_cheatcode_call: bool,
        prank_writes: Option<(bool, bool)>,
    ) -> Result<Vec<(SymExpr, Vec<Address>)>, SymbolicError> {
        let Ok(target) = state.stack.peek(1).cloned() else { return Ok(Vec::new()) };
        let to = target.as_const().map(word_to_address);
        let in_offset_idx = match (kind, to) {
            (
                CallKind::Call | CallKind::StaticCall,
                Some(CHEATCODE_ADDRESS | SYMBOLIC_VM_COMPAT_ADDRESS),
            ) if is_cheatcode_call => {
                if matches!(kind, CallKind::Call) {
                    3
                } else {
                    2
                }
            }
            _ => {
                // Settle any guarded writes on the pranked caller or origin, and fork a pranked
                // caller (or origin in equivalence mode) only when the call writes its account
                // state.
                let mut words = Vec::new();
                let canonical_target = to
                    .is_none()
                    .then(|| state.link_known_symbolic_address_alias(&mut self.cx, &target));
                if let Some(canonical_target) = &canonical_target {
                    words = self.guarded_words(state, canonical_target, words);
                }
                let delegates = matches!(kind, CallKind::DelegateCall);
                let (caller, origin) = state.next_call_prank_words(&mut self.cx, delegates);
                let pranked = caller
                    .iter()
                    .chain(&origin)
                    .map(|word| state.link_known_symbolic_address_alias(&mut self.cx, word))
                    .collect::<Vec<_>>();
                words = self.known_guarded_words(executor, state, &pranked, words, true);
                // An alias without code, guarded or not, stands for an empty account, which a
                // precompile nothing touched yet differs from only once a call runs it. Forge's
                // console answers a CALL or STATICCALL whatever code its address has, and no hash
                // is assumed to name it. An equivalence check abstracts calls to unknown code,
                // precompiles included.
                if let Some(canonical_target) = canonical_target
                    && self.equivalence.is_none()
                    && state.world.has_alias(&canonical_target)
                {
                    let address = canonical_target.clone().address_operand(&mut self.cx);
                    let mut candidates = if state.world.alias_has_code(&canonical_target) {
                        Vec::new()
                    } else {
                        executor.precompile_addresses.clone()
                    };
                    if matches!(kind, CallKind::Call | CallKind::StaticCall)
                        && address.address_keccak().is_none()
                    {
                        candidates.push(HARDHAT_CONSOLE_ADDRESS);
                    }
                    // The run may have come to know accounts since it last forked the address.
                    if state.world.created_alias(&canonical_target).is_none() {
                        candidates.extend(state.world.concrete_alias_candidates(executor));
                    }
                    if !candidates.is_empty()
                        && state.constrained_word(&mut self.cx, &address).is_none()
                    {
                        words.push((canonical_target, candidates));
                    }
                }
                let (writes_caller, writes_origin) = prank_writes.unwrap_or((false, false));
                let written = caller
                    .filter(|_| writes_caller)
                    .into_iter()
                    .chain(origin.filter(|_| writes_origin));
                return Ok(self.pranked_words(executor, state, words, written));
            }
        };
        let (Ok(in_offset_expr), Ok(in_size)) = (
            state.stack.peek(in_offset_idx).cloned(),
            state.stack.peek(in_offset_idx + 1).cloned(),
        ) else {
            return Ok(Vec::new());
        };
        // A symbolic input size scans up to its bound; extra words only add forks.
        let in_size = match state.constrained_usize_checked(&mut self.cx, &in_size) {
            Some(Ok(size)) => size,
            Some(Err(_)) => return Ok(Vec::new()),
            None => self.solver_upper_bound_usize(
                state,
                &in_size,
                self.config.max_calldata_bytes as usize,
                "symbolic CALL input size",
            )?,
        };
        // Like the dispatcher, read an input at a symbolic offset with the offset bounds into a
        // scratch memory that holds it at offset 0.
        let mut scratch = SymMemory::default();
        let (memory, in_offset) = match state
            .constrained_word(&mut self.cx, &in_offset_expr)
            .and_then(|offset| usize::try_from(offset).ok())
        {
            Some(offset) => (&state.memory, offset),
            None => {
                let minimum_offset = state.lower_bound_usize(&in_offset_expr);
                let maximum_offset = state.upper_bound_usize(&mut self.cx, &in_offset_expr);
                let input = state.memory.read_bytes_offset_with_bounds(
                    &mut self.cx,
                    in_offset_expr.clone(),
                    in_size,
                    minimum_offset,
                    maximum_offset,
                );
                scratch.store_bytes(&mut self.cx, 0, input);
                (&scratch, 0)
            }
        };
        let selector =
            memory.read_bytes(&mut self.cx, in_offset, 4).right_aligned_word(&mut self.cx, 0, 4);
        let Some(selector) = self.constrained_word_with_solver(state, &selector)? else {
            return Ok(Vec::new());
        };
        let selector: [u8; 4] = selector.to_be_bytes::<32>()[28..].try_into().unwrap();
        let args_offset = in_offset + 4;
        let mut words = Vec::new();
        // The first argument to scan for guarded words.
        let mut first_scanned = 0;
        if to == Some(CHEATCODE_ADDRESS) {
            // An input without a word for every argument fails to decode, so the cheatcode reverts
            // before it takes any of them.
            let params = vm_params(selector);
            if in_size < 4 + 32 * params.len() {
                return Ok(words);
            }
            for (index, param) in params.iter().enumerate() {
                if *param == DynSolType::Address {
                    let account = read_abi_word_arg(&mut self.cx, memory, args_offset, index)?;
                    self.ensure_word_names_no_representative(state, account)?;
                }
            }
            let used_parts = match selector {
                getNonce_0Call::SELECTOR
                | getNonce_1Call::SELECTOR
                | setNonceCall::SELECTOR
                | setNonceUnsafeCall::SELECTOR
                | resetNonceCall::SELECTOR => {
                    &[AccountPart::Code, AccountPart::Nonce, AccountPart::Storage][..]
                }
                loadCall::SELECTOR => &[AccountPart::Storage],
                etchCall::SELECTOR
                | storeCall::SELECTOR
                | setArbitraryStorage_0Call::SELECTOR
                | setArbitraryStorage_1Call::SELECTOR
                | mockCall_0Call::SELECTOR
                | mockCall_1Call::SELECTOR
                | mockCall_2Call::SELECTOR
                | mockCall_3Call::SELECTOR
                | mockCallRevert_0Call::SELECTOR
                | mockCallRevert_1Call::SELECTOR
                | mockCallRevert_2Call::SELECTOR
                | mockCallRevert_3Call::SELECTOR
                | mockCalls_0Call::SELECTOR
                | mockCalls_1Call::SELECTOR => &[AccountPart::Code, AccountPart::Storage],
                _ => &[],
            };
            // On a fork, each address that the cheatcode takes may name an account of the chain.
            let used = if executor.active_fork_id.is_some() {
                params.iter().take_while(|param| **param == DynSolType::Address).count()
            } else {
                usize::from(!used_parts.is_empty())
            };
            for index in 0..used {
                // The caller forks on the recorded split.
                let account = read_abi_word_arg(&mut self.cx, memory, args_offset, index)?;
                let parts = if index == 0 { used_parts } else { &[] };
                self.record_late_state_split(executor, state, &account, parts);
            }
            let store = selector == storeCall::SELECTOR;
            let store_word = store
                .then(|| read_abi_word_arg(&mut self.cx, memory, args_offset, 0))
                .transpose()?;
            let coinbase_word = (selector == coinbaseCall::SELECTOR)
                .then(|| read_abi_word_arg(&mut self.cx, memory, args_offset, 0))
                .transpose()?;
            let leading_words = if [
                etchCall::SELECTOR,
                setNonceCall::SELECTOR,
                setNonceUnsafeCall::SELECTOR,
                resetNonceCall::SELECTOR,
                makePersistent_0Call::SELECTOR,
                makePersistent_1Call::SELECTOR,
                makePersistent_2Call::SELECTOR,
                revokePersistent_0Call::SELECTOR,
            ]
            .contains(&selector)
                || (selector == allowCheatcodesCall::SELECTOR && executor.active_fork_id.is_some())
            {
                let count = vm_params(selector)
                    .iter()
                    .take_while(|param| **param == DynSolType::Address)
                    .count();
                first_scanned = count;
                (0..count)
                    .map(|index| read_abi_word_arg(&mut self.cx, memory, args_offset, index))
                    .collect::<Result<Vec<_>, _>>()?
            } else {
                Vec::new()
            };
            if let Some(word) = store_word {
                // The explicit-slot mark on an arbitrary account survives a revert. Decide
                // which of those accounts receives it before dispatching the write.
                first_scanned = 1;
                let word = state.link_known_symbolic_address_alias(&mut self.cx, &word);
                if state.decided_address(&mut self.cx, &word).is_none() {
                    words.push((word, state.world.arbitrary_store_candidates(executor)));
                }
            }
            if !leading_words.is_empty() {
                // These need concrete code and nonces, or write the account a free address names
                // on an empty representative account, whose state a later branch that fixes the
                // address would not see. So their leading addresses first fork over the known
                // accounts and precompiles they may name, even when another cheatcode already
                // aliased them. Only the low 160 bits name the account.
                for word in leading_words {
                    let word = state.link_known_symbolic_address_alias(&mut self.cx, &word);
                    if state.decided_address(&mut self.cx, &word).is_none() {
                        let mut candidates =
                            state.world.concrete_alias_candidates_with_precompiles(executor);
                        let address = word.clone().address_operand(&mut self.cx);
                        if selector == etchCall::SELECTOR && address.address_keccak().is_none() {
                            // Each call to a free address names this account too, and no hash is
                            // assumed to name it.
                            candidates.push(SYMBOLIC_VM_COMPAT_ADDRESS);
                        }
                        words.push((word, candidates));
                    }
                }
            }
            // `vm.deployCode` creates as the pranked sender.
            if [
                deployCode_0Call::SELECTOR,
                deployCode_1Call::SELECTOR,
                deployCode_2Call::SELECTOR,
                deployCode_3Call::SELECTOR,
            ]
            .contains(&selector)
            {
                words = self.create_prank_targets(executor, state, words);
            }
            if let Some(word) = coinbase_word {
                words =
                    self.known_pranked_words(executor, state, std::slice::from_ref(&word), words);
            }
            // These take their other arguments as symbolic words, so a guarded word there, such
            // as a storage slot hashed from it, needs no decision.
            if store
                || [
                    dealCall::SELECTOR,
                    loadCall::SELECTOR,
                    getNonce_0Call::SELECTOR,
                    getNonce_1Call::SELECTOR,
                ]
                .contains(&selector)
            {
                return Ok(words);
            }
        } else if to == Some(SYMBOLIC_VM_COMPAT_ADDRESS)
            && in_size >= 36
            && matches!(
                SymbolicVmCheatcode::from_selector(selector),
                Some(
                    SymbolicVmCheatcode::CreateCalldata {
                        target: CreateCalldataTarget::Address,
                        ..
                    } | SymbolicVmCheatcode::EnableSymbolicStorage
                        | SymbolicVmCheatcode::SnapshotStorage
                )
            )
        {
            let word = read_abi_word_arg(&mut self.cx, memory, args_offset, 0)?;
            self.ensure_word_names_no_representative(state, word.clone())?;
            let parts = [AccountPart::Code, AccountPart::Storage];
            self.record_late_state_split(executor, state, &word, &parts);
            words = self.known_pranked_words(executor, state, std::slice::from_ref(&word), words);
            let enabled = state.link_known_symbolic_address_alias(&mut self.cx, &word);
            if SymbolicVmCheatcode::from_selector(selector)
                == Some(SymbolicVmCheatcode::EnableSymbolicStorage)
                && !words.iter().any(|(word, _)| *word == enabled)
                && state.decided_address(&mut self.cx, &enabled).is_none()
            {
                // Later reads of the account that has the storage have to see the known account
                // that the address may name.
                words.push((enabled, state.world.concrete_alias_candidates(executor)));
            }
        }
        if !state.world.has_guarded_addresses() {
            return Ok(words);
        }
        let memory = match state
            .constrained_word(&mut self.cx, &in_offset_expr)
            .and_then(|offset| usize::try_from(offset).ok())
        {
            Some(_) => &state.memory,
            None => &scratch,
        };
        let raw_args = (first_scanned..in_size.saturating_sub(4) / 32)
            .map(|index| read_abi_word_arg(&mut self.cx, memory, args_offset, index))
            .collect::<Result<Vec<_>, _>>()?;
        let args = raw_args
            .into_iter()
            .map(|word| state.link_known_symbolic_address_alias(&mut self.cx, &word))
            .collect::<Vec<_>>();
        Ok(self.known_guarded_words(executor, state, &args, words, false))
    }

    /// Adds to `words` the guarded words that `exprs` mention, retaining candidates from each
    /// word's guard that the run knows (since an untouched precompile acts like an empty account
    /// until a call decides it). When `include_all_known` is set (for pranked caller and origin
    /// words), also extends each word's candidates with every concrete account the run currently
    /// knows so accounts deployed after a guarded write to the prank word are still checked when
    /// the prank is applied.
    pub(super) fn known_guarded_words(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &PathState,
        exprs: &[SymExpr],
        mut words: Vec<(SymExpr, Vec<Address>)>,
        include_all_known: bool,
    ) -> Vec<(SymExpr, Vec<Address>)> {
        let mut guarded = Vec::new();
        for expr in exprs {
            guarded = self.guarded_words(state, expr, guarded);
        }
        if guarded.is_empty() {
            return words;
        }
        let known = state.world.concrete_alias_candidates(executor);
        for (word, mut candidates) in guarded {
            candidates.retain(|address| {
                !executor.is_listed_precompile(*address) || known.contains(address)
            });
            if include_all_known {
                candidates.extend(known.iter().copied());
                candidates.sort_unstable();
                candidates.dedup();
            }
            if !candidates.is_empty() && !words.iter().any(|(other, _)| *other == word) {
                words.push((word, candidates));
            }
        }
        words
    }

    /// Adds to `words` the guarded words that `expr`, a call target or cheatcode argument the
    /// path constraints do not fix, mentions and the path does not fix either.
    fn guarded_words(
        &mut self,
        state: &PathState,
        expr: &SymExpr,
        mut words: Vec<(SymExpr, Vec<Address>)>,
    ) -> Vec<(SymExpr, Vec<Address>)> {
        if state.constrained_word(&mut self.cx, expr).is_some() {
            return words;
        }
        for (word, candidates) in state.world.guarded_words_in(expr) {
            if !words.iter().any(|(known, _)| *known == word)
                && state.constrained_word(&mut self.cx, &word).is_none()
            {
                words.push((word, candidates));
            }
        }
        words
    }

    /// Adds to `words` any unsplit pranked caller or origin words that `exprs` mention and the
    /// path does not yet fix, forking them over the known concrete accounts before consumers that
    /// require a concrete address.
    pub(super) fn known_pranked_words(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &PathState,
        exprs: &[SymExpr],
        mut words: Vec<(SymExpr, Vec<Address>)>,
    ) -> Vec<(SymExpr, Vec<Address>)> {
        if !state.world.has_pranked_addresses() {
            return words;
        }
        let mut candidates = None;
        for expr in exprs {
            let expr_addr = expr.clone().address_operand(&mut self.cx);
            if state.constrained_word(&mut self.cx, &expr_addr).is_some() {
                continue;
            }
            for pranked in state.world.pranked_words_in(expr) {
                if state.decided_address(&mut self.cx, &pranked).is_some() {
                    continue;
                }
                let known = candidates
                    .get_or_insert_with(|| state.world.concrete_alias_candidates(executor));
                if known.is_empty() {
                    continue;
                }
                if let Some((_, existing)) = words.iter_mut().find(|(word, _)| *word == pranked) {
                    existing.extend(known.iter().copied());
                    existing.sort_unstable();
                    existing.dedup();
                } else {
                    words.push((pranked, known.clone()));
                }
            }
        }
        words
    }

    /// Returns whether a non-cheatcode call needs an aliased pranked caller account: whenever
    /// it needs the origin, or when it bumps the caller's nonce or may send value from the stack.
    pub(super) fn call_writes_pranked_caller(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &PathState,
        kind: CallKind,
    ) -> bool {
        self.call_writes_pranked_origin(state)
            || (matches!(kind, CallKind::Call) && state.starts_isolated_transaction(executor))
            || (matches!(kind, CallKind::Call | CallKind::CallCode)
                && state.stack.peek(2).is_ok_and(|value| {
                    state.constrained_word(&mut self.cx, value).is_none_or(|word| !word.is_zero())
                }))
    }

    /// Returns whether a non-cheatcode call needs an aliased pranked origin account.
    pub(super) const fn call_writes_pranked_origin(&self, state: &PathState) -> bool {
        self.equivalence.is_some()
            || !state.expected_calls.is_empty()
            || !state.function_mocks.is_empty()
    }

    /// Settles guarded prank words and forks the pranked creator before a CREATE or
    /// `vm.deployCode`.
    pub(super) fn create_prank_targets(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        mut words: Vec<(SymExpr, Vec<Address>)>,
    ) -> Vec<(SymExpr, Vec<Address>)> {
        let (caller, origin) = state.next_call_prank_words(&mut self.cx, false);
        let pranked = caller.iter().chain(&origin).cloned().collect::<Vec<_>>();
        words = self.known_guarded_words(executor, state, &pranked, words, true);
        let written = caller.into_iter().chain(origin.filter(|_| self.equivalence.is_some()));
        self.pranked_words(executor, state, words, written)
    }

    /// Adds to `words` the `written` pranked caller and origin words the path does not fix, with
    /// the known accounts they may name. `vm.prank` leaves them free, so a call or CREATE that
    /// writes their account state forks them over the accounts known then, including ones the run
    /// learned after the prank.
    pub(super) fn pranked_words(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        mut words: Vec<(SymExpr, Vec<Address>)>,
        written: impl IntoIterator<Item = SymExpr>,
    ) -> Vec<(SymExpr, Vec<Address>)> {
        for raw_word in written {
            let word = state.link_known_symbolic_address_alias(&mut self.cx, &raw_word);
            if state.decided_address(&mut self.cx, &word).is_some() {
                continue;
            }
            let candidates = state.world.concrete_alias_candidates(executor);
            match words.iter_mut().find(|(known, _)| *known == word) {
                Some((_, known)) => {
                    known.extend(candidates);
                    known.sort_unstable();
                    known.dedup();
                }
                None => words.push((word, candidates)),
            }
        }
        words
    }

    /// Guards each of `words` for the candidates a fork is about to decide.
    ///
    /// An alias another cheatcode gave a word stands for the accounts the fork rules out, so a
    /// branch that fixes the word to a known account sees that account once the path settles
    /// the word.
    pub(super) fn guard_free_address_words(
        &mut self,
        state: &mut PathState,
        words: &[(SymExpr, Vec<Address>)],
    ) {
        for (word, candidates) in words {
            state.world.guard_symbolic_address(word, candidates, false);
        }
    }

    /// Forks an address word over `candidates`, concrete accounts the run knows, so a cheatcode
    /// write through it can land on one of them, or so a guarded word is decided. Accounts the
    /// run has not seen yet stay outside. The active precompiles do not count toward the
    /// candidate limit, since every run knows them.
    #[expect(clippy::too_many_arguments)]
    pub(super) fn branch_free_address_write_if_needed(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        pre_call_state: &PathState,
        call_pc: usize,
        target: &SymExpr,
        candidates: &[Address],
    ) -> Result<bool, SymbolicError> {
        // Only the low 160 bits name an account, also for a word passed as a plain integer.
        let address = target.clone().address_operand(&mut self.cx);
        if candidates.iter().filter(|address| !executor.is_listed_precompile(**address)).count()
            > MAX_FREE_ADDRESS_ALIAS_CANDIDATES
        {
            // A path that fixes the address only through the solver, such as with two bounds,
            // needs no fork: record the value it implies, as the fork would.
            let Some(value) = self.constrained_word_with_solver(state, &address)? else {
                return Err(SymbolicError::Unsupported(
                    "symbolic cheatcode address with too many alias candidates",
                ));
            };
            let eq = SymBoolExpr::eq_word_const(&mut self.cx, &address, value);
            state.constraints.push(eq);
            if !candidates.contains(&word_to_address(value)) {
                state.world.exclude_guarded_candidates(target, candidates);
            }
            return Ok(false);
        }
        for &candidate in candidates {
            let eq = SymBoolExpr::eq_word_const(&mut self.cx, &address, address_word(candidate));
            let neq = eq.clone().not(&mut self.cx);
            // An earlier fork, such as one at an earlier pranked call, already ruled it out.
            if state.constraints.contains(&neq) {
                continue;
            }
            let (eq_constraints, eq_sat) = self.constraints_with_condition(state, eq)?;
            let (neq_constraints, neq_sat) = self.constraints_with_condition(state, neq)?;
            match (eq_sat, neq_sat) {
                (true, true) => {
                    for constraints in [eq_constraints, neq_constraints] {
                        let mut branch = pre_call_state.clone();
                        branch.pc = call_pc;
                        branch.constraints = constraints;
                        worklist.push_back(branch);
                    }
                    return Ok(true);
                }
                (true, false) => {
                    state.constraints = eq_constraints;
                    return Ok(false);
                }
                (false, true) => state.constraints = neq_constraints,
                (false, false) => return Ok(false),
            }
        }
        // The path rules out every candidate, so a guarded word may stand for its
        // representative account again.
        state.world.exclude_guarded_candidates(target, candidates);
        Ok(false)
    }

    pub(super) fn branch_accesses_cheatcode_if_needed(
        &mut self,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        selector: [u8; 4],
        in_offset: usize,
        out_offset: SymExpr,
        out_size: &BoundedCopySize,
    ) -> Result<Option<StepOutcome>, SymbolicError> {
        if selector != accessesCall::SELECTOR {
            return Ok(None);
        }

        let Some(record) = state.access_record.clone() else {
            return Ok(None);
        };
        let target = read_abi_word_arg(&mut self.cx, &state.memory, in_offset + 4, 0)?;
        let addresses = record.addresses();
        if addresses.is_empty() {
            return Ok(None);
        }

        let mut branches = VecDeque::new();
        let mut matched_conditions = Vec::new();
        for address in addresses {
            let account = state.world.word_for_address(&mut self.cx, address);
            let condition = target.same_address_condition(&mut self.cx, &account);
            matched_conditions.push(condition.clone());
            if let Some(constraints) = self.constraints_for_condition(state, condition)? {
                let mut branch = state.clone();
                branch.constraints = constraints;
                let return_data = accesses_return_data(&mut self.cx, Some(&record), address);
                complete_cheatcode_call(
                    &mut self.cx,
                    &mut branch,
                    out_offset.clone(),
                    out_size,
                    return_data,
                )?;
                branches.push_back(branch);
            }
        }

        let unmatched_conditions =
            matched_conditions.into_iter().map(|condition| condition.not(&mut self.cx)).collect();
        let unmatched_condition = SymBoolExpr::and(&mut self.cx, unmatched_conditions);
        if let Some(constraints) = self.constraints_for_condition(state, unmatched_condition)? {
            let mut branch = state.clone();
            branch.constraints = constraints;
            let return_data = accesses_return_data(&mut self.cx, Some(&record), Address::ZERO);
            complete_cheatcode_call(&mut self.cx, &mut branch, out_offset, out_size, return_data)?;
            branches.push_back(branch);
        }

        Ok(Some(self.resume_parent_paths(state, worklist, branches)))
    }

    pub(super) fn accesses_return_data_for_target(
        &mut self,
        state: &mut PathState,
        target: SymExpr,
    ) -> Result<SymReturnData, SymbolicError> {
        let Some(record) = state.access_record.clone() else {
            return Ok(accesses_return_data(&mut self.cx, None, Address::ZERO));
        };

        let addresses = record.addresses();
        if addresses.is_empty() {
            return Ok(accesses_return_data(&mut self.cx, Some(&record), Address::ZERO));
        }

        for address in addresses {
            let account = state.world.word_for_address(&mut self.cx, address);
            let condition = target.same_address_condition(&mut self.cx, &account);
            let (match_constraints, match_sat) =
                self.constraints_with_condition(state, condition.clone())?;
            let mismatch_condition = condition.not(&mut self.cx);
            let (_, mismatch_sat) = self.constraints_with_condition(state, mismatch_condition)?;

            match (match_sat, mismatch_sat) {
                (true, false) => {
                    state.constraints = match_constraints;
                    return Ok(accesses_return_data(&mut self.cx, Some(&record), address));
                }
                (true, true) => {
                    return Err(SymbolicError::Unsupported("symbolic vm.accesses address"));
                }
                (false, _) => {}
            }
        }

        Ok(accesses_return_data(&mut self.cx, Some(&record), Address::ZERO))
    }

    /// Reverts a cheatcode call whose arguments Forge rejects, reading its input from `input`
    /// or, without one, the caller's memory. A check on symbolic arguments forks the path: the
    /// reverting branch completes here and the valid branch continues into the cheatcode.
    #[expect(clippy::too_many_arguments)]
    pub(super) fn branch_cheatcode_argument_check_if_needed(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        selector: [u8; 4],
        input: Option<&SymMemory>,
        in_offset: usize,
        out_offset: &SymExpr,
        out_size: &BoundedCopySize,
    ) -> Result<Option<StepOutcome>, SymbolicError> {
        let memory = input.unwrap_or(&state.memory);
        let args_offset = in_offset + 4;
        let (invalid, message) = if selector == randomUint_1Call::SELECTOR {
            let min = read_abi_word_arg(&mut self.cx, memory, args_offset, 0)?;
            let max = read_abi_word_arg(&mut self.cx, memory, args_offset, 1)?;
            (
                SymBoolExpr::cmp_word_expr(&mut self.cx, SymCmpOp::Ugt, &min, max),
                "vm.randomUint: min must be less than or equal to max",
            )
        } else {
            let u64_max = U256::from(u64::MAX);
            let (index, max, message) = match selector {
                chainIdCall::SELECTOR => {
                    (0, u64_max, "vm.chainId: chain ID must be less than 2^64")
                }
                feeCall::SELECTOR => (0, u64_max, "vm.fee: base fee must be less than 2^64"),
                txGasPriceCall::SELECTOR => {
                    (0, u64_max, "vm.txGasPrice: gas price must be less than 2^64")
                }
                // Like Forge, the hard fork check comes first, in the cheatcode.
                blobBaseFeeCall::SELECTOR if executor.spec_id < SpecId::CANCUN => return Ok(None),
                blobBaseFeeCall::SELECTOR => (
                    0,
                    U256::from(u128::MAX),
                    "vm.blobBaseFee: blob base fee must be less than 2^128",
                ),
                setBlockhashCall::SELECTOR => {
                    (0, u64_max, "vm.setBlockhash: blockNumber must be less than 2^64")
                }
                computeCreateAddressCall::SELECTOR => {
                    (1, u64_max, "vm.computeCreateAddress: nonce must be less than 2^64")
                }
                _ => return Ok(None),
            };
            let word = read_abi_word_arg(&mut self.cx, memory, args_offset, index)?;
            (SymBoolExpr::cmp_word_const(&mut self.cx, SymCmpOp::Ugt, &word, max), message)
        };

        let reverted = self.fork_cheatcode_revert(
            state,
            worklist,
            invalid,
            out_offset,
            out_size,
            |this, _| Ok(error_string_return_data(&mut this.cx, message)),
        )?;
        Ok(reverted.then_some(StepOutcome::Continue))
    }

    #[expect(clippy::too_many_arguments)]
    pub(super) fn add_call_mock(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        callee: SymExpr,
        value: Option<U256>,
        data: SymBytes,
        returns: Vec<SymReturnData>,
        reverts: bool,
    ) -> Result<CheatcodeOutcome, SymbolicError> {
        // Like Forge, a codeless callee gets the one-byte code `0x00`, so Solidity's extcodesize
        // check before a high-level call passes.
        match state.decided_address(&mut self.cx, &callee) {
            Some(address) => {
                if state.world.extcode(&mut self.cx, executor, address)?.is_empty() {
                    let code = SymCode::concrete(&mut self.cx, vec![0]);
                    state.world.install_code(address, code);
                }
            }
            // A symbolic callee may be codeless, and that check would prune a path Forge runs.
            None => self.defer_incomplete("symbolic vm.mockCall callee"),
        }
        // Keep mocks in registration order, so the latest of equally specific mocks answers, as
        // in Forge, where it replaces an earlier one with the same calldata and value.
        if let Some(position) = state.call_mocks.iter().position(|mock| {
            mock.callee == callee
                && mock.value() == value
                && mock.data.same_bytes(&mut self.cx, &data)
        }) {
            state.call_mocks.remove(position);
        }
        state.call_mocks.push(CallMock::new(callee, value, data, returns, reverts));
        Ok(CheatcodeOutcome::Continue(Vec::new()))
    }

    pub(super) fn set_function_mock(
        &mut self,
        state: &mut PathState,
        callee: SymExpr,
        target: Address,
        data: SymBytes,
    ) -> CheatcodeOutcome {
        // Like `vm.mockCall`, a definition registered again becomes the latest.
        if let Some(position) = state
            .function_mocks
            .iter()
            .position(|mock| mock.matches_definition(&mut self.cx, &callee, &data))
        {
            state.function_mocks.remove(position);
        }
        state.function_mocks.push(FunctionMock::new(callee, target, data));
        CheatcodeOutcome::Continue(Vec::new())
    }

    pub(super) fn handle_foundry_cheatcode(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        selector: [u8; 4],
        in_offset: &SymExpr,
        input_size: &SymExpr,
        in_size: usize,
    ) -> Result<CheatcodeOutcome, SymbolicError> {
        if is_full_word_array_assertion(selector) {
            return self.handle_full_word_array_assertion(
                executor, state, selector, in_offset, input_size, in_size,
            );
        }
        let in_offset = in_offset.as_usize_or("symbolic cheatcode CALL input offset")?;
        let args_offset = in_offset + 4;
        self.prove_assertion_message_fits(state, selector, args_offset, input_size, in_size)?;
        let max_calldata_bytes = self.config.max_calldata_bytes as usize;

        let read_word =
            |cx: &mut SymCx, index| read_abi_word_arg(cx, &state.memory, args_offset, index);
        let read_constrained_word = |cx: &mut SymCx, index, reason| {
            read_abi_constrained_word_arg(cx, state, args_offset, index, reason)
        };
        let read_address = |cx: &mut SymCx, index, reason| {
            read_abi_constrained_address_arg(cx, state, args_offset, index, reason)
        };
        let read_account = |cx: &mut SymCx, index, reason| {
            read_abi_account_arg(cx, state, args_offset, index, reason)
        };
        let read_string = |cx: &mut SymCx, index, reason| {
            read_abi_string_arg(cx, &state.memory, args_offset, index, reason)
        };
        let read_dynamic_bytes = |cx: &mut SymCx, index, reason| {
            read_abi_dynamic_bytes_arg(cx, &state.memory, args_offset, index, reason)
        };
        let read_symbolic_bytes = |cx: &mut SymCx, index, limit, reason| {
            read_abi_symbolic_dynamic_byte_exprs_arg(cx, state, args_offset, index, limit, reason)
        };
        let assert_cmp = |this: &mut Self, state: &mut PathState, op, negate: bool| {
            let left = read_abi_word_arg(&mut this.cx, &state.memory, args_offset, 0)?;
            let right = read_abi_word_arg(&mut this.cx, &state.memory, args_offset, 1)?;
            let condition = SymBoolExpr::cmp(&mut this.cx, op, left, right);
            let condition = if negate { condition.not(&mut this.cx) } else { condition };
            this.handle_assertion(executor, state, condition, selector, Some(args_offset))
        };
        let assert_approx = |this: &mut Self, state: &mut PathState, signed, relative| {
            let left = read_abi_word_arg(&mut this.cx, &state.memory, args_offset, 0)?;
            let right = read_abi_word_arg(&mut this.cx, &state.memory, args_offset, 1)?;
            let max_delta = read_abi_word_arg(&mut this.cx, &state.memory, args_offset, 2)?;
            let condition =
                approx_eq_condition(&mut this.cx, left, right, max_delta, signed, relative);
            this.handle_assertion(executor, state, condition, selector, Some(args_offset))
        };

        match selector {
            assumeCall::SELECTOR => self.handle_assume(state, args_offset),
            assumeNoRevert_0Call::SELECTOR
            | assumeNoRevert_1Call::SELECTOR
            | assumeNoRevert_2Call::SELECTOR => {
                if state.assume_no_revert_next_call.is_some() {
                    return Err(SymbolicError::Unsupported("symbolic vm.assumeNoRevert overlap"));
                }
                let filters = if selector == assumeNoRevert_0Call::SELECTOR {
                    None
                } else {
                    let single = selector == assumeNoRevert_1Call::SELECTOR;
                    let mut values =
                        decode_cheatcode_args(&mut self.cx, state, selector, in_offset, in_size)?;
                    let value = values
                        .pop()
                        .ok_or(SymbolicError::Unsupported("symbolic vm.assumeNoRevert decode"))?;
                    Some(if single {
                        vec![dyn_potential_revert(&mut self.cx, &value)?]
                    } else {
                        dyn_potential_reverts(&mut self.cx, &value)?
                    })
                };
                state.assume_no_revert_next_call =
                    Some(AssumeNoRevert { filters, reverted_by: None });
                Ok(CheatcodeOutcome::Continue(Vec::new()))
            }
            recordLogs_0Call::SELECTOR | recordLogs_1Call::SELECTOR => {
                state.recorded_logs_filter = if selector == recordLogs_0Call::SELECTOR {
                    RecordedLogsFilter::default()
                } else {
                    let values =
                        decode_cheatcode_args(&mut self.cx, state, selector, in_offset, in_size)?;
                    RecordedLogsFilter {
                        emitters: dyn_array(&values[0], dyn_address)?,
                        selectors: dyn_array(&values[1], dyn_bytes32)?,
                    }
                };
                state.recorded_logs = Some(Vec::new());
                state.recorded_logs_generation += 1;
                Ok(CheatcodeOutcome::Continue(Vec::new()))
            }
            recordCall::SELECTOR => {
                state.access_record = Some(AccessRecord::default());
                Ok(CheatcodeOutcome::Continue(Vec::new()))
            }
            stopRecordCall::SELECTOR => {
                if let Some(record) = &mut state.access_record {
                    record.stop();
                }
                Ok(CheatcodeOutcome::Continue(Vec::new()))
            }
            accessesCall::SELECTOR => {
                let target = read_word(&mut self.cx, 0)?;
                Ok(CheatcodeOutcome::ContinueData(
                    self.accesses_return_data_for_target(state, target)?,
                ))
            }
            registerSloadHookCall::SELECTOR | registerSstoreHookCall::SELECTOR => {
                let target = read_account(&mut self.cx, 0, "symbolic storage hook target")?;
                let callback: [u8; 4] = state
                    .memory
                    .read_concrete(&mut self.cx, args_offset + 32, 4)?
                    .try_into()
                    .map_err(|_| SymbolicError::Unsupported("symbolic storage hook callback"))?;
                let hook =
                    StorageHook { callback_target: state.address, callback_selector: callback };
                if selector == registerSloadHookCall::SELECTOR {
                    state.storage_load_hooks.insert(target, hook);
                } else {
                    if state
                        .mapping_storage_store_hooks
                        .keys()
                        .any(|(address, _)| *address == target)
                    {
                        return Ok(CheatcodeOutcome::Revert(error_string_return_data(
                            &mut self.cx,
                            "cannot register raw SSTORE hook: mapping SSTORE hooks already exist for target",
                        )));
                    }
                    state.storage_store_hooks.insert(target, hook);
                }
                Ok(CheatcodeOutcome::Continue(Vec::new()))
            }
            registerMappingSstoreHookCall::SELECTOR => {
                let target = read_account(&mut self.cx, 0, "symbolic mapping storage hook target")?;
                let root =
                    read_constrained_word(&mut self.cx, 1, "symbolic mapping storage hook root")?;
                let callback: [u8; 4] = state
                    .memory
                    .read_concrete(&mut self.cx, args_offset + 64, 4)?
                    .try_into()
                    .map_err(|_| {
                        SymbolicError::Unsupported("symbolic mapping storage hook callback")
                    })?;
                let hook =
                    StorageHook { callback_target: state.address, callback_selector: callback };
                if state.storage_store_hooks.contains_key(&target) {
                    return Ok(CheatcodeOutcome::Revert(error_string_return_data(
                        &mut self.cx,
                        "cannot register mapping SSTORE hook: raw SSTORE hook already exists for target",
                    )));
                }
                state.mapping_hook_keccak_preimages.retain(|(account, _), _| *account != target);
                state.mapping_storage_store_hooks.insert((target, root), hook);
                // The compiler may have folded the slot of a mapping in a mapping entry.
                let root = SymExpr::constant(&mut self.cx, root);
                let code = state.world.extcode(&mut self.cx, executor, state.code_address)?;
                self.resolve_folded_slot(executor, state, &code, None, &root);
                Ok(CheatcodeOutcome::Continue(Vec::new()))
            }
            getRecordedLogsCall::SELECTOR | getRecordedLogsJsonCall::SELECTOR => {
                state.recorded_logs_generation += 1;
                let logs = state.recorded_logs.replace(Vec::new()).unwrap_or_default();
                Ok(CheatcodeOutcome::ContinueData(if selector == getRecordedLogsCall::SELECTOR {
                    recorded_logs_return_data(&mut self.cx, logs)
                } else {
                    recorded_logs_json_return_data(&mut self.cx, state, logs)?
                }))
            }
            expectRevert_0Call::SELECTOR
            | expectRevert_1Call::SELECTOR
            | expectRevert_2Call::SELECTOR
            | expectRevert_3Call::SELECTOR
            | expectRevert_4Call::SELECTOR
            | expectRevert_5Call::SELECTOR
            | expectRevert_6Call::SELECTOR
            | expectRevert_7Call::SELECTOR
            | expectRevert_8Call::SELECTOR
            | expectRevert_9Call::SELECTOR
            | expectRevert_10Call::SELECTOR
            | expectRevert_11Call::SELECTOR
            | expectPartialRevert_0Call::SELECTOR
            | expectPartialRevert_1Call::SELECTOR => {
                let mut data = ExpectedRevertData::Any;
                let mut reverter = None;
                let mut count = 1;
                // Only `expectPartialRevert` matches the selector alone.
                let partial = matches!(
                    selector,
                    expectPartialRevert_0Call::SELECTOR | expectPartialRevert_1Call::SELECTOR
                );
                for (index, param) in vm_params(selector).into_iter().enumerate() {
                    match param {
                        DynSolType::FixedBytes(4) => {
                            let bytes = read_abi_bytes4_words_arg(
                                &mut self.cx,
                                &state.memory,
                                args_offset,
                                index,
                            );
                            let bytes = SymBytes::exprs(&mut self.cx, bytes);
                            data = if partial {
                                ExpectedRevertData::Prefix(bytes)
                            } else {
                                ExpectedRevertData::Exact(bytes)
                            };
                        }
                        DynSolType::Bytes => {
                            let bytes = read_symbolic_bytes(
                                &mut self.cx,
                                index,
                                max_calldata_bytes,
                                "symbolic vm.expectRevert",
                            )?;
                            data = ExpectedRevertData::Exact(SymBytes::exprs(&mut self.cx, bytes));
                        }
                        DynSolType::Address => {
                            reverter = Some(read_word(&mut self.cx, index)?);
                        }
                        _ => {
                            count = read_abi_uint_arg::<u64>(
                                &mut self.cx,
                                state,
                                args_offset,
                                index,
                                "symbolic vm.expectRevert",
                            )?;
                        }
                    }
                }
                // Forge reads a zero count as "expect no revert", which is not modeled.
                if count == 0 {
                    return Err(SymbolicError::Unsupported("symbolic vm.expectRevert count 0"));
                }
                let name = if partial { "expectPartialRevert" } else { "expectRevert" };
                Ok(self.set_expected_revert(state, data, reverter, count, name))
            }
            expectEmitAnonymous_0Call::SELECTOR
            | expectEmitAnonymous_1Call::SELECTOR
            | expectEmitAnonymous_2Call::SELECTOR
            | expectEmitAnonymous_3Call::SELECTOR
            | expectEmit_0Call::SELECTOR
            | expectEmit_1Call::SELECTOR
            | expectEmit_2Call::SELECTOR
            | expectEmit_3Call::SELECTOR
            | expectEmit_4Call::SELECTOR
            | expectEmit_5Call::SELECTOR
            | expectEmit_6Call::SELECTOR
            | expectEmit_7Call::SELECTOR => {
                let params = vm_params(selector);
                let checks = match params.iter().filter(|param| **param == DynSolType::Bool).count()
                {
                    0 => ExpectedEmitChecks::default(),
                    4 => ExpectedEmitChecks::from_non_anonymous_args(
                        &mut self.cx,
                        state,
                        args_offset,
                    )?,
                    _ => ExpectedEmitChecks::from_anonymous_args(&mut self.cx, state, args_offset)?,
                };
                let emitter = params.iter().position(|param| *param == DynSolType::Address);
                let count = params.iter().position(|param| *param == DynSolType::Uint(64));
                let anonymous = matches!(
                    selector,
                    expectEmitAnonymous_0Call::SELECTOR
                        | expectEmitAnonymous_1Call::SELECTOR
                        | expectEmitAnonymous_2Call::SELECTOR
                        | expectEmitAnonymous_3Call::SELECTOR
                );
                self.expect_emit_from_args(state, args_offset, checks, anonymous, emitter, count)
            }
            expectCall_0Call::SELECTOR
            | expectCall_1Call::SELECTOR
            | expectCall_2Call::SELECTOR
            | expectCall_3Call::SELECTOR
            | expectCall_4Call::SELECTOR
            | expectCall_5Call::SELECTOR
            | expectCallMinGas_0Call::SELECTOR
            | expectCallMinGas_1Call::SELECTOR => {
                let callee = read_word(&mut self.cx, 0)?.address_operand(&mut self.cx);
                let mut value = None;
                let mut gas = None;
                let mut data = None;
                let mut count = None;
                for (index, param) in vm_params(selector).into_iter().enumerate().skip(1) {
                    match param {
                        DynSolType::Uint(256) => {
                            value = Some(read_constrained_word(
                                &mut self.cx,
                                index,
                                "symbolic vm.expectCall",
                            )?);
                        }
                        DynSolType::Bytes => {
                            data = Some(read_symbolic_bytes(
                                &mut self.cx,
                                index,
                                max_calldata_bytes,
                                "symbolic vm.expectCall",
                            )?);
                        }
                        _ => {
                            let arg = read_abi_uint_arg::<u64>(
                                &mut self.cx,
                                state,
                                args_offset,
                                index,
                                "symbolic vm.expectCall",
                            )?;
                            if data.is_some() { count = Some(arg) } else { gas = Some(arg) }
                        }
                    }
                }
                let data = SymBytes::exprs(&mut self.cx, data.unwrap_or_default());
                let (gas, min_gas) = if matches!(
                    selector,
                    expectCallMinGas_0Call::SELECTOR | expectCallMinGas_1Call::SELECTOR
                ) {
                    (None, gas)
                } else {
                    (gas, None)
                };
                self.set_expected_call(state, callee, value, gas, min_gas, data, count)
            }
            expectCreateCall::SELECTOR | expectCreate2Call::SELECTOR => {
                let bytecode =
                    read_dynamic_bytes(&mut self.cx, 0, "symbolic vm.expectCreate bytecode")?;
                let deployer = read_word(&mut self.cx, 1)?;
                let kind = if selector == expectCreateCall::SELECTOR {
                    CreateKind::Create
                } else {
                    CreateKind::Create2
                };
                Ok(self.set_expected_create(state, bytecode, deployer, kind))
            }
            clearMockedCallsCall::SELECTOR => {
                state.call_mocks.clear();
                Ok(CheatcodeOutcome::Continue(Vec::new()))
            }
            mockCall_0Call::SELECTOR
            | mockCall_1Call::SELECTOR
            | mockCall_2Call::SELECTOR
            | mockCall_3Call::SELECTOR
            | mockCallRevert_0Call::SELECTOR
            | mockCallRevert_1Call::SELECTOR
            | mockCallRevert_2Call::SELECTOR
            | mockCallRevert_3Call::SELECTOR => {
                let revert = matches!(
                    selector,
                    mockCallRevert_0Call::SELECTOR
                        | mockCallRevert_1Call::SELECTOR
                        | mockCallRevert_2Call::SELECTOR
                        | mockCallRevert_3Call::SELECTOR
                );
                let message =
                    if revert { "symbolic vm.mockCallRevert" } else { "symbolic vm.mockCall" };
                let params = vm_params(selector);
                let callee = read_word(&mut self.cx, 0)?.address_operand(&mut self.cx);
                let value = (params[1] == DynSolType::Uint(256))
                    .then(|| read_constrained_word(&mut self.cx, 1, message))
                    .transpose()?;
                let data_index = params.len() - 2;
                let data = if params[data_index] == DynSolType::FixedBytes(4) {
                    read_abi_bytes4_words_arg(&mut self.cx, &state.memory, args_offset, data_index)
                } else {
                    read_symbolic_bytes(&mut self.cx, data_index, max_calldata_bytes, message)?
                };
                let ret = read_abi_symbolic_dynamic_bytes_arg(
                    &mut self.cx,
                    state,
                    args_offset,
                    data_index + 1,
                    max_calldata_bytes,
                    message,
                )?;
                let ret = SymReturnData::from_bytes(&mut self.cx, ret);
                let data = SymBytes::exprs(&mut self.cx, data);
                self.add_call_mock(executor, state, callee, value, data, vec![ret], revert)
            }
            mockCalls_0Call::SELECTOR | mockCalls_1Call::SELECTOR => {
                let has_value = selector == mockCalls_1Call::SELECTOR;
                let (value, data_idx, ret_idx) = if has_value {
                    let value = read_constrained_word(&mut self.cx, 1, "symbolic vm.mockCalls")?;
                    (Some(value), 2, 3)
                } else {
                    (None, 1, 2)
                };
                let callee = read_word(&mut self.cx, 0)?.address_operand(&mut self.cx);
                let data = read_symbolic_bytes(
                    &mut self.cx,
                    data_idx,
                    max_calldata_bytes,
                    "symbolic vm.mockCalls data",
                )?;
                let returns = read_abi_symbolic_dynamic_bytes_array_arg(
                    &mut self.cx,
                    state,
                    args_offset,
                    ret_idx,
                    self.config.max_dynamic_length as usize,
                    max_calldata_bytes,
                )?;
                let data = SymBytes::exprs(&mut self.cx, data);
                self.add_call_mock(executor, state, callee, value, data, returns, false)
            }
            mockFunctionCall::SELECTOR => {
                // Like Forge's ABI decoding, keep only the address bits of the callee.
                let callee = read_word(&mut self.cx, 0)?.address_operand(&mut self.cx);
                let target = read_address(&mut self.cx, 1, "symbolic vm.mockFunction")?;
                let data = read_symbolic_bytes(
                    &mut self.cx,
                    2,
                    max_calldata_bytes,
                    "symbolic vm.mockFunction",
                )?;
                let data = SymBytes::exprs(&mut self.cx, data);
                Ok(self.set_function_mock(state, callee, target, data))
            }
            prank_0Call::SELECTOR
            | prank_1Call::SELECTOR
            | prank_2Call::SELECTOR
            | prank_3Call::SELECTOR
            | startPrank_0Call::SELECTOR
            | startPrank_1Call::SELECTOR
            | startPrank_2Call::SELECTOR
            | startPrank_3Call::SELECTOR => {
                let persistent = matches!(
                    selector,
                    startPrank_0Call::SELECTOR
                        | startPrank_1Call::SELECTOR
                        | startPrank_2Call::SELECTOR
                        | startPrank_3Call::SELECTOR
                );
                let (message, delegate_message) = if persistent {
                    ("symbolic vm.startPrank", "symbolic vm.startPrank delegatecall")
                } else {
                    ("symbolic vm.prank", "symbolic vm.prank delegatecall")
                };
                let params = vm_params(selector);
                if params.last() == Some(&DynSolType::Bool)
                    && read_abi_bool_arg(
                        &mut self.cx,
                        state,
                        args_offset,
                        params.len() - 1,
                        message,
                    )?
                {
                    return Err(SymbolicError::Unsupported(delegate_message));
                }
                // The call or CREATE the prank applies to forks a free sender and origin over the
                // accounts known then and resolves them, so the prank aliases no account yet.
                let mut read_address = |index| {
                    let word = read_word(&mut self.cx, index)?.address_operand(&mut self.cx);
                    let address = state
                        .decided_address(&mut self.cx, &word)
                        .unwrap_or_else(|| word.representative_symbolic_address());
                    Ok::<_, SymbolicError>((address, word))
                };
                let caller = read_address(0)?;
                let origin = (params.get(1) == Some(&DynSolType::Address))
                    .then(|| read_address(1))
                    .transpose()?;
                if let Some(error) = state.prank_overwrite_error(!persistent) {
                    let name = if persistent { "startPrank" } else { "prank" };
                    return Ok(CheatcodeOutcome::Revert(error_string_return_data(
                        &mut self.cx,
                        &format!("vm.{name}: {error}"),
                    )));
                }
                state.record_pranked_account(executor, caller.0);
                state.set_prank(caller, origin.map(|(_, word)| word), !persistent);
                Ok(CheatcodeOutcome::Continue(Vec::new()))
            }
            stopPrankCall::SELECTOR => {
                state.stop_prank();
                Ok(CheatcodeOutcome::Continue(Vec::new()))
            }
            readCallersCall::SELECTOR => {
                let words = state.read_callers_words(&mut self.cx);
                for word in &words {
                    self.observe_sender(word);
                }
                Ok(CheatcodeOutcome::Continue(words))
            }
            addrCall::SELECTOR => {
                let private_key = read_constrained_word(&mut self.cx, 0, "symbolic vm.addr")?;
                let address = private_key_address(&mut self.cx, private_key)?;
                let address = SymExpr::constant(&mut self.cx, address_word(address));
                Ok(CheatcodeOutcome::Continue(vec![address]))
            }
            sign_0Call::SELECTOR
            | sign_1Call::SELECTOR
            | signCompact_0Call::SELECTOR
            | signCompact_1Call::SELECTOR => {
                let compact =
                    [signCompact_0Call::SELECTOR, signCompact_1Call::SELECTOR].contains(&selector);
                let message = if compact { "symbolic vm.signCompact" } else { "symbolic vm.sign" };
                // The private key is the last of the four words of a `Wallet`.
                let wallet =
                    [sign_0Call::SELECTOR, signCompact_0Call::SELECTOR].contains(&selector);
                let key_index = if wallet { 3 } else { 0 };
                let private_key = read_constrained_word(&mut self.cx, key_index, message)?;
                let digest = read_word(&mut self.cx, key_index + 1)?;
                let words = if let Some(digest) = state.constrained_word(&mut self.cx, &digest) {
                    sign_hash_words(&mut self.cx, private_key, digest, compact)?
                } else {
                    let (words, constraints) =
                        sign_symbolic_hash_words(&mut self.cx, private_key, &digest, compact)?;
                    state.constraints.extend(constraints);
                    words
                };
                Ok(CheatcodeOutcome::Continue(words))
            }
            deriveKey_0Call::SELECTOR
            | deriveKey_1Call::SELECTOR
            | deriveKey_2Call::SELECTOR
            | deriveKey_3Call::SELECTOR => {
                let params = vm_params(selector);
                let mnemonic = read_string(&mut self.cx, 0, "symbolic vm.deriveKey")?;
                let index_arg = if params[1] == DynSolType::String { 2 } else { 1 };
                let path = if index_arg == 2 {
                    read_string(&mut self.cx, 1, "symbolic vm.deriveKey")?
                } else {
                    DEFAULT_DERIVATION_PATH_PREFIX.to_string()
                };
                let index = read_abi_uint_arg::<u32>(
                    &mut self.cx,
                    state,
                    args_offset,
                    index_arg,
                    "symbolic vm.deriveKey",
                )?;
                let language = (params.len() > index_arg + 1)
                    .then(|| read_string(&mut self.cx, index_arg + 1, "symbolic vm.deriveKey"))
                    .transpose()?;
                let private_key =
                    derive_private_key::<English>(&mnemonic, &path, index, language.as_deref())?;
                let private_key = SymExpr::constant(&mut self.cx, private_key);
                Ok(CheatcodeOutcome::Continue(vec![private_key]))
            }
            rememberKeyCall::SELECTOR => {
                let private_key =
                    read_constrained_word(&mut self.cx, 0, "symbolic vm.rememberKey")?;
                let address = private_key_address(&mut self.cx, private_key)?;
                state.wallets.insert(address);
                let address = SymExpr::constant(&mut self.cx, address_word(address));
                Ok(CheatcodeOutcome::Continue(vec![address]))
            }
            rememberKeys_0Call::SELECTOR | rememberKeys_1Call::SELECTOR => {
                let mnemonic = read_string(&mut self.cx, 0, "symbolic vm.rememberKeys")?;
                let path = read_string(&mut self.cx, 1, "symbolic vm.rememberKeys")?;
                let (language, count_index) = if selector == rememberKeys_1Call::SELECTOR {
                    (Some(read_string(&mut self.cx, 2, "symbolic vm.rememberKeys")?), 3)
                } else {
                    (None, 2)
                };
                let count = read_abi_uint_arg::<u32>(
                    &mut self.cx,
                    state,
                    args_offset,
                    count_index,
                    "symbolic vm.rememberKeys",
                )?;
                if count > MAX_REMEMBER_KEYS {
                    return Err(SymbolicError::Unsupported("symbolic vm.rememberKeys count"));
                }
                let mut addresses = Vec::with_capacity(count as usize);
                for index in 0..count {
                    let private_key = derive_private_key::<English>(
                        &mnemonic,
                        &path,
                        index,
                        language.as_deref(),
                    )?;
                    let address = private_key_address(&mut self.cx, private_key)?;
                    state.wallets.insert(address);
                    addresses.push(DynSolValue::Address(address));
                }
                Ok(CheatcodeOutcome::ContinueData(abi_concrete_value_return(
                    &mut self.cx,
                    DynSolValue::Array(addresses),
                )))
            }
            getWalletsCall::SELECTOR => {
                let wallets = DynSolValue::Array(
                    state.wallets.iter().copied().map(DynSolValue::Address).collect(),
                );
                Ok(CheatcodeOutcome::ContinueData(abi_concrete_value_return(&mut self.cx, wallets)))
            }
            storeCall::SELECTOR => {
                let (target, word) = read_abi_address_word_or_symbolic_slot_arg(
                    &mut self.cx,
                    state,
                    args_offset,
                    0,
                )?;
                if executor.is_listed_precompile(target) {
                    return Ok(CheatcodeOutcome::Revert(error_string_return_data(
                        &mut self.cx,
                        &format!("vm.store: cannot use precompile {target} as an argument"),
                    )));
                }
                let slot = state.memory.load_word(&mut self.cx, in_offset + 36)?;
                let value = state.memory.load_word(&mut self.cx, in_offset + 68)?;
                let code = state.world.extcode(&mut self.cx, executor, state.code_address)?;
                self.resolve_folded_slot(executor, state, &code, None, &slot);
                // Forge marks the slot explicit for good, so its reads return the journal value
                // even after a revert drops this write.
                let marked_slot = match state.constrained_word(&mut self.cx, &slot) {
                    Some(slot) => SymExpr::constant(&mut self.cx, slot),
                    None => slot.clone(),
                };
                // The call forked off the precompiles this write may name, where it reverts.
                for (address, condition) in
                    state.guard_free_address_write(&mut self.cx, executor, &word)
                {
                    if !executor.is_listed_precompile(address) {
                        state.world.guarded_sstore(
                            address,
                            slot.clone(),
                            value.clone(),
                            condition.clone(),
                        );
                        state.world.mark_cheatcode_stored_slot(
                            address,
                            marked_slot.clone(),
                            Some(condition),
                        );
                    }
                }
                state.world.mark_cheatcode_stored_slot(target, marked_slot, None);
                state.world.sstore(target, slot, value);
                Ok(CheatcodeOutcome::Continue(Vec::new()))
            }
            loadCall::SELECTOR => {
                let target = read_abi_address_word_arg(&mut self.cx, state, args_offset, 0)?;
                self.observe_account_storage(executor, state, target.clone())?;
                let slot = state.memory.load_word(&mut self.cx, in_offset + 36)?;
                let code = state.world.extcode(&mut self.cx, executor, state.code_address)?;
                self.resolve_folded_slot(executor, state, &code, None, &slot);
                let concrete_slot = state.constrained_word(&mut self.cx, &slot);
                let value =
                    state.world.load_word(&mut self.cx, executor, target, slot, concrete_slot)?;
                state.link_slot_symbols();
                Ok(CheatcodeOutcome::Continue(vec![value]))
            }
            setArbitraryStorage_0Call::SELECTOR | setArbitraryStorage_1Call::SELECTOR => {
                let target =
                    read_account(&mut self.cx, 0, "symbolic vm.setArbitraryStorage target")?;
                let overwrite = selector == setArbitraryStorage_1Call::SELECTOR
                    && !read_abi_constrained_word_arg(
                        &mut self.cx,
                        state,
                        args_offset,
                        1,
                        "symbolic vm.setArbitraryStorage overwrite flag",
                    )?
                    .is_zero();
                if !state.world.mark_arbitrary_storage(target, overwrite) {
                    return Err(SymbolicError::Unsupported(
                        "symbolic vm.setArbitraryStorage of storage that is already arbitrary or \
                         was read at a symbolic key, or after vm.cool, not modeled",
                    ));
                }
                Ok(CheatcodeOutcome::Continue(Vec::new()))
            }
            // A `Wallet` starts with its address.
            getNonce_0Call::SELECTOR | getNonce_1Call::SELECTOR => {
                let target = read_abi_address_word_arg(&mut self.cx, state, args_offset, 0)?;
                let nonce = state.world.nonce_word(&mut self.cx, executor, target)?;
                state.link_account_constraints();
                Ok(CheatcodeOutcome::Continue(vec![nonce]))
            }
            computeCreateAddressCall::SELECTOR => {
                let deployer = read_word(&mut self.cx, 0)?;
                let nonce = read_word(&mut self.cx, 1)?;
                let address = compute_create_address_word(&mut self.cx, state, deployer, nonce)?;
                Ok(CheatcodeOutcome::Continue(vec![address]))
            }
            computeCreate2Address_0Call::SELECTOR | computeCreate2Address_1Call::SELECTOR => {
                let salt = read_word(&mut self.cx, 0)?;
                let init_code_hash = read_word(&mut self.cx, 1)?;
                let deployer = if selector == computeCreate2Address_0Call::SELECTOR {
                    read_word(&mut self.cx, 2)?
                } else {
                    SymExpr::constant(&mut self.cx, address_word(DEFAULT_CREATE2_DEPLOYER))
                };
                let address = compute_create2_address_word(
                    &mut self.cx,
                    state,
                    deployer,
                    salt,
                    init_code_hash,
                )?;
                Ok(CheatcodeOutcome::Continue(vec![address]))
            }
            etchCall::SELECTOR => {
                let target =
                    read_abi_address_or_symbolic_slot_arg(&mut self.cx, state, args_offset, 0)?;
                if executor.is_listed_precompile(target) {
                    return Ok(CheatcodeOutcome::Revert(error_string_return_data(
                        &mut self.cx,
                        &format!("vm.etch: cannot use precompile {target} as an argument"),
                    )));
                }
                if executor.precompiles.contains(target) {
                    return Ok(CheatcodeOutcome::Revert(error_string_return_data(
                        &mut self.cx,
                        &format!("vm.etch: {}", native_precompile_etch_error(&target)),
                    )));
                }
                // Constant code is read whole. Other code is never longer than the input.
                let code = if let Ok(code) = read_abi_dynamic_bytes_arg(
                    &mut self.cx,
                    &state.memory,
                    args_offset,
                    1,
                    "symbolic vm.etch",
                ) {
                    let code = SymBytes::concrete(&mut self.cx, code);
                    SymCode::from_bytes(&mut self.cx, code)
                } else {
                    let code = read_abi_symbolic_dynamic_byte_exprs_arg(
                        &mut self.cx,
                        state,
                        args_offset,
                        1,
                        in_size,
                        "symbolic vm.etch",
                    )?;
                    SymCode::from_byte_exprs(&mut self.cx, code)
                };
                let delegation_prefix = SymBytes::concrete(&mut self.cx, vec![0xef, 0x01]);
                let delegation = code
                    .read_bytes(&mut self.cx, 0, delegation_prefix.len())
                    .prefix_condition(&mut self.cx, &delegation_prefix);
                if let Some(delegation) = delegation {
                    let valid = code
                        .eip7702_designator_condition(&mut self.cx)
                        .unwrap_or_else(|| SymBoolExpr::constant(&mut self.cx, false));
                    let invalid = valid.not(&mut self.cx);
                    let malformed = SymBoolExpr::and(&mut self.cx, vec![delegation, invalid]);
                    let (_, malformed_sat) = self.constraints_with_condition(state, malformed)?;
                    if malformed_sat {
                        return Err(SymbolicError::Unsupported("symbolic vm.etch EIP-7702 code"));
                    }
                }
                // Forge clears the EIP-2935 history ring when local code other than the history
                // contract's replaces it. The clear is not modeled for symbolic code, which
                // could equal the history contract's, for which Forge keeps the ring.
                let new_code = code.bytes().as_concrete_slice();
                if target == HISTORY_STORAGE_ADDRESS
                    && executor.active_fork_id.is_none()
                    && new_code != Some(&HISTORY_STORAGE_CODE[..])
                    && state.world.has_eip2935_history(&mut self.cx, executor)?
                {
                    let cleared = new_code.is_some()
                        && state.world.clear_eip2935_ring(&mut self.cx, executor)?;
                    if !cleared {
                        state.world.mark_eip2935_history_unknown();
                    }
                }
                let account = SymExpr::constant(&mut self.cx, address_word(target));
                self.observe_account_storage(executor, state, account)?;
                state.world.install_code(target, code);
                Ok(CheatcodeOutcome::Continue(Vec::new()))
            }
            getCodeCall::SELECTOR | getDeployedCodeCall::SELECTOR => {
                let artifact = read_string(&mut self.cx, 0, "symbolic vm.getCode")?;
                let deployed = selector == getDeployedCodeCall::SELECTOR;
                let name = if deployed { "getDeployedCode" } else { "getCode" };
                Ok(match artifact_code(&mut self.cx, executor, name, &artifact, deployed)? {
                    Ok(code) => CheatcodeOutcome::ContinueData(abi_concrete_bytes_return(
                        &mut self.cx,
                        &code,
                    )),
                    Err(return_data) => CheatcodeOutcome::Revert(return_data),
                })
            }
            dealCall::SELECTOR => {
                let (target, word) = read_abi_address_word_or_symbolic_slot_arg(
                    &mut self.cx,
                    state,
                    args_offset,
                    0,
                )?;
                let value = read_abi_word_arg(&mut self.cx, &state.memory, args_offset, 1)?;
                self.ensure_gas_modeled(&value)?;
                let value = state
                    .constrained_word(&mut self.cx, &value)
                    .map(|value| SymExpr::constant(&mut self.cx, value))
                    .unwrap_or(value);
                let mut writes = state.guard_free_address_write(&mut self.cx, executor, &word);
                writes.push((target, SymBoolExpr::constant(&mut self.cx, true)));
                for (address, condition) in writes {
                    state.set_persistent_balance(
                        &mut self.cx,
                        executor,
                        address,
                        value.clone(),
                        condition,
                    )?;
                }
                Ok(CheatcodeOutcome::Continue(Vec::new()))
            }
            setNonceCall::SELECTOR | setNonceUnsafeCall::SELECTOR => {
                let target =
                    read_abi_address_or_symbolic_slot_arg(&mut self.cx, state, args_offset, 0)?;
                if state.world.inductive_nonces() || state.world.has_symbolic_nonce(target) {
                    let nonce_word =
                        read_abi_word_arg(&mut self.cx, &state.memory, args_offset, 1)?;
                    let max = U256::from(u64::MAX);
                    let fits =
                        SymBoolExpr::cmp_word_const(&mut self.cx, SymCmpOp::Ule, &nonce_word, max);
                    let Some(fits_constraints) = self.constraints_for_condition(state, fits)?
                    else {
                        return Err(SymbolicError::Unsupported("symbolic vm.setNonce nonce"));
                    };
                    let over =
                        SymBoolExpr::cmp_word_const(&mut self.cx, SymCmpOp::Ugt, &nonce_word, max);
                    if self.constraints_for_condition(state, over)?.is_some() {
                        return Err(SymbolicError::Unsupported("symbolic vm.setNonce nonce"));
                    }
                    state.constraints = fits_constraints;
                    if selector == setNonceCall::SELECTOR {
                        let prev =
                            state.world.nonce_word_for_address(&mut self.cx, executor, target)?;
                        state.link_account_constraints();
                        let ge =
                            SymBoolExpr::cmp(&mut self.cx, SymCmpOp::Uge, nonce_word.clone(), prev);
                        let lt = ge.clone().not(&mut self.cx);
                        let ge_constraints = self.constraints_for_condition(state, ge)?;
                        let lt_constraints = self.constraints_for_condition(state, lt)?;
                        match (ge_constraints, lt_constraints) {
                            (Some(ge_c), Some(lt_c)) => {
                                let mut passing = state.clone();
                                passing.constraints = ge_c;
                                passing.set_persistent_symbolic_nonce(
                                    &mut self.cx,
                                    executor,
                                    target,
                                    nonce_word,
                                )?;
                                state.constraints = lt_c;
                                return Ok(CheatcodeOutcome::Fork {
                                    passing: Box::new(passing),
                                    revert: Some(error_string_return_data(
                                        &mut self.cx,
                                        "vm.setNonce: new nonce must be greater than or equal to current nonce",
                                    )),
                                });
                            }
                            (Some(ge_c), None) => {
                                state.constraints = ge_c;
                            }
                            (None, _) => {
                                return Ok(CheatcodeOutcome::Revert(error_string_return_data(
                                    &mut self.cx,
                                    "vm.setNonce: new nonce must be greater than or equal to current nonce",
                                )));
                            }
                        }
                    }
                    state.set_persistent_symbolic_nonce(
                        &mut self.cx,
                        executor,
                        target,
                        nonce_word,
                    )?;
                    return Ok(CheatcodeOutcome::Continue(Vec::new()));
                }
                let nonce = read_abi_constrained_word_arg(
                    &mut self.cx,
                    state,
                    args_offset,
                    1,
                    "symbolic vm.setNonce",
                )?;
                let Ok(nonce) = u64::try_from(nonce) else {
                    return Err(SymbolicError::Unsupported("symbolic vm.setNonce nonce"));
                };
                if selector == setNonceCall::SELECTOR {
                    let current = state.world.nonce(executor, target)?;
                    if nonce < current {
                        return Ok(CheatcodeOutcome::Revert(error_string_return_data(
                            &mut self.cx,
                            &format!(
                                "vm.setNonce: new nonce ({nonce}) must be strictly equal to or \
                                 higher than the account's current nonce ({current})"
                            ),
                        )));
                    }
                }
                state.set_persistent_nonce(executor, target, nonce)?;
                Ok(CheatcodeOutcome::Continue(Vec::new()))
            }
            resetNonceCall::SELECTOR => {
                let target =
                    read_abi_address_or_symbolic_slot_arg(&mut self.cx, state, args_offset, 0)?;
                let code = state.world.extcode(&mut self.cx, executor, target)?;
                // Like the concrete cheatcode, EIP-7702 delegated EOAs reset to 0.
                let delegated = code.eip7702_designator_condition(&mut self.cx);
                let is_eoa = if let Some(delegated) = delegated {
                    let (_, delegated_sat) =
                        self.constraints_with_condition(state, delegated.clone())?;
                    let not_delegated = delegated.not(&mut self.cx);
                    let (_, not_delegated_sat) =
                        self.constraints_with_condition(state, not_delegated)?;
                    if delegated_sat && not_delegated_sat {
                        return Err(SymbolicError::Unsupported(
                            "symbolic vm.resetNonce code prefix",
                        ));
                    }
                    delegated_sat
                } else {
                    code.is_empty()
                };
                let nonce = if is_eoa { 0 } else { 1 };
                if state.world.inductive_nonces() || state.world.has_symbolic_nonce(target) {
                    let nonce_expr = SymExpr::constant(&mut self.cx, U256::from(nonce));
                    state.set_persistent_symbolic_nonce(
                        &mut self.cx,
                        executor,
                        target,
                        nonce_expr,
                    )?;
                } else {
                    state.set_persistent_nonce(executor, target, nonce)?;
                }
                Ok(CheatcodeOutcome::Continue(Vec::new()))
            }
            allowCheatcodesCall::SELECTOR => {
                // Without a fork, each account may call cheatcodes.
                if executor.active_fork_id.is_some() {
                    let account =
                        read_abi_address_or_symbolic_slot_arg(&mut self.cx, state, args_offset, 0)?;
                    state.allow_cheatcodes(executor, [account]);
                }
                Ok(CheatcodeOutcome::Continue(Vec::new()))
            }
            makePersistent_0Call::SELECTOR
            | makePersistent_1Call::SELECTOR
            | makePersistent_2Call::SELECTOR
            | makePersistent_3Call::SELECTOR
            | revokePersistent_0Call::SELECTOR
            | revokePersistent_1Call::SELECTOR => {
                let accounts = if matches!(
                    selector,
                    makePersistent_3Call::SELECTOR | revokePersistent_1Call::SELECTOR
                ) {
                    let values =
                        decode_cheatcode_args(&mut self.cx, state, selector, in_offset, in_size)?;
                    dyn_array(&values[0], dyn_address)?
                } else {
                    (0..vm_params(selector).len())
                        .map(|index| {
                            read_abi_address_or_symbolic_slot_arg(
                                &mut self.cx,
                                state,
                                args_offset,
                                index,
                            )
                        })
                        .collect::<Result<Vec<_>, _>>()?
                };
                let revoke = matches!(
                    selector,
                    revokePersistent_0Call::SELECTOR | revokePersistent_1Call::SELECTOR
                );
                for account in accounts {
                    if revoke {
                        state.persistent_accounts.remove(&account);
                    } else {
                        state.persistent_accounts.insert(account);
                    }
                }
                Ok(CheatcodeOutcome::Continue(Vec::new()))
            }
            isPersistentCall::SELECTOR => {
                let word = read_abi_address_word_arg(&mut self.cx, state, args_offset, 0)?;
                let word = state
                    .link_known_symbolic_address_alias(&mut self.cx, &word)
                    .address_operand(&mut self.cx);
                // Only reads the address, so a free one takes no alias, which later reads would
                // resolve to an empty account. A fixed one may be the account that a persistent
                // free address names.
                let mut accounts = state.persistent_accounts.iter().copied().collect::<Vec<_>>();
                accounts.sort_unstable();
                for &account in &accounts {
                    state.world.record_state_read(account);
                }
                let conditions = accounts
                    .into_iter()
                    .map(|account| {
                        state.world.symbolic_address_condition(&mut self.cx, &word, account)
                    })
                    .collect();
                let exists = SymBoolExpr::or(&mut self.cx, conditions);
                let exists = SymExpr::bool_word(&mut self.cx, exists);
                Ok(CheatcodeOutcome::Continue(vec![exists]))
            }
            activeForkCall::SELECTOR => {
                let Some(id) = executor.active_fork_id else {
                    return Ok(CheatcodeOutcome::Revert(error_string_return_data(
                        &mut self.cx,
                        "vm.activeFork: no active fork",
                    )));
                };
                let id = SymExpr::constant(&mut self.cx, id);
                Ok(CheatcodeOutcome::Continue(vec![id]))
            }
            // Like in Forge, a contract that selects or rolls a fork persists, even if that fails.
            selectForkCall::SELECTOR => {
                let id = read_constrained_word(&mut self.cx, 0, "symbolic vm.selectFork id")?;
                if executor.active_fork_id == Some(id) {
                    let caller = state.address;
                    state.persistent_accounts.insert(caller);
                    return Ok(CheatcodeOutcome::Continue(Vec::new()));
                }
                Err(SymbolicError::Unsupported(
                    "symbolic vm.selectFork can only select the already active fork",
                ))
            }
            rollFork_0Call::SELECTOR if executor.active_fork_id.is_none() => {
                let caller = state.address;
                state.persistent_accounts.insert(caller);
                Ok(CheatcodeOutcome::Revert(error_string_return_data(
                    &mut self.cx,
                    "vm.rollFork: No fork active",
                )))
            }
            // Forge drops the changes that the test made to a fork that it rolls, also to the
            // current block.
            createFork_0Call::SELECTOR
            | createFork_1Call::SELECTOR
            | createFork_2Call::SELECTOR
            | createSelectFork_0Call::SELECTOR
            | createSelectFork_1Call::SELECTOR
            | createSelectFork_2Call::SELECTOR
            | rollFork_0Call::SELECTOR
            | rollFork_1Call::SELECTOR
            | rollFork_2Call::SELECTOR
            | rollFork_3Call::SELECTOR => Err(SymbolicError::Unsupported(
                "symbolic fork creation and fork block mutation must happen before symbolic execution",
            )),
            snapshotCall::SELECTOR | snapshotStateCall::SELECTOR => {
                let id = state.world.snapshot_state(&state.block, &state.gas_price);
                let id = SymExpr::constant(&mut self.cx, id);
                Ok(CheatcodeOutcome::Continue(vec![id]))
            }
            revertToCall::SELECTOR
            | revertToStateCall::SELECTOR
            | revertToAndDeleteCall::SELECTOR
            | revertToStateAndDeleteCall::SELECTOR => {
                let id =
                    read_constrained_word(&mut self.cx, 0, "symbolic vm.revertToState snapshot")?;
                if state.world.is_backend_snapshot(id) {
                    return Err(SymbolicError::Unsupported(
                        "symbolic vm.revertToState to a snapshot taken before the test",
                    ));
                }
                // Like Forge, persistence survives the restore, so the aliases that name
                // persistent accounts do too, including those of CREATE2s that collided with them.
                let persistent_aliases = state
                    .persistent_accounts
                    .iter()
                    .flat_map(|&account| {
                        state
                            .world
                            .words_aliased_to(account)
                            .into_iter()
                            .map(move |word| (word, account))
                    })
                    .collect::<Vec<_>>();
                let equivalences = state.world.symbolic_address_equivalences_snapshot();
                let aliases = state.world.symbolic_address_aliases();
                let failed = state.world.global_fail_slot(&mut self.cx, executor)?;
                let restored = state.world.restore_snapshot(id);
                let success = restored.is_some();
                if let Some((mut block, gas_price)) = restored {
                    // Like Forge, a test that failed before the restore stays failed.
                    match failed.as_const() {
                        Some(value) if !value.is_zero() => state.state_snapshot_failure = true,
                        Some(_) => {}
                        None => self.defer_incomplete("symbolic fail slot before vm.revertToState"),
                    }
                    for (word, account) in persistent_aliases {
                        if !state.world.has_alias(&word) {
                            state.world.alias_symbolic_address(word, account);
                        }
                    }
                    for (secondary, canonical) in equivalences {
                        if state.world.has_alias(&canonical) {
                            state.world.record_symbolic_address_equivalence(secondary, canonical);
                        }
                    }
                    block.p256_changed |= state.block.p256_changed;
                    // An isolated call reads the base fee that Forge restores.
                    block.basefee_set |= executor.isolate
                        && state.call_depth_base > 0
                        && block.basefee.as_const() != Some(U256::ZERO);
                    let block_hashes = std::mem::replace(&mut state.block, block).block_hashes;
                    state.gas_price = gas_price;
                    let forgotten = aliases
                        .into_iter()
                        .filter(|(word, _)| !state.world.has_alias(word))
                        .map(|(_, account)| account)
                        .collect();
                    let restore = PersistentWrite::Restore { forgotten, block_hashes };
                    state.persistent_writes.push(restore);
                }
                if success
                    && (selector == revertToAndDeleteCall::SELECTOR
                        || selector == revertToStateAndDeleteCall::SELECTOR)
                {
                    state.world.delete_snapshot(id);
                }
                let success = SymExpr::constant(&mut self.cx, U256::from(success));
                Ok(CheatcodeOutcome::Continue(vec![success]))
            }
            deleteSnapshotCall::SELECTOR | deleteStateSnapshotCall::SELECTOR => {
                let id = read_constrained_word(
                    &mut self.cx,
                    0,
                    "symbolic vm.deleteStateSnapshot snapshot",
                )?;
                let success = state.world.delete_snapshot(id);
                let success = SymExpr::constant(&mut self.cx, U256::from(success));
                Ok(CheatcodeOutcome::Continue(vec![success]))
            }
            deleteSnapshotsCall::SELECTOR | deleteStateSnapshotsCall::SELECTOR => {
                state.world.delete_snapshots();
                Ok(CheatcodeOutcome::Continue(Vec::new()))
            }
            rollCall::SELECTOR => {
                let number = state.memory.load_word(&mut self.cx, in_offset + 4)?;
                // Like Forge, a roll forward on Prague and later fills the EIP-2935 history.
                if executor.spec_id >= SpecId::PRAGUE
                    && state.world.has_eip2935_history(&mut self.cx, executor)?
                {
                    match (
                        state.constrained_word(&mut self.cx, &state.block.number.clone()),
                        state.constrained_word(&mut self.cx, &number),
                    ) {
                        (Some(old), Some(new)) => {
                            let mut block_number = forward_fill_start(old, new);
                            while block_number < new {
                                let hash = state.block.stored_block_hash(
                                    &mut self.cx,
                                    executor,
                                    block_number,
                                );
                                let slot = SymExpr::constant(
                                    &mut self.cx,
                                    history_storage_slot(block_number),
                                );
                                state.world.sstore(HISTORY_STORAGE_ADDRESS, slot, hash);
                                block_number += U256::from(1);
                            }
                        }
                        _ => state.world.mark_eip2935_history_unknown(),
                    }
                }
                state.block.number = number;
                Ok(CheatcodeOutcome::Continue(Vec::new()))
            }
            rollSlotCall::SELECTOR | getSlotNumberCall::SELECTOR
                if executor.spec_id < SpecId::AMSTERDAM =>
            {
                let message = if selector == rollSlotCall::SELECTOR {
                    "vm.rollSlot: `rollSlot` is not supported before the Amsterdam hard fork; \
                     see EIP-7843: https://eips.ethereum.org/EIPS/eip-7843"
                } else {
                    "vm.getSlotNumber: `getSlotNumber` is not supported before the Amsterdam hard \
                     fork; see EIP-7843: https://eips.ethereum.org/EIPS/eip-7843"
                };
                Ok(CheatcodeOutcome::Revert(error_string_return_data(&mut self.cx, message)))
            }
            rollSlotCall::SELECTOR => {
                // The concrete cheatcode decodes a `uint64`, which drops the high bits.
                let slot = state.memory.load_word(&mut self.cx, in_offset + 4)?;
                let mask = SymExpr::constant(&mut self.cx, U256::from(u64::MAX));
                state.block.slot_num = SymExpr::binop(&mut self.cx, SymBinOp::And, slot, mask);
                Ok(CheatcodeOutcome::Continue(Vec::new()))
            }
            setBlockhashCall::SELECTOR => {
                let block_number = read_constrained_word(
                    &mut self.cx,
                    0,
                    "symbolic vm.setBlockhash block number",
                )?;
                let block_hash = state.memory.load_word(&mut self.cx, in_offset + 36)?;
                if !state.block.set_block_hash(block_number, block_hash.clone())? {
                    return Ok(CheatcodeOutcome::Revert(error_string_return_data(
                        &mut self.cx,
                        "vm.setBlockhash: block number must be less than or equal to the current block number",
                    )));
                }
                // Like Forge, a hash in the EIP-2935 window also lands in the history contract.
                let current =
                    state.block.number.as_const_or("symbolic vm.setBlockhash current number")?;
                if executor.spec_id >= SpecId::PRAGUE
                    && block_number < current
                    && current - block_number <= U256::from(HISTORY_SERVE_WINDOW)
                    && state.world.has_eip2935_history(&mut self.cx, executor)?
                {
                    let slot = SymExpr::constant(&mut self.cx, history_storage_slot(block_number));
                    state.world.sstore(HISTORY_STORAGE_ADDRESS, slot, block_hash);
                }
                Ok(CheatcodeOutcome::Continue(Vec::new()))
            }
            blobhashesCall::SELECTOR | getBlobhashesCall::SELECTOR
                if executor.spec_id < SpecId::CANCUN =>
            {
                let message = if selector == blobhashesCall::SELECTOR {
                    "vm.blobhashes: `blobhashes` is not supported before the Cancun hard fork; \
                     see EIP-4844: https://eips.ethereum.org/EIPS/eip-4844"
                } else {
                    "vm.getBlobhashes: `getBlobhashes` is not supported before the Cancun hard \
                     fork; see EIP-4844: https://eips.ethereum.org/EIPS/eip-4844"
                };
                Ok(CheatcodeOutcome::Revert(error_string_return_data(&mut self.cx, message)))
            }
            blobhashesCall::SELECTOR => {
                let values =
                    decode_cheatcode_args(&mut self.cx, state, selector, in_offset, in_size)?;
                state.block.blob_hashes = dyn_array(&values[0], dyn_bytes32)?;
                Ok(CheatcodeOutcome::Continue(Vec::new()))
            }
            getBlobhashesCall::SELECTOR => {
                let value = DynSolValue::Array(
                    state
                        .block
                        .blob_hashes
                        .iter()
                        .copied()
                        .map(|hash| DynSolValue::FixedBytes(hash, 32))
                        .collect(),
                );
                Ok(CheatcodeOutcome::ContinueData(abi_concrete_value_return(&mut self.cx, value)))
            }
            blobBaseFeeCall::SELECTOR if executor.spec_id < SpecId::CANCUN => {
                Ok(CheatcodeOutcome::Revert(error_string_return_data(
                    &mut self.cx,
                    "vm.blobBaseFee: `blobBaseFee` is not supported before the Cancun hard fork; \
                     see EIP-4844: https://eips.ethereum.org/EIPS/eip-4844",
                )))
            }
            difficultyCall::SELECTOR if executor.spec_id >= SpecId::MERGE => {
                Ok(CheatcodeOutcome::Revert(error_string_return_data(
                    &mut self.cx,
                    "vm.difficulty: `difficulty` is not supported after the Paris hard fork, use \
                     `prevrandao` instead; see EIP-4399: https://eips.ethereum.org/EIPS/eip-4399",
                )))
            }
            prevrandao_0Call::SELECTOR | prevrandao_1Call::SELECTOR
                if executor.spec_id < SpecId::MERGE =>
            {
                Ok(CheatcodeOutcome::Revert(error_string_return_data(
                    &mut self.cx,
                    "vm.prevrandao: `prevrandao` is not supported before the Paris hard fork, use \
                     `difficulty` instead; see EIP-4399: https://eips.ethereum.org/EIPS/eip-4399",
                )))
            }
            coinbaseCall::SELECTOR => {
                let word = read_abi_word_arg(&mut self.cx, &state.memory, args_offset, 0)?
                    .address_operand(&mut self.cx);
                if let Some(value) = state.constrained_word(&mut self.cx, &word) {
                    state.block.coinbase = word_to_address(value);
                    state.block.coinbase_word = None;
                } else if state.world.is_pranked_address(&word) {
                    state.block.coinbase =
                        state.alias_pranked_address(&mut self.cx, executor, word.clone());
                    state.block.coinbase_word = Some(word);
                } else {
                    return Err(SymbolicError::Unsupported("symbolic vm.coinbase value"));
                }
                Ok(CheatcodeOutcome::Continue(Vec::new()))
            }
            warpCall::SELECTOR
            | prevrandao_0Call::SELECTOR
            | prevrandao_1Call::SELECTOR
            | feeCall::SELECTOR
            | blobBaseFeeCall::SELECTOR
            | chainIdCall::SELECTOR
            | difficultyCall::SELECTOR
            | txGasPriceCall::SELECTOR => {
                let value = state.memory.load_word(&mut self.cx, in_offset + 4)?;
                *match selector {
                    warpCall::SELECTOR => &mut state.block.timestamp,
                    feeCall::SELECTOR => &mut state.block.basefee,
                    blobBaseFeeCall::SELECTOR => &mut state.block.blob_basefee,
                    chainIdCall::SELECTOR => &mut state.block.chain_id,
                    txGasPriceCall::SELECTOR => &mut state.gas_price,
                    _ => &mut state.block.difficulty,
                } = value;
                state.block.basefee_set |= selector == feeCall::SELECTOR;
                state.block.track_p256_rules(executor);
                Ok(CheatcodeOutcome::Continue(Vec::new()))
            }
            getBlobBaseFeeCall::SELECTOR
            | getChainIdCall::SELECTOR
            | getBlockNumberCall::SELECTOR
            | getSlotNumberCall::SELECTOR
            | getBlockTimestampCall::SELECTOR => {
                let value = match selector {
                    getBlobBaseFeeCall::SELECTOR => &state.block.blob_basefee,
                    getChainIdCall::SELECTOR => &state.block.chain_id,
                    getBlockNumberCall::SELECTOR => &state.block.number,
                    getSlotNumberCall::SELECTOR => &state.block.slot_num,
                    _ => &state.block.timestamp,
                };
                Ok(CheatcodeOutcome::Continue(vec![value.clone()]))
            }
            labelCall::SELECTOR => {
                const REASON: &str = "symbolic vm.label";
                if in_size < abi_static_input_size(2) {
                    return Err(SymbolicError::Unsupported(REASON));
                }
                let account = read_word(&mut self.cx, 0)?.address_operand(&mut self.cx);
                let account = state
                    .constrained_word(&mut self.cx, &account)
                    .map_or(account, |account| SymExpr::constant(&mut self.cx, account));
                // Like Forge's decoder, never read the label past the input.
                let offset = read_word(&mut self.cx, 1)?;
                let offset = state.expect_constrained_usize(&mut self.cx, offset, REASON)?;
                let max_len = (in_size - 4 - 32)
                    .checked_sub(offset)
                    .ok_or(SymbolicError::Unsupported(REASON))?;
                let label = read_symbolic_bytes(&mut self.cx, 1, max_len, REASON)?;
                // `in_size` is only the largest input size, and Forge rejects an input that ends
                // before the label, so every feasible size must hold it.
                let required = (4 + offset + 32 + label.len()).max(abi_static_input_size(2));
                if !self.proves_expr_at_least(state, input_size, required)? {
                    return Err(SymbolicError::Unsupported("symbolic vm.label CALL input size"));
                }
                let label = label
                    .iter()
                    .map(|byte| byte.as_const().map(|byte| byte.to::<u8>()))
                    .collect::<Option<Vec<_>>>();
                // A symbolic label changes nothing but `vm.getLabel`, which fails closed on it.
                if let (Some(word), Some(label)) = (account.as_const(), label) {
                    state.symbolic_labels.retain(|labeled| *labeled != account);
                    state
                        .labels
                        .insert(word_to_address(word), String::from_utf8_lossy(&label).into());
                } else {
                    state.symbolic_labels.push(account);
                }
                Ok(CheatcodeOutcome::Continue(Vec::new()))
            }
            getLabelCall::SELECTOR => {
                let account = read_address(&mut self.cx, 0, "symbolic vm.getLabel")?;
                for labeled in &state.symbolic_labels {
                    let alias = labeled.address_match_condition(&mut self.cx, account);
                    let mut constraints = state.constraints.clone();
                    constraints.push(alias);
                    if self.is_sat_with_state(state, &constraints)? {
                        return Err(SymbolicError::Unsupported("symbolic vm.getLabel alias"));
                    }
                }
                let label = state
                    .labels
                    .get(&account)
                    .cloned()
                    .unwrap_or_else(|| format!("unlabeled:{account}"));
                Ok(CheatcodeOutcome::ContinueData(abi_concrete_bytes_return(
                    &mut self.cx,
                    label.as_bytes(),
                )))
            }
            expectSafeMemoryCall::SELECTOR => {
                Err(SymbolicError::Unsupported("symbolic vm.expectSafeMemory not modeled"))
            }
            expectSafeMemoryCallCall::SELECTOR => {
                Err(SymbolicError::Unsupported("symbolic vm.expectSafeMemoryCall not modeled"))
            }
            stopExpectSafeMemoryCall::SELECTOR => {
                Err(SymbolicError::Unsupported("symbolic vm.stopExpectSafeMemory not modeled"))
            }
            lastCallGasCall::SELECTOR => {
                Err(SymbolicError::Unsupported("symbolic vm.lastCallGas not modeled"))
            }
            lastFrameGasCall::SELECTOR => {
                Err(SymbolicError::Unsupported("symbolic vm.lastFrameGas not modeled"))
            }
            snapshotGasLastCall_0Call::SELECTOR | snapshotGasLastCall_1Call::SELECTOR => {
                Err(SymbolicError::Unsupported("symbolic vm.snapshotGasLastCall not modeled"))
            }
            snapshotGasLastFrame_0Call::SELECTOR | snapshotGasLastFrame_1Call::SELECTOR => {
                Err(SymbolicError::Unsupported("symbolic vm.snapshotGasLastFrame not modeled"))
            }
            stopSnapshotGas_0Call::SELECTOR
            | stopSnapshotGas_1Call::SELECTOR
            | stopSnapshotGas_2Call::SELECTOR => {
                Err(SymbolicError::Unsupported("symbolic vm.stopSnapshotGas not modeled"))
            }
            pauseGasMeteringCall::SELECTOR
            | resumeGasMeteringCall::SELECTOR
            | resetGasMeteringCall::SELECTOR
            | breakpoint_0Call::SELECTOR
            | breakpoint_1Call::SELECTOR
            | snapshotValue_0Call::SELECTOR
            | snapshotValue_1Call::SELECTOR
            | startSnapshotGas_0Call::SELECTOR
            | startSnapshotGas_1Call::SELECTOR
            | sleepCall::SELECTOR
            | noAccessListCall::SELECTOR => Ok(CheatcodeOutcome::Continue(Vec::new())),
            warmSlotCall::SELECTOR => {
                // Forge reads a warm slot from its journal rather than drawing for it, and the
                // world does not track how long the slot stays warm.
                if state.world.has_arbitrary_storage() {
                    let target = read_account(
                        &mut self.cx,
                        0,
                        "symbolic vm.warmSlot target with arbitrary storage",
                    )?;
                    if state.world.may_have_arbitrary_storage(target) {
                        let slot = state.memory.load_word(&mut self.cx, in_offset + 36)?;
                        let slot = match state.constrained_word(&mut self.cx, &slot) {
                            Some(slot) => SymExpr::constant(&mut self.cx, slot),
                            None => slot,
                        };
                        state.world.mark_untracked_slot(target, slot);
                    }
                }
                Ok(CheatcodeOutcome::Continue(Vec::new()))
            }
            coolCall::SELECTOR | coolSlotCall::SELECTOR | accessListCall::SELECTOR => {
                // Warmth decides whether Forge draws an arbitrary value for a read, so cooling
                // a slot, or warming the slots of later calls, can change what reads return.
                if state.world.has_arbitrary_storage() {
                    return Err(SymbolicError::Unsupported(
                        "symbolic vm.cool, vm.coolSlot, or vm.accessList with arbitrary storage \
                         not modeled",
                    ));
                }
                if selector != accessListCall::SELECTOR {
                    state.world.mark_cooled_slots();
                }
                Ok(CheatcodeOutcome::Continue(Vec::new()))
            }
            setEvmVersionCall::SELECTOR => {
                Err(SymbolicError::Unsupported("symbolic vm.setEvmVersion not modeled"))
            }
            getEvmVersionCall::SELECTOR => {
                Err(SymbolicError::Unsupported("symbolic vm.getEvmVersion not modeled"))
            }
            getFoundryVersionCall::SELECTOR => Ok(CheatcodeOutcome::ContinueData(
                abi_concrete_bytes_return(&mut self.cx, SEMVER_VERSION.as_bytes()),
            )),
            verbosityCall::SELECTOR => {
                let verbosity = shell::verbosity()
                    .max(executor.cheatcodes.map_or(0, |cheatcodes| cheatcodes.config.verbosity));
                let level = SymExpr::constant(&mut self.cx, U256::from(verbosity));
                Ok(CheatcodeOutcome::Continue(vec![level]))
            }
            projectRootCall::SELECTOR => {
                let cheatcodes = executor
                    .cheatcodes
                    .ok_or(SymbolicError::Unsupported("symbolic vm.projectRoot"))?;
                Ok(CheatcodeOutcome::ContinueData(abi_concrete_bytes_return(
                    &mut self.cx,
                    cheatcodes.config.root.display().to_string().as_bytes(),
                )))
            }
            unixTimeCall::SELECTOR => {
                self.stateless_retry_safe = false;
                let milliseconds = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_err(|_| SymbolicError::Unsupported("symbolic vm.unixTime"))?
                    .as_millis();
                let value = U256::try_from(milliseconds)
                    .map_err(|_| SymbolicError::Unsupported("symbolic vm.unixTime"))?;
                let value = SymExpr::constant(&mut self.cx, value);
                Ok(CheatcodeOutcome::Continue(vec![value]))
            }
            isIsolateModeCall::SELECTOR => {
                let isolate = SymExpr::constant(&mut self.cx, U256::from(executor.isolate));
                Ok(CheatcodeOutcome::Continue(vec![isolate]))
            }
            isContextCall::SELECTOR => {
                let context = read_constrained_word(&mut self.cx, 0, "symbolic vm.isContext")?;
                let context = u8::try_from(context)
                    .ok()
                    .and_then(|context| ForgeContext::try_from(context).ok())
                    .ok_or(SymbolicError::Unsupported("symbolic vm.isContext invalid context"))?;
                Ok(CheatcodeOutcome::Continue(vec![SymExpr::constant(
                    &mut self.cx,
                    U256::from(current_execution_context() == Some(context)),
                )]))
            }
            toString_0Call::SELECTOR
            | toString_1Call::SELECTOR
            | toString_2Call::SELECTOR
            | toString_3Call::SELECTOR
            | toString_4Call::SELECTOR
            | toString_5Call::SELECTOR => {
                let output = match selector {
                    toString_0Call::SELECTOR => {
                        read_address(&mut self.cx, 0, "symbolic vm.toString")?.to_string()
                    }
                    toString_1Call::SELECTOR => hex::encode_prefixed(read_dynamic_bytes(
                        &mut self.cx,
                        0,
                        "symbolic vm.toString",
                    )?),
                    toString_3Call::SELECTOR => read_abi_bool_arg(
                        &mut self.cx,
                        state,
                        args_offset,
                        0,
                        "symbolic vm.toString",
                    )?
                    .to_string(),
                    _ => {
                        let value = read_constrained_word(&mut self.cx, 0, "symbolic vm.toString")?;
                        match selector {
                            toString_2Call::SELECTOR => {
                                hex::encode_prefixed(value.to_be_bytes::<32>())
                            }
                            toString_4Call::SELECTOR => value.to_string(),
                            _ => I256::from_raw(value).to_string(),
                        }
                    }
                };
                Ok(CheatcodeOutcome::ContinueData(abi_concrete_bytes_return(
                    &mut self.cx,
                    output.as_bytes(),
                )))
            }
            envBool_0Call::SELECTOR
            | envUint_0Call::SELECTOR
            | envInt_0Call::SELECTOR
            | envAddress_0Call::SELECTOR
            | envBytes32_0Call::SELECTOR
            | envString_0Call::SELECTOR
            | envBytes_0Call::SELECTOR
            | parseBoolCall::SELECTOR
            | parseUintCall::SELECTOR
            | parseIntCall::SELECTOR
            | parseAddressCall::SELECTOR
            | parseBytes32Call::SELECTOR
            | parseBytesCall::SELECTOR => {
                let (ty, message, from_env) = match selector {
                    envBool_0Call::SELECTOR => (DynSolType::Bool, "symbolic vm.envBool", true),
                    envUint_0Call::SELECTOR => (DynSolType::Uint(256), "symbolic vm.envUint", true),
                    envInt_0Call::SELECTOR => (DynSolType::Int(256), "symbolic vm.envInt", true),
                    envAddress_0Call::SELECTOR => {
                        (DynSolType::Address, "symbolic vm.envAddress", true)
                    }
                    envBytes32_0Call::SELECTOR => {
                        (DynSolType::FixedBytes(32), "symbolic vm.envBytes32", true)
                    }
                    envString_0Call::SELECTOR => {
                        (DynSolType::String, "symbolic vm.envString", true)
                    }
                    envBytes_0Call::SELECTOR => (DynSolType::Bytes, "symbolic vm.envBytes", true),
                    parseBoolCall::SELECTOR => (DynSolType::Bool, "symbolic vm.parseBool", false),
                    parseUintCall::SELECTOR => {
                        (DynSolType::Uint(256), "symbolic vm.parseUint", false)
                    }
                    parseIntCall::SELECTOR => (DynSolType::Int(256), "symbolic vm.parseInt", false),
                    parseAddressCall::SELECTOR => {
                        (DynSolType::Address, "symbolic vm.parseAddress", false)
                    }
                    parseBytes32Call::SELECTOR => {
                        (DynSolType::FixedBytes(32), "symbolic vm.parseBytes32", false)
                    }
                    _ => (DynSolType::Bytes, "symbolic vm.parseBytes", false),
                };
                let mut value = read_string(&mut self.cx, 0, message)?;
                if from_env {
                    self.stateless_retry_safe = false;
                    value = std::env::var(value)
                        .map_err(|_| SymbolicError::Unsupported("symbolic env var missing"))?;
                }
                let value = if from_env {
                    parse_env_value(&value, &ty)?
                } else {
                    // Forge's parser accepts the same inputs and reports the same error.
                    match parse_value(&value, &ty) {
                        Ok(value) => value,
                        Err(error) => {
                            let name = message.trim_start_matches("symbolic ");
                            return Ok(CheatcodeOutcome::Revert(error_string_return_data(
                                &mut self.cx,
                                &format!("{name}: {error}"),
                            )));
                        }
                    }
                };
                Ok(match value.as_word() {
                    Some(word) => CheatcodeOutcome::Continue(vec![SymExpr::constant(
                        &mut self.cx,
                        word.into(),
                    )]),
                    None => CheatcodeOutcome::ContinueData(abi_concrete_bytes_return(
                        &mut self.cx,
                        &value.abi_encode_packed(),
                    )),
                })
            }
            toLowercaseCall::SELECTOR | toUppercaseCall::SELECTOR | trimCall::SELECTOR => {
                let value = read_string(&mut self.cx, 0, "symbolic vm.string")?;
                let output = if selector == toLowercaseCall::SELECTOR {
                    value.to_lowercase()
                } else if selector == toUppercaseCall::SELECTOR {
                    value.to_uppercase()
                } else {
                    value.trim().to_string()
                };
                Ok(CheatcodeOutcome::ContinueData(abi_concrete_bytes_return(
                    &mut self.cx,
                    output.as_bytes(),
                )))
            }
            replaceCall::SELECTOR => {
                let values =
                    decode_cheatcode_args(&mut self.cx, state, selector, in_offset, in_size)?;
                let output = dyn_string(&values[0])?
                    .replace(&dyn_string(&values[1])?, &dyn_string(&values[2])?);
                Ok(CheatcodeOutcome::ContinueData(abi_concrete_bytes_return(
                    &mut self.cx,
                    output.as_bytes(),
                )))
            }
            splitCall::SELECTOR => {
                let values =
                    decode_cheatcode_args(&mut self.cx, state, selector, in_offset, in_size)?;
                let input = dyn_string(&values[0])?;
                let delimiter = dyn_string(&values[1])?;
                let parts = input
                    .split(&delimiter)
                    .map(|part| DynSolValue::String(part.to_string()))
                    .collect();
                Ok(CheatcodeOutcome::ContinueData(abi_concrete_value_return(
                    &mut self.cx,
                    DynSolValue::Array(parts),
                )))
            }
            indexOfCall::SELECTOR => {
                let values =
                    decode_cheatcode_args(&mut self.cx, state, selector, in_offset, in_size)?;
                let input = dyn_string(&values[0])?;
                let needle = dyn_string(&values[1])?;
                let index = input.find(&needle).map(U256::from).unwrap_or(U256::MAX);
                Ok(CheatcodeOutcome::Continue(vec![SymExpr::constant(&mut self.cx, index)]))
            }
            containsCall::SELECTOR => {
                let values =
                    decode_cheatcode_args(&mut self.cx, state, selector, in_offset, in_size)?;
                let contains = dyn_string(&values[0])?.contains(&dyn_string(&values[1])?);
                Ok(CheatcodeOutcome::Continue(vec![SymExpr::constant(
                    &mut self.cx,
                    U256::from(contains),
                )]))
            }
            toBase64_0Call::SELECTOR
            | toBase64_1Call::SELECTOR
            | toBase64URL_0Call::SELECTOR
            | toBase64URL_1Call::SELECTOR => {
                let data = read_dynamic_bytes(&mut self.cx, 0, "symbolic vm.toBase64")?;
                let encoded = if selector == toBase64URL_0Call::SELECTOR
                    || selector == toBase64URL_1Call::SELECTOR
                {
                    BASE64_URL_SAFE.encode(data)
                } else {
                    BASE64_STANDARD.encode(data)
                };
                Ok(CheatcodeOutcome::ContinueData(abi_concrete_bytes_return(
                    &mut self.cx,
                    encoded.as_bytes(),
                )))
            }
            envExistsCall::SELECTOR => {
                let name = read_string(&mut self.cx, 0, "symbolic vm.envExists")?;
                self.stateless_retry_safe = false;
                Ok(CheatcodeOutcome::Continue(vec![SymExpr::constant(
                    &mut self.cx,
                    U256::from(std::env::var(name).is_ok()),
                )]))
            }
            envBool_1Call::SELECTOR
            | envUint_1Call::SELECTOR
            | envInt_1Call::SELECTOR
            | envAddress_1Call::SELECTOR
            | envBytes32_1Call::SELECTOR
            | envString_1Call::SELECTOR
            | envBytes_1Call::SELECTOR => {
                let name = VmCalls::name_by_selector(selector).unwrap_or_default();
                let element_ty = DynSolType::parse(&name["env".len()..].to_ascii_lowercase())
                    .map_err(|_| SymbolicError::Unsupported("symbolic env type"))?;
                let values =
                    decode_cheatcode_args(&mut self.cx, state, selector, in_offset, in_size)?;
                let name = dyn_string(&values[0])?;
                let delimiter = dyn_string(&values[1])?;
                self.stateless_retry_safe = false;
                let value = std::env::var(name)
                    .map_err(|_| SymbolicError::Unsupported("symbolic env var missing"))?;
                let value = parse_env_array(&value, &delimiter, &element_ty)?;
                Ok(CheatcodeOutcome::ContinueData(abi_concrete_value_return(&mut self.cx, value)))
            }
            envOr_0Call::SELECTOR => {
                let name = read_string(&mut self.cx, 0, "symbolic vm.envOr")?;
                self.stateless_retry_safe = false;
                // Forge treats a set-but-empty variable as missing for the typed overloads.
                let value = match env_var(&name)?.filter(|value| !value.is_empty()) {
                    Some(value) => parse_env_value(&value, &DynSolType::Bool)?
                        .as_word()
                        .ok_or(SymbolicError::Unsupported("symbolic env type"))?
                        .into(),
                    None => read_constrained_word(&mut self.cx, 1, "symbolic vm.envOr")?,
                };
                Ok(CheatcodeOutcome::Continue(vec![SymExpr::constant(&mut self.cx, value)]))
            }
            envOr_1Call::SELECTOR
            | envOr_2Call::SELECTOR
            | envOr_3Call::SELECTOR
            | envOr_4Call::SELECTOR => {
                let name = read_string(&mut self.cx, 0, "symbolic vm.envOr")?;
                let default = read_constrained_word(&mut self.cx, 1, "symbolic vm.envOr")?;
                self.stateless_retry_safe = false;
                let ty = match selector {
                    envOr_1Call::SELECTOR => DynSolType::Uint(256),
                    envOr_2Call::SELECTOR => DynSolType::Int(256),
                    envOr_3Call::SELECTOR => DynSolType::Address,
                    _ => DynSolType::FixedBytes(32),
                };
                let value = match env_var(&name)?.filter(|value| !value.is_empty()) {
                    Some(value) => parse_env_value(&value, &ty)?
                        .as_word()
                        .ok_or(SymbolicError::Unsupported("symbolic env type"))?
                        .into(),
                    None => default,
                };
                Ok(CheatcodeOutcome::Continue(vec![SymExpr::constant(&mut self.cx, value)]))
            }
            envOr_5Call::SELECTOR => {
                let values =
                    decode_cheatcode_args(&mut self.cx, state, selector, in_offset, in_size)?;
                let name = dyn_string(&values[0])?;
                self.stateless_retry_safe = false;
                let value = match env_var(&name)? {
                    Some(value) => dyn_string(&parse_env_value(&value, &DynSolType::String)?)?,
                    None => dyn_string(&values[1])?,
                };
                Ok(CheatcodeOutcome::ContinueData(abi_concrete_bytes_return(
                    &mut self.cx,
                    value.as_bytes(),
                )))
            }
            envOr_6Call::SELECTOR => {
                let values =
                    decode_cheatcode_args(&mut self.cx, state, selector, in_offset, in_size)?;
                let name = dyn_string(&values[0])?;
                self.stateless_retry_safe = false;
                let value = match env_var(&name)?.filter(|value| !value.is_empty()) {
                    Some(value) => dyn_bytes(&parse_env_value(&value, &DynSolType::Bytes)?)?,
                    None => dyn_bytes(&values[1])?,
                };
                Ok(CheatcodeOutcome::ContinueData(abi_concrete_bytes_return(&mut self.cx, &value)))
            }
            envOr_7Call::SELECTOR
            | envOr_8Call::SELECTOR
            | envOr_9Call::SELECTOR
            | envOr_10Call::SELECTOR
            | envOr_11Call::SELECTOR
            | envOr_12Call::SELECTOR
            | envOr_13Call::SELECTOR => {
                let params = vm_params(selector);
                let Some(DynSolType::Array(element_ty)) = params.last().cloned() else {
                    return Err(SymbolicError::Unsupported("symbolic env type"));
                };
                let values =
                    decode_cheatcode_args(&mut self.cx, state, selector, in_offset, in_size)?;
                let name = dyn_string(&values[0])?;
                let delimiter = dyn_string(&values[1])?;
                self.stateless_retry_safe = false;
                let value = match env_var(&name)? {
                    Some(value) => parse_env_array(&value, &delimiter, &element_ty)?,
                    None => values[2].clone(),
                };
                Ok(CheatcodeOutcome::ContinueData(abi_concrete_value_return(&mut self.cx, value)))
            }
            ffiCall::SELECTOR => {
                if !state.ffi_enabled {
                    return Err(SymbolicError::Unsupported("symbolic ffi disabled"));
                }
                let values =
                    decode_cheatcode_args(&mut self.cx, state, selector, in_offset, in_size)?;
                let args = dyn_array(&values[0], dyn_string)?;
                if args.is_empty() || args[0].is_empty() {
                    return Err(SymbolicError::Unsupported("symbolic ffi empty command"));
                }
                self.stateless_retry_safe = false;
                let output = Command::new(&args[0])
                    .args(&args[1..])
                    .output()
                    .map_err(|_| SymbolicError::Unsupported("symbolic ffi command"))?;
                if !output.status.success() {
                    return Err(SymbolicError::Unsupported("symbolic ffi command failed"));
                }
                let stdout = String::from_utf8(output.stdout)
                    .map_err(|_| SymbolicError::Unsupported("symbolic ffi stdout"))?;
                let trimmed = stdout.trim();
                let bytes = hex::decode(trimmed).unwrap_or_else(|_| trimmed.as_bytes().to_vec());
                Ok(CheatcodeOutcome::ContinueData(abi_concrete_bytes_return(&mut self.cx, &bytes)))
            }
            assertTrue_0Call::SELECTOR
            | assertTrue_1Call::SELECTOR
            | assertFalse_0Call::SELECTOR
            | assertFalse_1Call::SELECTOR => {
                let word = read_word(&mut self.cx, 0)?;
                let condition = if matches!(
                    selector,
                    assertTrue_0Call::SELECTOR | assertTrue_1Call::SELECTOR
                ) {
                    word.nonzero_bool(&mut self.cx)
                } else {
                    word.into_zero_bool(&mut self.cx)
                };
                self.handle_assertion(executor, state, condition, selector, Some(args_offset))
            }
            assertEq_2Call::SELECTOR
            | assertEq_3Call::SELECTOR
            | assertEq_4Call::SELECTOR
            | assertEq_5Call::SELECTOR
            | assertEq_6Call::SELECTOR
            | assertEq_7Call::SELECTOR
            | assertEq_8Call::SELECTOR
            | assertEq_9Call::SELECTOR
            | assertEq_0Call::SELECTOR
            | assertEq_1Call::SELECTOR
            | assertEqDecimal_0Call::SELECTOR
            | assertEqDecimal_1Call::SELECTOR
            | assertEqDecimal_2Call::SELECTOR
            | assertEqDecimal_3Call::SELECTOR => assert_cmp(self, state, SymCmpOp::Eq, false),
            assertNotEq_2Call::SELECTOR
            | assertNotEq_3Call::SELECTOR
            | assertNotEq_4Call::SELECTOR
            | assertNotEq_5Call::SELECTOR
            | assertNotEq_6Call::SELECTOR
            | assertNotEq_7Call::SELECTOR
            | assertNotEq_8Call::SELECTOR
            | assertNotEq_9Call::SELECTOR
            | assertNotEq_0Call::SELECTOR
            | assertNotEq_1Call::SELECTOR
            | assertNotEqDecimal_0Call::SELECTOR
            | assertNotEqDecimal_1Call::SELECTOR
            | assertNotEqDecimal_2Call::SELECTOR
            | assertNotEqDecimal_3Call::SELECTOR => assert_cmp(self, state, SymCmpOp::Eq, true),
            assertEq_10Call::SELECTOR
            | assertEq_11Call::SELECTOR
            | assertEq_12Call::SELECTOR
            | assertEq_13Call::SELECTOR
            | assertEq_24Call::SELECTOR
            | assertEq_25Call::SELECTOR
            | assertEq_26Call::SELECTOR
            | assertEq_27Call::SELECTOR
            | assertNotEq_10Call::SELECTOR
            | assertNotEq_11Call::SELECTOR
            | assertNotEq_12Call::SELECTOR
            | assertNotEq_13Call::SELECTOR
            | assertNotEq_24Call::SELECTOR
            | assertNotEq_25Call::SELECTOR
            | assertNotEq_26Call::SELECTOR
            | assertNotEq_27Call::SELECTOR => {
                let expect_equal = VmCalls::name_by_selector(selector) == Some("assertEq");
                let values = match decode_cheatcode_args(
                    &mut self.cx,
                    state,
                    selector,
                    in_offset,
                    in_size,
                ) {
                    Ok(values) => values,
                    // Bytes that are not concrete are compared byte by byte. Forge decodes
                    // strings lossily, so different bytes can be equal strings: only string
                    // equality is checked this way, and only when a failure reverts, so a
                    // lossy match fails replay instead of setting the fail slot on a path that
                    // Forge passes.
                    Err(err) => {
                        let bytes = matches!(
                            selector,
                            assertEq_12Call::SELECTOR
                                | assertEq_13Call::SELECTOR
                                | assertNotEq_12Call::SELECTOR
                                | assertNotEq_13Call::SELECTOR
                        );
                        let string = matches!(
                            selector,
                            assertEq_10Call::SELECTOR | assertEq_11Call::SELECTOR
                        );
                        if !bytes && !(string && executor.assertions_revert) {
                            return Err(err);
                        }
                        let equal = abi_dynamic_bytes_args_equal(
                            &mut self.cx,
                            state,
                            args_offset,
                            vm_params(selector).len(),
                            in_offset + in_size,
                        )?;
                        let condition = if expect_equal { equal } else { equal.not(&mut self.cx) };
                        return self.handle_assertion(
                            executor,
                            state,
                            condition,
                            selector,
                            Some(args_offset),
                        );
                    }
                };
                let condition =
                    SymBoolExpr::constant(&mut self.cx, (values[0] == values[1]) == expect_equal);
                self.handle_assertion(executor, state, condition, selector, Some(args_offset))
            }
            assertApproxEqAbs_0Call::SELECTOR
            | assertApproxEqAbs_1Call::SELECTOR
            | assertApproxEqAbsDecimal_0Call::SELECTOR
            | assertApproxEqAbsDecimal_1Call::SELECTOR => assert_approx(self, state, false, false),
            assertApproxEqAbs_2Call::SELECTOR
            | assertApproxEqAbs_3Call::SELECTOR
            | assertApproxEqAbsDecimal_2Call::SELECTOR
            | assertApproxEqAbsDecimal_3Call::SELECTOR => assert_approx(self, state, true, false),
            assertApproxEqRel_0Call::SELECTOR
            | assertApproxEqRel_1Call::SELECTOR
            | assertApproxEqRelDecimal_0Call::SELECTOR
            | assertApproxEqRelDecimal_1Call::SELECTOR => assert_approx(self, state, false, true),
            assertApproxEqRel_2Call::SELECTOR
            | assertApproxEqRel_3Call::SELECTOR
            | assertApproxEqRelDecimal_2Call::SELECTOR
            | assertApproxEqRelDecimal_3Call::SELECTOR => assert_approx(self, state, true, true),
            assertLt_0Call::SELECTOR
            | assertLt_1Call::SELECTOR
            | assertLtDecimal_0Call::SELECTOR
            | assertLtDecimal_1Call::SELECTOR => assert_cmp(self, state, SymCmpOp::Ult, false),
            assertLe_0Call::SELECTOR
            | assertLe_1Call::SELECTOR
            | assertLeDecimal_0Call::SELECTOR
            | assertLeDecimal_1Call::SELECTOR => assert_cmp(self, state, SymCmpOp::Ule, false),
            assertGt_0Call::SELECTOR
            | assertGt_1Call::SELECTOR
            | assertGtDecimal_0Call::SELECTOR
            | assertGtDecimal_1Call::SELECTOR => assert_cmp(self, state, SymCmpOp::Ugt, false),
            assertGe_0Call::SELECTOR
            | assertGe_1Call::SELECTOR
            | assertGeDecimal_0Call::SELECTOR
            | assertGeDecimal_1Call::SELECTOR => assert_cmp(self, state, SymCmpOp::Uge, false),
            assertLt_2Call::SELECTOR
            | assertLt_3Call::SELECTOR
            | assertLtDecimal_2Call::SELECTOR
            | assertLtDecimal_3Call::SELECTOR => assert_cmp(self, state, SymCmpOp::Slt, false),
            assertGt_2Call::SELECTOR
            | assertGt_3Call::SELECTOR
            | assertGtDecimal_2Call::SELECTOR
            | assertGtDecimal_3Call::SELECTOR => assert_cmp(self, state, SymCmpOp::Sgt, false),
            assertLe_2Call::SELECTOR
            | assertLe_3Call::SELECTOR
            | assertLeDecimal_2Call::SELECTOR
            | assertLeDecimal_3Call::SELECTOR => assert_cmp(self, state, SymCmpOp::Sgt, true),
            assertGe_2Call::SELECTOR
            | assertGe_3Call::SELECTOR
            | assertGeDecimal_2Call::SELECTOR
            | assertGeDecimal_3Call::SELECTOR => assert_cmp(self, state, SymCmpOp::Slt, true),
            randomUint_0Call::SELECTOR | randomInt_0Call::SELECTOR => {
                let prefix = if selector == randomInt_0Call::SELECTOR {
                    "vmRandomInt"
                } else {
                    "vmRandomUint"
                };
                Ok(CheatcodeOutcome::Continue(vec![state.fresh_word(&mut self.cx, prefix)]))
            }
            randomUint_2Call::SELECTOR | randomInt_1Call::SELECTOR => {
                let signed = selector == randomInt_1Call::SELECTOR;
                let reason =
                    if signed { "symbolic randomInt bits" } else { "symbolic randomUint bits" };
                let bits = read_constrained_word(&mut self.cx, 0, reason)?;
                Self::validate_symbolic_integer_bits(bits, reason)?;
                Ok(CheatcodeOutcome::Continue(vec![if signed {
                    state.fresh_bounded_int(&mut self.cx, bits)
                } else {
                    state.fresh_bounded_uint(&mut self.cx, bits)
                }]))
            }
            randomUint_1Call::SELECTOR => {
                let min = state.memory.load_word(&mut self.cx, in_offset + 4)?;
                let max = state.memory.load_word(&mut self.cx, in_offset + 36)?;
                let value = state.fresh_word(&mut self.cx, "vmRandomUintRange");
                state.constraints.push(SymBoolExpr::cmp_word_expr(
                    &mut self.cx,
                    SymCmpOp::Uge,
                    &value,
                    min,
                ));
                state.constraints.push(SymBoolExpr::cmp_word_expr(
                    &mut self.cx,
                    SymCmpOp::Ule,
                    &value,
                    max,
                ));
                Ok(CheatcodeOutcome::Continue(vec![value]))
            }
            randomAddressCall::SELECTOR
            | randomBoolCall::SELECTOR
            | randomBytes4Call::SELECTOR
            | randomBytes8Call::SELECTOR => {
                // Fixed bytes are left-aligned.
                let (bits, shift) = match selector {
                    randomAddressCall::SELECTOR => (160, 0),
                    randomBoolCall::SELECTOR => (1, 0),
                    randomBytes4Call::SELECTOR => (32, 224),
                    _ => (64, 192),
                };
                let value = state.fresh_bounded_uint(&mut self.cx, U256::from(bits));
                let value = if shift == 0 { value } else { shift_left(&mut self.cx, value, shift) };
                Ok(CheatcodeOutcome::Continue(vec![value]))
            }
            randomBytesCall::SELECTOR => {
                let len = read_word(&mut self.cx, 0)?;
                let max_limit = self.config.max_dynamic_length as usize;
                let max_len = self.solver_upper_bound_usize(
                    state,
                    &len,
                    max_limit,
                    "symbolic randomBytes length",
                )?;
                let bytes = state.fresh_bytes(&mut self.cx, max_len);
                Ok(CheatcodeOutcome::ContinueData(abi_bytes_return_with_len(
                    &mut self.cx,
                    len,
                    bytes,
                )))
            }
            _ => {
                let result = state
                    .memory
                    .read_concrete(&mut self.cx, in_offset, in_size)
                    .ok()
                    .and_then(|input| VmCalls::abi_decode(&input).ok())
                    .and_then(|call| apply_pure_cheatcode(&call))
                    .ok_or_else(|| {
                        SymbolicError::Unsupported(unsupported_cheatcode_reason(selector))
                    })?;
                Ok(match result {
                    Ok(data) => CheatcodeOutcome::ContinueData(SymReturnData::from_concrete_bytes(
                        &mut self.cx,
                        data,
                    )),
                    Err(error) => CheatcodeOutcome::Revert(SymReturnData::from_concrete_bytes(
                        &mut self.cx,
                        error.abi_encode(),
                    )),
                })
            }
        }
    }

    pub(super) fn handle_symbolic_vm_cheatcode(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        selector: [u8; 4],
        in_offset: usize,
    ) -> Result<CheatcodeOutcome, SymbolicError> {
        let Some(cheatcode) = SymbolicVmCheatcode::from_selector(selector) else {
            return Err(SymbolicError::Unsupported("symbolic VM compatibility cheatcode"));
        };
        let args_offset = in_offset + 4;

        match cheatcode {
            SymbolicVmCheatcode::CreateUintBits(bits)
            | SymbolicVmCheatcode::CreateIntBits(bits) => {
                let value = if bits == 256 {
                    state.fresh_word(&mut self.cx, "svm")
                } else if matches!(cheatcode, SymbolicVmCheatcode::CreateIntBits(_)) {
                    state.fresh_bounded_int(&mut self.cx, U256::from(bits))
                } else {
                    state.fresh_bounded_uint(&mut self.cx, U256::from(bits))
                };
                Ok(SymReturnData::from_words(&mut self.cx, vec![value]))
            }
            SymbolicVmCheatcode::CreateBytesFixed(bytes) => {
                let value = if bytes == 32 {
                    state.fresh_word(&mut self.cx, "svm")
                } else {
                    let value = state.fresh_bounded_uint(&mut self.cx, U256::from(bytes * 8));
                    shift_left(&mut self.cx, value, (32 - bytes) * 8)
                };
                Ok(SymReturnData::from_words(&mut self.cx, vec![value]))
            }
            SymbolicVmCheatcode::CreateUint | SymbolicVmCheatcode::CreateInt => {
                let reason = "symbolic svm.create integer bits";
                let bits =
                    read_abi_constrained_word_arg(&mut self.cx, state, args_offset, 0, reason)?;
                Self::validate_symbolic_integer_bits(bits, reason)?;
                let value = if cheatcode == SymbolicVmCheatcode::CreateUint {
                    state.fresh_bounded_uint(&mut self.cx, bits)
                } else {
                    state.fresh_bounded_int(&mut self.cx, bits)
                };
                Ok(SymReturnData::from_words(&mut self.cx, vec![value]))
            }
            SymbolicVmCheatcode::CreateAddress | SymbolicVmCheatcode::CreateBool => {
                let bits = if cheatcode == SymbolicVmCheatcode::CreateAddress { 160 } else { 1 };
                let value = state.fresh_bounded_uint(&mut self.cx, U256::from(bits));
                Ok(SymReturnData::from_words(&mut self.cx, vec![value]))
            }
            SymbolicVmCheatcode::CreateBytes | SymbolicVmCheatcode::CreateString => {
                self.cx.used_default_length = true;
                if self.config.unbounded {
                    self.defer_incomplete(
                        "bounded svm.createBytes/createString length in unbounded proof mode",
                    );
                }
                let bytes =
                    state.fresh_bytes(&mut self.cx, self.config.default_dynamic_length as usize);
                Ok(abi_bytes_return(&mut self.cx, bytes))
            }
            SymbolicVmCheatcode::CreateBytesSized | SymbolicVmCheatcode::CreateStringSized => {
                let reason = if cheatcode == SymbolicVmCheatcode::CreateBytesSized {
                    "symbolic svm.createBytes length"
                } else {
                    "symbolic svm.createString length"
                };
                let len =
                    read_abi_constrained_word_arg(&mut self.cx, state, args_offset, 0, reason)?;
                let len = usize::try_from(len)
                    .ok()
                    .filter(|len| *len <= self.config.max_calldata_bytes as usize)
                    .ok_or(SymbolicError::Unsupported(reason))?;
                let bytes = state.fresh_bytes(&mut self.cx, len);
                Ok(abi_bytes_return(&mut self.cx, bytes))
            }
            SymbolicVmCheatcode::CreateCalldata { target, view_flag } => {
                return self.create_calldata_choices(
                    executor,
                    state,
                    target,
                    view_flag,
                    args_offset,
                );
            }
            SymbolicVmCheatcode::EnableSymbolicStorage => {
                let target =
                    read_abi_address_or_symbolic_slot_arg(&mut self.cx, state, args_offset, 0)?;
                state.world.set_arbitrary_storage(&self.cx, target);
                Ok(SymReturnData::empty(&mut self.cx))
            }
            SymbolicVmCheatcode::LoopInvariant => {
                unreachable!("loopInvariant is intercepted in call_concrete_target")
            }
            SymbolicVmCheatcode::SnapshotStorage => {
                let target = read_abi_address_word_arg(&mut self.cx, state, args_offset, 0)?;
                let id = state.snapshot_storage(&mut self.cx, executor, &target)?;
                Ok(SymReturnData::from_words(&mut self.cx, vec![id]))
            }
            SymbolicVmCheatcode::SnapshotState => {
                let id = state.snapshot_accounts(&mut self.cx, executor)?;
                Ok(SymReturnData::from_words(&mut self.cx, vec![id]))
            }
        }
        .map(CheatcodeOutcome::ContinueData)
    }

    /// Returns one choice per calldata shape of the contract that a `createCalldata` call names.
    fn create_calldata_choices(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        target: CreateCalldataTarget,
        view_flag: bool,
        args_offset: usize,
    ) -> Result<CheatcodeOutcome, SymbolicError> {
        let known_contracts = executor
            .known_contracts
            .ok_or(SymbolicError::Unsupported("symbolic svm.createCalldata project artifacts"))?;
        let abi = match target {
            CreateCalldataTarget::Address => {
                let address = read_abi_constrained_address_arg(
                    &mut self.cx,
                    state,
                    args_offset,
                    0,
                    "symbolic svm.createCalldata address",
                )?;
                let code = state.world.extcode(&mut self.cx, executor, address)?;
                let code = code.concrete_bytes(&mut self.cx, "symbolic svm.createCalldata code")?;
                known_contracts
                    .find_by_deployed_code_exact(&code)
                    .map(|(_, contract)| &contract.abi)
                    .ok_or(SymbolicError::Unsupported(
                        "symbolic svm.createCalldata unknown contract",
                    ))?
            }
            CreateCalldataTarget::Name => {
                let name = read_abi_string_arg(
                    &mut self.cx,
                    &state.memory,
                    args_offset,
                    0,
                    "symbolic svm.createCalldata name",
                )?;
                contract_abi(known_contracts, None, &name)?
            }
            CreateCalldataTarget::FileAndName => {
                let file = read_abi_string_arg(
                    &mut self.cx,
                    &state.memory,
                    args_offset,
                    0,
                    "symbolic svm.createCalldata file name",
                )?;
                let name = read_abi_string_arg(
                    &mut self.cx,
                    &state.memory,
                    args_offset,
                    1,
                    "symbolic svm.createCalldata name",
                )?;
                contract_abi(known_contracts, Some(&file), &name)?
            }
        };
        let include_view = view_flag
            && !read_abi_constrained_word_arg(
                &mut self.cx,
                state,
                args_offset,
                target.words(),
                "symbolic svm.createCalldata view flag",
            )?
            .is_zero();

        if self.config.unbounded {
            self.defer_incomplete("bounded svm.createCalldata length in unbounded proof mode");
        }
        let id = state.next_symbol;
        state.next_symbol += 1;
        // Positional `array_lengths` entries size the test function's own parameters.
        let config = SymbolicConfig { array_lengths: Vec::new(), ..self.config.clone() };
        let choices = SymbolicCalldata::contract_variants(
            abi,
            include_view,
            &config,
            &mut self.cx,
            &format!("svm_calldata_{id}"),
        )?
        .into_iter()
        .map(|calldata| {
            let bytes = calldata.abi_encoded_bytes(&mut self.cx);
            (calldata.into_constraints(), SymReturnData::from_bytes(&mut self.cx, bytes))
        })
        .collect();
        Ok(CheatcodeOutcome::Choices(choices))
    }

    /// Forks off the paths where `invalid` holds, on which the cheatcode call reverts with
    /// `revert_data`. Returns whether every path reverts, in which case `state` is the reverted
    /// path; otherwise `state` continues where `invalid` does not hold.
    pub(super) fn fork_cheatcode_revert(
        &mut self,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        invalid: SymBoolExpr,
        out_offset: &SymExpr,
        out_size: &BoundedCopySize,
        revert_data: impl FnOnce(&mut Self, &mut PathState) -> Result<SymReturnData, SymbolicError>,
    ) -> Result<bool, SymbolicError> {
        let (invalid_constraints, invalid_sat) =
            self.constraints_with_condition(state, invalid.clone())?;
        if !invalid_sat {
            return Ok(false);
        }
        let valid = invalid.not(&mut self.cx);
        if let Some(valid_constraints) = self.constraints_for_condition(state, valid)? {
            let mut revert_state = state.clone();
            revert_state.constraints = invalid_constraints;
            let return_data = revert_data(self, &mut revert_state)?;
            revert_cheatcode_call(
                &mut self.cx,
                &mut revert_state,
                out_offset.clone(),
                out_size,
                return_data,
            )?;
            worklist.push_back(revert_state);
            state.constraints = valid_constraints;
            return Ok(false);
        }
        let return_data = revert_data(self, state)?;
        revert_cheatcode_call(&mut self.cx, state, out_offset.clone(), out_size, return_data)?;
        Ok(true)
    }

    /// Forge decodes an assertion's trailing message even when the assertion passes, so it
    /// reverts when the message does not fit the input. The word handlers never read the message,
    /// so prove that it fits first.
    fn prove_assertion_message_fits(
        &mut self,
        state: &PathState,
        selector: [u8; 4],
        args_offset: usize,
        input_size: &SymExpr,
        in_size: usize,
    ) -> Result<(), SymbolicError> {
        const REASON: &str = "symbolic assertion message";
        if foundry_cheatcode_min_input_size(selector).is_none()
            || !VmCalls::signature_by_selector(selector).is_some_and(|s| s.starts_with("assert"))
        {
            return Ok(());
        }
        let params = vm_params(selector);
        if params.last() != Some(&DynSolType::String) {
            return Ok(());
        }
        let offset = read_abi_word_arg(&mut self.cx, &state.memory, args_offset, params.len() - 1)?;
        let data_offset = self
            .constrained_word_with_solver(state, &offset)?
            .and_then(|offset| usize::try_from(offset).ok())
            .and_then(|offset| offset.checked_add(4 + 32))
            .filter(|end| *end <= in_size)
            .ok_or(SymbolicError::Unsupported(REASON))?;
        let length = state.memory.load_word(&mut self.cx, args_offset + data_offset - 4 - 32)?;
        // Bounding the length keeps the end below from wrapping.
        let long = SymBoolExpr::cmp_word_const(
            &mut self.cx,
            SymCmpOp::Ugt,
            &length,
            U256::from(in_size - data_offset),
        );
        if self.constraints_with_condition(state, long)?.1 {
            return Err(SymbolicError::Unsupported(REASON));
        }
        // Some older message overloads have a table minimum without the offset word.
        if !self.proves_expr_at_least(state, input_size, 4 + 32 * params.len())? {
            return Err(SymbolicError::Unsupported(REASON));
        }
        let data_offset = SymExpr::constant(&mut self.cx, U256::from(data_offset));
        let end = SymExpr::binop(&mut self.cx, SymBinOp::Add, data_offset, length);
        let short = SymBoolExpr::cmp(&mut self.cx, SymCmpOp::Ult, input_size.clone(), end);
        if self.constraints_with_condition(state, short)?.1 {
            return Err(SymbolicError::Unsupported(REASON));
        }
        Ok(())
    }

    /// Loads the input word at `offset` past the start of an input at a symbolic offset with the
    /// given `(start, minimum, maximum)` bounds, as a `usize` when the path fixes it.
    fn load_input_usize(
        &mut self,
        state: &PathState,
        (input_offset, minimum_offset, maximum_offset): (&SymExpr, usize, Option<usize>),
        offset: usize,
    ) -> Result<Option<usize>, SymbolicError> {
        let word = state.memory.load_word_offset_with_bounds(
            &mut self.cx,
            input_offset,
            offset,
            minimum_offset,
            maximum_offset,
        );
        Ok(self
            .constrained_word_with_solver(state, &word)?
            .and_then(|word| usize::try_from(word).ok()))
    }
}

/// Bounds the concrete accounts a cheatcode write through a free symbolic address, or a CALL that
/// sends value to a symbolic target, forks over.
pub(super) const MAX_FREE_ADDRESS_ALIAS_CANDIDATES: usize = 32;

/// Returns the ABI of the project contract or interface named `name`, in source file `file` when
/// given. Artifacts of one name with the same ABI, such as builds for several compiler versions,
/// are not ambiguous.
fn contract_abi<'a>(
    known_contracts: &'a ContractsByArtifact,
    file: Option<&str>,
    name: &str,
) -> Result<&'a JsonAbi, SymbolicError> {
    let mut abis = known_contracts
        .iter()
        .filter(|(id, _)| {
            (id.name == name || id.identifier() == name)
                && file.is_none_or(|file| id.source.ends_with(file))
        })
        .map(|(_, contract)| &contract.abi);
    let abi = abis
        .next()
        .ok_or(SymbolicError::Unsupported("symbolic svm.createCalldata unknown contract"))?;
    if abis.any(|other| other != abi) {
        return Err(SymbolicError::Unsupported("symbolic svm.createCalldata ambiguous contract"));
    }
    Ok(abi)
}

/// Returns the condition under which Forge's `assertApproxEqAbs` or `assertApproxEqRel` passes.
///
/// The delta is `|left - right|`, which fits in a word even for signed operands. A relative check
/// divides `delta * 10^18` by `|right|` over 512 bits, and fails when `right` is zero and `left`
/// is not, or when the quotient does not fit in a word.
fn approx_eq_condition(
    cx: &mut SymCx,
    left: SymExpr,
    right: SymExpr,
    max_delta: SymExpr,
    signed: bool,
    relative: bool,
) -> SymBoolExpr {
    let less = if signed { SymCmpOp::Slt } else { SymCmpOp::Ult };
    let less = SymBoolExpr::cmp(cx, less, left.clone(), right.clone());
    let up = SymExpr::binop(cx, SymBinOp::Sub, right.clone(), left.clone());
    let down = SymExpr::binop(cx, SymBinOp::Sub, left.clone(), right.clone());
    let delta = SymExpr::ite(cx, less, up, down);
    if !relative {
        return SymBoolExpr::cmp(cx, SymCmpOp::Ule, delta, max_delta);
    }
    let zero = SymExpr::zero(cx);
    let magnitude = if signed {
        let negative = SymBoolExpr::cmp(cx, SymCmpOp::Slt, right.clone(), zero.clone());
        let negated = SymExpr::binop(cx, SymBinOp::Sub, zero.clone(), right.clone());
        SymExpr::ite(cx, negative, negated, right.clone())
    } else {
        right.clone()
    };
    let scale = SymExpr::constant(cx, U256::from(10).pow(U256::from(18)));
    let high = SymExpr::binop(cx, SymBinOp::MulHigh, delta.clone(), scale.clone());
    let fits = SymBoolExpr::cmp(cx, SymCmpOp::Ult, high, magnitude.clone());
    let quotient = SymExpr::ternop(cx, SymTernOp::MulDiv, delta, scale, magnitude);
    let within = SymBoolExpr::cmp(cx, SymCmpOp::Ule, quotient, max_delta);
    let defined = SymBoolExpr::and(cx, vec![fits, within]);
    let right_zero = SymBoolExpr::eq(cx, right, zero.clone());
    let left_zero = SymBoolExpr::eq(cx, left, zero);
    let both_zero = SymBoolExpr::and(cx, vec![right_zero, left_zero]);
    SymBoolExpr::or(cx, vec![both_zero, defined])
}

/// Returns the reason why a run is incomplete at a cheatcode that the engine does not support.
fn unsupported_cheatcode_reason(selector: [u8; 4]) -> &'static str {
    static REASONS: LazyLock<HashMap<[u8; 4], String>> = LazyLock::new(|| {
        VmCalls::SELECTORS
            .iter()
            .filter_map(|&selector| {
                let name = VmCalls::name_by_selector(selector)?;
                Some((selector, format!("cheatcode vm.{name}")))
            })
            .collect()
    });
    REASONS.get(&selector).map_or("unknown Foundry cheatcode", String::as_str)
}
