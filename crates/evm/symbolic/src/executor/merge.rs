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

        let mut fallthrough_jumpdests = Vec::new();
        self.run_pure_arm(executor, code, state, used_paths, |jumpdest| {
            fallthrough_jumpdests.push(jumpdest);
            false
        });
        state.stack = stack.clone();
        state.pc = dest;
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
        // have cleared the return data.
        let pure = state.constraints.len() == constraints;
        state.constraints.truncate(constraints);
        state.return_data = return_data;
        state.stack = stack;
        state.pc = fallthrough;
        let Some((taken_arm, index)) = join.filter(|_| pure) else { return false };
        let fallthrough_arm = &fallthrough_jumpdests[index];
        let Some((merged, merged_words)) =
            self.merge_arm_stacks(taken, &taken_arm.stack, &fallthrough_arm.stack)
        else {
            return false;
        };

        trace!(join = taken_arm.pc, merged_words, "JUMPI merged pure diamond");
        state.stack = merged;
        state.pc = taken_arm.pc;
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
                && on_jumpdest(ArmJumpdest { pc: state.pc, stack: state.stack.clone(), steps })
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
            if merged_words > MAX_MERGED_WORDS
                || [taken_word, fallthrough_word]
                    .into_iter()
                    .any(|word| word.visit_bool(is_decided_by_forking))
            {
                return None;
            }
            let word = if let Some(taken_value) = self.word_as_bool(taken_word)
                && let Some(fallthrough_value) = self.word_as_bool(fallthrough_word)
            {
                if [&taken_value, &fallthrough_value]
                    .into_iter()
                    .any(SymBoolExpr::equates_var_with_nonzero_const)
                {
                    return None;
                }
                let condition = self.merge_bools(taken, taken_value, fallthrough_value);
                SymExpr::bool_word(&mut self.cx, condition)
            } else if taken_word.as_const().is_some() && fallthrough_word.as_const().is_some() {
                // A word that is concrete on both arms, such as a return address, a memory
                // offset, or an allocation size, may be needed concrete later.
                return None;
            } else {
                SymExpr::ite(
                    &mut self.cx,
                    taken.clone(),
                    taken_word.clone(),
                    fallthrough_word.clone(),
                )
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

    /// Returns the condition a `0`/`1` word stands for, or `None` when it may be another value.
    fn word_as_bool(&mut self, word: &SymExpr) -> Option<SymBoolExpr> {
        match word.as_const() {
            Some(value) if value <= U256::ONE => {
                Some(SymBoolExpr::constant(&mut self.cx, value == U256::ONE))
            }
            Some(_) => None,
            None => word.bool_word_condition(),
        }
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
        let taken_value = if taken_value == *taken {
            SymBoolExpr::constant(&mut self.cx, true)
        } else if taken_value == not_taken {
            SymBoolExpr::constant(&mut self.cx, false)
        } else {
            taken_value
        };
        let fallthrough_value = if fallthrough_value == not_taken {
            SymBoolExpr::constant(&mut self.cx, true)
        } else if fallthrough_value == *taken {
            SymBoolExpr::constant(&mut self.cx, false)
        } else {
            fallthrough_value
        };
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
}

/// Returns whether the handler of `op` touches nothing but the stack and the program counter
/// while no branch target is pending, so the arms of a diamond can run it without forking. Jumps
/// are checked separately.
const fn is_pure_stack_opcode(op: u8) -> bool {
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
