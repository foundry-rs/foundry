//! Merging of pure branch diamonds at a symbolic `JUMPI`.
//!
//! Compilers lower short-circuit operators and ternaries such as `a != 0 && a <= b` or
//! `c ? x : y` into a `JUMPI` whose two arms only compute stack words before they meet again.
//! Forking on each of them multiplies the path count, so when both arms touch nothing but the
//! stack and the program counter until they reach a common `JUMPDEST`, the path continues there
//! once, and each stack word the arms disagree on selects the taken arm's word when the branch
//! condition holds and the fall-through arm's word otherwise. For every model the merged path is
//! the forked path the condition selects, so merging neither adds nor drops behaviors.

use super::*;

/// Maximum number of instructions run in each arm while looking for the join.
const MAX_MERGE_ARM_STEPS: usize = 32;

/// Maximum number of stack words the arms may disagree on at the join.
const MAX_MERGED_WORDS: usize = 8;

/// A `JUMPDEST` an arm reached, with its stack there and the instructions it ran to get there.
struct ArmJumpdest {
    pc: usize,
    stack: SymStack,
    steps: usize,
    reads_origin: bool,
    /// The arms of the `JUMPI`s it ran to get there.
    branch_arms: BranchArms,
}

impl SymbolicExecutor {
    /// Merges the arms of a symbolic `JUMPI` whose fall-through arm starts at `state.pc` and whose
    /// taken arm, chosen when `taken` holds, starts at the forward `dest`, and returns whether it
    /// did. A merged path continues at the join; otherwise the state is left as it was.
    ///
    /// The caller must only ask while no branch target is pending, so the comparisons the arms
    /// run add no constraint.
    pub(super) fn try_merge_jumpi_diamond(
        &mut self,
        executor: &ExecutorView<'_>,
        code: &SymCode,
        state: &mut PathState,
        used_paths: usize,
        taken: &SymBoolExpr,
        dest: usize,
    ) -> bool {
        let fallthrough = state.pc;
        let stack = state.stack.clone();
        let return_data = state.return_data.clone();
        let constraints = state.constraints.len();
        let reads_origin = state.reads_origin;
        // The arms may run code that the path never reaches, such as the code behind a loop that it
        // stays in, so its own record of branches does not count them.
        let loops = std::mem::take(&mut state.loops);
        // Nor do the loop headers that an arm reaches: behind a loop, a second call of the same
        // helper would replace the snapshot of the loop that the path is still in.
        let loop_header_snapshots = std::mem::take(&mut state.loop_header_snapshots);

        let mut fallthrough_jumpdests = Vec::new();
        self.run_pure_arm(executor, code, state, used_paths, |jumpdest| {
            fallthrough_jumpdests.push(jumpdest);
            false
        });
        state.stack = stack.clone();
        state.pc = dest;
        state.reads_origin = reads_origin;
        let mut tried = std::mem::take(&mut state.loops).arms;
        let mut join = None;
        self.run_pure_arm(executor, code, state, used_paths, |jumpdest| {
            join = fallthrough_jumpdests
                .iter()
                .position(|other| {
                    other.pc == jumpdest.pc && other.stack.len() == jumpdest.stack.len()
                })
                .map(|index| (jumpdest, index));
            join.is_some()
        });

        // The arms only ran stack opcodes, which leave the constraints alone; a failed step may
        // have cleared the return data or flipped `reads_origin`.
        let pure = state.constraints.len() == constraints;
        state.constraints.truncate(constraints);
        state.return_data = return_data;
        state.reads_origin = reads_origin;
        tried.extend(&std::mem::replace(&mut state.loops, loops).arms);
        state.loops.tried_arms.extend(&tried);
        state.loop_header_snapshots = loop_header_snapshots;
        state.stack = stack;
        state.pc = fallthrough;
        let Some((mut taken_arm, index)) = join.filter(|_| pure) else { return false };
        let mut fallthrough_arm = fallthrough_jumpdests.swap_remove(index);
        let Some((merged, merged_words)) =
            self.merge_arm_stacks(state, taken, &taken_arm.stack, &fallthrough_arm.stack)
        else {
            return false;
        };

        trace!(join = taken_arm.pc, merged_words, "JUMPI merged pure diamond");
        let not_taken = taken.clone().not(&mut self.cx);
        state.merged_conditions.extend([taken.clone(), not_taken.clone()]);
        if self.config.loop_bound.is_some() {
            for (jumped, condition, arm) in
                [(true, taken.clone(), &mut taken_arm), (false, not_taken, &mut fallthrough_arm)]
            {
                let mut arms = std::mem::take(&mut arm.branch_arms);
                arms.take(state.depth, state.branch_arm(code, jumped), dest);
                state.loops.merged_arms.push(Arc::new(MergedArm { condition, arms }));
            }
        }
        state.stack = merged;
        state.pc = taken_arm.pc;
        state.reads_origin = fallthrough_arm.reads_origin || taken_arm.reads_origin;
        // Either forked path would have run its arm's instructions, so the depth limit still
        // counts the longer arm.
        state.depth = state.depth.saturating_add(taken_arm.steps.max(fallthrough_arm.steps));
        true
    }

    /// Runs one arm of a diamond from `state.pc` while it only runs stack opcodes and jumps it can
    /// follow without forking, and passes each `JUMPDEST` it reaches to `on_jumpdest` before
    /// running it, stopping when `on_jumpdest` returns `true`.
    fn run_pure_arm(
        &mut self,
        executor: &ExecutorView<'_>,
        code: &SymCode,
        state: &mut PathState,
        used_paths: usize,
        mut on_jumpdest: impl FnMut(ArmJumpdest) -> bool,
    ) {
        for steps in 0..=MAX_MERGE_ARM_STEPS {
            let Ok(GuardedOpcode::Concrete(op)) = code.guarded_opcode(&mut self.cx, state.pc)
            else {
                return;
            };
            if op == opcode::JUMPDEST
                && on_jumpdest(ArmJumpdest {
                    pc: state.pc,
                    stack: state.stack.clone(),
                    steps,
                    reads_origin: state.reads_origin,
                    branch_arms: state.loops.arms.clone(),
                })
            {
                return;
            }
            if steps == MAX_MERGE_ARM_STEPS || !self.arm_can_run(state, op) {
                return;
            }
            let mut forks = VecDeque::new();
            match self.step(executor, code, state, &mut forks, used_paths, op) {
                Ok(StepOutcome::Continue) if forks.is_empty() => {}
                _ => return,
            }
        }
    }

    /// Returns whether an arm can run `op` at `state.pc` without forking or touching more than
    /// the stack and the program counter.
    fn arm_can_run(&self, state: &PathState, op: u8) -> bool {
        // A jump only moves the program counter when its destination is constant. A backward one
        // may close a loop, so it is only followed when no loop bound counts back-edges per path.
        let follows = |dest: &SymExpr| {
            dest.as_const()
                .is_some_and(|dest| self.config.loop_bound.is_none() || dest > U256::from(state.pc))
        };
        match op {
            opcode::JUMP => state.stack.peek(0).is_ok_and(follows),
            // Internal helpers such as `SafeCast` range checks branch on conditions that are
            // often constant, such as a check of a concrete block timestamp.
            opcode::JUMPI => state.stack.peek(1).is_ok_and(|cond| {
                cond.as_const()
                    .is_some_and(|cond| cond.is_zero() || state.stack.peek(0).is_ok_and(follows))
            }),
            _ => is_pure_stack_opcode(op),
        }
    }

    /// Returns the stack whose words select `taken_stack` when `taken` holds and
    /// `fallthrough_stack` otherwise, with the number of words that differ, or `None` when
    /// forking is likely to be cheaper for the rest of the path.
    fn merge_arm_stacks(
        &mut self,
        state: &PathState,
        taken: &SymBoolExpr,
        taken_stack: &SymStack,
        fallthrough_stack: &SymStack,
    ) -> Option<(SymStack, usize)> {
        if taken.visit_bool(is_decided_by_forking) || taken.equates_var_with_nonzero_const() {
            return None;
        }
        let mut merged = SymStack::default();
        let mut merged_words = 0;
        for (taken_word, fallthrough_word) in taken_stack.iter().zip(fallthrough_stack.iter()) {
            if taken_word == fallthrough_word {
                merged.push(taken_word.clone()).ok()?;
                continue;
            }
            merged_words += 1;
            // Two concrete arms, such as distinct return addresses, allocation sizes, or `0`/`1`
            // flags, keep forking so later code sees constants directly. A single concrete arm,
            // such as `effect <= timepoint ? (valueAfter, 0, 0) : (valueBefore, valueAfter,
            // effect)`, still merges and is split on demand if it reaches an operand that needs a
            // concrete value.
            if merged_words > MAX_MERGED_WORDS
                || [taken_word, fallthrough_word]
                    .into_iter()
                    .any(|word| word.visit_bool(is_decided_by_forking))
                || (state.constrained_word(&mut self.cx, taken_word).is_some()
                    && state.constrained_word(&mut self.cx, fallthrough_word).is_some())
            {
                return None;
            }
            let word = if let Some(taken_value) = taken_word.bool_word_condition()
                && let Some(fallthrough_value) = fallthrough_word.bool_word_condition()
            {
                if [&taken_value, &fallthrough_value]
                    .into_iter()
                    .any(SymBoolExpr::equates_var_with_nonzero_const)
                {
                    return None;
                }
                let condition = self.merge_bools(taken, taken_value, fallthrough_value);
                SymExpr::bool_word(&mut self.cx, condition)
            } else {
                let not_taken = taken.clone().not(&mut self.cx);
                // As in `merge_bools`, an arm may still hold the branch condition.
                let mut fix = |word: &SymExpr, holds: &SymBoolExpr, fails: &SymBoolExpr| match word
                    .bool_word_condition()
                {
                    Some(value) if value == *holds => SymExpr::one(&mut self.cx),
                    Some(value) if value == *fails => SymExpr::zero(&mut self.cx),
                    _ => word.clone(),
                };
                let taken_word = fix(taken_word, taken, &not_taken);
                let fallthrough_word = fix(fallthrough_word, &not_taken, taken);
                SymExpr::ite(&mut self.cx, taken.clone(), taken_word, fallthrough_word)
            };
            // A merged word refers to both arms, so merging in a loop can double its size as a
            // tree on every iteration, which the passes that walk it occurrence by occurrence pay.
            if !word.fits_unfolded_rewrite_size() {
                return None;
            }
            merged.push(word).ok()?;
        }
        Some((merged, merged_words))
    }

    /// Returns the condition that is `taken_value` when `taken` holds and `fallthrough_value`
    /// otherwise, built from conjunctions that the constraint passes split into facts.
    fn merge_bools(
        &mut self,
        taken: &SymBoolExpr,
        taken_value: SymBoolExpr,
        fallthrough_value: SymBoolExpr,
    ) -> SymBoolExpr {
        let not_taken = taken.clone().not(&mut self.cx);
        // An arm often still holds the branch condition, which is fixed on that arm.
        let mut fix = |value: SymBoolExpr, holds: &SymBoolExpr, fails: &SymBoolExpr| {
            if value == *holds {
                SymBoolExpr::constant(&mut self.cx, true)
            } else if value == *fails {
                SymBoolExpr::constant(&mut self.cx, false)
            } else {
                value
            }
        };
        let taken_value = fix(taken_value, taken, &not_taken);
        let fallthrough_value = fix(fallthrough_value, &not_taken, taken);
        match (taken_value.as_const(), fallthrough_value.as_const()) {
            // `c ? true : b => c || b`.
            (Some(true), _) => {
                SymBoolExpr::or(&mut self.cx, vec![taken.clone(), fallthrough_value])
            }
            // `c ? false : b => !c && b`.
            (Some(false), _) => SymBoolExpr::and(&mut self.cx, vec![not_taken, fallthrough_value]),
            // `c ? a : true => !c || a`.
            (_, Some(true)) => SymBoolExpr::or(&mut self.cx, vec![not_taken, taken_value]),
            // `c ? a : false => c && a`.
            (_, Some(false)) => SymBoolExpr::and(&mut self.cx, vec![taken.clone(), taken_value]),
            // `c ? a : b => (c && a) || (!c && b)`.
            (None, None) => {
                let taken_case = SymBoolExpr::and(&mut self.cx, vec![taken.clone(), taken_value]);
                let fallthrough_case =
                    SymBoolExpr::and(&mut self.cx, vec![not_taken, fallthrough_value]);
                SymBoolExpr::or(&mut self.cx, vec![taken_case, fallthrough_case])
            }
        }
    }

    /// Forks the current opcode step on an `Ite` condition when a concrete-requiring operand
    /// (such as a `BLOBHASH` index, jump destination, storage key, or memory offset/size) reduces
    /// to constant arms under the current path constraints, or on whether a CALL or CREATE sends
    /// ether, see [`Self::transfer_log_split`], or a LOG is recorded, see
    /// [`Self::recorded_log_split`].
    ///
    /// Both branches rewind `pc` and `depth` by one to re-run `op` under the added condition.
    pub(super) fn split_concrete_ite_operands(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &PathState,
        worklist: &mut VecDeque<PathState>,
        op: u8,
    ) -> bool {
        let cond = match op {
            opcode::JUMP
            | opcode::BLOBHASH
            | opcode::SLOAD
            | opcode::TLOAD
            | opcode::MLOAD
            | opcode::MSTORE
            | opcode::MSTORE8
            | opcode::CALLDATALOAD
            | opcode::BLOCKHASH => self.stack_concrete_ite_split(state, 0, false),
            opcode::SSTORE | opcode::TSTORE if !state.is_static => {
                self.stack_concrete_ite_split(state, 0, false)
            }
            opcode::SELFDESTRUCT if !state.is_static => {
                self.stack_concrete_ite_split(state, 0, true)
            }
            opcode::BALANCE | opcode::EXTCODESIZE | opcode::EXTCODEHASH => {
                self.stack_concrete_ite_split(state, 0, true)
            }
            opcode::JUMPI => self.stack_ite_split_unless_zero(state, 1, &[0]),
            opcode::KECCAK256 | opcode::RETURN | opcode::REVERT => {
                self.stack_range_ite_split(state, 1, &[0])
            }
            opcode::LOG0..=opcode::LOG4 if !state.is_static => self
                .stack_range_ite_split(state, 1, &[0])
                .or_else(|| self.recorded_log_split(state, op)),
            opcode::MCOPY | opcode::CALLDATACOPY | opcode::CODECOPY | opcode::RETURNDATACOPY => {
                self.stack_range_ite_split(state, 2, &[0, 1])
            }
            opcode::EXTCODECOPY => self
                .stack_concrete_ite_split(state, 0, true)
                .or_else(|| self.stack_range_ite_split(state, 3, &[1, 2])),
            opcode::CREATE | opcode::CREATE2 if !state.is_static => self
                .stack_range_ite_split(state, 2, &[1])
                .or_else(|| self.transfer_log_split(executor, state, state.stack.peek(0).ok()?)),
            opcode::CALL | opcode::CALLCODE => self
                .stack_concrete_ite_split(state, 1, true)
                .or_else(|| {
                    self.targets_cheatcode(state)
                        .then(|| self.stack_concrete_ite_split(state, 2, false))
                        .flatten()
                })
                .or_else(|| self.stack_range_ite_split(state, 4, &[3]))
                .or_else(|| self.stack_range_ite_split(state, 6, &[5]))
                .or_else(|| self.transfer_log_split(executor, state, state.stack.peek(2).ok()?)),
            opcode::DELEGATECALL | opcode::STATICCALL => self
                .stack_concrete_ite_split(state, 1, true)
                .or_else(|| self.stack_range_ite_split(state, 3, &[2]))
                .or_else(|| self.stack_range_ite_split(state, 5, &[4])),
            _ => None,
        };
        let Some(cond) = cond else { return false };
        self.fork_current_step_on_condition(state, worklist, cond);
        true
    }

    /// Scans the 32-byte ABI words of a failed cheatcode call's input for an `Ite` whose arms
    /// reduce to constants under `state.constraints`. Used as a fallback when a cheatcode handler
    /// rejects an argument via `as_const_or` rather than `constrained_word`.
    pub(super) fn split_call_input_ite_word(
        &mut self,
        state: &PathState,
        in_offset: &SymExpr,
        in_size: &BoundedCopySize,
    ) -> Option<SymBoolExpr> {
        let in_offset = state.constrained_usize(&mut self.cx, in_offset)?;
        let (_, in_size, _) = in_size.parts(&mut self.cx);
        let mut offset = in_offset.checked_add(4)?;
        let end = in_offset.checked_add(in_size)?;
        while offset.checked_add(32).is_some_and(|word_end| word_end <= end) {
            if let Ok(word) = state.memory.load_word(&mut self.cx, offset)
                && state.constrained_word(&mut self.cx, &word).is_none()
                && let Some(cond) = state.concrete_ite_split(&mut self.cx, &word)
            {
                return Some(cond);
            }
            offset += 32;
        }
        None
    }

    /// Splits `value` on being zero where the path observes the log of its transfer, which only a
    /// nonzero value emits. An equivalence check needs no split, see [`Self::logs_mismatch`].
    pub(super) fn transfer_log_split(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &PathState,
        value: &SymExpr,
    ) -> Option<SymBoolExpr> {
        if self.equivalence.is_some() || !state.observes_transfer_logs(executor) {
            return None;
        }
        let no_ether = SymBoolExpr::eq_word_const(&mut self.cx, value, U256::ZERO);
        state.constrained_bool(&mut self.cx, &no_ether).is_none().then_some(no_ether)
    }

    /// Splits on whether `vm.recordLogs` records the log that the `LOG` opcode `op` emits.
    fn recorded_log_split(&mut self, state: &PathState, op: u8) -> Option<SymBoolExpr> {
        let topic = if op == opcode::LOG0 { None } else { Some(state.stack.peek(2).ok()?) };
        let emitter = state.address_word.clone().address_operand(&mut self.cx);
        let recorded = state.records_log_condition(&mut self.cx, &emitter, topic);
        state.constrained_bool(&mut self.cx, &recorded).is_none().then_some(recorded)
    }

    fn stack_concrete_ite_split(
        &mut self,
        state: &PathState,
        idx: usize,
        mask_address: bool,
    ) -> Option<SymBoolExpr> {
        let word = state.stack.peek(idx).ok()?;
        let word =
            if mask_address { word.clone().address_operand(&mut self.cx) } else { word.clone() };
        if state.constrained_word(&mut self.cx, &word).is_some() {
            return None;
        }
        state.concrete_ite_split(&mut self.cx, &word)
    }

    /// Splits the first stack word at `offsets` that needs it, unless the stack word at `guard`,
    /// such as the size of a memory range, is zero.
    fn stack_ite_split_unless_zero(
        &mut self,
        state: &PathState,
        guard: usize,
        offsets: &[usize],
    ) -> Option<SymBoolExpr> {
        if self.stack_word_is_zero(state, guard) {
            return None;
        }
        offsets.iter().find_map(|&idx| self.stack_concrete_ite_split(state, idx, false))
    }

    /// Splits the size word at `size` of a memory range, or else one of its `offsets`.
    fn stack_range_ite_split(
        &mut self,
        state: &PathState,
        size: usize,
        offsets: &[usize],
    ) -> Option<SymBoolExpr> {
        self.stack_concrete_ite_split(state, size, false)
            .or_else(|| self.stack_ite_split_unless_zero(state, size, offsets))
    }

    fn stack_word_is_zero(&mut self, state: &PathState, idx: usize) -> bool {
        state
            .stack
            .peek(idx)
            .ok()
            .and_then(|word| state.constrained_word(&mut self.cx, word))
            .is_some_and(|value| value.is_zero())
    }

    /// Forks the current step, which began at `start` and uses `parts` of the account at `word`, on
    /// [`PathState::late_state_condition`]. Returns whether it forked.
    pub(super) fn fork_on_late_state(
        &mut self,
        executor: &ExecutorView<'_>,
        start: &PathState,
        worklist: &mut VecDeque<PathState>,
        word: &SymExpr,
        parts: &[AccountPart],
    ) -> bool {
        let Some(named) = start.late_state_condition(&mut self.cx, executor, word, parts) else {
            return false;
        };
        self.fork_current_step_on_condition(start, worklist, named);
        true
    }

    /// Like [`Self::fork_on_late_state`], but records the condition for the split on which the
    /// current cheatcode call forks. Returns whether it did.
    pub(super) fn record_late_state_split(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &PathState,
        word: &SymExpr,
        parts: &[AccountPart],
    ) -> bool {
        let Some(named) = state.late_state_condition(&mut self.cx, executor, word, parts) else {
            return false;
        };
        self.cx.record_concrete_ite_split(named);
        true
    }

    pub(super) fn fork_current_step_on_condition(
        &mut self,
        state: &PathState,
        worklist: &mut VecDeque<PathState>,
        cond: SymBoolExpr,
    ) {
        let not_cond = cond.clone().not(&mut self.cx);
        let (true_seed_models, false_seed_models) = state.split_corpus_seed_models(&cond);
        for (cond, seed_models) in [(cond, true_seed_models), (not_cond, false_seed_models)] {
            let mut forked = rerun_current_step(state);
            forked.constraints.push(cond);
            forked.set_corpus_seed_models(seed_models);
            forked.defer_feasibility_check();
            worklist.push_back(forked);
        }
    }

    /// Forks the current opcode step in one multi-way fan-out across every undecided existing
    /// symbolic address alias (`addr == existing_i` for each `i`, plus one
    /// all-distinct leaf `addr != existing_0 && ... && addr != existing_{m-1}`).
    pub(super) fn fork_current_step_on_address_aliases(
        &mut self,
        state: &PathState,
        worklist: &mut VecDeque<PathState>,
        canonical: SymExpr,
        existing_words: Vec<SymExpr>,
    ) {
        let addr_word = canonical.clone().address_operand(&mut self.cx);
        let (guaranteed_feasible, pairwise_distinct) =
            state.address_alias_fork_feasibility(&mut self.cx, &addr_word, &existing_words);
        let mut remaining_seed_models: Option<Vec<_>> = None;
        let mut distinct_neqs = Vec::with_capacity(existing_words.len());

        for existing_word in existing_words {
            let existing_addr = existing_word.clone().address_operand(&mut self.cx);
            let eq = SymBoolExpr::eq(&mut self.cx, addr_word.clone(), existing_addr);
            let neq = eq.clone().not(&mut self.cx);
            let (eq_seed_models, neq_seed_models) = match remaining_seed_models.take() {
                Some(models) => PathState::partition_seed_models(models.as_slice(), &eq),
                None => state.split_corpus_seed_models(&eq),
            };
            remaining_seed_models = Some(neq_seed_models);

            let mut equal_state = rerun_current_step(state);
            if !pairwise_distinct {
                equal_state.constraints.extend(distinct_neqs.iter().cloned());
            }
            equal_state.constraints.push(eq);
            equal_state.world.record_symbolic_address_equivalence(canonical.clone(), existing_word);
            equal_state.set_corpus_seed_models(eq_seed_models);
            if !guaranteed_feasible {
                equal_state.defer_feasibility_check();
            }
            worklist.push_back(equal_state);
            distinct_neqs.push(neq);
        }

        let mut distinct_state = rerun_current_step(state);
        distinct_state.constraints.extend(distinct_neqs);
        if let Some(models) = remaining_seed_models {
            distinct_state.set_corpus_seed_models(models);
        }
        if !guaranteed_feasible {
            distinct_state.defer_feasibility_check();
        }
        worklist.push_back(distinct_state);
    }
}

/// Returns whether the handler of `op` touches nothing but the stack and the program counter
/// while no branch target is pending, so the arms of a diamond can run it without forking. Jumps
/// are checked separately. `loop_merge::is_region_opcode` builds on this set, so changing it
/// also changes which loop regions are scanned.
pub(super) const fn is_pure_stack_opcode(op: u8) -> bool {
    matches!(
        op,
        opcode::PUSH0..=opcode::PUSH32
            | opcode::DUP1..=opcode::DUP16
            | opcode::SWAP1..=opcode::SWAP16
            | opcode::POP
            | opcode::JUMPDEST
            | opcode::ADD
            | opcode::SUB
            | opcode::MUL
            | opcode::AND
            | opcode::OR
            | opcode::XOR
            | opcode::NOT
            | opcode::LT
            | opcode::GT
            | opcode::SLT
            | opcode::SGT
            | opcode::EQ
            | opcode::ISZERO
            | opcode::SHL
            | opcode::SHR
            | opcode::SAR
            | opcode::BYTE
            | opcode::SIGNEXTEND
            | opcode::ADDRESS
            | opcode::CALLER
            | opcode::ORIGIN
            | opcode::CALLVALUE
            | opcode::TIMESTAMP
            | opcode::NUMBER
    )
}

/// Returns whether `expr` multiplies two symbolic words, divides, reduces, or reads the remaining
/// gas. The solver passes decide such terms from the path constraints a fork adds, but not
/// through a selection or a disjunction, and a model cannot assign the remaining gas.
fn is_decided_by_forking(expr: &SymExpr) -> bool {
    expr.is_nonlinear_arith() || expr.is_raw_gasleft()
}
