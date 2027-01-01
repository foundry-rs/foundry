//! Merging of the paths that leave a pure loop through its exit.
//!
//! A loop whose condition is symbolic splits a path once per feasible iteration count. When the
//! body only computes on the stack, such as the digit loop of a decimal string conversion, the
//! paths that leave the loop differ only in their stack words. A run that exceeds the path limit
//! runs once more with such loops explored as regions: a region runs the body under each branch
//! condition, gives escaping paths back to the worklist, and joins the paths that reach the loop
//! exit into one state whose stack selects each path's words by its branch conditions.

use super::{merge::is_pure_stack_opcode, *};

/// Maximum number of instructions run in a loop region.
const MAX_REGION_STEPS: usize = 64 * 1024;

/// Maximum number of paths a loop region may split into.
const MAX_REGION_LEAVES: usize = 512;

/// Maximum number of path constraints a loop region may hand to its branch checks in total. A
/// check takes the whole path, which grows by one constraint per iteration, so the cost of a
/// region grows with the square of its iteration count; this bound keeps it to seconds.
const MAX_REGION_CHECKED_CONSTRAINTS: usize = 32 * 1024;

/// Maximum number of abstract states scanned while looking for a loop around a JUMPI.
const MAX_LOOP_SCAN: usize = 2048;

/// The loop-exit merge state of a run.
#[derive(Default)]
pub(crate) struct LoopMerge {
    /// Whether symbolic JUMPIs of pure loops merge the paths that reach the loop exit.
    enabled: bool,
    /// Whether the run reached a symbolic JUMPI of a pure loop.
    candidate_seen: bool,
    /// The pure loop of each JUMPI and taken destination in a code, if any.
    loops: HashMap<(SymBytes, usize, usize), Option<Arc<PureLoop>>>,
    /// The JUMPIs in a code whose region was given up, so the later iterations of such a loop do
    /// not each explore a region. A site stays here for the rest of the run even when its region
    /// failed only in one context, such as a nearly used path budget, so its loop then forks as
    /// without merging.
    failed: HashSet<(SymBytes, usize)>,
    /// How many regions the run explored. Exploring one can record facts in `SymCx`, such as hash
    /// preimages, that later simplifications of the same path read.
    explored_regions: usize,
}

impl LoopMerge {
    /// Forgets the loops and attempts of the previous run.
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    pub(super) const fn candidate_seen(&self) -> bool {
        self.candidate_seen
    }

    pub(super) const fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    pub(super) const fn explored_regions(&self) -> usize {
        self.explored_regions
    }
}

/// A loop around a JUMPI whose body only runs stack opcodes and jumps to pushed destinations.
struct PureLoop {
    /// The instructions that can reach the JUMPI again.
    body: HashSet<usize>,
    /// The successor of the JUMPI that cannot reach it again.
    exit: usize,
}

/// The bookkeeping of one region exploration.
struct Region {
    pure_loop: Arc<PureLoop>,
    /// The stack height at the JUMPI after it popped its operands, which the exit must match.
    height: usize,
    /// The symbol counter of the state at the JUMPI, which no instruction in the region may move.
    next_symbol: usize,
    /// Completed paths when the region started.
    used_paths: usize,
    path_limit: usize,
    depth_limit: usize,
    steps: usize,
    leaves: usize,
    /// The path constraints handed to branch checks so far.
    checked_constraints: usize,
    /// The path constraints when the region started.
    constraints: usize,
    /// The conditions of the paths so far that reached the exit.
    conditions: Vec<SymBoolExpr>,
    /// The paths that left the loop elsewhere than through the exit.
    escapes: Vec<PathState>,
}

/// The paths of a region subtree that reached the loop exit, as one state.
struct JoinedRegion {
    /// Holds for exactly the models, among those that reach the subtree, that reach the exit.
    cond: SymBoolExpr,
    stack: SymStack,
    depth: usize,
    leaves: usize,
    /// Whether any joined iteration read `ORIGIN` (over-approximated across joined iterations).
    reads_origin: bool,
}

impl SymbolicExecutor {
    /// Runs a proof that exceeded the path limit once more with the exits of pure loops merged,
    /// if the first pass reached one. The first result stands unless the second pass proves the
    /// test or finds a counterexample.
    pub(super) fn retry_with_merged_loop_exits(
        &mut self,
        input: &SymbolicRunInput<'_>,
        err: SymbolicError,
        completed_paths: usize,
    ) -> SymbolicRunResult {
        let first = self.incomplete_with_paths(&err, completed_paths);
        if !self.stateless_retry_safe
            || !self.loop_merge.candidate_seen
            || self.config.loop_bound.is_some()
            || self.check_timeout().is_err()
        {
            return first;
        }

        debug!(completed_paths, "retrying with merged loop exits");
        // Like the search that remains after a solver unknown, the second pass takes one more
        // timeout, or what is left of the one the first pass started.
        let deadline = self.deadline;
        self.start_timeout_if_unset();
        self.deferred_incomplete = None;
        self.cx.repeat_pass();
        self.loop_merge.enabled = true;
        let mut merged_paths = 0;
        let mut merged = self.run_inner(input, None, &mut merged_paths);
        // Replay decides whether a counterexample of a pass that starts over is real.
        while !matches!(merged, Ok(SymbolicRunResult::Counterexample { .. }))
            && self.check_timeout().is_ok()
            && self.cx.repeat_pass()
        {
            self.deferred_incomplete = None;
            merged_paths = 0;
            merged = self.run_inner(input, None, &mut merged_paths);
        }
        self.loop_merge.enabled = false;
        self.deadline = deadline;
        self.cx.set_deadline(deadline);
        let decided = matches!(
            merged,
            Ok(SymbolicRunResult::Safe { .. } | SymbolicRunResult::Counterexample { .. })
        );
        let mut result = match merged {
            Ok(result) if decided => result,
            _ => {
                debug!(merged_paths, "merged loop exits left the run undecided");
                first
            }
        };
        let (SymbolicRunResult::Safe { stats, .. }
        | SymbolicRunResult::Counterexample { stats, .. }
        | SymbolicRunResult::Incomplete { stats, .. }
        | SymbolicRunResult::Skipped { stats, .. }) = &mut result;
        // A decided second pass reports its own paths, which include the path a counterexample
        // stopped on.
        let merged_paths = if decided { stats.paths } else { merged_paths };
        *stats = self.stats_with_paths(completed_paths + merged_paths);
        result
    }

    /// Merges the paths that leave a pure loop through its exit, when the symbolic JUMPI before
    /// `state.pc`, whose operands `state` popped and whose taken arm starts at `dest`, controls
    /// one. Returns whether the region stands for the fork: `state` is then at the exit for all of
    /// them, or continues a path that left the loop elsewhere when none reaches the exit, with
    /// the other paths that left the loop elsewhere pushed to `worklist`.
    #[expect(clippy::too_many_arguments)]
    pub(super) fn try_merge_loop_exit(
        &mut self,
        executor: &ExecutorView<'_>,
        code: &SymCode,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        used_paths: usize,
        taken: &SymBoolExpr,
        dest: usize,
    ) -> bool {
        if self.config.loop_bound.is_some() || !state.satisfies_branch_target() {
            return false;
        }
        let branch_pc = state.pc - 1;
        let Some(pure_loop) = self.pure_loop_at(code, branch_pc, dest) else { return false };
        self.loop_merge.candidate_seen = true;
        let site = (code.bytes().clone(), branch_pc);
        if !self.loop_merge.enabled || self.loop_merge.failed.contains(&site) {
            return false;
        }

        let exit = pure_loop.exit;
        let mut region = Region {
            pure_loop,
            height: state.stack.len(),
            next_symbol: state.next_symbol,
            used_paths,
            path_limit: self.config.path_width() as usize,
            depth_limit: self.config.execution_depth() as usize,
            steps: 0,
            leaves: 0,
            checked_constraints: 0,
            constraints: state.constraints.len(),
            conditions: Vec::new(),
            escapes: Vec::new(),
        };
        self.loop_merge.explored_regions += 1;
        let Some(joined) = self.explore_region_fork(
            executor,
            code,
            state.clone(),
            taken.clone(),
            dest,
            &mut region,
        ) else {
            trace!(
                pc = branch_pc,
                steps = region.steps,
                leaves = region.leaves,
                checked_constraints = region.checked_constraints,
                "gave up loop region"
            );
            self.loop_merge.failed.insert(site);
            return false;
        };
        // A region that ran to its end stands for the fork also when fewer than two paths reach
        // the exit, as under arguments that allow one iteration count only. Its paths are those
        // the fork would explore, and the loop stays eligible for the states that reach it later.
        let Some(joined) = joined else {
            // Every feasible path left the loop elsewhere. Without one, the fork prunes `state`.
            let Some(escape) = region.escapes.pop() else { return false };
            debug!(pc = branch_pc, escapes = region.escapes.len() + 1, "loop region has no exit");
            *state = escape;
            worklist.extend(region.escapes);
            return true;
        };
        debug!(
            pc = branch_pc,
            exit,
            joined = joined.leaves,
            escapes = region.escapes.len(),
            steps = region.steps,
            checked_constraints = region.checked_constraints,
            "merged loop exit"
        );
        state.stack = joined.stack;
        state.merged_conditions.extend(region.conditions);
        state.pc = exit;
        state.depth = state.depth.max(joined.depth);
        state.reads_origin |= joined.reads_origin;
        if joined.cond.as_const() != Some(true) {
            let (seed_models, _) = state.split_corpus_seed_models(&joined.cond);
            state.set_corpus_seed_models(seed_models);
            state.constraints.push(joined.cond);
        }
        worklist.extend(region.escapes);
        true
    }

    /// Returns the pure loop of the JUMPI at `branch_pc` with the taken arm `dest`: exactly one
    /// of its arms can reach it again through region opcodes and jumps to destinations pushed on
    /// the way.
    fn pure_loop_at(
        &mut self,
        code: &SymCode,
        branch_pc: usize,
        dest: usize,
    ) -> Option<Arc<PureLoop>> {
        let key = (code.bytes().clone(), branch_pc, dest);
        if let Some(pure_loop) = self.loop_merge.loops.get(&key) {
            return pure_loop.clone();
        }
        let pure_loop = self.scan_pure_loop(code, branch_pc, dest).map(Arc::new);
        self.loop_merge.loops.insert(key, pure_loop.clone());
        pure_loop
    }

    fn scan_pure_loop(
        &mut self,
        code: &SymCode,
        branch_pc: usize,
        dest: usize,
    ) -> Option<PureLoop> {
        // An abstract state is a program counter with the words pushed since the JUMPI, where a
        // known word is a pushed constant. Words below them are unknown.
        type Abstract = (usize, Vec<Option<usize>>);
        let starts = [(dest, Vec::new()), (branch_pc + 1, Vec::new())];
        let mut index = HashMap::<Abstract, usize>::default();
        let mut states = Vec::<Abstract>::new();
        let mut successors = Vec::<Vec<usize>>::new();
        let mut pending = Vec::new();
        for start in &starts {
            index.insert(start.clone(), states.len());
            pending.push(states.len());
            states.push(start.clone());
            successors.push(Vec::new());
        }
        while let Some(current) = pending.pop() {
            let (pc, mut stack) = states[current].clone();
            if pc == branch_pc {
                continue;
            }
            if states.len() > MAX_LOOP_SCAN {
                return None;
            }
            let op = match code.guarded_opcode(&mut self.cx, pc) {
                Ok(GuardedOpcode::Concrete(op)) => op,
                // Running off the end of the code halts like STOP, so the state has no successor.
                Ok(GuardedOpcode::End) => continue,
                _ => return None,
            };
            let mut nexts = Vec::new();
            match op {
                opcode::PUSH0..=opcode::PUSH32 => {
                    let len = usize::from(op - opcode::PUSH0);
                    let word = code.push_data_word(&mut self.cx, pc + 1, len);
                    stack.push(word.as_const().and_then(|word| usize::try_from(word).ok()));
                    nexts.push(pc + 1 + len);
                }
                opcode::DUP1..=opcode::DUP16 => {
                    let depth = usize::from(op - opcode::DUP1) + 1;
                    let word = stack.len().checked_sub(depth).and_then(|at| stack[at]);
                    stack.push(word);
                    nexts.push(pc + 1);
                }
                opcode::SWAP1..=opcode::SWAP16 => {
                    let depth = usize::from(op - opcode::SWAP1) + 2;
                    while stack.len() < depth {
                        stack.insert(0, None);
                    }
                    let top = stack.len() - 1;
                    stack.swap(top, top + 1 - depth);
                    nexts.push(pc + 1);
                }
                opcode::POP => {
                    stack.pop();
                    nexts.push(pc + 1);
                }
                opcode::JUMP | opcode::JUMPI => {
                    let target = stack.pop().flatten();
                    if op == opcode::JUMPI {
                        stack.pop();
                    }
                    if let Some(target) = target
                        && code.is_valid_jumpdest(target).is_ok_and(|valid| valid)
                    {
                        nexts.push(target);
                        if op == opcode::JUMPI {
                            nexts.push(pc + 1);
                        }
                    }
                }
                opcode::JUMPDEST => nexts.push(pc + 1),
                // The remaining region opcodes pop their operands and push one unknown word.
                _ if is_region_opcode(op) => {
                    let operands = match op {
                        opcode::NOT | opcode::ISZERO => 1,
                        opcode::ADDRESS
                        | opcode::CALLER
                        | opcode::ORIGIN
                        | opcode::CALLVALUE
                        | opcode::TIMESTAMP
                        | opcode::NUMBER => 0,
                        _ => 2,
                    };
                    stack.truncate(stack.len().saturating_sub(operands));
                    stack.push(None);
                    nexts.push(pc + 1);
                }
                _ => {}
            }
            let known_from = stack.iter().position(Option::is_some).unwrap_or(stack.len());
            stack.drain(..known_from);
            for next in nexts {
                let state = (next, stack.clone());
                let next = *index.entry(state.clone()).or_insert_with(|| {
                    states.push(state);
                    successors.push(Vec::new());
                    pending.push(states.len() - 1);
                    states.len() - 1
                });
                successors[current].push(next);
            }
        }

        // The states that reach the JUMPI again.
        let mut predecessors = vec![Vec::new(); states.len()];
        for (state, nexts) in successors.iter().enumerate() {
            for &next in nexts {
                predecessors[next].push(state);
            }
        }
        let mut reaches = vec![false; states.len()];
        let mut pending =
            (0..states.len()).filter(|&state| states[state].0 == branch_pc).collect::<Vec<_>>();
        while let Some(state) = pending.pop() {
            for &predecessor in &predecessors[state] {
                if !std::mem::replace(&mut reaches[predecessor], true) {
                    pending.push(predecessor);
                }
            }
        }
        let exit = match (reaches[0], reaches[1]) {
            (true, false) => branch_pc + 1,
            (false, true) => dest,
            _ => return None,
        };
        let mut body = HashSet::default();
        body.insert(branch_pc);
        body.extend((0..states.len()).filter(|&state| reaches[state]).map(|state| states[state].0));
        if body.contains(&exit) {
            return None;
        }
        Some(PureLoop { body, exit })
    }

    /// Splits `state`, which popped the operands of a JUMPI, and explores both arms. The outer
    /// `None` gives the region up.
    fn explore_region_fork(
        &mut self,
        executor: &ExecutorView<'_>,
        code: &SymCode,
        state: PathState,
        taken: SymBoolExpr,
        dest: usize,
        region: &mut Region,
    ) -> Option<Option<JoinedRegion>> {
        let not_taken = taken.clone().not(&mut self.cx);
        let (taken_seed_models, not_taken_seed_models) = state.split_corpus_seed_models(&taken);
        let mut taken_state = state.clone();
        taken_state.constraints.push(taken.clone());
        taken_state.set_corpus_seed_models(taken_seed_models);
        taken_state.pc = dest;
        let mut fallthrough_state = state;
        fallthrough_state.constraints.push(not_taken.clone());
        fallthrough_state.set_corpus_seed_models(not_taken_seed_models);

        let taken_joined = if self.region_path_is_feasible(&mut taken_state, region)? {
            self.explore_region(executor, code, taken_state, region)?
        } else {
            None
        };
        let fallthrough_joined = if self.region_path_is_feasible(&mut fallthrough_state, region)? {
            self.explore_region(executor, code, fallthrough_state, region)?
        } else {
            None
        };
        Some(match (taken_joined, fallthrough_joined) {
            (None, None) => None,
            (Some(mut joined), None) => {
                joined.cond = SymBoolExpr::and(&mut self.cx, vec![taken, joined.cond]);
                Some(joined)
            }
            (None, Some(mut joined)) => {
                joined.cond = SymBoolExpr::and(&mut self.cx, vec![not_taken, joined.cond]);
                Some(joined)
            }
            (Some(taken_joined), Some(fallthrough_joined)) => {
                let mut stack = SymStack::default();
                for (taken_word, fallthrough_word) in
                    taken_joined.stack.iter().zip(fallthrough_joined.stack.iter())
                {
                    let word = if taken_word == fallthrough_word {
                        taken_word.clone()
                    } else {
                        SymExpr::ite(
                            &mut self.cx,
                            taken.clone(),
                            taken_word.clone(),
                            fallthrough_word.clone(),
                        )
                    };
                    stack.push(word).ok()?;
                }
                let taken_case = SymBoolExpr::and(&mut self.cx, vec![taken, taken_joined.cond]);
                let fallthrough_case =
                    SymBoolExpr::and(&mut self.cx, vec![not_taken, fallthrough_joined.cond]);
                Some(JoinedRegion {
                    cond: SymBoolExpr::or(&mut self.cx, vec![taken_case, fallthrough_case]),
                    stack,
                    depth: taken_joined.depth.max(fallthrough_joined.depth),
                    leaves: taken_joined.leaves + fallthrough_joined.leaves,
                    reads_origin: taken_joined.reads_origin || fallthrough_joined.reads_origin,
                })
            }
        })
    }

    /// Runs `state` until it reaches the loop exit, leaves the loop elsewhere, or splits again.
    /// The outer `None` gives the region up.
    fn explore_region(
        &mut self,
        executor: &ExecutorView<'_>,
        code: &SymCode,
        mut state: PathState,
        region: &mut Region,
    ) -> Option<Option<JoinedRegion>> {
        loop {
            let at_exit = state.pc == region.pure_loop.exit;
            if at_exit || !region.pure_loop.body.contains(&state.pc) {
                region.leaves += 1;
                if region.leaves > MAX_REGION_LEAVES {
                    return None;
                }
                if !at_exit {
                    // An escaping path and the joined state complete at least one path each.
                    if region.used_paths + region.escapes.len() + 1 >= region.path_limit {
                        return None;
                    }
                    region.escapes.push(state);
                    return Some(None);
                }
                if state.stack.len() != region.height {
                    return None;
                }
                let arms = state.constraints.split_off(region.constraints);
                region.conditions.push(SymBoolExpr::and(&mut self.cx, arms));
                return Some(Some(JoinedRegion {
                    cond: SymBoolExpr::constant(&mut self.cx, true),
                    stack: state.stack.clone(),
                    depth: state.depth,
                    leaves: 1,
                    reads_origin: state.reads_origin,
                }));
            }
            region.steps += 1;
            if region.steps > MAX_REGION_STEPS
                || state.depth >= region.depth_limit
                || self.check_timeout().is_err()
            {
                return None;
            }
            let Ok(GuardedOpcode::Concrete(op)) = code.guarded_opcode(&mut self.cx, state.pc)
            else {
                return None;
            };
            if !is_region_opcode(op) {
                return None;
            }
            if op == opcode::JUMPI
                && let Ok(cond) = state.stack.peek(1)
                && cond.as_const().is_none()
            {
                let dest = usize::try_from(state.stack.peek(0).ok()?.as_const()?).ok()?;
                if !code.is_valid_jumpdest(dest).is_ok_and(|valid| valid) {
                    return None;
                }
                let taken = cond.clone().nonzero_bool(&mut self.cx);
                state.stack.pop().ok()?;
                state.stack.pop().ok()?;
                state.pc += 1;
                state.depth += 1;
                return self.explore_region_fork(executor, code, state, taken, dest, region);
            }
            state.depth += 1;
            let constraints = state.constraints.len();
            let mut forks = VecDeque::new();
            match self.step(executor, code, &mut state, &mut forks, region.used_paths, op) {
                Ok(StepOutcome::Continue)
                    if forks.is_empty()
                        && state.constraints.len() == constraints
                        && state.next_symbol == region.next_symbol => {}
                _ => return None,
            }
            // A word that each iteration steps or divides by a constant would otherwise nest
            // once per iteration, and every later branch check of the region walks it.
            if matches!(op, opcode::ADD | opcode::SUB | opcode::DIV) {
                let word = state.stack.pop().ok()?;
                state.stack.push(word.fold_constant_operands(&mut self.cx)).ok()?;
            }
        }
    }

    /// Returns whether the constraints of a region path are satisfiable, or `None` when only the
    /// solver could tell or the region used up its check budget.
    fn region_path_is_feasible(
        &mut self,
        state: &mut PathState,
        region: &mut Region,
    ) -> Option<bool> {
        region.checked_constraints += state.constraints.len();
        if region.checked_constraints > MAX_REGION_CHECKED_CONSTRAINTS {
            return None;
        }
        match self.branch_feasibility_with_state(state) {
            Ok(BranchFeasibility::Sat) => Some(true),
            Ok(BranchFeasibility::Unsat) => Some(false),
            Ok(BranchFeasibility::NeedsSolver) | Err(_) => None,
        }
    }
}

/// Returns whether the handler of `op` touches nothing but the stack and the program counter
/// while no branch target is pending, so a loop region can run it. The region checks the
/// destinations of jumps.
const fn is_region_opcode(op: u8) -> bool {
    is_pure_stack_opcode(op)
        || matches!(
            op,
            opcode::JUMP | opcode::JUMPI | opcode::DIV | opcode::SDIV | opcode::MOD | opcode::SMOD
        )
}
