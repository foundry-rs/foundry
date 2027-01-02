use foundry_cheatcodes_spec::Vm::{assumeCall, bound_0Call, bound_1Call, skip_0Call, skip_1Call};

use super::*;

impl SymbolicExecutor {
    /// Handles `vm.assume` in an invariant predicate, which must cover every reachable state.
    pub(super) fn handle_assume(
        &mut self,
        state: &mut PathState,
        condition_offset: usize,
    ) -> Result<CheatcodeOutcome, SymbolicError> {
        let cond = state.memory.load_word(&mut self.cx, condition_offset)?;
        let cond = cond.nonzero_bool(&mut self.cx);
        if cond.as_const() != Some(true) {
            // Restricting the input domain would hide rejected states, including when accepted
            // values remain on this same path.
            let rejected = cond.not(&mut self.cx);
            let (_, rejected_sat) = self.constraints_with_condition(state, rejected)?;
            if rejected_sat {
                return Err(SymbolicError::Unsupported(
                    "vm.assume may reject an invariant predicate",
                ));
            }
        }
        Ok(CheatcodeOutcome::Continue(Vec::new()))
    }

    /// Forks `vm.assume` and `vm.skip` as Forge runs them: the accepted branch continues, and the
    /// rejected branch reverts the cheatcode call, so a caller can catch the revert and the run
    /// is discarded or skipped only when it reaches the top frame.
    #[expect(clippy::too_many_arguments)]
    pub(super) fn branch_assume_cheatcode_if_needed(
        &mut self,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        selector: [u8; 4],
        input: Option<&SymMemory>,
        in_offset: usize,
        out_offset: SymExpr,
        out_size: &BoundedCopySize,
    ) -> Result<Option<StepOutcome>, SymbolicError> {
        let skip = matches!(selector, skip_0Call::SELECTOR | skip_1Call::SELECTOR);
        if !skip && (selector != assumeCall::SELECTOR || state.invariant_predicate) {
            return Ok(None);
        }
        let memory = input.unwrap_or(&state.memory);
        let cond = memory.load_word(&mut self.cx, in_offset + 4)?;
        let cond = cond.nonzero_bool(&mut self.cx);
        let accepted = if skip { cond.not(&mut self.cx) } else { cond };
        let mut skip_payload = None;
        let revert_data = if !skip {
            SymReturnData::from_concrete_bytes(&mut self.cx, MAGIC_ASSUME.to_vec())
        } else if state.call_depth == 0 {
            let mut payload = MAGIC_SKIP.to_vec();
            if selector == skip_1Call::SELECTOR {
                let reason = read_abi_string_arg(
                    &mut self.cx,
                    memory,
                    in_offset + 4,
                    1,
                    "symbolic vm.skip reason",
                )?;
                payload.extend_from_slice(reason.as_bytes());
            }
            skip_payload = Some(payload.clone());
            SymReturnData::from_concrete_bytes(&mut self.cx, payload)
        } else {
            error_string_return_data(&mut self.cx, "vm.skip: `skip` can only be used at test level")
        };
        let return_data = SymReturnData::empty(&mut self.cx);
        match accepted.as_const() {
            Some(true) => {
                complete_cheatcode_call(&mut self.cx, state, out_offset, out_size, return_data)?;
            }
            Some(false) => {
                state.skip_payloads.extend(skip_payload);
                revert_cheatcode_call(&mut self.cx, state, out_offset, out_size, revert_data)?;
            }
            None => {
                let (accepted_seed_models, rejected_seed_models) =
                    state.split_corpus_seed_models(&accepted);
                let mut accepted_state = state.clone();
                accepted_state.constraints.push(accepted.clone());
                accepted_state.set_corpus_seed_models(accepted_seed_models);
                accepted_state.defer_feasibility_check();
                complete_cheatcode_call(
                    &mut self.cx,
                    &mut accepted_state,
                    out_offset.clone(),
                    out_size,
                    return_data,
                )?;
                worklist.push_back(accepted_state);
                // The rejected branch runs in place: an uncaught revert discards it without a
                // solver query, and an uncaught skip is checked only when no path succeeds. A
                // caught one is checked before it calls out or completes.
                state.constraints.push(accepted.not(&mut self.cx));
                state.set_corpus_seed_models(rejected_seed_models);
                state.defer_feasibility_check();
                state.skip_payloads.extend(skip_payload);
                revert_cheatcode_call(&mut self.cx, state, out_offset, out_size, revert_data)?;
            }
        }
        Ok(Some(StepOutcome::Continue))
    }

    pub(super) fn solver_upper_bound_usize(
        &mut self,
        state: &PathState,
        expr: &SymExpr,
        max: usize,
        reason: &'static str,
    ) -> Result<usize, SymbolicError> {
        if let Some(bound) =
            state.upper_bound_usize(&mut self.cx, expr).filter(|bound| *bound <= max)
        {
            return Ok(bound);
        }
        if self.may_exceed(state, expr, max)? {
            return Err(SymbolicError::Unsupported(reason));
        }

        let mut low = 0usize;
        let mut high = max;
        while low < high {
            let mid = low + (high - low) / 2;
            if self.may_exceed(state, expr, mid)? {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        Ok(low)
    }

    /// Bounds the symbolic `size` of a memory or copy range by the configured calldata limit.
    pub(super) fn calldata_size_bound(
        &mut self,
        state: &PathState,
        size: &SymExpr,
        reason: &'static str,
    ) -> Result<usize, SymbolicError> {
        self.solver_upper_bound_usize(state, size, self.config.max_calldata_bytes as usize, reason)
    }

    /// Returns whether `expr > bound` is feasible on `state`.
    fn may_exceed(
        &mut self,
        state: &PathState,
        expr: &SymExpr,
        bound: usize,
    ) -> Result<bool, SymbolicError> {
        let above =
            SymBoolExpr::cmp_word_const(&mut self.cx, SymCmpOp::Ugt, expr, U256::from(bound));
        self.is_sat_with_extra(state, above)
    }

    /// Returns whether `state`'s constraints and `condition` are satisfiable together.
    pub(super) fn is_sat_with_extra(
        &mut self,
        state: &PathState,
        condition: SymBoolExpr,
    ) -> Result<bool, SymbolicError> {
        let mut constraints = state.constraints.clone();
        constraints.push(condition);
        self.is_sat_with_state(state, &constraints)
    }

    /// Proves that every feasible value is at least `min` without restricting the path.
    pub(super) fn proves_expr_at_least(
        &mut self,
        state: &PathState,
        expr: &SymExpr,
        min: usize,
    ) -> Result<bool, SymbolicError> {
        if state.lower_bound_usize(expr) >= min {
            return Ok(true);
        }

        let below_min =
            SymBoolExpr::cmp_word_const(&mut self.cx, SymCmpOp::Ult, expr, U256::from(min));
        Ok(!self.is_sat_with_extra(state, below_min)?)
    }

    /// Resolves a path-constant word and proves that no alternate value is feasible.
    pub(super) fn constrained_word_with_solver(
        &mut self,
        state: &PathState,
        expr: &SymExpr,
    ) -> Result<Option<U256>, SymbolicError> {
        if let Some(value) = state.constrained_word(&mut self.cx, expr) {
            return Ok(Some(value));
        }
        self.ensure_gas_modeled(expr)?;

        let replayable_storage = state.world.replay_storage_symbols();
        let model = self.solver.model_with_replayable_storage(
            &mut self.cx,
            &state.constraints,
            &replayable_storage,
        )?;
        let value = expr.eval_model(&model)?;
        let differs = SymBoolExpr::eq_word_const(&mut self.cx, expr, value).not(&mut self.cx);
        Ok((!self.is_sat_with_extra(state, differs)?).then_some(value))
    }

    /// Returns the account the path constraints fix the address word `expr` to, so a call or
    /// account read through it sees that account. A word whose alias holds state stands for the
    /// account and stays symbolic, as does a word another stateful alias may name, which only the
    /// symbolic read sees; that read is unsupported when the word's own alias would hide the
    /// account. So is one of an address that holds the state of a symbolic one. A word that names a
    /// contract created at a symbolic address becomes that address. Outside equivalence mode, a
    /// cheatcode address still has to be named concretely.
    pub(super) fn fixed_address_word(
        &mut self,
        state: &PathState,
        expr: SymExpr,
    ) -> Result<SymExpr, SymbolicError> {
        let expr = expr.address_operand(&mut self.cx);
        if let Some(created) = state.created_contract_word(&mut self.cx, &expr) {
            return Ok(created);
        }
        if state.world.alias_holds_state(&expr) {
            return Ok(expr);
        }
        let Some(value) = state.constrained_word(&mut self.cx, &expr) else { return Ok(expr) };
        // Only the low 160 bits name the account.
        let address = word_to_address(value);
        ensure_no_representative(address)?;
        if expr.as_const().is_some() {
            return Ok(expr);
        }
        let value = address_word(address);
        if self.equivalence.is_none()
            && [CHEATCODE_ADDRESS, SYMBOLIC_VM_COMPAT_ADDRESS].contains(&address)
        {
            return Ok(expr);
        }
        let names_address = state
            .world
            .stateful_aliases_unguarded_against(address)
            .cloned()
            .map(|other| {
                let other = other.address_operand(&mut self.cx);
                SymBoolExpr::eq_word_const(&mut self.cx, &other, value)
            })
            .collect();
        let names_address = SymBoolExpr::or(&mut self.cx, names_address);
        if self.constraints_for_condition(state, names_address)?.is_none() {
            return Ok(SymExpr::constant(&mut self.cx, value));
        }
        if state.world.resolve_address(&expr).is_some() {
            return Err(SymbolicError::Unsupported(
                "symbolic address fixed to an account whose state another symbolic address may \
                 hold",
            ));
        }
        Ok(expr)
    }

    /// Fails if the path fixes the address word `expr` to an address that holds the state of a
    /// symbolic one, since the program means another account there.
    pub(super) fn ensure_word_names_no_representative(
        &mut self,
        state: &PathState,
        expr: SymExpr,
    ) -> Result<(), SymbolicError> {
        let expr = expr.address_operand(&mut self.cx);
        match state.constrained_word(&mut self.cx, &expr) {
            Some(value) => ensure_no_representative(word_to_address(value)),
            None => Ok(()),
        }
    }

    /// Rejects symbolic integer bit widths outside the EVM word size.
    pub(super) fn validate_symbolic_integer_bits(
        bits: U256,
        context: &'static str,
    ) -> Result<(), SymbolicError> {
        if bits <= U256::from(256) { Ok(()) } else { Err(SymbolicError::Unsupported(context)) }
    }

    /// Handles `vm.bound` for unsigned or signed (`int256`) ranges.
    ///
    /// Like Forge, a value outside the range reverts the cheatcode call. When the path allows
    /// both, the revert runs on its own branch.
    pub(super) fn bound_cheatcode_if_needed(
        &mut self,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        selector: [u8; 4],
        in_offset: usize,
        out_offset: SymExpr,
        out_size: &BoundedCopySize,
    ) -> Result<Option<StepOutcome>, SymbolicError> {
        let signed = match selector {
            bound_0Call::SELECTOR => false,
            bound_1Call::SELECTOR => true,
            _ => return Ok(None),
        };
        let args_offset = in_offset + 4;
        let value = read_abi_word_arg(&mut self.cx, &state.memory, args_offset, 0)?;
        let min = read_abi_word_arg(&mut self.cx, &state.memory, args_offset, 1)?;
        let max = read_abi_word_arg(&mut self.cx, &state.memory, args_offset, 2)?;
        let (Some(min_word), Some(max_word)) = (
            state.constrained_word(&mut self.cx, &min),
            state.constrained_word(&mut self.cx, &max),
        ) else {
            return Err(SymbolicError::Unsupported("symbolic vm.bound range"));
        };
        let ordered = if signed {
            I256::from_raw(min_word) < I256::from_raw(max_word)
        } else {
            min_word < max_word
        };

        // Signed bounds are expressed as `!(x < min) && !(x > max)`.
        let range_conditions = |cx: &mut SymCx, word: &SymExpr, as_consts: bool| {
            let cmp = |cx: &mut SymCx, op, bound| {
                if as_consts {
                    SymBoolExpr::cmp_word_const(cx, op, word, bound)
                } else {
                    let bound = SymExpr::constant(cx, bound);
                    SymBoolExpr::cmp_word_expr(cx, op, word, bound)
                }
            };
            if signed {
                let below_min = cmp(cx, SymCmpOp::Slt, min_word).not(cx);
                let above_max = cmp(cx, SymCmpOp::Sgt, max_word).not(cx);
                [below_min, above_max]
            } else {
                [cmp(cx, SymCmpOp::Uge, min_word), cmp(cx, SymCmpOp::Ule, max_word)]
            }
        };
        let out_of_range = if ordered {
            let in_range = range_conditions(&mut self.cx, &value, false);
            SymBoolExpr::and(&mut self.cx, in_range.into()).not(&mut self.cx)
        } else {
            SymBoolExpr::constant(&mut self.cx, true)
        };
        if self.fork_cheatcode_revert(
            state,
            worklist,
            out_of_range,
            &out_offset,
            out_size,
            |this, reverted| {
                Ok(this.bound_revert_data(reverted, &value, min_word, max_word, signed))
            },
        )? {
            return Ok(Some(StepOutcome::Continue));
        }

        let bounded =
            state.fresh_word(&mut self.cx, if signed { "vmBoundInt" } else { "vmBoundUint" });
        state.constraints.extend(range_conditions(&mut self.cx, &bounded, true));
        let same_value = SymBoolExpr::eq(&mut self.cx, bounded.clone(), value);
        state.constraints.push(same_value.not(&mut self.cx));
        let return_data = SymReturnData::from_words(&mut self.cx, vec![bounded]);
        complete_cheatcode_call(&mut self.cx, state, out_offset, out_size, return_data)?;
        Ok(Some(StepOutcome::Continue))
    }

    fn bound_revert_data(
        &mut self,
        state: &PathState,
        value: &SymExpr,
        min: U256,
        max: U256,
        signed: bool,
    ) -> SymReturnData {
        let Some(value) = state.constrained_word(&mut self.cx, value) else {
            // A caught revert may inspect its bytes. The payload depends on the symbolic value,
            // so a placeholder must not turn this path into a proof.
            self.defer_incomplete("symbolic vm.bound revert payload");
            return error_string_return_data(
                &mut self.cx,
                "vm.bound: cannot bound symbolic value in range",
            );
        };
        let message = if signed {
            format!(
                "vm.bound: cannot bound {} in [{}, {}] range",
                I256::from_raw(value),
                I256::from_raw(min),
                I256::from_raw(max)
            )
        } else {
            format!("vm.bound: cannot bound {value} in [{min}, {max}] range")
        };
        error_string_return_data(&mut self.cx, &message)
    }
}
