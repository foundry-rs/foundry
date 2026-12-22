use super::*;
use evm2::{constants::STACK_LIMIT, interpreter::opcode::OpCode};
use foundry_evm::inspectors::cheatcodes::StorageHook;

enum MappingStorageProvenance {
    None,
    Exact(SymbolicMappingProvenance),
    Fork { equality: Vec<SymBoolExpr>, inequality: Vec<SymBoolExpr> },
}

impl SymbolicExecutor {
    fn classify_mapping_match(
        &mut self,
        state: &PathState,
        matches: SymBoolExpr,
        provenance: SymbolicMappingProvenance,
    ) -> Result<Option<MappingStorageProvenance>, SymbolicError> {
        let does_not_match = matches.clone().not(&mut self.cx);
        let (inequality, inequality_is_sat) =
            self.constraints_with_condition(state, does_not_match)?;
        if !inequality_is_sat {
            return Ok(Some(MappingStorageProvenance::Exact(provenance)));
        }
        let (equality, equality_is_sat) = self.constraints_with_condition(state, matches)?;
        Ok(equality_is_sat.then_some(MappingStorageProvenance::Fork { equality, inequality }))
    }

    fn observed_mapping_chain(
        &mut self,
        state: &PathState,
        hash: &SymExpr,
    ) -> Option<(SymExpr, Vec<SymExpr>)> {
        let account = state.storage_address;
        let mut current = hash.clone();
        let mut keys = Vec::new();
        let mut visited = Vec::new();
        loop {
            if visited.contains(&current) {
                return None;
            }
            visited.push(current.clone());
            let Some(bytes) =
                state.mapping_hook_keccak_preimages.get(&(account, current.clone())).cloned()
            else {
                keys.reverse();
                return Some((current, keys));
            };
            if bytes.len() != 64 {
                return None;
            }
            keys.push(SymExpr::from_bytes(&mut self.cx, bytes[..32].iter().cloned()));
            current = SymExpr::from_bytes(&mut self.cx, bytes[32..64].iter().cloned());
        }
    }

    fn mapping_storage_provenance(
        &mut self,
        state: &PathState,
        key: &SymExpr,
    ) -> Result<MappingStorageProvenance, SymbolicError> {
        let account = state.storage_address;
        let observed = |hash: &SymExpr| {
            state.mapping_hook_keccak_preimages.get(&(account, hash.clone())).cloned()
        };
        if let Some(provenance) =
            key.storage_mapping_provenance_observed_with(&mut self.cx, observed)
        {
            return Ok(MappingStorageProvenance::Exact(provenance));
        }
        let mut hashes = state
            .mapping_hook_keccak_preimages
            .keys()
            .filter(|(address, _)| *address == account)
            .map(|(_, hash)| hash.clone())
            .collect::<Vec<_>>();
        let contains_observed_hash =
            hashes.iter().any(|hash| key.visit_bool(|candidate| candidate == hash));
        let key_is_const = key.as_const().is_some();
        let key_contains_keccak = key.contains_keccak();
        let key_is_storage_mapping_key = key.storage_mapping_key(&mut self.cx).is_some();
        let roots = state
            .mapping_storage_store_hooks
            .keys()
            .filter(|(address, _)| *address == account)
            .map(|(_, root)| *root)
            .collect::<Vec<_>>();
        hashes.sort_by_key(|hash| hash != key);
        for hash in hashes {
            if contains_observed_hash && !key.visit_bool(|candidate| candidate == &hash) {
                continue;
            }
            let use_legacy_match = contains_observed_hash || !key_contains_keccak;
            if use_legacy_match
                && let Some(provenance) =
                    hash.storage_mapping_provenance_observed_with(&mut self.cx, |candidate| {
                        state
                            .mapping_hook_keccak_preimages
                            .get(&(account, candidate.clone()))
                            .cloned()
                    })
            {
                if !state.mapping_storage_store_hooks.contains_key(&(account, provenance.root_slot))
                {
                    continue;
                }
                let equality = SymBoolExpr::eq(&mut self.cx, key.clone(), hash.clone());
                if key_is_const {
                    let inequality = equality.not(&mut self.cx);
                    let (_, inequality_is_sat) =
                        self.constraints_with_condition(state, inequality)?;
                    if !inequality_is_sat {
                        return Ok(MappingStorageProvenance::Exact(provenance));
                    }
                    continue;
                }
                if let Some(provenance) =
                    self.classify_mapping_match(state, equality, provenance)?
                {
                    return Ok(provenance);
                }
                continue;
            }
            if (key_is_const || key_contains_keccak) && !key_is_storage_mapping_key {
                continue;
            }
            let Some((root, keys)) = self.observed_mapping_chain(state, &hash) else {
                continue;
            };
            for &root_slot in &roots {
                let slot_matches = if key_is_const || key.visit_bool(|candidate| candidate == &hash)
                {
                    SymBoolExpr::eq(&mut self.cx, key.clone(), hash.clone())
                } else {
                    key.storage_key_eq(&mut self.cx, &hash)
                };
                let matches = if let Some(constrained_root) =
                    state.constrained_word(&mut self.cx, &root)
                {
                    if constrained_root != root_slot {
                        continue;
                    }
                    slot_matches
                } else {
                    let root_slot_expr = SymExpr::constant(&mut self.cx, root_slot);
                    let root_matches = SymBoolExpr::eq(&mut self.cx, root.clone(), root_slot_expr);
                    SymBoolExpr::and(&mut self.cx, vec![slot_matches, root_matches])
                };
                let provenance = SymbolicMappingProvenance { root_slot, keys: keys.clone() };
                if let Some(provenance) = self.classify_mapping_match(state, matches, provenance)? {
                    return Ok(provenance);
                }
            }
        }
        Ok(MappingStorageProvenance::None)
    }

    fn storage_hook_calldata(
        &mut self,
        selector: [u8; 4],
        words: impl IntoIterator<Item = SymExpr>,
    ) -> SymCalldata {
        let selector = SymBytes::concrete(&mut self.cx, selector.to_vec());
        let words = words.into_iter().map(|word| word.into_bytes(&mut self.cx)).collect::<Vec<_>>();
        let bytes = SymBytes::concat(&mut self.cx, std::iter::once(selector).chain(words));
        SymCalldata::from_bytes(&mut self.cx, bytes)
    }

    fn mapping_storage_hook_calldata(
        &mut self,
        selector: [u8; 4],
        [account, computed_slot, root_slot, old_value, new_value]: [SymExpr; 5],
        keys: Vec<SymExpr>,
    ) -> SymCalldata {
        let selector = SymBytes::concrete(&mut self.cx, selector.to_vec());
        let keys_offset = SymExpr::constant(&mut self.cx, U256::from(6 * 32));
        let mut words = vec![account, computed_slot, root_slot, keys_offset, old_value, new_value];
        words.push(SymExpr::constant(&mut self.cx, U256::from(keys.len())));
        words.extend(keys);
        let words = words.into_iter().map(|word| word.into_bytes(&mut self.cx)).collect::<Vec<_>>();
        let bytes = SymBytes::concat(&mut self.cx, std::iter::once(selector).chain(words));
        SymCalldata::from_bytes(&mut self.cx, bytes)
    }

    fn invoke_storage_hook(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        used_paths: usize,
        hook: StorageHook,
        calldata: SymCalldata,
    ) -> Result<StepOutcome, SymbolicError> {
        let code = state.world.extcode(&mut self.cx, executor, hook.callback_target)?;
        if code.is_empty() {
            return Ok(StepOutcome::Continue);
        }

        let callvalue = SymExpr::zero(&mut self.cx);
        let frame = CallFrame::new(
            &mut self.cx,
            hook.callback_target,
            hook.callback_target,
            CHEATCODE_ADDRESS,
            callvalue,
            false,
            calldata,
        );
        let child = state.storage_hook_child(frame);
        let outcomes = self.execute_external_call(executor, child, &code, used_paths)?;
        if outcomes.is_empty() {
            return Ok(StepOutcome::AssumeRejected);
        }

        let mut parents = VecDeque::with_capacity(outcomes.len());
        for mut outcome in outcomes {
            reject_left_prank(executor, &outcome.state)?;
            let mut parent = state.clone();
            parent.constraints = std::mem::take(&mut outcome.state.constraints);
            parent.witness_preferences = std::mem::take(&mut outcome.state.witness_preferences);
            parent.next_symbol = outcome.state.next_symbol;
            parent.svm_returns = std::mem::take(&mut outcome.state.svm_returns);
            parent.storage_load_hooks = std::mem::take(&mut outcome.state.storage_load_hooks);
            parent.storage_store_hooks = std::mem::take(&mut outcome.state.storage_store_hooks);
            parent.mapping_storage_store_hooks =
                std::mem::take(&mut outcome.state.mapping_storage_store_hooks);
            parent.mapping_hook_keccak_preimages =
                std::mem::take(&mut outcome.state.mapping_hook_keccak_preimages);
            parent.persistent_writes = std::mem::take(&mut outcome.state.persistent_writes);
            parent.storage_hook_active = false;
            parent.reverter = outcome.state.reverter;

            match outcome.status {
                CallStatus::Success => {
                    parent.world = outcome.state.world;
                    parent.block = outcome.state.block;
                }
                CallStatus::Revert | CallStatus::ExceptionalHalt | CallStatus::Failure => {
                    if outcome.status == CallStatus::Revert {
                        parent.reverter.get_or_insert(hook.callback_target);
                    }
                    parent.world.merge_replay_metadata_from(&outcome.state.world);
                    let start = state.persistent_writes.len();
                    parent.replay_persistent_writes(&mut self.cx, executor, start)?;
                    parent.return_data = outcome.state.frame.return_data;
                    parent.pending_storage_hook_revert = true;
                }
            }
            parents.push_back(parent);
        }

        Ok(match self.resume_parent_paths(state, worklist, parents) {
            StepOutcome::Continue if std::mem::take(&mut state.pending_storage_hook_revert) => {
                StepOutcome::Revert
            }
            outcome => outcome,
        })
    }

    fn push_comparison_result(
        &mut self,
        state: &mut PathState,
        op_pc: usize,
        opcode: u8,
        condition: SymBoolExpr,
    ) -> Result<StepOutcome, SymbolicError> {
        if !self.apply_branch_target_constraint(state, op_pc, opcode, &condition)? {
            return Ok(StepOutcome::AssumeRejected);
        }
        let value = SymExpr::bool_word(&mut self.cx, condition);
        state.stack.push(value)?;
        Ok(StepOutcome::Continue)
    }

    fn apply_branch_target_constraint(
        &mut self,
        state: &mut PathState,
        op_pc: usize,
        opcode: u8,
        condition: &SymBoolExpr,
    ) -> Result<bool, SymbolicError> {
        let Some(target) = state.branch_target() else {
            return Ok(true);
        };
        if state.satisfies_branch_target() {
            return Ok(true);
        }
        if !target.matches(state.address, op_pc, opcode) {
            return Ok(true);
        }

        let desired =
            if target.result() { condition.clone().not(&mut self.cx) } else { condition.clone() };
        let mut constraints = state.constraints.clone();
        constraints.push(desired);
        if !self.branch_is_sat_or_defer(state, &constraints)? {
            return Ok(false);
        }
        state.constraints = constraints;
        state.mark_branch_target_reached();
        Ok(true)
    }

    fn guard_fixed_memory_access(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        offset: &SymExpr,
        size: usize,
    ) -> Result<Option<StepOutcome>, SymbolicError> {
        let memory_limit = executor.memory_limit;
        let host_max_offset = (usize::MAX & !31usize).checked_sub(size);
        let constrained_offset = state.constrained_usize_checked(&mut self.cx, offset);
        if constrained_offset.as_ref().is_some_and(|offset| match offset {
            Ok(offset) => host_max_offset.is_none_or(|max| *offset > max),
            Err(_) => true,
        }) {
            if self.ignores_out_of_gas() {
                return Ok(Some(StepOutcome::AssumeRejected));
            }
            return Ok(Some(self.memory_halt(state)));
        }

        let expanded_size_bound = state
            .upper_bound_usize(&mut self.cx, offset)
            .and_then(|offset| offset.checked_add(size))
            .and_then(|end| end.checked_add(31))
            .and_then(|end| u64::try_from(end & !31usize).ok());
        if expanded_size_bound.is_some_and(|size| size <= memory_limit) {
            return Ok(None);
        }

        let representable = if let Some(host_max_offset) = host_max_offset {
            let host_max_offset = SymExpr::constant(&mut self.cx, U256::from(host_max_offset));
            SymBoolExpr::cmp_word_expr(&mut self.cx, SymCmpOp::Ule, offset, host_max_offset)
        } else {
            SymBoolExpr::constant(&mut self.cx, false)
        };
        let size = SymExpr::constant(&mut self.cx, U256::from(size));
        let local_size =
            state.memory.size_after_range_expansion_word(&mut self.cx, offset.clone(), size);
        if let Some(local_size) = local_size.as_const() {
            if local_size <= U256::from(memory_limit) {
                return Ok(None);
            }
            if self.ignores_out_of_gas() {
                return Ok(Some(StepOutcome::AssumeRejected));
            }
            return Ok(Some(self.memory_halt(state)));
        }
        let memory_limit = SymExpr::constant(&mut self.cx, U256::from(memory_limit));
        let within_limit = SymBoolExpr::cmp(&mut self.cx, SymCmpOp::Ule, local_size, memory_limit);
        let valid_access = SymBoolExpr::and(&mut self.cx, vec![representable, within_limit]);
        if self.ignores_out_of_gas() {
            let (constraints, feasible) = self.constraints_with_condition(state, valid_access)?;
            if !feasible {
                return Ok(Some(StepOutcome::AssumeRejected));
            }
            state.constraints = constraints;
            return Ok(None);
        }
        let outcome = self.apply_memory_access_guard(state, worklist, valid_access)?;
        if matches!(outcome, Some(StepOutcome::ExceptionalHalt)) {
            state.memory_halt_pc = Some(state.pc - 1);
        }
        Ok(outcome)
    }

    fn apply_memory_access_guard(
        &mut self,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        valid_access: SymBoolExpr,
    ) -> Result<Option<StepOutcome>, SymbolicError> {
        let (valid_constraints, valid_sat) =
            self.constraints_with_condition(state, valid_access.clone())?;
        let invalid = valid_access.clone().not(&mut self.cx);
        let (invalid_constraints, invalid_sat) = self.constraints_with_condition(state, invalid)?;
        match (valid_sat, invalid_sat) {
            (true, true) => {
                let (valid_seed_models, invalid_seed_models) =
                    state.split_corpus_seed_models(&valid_access);
                let mut valid = state.clone();
                valid.pc = valid.pc.saturating_sub(1);
                valid.depth = valid.depth.saturating_sub(1);
                valid.constraints = valid_constraints;
                valid.set_corpus_seed_models(valid_seed_models);
                worklist.push_back(valid);
                state.constraints = invalid_constraints;
                state.set_corpus_seed_models(invalid_seed_models);
                state.return_data = SymReturnData::empty(&mut self.cx);
                Ok(Some(StepOutcome::ExceptionalHalt))
            }
            (true, false) => {
                state.constraints = valid_constraints;
                Ok(None)
            }
            (false, true) => {
                state.constraints = invalid_constraints;
                state.return_data = SymReturnData::empty(&mut self.cx);
                Ok(Some(StepOutcome::ExceptionalHalt))
            }
            (false, false) => Ok(Some(StepOutcome::AssumeRejected)),
        }
    }

    /// Halts `state` exceptionally on a memory access the EVM cannot expand to. The access is
    /// the instruction before `state.pc`.
    fn memory_halt(&mut self, state: &mut PathState) -> StepOutcome {
        state.return_data = SymReturnData::empty(&mut self.cx);
        state.memory_halt_pc = Some(state.pc - 1);
        StepOutcome::ExceptionalHalt
    }

    pub(super) fn guard_memory_range(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        offset: &SymExpr,
        size: &SymExpr,
    ) -> Result<Option<StepOutcome>, SymbolicError> {
        let memory_limit = executor.memory_limit;
        if let (Some(offset_value), Some(size_value)) = (offset.as_const(), size.as_const()) {
            let valid = size_value.is_zero()
                || usize::try_from(offset_value)
                    .ok()
                    .zip(usize::try_from(size_value).ok())
                    .and_then(|(offset, size)| offset.checked_add(size))
                    .and_then(|end| end.checked_add(31))
                    .and_then(|end| u64::try_from(end & !31usize).ok())
                    .is_some_and(|end| end <= memory_limit);
            if !valid {
                if self.ignores_out_of_gas() {
                    return Ok(Some(StepOutcome::AssumeRejected));
                }
                return Ok(Some(self.memory_halt(state)));
            }
            state.memory.expand_range(&mut self.cx, offset.clone(), size.clone());
            return Ok(None);
        }

        let offset_bound = state.upper_bound_usize(&mut self.cx, offset);
        let size_bound = state.upper_bound_usize(&mut self.cx, size);
        if offset_bound
            .zip(size_bound)
            .and_then(|(offset, size)| offset.checked_add(size))
            .and_then(|end| end.checked_add(31))
            .and_then(|end| u64::try_from(end & !31usize).ok())
            .is_some_and(|end| end <= memory_limit)
        {
            state.memory.expand_range(&mut self.cx, offset.clone(), size.clone());
            return Ok(None);
        }

        let zero_size = SymBoolExpr::eq_word_const(&mut self.cx, size, U256::ZERO);
        let host_max = SymExpr::constant(&mut self.cx, U256::from(usize::MAX & !31usize));
        let size_fits =
            SymBoolExpr::cmp_word_expr(&mut self.cx, SymCmpOp::Ule, size, host_max.clone());
        let max_offset = SymExpr::binop(&mut self.cx, SymBinOp::Sub, host_max, size.clone());
        let offset_fits =
            SymBoolExpr::cmp_word_expr(&mut self.cx, SymCmpOp::Ule, offset, max_offset);

        let local_size = state.memory.size_after_range_expansion_word(
            &mut self.cx,
            offset.clone(),
            size.clone(),
        );
        let memory_limit = SymExpr::constant(&mut self.cx, U256::from(memory_limit));
        let local_fits = SymBoolExpr::cmp(&mut self.cx, SymCmpOp::Ule, local_size, memory_limit);
        let nonzero_valid =
            SymBoolExpr::and(&mut self.cx, vec![size_fits, offset_fits, local_fits]);
        let valid_access = SymBoolExpr::or(&mut self.cx, vec![zero_size, nonzero_valid]);

        // An equivalence check modulo gas leaves out the inputs that run out of memory gas.
        if self.ignores_out_of_gas() {
            let (constraints, feasible) = self.constraints_with_condition(state, valid_access)?;
            if !feasible {
                return Ok(Some(StepOutcome::AssumeRejected));
            }
            state.constraints = constraints;
            state.memory.expand_range(&mut self.cx, offset.clone(), size.clone());
            return Ok(None);
        }
        let outcome = self.apply_memory_access_guard(state, worklist, valid_access)?;
        if outcome.is_none() {
            state.memory.expand_range(&mut self.cx, offset.clone(), size.clone());
        }
        if matches!(outcome, Some(StepOutcome::ExceptionalHalt)) {
            state.memory_halt_pc = Some(state.pc - 1);
        }
        Ok(outcome)
    }

    pub(super) fn step(
        &mut self,
        executor: &ExecutorView<'_>,
        code: &SymCode,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        used_paths: usize,
        op: u8,
    ) -> Result<StepOutcome, SymbolicError> {
        // A path that kept running without a feasibility check, such as a caught `vm.assume`
        // rejection, is checked before it calls out or logs: a callee, cheatcodes in particular,
        // or a pending `vm.expectEmit` can record limitations for the whole run.
        if matches!(
            op,
            opcode::CALL
                | opcode::CALLCODE
                | opcode::DELEGATECALL
                | opcode::STATICCALL
                | opcode::CREATE
                | opcode::CREATE2
                | opcode::LOG0..=opcode::LOG4
        ) && !self.deferred_path_is_feasible(state)?
        {
            return Ok(StepOutcome::AssumeRejected);
        }
        state.pc += 1;

        if executor.spec_id < opcode_activation(op) {
            state.return_data = SymReturnData::empty(&mut self.cx);
            return Ok(StepOutcome::ExceptionalHalt);
        }

        // The EVM halts a frame exceptionally before it runs an undefined opcode or one whose
        // stack inputs or outputs do not fit, so the handlers below never see such a stack.
        let fits = OpCode::new(op).is_some_and(|opcode| {
            let height = state.stack.len();
            let inputs = opcode.inputs() as usize;
            height >= inputs && height - inputs + opcode.outputs() as usize <= STACK_LIMIT
        });
        if !fits {
            state.return_data = SymReturnData::empty(&mut self.cx);
            return Ok(StepOutcome::ExceptionalHalt);
        }
        // An account the path fixed a free address to must hold the state written through the
        // address before an opcode reads or writes it.
        if matches!(
            op,
            opcode::BALANCE
                | opcode::EXTCODESIZE
                | opcode::EXTCODECOPY
                | opcode::EXTCODEHASH
                | opcode::CALL
                | opcode::CALLCODE
                | opcode::DELEGATECALL
                | opcode::STATICCALL
                | opcode::CREATE
                | opcode::CREATE2
                | opcode::SELFDESTRUCT
        ) {
            state.settle_fixed_addresses(&mut self.cx, executor)?;
        }
        if self.split_concrete_ite_operands(state, worklist, op) {
            return Ok(StepOutcome::Forked);
        }

        match op {
            opcode::PUSH0 => {
                state.stack.push(SymExpr::zero(&mut self.cx))?;
            }
            opcode::PUSH1..=opcode::PUSH32 => {
                let n = (op - opcode::PUSH1 + 1) as usize;
                // Data cut off by the end of the code is zero-padded, and the frame then stops.
                let value = code.push_data_word(&mut self.cx, state.pc, n);
                state.pc = state.pc.saturating_add(n);
                state.stack.push(value)?;
            }
            opcode::DUP1..=opcode::DUP16 => {
                let n = (op - opcode::DUP1 + 1) as usize;
                let value = state.stack.peek(n - 1)?.clone();
                state.stack.push(value)?;
            }
            opcode::SWAP1..=opcode::SWAP16 => {
                let n = (op - opcode::SWAP1 + 1) as usize;
                state.stack.exchange(0, n)?;
            }
            opcode::DUPN | opcode::SWAPN | opcode::EXCHANGE => {
                // EIP-8024: a missing trailing immediate reads as zero, like revm's padded code.
                let immediate = code.opcode(&mut self.cx, state.pc)?.unwrap_or_default();
                state.pc += 1;
                let decoded = if op == opcode::EXCHANGE {
                    decode_exchange_immediate(immediate)
                } else {
                    decode_stack_immediate(immediate).map(|n| (0, n))
                };
                let Some((n, m)) = decoded else {
                    return Ok(StepOutcome::ExceptionalHalt);
                };
                if op == opcode::DUPN {
                    let value = state.stack.peek(m - 1)?.clone();
                    state.stack.push(value)?;
                } else {
                    state.stack.exchange(n, m)?;
                }
            }
            opcode::STOP => {
                // STOP returns no output; drop the return data of the frame's last call.
                state.return_data = SymReturnData::empty(&mut self.cx);
                return Ok(StepOutcome::Halt);
            }
            opcode::ADD | opcode::SUB | opcode::MUL | opcode::AND | opcode::OR | opcode::XOR => {
                let bin_op = match op {
                    opcode::ADD => SymBinOp::Add,
                    opcode::SUB => SymBinOp::Sub,
                    opcode::MUL => SymBinOp::Mul,
                    opcode::AND => SymBinOp::And,
                    opcode::OR => SymBinOp::Or,
                    _ => SymBinOp::Xor,
                };
                state.bin_word(&mut self.cx, bin_op)?
            }
            opcode::EXP => state.exp_word(&mut self.cx)?,
            opcode::DIV | opcode::SDIV | opcode::MOD | opcode::SMOD => {
                let bin_op = match op {
                    opcode::DIV => SymBinOp::UDiv,
                    opcode::SDIV => SymBinOp::SDiv,
                    opcode::MOD => SymBinOp::URem,
                    _ => SymBinOp::SRem,
                };
                state.bin_word_div_zero_guard(&mut self.cx, bin_op)?
            }
            opcode::ADDMOD | opcode::MULMOD => {
                let a = state.stack.pop()?;
                let b = state.stack.pop()?;
                let n = state.stack.pop()?;
                let tern_op =
                    if op == opcode::ADDMOD { SymTernOp::AddMod } else { SymTernOp::MulMod };
                state.stack.push(SymExpr::ternop(&mut self.cx, tern_op, a, b, n))?;
            }
            opcode::LT | opcode::GT | opcode::SLT | opcode::SGT => {
                let op_pc = state.pc - 1;
                let cmp_op = match op {
                    opcode::LT => SymCmpOp::Ult,
                    opcode::GT => SymCmpOp::Ugt,
                    opcode::SLT => SymCmpOp::Slt,
                    _ => SymCmpOp::Sgt,
                };
                let condition = state.cmp_word_condition(&mut self.cx, cmp_op)?;
                return self.push_comparison_result(state, op_pc, op, condition);
            }
            opcode::EQ => {
                let op_pc = state.pc - 1;
                let a = state.stack.pop()?;
                let b = state.stack.pop()?;
                let condition = SymBoolExpr::eq(&mut self.cx, b, a);
                return self.push_comparison_result(state, op_pc, op, condition);
            }
            opcode::ISZERO => {
                let op_pc = state.pc - 1;
                let value = state.stack.pop()?;
                let value = value.into_zero_bool(&mut self.cx);
                return self.push_comparison_result(state, op_pc, op, value);
            }
            opcode::NOT => {
                let value = state.stack.pop()?;
                state.stack.push(SymExpr::not(&mut self.cx, value))?;
            }
            opcode::SIGNEXTEND => {
                let byte_index = state.stack.pop()?;
                let value = state.stack.pop()?;
                state.stack.push(signextend_word_dynamic(&mut self.cx, byte_index, value))?;
            }
            opcode::BYTE => {
                let index = state.stack.pop()?;
                let word = state.stack.pop()?;
                state.stack.push(byte_word_dynamic(&mut self.cx, index, word))?;
            }
            opcode::SHL => state.shift_word(&mut self.cx, SymBinOp::Shl)?,
            opcode::SHR => state.shift_word(&mut self.cx, SymBinOp::Shr)?,
            opcode::SAR => state.shift_word(&mut self.cx, SymBinOp::Sar)?,
            opcode::CLZ => {
                let value = state.stack.pop()?;
                state.stack.push(clz_word(&mut self.cx, value))?;
            }
            opcode::KECCAK256 => {
                let offset = state.stack.peek(0)?.clone();
                let size = state.stack.peek(1)?.clone();
                if let Some(outcome) =
                    self.guard_memory_range(executor, state, worklist, &offset, &size)?
                {
                    return Ok(outcome);
                }
                let offset = state.stack.pop()?;
                let size = state.stack.pop()?;
                match state.constrained_usize_checked(&mut self.cx, &size) {
                    Some(Ok(size)) => {
                        let bytes = state.memory.read_byte_exprs_offset(&mut self.cx, offset, size);
                        let hash = keccak_word(&mut self.cx, bytes.clone());
                        let has_mapping_hook = state
                            .mapping_storage_store_hooks
                            .keys()
                            .any(|(address, _)| *address == state.storage_address);
                        if has_mapping_hook && !state.storage_hook_active && size == 64 {
                            state
                                .mapping_hook_keccak_preimages
                                .entry((state.storage_address, hash.clone()))
                                .or_insert_with(|| bytes.into());
                        }
                        state.stack.push(hash)?;
                    }
                    Some(Err(_)) => {
                        return Ok(StepOutcome::Revert);
                    }
                    None => {
                        let has_mapping_hook = state
                            .mapping_storage_store_hooks
                            .keys()
                            .any(|(address, _)| *address == state.storage_address);
                        if has_mapping_hook && !state.storage_hook_active {
                            let mapping_size = SymExpr::constant(&mut self.cx, U256::from(64));
                            let mapping_size_feasible =
                                SymBoolExpr::eq(&mut self.cx, size.clone(), mapping_size);
                            let (_, mapping_size_feasible) =
                                self.constraints_with_condition(state, mapping_size_feasible)?;
                            if mapping_size_feasible {
                                self.defer_incomplete(
                                    "symbolic KECCAK256 size may conceal mapping provenance",
                                );
                            }
                        }
                        let max_limit = self.config.max_calldata_bytes as usize;
                        let max_size = match self.solver_upper_bound_usize(
                            state,
                            &size,
                            max_limit,
                            "symbolic SHA3 size",
                        ) {
                            Ok(max_size) => max_size,
                            // An equivalence check hashes an unbounded region to a symbol named
                            // by the whole memory, the offset and the size, so equal memory
                            // gives the two programs the same hash.
                            Err(SymbolicError::Unsupported(_)) if self.equivalence.is_some() => {
                                let mut identity = state.memory.identity_exprs(&mut self.cx);
                                identity.push(offset);
                                identity.push(size);
                                let digest = ExpressionDigests::identity(identity.iter());
                                let hash =
                                    SymExpr::var(&mut self.cx, &format!("keccak_{digest:x}"));
                                state.stack.push(hash)?;
                                return Ok(StepOutcome::Continue);
                            }
                            Err(err) => return Err(err),
                        };
                        let bytes = state.memory.read_byte_exprs_symbolic_size(
                            &mut self.cx,
                            offset,
                            size.clone(),
                            max_size,
                        );
                        state.stack.push(keccak_word_with_len(&mut self.cx, bytes, size))?;
                    }
                }
            }
            opcode::ADDRESS | opcode::CALLER | opcode::ORIGIN | opcode::CALLVALUE => {
                let value = match op {
                    opcode::ADDRESS => state.address_word.clone(),
                    opcode::CALLER => state.caller_word.clone(),
                    opcode::ORIGIN => state.origin_word.clone(),
                    _ => state.callvalue.clone(),
                };
                state.stack.push(value)?;
            }
            // Forge's `failed()` call reads block hashes from an empty backend.
            opcode::BLOCKHASH if state.world.in_legacy_failed_call() => {
                return Err(SymbolicError::Unsupported(LEGACY_FAILED_UNMODELED));
            }
            opcode::BLOCKHASH => {
                let number = state.stack.pop()?;
                let hash = state.block.block_hash_word(&mut self.cx, executor, number)?;
                state.stack.push(hash)?;
            }
            opcode::BALANCE => {
                let target = state.stack.pop()?;
                let target = self.fixed_address_word(state, target)?;
                let balance = state.balance_word(&mut self.cx, executor, target)?;
                state.stack.push(balance)?;
            }
            opcode::SELFBALANCE => {
                let balance = state.balance(&mut self.cx, executor, state.address)?;
                state.stack.push(balance)?;
            }
            opcode::EXTCODESIZE => {
                let target = state.stack.pop()?;
                let target = self.fixed_address_word(state, target)?;
                let size = state.extcode_size_word(&mut self.cx, executor, target)?;
                state.stack.push(size)?;
            }
            opcode::EXTCODEHASH => {
                let target = state.stack.pop()?;
                let target = self.fixed_address_word(state, target)?;
                let hash = state.extcode_hash_word(&mut self.cx, executor, target)?;
                state.stack.push(hash)?;
            }
            opcode::EXTCODECOPY => {
                let dest = state.stack.peek(1)?.clone();
                let size = state.stack.peek(3)?.clone();
                if let Some(outcome) =
                    self.guard_memory_range(executor, state, worklist, &dest, &size)?
                {
                    return Ok(outcome);
                }
                let target = state.stack.pop()?;
                let target = self.fixed_address_word(state, target)?;
                let dest = state.stack.pop()?;
                let offset = state.stack.pop()?;
                let size = state.stack.pop()?;
                match state.constrained_usize_checked(&mut self.cx, &size) {
                    Some(Ok(size)) => {
                        let bytes = state.extcode_bytes_word(
                            &mut self.cx,
                            executor,
                            target,
                            offset,
                            size,
                        )?;
                        state.memory.store_bytes_offset(&mut self.cx, dest, bytes);
                    }
                    Some(Err(_)) => {
                        return Ok(StepOutcome::Revert);
                    }
                    None => {
                        let max_limit = self.config.max_calldata_bytes as usize;
                        let max_size = self.solver_upper_bound_usize(
                            state,
                            &size,
                            max_limit,
                            "symbolic EXTCODECOPY size",
                        )?;
                        if max_size != 0 {
                            let bytes = state.extcode_bytes_word(
                                &mut self.cx,
                                executor,
                                target,
                                offset,
                                max_size,
                            )?;
                            state.memory.copy_bytes_size_offset(&mut self.cx, dest, size, bytes)?;
                        }
                    }
                }
            }
            opcode::CALLDATALOAD => {
                let offset = state.stack.pop()?;
                let value = state.calldata.load_word(&mut self.cx, offset);
                state.stack.push(value)?;
            }
            opcode::CALLDATASIZE => {
                let size = state.calldata.size_word();
                state.stack.push(size)?;
            }
            opcode::CALLDATACOPY => {
                let dest = state.stack.peek(0)?.clone();
                let size = state.stack.peek(2)?.clone();
                if let Some(outcome) =
                    self.guard_memory_range(executor, state, worklist, &dest, &size)?
                {
                    return Ok(outcome);
                }
                let dest = state.stack.pop()?;
                let offset = state.stack.pop()?;
                let size = state.stack.pop()?;
                let max_limit = self.config.max_calldata_bytes as usize;
                match state.constrained_usize_checked(&mut self.cx, &size) {
                    Some(Ok(size)) => {
                        if size != 0 {
                            if size > max_limit
                                && Self::calldata_offset_past_end_fast(&mut self.cx, state, &offset)
                            {
                                let size = SymExpr::constant(&mut self.cx, U256::from(size));
                                Self::zero_memory_range(&mut self.cx, state, dest, size);
                            } else {
                                let CallFrame { memory, calldata, .. } = &mut state.frame;
                                memory.copy_calldata_to_offset(
                                    &mut self.cx,
                                    dest,
                                    offset,
                                    size,
                                    calldata,
                                );
                            }
                        }
                    }
                    Some(Err(_)) => {
                        return Ok(StepOutcome::Revert);
                    }
                    None => {
                        if Self::calldata_offset_past_end_fast(&mut self.cx, state, &offset) {
                            Self::zero_memory_range(&mut self.cx, state, dest, size);
                        } else {
                            match self.solver_upper_bound_usize(
                                state,
                                &size,
                                max_limit,
                                "symbolic CALLDATACOPY size",
                            ) {
                                Ok(max_size) => {
                                    if max_size != 0 {
                                        let CallFrame { memory, calldata, .. } = &mut state.frame;
                                        memory.copy_calldata_symbolic_size(
                                            &mut self.cx,
                                            dest,
                                            offset,
                                            size,
                                            max_size,
                                            calldata,
                                        )?;
                                    }
                                }
                                Err(SymbolicError::Unsupported(reason)) => {
                                    let end = state.calldata.size_word();
                                    if self.proves_offset_past_end(state, &offset, end)? {
                                        Self::zero_memory_range(&mut self.cx, state, dest, size);
                                    } else {
                                        return Err(SymbolicError::Unsupported(reason));
                                    }
                                }
                                Err(err) => return Err(err),
                            }
                        }
                    }
                }
            }
            opcode::CODESIZE => {
                let value = SymExpr::constant(&mut self.cx, U256::from(code.len()));
                state.stack.push(value)?;
            }
            opcode::CODECOPY => {
                let dest = state.stack.peek(0)?.clone();
                let size = state.stack.peek(2)?.clone();
                if let Some(outcome) =
                    self.guard_memory_range(executor, state, worklist, &dest, &size)?
                {
                    return Ok(outcome);
                }
                let dest = state.stack.pop()?;
                let offset = state.stack.pop()?;
                let size = state.stack.pop()?;
                let max_limit = self.config.max_calldata_bytes as usize;
                let code_len = code.len();
                match state.constrained_usize_checked(&mut self.cx, &size) {
                    Some(Ok(size)) => {
                        if size > max_limit
                            && Self::code_offset_past_end_fast(
                                &mut self.cx,
                                state,
                                &offset,
                                code_len,
                            )
                        {
                            let size = SymExpr::constant(&mut self.cx, U256::from(size));
                            Self::zero_memory_range(&mut self.cx, state, dest, size);
                        } else {
                            let bytes = code.read_bytes_offset(&mut self.cx, offset, size);
                            state.memory.store_bytes_offset(&mut self.cx, dest, bytes);
                        }
                    }
                    Some(Err(_)) => {
                        return Ok(StepOutcome::Revert);
                    }
                    None => {
                        if Self::code_offset_past_end_fast(&mut self.cx, state, &offset, code_len) {
                            Self::zero_memory_range(&mut self.cx, state, dest, size);
                        } else {
                            match self.solver_upper_bound_usize(
                                state,
                                &size,
                                max_limit,
                                "symbolic CODECOPY size",
                            ) {
                                Ok(max_size) => {
                                    if max_size != 0 {
                                        let bytes =
                                            code.read_bytes_offset(&mut self.cx, offset, max_size);
                                        state.memory.copy_bytes_size_offset(
                                            &mut self.cx,
                                            dest,
                                            size,
                                            bytes,
                                        )?;
                                    }
                                }
                                Err(SymbolicError::Unsupported(reason)) => {
                                    let end = SymExpr::constant(&mut self.cx, U256::from(code_len));
                                    if self.proves_offset_past_end(state, &offset, end)? {
                                        Self::zero_memory_range(&mut self.cx, state, dest, size);
                                    } else {
                                        return Err(SymbolicError::Unsupported(reason));
                                    }
                                }
                                Err(err) => return Err(err),
                            }
                        }
                    }
                }
            }
            opcode::RETURNDATASIZE => {
                let size = state.return_data.len_word.clone();
                state.stack.push(size)?;
            }
            opcode::RETURNDATACOPY => {
                let dest = state.stack.peek(0)?.clone();
                let offset = state.stack.peek(1)?.clone();
                let size = state.stack.peek(2)?.clone();
                if let Some(outcome) =
                    self.guard_memory_range(executor, state, worklist, &dest, &size)?
                {
                    return Ok(outcome);
                }
                if let Some(outcome) =
                    self.guard_returndata_copy_range(state, worklist, &offset, &size)?
                {
                    return Ok(outcome);
                }
                let dest = state.stack.pop()?;
                let offset = state.stack.pop()?;
                let size = state.stack.pop()?;
                match state.constrained_usize_checked(&mut self.cx, &size) {
                    Some(Ok(size)) => {
                        let CallFrame { memory, return_data, .. } = &mut state.frame;
                        memory.copy_return_data_to_offset(
                            &mut self.cx,
                            dest,
                            offset,
                            size,
                            return_data,
                        )?;
                    }
                    Some(Err(_)) => {
                        return Ok(StepOutcome::Revert);
                    }
                    None => {
                        let available = state
                            .constrained_usize(&mut self.cx, &offset)
                            .map(|offset| state.return_data.len().saturating_sub(offset))
                            .unwrap_or(state.return_data.len());
                        let max_limit = available.min(self.config.max_calldata_bytes as usize);
                        let max_size = self.solver_upper_bound_usize(
                            state,
                            &size,
                            max_limit,
                            "symbolic RETURNDATACOPY size",
                        )?;
                        let CallFrame { memory, return_data, .. } = &mut state.frame;
                        memory.copy_return_data_symbolic_size(
                            &mut self.cx,
                            dest,
                            offset,
                            size,
                            max_size,
                            return_data,
                        )?;
                    }
                }
            }
            opcode::POP => {
                state.stack.pop()?;
            }
            opcode::MLOAD => {
                let offset = state.stack.peek(0)?.clone();
                if let Some(outcome) =
                    self.guard_fixed_memory_access(executor, state, worklist, &offset, 32)?
                {
                    return Ok(outcome);
                }
                let offset = state.stack.pop()?;
                let value = state.memory.load_word_offset(&mut self.cx, offset)?;
                state.stack.push(value)?;
            }
            opcode::MSTORE => {
                let offset = state.stack.peek(0)?.clone();
                if let Some(outcome) =
                    self.guard_fixed_memory_access(executor, state, worklist, &offset, 32)?
                {
                    return Ok(outcome);
                }
                let offset = state.stack.pop()?;
                let value = state.stack.pop()?;
                let minimum_offset = state.lower_bound_usize(&offset);
                state.memory.store_word_offset(&mut self.cx, offset, value, minimum_offset);
            }
            opcode::MSTORE8 => {
                let offset = state.stack.peek(0)?.clone();
                if let Some(outcome) =
                    self.guard_fixed_memory_access(executor, state, worklist, &offset, 1)?
                {
                    return Ok(outcome);
                }
                let offset = state.stack.pop()?;
                let value = state.stack.pop()?;
                let minimum_offset = state.lower_bound_usize(&offset);
                state.memory.store_byte_offset(&mut self.cx, offset, value, minimum_offset);
            }
            opcode::SLOAD => {
                let key = state.stack.pop()?;
                state.record_sload(state.storage_address, key.clone());
                self.resolve_folded_slot(&state.world, Some(state.storage_address), &key);
                let concrete_key = state.constrained_word(&mut self.cx, &key);
                let value = state.world.sload(
                    &mut self.cx,
                    executor,
                    state.storage_address,
                    key.clone(),
                    concrete_key,
                )?;
                state.link_slot_symbols();
                state.stack.push(value.clone())?;
                if !state.storage_hook_active
                    && let Some(hook) =
                        state.storage_load_hooks.get(&state.storage_address).copied()
                {
                    let account =
                        SymExpr::constant(&mut self.cx, address_word(state.storage_address));
                    let calldata =
                        self.storage_hook_calldata(hook.callback_selector, [account, key, value]);
                    return self.invoke_storage_hook(
                        executor, state, worklist, used_paths, hook, calldata,
                    );
                }
            }
            opcode::SSTORE => {
                if state.is_static {
                    // Forge records the access in `step`, before the static-call check halts.
                    if let Ok(key) = state.stack.peek(0).cloned() {
                        state.record_sstore(state.storage_address, key);
                    }
                    state.return_data = SymReturnData::empty(&mut self.cx);
                    return Ok(StepOutcome::ExceptionalHalt);
                }
                let key = state.stack.peek(0)?.clone();
                state.stack.peek(1)?;
                self.resolve_folded_slot(&state.world, Some(state.storage_address), &key);
                let hook = (!state.storage_hook_active)
                    .then(|| state.storage_store_hooks.get(&state.storage_address).copied())
                    .flatten();
                let mapping = if state.storage_hook_active {
                    MappingStorageProvenance::None
                } else {
                    self.mapping_storage_provenance(state, &key)?
                };
                let mapping = match mapping {
                    MappingStorageProvenance::None => None,
                    MappingStorageProvenance::Exact(provenance) => state
                        .mapping_storage_store_hooks
                        .get(&(state.storage_address, provenance.root_slot))
                        .copied()
                        .map(|hook| (hook, provenance)),
                    MappingStorageProvenance::Fork { equality, inequality } => {
                        let store_pc = state.pc - 1;
                        let mut equality_state = state.clone();
                        equality_state.pc = store_pc;
                        equality_state.depth = equality_state.depth.saturating_sub(1);
                        equality_state.constraints = equality;
                        let mut inequality_state = state.clone();
                        inequality_state.pc = store_pc;
                        inequality_state.depth = inequality_state.depth.saturating_sub(1);
                        inequality_state.constraints = inequality;
                        worklist.push_back(equality_state);
                        worklist.push_back(inequality_state);
                        return Ok(StepOutcome::Forked);
                    }
                };
                state.stack.pop()?;
                let value = state.stack.pop()?;
                state.record_sstore(state.storage_address, key.clone());
                let old_value = if hook.is_some() || mapping.is_some() {
                    let concrete_key = state.constrained_word(&mut self.cx, &key);
                    let fresh = state.fresh_word(&mut self.cx, "untracked_storage");
                    let value = state.world.sload_untracked(
                        &mut self.cx,
                        executor,
                        state.storage_address,
                        key.clone(),
                        concrete_key,
                        fresh,
                    )?;
                    state.link_slot_symbols();
                    Some(value)
                } else {
                    None
                };
                state.world.sstore(state.storage_address, key.clone(), value.clone());
                if let Some(hook) = hook {
                    let account =
                        SymExpr::constant(&mut self.cx, address_word(state.storage_address));
                    let calldata = self.storage_hook_calldata(
                        hook.callback_selector,
                        [
                            account,
                            key,
                            old_value.expect("old value loaded for storage hook"),
                            value,
                        ],
                    );
                    return self.invoke_storage_hook(
                        executor, state, worklist, used_paths, hook, calldata,
                    );
                } else if let Some((hook, provenance)) = mapping {
                    let account =
                        SymExpr::constant(&mut self.cx, address_word(state.storage_address));
                    let root = SymExpr::constant(&mut self.cx, provenance.root_slot);
                    let calldata = self.mapping_storage_hook_calldata(
                        hook.callback_selector,
                        [
                            account,
                            key,
                            root,
                            old_value.expect("old value loaded for mapping storage hook"),
                            value,
                        ],
                        provenance.keys,
                    );
                    return self.invoke_storage_hook(
                        executor, state, worklist, used_paths, hook, calldata,
                    );
                }
            }
            opcode::TLOAD => {
                let key = state.stack.pop()?;
                let value = state.world.tload(&mut self.cx, state.storage_address, key);
                state.stack.push(value)?;
            }
            opcode::TSTORE => {
                if state.is_static {
                    state.return_data = SymReturnData::empty(&mut self.cx);
                    return Ok(StepOutcome::ExceptionalHalt);
                }
                let key = state.stack.pop()?;
                let value = state.stack.pop()?;
                state.world.tstore(state.storage_address, key, value);
            }
            opcode::JUMP => {
                let dest = state.stack.pop()?;
                if state.constrained_word(&mut self.cx, &dest).is_none()
                    && let Some(outcome) =
                        self.try_fork_symbolic_jump(executor, state, worklist, code, &dest)?
                {
                    return Ok(outcome);
                }
                let Some(dest) =
                    self.resolve_jump_destination(state, code, dest, "symbolic JUMP destination")?
                else {
                    state.return_data = SymReturnData::empty(&mut self.cx);
                    return Ok(StepOutcome::ExceptionalHalt);
                };
                if !self.take_loop_jump(state, code, state.pc, dest) {
                    return Ok(StepOutcome::AssumeRejected);
                }
                state.pc = dest;
            }
            opcode::JUMPI => {
                let dest = state.stack.pop()?;
                let cond = state.stack.pop()?;
                let mut cached_true_cond = None;
                let decided = cond.as_const().map(|value| !value.is_zero()).or_else(|| {
                    if state.has_deferred_feasibility_check() {
                        return None;
                    }
                    let true_cond = cond.clone().nonzero_bool(&mut self.cx);
                    let value = state.constrained_bool(&mut self.cx, &true_cond).or_else(|| {
                        state.constrained_word(&mut self.cx, &cond).map(|word| !word.is_zero())
                    });
                    cached_true_cond = Some(true_cond);
                    value
                });
                match decided {
                    Some(true) => {
                        if let Some(true_cond) = cached_true_cond
                            && !state.constraints.contains(&true_cond)
                        {
                            state.constraints.push(true_cond);
                        }
                        let Some(dest) = self.resolve_jump_destination(
                            state,
                            code,
                            dest,
                            "symbolic JUMPI destination",
                        )?
                        else {
                            state.return_data = SymReturnData::empty(&mut self.cx);
                            return Ok(StepOutcome::ExceptionalHalt);
                        };
                        if !self.take_loop_jump(state, code, state.pc, dest) {
                            return Ok(StepOutcome::AssumeRejected);
                        }
                        state.pc = dest;
                    }
                    Some(false) => {
                        if let Some(true_cond) = cached_true_cond {
                            let false_cond = true_cond.not(&mut self.cx);
                            if !state.constraints.contains(&false_cond) {
                                state.constraints.push(false_cond);
                            }
                        }
                    }
                    None => {
                        let true_cond = cached_true_cond
                            .unwrap_or_else(|| cond.clone().nonzero_bool(&mut self.cx));
                        let dest = match self.resolve_jump_destination(
                            state,
                            code,
                            dest,
                            "symbolic JUMPI destination",
                        ) {
                            Ok(Some(dest)) => dest,
                            Ok(None) => {
                                return self.branch_invalid_jumpi(state, worklist, true_cond);
                            }
                            Err(err) => {
                                let (_, taken_sat) =
                                    self.constraints_with_condition(state, true_cond.clone())?;
                                if taken_sat {
                                    return Err(err);
                                }
                                let (_, not_taken_seed_models) =
                                    state.split_corpus_seed_models(&true_cond);
                                state.constraints.push(true_cond.not(&mut self.cx));
                                state.set_corpus_seed_models(not_taken_seed_models);
                                return Ok(StepOutcome::Continue);
                            }
                        };
                        if self.try_merge_loop_exit(
                            executor, code, state, worklist, used_paths, &true_cond, dest,
                        ) {
                            return Ok(StepOutcome::Continue);
                        }
                        let op_pc = state.pc.saturating_sub(1);
                        let _branch_span = trace_span!("jumpi_branch", pc = op_pc, dest).entered();
                        // A forward branch whose arms only compute stack words continues as one
                        // path. A pending branch target may constrain the comparisons they run.
                        // A condition the constraints already fix forks, so the arm that cannot
                        // run is dropped instead of counted against the depth limit.
                        if dest > op_pc
                            && state.satisfies_branch_target()
                            && state.constrained_word(&mut self.cx, &cond).is_none()
                            && state.constrained_bool(&mut self.cx, &true_cond).is_none()
                            && self.try_merge_jumpi_diamond(
                                executor, code, state, used_paths, &true_cond, dest,
                            )
                        {
                            return Ok(StepOutcome::Continue);
                        }
                        let false_cond = true_cond.clone().not(&mut self.cx);
                        let fallthrough = state.pc;
                        let (true_seed_models, false_seed_models) =
                            state.split_corpus_seed_models(&true_cond);
                        let mut true_state = state.clone();
                        true_state.constraints.push(true_cond);
                        true_state.set_corpus_seed_models(true_seed_models);
                        true_state.pc = dest;
                        let mut false_state = state.clone();
                        false_state.constraints.push(false_cond);
                        false_state.set_corpus_seed_models(false_seed_models);
                        false_state.pc = fallthrough;

                        let true_pending =
                            self.take_loop_jump(&mut true_state, code, fallthrough, dest);
                        if true_pending {
                            true_state.defer_feasibility_check();
                        }
                        false_state.defer_feasibility_check();
                        trace!(true_pending, false_pending = true, "JUMPI symbolic branch");
                        if true_pending {
                            let true_seed_count = true_state.corpus_seed_model_count();
                            let false_seed_count = false_state.corpus_seed_model_count();
                            match (
                                false_seed_count.cmp(&true_seed_count),
                                self.config.exploration_order,
                            ) {
                                (std::cmp::Ordering::Greater, SymbolicExplorationOrder::Bfs)
                                | (std::cmp::Ordering::Less, SymbolicExplorationOrder::Dfs) => {
                                    worklist.push_back(false_state);
                                    worklist.push_back(true_state);
                                }
                                (std::cmp::Ordering::Greater, SymbolicExplorationOrder::Dfs)
                                | (std::cmp::Ordering::Less, SymbolicExplorationOrder::Bfs)
                                | (std::cmp::Ordering::Equal, _) => {
                                    worklist.push_back(true_state);
                                    worklist.push_back(false_state);
                                }
                            }
                        } else {
                            worklist.push_back(false_state);
                        }
                        return Ok(StepOutcome::Forked);
                    }
                }
            }
            opcode::PC => {
                let pc = state.pc - 1;
                let pc = SymExpr::constant(&mut self.cx, U256::from(pc));
                state.stack.push(pc)?;
            }
            opcode::MSIZE => {
                let size = state.memory.size_word(&mut self.cx);
                state.stack.push(size)?;
            }
            opcode::GAS => {
                // An equivalence check gives each program its own unconstrained gas readings.
                let gas = if let Some(mode) = &mut self.equivalence {
                    mode.reads_gas = true;
                    state.fresh_word(&mut self.cx, "gas")
                } else {
                    state.fresh_gasleft(&mut self.cx)
                };
                state.stack.push(gas)?;
            }
            opcode::JUMPDEST => {}
            opcode::MCOPY => {
                let dest = state.stack.peek(0)?.clone();
                let src = state.stack.peek(1)?.clone();
                let size = state.stack.peek(2)?.clone();
                if let Some(outcome) =
                    self.guard_memory_range(executor, state, worklist, &dest, &size)?
                {
                    return Ok(outcome);
                }
                if let Some(outcome) =
                    self.guard_memory_range(executor, state, worklist, &src, &size)?
                {
                    return Ok(outcome);
                }
                let dest = state.stack.pop()?;
                let src = state.stack.pop()?;
                let size = state.stack.pop()?;
                match state.constrained_usize_checked(&mut self.cx, &size) {
                    Some(Ok(size)) => {
                        state.memory.copy_memory_to_offset(&mut self.cx, dest, src, size)?;
                    }
                    Some(Err(_)) => {
                        return Ok(StepOutcome::Revert);
                    }
                    None => {
                        let max_limit = self.config.max_calldata_bytes as usize;
                        let max_size = self.solver_upper_bound_usize(
                            state,
                            &size,
                            max_limit,
                            "symbolic MCOPY size",
                        )?;
                        if max_size != 0 {
                            state.memory.copy_memory_symbolic_size(
                                &mut self.cx,
                                dest,
                                src,
                                size,
                                max_size,
                            )?;
                        }
                    }
                }
            }
            opcode::RETURN | opcode::REVERT => {
                let offset = state.stack.peek(0)?.clone();
                let size = state.stack.peek(1)?.clone();
                if let Some(outcome) =
                    self.guard_memory_range(executor, state, worklist, &offset, &size)?
                {
                    return Ok(outcome);
                }
                return self.return_or_revert(executor, state, op == opcode::REVERT);
            }
            opcode::INVALID => return Ok(StepOutcome::ExceptionalHalt),
            opcode::CALL => {
                return self.call(executor, state, worklist, used_paths, CallKind::Call);
            }
            opcode::CALLCODE => {
                return self.call(executor, state, worklist, used_paths, CallKind::CallCode);
            }
            opcode::DELEGATECALL => {
                return self.call(executor, state, worklist, used_paths, CallKind::DelegateCall);
            }
            opcode::STATICCALL => {
                return self.call(executor, state, worklist, used_paths, CallKind::StaticCall);
            }
            opcode::CREATE => {
                return self.create(executor, state, worklist, used_paths, CreateKind::Create);
            }
            opcode::CREATE2 => {
                return self.create(executor, state, worklist, used_paths, CreateKind::Create2);
            }
            opcode::SELFDESTRUCT => {
                if state.is_static {
                    state.return_data = SymReturnData::empty(&mut self.cx);
                    return Ok(StepOutcome::ExceptionalHalt);
                }
                let spec_id = executor.spec_id;
                // A fresh symbolic beneficiary slot never aliases an existing account, so the
                // credit would ignore the balance the beneficiary already holds.
                let beneficiary = state.stack.pop()?;
                let beneficiary = word_to_address(state.expect_constrained_word(
                    &mut self.cx,
                    beneficiary,
                    "symbolic SELFDESTRUCT beneficiary",
                )?);
                if spec_id < SpecId::CANCUN
                    || state.world.was_created_in_current_transaction(state.address)
                {
                    state.world.selfdestruct_legacy(
                        &mut self.cx,
                        executor,
                        state.address,
                        beneficiary,
                    )?;
                } else {
                    state.world.selfdestruct_cancun_existing(
                        &mut self.cx,
                        executor,
                        state.address,
                        beneficiary,
                    )?;
                }
                state.return_data = SymReturnData::empty(&mut self.cx);
                return Ok(StepOutcome::Halt);
            }
            // Forge's `failed()` call looks environment overrides up without the fork.
            opcode::CHAINID | opcode::BASEFEE | opcode::GASPRICE | opcode::BLOBHASH
                if executor.env_overrides_on_fork && state.world.in_legacy_failed_call() =>
            {
                return Err(SymbolicError::Unsupported(LEGACY_FAILED_UNMODELED));
            }
            opcode::CHAINID => {
                let value = state.block.chain_id.clone();
                state.stack.push(value)?;
            }
            opcode::BASEFEE => {
                let value = state.block.basefee.clone();
                state.stack.push(value)?;
            }
            opcode::GASPRICE => {
                let gas_price = state.gas_price.clone();
                state.stack.push(gas_price)?;
            }
            opcode::BLOBHASH => {
                let index = state.stack.pop()?;
                let index = state.expect_constrained_word(
                    &mut self.cx,
                    index,
                    "symbolic BLOBHASH index",
                )?;
                // An index past the blob list, including one beyond `usize`, reads zero.
                let hash = usize::try_from(index)
                    .ok()
                    .and_then(|index| state.block.blob_hashes.get(index))
                    .copied()
                    .unwrap_or_default();
                let hash = SymExpr::constant(&mut self.cx, U256::from_be_slice(hash.as_slice()));
                state.stack.push(hash)?;
            }
            opcode::COINBASE => {
                let coinbase = match state.block.coinbase_word.clone() {
                    Some(coinbase) => coinbase,
                    None => SymExpr::constant(&mut self.cx, address_word(state.block.coinbase)),
                };
                state.stack.push(coinbase)?;
            }
            opcode::TIMESTAMP => {
                let value = state.block.timestamp.clone();
                state.stack.push(value)?;
            }
            opcode::NUMBER => {
                let value = state.block.number.clone();
                state.stack.push(value)?;
            }
            opcode::DIFFICULTY => {
                let value = state.block.difficulty.clone();
                state.stack.push(value)?;
            }
            opcode::GASLIMIT => {
                let value = state.block.gaslimit.clone();
                state.stack.push(value)?;
            }
            opcode::BLOBBASEFEE => {
                let value = state.block.blob_basefee.clone();
                state.stack.push(value)?;
            }
            opcode::SLOTNUM => {
                let value = state.block.slot_num.clone();
                state.stack.push(value)?;
            }
            opcode::LOG0 | opcode::LOG1 | opcode::LOG2 | opcode::LOG3 | opcode::LOG4 => {
                if state.is_static {
                    state.return_data = SymReturnData::empty(&mut self.cx);
                    return Ok(StepOutcome::ExceptionalHalt);
                }
                let topics = (op - opcode::LOG0) as usize;
                let offset = state.stack.peek(0)?.clone();
                let size = state.stack.peek(1)?.clone();
                if let Some(outcome) =
                    self.guard_memory_range(executor, state, worklist, &offset, &size)?
                {
                    return Ok(outcome);
                }
                let offset = state.stack.pop()?;
                self.ensure_gas_modeled(&offset)?;
                let size = state.stack.pop()?;
                self.ensure_gas_modeled(&size)?;
                let (data_len, data) = match state.constrained_usize_checked(&mut self.cx, &size) {
                    Some(Ok(size)) => (
                        SymExpr::constant(&mut self.cx, U256::from(size)),
                        state.memory.read_bytes_offset(&mut self.cx, offset, size),
                    ),
                    Some(Err(_)) => {
                        return Ok(StepOutcome::Revert);
                    }
                    None => {
                        let max_limit = self.config.max_calldata_bytes as usize;
                        let max_size = self.solver_upper_bound_usize(
                            state,
                            &size,
                            max_limit,
                            "symbolic LOG size",
                        )?;
                        let data = state.memory.read_bytes_symbolic_size(
                            &mut self.cx,
                            offset,
                            size.clone(),
                            max_size,
                        );
                        (size, data)
                    }
                };
                let mut log_topics = Vec::with_capacity(topics);
                for _ in 0..topics {
                    let topic = state.stack.pop()?;
                    self.ensure_gas_modeled(&topic)?;
                    log_topics.push(topic);
                }
                return self.handle_log(
                    executor,
                    state,
                    worklist,
                    SymbolicLog::new(log_topics, data_len, data, state.address),
                );
            }
            _ => return Err(SymbolicError::UnsupportedOpcode(op)),
        };

        Ok(StepOutcome::Continue)
    }

    fn resolve_jump_destination(
        &mut self,
        state: &PathState,
        code: &SymCode,
        dest: SymExpr,
        unsupported: &'static str,
    ) -> Result<Option<usize>, SymbolicError> {
        let dest = state.expect_constrained_word(&mut self.cx, dest, unsupported)?;
        let Ok(dest) = usize::try_from(dest) else { return Ok(None) };
        Ok(code.is_valid_jumpdest(dest)?.then_some(dest))
    }

    /// Forks a symbolic `JUMP` whose destination ranges over a small finite set of concrete
    /// targets, such as a compiler-generated dispatch jump table `base + (selector % N) * stride`
    /// or `base + (selector & mask) * stride`. Entries that trampoline immediately to the same
    /// target (`JUMPDEST; PUSH target; JUMP`) are grouped into one branch.
    fn try_fork_symbolic_jump(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        code: &SymCode,
        dest: &SymExpr,
    ) -> Result<Option<StepOutcome>, SymbolicError> {
        const MAX_JUMP_TABLE_ENTRIES: usize = 256;
        let Some((selector, entries)) = dest.bounded_jump_table(MAX_JUMP_TABLE_ENTRIES) else {
            return Ok(None);
        };
        self.ensure_gas_modeled(dest)?;
        let all_values: Vec<U256> = entries.iter().map(|(val, _)| *val).collect();
        let mut grouped: Vec<(Option<usize>, Vec<U256>)> = Vec::new();
        for (val, target_word) in entries {
            let target = match usize::try_from(target_word) {
                Ok(pc) if code.is_valid_jumpdest(pc)? => {
                    Some(code.trampoline_target(&mut self.cx, executor.spec_id, pc).unwrap_or(pc))
                }
                _ => None,
            };
            if let Some((_, group)) = grouped.iter_mut().find(|(t, _)| *t == target) {
                group.push(val);
            } else {
                grouped.push((target, vec![val]));
            }
        }

        let op_pc = state.pc;
        let mut valid_branches: Vec<PathState> = Vec::new();
        let mut invalid_feasible = None;
        for (target, group) in grouped {
            let cond = if group.len() * 2 > all_values.len() {
                let excluded = all_values
                    .iter()
                    .filter(|v| !group.contains(v))
                    .map(|&v| {
                        let c = SymExpr::constant(&mut self.cx, v);
                        SymBoolExpr::eq(&mut self.cx, selector.clone(), c).not(&mut self.cx)
                    })
                    .collect();
                SymBoolExpr::and(&mut self.cx, excluded)
            } else {
                let included = group
                    .iter()
                    .map(|&v| {
                        let c = SymExpr::constant(&mut self.cx, v);
                        SymBoolExpr::eq(&mut self.cx, selector.clone(), c)
                    })
                    .collect();
                SymBoolExpr::or(&mut self.cx, included)
            };
            let (constraints, sat) = self.constraints_with_condition(state, cond.clone())?;
            if !sat {
                continue;
            }
            let (seed_models, _) = state.split_corpus_seed_models(&cond);
            match target {
                Some(target_pc) => {
                    let mut branch = state.clone();
                    branch.constraints = constraints;
                    branch.set_corpus_seed_models(seed_models);
                    if self.take_loop_jump(&mut branch, code, op_pc, target_pc) {
                        branch.pc = target_pc;
                        valid_branches.push(branch);
                    }
                }
                None => {
                    invalid_feasible = Some((constraints, seed_models));
                }
            }
        }

        if let Some((invalid_constraints, invalid_seed_models)) = invalid_feasible {
            worklist.extend(valid_branches);
            state.constraints = invalid_constraints;
            state.set_corpus_seed_models(invalid_seed_models);
            state.return_data = SymReturnData::empty(&mut self.cx);
            return Ok(Some(StepOutcome::ExceptionalHalt));
        }

        let mut iter = valid_branches.into_iter();
        let Some(first) = iter.next() else {
            return Ok(Some(StepOutcome::AssumeRejected));
        };
        *state = first;
        worklist.extend(iter);
        Ok(Some(StepOutcome::Continue))
    }

    fn branch_invalid_jumpi(
        &mut self,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        taken: SymBoolExpr,
    ) -> Result<StepOutcome, SymbolicError> {
        let (taken_constraints, taken_sat) =
            self.constraints_with_condition(state, taken.clone())?;
        let not_taken = taken.clone().not(&mut self.cx);
        let (taken_seed_models, not_taken_seed_models) = state.split_corpus_seed_models(&taken);
        if !taken_sat {
            state.constraints.push(not_taken);
            state.set_corpus_seed_models(not_taken_seed_models);
            return Ok(StepOutcome::Continue);
        }

        let (not_taken_constraints, not_taken_sat) =
            self.constraints_with_condition(state, not_taken)?;
        if not_taken_sat {
            let mut fallthrough = state.clone();
            fallthrough.constraints = not_taken_constraints;
            fallthrough.set_corpus_seed_models(not_taken_seed_models);
            worklist.push_back(fallthrough);
        }
        state.constraints = taken_constraints;
        state.set_corpus_seed_models(taken_seed_models);
        state.return_data = SymReturnData::empty(&mut self.cx);
        Ok(StepOutcome::ExceptionalHalt)
    }

    fn guard_returndata_copy_range(
        &mut self,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        offset: &SymExpr,
        size: &SymExpr,
    ) -> Result<Option<StepOutcome>, SymbolicError> {
        self.ensure_gas_modeled(offset)?;
        self.ensure_gas_modeled(size)?;
        let return_data_len = state.return_data.len_word.clone();
        let offset_in_bounds = SymBoolExpr::cmp_word_expr(
            &mut self.cx,
            SymCmpOp::Ule,
            offset,
            return_data_len.clone(),
        );
        let remaining =
            SymExpr::binop(&mut self.cx, SymBinOp::Sub, return_data_len, offset.clone());
        let size_in_bounds =
            SymBoolExpr::cmp_word_expr(&mut self.cx, SymCmpOp::Ule, size, remaining);
        let valid_access = SymBoolExpr::and(&mut self.cx, vec![offset_in_bounds, size_in_bounds]);
        self.apply_memory_access_guard(state, worklist, valid_access)
    }

    pub(super) fn return_or_revert(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        is_revert: bool,
    ) -> Result<StepOutcome, SymbolicError> {
        let offset = state.stack.pop()?;
        let size = state.stack.pop()?;
        match state.constrained_usize_checked(&mut self.cx, &size) {
            Some(Ok(size)) => {
                state.return_data = state.memory.return_data(&mut self.cx, offset, size)?;
            }
            Some(Err(_)) => return Ok(StepOutcome::Revert),
            None => {
                let max_limit = self.config.max_calldata_bytes as usize;
                let reason =
                    if is_revert { "symbolic REVERT size" } else { "symbolic RETURN size" };
                let max_size = self.solver_upper_bound_usize(state, &size, max_limit, reason)?;
                state.return_data =
                    state.memory.return_data_symbolic_size(&mut self.cx, offset, size, max_size)?;
            }
        }
        if is_revert { self.classify_revert(executor, state) } else { Ok(StepOutcome::Halt) }
    }

    pub(super) fn classify_revert(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
    ) -> Result<StepOutcome, SymbolicError> {
        // Forge consumes this assumption in call_end, not create_end. A constructor must leave
        // both its revert bytes and any pending assumption for the caller to handle.
        let assumed = !state.frame.is_constructor && state.assume_no_revert_next_call.is_some();
        if assumed
            && let Some(assumption) = state.assume_no_revert_next_call.take()
            && self.assume_no_revert_matches(
                state,
                &assumption,
                assumption.reverted_by.unwrap_or(state.address),
                &state.return_data,
            )?
        {
            state.return_data =
                SymReturnData::from_concrete_bytes(&mut self.cx, MAGIC_ASSUME.to_vec());
        }
        // Forge's call_end then skips `vm.expectRevert` for this revert. A nested frame leaves it
        // pending for later calls, which is not modeled.
        if assumed && state.call_depth != 0 && state.expected_revert.is_some() {
            return Err(SymbolicError::Unsupported(
                "symbolic vm.expectRevert pending after vm.assumeNoRevert",
            ));
        }
        if state.call_depth != 0 || self.equivalence.is_some() {
            return Ok(StepOutcome::Revert);
        }
        let data = state.return_data.read_concrete(&mut self.cx, "symbolic revert data");
        // Like Forge's `call_end` for the test call, a pending `vm.expectRevert` settles on the
        // test frame's revert, before the revert data is read as an assumption or a skip. A
        // failed assertion that only set the fail slot fails the test first; one that reverted
        // is the revert the expectation catches.
        if state.root_calldata.is_some()
            && !assumed
            && let Some(expected) = state.expected_revert.take()
        {
            if state.assertion_failed && !executor.assertions_revert {
                return Ok(StepOutcome::Failure);
            }
            // Outside internal `expectRevert` mode, Forge requires the revert to come from a
            // deeper call: "call didn't revert at a lower depth than cheatcode call depth".
            if !executor.internal_expect_revert
                && !expected.deeper_frame_ran()
                && !expected.matched_any()
            {
                return Ok(StepOutcome::Failure);
            }
            // A revert of the test frame itself has the test contract as its reverter.
            let reverter = expected.reverted_by(
                Some(state.address),
                state.first_failed_callee.or(Some(state.address)),
            );
            let return_data = state.return_data.clone();
            if !self.expected_revert_matches(state, &expected, reverter, &return_data)? {
                return Ok(StepOutcome::Failure);
            }
            // Like Forge's `call_end_hook`, which returns once the revert settles, the test call
            // ends here without checking a count left unmet or other pending expectations.
            state.expected_emits.clear();
            state.expected_calls.clear();
            state.expected_creates.clear();
            state.test_revert_expected = true;
            return Ok(StepOutcome::Halt);
        }
        // Like Forge's fuzz and invariant runners, a `vm.assume` or `vm.assumeNoRevert` rejection
        // that reaches the top frame discards the run. A `vm.skip` skips only a test, and a test
        // whose runs all skip is skipped; Forge's invariant campaign commits a handler's skip as a
        // revert. Invariant predicates still treat both as a revert. In the test frame, only the
        // exact revert data of a `vm.skip` skips, and other revert data that starts like it is an
        // ordinary revert.
        if !state.invariant_predicate
            && let Ok(data) = data.as_deref()
        {
            if data == MAGIC_ASSUME {
                return Ok(StepOutcome::AssumeRejected);
            }
            if state.root_calldata.is_some()
                && state.skip_payloads.iter().any(|payload| payload == data)
            {
                return Ok(StepOutcome::Skipped);
            }
        }
        // Like Forge, a test that reverts after a failed assertion fails, even when the assertion
        // was caught or only set the fail slot, or after `vm.revertToState` restored a failure.
        if state.root_calldata.is_some() && (state.assertion_failed || state.state_snapshot_failure)
        {
            return Ok(StepOutcome::Failure);
        }
        // In `check*`/`prove*` tests, a `CheatcodeError` that reaches the top frame, such as an
        // unmet `vm.expectRevert`, is a failure. Invariant handlers treat it as a revert.
        // Match its selector independently of the memory address and the rest of the payload.
        if state.root_calldata.is_some()
            && let Some(condition) =
                cheatcode_error_revert_condition(&mut self.cx, &state.return_data)
            && let Some(constraints) = self.constraints_for_condition(state, condition)?
        {
            state.constraints = constraints;
            return Ok(StepOutcome::Failure);
        }
        match data {
            Ok(data) => {
                if is_assertion_revert(&data) {
                    return Ok(StepOutcome::Failure);
                }
            }
            // Symbolic revert data fails on the paths where it decodes as an assertion failure.
            Err(_) => {
                if let Some(condition) =
                    assertion_revert_condition(&mut self.cx, &state.return_data)
                    && let Some(constraints) = self.constraints_for_condition(state, condition)?
                {
                    state.constraints = constraints;
                    return Ok(StepOutcome::Failure);
                }
            }
        }
        // A call that failed a pending `vm.expectEmit` reverted with a bare string, so an
        // uncaught failure is classified from the expectation, not from the revert data.
        if state.root_calldata.is_some() && state.expected_emit_failed() {
            return Ok(StepOutcome::Failure);
        }
        Ok(StepOutcome::Revert)
    }

    /// Registers the folded nested mapping preimages needed to compare `key` with the storage
    /// written in `world`, only with writes to `address` when given: that of a constant `key`
    /// itself, and that of a constant chain root two mapping levels shallower than a chain it is
    /// compared with, such as the folded `C = values[7][9]` of `values[7][9][id] = keccak(id . C)`
    /// against a write to `values[k1][k2][id]`.
    pub(super) fn resolve_folded_slot(
        &mut self,
        world: &SymbolicWorld,
        address: Option<Address>,
        key: &SymExpr,
    ) {
        if let Some(slot) = key.as_const()
            && !self.folded_slots.resolve_nested(&mut self.cx, slot, false, self.deadline)
        {
            self.defer_incomplete("folded mapping slot search incomplete");
            return;
        }
        if !self.folded_slots.has_three_level_mapping() {
            return;
        }
        let Some((root, depth)) = key.storage_mapping_root(&mut self.cx) else { return };
        // The search only finds roots folded from two mapping levels, as level-one roots are
        // registered up front, so only chains two levels apart can alias through one.
        let mut roots = Vec::new();
        for write in world.written_storage_keys(address) {
            if let Some((write_root, write_depth)) = write.storage_mapping_root(&mut self.cx)
                && write_root != root
                && write_depth.abs_diff(depth) == 2
            {
                let shallow = if write_depth < depth { write_root } else { root };
                if !roots.contains(&shallow) {
                    roots.push(shallow);
                }
            }
        }
        for root in roots {
            if !self.folded_slots.resolve_nested(&mut self.cx, root, true, self.deadline) {
                self.defer_incomplete("folded mapping slot search incomplete");
                return;
            }
        }
    }

    /// Checks syntactically and from path-constraint facts whether `offset >= calldatasize()`.
    fn calldata_offset_past_end_fast(cx: &mut SymCx, state: &PathState, offset: &SymExpr) -> bool {
        let max_len = state.calldata.max_len();
        if offset.as_const().is_some_and(|offset| offset >= U256::from(max_len))
            || state.lower_bound_usize(offset) >= max_len
        {
            return true;
        }
        let past_end =
            SymBoolExpr::cmp(cx, SymCmpOp::Uge, offset.clone(), state.calldata.size_word());
        state.constrained_bool(cx, &past_end) == Some(true)
    }

    /// Checks syntactically and from path-constraint facts whether `offset >= codesize()`.
    fn code_offset_past_end_fast(
        cx: &mut SymCx,
        state: &PathState,
        offset: &SymExpr,
        code_len: usize,
    ) -> bool {
        if offset.as_const().is_some_and(|offset| offset >= U256::from(code_len))
            || state.lower_bound_usize(offset) >= code_len
        {
            return true;
        }
        let code_size = SymExpr::constant(cx, U256::from(code_len));
        let past_end = SymBoolExpr::cmp(cx, SymCmpOp::Uge, offset.clone(), code_size);
        state.constrained_bool(cx, &past_end) == Some(true)
    }

    /// Proves with the solver that `offset >= end` holds across `state`.
    fn proves_offset_past_end(
        &mut self,
        state: &PathState,
        offset: &SymExpr,
        end: SymExpr,
    ) -> Result<bool, SymbolicError> {
        if !self.symbolic_gas() && offset.contains_gasleft() {
            return Ok(false);
        }
        let mut in_bounds = state.constraints.clone();
        in_bounds.push(SymBoolExpr::cmp(&mut self.cx, SymCmpOp::Ult, offset.clone(), end));
        Ok(!self.is_sat_with_state(state, &in_bounds)?)
    }

    /// Zero-fills `[dest, dest + size)` in `state.memory` using `state`'s path bounds on `dest`
    /// and `size`.
    fn zero_memory_range(cx: &mut SymCx, state: &mut PathState, dest: SymExpr, size: SymExpr) {
        let minimum_dest = state.lower_bound_usize(&dest);
        let maximum_dest = state.upper_bound_usize(cx, &dest);
        let maximum_size = state.upper_bound_usize(cx, &size);
        state.memory.zero_range(cx, dest, size, minimum_dest, maximum_dest, maximum_size);
    }
}

/// Returns the activation fork for opcodes implemented by the symbolic executor.
const fn opcode_activation(op: u8) -> SpecId {
    match op {
        opcode::DELEGATECALL => SpecId::HOMESTEAD,
        opcode::RETURNDATASIZE | opcode::RETURNDATACOPY | opcode::STATICCALL | opcode::REVERT => {
            SpecId::BYZANTIUM
        }
        opcode::SHL | opcode::SHR | opcode::SAR | opcode::EXTCODEHASH | opcode::CREATE2 => {
            SpecId::PETERSBURG
        }
        opcode::CHAINID | opcode::SELFBALANCE => SpecId::ISTANBUL,
        opcode::BASEFEE => SpecId::LONDON,
        opcode::PUSH0 => SpecId::SHANGHAI,
        opcode::TLOAD | opcode::TSTORE | opcode::MCOPY | opcode::BLOBHASH | opcode::BLOBBASEFEE => {
            SpecId::CANCUN
        }
        opcode::CLZ => SpecId::OSAKA,
        opcode::SLOTNUM | opcode::DUPN | opcode::SWAPN | opcode::EXCHANGE => SpecId::AMSTERDAM,
        _ => SpecId::FRONTIER,
    }
}

/// Decodes the EIP-8024 `DUPN`/`SWAPN` immediate into a stack depth.
///
/// Bytes `0x5b..=0x7f` are invalid so that the immediate is never a `JUMPDEST` or `PUSH` opcode.
const fn decode_stack_immediate(immediate: u8) -> Option<usize> {
    let x = immediate as usize;
    if x <= 90 || x >= 128 { Some((x + 145) % 256) } else { None }
}

/// Decodes the EIP-8024 `EXCHANGE` immediate into a pair of stack depths `n < m`.
const fn decode_exchange_immediate(immediate: u8) -> Option<(usize, usize)> {
    let x = immediate as usize;
    if x > 81 && x < 128 {
        return None;
    }
    let k = x ^ 143;
    let (q, r) = (k / 16, k % 16);
    if q < r { Some((q + 1, r + 1)) } else { Some((r + 1, 29 - q)) }
}
