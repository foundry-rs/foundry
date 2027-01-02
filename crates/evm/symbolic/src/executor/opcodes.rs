use super::*;
use evm2::{constants::STACK_LIMIT, interpreter::opcode::OpCode};
use foundry_evm::inspectors::cheatcodes::StorageHook;

enum MappingStorageProvenance {
    None,
    Exact(SymbolicMappingProvenance),
    Fork { equality: Vec<SymBoolExpr>, inequality: Vec<SymBoolExpr> },
}

/// Whether two storage slots are the same on a path.
enum SlotMatch {
    Never,
    Always,
    Fork { equality: Vec<SymBoolExpr>, inequality: Vec<SymBoolExpr> },
}

impl SymbolicExecutor {
    fn classify_slot_match(
        &mut self,
        state: &PathState,
        matches: SymBoolExpr,
    ) -> Result<SlotMatch, SymbolicError> {
        match matches.as_const() {
            Some(true) => return Ok(SlotMatch::Always),
            Some(false) => return Ok(SlotMatch::Never),
            None => {}
        }
        let does_not_match = matches.clone().not(&mut self.cx);
        let (inequality, inequality_is_sat) =
            self.constraints_with_condition(state, does_not_match)?;
        if !inequality_is_sat {
            return Ok(SlotMatch::Always);
        }
        let (equality, equality_is_sat) = self.constraints_with_condition(state, matches)?;
        Ok(if equality_is_sat {
            SlotMatch::Fork { equality, inequality }
        } else {
            SlotMatch::Never
        })
    }

    /// Compares `slot` with a hash that the account computed, as storage does. A constant that is
    /// no known hash is a fixed slot unless the path says otherwise.
    fn observed_slot_eq(
        &mut self,
        state: &PathState,
        slot: &SymExpr,
        hash: &SymExpr,
    ) -> Result<SymBoolExpr, SymbolicError> {
        let matches = slot.storage_key_eq(&mut self.cx, hash);
        if matches.as_const() != Some(false) || slot.as_const().is_none() {
            return Ok(matches);
        }
        let differs = SymBoolExpr::eq(&mut self.cx, slot.clone(), hash.clone()).not(&mut self.cx);
        let (_, may_differ) = self.constraints_with_condition(state, differs)?;
        Ok(SymBoolExpr::constant(&mut self.cx, !may_differ))
    }

    /// Returns whether `slot`, if it is the slot `hash` that the account computed, may be an entry
    /// of a mapping at one of `roots`. `hashes` are all the hashes that the account computed.
    fn may_be_hooked_entry(
        &mut self,
        state: &PathState,
        slot: &SymExpr,
        hash: &SymExpr,
        hashes: &[SymExpr],
        roots: &[U256],
    ) -> Result<bool, SymbolicError> {
        let mut current = hash.clone();
        // The preimage of a hash contains its parent slot, so the chain ends.
        while let Some((_, parent)) = self.observed_mapping_entry(state, &current) {
            current = parent;
        }
        // No entry is its own parent.
        if current == *slot {
            return Ok(false);
        }
        for hash in hashes {
            if self.observed_slot_eq(state, &current, hash)?.as_const() != Some(false) {
                return Ok(true);
            }
        }
        Ok(self.may_be_mapping_root(&current, roots))
    }

    /// Returns whether `slot` may be one of `roots`.
    fn may_be_mapping_root(&mut self, slot: &SymExpr, roots: &[U256]) -> bool {
        roots.iter().any(|&root| {
            let root = SymExpr::constant(&mut self.cx, root);
            slot.storage_key_eq(&mut self.cx, &root).as_const() != Some(false)
        })
    }

    /// Returns the key and the parent slot of a mapping entry whose slot `hash` the account
    /// computed.
    fn observed_mapping_entry(
        &mut self,
        state: &PathState,
        hash: &SymExpr,
    ) -> Option<(SymExpr, SymExpr)> {
        let bytes =
            state.mapping_hook_keccak_preimages.get(&(state.storage_address, hash.clone()))?;
        let (key, parent) = bytes.split_at_checked(32)?;
        Some((
            SymExpr::from_bytes(&mut self.cx, key.iter().cloned()),
            SymExpr::from_bytes(&mut self.cx, parent.iter().cloned()),
        ))
    }

    /// Returns the entry of a hooked mapping that a write to `key` changes.
    ///
    /// Like Forge, this follows the slot through the hashes that the account computed, from an
    /// entry to its parent slot, up to a word that is none of them, which is the mapping's root.
    fn mapping_storage_provenance(
        &mut self,
        state: &PathState,
        key: &SymExpr,
    ) -> Result<MappingStorageProvenance, SymbolicError> {
        let account = state.storage_address;
        let roots = state
            .mapping_storage_store_hooks
            .keys()
            .filter(|(address, _)| *address == account)
            .map(|(_, root)| *root)
            .collect::<Vec<_>>();
        if roots.is_empty() {
            return Ok(MappingStorageProvenance::None);
        }
        let mut hashes = state
            .mapping_hook_keccak_preimages
            .keys()
            .filter(|(address, _)| *address == account)
            .map(|(_, hash)| hash.clone())
            .collect::<Vec<_>>();
        let mut current = key.clone();
        let mut keys = Vec::new();
        'chain: while keys.len() <= hashes.len() {
            hashes.sort_by_key(|hash| *hash != current);
            // A hash of the account that is a hooked root has a root of its own.
            let hooked = !keys.is_empty() && self.may_be_mapping_root(&current, &roots);
            for hash in &hashes {
                let matches = self.observed_slot_eq(state, &current, hash)?;
                if matches.as_const().is_none()
                    && !hooked
                    && !self.may_be_hooked_entry(state, &current, hash, &hashes, &roots)?
                {
                    continue;
                }
                match self.classify_slot_match(state, matches)? {
                    SlotMatch::Never => {}
                    SlotMatch::Always => {
                        let Some((key, parent)) = self.observed_mapping_entry(state, hash) else {
                            return Ok(MappingStorageProvenance::None);
                        };
                        keys.push(key);
                        current = parent;
                        continue 'chain;
                    }
                    SlotMatch::Fork { equality, inequality } => {
                        return Ok(MappingStorageProvenance::Fork { equality, inequality });
                    }
                }
            }
            if keys.is_empty() {
                break;
            }
            keys.reverse();
            for root_slot in roots {
                let root = SymExpr::constant(&mut self.cx, root_slot);
                let matches = current.storage_key_eq(&mut self.cx, &root);
                match self.classify_slot_match(state, matches)? {
                    SlotMatch::Never => {}
                    SlotMatch::Always => {
                        let provenance = SymbolicMappingProvenance { root_slot, keys };
                        return Ok(MappingStorageProvenance::Exact(provenance));
                    }
                    SlotMatch::Fork { equality, inequality } => {
                        return Ok(MappingStorageProvenance::Fork { equality, inequality });
                    }
                }
            }
            break;
        }
        Ok(MappingStorageProvenance::None)
    }

    /// Ends the path where the account at a symbolic address whose storage the frame accesses may
    /// be one of `hooked`, the accounts with a storage hook for such an access. The hook would not
    /// run, since the placeholder account of that address has none.
    fn reject_hooked_placeholder<'a>(
        &mut self,
        state: &PathState,
        hooked: impl Iterator<Item = &'a Address>,
    ) -> Result<(), SymbolicError> {
        let mut hooked = hooked.peekable();
        if !state.storage_hook_active
            && hooked.peek().is_some()
            && let Some(word) = state.world.placeholder_word(state.storage_address)
        {
            let conditions = hooked
                .map(|&account| {
                    let account = SymExpr::constant(&mut self.cx, address_word(account));
                    word.same_address_condition(&mut self.cx, &account)
                })
                .collect();
            let condition = SymBoolExpr::or(&mut self.cx, conditions);
            if self.constraints_for_condition(state, condition)?.is_some() {
                return Err(SymbolicError::Unsupported("storage hook at a symbolic address"));
            }
        }
        Ok(())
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
        if state.at_call_depth_limit() {
            // The callback is rejected as too deep, which reverts this frame without data.
            state.reverter.get_or_insert(hook.callback_target);
            state.return_data = SymReturnData::empty(&mut self.cx);
            return self.classify_revert(executor, state);
        }
        let code = state.world.extcode(&mut self.cx, executor, hook.callback_target)?;
        if code.is_empty() {
            return Ok(StepOutcome::Continue);
        }

        let callvalue = SymExpr::zero(&mut self.cx);
        let mut frame = CallFrame::new(
            &mut self.cx,
            hook.callback_target,
            hook.callback_target,
            CHEATCODE_ADDRESS,
            callvalue,
            false,
            calldata,
        );
        frame.address_word = state.world.word_for_address(&mut self.cx, hook.callback_target);
        let child = state.storage_hook_child(frame);
        let outcomes = self.execute_external_call(executor, child, &code, used_paths)?;
        if outcomes.is_empty() {
            return Ok(StepOutcome::AssumeRejected);
        }

        let mut parents = VecDeque::with_capacity(outcomes.len());
        for mut outcome in outcomes {
            let mut parent = state.clone();
            parent.take_call_outcome_state(&mut outcome.state);
            parent.settle_block_hashes(state, outcome.status == CallStatus::Success, false);
            parent.restore_storage_hook_state(state);

            if outcome.status == CallStatus::Success {
                parent.world = outcome.state.world;
            } else {
                if outcome.status == CallStatus::Revert {
                    parent.reverter.get_or_insert(hook.callback_target);
                }
                parent.world.take_snapshots_from(&mut outcome.state.world);
                parent.world.merge_replay_metadata_from(&outcome.state.world);
                let start = state.persistent_writes.len();
                parent.replay_persistent_writes(&mut self.cx, executor, start)?;
                if outcome.status == CallStatus::Failure {
                    // The caller can catch the error of a cheatcode, but the message of this one is
                    // not modeled. A test that reverts afterwards fails.
                    self.defer_incomplete("symbolic cheatcode error in a storage hook");
                    parent.expected_revert_failed = true;
                }
                // Like Forge, the frame that made the access reverts with the callback's data. It
                // does so when it steps the opcode again, as each path may end differently.
                parent = rerun_current_step(&parent);
                parent.return_data = outcome.state.frame.return_data;
                parent.pending_storage_hook_revert = true;
            }
            parents.push_back(parent);
        }

        Ok(self.resume_parent_paths(state, worklist, parents))
    }

    fn push_comparison_result(
        &mut self,
        state: &mut PathState,
        opcode: u8,
        condition: SymBoolExpr,
    ) -> Result<StepOutcome, SymbolicError> {
        if !self.apply_branch_target_constraint(state, state.pc - 1, opcode, &condition)? {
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

    /// Guards an access of `size` bytes at the memory offset on top of the stack.
    fn guard_fixed_memory_access(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        size: usize,
    ) -> Result<Option<StepOutcome>, SymbolicError> {
        let offset = &state.stack.peek(0)?.clone();
        let memory_limit = executor.memory_limit;
        let host_max_offset = (usize::MAX & !31usize).checked_sub(size);
        let constrained_offset = state.constrained_usize_checked(&mut self.cx, offset);
        if constrained_offset.is_some_and(|offset| {
            !offset.is_ok_and(|offset| host_max_offset.is_some_and(|max| offset <= max))
        }) {
            return Ok(Some(self.memory_halt(state)));
        }

        if state
            .upper_bound_usize(&mut self.cx, offset)
            .is_some_and(|offset| expanded_memory_fits(offset, size, memory_limit))
        {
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
            return Ok(Some(self.memory_halt(state)));
        }
        let memory_limit_word = SymExpr::constant(&mut self.cx, U256::from(memory_limit));
        let within_limit =
            SymBoolExpr::cmp(&mut self.cx, SymCmpOp::Ule, local_size, memory_limit_word);
        let valid_access = SymBoolExpr::and(&mut self.cx, vec![representable, within_limit]);
        self.guard_memory_access(memory_limit, state, worklist, valid_access)
    }

    pub(super) fn apply_memory_access_guard(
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
                let mut valid = rerun_current_step(state);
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
    /// the instruction before `state.pc`. An equivalence check that ignores out-of-gas rejects
    /// the path instead.
    fn memory_halt(&mut self, state: &mut PathState) -> StepOutcome {
        if self.ignores_out_of_gas() {
            return StepOutcome::AssumeRejected;
        }
        state.memory_halt_pc = Some(state.pc - 1);
        self.exceptional_halt(state)
    }

    /// Halts `state` exceptionally, which returns no output.
    fn exceptional_halt(&mut self, state: &mut PathState) -> StepOutcome {
        state.return_data = SymReturnData::empty(&mut self.cx);
        StepOutcome::ExceptionalHalt
    }

    /// Returns the conjunction `all(len_i <= L)` (with `elem_len_i * 32 <= L` for word-indexed
    /// arrays, where `L = memory_limit / UNBOUNDED_ABI_MEMORY_LIMIT_DIVISOR`) over all root/handler
    /// unbounded dynamic ABI inputs when strict unbounded ABI mode is active.
    ///
    /// Memory-limit halts reachable within `all(len_i <= L)` are forked normally as counterexample
    /// paths; only halts requiring some unbounded dynamic input longer than `L` bytes are pruned
    /// under the explicit `memory_limit` semantic assumption.
    fn unbounded_abi_input_length_bound(
        &mut self,
        state: &PathState,
        memory_limit: u64,
    ) -> Option<SymBoolExpr> {
        if !(self.config.unbounded && self.config.unbounded_dynamic_lengths)
            || state.unbounded_input_lengths.is_empty()
        {
            return None;
        }
        let max_input_bytes = memory_limit / UNBOUNDED_ABI_MEMORY_LIMIT_DIVISOR;
        let bounds = state
            .unbounded_input_lengths
            .iter()
            .map(|(len, elem_bytes)| {
                let max_elems = max_input_bytes / (*elem_bytes as u64);
                SymBoolExpr::cmp_word_const(&mut self.cx, SymCmpOp::Ule, len, U256::from(max_elems))
            })
            .collect::<Vec<_>>();
        Some(SymBoolExpr::and(&mut self.cx, bounds))
    }

    /// Restricts `state` to `valid_access`, or forks off the memory halt of the other inputs.
    fn guard_memory_access(
        &mut self,
        memory_limit: u64,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        valid_access: SymBoolExpr,
    ) -> Result<Option<StepOutcome>, SymbolicError> {
        // An equivalence check modulo gas leaves out the inputs that run out of memory gas.
        if self.ignores_out_of_gas() {
            let (constraints, feasible) = self.constraints_with_condition(state, valid_access)?;
            if !feasible {
                return Ok(Some(StepOutcome::AssumeRejected));
            }
            state.constraints = constraints;
            return Ok(None);
        }
        // In strict unbounded mode with unbounded dynamic ABI lengths, check whether a
        // memory-limit halt is feasible while every root/handler unbounded dynamic input stays
        // within `L = memory_limit / UNBOUNDED_ABI_MEMORY_LIMIT_DIVISOR` bytes. If so, fork the
        // normal memory-limit exceptional halt under `all(len_i <= L)` so real OOM bugs are never
        // hidden; only the complement (`exists i: len_i > L`) is pruned under `memory_limit`.
        if let Some(within_input_bound) = self.unbounded_abi_input_length_bound(state, memory_limit)
        {
            let (valid_constraints, valid_sat) =
                self.constraints_with_condition(state, valid_access.clone())?;
            let invalid = valid_access.clone().not(&mut self.cx);
            let within_bound_fail =
                SymBoolExpr::and(&mut self.cx, vec![invalid, within_input_bound]);
            let (fail_constraints, fail_sat) =
                self.constraints_with_condition(state, within_bound_fail)?;
            let outcome = match (valid_sat, fail_sat) {
                (true, true) => {
                    let (valid_seed_models, invalid_seed_models) =
                        state.split_corpus_seed_models(&valid_access);
                    let mut valid = rerun_current_step(state);
                    valid.constraints = valid_constraints;
                    valid.set_corpus_seed_models(valid_seed_models);
                    worklist.push_back(valid);
                    state.constraints = fail_constraints;
                    state.set_corpus_seed_models(invalid_seed_models);
                    state.return_data = SymReturnData::empty(&mut self.cx);
                    Some(StepOutcome::ExceptionalHalt)
                }
                (true, false) => {
                    state.constraints = valid_constraints;
                    None
                }
                (false, true) => {
                    state.constraints = fail_constraints;
                    state.return_data = SymReturnData::empty(&mut self.cx);
                    Some(StepOutcome::ExceptionalHalt)
                }
                (false, false) => Some(StepOutcome::AssumeRejected),
            };
            if matches!(outcome, Some(StepOutcome::ExceptionalHalt)) {
                state.memory_halt_pc = Some(state.pc - 1);
            }
            return Ok(outcome);
        }
        let outcome = self.apply_memory_access_guard(state, worklist, valid_access)?;
        if matches!(outcome, Some(StepOutcome::ExceptionalHalt)) {
            state.memory_halt_pc = Some(state.pc - 1);
        }
        Ok(outcome)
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
                    .is_some_and(|(offset, size)| expanded_memory_fits(offset, size, memory_limit));
            if !valid {
                return Ok(Some(self.memory_halt(state)));
            }
            state.memory.expand_range(&mut self.cx, offset.clone(), size.clone());
            return Ok(None);
        }

        let offset_bound = state.upper_bound_usize(&mut self.cx, offset);
        let size_bound = state.upper_bound_usize(&mut self.cx, size);
        if offset_bound
            .zip(size_bound)
            .is_some_and(|(offset, size)| expanded_memory_fits(offset, size, memory_limit))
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
        // Only an empty range fits at an offset past the limit. The path then knows the size, so
        // no copy computes the end of the range, which may not fit into a host word.
        let past_limit = offset.as_const().is_some_and(|offset| {
            !usize::try_from(offset)
                .is_ok_and(|offset| expanded_memory_fits(offset, 1, memory_limit))
        });
        let memory_limit_word = SymExpr::constant(&mut self.cx, U256::from(memory_limit));
        let local_fits =
            SymBoolExpr::cmp(&mut self.cx, SymCmpOp::Ule, local_size, memory_limit_word);
        let nonzero_valid =
            SymBoolExpr::and(&mut self.cx, vec![size_fits, offset_fits, local_fits]);
        let valid_access = if past_limit {
            zero_size
        } else {
            SymBoolExpr::or(&mut self.cx, vec![zero_size, nonzero_valid])
        };
        let outcome = self.guard_memory_access(memory_limit, state, worklist, valid_access)?;
        if outcome.is_none() {
            state.memory.expand_range(&mut self.cx, offset.clone(), size.clone());
        }
        Ok(outcome)
    }

    /// In strict unbounded proof mode, defers `Incomplete` whenever a symbolic code query
    /// (`EXTCODESIZE`, `EXTCODEHASH`, `EXTCODECOPY`) can reach an unknown external address outside
    /// known accounts and active precompiles rather than silently assuming it has empty code.
    fn check_unbounded_unknown_code_query(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &PathState,
        target: &SymExpr,
    ) -> Result<(), SymbolicError> {
        if !self.config.unbounded || self.equivalence.is_some() {
            return Ok(());
        }
        let addr = state.world.canonical_alias_word(target).address_operand(&mut self.cx);
        if let Some(resolved) = state.world.resolve_address(&addr) {
            if state.world.is_unknown_code_placeholder(resolved) {
                self.defer_incomplete(
                    "symbolic code query may reach unknown external account in unbounded proof mode",
                );
            }
            return Ok(());
        }
        let candidates = state.world.code_query_candidates(executor);
        let mut outside_constraints = state.constraints.clone();
        for address in candidates {
            let eq = state.world.symbolic_address_condition(&mut self.cx, &addr, address);
            outside_constraints.push(eq.not(&mut self.cx));
        }
        if self.is_sat_with_state(state, &outside_constraints)? {
            self.defer_incomplete(
                "symbolic code query may reach unknown external account in unbounded proof mode",
            );
        }
        Ok(())
    }

    /// Guards the memory range whose offset and size are the stack words at `offset` and `size`.
    fn guard_stack_memory_range(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        offset: usize,
        size: usize,
    ) -> Result<Option<StepOutcome>, SymbolicError> {
        let offset = state.stack.peek(offset)?.clone();
        let size = state.stack.peek(size)?.clone();
        self.guard_memory_range(executor, state, worklist, &offset, &size)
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
        if std::mem::take(&mut state.pending_storage_hook_revert) {
            return self.classify_revert(executor, state);
        }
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

        // The EVM halts a frame exceptionally before it runs an inactive or undefined opcode or
        // one whose stack inputs or outputs do not fit, so the handlers below never see such a
        // stack.
        let fits = OpCode::new(op).is_some_and(|opcode| {
            let height = state.stack.len();
            let inputs = opcode.inputs() as usize;
            height >= inputs && height - inputs + opcode.outputs() as usize <= STACK_LIMIT
        });
        if executor.spec_id < opcode_activation(op) || !fits {
            return Ok(self.exceptional_halt(state));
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
        if self.split_concrete_ite_operands(executor, state, worklist, op) {
            return Ok(StepOutcome::Forked);
        }

        if let Some(ctx) = &mut self.summary_extraction
            && !matches!(op, opcode::POP | opcode::DUP1..=opcode::DUP16 | opcode::SWAP1..=opcode::SWAP16)
            && let Some(info) = evm2::interpreter::opcode::OpCode::new(op)
        {
            // Allow raw `GAS` only as the direct gas operand (stack index 0) of CALL-family
            // opcodes; any other observation of `GAS` aborts summary extraction cleanly.
            let is_call_op = matches!(
                op,
                opcode::CALL | opcode::STATICCALL | opcode::DELEGATECALL | opcode::CALLCODE
            );
            let inputs = info.inputs() as usize;
            for idx in 0..inputs {
                if is_call_op && idx == 0 {
                    continue;
                }
                if let Ok(operand) = state.stack.peek(idx)
                    && operand.contains_gasleft()
                {
                    return Err(ctx.abort("GAS observed in callee summary"));
                }
            }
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
                // The immediate gives the depth, so the stack check above does not cover it.
                let height = state.stack.len();
                let fits = |m| if op == opcode::DUPN { m <= height } else { m < height };
                let Some((n, m)) = decoded.filter(|&(_, m)| fits(m)) else {
                    return Ok(self.exceptional_halt(state));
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
            opcode::LT | opcode::GT | opcode::SLT | opcode::SGT | opcode::EQ | opcode::ISZERO => {
                let condition = match op {
                    opcode::EQ => {
                        let a = state.stack.pop()?;
                        let b = state.stack.pop()?;
                        SymBoolExpr::eq(&mut self.cx, b, a)
                    }
                    opcode::ISZERO => state.stack.pop()?.into_zero_bool(&mut self.cx),
                    opcode::LT => state.cmp_word_condition(&mut self.cx, SymCmpOp::Ult)?,
                    opcode::GT => state.cmp_word_condition(&mut self.cx, SymCmpOp::Ugt)?,
                    opcode::SLT => state.cmp_word_condition(&mut self.cx, SymCmpOp::Slt)?,
                    _ => state.cmp_word_condition(&mut self.cx, SymCmpOp::Sgt)?,
                };
                return self.push_comparison_result(state, op, condition);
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
                if let Some(outcome) =
                    self.guard_stack_memory_range(executor, state, worklist, 0, 1)?
                {
                    return Ok(outcome);
                }
                let offset = state.stack.pop()?;
                let size = state.stack.pop()?;
                let tracks_mapping_preimages = !state.storage_hook_active
                    && state
                        .mapping_storage_store_hooks
                        .keys()
                        .any(|(address, _)| *address == state.storage_address);
                match state.constrained_usize_checked(&mut self.cx, &size) {
                    Some(Ok(size)) => {
                        if size > self.config.max_calldata_bytes as usize
                            && state.memory.has_symbolic_len_writes()
                        {
                            return Err(SymbolicError::Unsupported(
                                "symbolic KECCAK256 size exceeds max_calldata_bytes",
                            ));
                        }
                        let offset = state.memory_offset(offset);
                        let bytes = state.memory.read_byte_exprs_offset(&mut self.cx, offset, size);
                        let hash = keccak_word(&mut self.cx, bytes.clone());
                        if tracks_mapping_preimages && size == 64 {
                            state
                                .mapping_hook_keccak_preimages
                                .entry((state.storage_address, hash.clone()))
                                .or_insert_with(|| bytes.into());
                        }
                        state.stack.push(hash)?;
                    }
                    Some(Err(_)) => return Ok(StepOutcome::Revert),
                    None => {
                        if tracks_mapping_preimages {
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
                        if self.equivalence.is_none()
                            && (self.config.unbounded_dynamic_lengths
                                || state.memory.has_symbolic_len_writes())
                            && state
                                .upper_bound_usize(&mut self.cx, &size)
                                .is_none_or(|bound| bound > MAX_SYMBOLIC_KECCAK_BOUND)
                        {
                            return Err(SymbolicError::Unsupported(
                                "unbounded symbolic-length KECCAK256",
                            ));
                        }
                        let max_size =
                            match self.calldata_size_bound(state, &size, "symbolic SHA3 size") {
                                Ok(max_size) => max_size,
                                // An equivalence check hashes an unbounded region to a symbol named
                                // by the whole memory, the offset and the size, so equal memory
                                // gives the two programs the same hash.
                                Err(SymbolicError::Unsupported(_))
                                    if self.equivalence.is_some() =>
                                {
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
                        let offset = state.memory_offset(offset);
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
            // Forge's `failed()` call reads block hashes from an empty backend.
            opcode::BLOCKHASH if state.world.in_legacy_failed_call() => {
                return Err(SymbolicError::Unsupported(LEGACY_FAILED_UNMODELED));
            }
            opcode::BLOCKHASH if let Some(mode) = &mut self.equivalence => {
                mode.reads_block_hashes = true;
                let number = state.stack.pop()?;
                let hash = state.block.unknown_block_hash_word(&mut self.cx, number);
                state.stack.push(hash)?;
            }
            opcode::BLOCKHASH => {
                if let Some(ctx) = &mut self.summary_extraction {
                    return Err(ctx.abort("BLOCKHASH in callee summary"));
                }
                let number = state.stack.pop()?;
                let hash = state.block.block_hash_word(&mut self.cx, executor, number)?;
                state.stack.push(hash)?;
            }
            opcode::BALANCE | opcode::EXTCODESIZE | opcode::EXTCODEHASH => {
                if let Some(ctx) = &mut self.summary_extraction {
                    return Err(ctx.abort("external account inspection in callee summary"));
                }
                let parts = match op {
                    opcode::BALANCE => &[][..],
                    opcode::EXTCODESIZE => &[AccountPart::Code],
                    _ => &[AccountPart::Code, AccountPart::Nonce],
                };
                let target = state.stack.peek(0)?.clone();
                if self.fork_on_late_state(executor, state, worklist, &target, parts) {
                    return Ok(StepOutcome::Forked);
                }
                let target = state.stack.pop()?;
                let target = self.fixed_address_word(state, target)?;
                if matches!(op, opcode::EXTCODESIZE | opcode::EXTCODEHASH) {
                    self.check_unbounded_unknown_code_query(executor, state, &target)?;
                }
                let value = match op {
                    opcode::BALANCE => state.balance_word(&mut self.cx, executor, target)?,
                    opcode::EXTCODESIZE => {
                        let size =
                            state.extcode_size_word(&mut self.cx, executor, target.clone())?;
                        if !self.config.unbounded {
                            let addr = state
                                .world
                                .canonical_alias_word(&target)
                                .address_operand(&mut self.cx);
                            state.world.record_observed_extcodesize(addr, size.clone());
                        }
                        size
                    }
                    _ => state.extcode_hash_word(&mut self.cx, executor, target)?,
                };
                state.stack.push(value)?;
            }
            opcode::SELFBALANCE => {
                if let Some(ctx) = &mut self.summary_extraction {
                    ctx.reads_selfbalance = true;
                    let balance = SymExpr::get_var(&mut self.cx, ctx.selfbalance_symbol);
                    state.stack.push(balance)?;
                } else {
                    let balance = state.balance(&mut self.cx, executor, state.address)?;
                    state.stack.push(balance)?;
                }
            }
            opcode::EXTCODECOPY => {
                if let Some(ctx) = &mut self.summary_extraction {
                    return Err(ctx.abort("EXTCODECOPY in callee summary"));
                }
                if let Some(outcome) =
                    self.guard_stack_memory_range(executor, state, worklist, 1, 3)?
                {
                    return Ok(outcome);
                }
                let target = state.stack.peek(0)?.clone();
                if self.fork_on_late_state(executor, state, worklist, &target, &[AccountPart::Code])
                {
                    return Ok(StepOutcome::Forked);
                }
                let target = state.stack.pop()?;
                let target = self.fixed_address_word(state, target)?;
                let dest = state.stack.pop()?;
                let offset = state.stack.pop()?;
                let size = state.stack.pop()?;
                if size.as_const() != Some(U256::ZERO) {
                    self.check_unbounded_unknown_code_query(executor, state, &target)?;
                }
                match state.constrained_usize_checked(&mut self.cx, &size) {
                    Some(Ok(size)) => {
                        let bytes = state.extcode_bytes_word(
                            &mut self.cx,
                            executor,
                            target,
                            offset,
                            size,
                        )?;
                        let dest = state.memory_offset(dest);
                        state.memory.store_bytes_offset(&mut self.cx, dest, bytes);
                    }
                    Some(Err(_)) => return Ok(StepOutcome::Revert),
                    None => {
                        let max_size =
                            self.calldata_size_bound(state, &size, "symbolic EXTCODECOPY size")?;
                        if max_size != 0 {
                            let bytes = state.extcode_bytes_word(
                                &mut self.cx,
                                executor,
                                target,
                                offset,
                                max_size,
                            )?;
                            let dest = state.memory_offset(dest);
                            state.memory.copy_bytes_size_offset(&mut self.cx, dest, size, bytes);
                        }
                    }
                }
            }
            opcode::CALLDATALOAD => {
                let offset = state.stack.pop()?;
                let value = if state.calldata.has_symbolic_len() {
                    state.load_calldata_word(&mut self.cx, offset)
                } else {
                    match self.covered_calldata_offset(state, &offset) {
                        Some(offset) => state.calldata.load_covered_word(&mut self.cx, offset),
                        None => state.calldata.load_word(&mut self.cx, offset),
                    }
                };
                state.stack.push(value)?;
            }
            opcode::CALLDATASIZE => {
                let size = state.calldata.size_word();
                state.stack.push(size)?;
            }
            opcode::CALLDATACOPY => {
                if let Some(outcome) =
                    self.guard_stack_memory_range(executor, state, worklist, 0, 2)?
                {
                    return Ok(outcome);
                }
                let dest = state.stack.pop()?;
                let offset = state.stack.pop()?;
                let size = state.stack.pop()?;
                let max_limit = self.config.max_calldata_bytes as usize;
                let symbolic_calldata = state.calldata.has_symbolic_len();
                match state.constrained_usize_checked(&mut self.cx, &size) {
                    Some(Ok(0)) => {}
                    Some(Ok(size))
                        if !symbolic_calldata
                            && size > max_limit
                            && Self::offset_past_end_fast(
                                &mut self.cx,
                                state,
                                &offset,
                                state.calldata.max_len(),
                                |_| state.calldata.size_word(),
                            ) =>
                    {
                        let size = SymExpr::constant(&mut self.cx, U256::from(size));
                        Self::zero_memory_range(&mut self.cx, state, dest, size);
                    }
                    Some(Ok(size)) if symbolic_calldata && size > max_limit => {
                        let size_word = SymExpr::constant(&mut self.cx, U256::from(size));
                        let minimum_dest = state.lower_bound_usize(&dest);
                        let CallFrame { memory, calldata, .. } = &mut state.frame;
                        let slice = calldata.read_bytes_symbolic_len(
                            &mut self.cx,
                            offset,
                            size_word.clone(),
                        );
                        memory.store_symbolic_len_bytes(
                            &mut self.cx,
                            dest,
                            slice,
                            size_word,
                            minimum_dest,
                        );
                    }
                    Some(Ok(size)) => {
                        let dest = state.memory_offset(dest);
                        let CallFrame { memory, calldata, .. } = &mut state.frame;
                        memory.copy_calldata_to_offset(&mut self.cx, dest, offset, size, calldata);
                    }
                    Some(Err(_)) => return Ok(StepOutcome::Revert),
                    None if symbolic_calldata => {
                        let minimum_dest = state.lower_bound_usize(&dest);
                        let CallFrame { memory, calldata, .. } = &mut state.frame;
                        let slice =
                            calldata.read_bytes_symbolic_len(&mut self.cx, offset, size.clone());
                        memory.store_symbolic_len_bytes(
                            &mut self.cx,
                            dest,
                            slice,
                            size,
                            minimum_dest,
                        );
                    }
                    None => match self.copy_size_bound(
                        state,
                        &offset,
                        &size,
                        state.calldata.max_len(),
                        |_| state.calldata.size_word(),
                        "symbolic CALLDATACOPY size",
                    )? {
                        None => Self::zero_memory_range(&mut self.cx, state, dest, size),
                        Some(0) => {}
                        Some(max_size) => {
                            let dest = state.memory_offset(dest);
                            let CallFrame { memory, calldata, .. } = &mut state.frame;
                            memory.copy_calldata_symbolic_size(
                                &mut self.cx,
                                dest,
                                offset,
                                size,
                                max_size,
                                calldata,
                            );
                        }
                    },
                }
            }
            opcode::CODESIZE => {
                state.stack.push(code.size_word())?;
            }
            opcode::CODECOPY => {
                if let Some(outcome) =
                    self.guard_stack_memory_range(executor, state, worklist, 0, 2)?
                {
                    return Ok(outcome);
                }
                let dest = state.stack.pop()?;
                let offset = state.stack.pop()?;
                let size = state.stack.pop()?;
                let max_limit = self.config.max_calldata_bytes as usize;
                let code_len = code.len();
                let code_size = |_: &mut SymCx| code.size_word();
                match state.constrained_usize_checked(&mut self.cx, &size) {
                    Some(Ok(size))
                        if size > max_limit
                            && Self::offset_past_end_fast(
                                &mut self.cx,
                                state,
                                &offset,
                                code_len,
                                code_size,
                            ) =>
                    {
                        let size = SymExpr::constant(&mut self.cx, U256::from(size));
                        Self::zero_memory_range(&mut self.cx, state, dest, size);
                    }
                    Some(Ok(size)) => {
                        let bytes = code.read_bytes_offset(&mut self.cx, offset, size);
                        let dest = state.memory_offset(dest);
                        state.memory.store_bytes_offset(&mut self.cx, dest, bytes);
                    }
                    Some(Err(_)) => return Ok(StepOutcome::Revert),
                    None => match self.copy_size_bound(
                        state,
                        &offset,
                        &size,
                        code_len,
                        code_size,
                        "symbolic CODECOPY size",
                    )? {
                        None => Self::zero_memory_range(&mut self.cx, state, dest, size),
                        Some(0) => {}
                        Some(max_size) => {
                            let bytes = code.read_bytes_offset(&mut self.cx, offset, max_size);
                            let dest = state.memory_offset(dest);
                            state.memory.copy_bytes_size_offset(&mut self.cx, dest, size, bytes);
                        }
                    },
                }
            }
            opcode::RETURNDATASIZE => {
                let size = state.return_data.len_word.clone();
                state.stack.push(size)?;
            }
            opcode::RETURNDATACOPY => {
                // evm2 checks the return data range before memory expands, so the memory guard
                // cannot drop an out-of-bounds copy as out of gas.
                if let Some(outcome) =
                    self.guard_returndata_copy_range(executor.memory_limit, state, worklist)?
                {
                    return Ok(outcome);
                }
                if let Some(outcome) =
                    self.guard_stack_memory_range(executor, state, worklist, 0, 2)?
                {
                    return Ok(outcome);
                }
                let dest = state.stack.pop()?;
                let offset = state.stack.pop()?;
                let size = state.stack.pop()?;
                if state.return_data.bytes.has_symbolic_len() {
                    let minimum_dest = state.lower_bound_usize(&dest);
                    let CallFrame { memory, return_data, .. } = &mut state.frame;
                    let slice = SymBytes::symbolic_slice(
                        &mut self.cx,
                        return_data.bytes.clone(),
                        offset,
                        size.clone(),
                    );
                    memory.store_symbolic_len_bytes(&mut self.cx, dest, slice, size, minimum_dest);
                } else {
                    match state.constrained_usize_checked(&mut self.cx, &size) {
                        Some(Ok(size)) => {
                            let dest = state.memory_offset(dest);
                            let CallFrame { memory, return_data, .. } = &mut state.frame;
                            memory.copy_return_data_to_offset(
                                &mut self.cx,
                                dest,
                                offset,
                                size,
                                return_data,
                            )?;
                        }
                        Some(Err(_)) => return Ok(StepOutcome::Revert),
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
                            let dest = state.memory_offset(dest);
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
            }
            opcode::POP => {
                state.stack.pop()?;
            }
            opcode::MLOAD => {
                if let Some(outcome) =
                    self.guard_fixed_memory_access(executor, state, worklist, 32)?
                {
                    return Ok(outcome);
                }
                if state.memory.has_symbolic_len_writes() {
                    self.start_timeout_if_unset();
                }
                let offset = state.stack.pop()?;
                let value = state.load_memory_word(&mut self.cx, offset);
                self.check_timeout()?;
                state.stack.push(value)?;
            }
            opcode::MSTORE | opcode::MSTORE8 => {
                let size = if op == opcode::MSTORE { 32 } else { 1 };
                if let Some(outcome) =
                    self.guard_fixed_memory_access(executor, state, worklist, size)?
                {
                    return Ok(outcome);
                }
                let offset = state.stack.pop()?;
                let value = state.stack.pop()?;
                let minimum_offset = state.lower_bound_usize(&offset);
                if op == opcode::MSTORE {
                    state.memory.store_word_offset(&mut self.cx, offset, value, minimum_offset);
                } else {
                    state.memory.store_byte_offset(&mut self.cx, offset, value, minimum_offset);
                }
            }
            opcode::SLOAD => {
                self.reject_hooked_placeholder(state, state.storage_load_hooks.keys())?;
                let key = state.stack.pop()?;
                let storage_address = state.storage_address;
                if state.summary_trace.is_some() {
                    self.resolve_folded_slot(executor, state, code, Some(storage_address), &key);
                    let (value, used_sym) =
                        state.world.summary_sload(&mut self.cx, storage_address, key.clone());
                    if let Some(sym) = used_sym
                        && let Some(trace) = &mut state.summary_trace
                    {
                        trace.record_storage_read(sym, storage_address, key);
                    }
                    state.stack.push(value)?;
                } else {
                    state.record_sload(state.storage_address, key.clone());
                    self.resolve_folded_slot(
                        executor,
                        state,
                        code,
                        Some(state.storage_address),
                        &key,
                    );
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
                        let calldata = self
                            .storage_hook_calldata(hook.callback_selector, [account, key, value]);
                        return self.invoke_storage_hook(
                            executor, state, worklist, used_paths, hook, calldata,
                        );
                    }
                }
            }
            opcode::SSTORE => {
                if state.is_static {
                    // Forge records the access in `step`, before the static-call check halts.
                    if let Ok(key) = state.stack.peek(0).cloned() {
                        state.record_sstore(state.storage_address, key);
                    }
                    return Ok(self.exceptional_halt(state));
                }
                if state.summary_trace.is_some() {
                    let storage_address = state.storage_address;
                    let key = state.stack.pop()?;
                    let value = state.stack.pop()?;
                    self.resolve_folded_slot(executor, state, code, Some(storage_address), &key);
                    state.world.sstore(storage_address, key, value);
                    return Ok(StepOutcome::Continue);
                }
                let mapping_hooks = state.mapping_storage_store_hooks.keys();
                let hooked = state
                    .storage_store_hooks
                    .keys()
                    .chain(mapping_hooks.map(|(account, _)| account));
                self.reject_hooked_placeholder(state, hooked)?;
                let key = state.stack.peek(0)?.clone();
                state.stack.peek(1)?;
                self.resolve_folded_slot(executor, state, code, Some(state.storage_address), &key);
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
                        for constraints in [equality, inequality] {
                            let mut forked = rerun_current_step(state);
                            forked.constraints = constraints;
                            worklist.push_back(forked);
                        }
                        return Ok(StepOutcome::Forked);
                    }
                };
                // A plain store hook takes precedence over a mapping one.
                let hook = hook
                    .map(|hook| (hook, None))
                    .or_else(|| mapping.map(|(hook, provenance)| (hook, Some(provenance))));
                state.stack.pop()?;
                let value = state.stack.pop()?;
                state.record_sstore(state.storage_address, key.clone());
                let old_value = if hook.is_some() {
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
                if let Some((hook, provenance)) = hook
                    && let Some(old_value) = old_value
                {
                    let account =
                        SymExpr::constant(&mut self.cx, address_word(state.storage_address));
                    let calldata = match provenance {
                        None => self.storage_hook_calldata(
                            hook.callback_selector,
                            [account, key, old_value, value],
                        ),
                        Some(provenance) => {
                            let root = SymExpr::constant(&mut self.cx, provenance.root_slot);
                            self.mapping_storage_hook_calldata(
                                hook.callback_selector,
                                [account, key, root, old_value, value],
                                provenance.keys,
                            )
                        }
                    };
                    return self.invoke_storage_hook(
                        executor, state, worklist, used_paths, hook, calldata,
                    );
                }
            }
            opcode::TLOAD => {
                if let Some(mode) = &mut self.equivalence {
                    mode.uses_transient_storage = true;
                }
                let key = state.stack.pop()?;
                let storage_address = state.storage_address;
                if let Some(transient_account) =
                    self.summary_extraction.as_ref().map(|ctx| ctx.transient_account)
                    && state.summary_trace.is_some()
                {
                    let storage = AccountStorage::Transient(storage_address);
                    self.record_folded_access(executor, state, code, Some(storage), &key);
                    self.defer_missed_alias();
                    let (value, used_sym) = state.world.summary_tload(
                        &mut self.cx,
                        storage_address,
                        transient_account,
                        key.clone(),
                    );
                    if let Some(sym) = used_sym
                        && let Some(trace) = &mut state.summary_trace
                    {
                        trace.record_transient_read(sym, storage_address, key);
                    }
                    state.stack.push(value)?;
                } else {
                    let storage = AccountStorage::Transient(state.storage_address);
                    self.record_folded_access(executor, state, code, Some(storage), &key);
                    self.defer_missed_alias();
                    let value = state.world.tload(&mut self.cx, state.storage_address, key);
                    state.stack.push(value)?;
                }
            }
            opcode::TSTORE => {
                if state.is_static {
                    return Ok(self.exceptional_halt(state));
                }
                if let Some(mode) = &mut self.equivalence {
                    mode.uses_transient_storage = true;
                }
                let key = state.stack.pop()?;
                let value = state.stack.pop()?;
                let storage = AccountStorage::Transient(state.storage_address);
                self.record_folded_access(executor, state, code, Some(storage), &key);
                self.defer_missed_alias();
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
                if let Some(outcome) = self.jump(state, code, dest, "symbolic JUMP destination")? {
                    return Ok(outcome);
                }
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
                if self.config.loop_bound.is_some()
                    && let Some(jumped) = decided
                    && let Some(dest) = dest.as_const().and_then(|dest| usize::try_from(dest).ok())
                {
                    let arm = state.branch_arm(code, jumped);
                    state.loops.arms.take(state.depth, arm, dest);
                }
                match decided {
                    Some(true) => {
                        if let Some(true_cond) = cached_true_cond
                            && !state.constraints.contains(&true_cond)
                        {
                            state.constraints.push(true_cond);
                        }
                        if let Some(outcome) =
                            self.jump(state, code, dest, "symbolic JUMPI destination")?
                        {
                            return Ok(outcome);
                        }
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
                        // The checks that left `decided` open stay open while neither `state` nor
                        // the facts in `self.cx` change: resolving a constant destination records
                        // nothing, and a loop merge that returns `false` only leaves facts behind
                        // when it explored a region. A CHC extraction explores the loop itself.
                        let undecided = cached_true_cond.is_some() && dest.as_const().is_some();
                        let explored_regions = self.loop_merge.explored_regions();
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
                        let op_pc = state.pc.saturating_sub(1);
                        if self.summary_extraction.is_none() {
                            self.note_potential_chc_loop(code, state, dest, op_pc);
                            if let Some(outcome) = self
                                .try_prove_loop_with_chc(executor, code, state, used_paths, op_pc)?
                            {
                                return Ok(outcome);
                            }
                            if self.try_merge_loop_exit(
                                executor, code, state, worklist, used_paths, &true_cond, dest,
                            ) {
                                return Ok(StepOutcome::Continue);
                            }
                        }
                        let _branch_span = trace_span!("jumpi_branch", pc = op_pc, dest).entered();
                        // A forward branch whose arms only compute stack words continues as one
                        // path. A pending branch target may constrain the comparisons they run.
                        // A condition the constraints already fix forks, so the arm that cannot
                        // run is dropped instead of counted against the depth limit.
                        let undecided = undecided
                            && !self.loop_invariant.is_chc_enabled()
                            && explored_regions == self.loop_merge.explored_regions();
                        if dest > op_pc
                            && state.satisfies_branch_target()
                            && (undecided
                                || (state.constrained_word(&mut self.cx, &cond).is_none()
                                    && state.constrained_bool(&mut self.cx, &true_cond).is_none()))
                            && self.try_merge_jumpi_diamond(
                                executor, code, state, used_paths, &true_cond, dest,
                            )
                        {
                            return Ok(StepOutcome::Continue);
                        }
                        let false_cond = true_cond.clone().not(&mut self.cx);
                        let (true_seed_models, false_seed_models) =
                            state.split_corpus_seed_models(&true_cond);
                        let mut true_state = state.clone();
                        true_state.constraints.push(true_cond);
                        true_state.set_corpus_seed_models(true_seed_models);
                        true_state.pc = dest;
                        let mut false_state = state.clone();
                        false_state.constraints.push(false_cond);
                        false_state.set_corpus_seed_models(false_seed_models);
                        if self.config.loop_bound.is_some() {
                            for (arm_state, jumped) in
                                [(&mut true_state, true), (&mut false_state, false)]
                            {
                                let arm = state.branch_arm(code, jumped);
                                arm_state.loops.arms.take(state.depth, arm, dest);
                            }
                        }

                        true_state.defer_feasibility_check();
                        false_state.defer_feasibility_check();
                        trace!("JUMPI symbolic branch");
                        // Explore the arm more corpus seeds reach first.
                        let true_seed_count = true_state.corpus_seed_model_count();
                        let false_seed_count = false_state.corpus_seed_model_count();
                        let false_first = match self.config.exploration_order {
                            SymbolicExplorationOrder::Bfs => false_seed_count > true_seed_count,
                            SymbolicExplorationOrder::Dfs => false_seed_count < true_seed_count,
                        };
                        if false_first {
                            worklist.push_back(false_state);
                            worklist.push_back(true_state);
                        } else {
                            worklist.push_back(true_state);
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
            opcode::JUMPDEST => {
                let jumpdest_pc = state.pc.saturating_sub(1);
                self.record_loop_header_snapshot_if_needed(code, state, jumpdest_pc);
            }
            opcode::MCOPY => {
                for offset in [0, 1] {
                    if let Some(outcome) =
                        self.guard_stack_memory_range(executor, state, worklist, offset, 2)?
                    {
                        return Ok(outcome);
                    }
                }
                let dest = state.stack.pop()?;
                let src = state.stack.pop()?;
                let size = state.stack.pop()?;
                let dest = state.memory_offset(dest);
                let src = state.memory_offset(src);
                match state.constrained_usize_checked(&mut self.cx, &size) {
                    Some(Ok(size)) => {
                        if state.memory.has_symbolic_len_writes()
                            && size > self.config.max_calldata_bytes as usize
                        {
                            let size_word = SymExpr::constant(&mut self.cx, U256::from(size));
                            state.memory.copy_memory_symbolic_len(
                                &mut self.cx,
                                dest.word,
                                src.word,
                                size_word,
                                dest.minimum,
                            );
                        } else {
                            state.memory.copy_memory_to_offset(&mut self.cx, dest, src, size);
                        }
                    }
                    Some(Err(_)) => return Ok(StepOutcome::Revert),
                    None if state.memory.has_symbolic_len_writes() => {
                        state.memory.copy_memory_symbolic_len(
                            &mut self.cx,
                            dest.word,
                            src.word,
                            size,
                            dest.minimum,
                        );
                    }
                    None => {
                        let max_size =
                            self.calldata_size_bound(state, &size, "symbolic MCOPY size")?;
                        if max_size != 0 {
                            state.memory.copy_memory_symbolic_size(
                                &mut self.cx,
                                dest,
                                src,
                                size,
                                max_size,
                            );
                        }
                    }
                }
            }
            opcode::RETURN | opcode::REVERT => {
                if let Some(outcome) =
                    self.guard_stack_memory_range(executor, state, worklist, 0, 1)?
                {
                    return Ok(outcome);
                }
                return self.return_or_revert(executor, state, op == opcode::REVERT);
            }
            opcode::INVALID => return Ok(StepOutcome::ExceptionalHalt),
            opcode::CALL | opcode::CALLCODE | opcode::DELEGATECALL | opcode::STATICCALL => {
                let kind = match op {
                    opcode::CALL => CallKind::Call,
                    opcode::CALLCODE => CallKind::CallCode,
                    opcode::DELEGATECALL => CallKind::DelegateCall,
                    _ => CallKind::StaticCall,
                };
                return self.call(executor, code, state, worklist, used_paths, kind);
            }
            opcode::CREATE | opcode::CREATE2 => {
                if let Some(ctx) = &mut self.summary_extraction {
                    return Err(ctx.abort("CREATE/CREATE2 in callee summary"));
                }
                let kind =
                    if op == opcode::CREATE { CreateKind::Create } else { CreateKind::Create2 };
                return self.create(executor, state, worklist, used_paths, kind);
            }
            opcode::SELFDESTRUCT => {
                if let Some(ctx) = &mut self.summary_extraction {
                    return Err(ctx.abort("SELFDESTRUCT in callee summary"));
                }
                if state.is_static {
                    return Ok(self.exceptional_halt(state));
                }
                let beneficiary_peek = state.stack.peek(0)?.clone();
                if self.fork_on_late_state(executor, state, worklist, &beneficiary_peek, &[]) {
                    return Ok(StepOutcome::Forked);
                }
                self.ensure_word_names_no_representative(state, beneficiary_peek.clone())?;
                let mut free_targets = self.known_guarded_words(
                    executor,
                    state,
                    std::slice::from_ref(&beneficiary_peek),
                    Vec::new(),
                    false,
                );
                free_targets = self.known_pranked_words(
                    executor,
                    state,
                    std::slice::from_ref(&beneficiary_peek),
                    free_targets,
                );
                if !free_targets.is_empty() {
                    self.guard_free_address_words(state, &free_targets);
                    let pre_step_state = state.clone();
                    let step_pc = state.pc.saturating_sub(1);
                    for (write_target, candidates) in &free_targets {
                        if self.branch_free_address_write_if_needed(
                            executor,
                            state,
                            worklist,
                            &pre_step_state,
                            step_pc,
                            write_target,
                            candidates,
                        )? {
                            return Ok(StepOutcome::Forked);
                        }
                    }
                    state.settle_fixed_addresses(&mut self.cx, executor)?;
                }
                let spec_id = executor.spec_id;
                let deletes = spec_id < SpecId::CANCUN
                    || state.world.was_created_in_current_transaction(state.address);
                if self.equivalence.is_some() {
                    let beneficiary = state.stack.pop()?.address_operand(&mut self.cx);
                    if state.observes_transfer_logs(executor) {
                        let cx = &mut self.cx;
                        let from = state.world.word_for_address(cx, state.address);
                        let from = from.address_operand(cx);
                        let balance = state.balance(cx, executor, state.address)?;
                        // Ether sent to its own account does not move, so its log stands for none.
                        let to_itself = SymBoolExpr::eq(cx, from.clone(), beneficiary.clone());
                        let zero = SymExpr::zero(cx);
                        let moved = SymExpr::ite(cx, to_itself, zero, balance);
                        let mut log = SymbolicLog::transfer(cx, from, beneficiary.clone(), moved);
                        log.unknown_world = Some(state.world.unknown_world(cx));
                        state.record_log(cx, log)?;
                    }
                    state.world.equivalence_selfdestruct(
                        &mut self.cx,
                        executor,
                        state.address,
                        &beneficiary,
                        deletes,
                    )?;
                    state.link_account_constraints();
                    state.return_data = SymReturnData::empty(&mut self.cx);
                    return Ok(StepOutcome::Halt);
                }
                // A fresh symbolic beneficiary slot never aliases an existing account, so the
                // credit would ignore the balance the beneficiary already holds.
                let beneficiary_pre_state = state.clone();
                let beneficiary = state.stack.pop()?.address_operand(&mut self.cx);
                let beneficiary = if let Some(address) =
                    state.decided_address(&mut self.cx, &beneficiary)
                {
                    address
                } else if state.world.is_pranked_address(&beneficiary) {
                    // A pranked beneficiary already forked over every known concrete account
                    // above; also record and fork any alias or ITE split against existing
                    // symbolic address slots before resolving to its representative slot.
                    self.cx.start_recording_concrete_ite_split();
                    let address = state.alias_pranked_address(&mut self.cx, executor, beneficiary);
                    let recorded_alias_split = self.cx.finish_recording_address_alias_split();
                    let recorded_split = self.cx.finish_recording_concrete_ite_split();
                    if let Some((canonical, existing_words)) = recorded_alias_split {
                        self.fork_current_step_on_address_aliases(
                            &beneficiary_pre_state,
                            worklist,
                            canonical,
                            existing_words,
                        );
                        return Ok(StepOutcome::Forked);
                    }
                    if let Some(cond) = recorded_split
                        && beneficiary_pre_state.constrained_bool(&mut self.cx, &cond).is_none()
                    {
                        self.fork_current_step_on_condition(&beneficiary_pre_state, worklist, cond);
                        return Ok(StepOutcome::Forked);
                    }
                    address
                } else {
                    return Err(SymbolicError::Unsupported("symbolic SELFDESTRUCT beneficiary"));
                };
                let address = state.address;
                if beneficiary != address && state.observes_transfer_logs(executor) {
                    let balance = state.balance(&mut self.cx, executor, address)?;
                    let balance = state.moved_value(&mut self.cx, address, beneficiary, balance);
                    if let Some(cond) = self.transfer_log_split(executor, state, &balance) {
                        self.fork_current_step_on_condition(&beneficiary_pre_state, worklist, cond);
                        return Ok(StepOutcome::Forked);
                    }
                    self.log_transfer(executor, state, address, beneficiary, balance)?;
                }
                if deletes {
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
            opcode::ADDRESS
            | opcode::CALLER
            | opcode::ORIGIN
            | opcode::CALLVALUE
            | opcode::CHAINID
            | opcode::BASEFEE
            | opcode::GASPRICE
            | opcode::TIMESTAMP
            | opcode::NUMBER
            | opcode::DIFFICULTY
            | opcode::GASLIMIT
            | opcode::BLOBBASEFEE
            | opcode::SLOTNUM => {
                let value = match op {
                    opcode::ADDRESS => &state.address_word,
                    opcode::CALLER => {
                        self.observe_caller(state);
                        &state.caller_word
                    }
                    opcode::ORIGIN => {
                        state.reads_origin = true;
                        self.observe_sender(state.origin());
                        state.origin()
                    }
                    opcode::CALLVALUE => &state.callvalue,
                    opcode::CHAINID => &state.block.chain_id,
                    opcode::BASEFEE => &state.block.basefee,
                    opcode::GASPRICE => &state.gas_price,
                    opcode::TIMESTAMP => &state.block.timestamp,
                    opcode::NUMBER => &state.block.number,
                    opcode::DIFFICULTY => &state.block.difficulty,
                    opcode::GASLIMIT => &state.block.gaslimit,
                    opcode::BLOBBASEFEE => &state.block.blob_basefee,
                    _ => &state.block.slot_num,
                }
                .clone();
                state.stack.push(value)?;
            }
            opcode::BLOBHASH if let Some(mode) = &mut self.equivalence => {
                mode.reads_blob_hashes = true;
                let index = state.stack.pop()?;
                let hash = if mode.unknown_transaction {
                    unknown_function_word(&mut self.cx, "blobhash", vec![index])
                } else {
                    SymExpr::zero(&mut self.cx)
                };
                state.stack.push(hash)?;
            }
            opcode::BLOBHASH => {
                if let Some(ctx) = &mut self.summary_extraction {
                    return Err(ctx.abort("BLOBHASH in callee summary"));
                }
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
            opcode::LOG0 | opcode::LOG1 | opcode::LOG2 | opcode::LOG3 | opcode::LOG4 => {
                if state.is_static {
                    return Ok(self.exceptional_halt(state));
                }
                let topics = (op - opcode::LOG0) as usize;
                if let Some(outcome) =
                    self.guard_stack_memory_range(executor, state, worklist, 0, 1)?
                {
                    return Ok(outcome);
                }
                let offset = state.stack.pop()?;
                self.ensure_gas_modeled(&offset)?;
                let size = state.stack.pop()?;
                self.ensure_gas_modeled(&size)?;
                let offset = state.memory_offset(offset);
                let (data_len, data) = match state.constrained_usize_checked(&mut self.cx, &size) {
                    Some(Ok(size)) => (
                        SymExpr::constant(&mut self.cx, U256::from(size)),
                        state.memory.read_bytes_offset(&mut self.cx, offset, size),
                    ),
                    Some(Err(_)) => return Ok(StepOutcome::Revert),
                    None if state.memory.has_symbolic_len_writes() => {
                        if !state.expected_emits.is_empty() || self.equivalence.is_some() {
                            return Err(SymbolicError::Unsupported(
                                "unbounded symbolic-length LOG data",
                            ));
                        }
                        let data = state.memory.read_bytes_symbolic_len(
                            &mut self.cx,
                            offset.word,
                            size.clone(),
                        );
                        (size, data)
                    }
                    None => {
                        let max_size =
                            self.calldata_size_bound(state, &size, "symbolic LOG size")?;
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
                let emitter = state.address_word.clone().address_operand(&mut self.cx);
                let mut log = SymbolicLog::new(log_topics, data_len, data, emitter);
                log.unknown_world =
                    self.equivalence.is_some().then(|| state.world.unknown_world(&mut self.cx));
                if let Some(trace) = &mut state.summary_trace {
                    trace.logs.push(log);
                    return Ok(StepOutcome::Continue);
                }
                return self.handle_log(executor, state, worklist, log);
            }
            _ => return Err(SymbolicError::UnsupportedOpcode(op)),
        };

        Ok(StepOutcome::Continue)
    }

    /// Jumps to `dest`, or returns the outcome that ends the step instead.
    fn jump(
        &mut self,
        state: &mut PathState,
        code: &SymCode,
        dest: SymExpr,
        unsupported: &'static str,
    ) -> Result<Option<StepOutcome>, SymbolicError> {
        let Some(dest) = self.resolve_jump_destination(state, code, dest, unsupported)? else {
            return Ok(Some(self.exceptional_halt(state)));
        };
        state.pc = dest;
        Ok(None)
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
                    branch.pc = target_pc;
                    valid_branches.push(branch);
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
            return Ok(Some(self.exceptional_halt(state)));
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

    /// Guards the return data range that the `RETURNDATACOPY` operands on the stack read.
    fn guard_returndata_copy_range(
        &mut self,
        memory_limit: u64,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
    ) -> Result<Option<StepOutcome>, SymbolicError> {
        let offset = &state.stack.peek(1)?.clone();
        let size = &state.stack.peek(2)?.clone();
        self.ensure_gas_modeled(offset)?;
        self.ensure_gas_modeled(size)?;
        // A size beyond the host word runs out of gas before the range is checked.
        if state.upper_bound_usize(&mut self.cx, size).is_none() {
            let size_fits = SymBoolExpr::cmp_word_const(
                &mut self.cx,
                SymCmpOp::Ule,
                size,
                U256::from(usize::MAX),
            );
            if let Some(outcome) =
                self.guard_memory_access(memory_limit, state, worklist, size_fits)?
            {
                return Ok(Some(outcome));
            }
        }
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
        let offset = state.memory_offset(offset);
        match state.constrained_usize_checked(&mut self.cx, &size) {
            Some(Ok(size)) => {
                if state.memory.has_symbolic_len_writes()
                    && size > self.config.max_calldata_bytes as usize
                {
                    let size_word = SymExpr::constant(&mut self.cx, U256::from(size));
                    state.return_data = state.memory.return_data_unbounded_symbolic(
                        &mut self.cx,
                        offset.word,
                        size_word,
                    );
                } else {
                    state.return_data = state.memory.return_data(&mut self.cx, offset, size);
                }
            }
            Some(Err(_)) => return Ok(StepOutcome::Revert),
            None if state.memory.has_symbolic_len_writes() => {
                if is_revert && state.call_depth == 0 {
                    return Err(SymbolicError::Unsupported("unbounded symbolic-length REVERT"));
                }
                state.return_data =
                    state.memory.return_data_unbounded_symbolic(&mut self.cx, offset.word, size);
            }
            None => {
                let reason =
                    if is_revert { "symbolic REVERT size" } else { "symbolic RETURN size" };
                let max_size = self.calldata_size_bound(state, &size, reason)?;
                state.return_data =
                    state.memory.return_data_symbolic_size(&mut self.cx, offset, size, max_size);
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
        // both its revert bytes and any pending assumption for the caller to handle. A storage
        // hook callback also keeps its revert bytes, and its assumption ends with it.
        let assumed = !state.frame.is_constructor
            && !state.frame.is_storage_hook
            && state.assume_no_revert_next_call.is_some();
        if assumed
            && let Some(assumption) = state.assume_no_revert_next_call.take()
            && self.assume_no_revert_matches(
                state,
                &assumption,
                assumption.reverted_by.as_ref().unwrap_or(&state.address_word),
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
        // Like Forge's `call_end` for the root call, a pending `vm.expectRevert` settles on the
        // root frame's revert, before the revert data is read as an assumption, a skip or a failed
        // assertion. A failed assertion that only set the fail slot fails the test first; one that
        // reverted is the revert the expectation catches.
        if !assumed && let Some(expected) = state.expected_revert.take() {
            if state.root_calldata.is_none() {
                self.settle_sequence_revert(executor, state, expected)?;
                return Ok(StepOutcome::Revert);
            }
            if state.assertion_failed && !executor.assertions_revert {
                return Ok(StepOutcome::Failure);
            }
            if !self.root_revert_matches(executor, state, &expected)? {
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
        // uncaught failure is classified from the expectation, not from the revert data. A caught
        // failure of a `vm.expectRevert` can also be the reason for this revert.
        if state.root_calldata.is_some() && state.expectation_failed() {
            return Ok(StepOutcome::Failure);
        }
        Ok(StepOutcome::Revert)
    }

    /// Registers the folded mapping preimages needed to compare `key`, which a frame with `code`
    /// accesses, with the storage written in `state`, only with writes to the storage of `account`
    /// when it is given: those of the constant slots that `key` or a later key may name, and that
    /// of a constant chain root two mapping levels shallower than a chain it is compared with, such
    /// as the folded `C = values[7][9]` of `values[7][9][id] = keccak(id . C)` against a write to
    /// `values[k1][k2][id]`.
    pub(super) fn resolve_folded_slot(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &PathState,
        code: &SymCode,
        account: Option<Address>,
        key: &SymExpr,
    ) {
        for key in self.selected_storage_keys(key) {
            self.resolve_selected_slot(executor, state, code, account, &key);
        }
    }

    /// Returns the keys that conditions select in `key`, as each may be a folded slot, such as
    /// that of `roles[ADMIN]` in `(flip ? roles[ADMIN] : roles[id]).member`.
    fn selected_storage_keys(&mut self, key: &SymExpr) -> Vec<SymExpr> {
        key.selected_storage_keys(&mut self.cx).unwrap_or_else(|| {
            self.defer_incomplete("folded mapping slot search incomplete");
            vec![key.clone()]
        })
    }

    fn resolve_selected_slot(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &PathState,
        code: &SymCode,
        account: Option<Address>,
        key: &SymExpr,
    ) {
        let storage = account.map(AccountStorage::Persistent);
        self.record_folded_access(executor, state, code, storage, key);
        if key.as_const().is_none() {
            let accounts = account.as_slice();
            let accounts = if accounts.is_empty() { &executor.account_addresses } else { accounts };
            for &account in accounts {
                self.folded_slots.record_stored_entries(
                    &mut self.cx,
                    executor,
                    code,
                    account,
                    self.deadline,
                );
            }
        }
        // The storage cached from `setUp` treats a constant without a preimage as a possible alias
        // of every symbolic key, and a hook needs the mapping of the constant slot itself.
        let eager = self.config.storage_layout == SymbolicStorageLayout::ZeroInit
            || !state.mapping_storage_store_hooks.is_empty()
            || self.folded_slots.may_miss_alias(&self.cx);
        if !self.folded_slots.resolve_accessed(&mut self.cx, key, eager, self.deadline) {
            self.defer_incomplete("folded mapping slot search incomplete");
            return;
        }
        self.defer_missed_alias();
        if !self.folded_slots.has_three_level_mapping() {
            return;
        }
        let Some((root, depth)) = key.storage_mapping_root(&mut self.cx) else { return };
        // The search only finds roots folded from two mapping levels, as level-one roots are
        // registered up front, so only chains two levels apart can alias through one.
        let mut roots = Vec::new();
        for write in state.world.written_storage_keys(account) {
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

    /// Registers the preimages of the constant slots that the access of `code` to `key` in
    /// `storage` explains, see [`FoldedSlots::record_access`].
    pub(super) fn record_folded_access(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &PathState,
        code: &SymCode,
        storage: Option<AccountStorage>,
        key: &SymExpr,
    ) {
        // The storage of a symbolic address may turn out to be that of another account.
        let storage = storage.filter(|storage| {
            let account = match *storage {
                AccountStorage::Persistent(account) | AccountStorage::Transient(account) => account,
            };
            state.world.has_own_storage(account)
        });
        for key in self.selected_storage_keys(key) {
            self.folded_slots.record_access(
                &mut self.cx,
                executor,
                code,
                &state.memory,
                storage,
                &key,
                self.deadline,
            );
        }
    }

    /// Defers an incomplete result when a symbolic key may name a folded slot with an unknown key.
    pub(super) fn defer_missed_alias(&mut self) {
        if self.folded_slots.misses_alias(&mut self.cx, self.deadline) {
            self.defer_incomplete("folded mapping slot with an unknown key");
        }
    }

    /// Checks syntactically and from path-constraint facts whether `offset` is at or past the end
    /// of a source of at most `max_len` bytes whose length `len` builds.
    fn offset_past_end_fast(
        cx: &mut SymCx,
        state: &PathState,
        offset: &SymExpr,
        max_len: usize,
        len: impl FnOnce(&mut SymCx) -> SymExpr,
    ) -> bool {
        if offset.as_const().is_some_and(|offset| offset >= U256::from(max_len))
            || state.lower_bound_usize(offset) >= max_len
        {
            return true;
        }
        let len = len(cx);
        let past_end = SymBoolExpr::cmp(cx, SymCmpOp::Uge, offset.clone(), len);
        state.constrained_bool(cx, &past_end) == Some(true)
    }

    /// Returns the constant `offset` of a word that calldata of a symbolic size covers on this
    /// path, as solc checks before it loads an argument.
    fn covered_calldata_offset(&mut self, state: &PathState, offset: &SymExpr) -> Option<usize> {
        let size = state.calldata.size_word();
        if size.as_const().is_some() {
            return None;
        }
        let offset = usize::try_from(offset.as_const()?).ok()?;
        let end = offset.checked_add(32).filter(|end| *end <= state.calldata.max_len())?;
        self.proves_expr_at_least(state, &size, end).unwrap_or(false).then_some(offset)
    }

    /// Bounds the symbolic `size` of a copy from `offset` of a source of at most `max_len` bytes
    /// whose length `len` builds, or returns `None` when the copy only reads past the end, so it
    /// zero-fills.
    fn copy_size_bound(
        &mut self,
        state: &PathState,
        offset: &SymExpr,
        size: &SymExpr,
        max_len: usize,
        len: impl Fn(&mut SymCx) -> SymExpr,
        reason: &'static str,
    ) -> Result<Option<usize>, SymbolicError> {
        if Self::offset_past_end_fast(&mut self.cx, state, offset, max_len, &len) {
            return Ok(None);
        }
        match self.calldata_size_bound(state, size, reason) {
            Ok(max_size) => Ok(Some(max_size)),
            Err(SymbolicError::Unsupported(reason)) => {
                let end = len(&mut self.cx);
                if self.proves_offset_past_end(state, offset, end)? {
                    Ok(None)
                } else {
                    Err(SymbolicError::Unsupported(reason))
                }
            }
            Err(err) => Err(err),
        }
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
        let in_bounds = SymBoolExpr::cmp(&mut self.cx, SymCmpOp::Ult, offset.clone(), end);
        Ok(!self.is_sat_with_extra(state, in_bounds)?)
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

/// Returns whether memory expanded to cover `size` bytes at `offset` stays within `limit`.
fn expanded_memory_fits(offset: usize, size: usize, limit: u64) -> bool {
    offset
        .checked_add(size)
        .and_then(|end| end.checked_add(31))
        .and_then(|end| u64::try_from(end & !31usize).ok())
        .is_some_and(|end| end <= limit)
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
