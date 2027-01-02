//! Sound inductive loop verification (`loopInvariant`) and automatic CHC loop proving.
//!
//! This module provides two complementary mechanisms for unbounded loop verification:
//!
//! 1. **Explicit inductive loop invariants (`vm.loopInvariant(cond)` /
//!    `svm.loopInvariant(cond)`):** When symbolic execution first reaches a `loopInvariant` call
//!    inside a loop, it checks the base case on the entry state, computes the enclosing loop's CFG
//!    and modified state (stack slots, concrete memory ranges, concrete storage slots, or
//!    conservatively an entire account's storage overlay on symbolic storage writes), and verifies
//!    one symbolic iteration from a havoc'd loop-header state until the mod-set reaches a fixpoint.
//!    If every back-edge entails the invariant, all post-loop exit states from the havoc'd
//!    iteration are returned to the worklist to verify the remainder of the function for arbitrary
//!    iteration counts.
//!
//! 2. **Automatic unbounded simple-loop CHC proving (Z3 Spacer):** When a stateless symbolic test
//!    exhausts `max_paths` or `max_depth` on an unbounded pure arithmetic loop without `loop_bound`
//!    or a manual `loopInvariant`, a retry pass extracts the loop's transition system and post-loop
//!    failure conditions, encodes them as Constrained Horn Clauses (`(set-logic HORN)`), and
//!    queries Z3 Spacer. Any unsupported loop shape, nonlinear or unmodeled expression, or
//!    non-`sat` Spacer response fails closed.

use super::*;
use alloy_primitives::map::Entry;
use evm2::interpreter::opcode::OpCode;
use std::collections::{BTreeMap, BTreeSet};

/// Maximum number of abstract CFG states visited while analyzing a loop.
const MAX_LOOP_CFG_STATES: usize = 4096;

/// Maximum number of joined abstract states visited while proving a branch exits a loop.
const MAX_EXIT_ANALYSIS_STATES: usize = 2048;

/// Maximum number of joined worklist pops while proving which branches exit a loop, over all
/// branches of one loop scan.
const MAX_EXIT_ANALYSIS_STEPS: usize = 8192;

/// Maximum number of distinct jump destinations tracked per stack slot during exit analysis.
const MAX_EXIT_SLOT_JUMPDESTS: usize = 32;

/// Maximum number of `JUMPDEST` header snapshots retained per call frame.
const MAX_HEADER_SNAPSHOTS: usize = 64;

/// Maximum number of fixpoint mod-set expansion rounds for `loopInvariant`.
const MAX_HAVOC_FIXPOINT_ROUNDS: usize = 5;

/// Maximum number of symbolic steps inside one inductive iteration check.
const MAX_INDUCTIVE_STEPS: usize = 16 * 1024;

/// Maximum number of symbolic paths explored inside one inductive iteration check.
const MAX_INDUCTIVE_PATHS: usize = 128;

/// Maximum number of symbolic steps when exploring one CHC loop iteration.
const MAX_CHC_ITER_STEPS: usize = 4096;

/// Maximum number of symbolic paths when exploring one CHC loop iteration.
const MAX_CHC_ITER_PATHS: usize = 32;

/// Maximum number of symbolic steps when collecting post-loop bad states for CHC.
const MAX_CHC_POST_STEPS: usize = 8192;

/// Maximum number of symbolic paths when collecting post-loop bad states for CHC.
const MAX_CHC_POST_PATHS: usize = 64;

/// Maximum number of abstract states scanned while checking whether a symbolic `JUMPI` closes a
/// CHC-eligible loop.
const MAX_CHC_LOOP_SCAN: usize = 2048;

/// State of loop-invariant and automatic CHC loop verification for a single executor run.
#[derive(Default)]
pub(crate) struct LoopInvariantState {
    /// Cached check of whether a bytecode mentions the 4-byte `loopInvariant(bool)` selector.
    selector_present: HashMap<SymBytes, bool>,
    /// Cached `JUMPDEST` PCs that are targets of backward `PUSH`es in concrete bytecode (`None`
    /// when bytecode is symbolic and all `JUMPDEST`s must be snapshotted).
    loop_header_candidates: HashMap<SymBytes, Option<Arc<HashSet<usize>>>>,
    /// Current interception mode for `loopInvariant` calls.
    hook: InductiveHook,
    /// Monotonic counter separating havoc'd storage overlays across distinct loop verifications.
    next_havoc_epoch: u64,
    /// Whether top-level reverts are observable in the current run (fuzz `fail_on_revert` or
    /// stateful invariant execution).
    reverts_observable: bool,
    /// Whether the automatic CHC retry pass is currently enabled.
    chc_enabled: bool,
    /// Guard preventing recursive CHC extraction while stepping inside a CHC extraction pass.
    chc_extracting: bool,
    /// Whether the initial pass encountered a symbolic loop branch eligible for CHC retry.
    chc_candidate_seen: bool,
    /// Cached check of whether a symbolic `(code, branch_pc, dest)` `JUMPI` closes a CHC-eligible
    /// loop cycle.
    chc_loop_sites: HashMap<(SymBytes, usize, usize), bool>,
    /// Loop headers where CHC already failed or gave up during this pass.
    chc_failed_sites: HashSet<(SymBytes, usize)>,
    /// Whether the initial pass already observed at least one normal (non-reverting) path.
    first_pass_had_normal_path: bool,
}

#[derive(Default)]
enum InductiveHook {
    /// Normal execution: reaching `loopInvariant` runs base-case and inductive verification.
    #[default]
    Normal,
    /// Inside an inductive loop check for `target_call_pc`: reaching `target_call_pc` captures
    /// the evaluated invariant condition and returns control to the inductive stepper.
    Inductive { target_call_pc: usize, captured_cond: Option<SymBoolExpr> },
}

impl LoopInvariantState {
    /// Clears per-run state.
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    pub(crate) const fn is_inductive_active(&self) -> bool {
        matches!(self.hook, InductiveHook::Inductive { .. })
    }

    pub(crate) const fn is_chc_enabled(&self) -> bool {
        self.chc_enabled
    }

    pub(crate) const fn chc_candidate_seen(&self) -> bool {
        self.chc_candidate_seen
    }

    pub(crate) const fn note_first_pass_normal_path(&mut self) {
        self.first_pass_had_normal_path = true;
    }

    pub(crate) const fn set_reverts_observable(&mut self, observable: bool) {
        self.reverts_observable = observable;
    }

    /// Returns the last havoc epoch in use.
    pub(crate) const fn havoc_epoch(&self) -> u64 {
        self.next_havoc_epoch
    }

    /// Keeps later havocs from reusing an epoch up to `epoch`, which states that another executor
    /// explored may hold.
    pub(crate) fn skip_havoc_epochs(&mut self, epoch: u64) {
        self.next_havoc_epoch = self.next_havoc_epoch.max(epoch);
    }

    const fn alloc_havoc_epoch(&mut self) -> u64 {
        self.next_havoc_epoch += 1;
        self.next_havoc_epoch
    }

    const fn take_captured_cond(&mut self) -> Option<SymBoolExpr> {
        match &mut self.hook {
            InductiveHook::Inductive { captured_cond, .. } => captured_cond.take(),
            InductiveHook::Normal => None,
        }
    }
}

/// Abstract stack element used for static loop CFG and stack mod-set analysis.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum AbstractSlot {
    /// Unmodified slot `index` (from stack bottom) of the loop header's entry stack, plus its
    /// concrete value if known.
    Orig(usize, Option<U256>),
    /// A concrete constant pushed or constant-folded during abstract execution.
    Const(U256),
    /// Any other computed or symbolic value.
    Unknown,
}

impl AbstractSlot {
    const fn as_const(&self) -> Option<U256> {
        match self {
            Self::Orig(_, value) => *value,
            Self::Const(value) => Some(*value),
            Self::Unknown => None,
        }
    }

    fn as_usize(&self) -> Option<usize> {
        self.as_const().and_then(|value| usize::try_from(value).ok())
    }
}

/// Abstract stack slot used by joined exit-reachability analysis.
///
/// Only valid `JUMPDEST` targets are tracked precisely; every other value (arithmetic results,
/// string literals, memory offsets, selectors, etc.) is widened to `Top` so post-loop formatting
/// and logging helpers converge quickly without context explosion.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ExitSlot {
    /// Non-empty sorted, deduplicated set of possible valid `JUMPDEST` PCs (bounded by
    /// `MAX_EXIT_SLOT_JUMPDESTS`).
    JumpDests(Vec<usize>),
    /// Any non-jumpdest or unknown value.
    Top,
}

impl ExitSlot {
    fn from_abstract(code: &SymCode, slot: &AbstractSlot) -> Result<Self, SymbolicError> {
        if let Some(dest) = slot.as_usize()
            && code.is_valid_jumpdest(dest)?
        {
            Ok(Self::JumpDests(vec![dest]))
        } else {
            Ok(Self::Top)
        }
    }

    /// Joins `other` into `self` (both must share the same `JumpDests`/`Top` discriminant).
    ///
    /// Returns `Ok(true)` if `self` grew, `Ok(false)` if unchanged, or `Err(())` if the set
    /// exceeded `MAX_EXIT_SLOT_JUMPDESTS`.
    fn join_assign(&mut self, other: &Self) -> Result<bool, ()> {
        match (self, other) {
            (Self::Top, Self::Top) => Ok(false),
            (Self::JumpDests(dst), Self::JumpDests(src)) => {
                let mut changed = false;
                for &pc in src {
                    if let Err(pos) = dst.binary_search(&pc) {
                        if dst.len() >= MAX_EXIT_SLOT_JUMPDESTS {
                            return Err(());
                        }
                        dst.insert(pos, pc);
                        changed = true;
                    }
                }
                Ok(changed)
            }
            _ => Err(()),
        }
    }
}

/// Result of sound over-approximate exit-reachability analysis from a candidate successor state.
enum ExitReachability {
    /// The state may reach `header_pc`, execute a dynamic jump, or exceed analysis bounds, so it
    /// must be explored precisely in `scan_loop_cfg`.
    MayReturnOrDynamic,
    /// Proven unable to reach `header_pc` or any dynamic jump, and can reach a normal exit (or an
    /// outer forbidden header).
    NormalExit,
    /// Proven unable to reach `header_pc`, any dynamic jump, or any normal exit, and reaches a
    /// trap (`REVERT`/`INVALID`). `visited_pcs` contains all PCs executed in the trap subgraph.
    TrapOnly { visited_pcs: Vec<usize> },
}

/// Builds a compact bitmask of stack indices currently holding `ExitSlot::JumpDests`.
fn exit_jd_mask(stack: &[ExitSlot]) -> Vec<u64> {
    let mut mask = vec![0u64; stack.len().div_ceil(64)];
    for (idx, slot) in stack.iter().enumerate() {
        if matches!(slot, ExitSlot::JumpDests(_)) {
            mask[idx / 64] |= 1u64 << (idx % 64);
        }
    }
    mask
}

/// Result of static CFG analysis of a loop starting at `header_pc`.
struct LoopCfgInfo {
    /// Loop header `JUMPDEST` PC.
    header_pc: usize,
    /// Program counters that can reach `header_pc` again (the loop body).
    body_pcs: HashSet<usize>,
    /// Program counters outside `body_pcs` whose every reachable continuation terminates in
    /// `REVERT` or `INVALID` (e.g. Solidity `assert`/`checked_add` panic blocks).
    trap_only_pcs: HashSet<usize>,
    /// Stack indices (0-based from bottom of `header_state.stack`) that may be modified across an
    /// iteration.
    mod_stack: Vec<usize>,
}

/// Dynamic mod-set accumulated across fixpoint havoc rounds.
#[derive(Default)]
struct LoopModSet {
    /// Concrete memory ranges `(offset, len)` observed written inside the loop.
    mem_ranges: BTreeMap<usize, usize>,
    /// Whether the loop body reads/hashes memory at a symbolic offset or above the pre-loop
    /// `MSIZE`, requiring `MSIZE` (`SymMemory::logical_size`) to be havoc'd across iterations.
    expands_dynamic_msize: bool,
    /// Concrete `(address, slot)` storage entries observed written inside the loop.
    storage_slots: BTreeSet<(Address, U256)>,
    /// Accounts whose storage received a symbolic-key write (conservatively havoc'd in full).
    havoc_storage_accounts: BTreeSet<Address>,
    /// Concrete `(address, slot)` transient storage entries observed written inside the loop.
    tstorage_slots: BTreeSet<(Address, U256)>,
}

impl LoopModSet {
    const fn record_dynamic_msize(&mut self) -> bool {
        !std::mem::replace(&mut self.expands_dynamic_msize, true)
    }

    fn record_mem_write(&mut self, offset: usize, len: usize) -> bool {
        if len == 0 {
            return false;
        }
        let end = offset.saturating_add(len);
        // Check if an existing range already covers `offset..end`.
        for (&existing_off, &existing_len) in &self.mem_ranges {
            if existing_off <= offset && existing_off.saturating_add(existing_len) >= end {
                return false;
            }
        }
        let entry = self.mem_ranges.entry(offset).or_insert(0);
        if *entry < len {
            *entry = len;
            true
        } else {
            false
        }
    }

    fn record_storage_slot(&mut self, address: Address, slot: U256) -> bool {
        if self.havoc_storage_accounts.contains(&address) {
            return false;
        }
        self.storage_slots.insert((address, slot))
    }

    fn record_havoc_account(&mut self, address: Address) -> bool {
        self.storage_slots.retain(|(addr, _)| *addr != address);
        self.havoc_storage_accounts.insert(address)
    }

    fn record_tstorage_slot(&mut self, address: Address, slot: U256) -> bool {
        self.tstorage_slots.insert((address, slot))
    }
}

/// Phase of a path inside the single-iteration inductive verifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IndPhase {
    /// Has not yet reached `call_pc` (evaluating loop guard and invariant expression).
    BeforeInvariant,
    /// Has assumed the invariant at `call_pc` once and is executing the rest of the iteration.
    AfterInvariant { back_edges: usize },
}

/// Result of one CHC single-iteration extraction.
struct ChcLoopStep {
    transitions: Vec<ChcTransition>,
    /// Post-loop exit states paired with whether the state already halted inside the loop
    /// (`STOP`/`RETURN` or falling off bytecode end).
    exits: Vec<(PathState, bool)>,
    in_loop_bad: Vec<ChcBadQuery>,
    /// Whether any non-trap instruction in the loop body may expand `MSIZE` beyond the loop
    /// header's pre-loop memory size.
    expands_msize: bool,
}

/// Complete CHC extraction for one loop header.
struct ChcExtracted {
    transitions: Vec<ChcTransition>,
    bad_queries: Vec<ChcBadQuery>,
    post_ok_paths: usize,
}

/// Outcome of one fixpoint havoc round.
struct InductiveRoundResult {
    /// Whether any write landed outside the current `LoopModSet`.
    expanded: bool,
    /// Post-loop continuation states that exited the loop after assuming the invariant.
    post_loop_states: Vec<PathState>,
    /// Feasible reverting states encountered inside the loop body.
    body_reverts: Vec<PathState>,
    /// Failing states (assertions/exceptional halts) encountered inside the loop body.
    body_failures: Vec<PathState>,
    /// Whether at least one path inside the loop body was rejected by `vm.assume`.
    saw_assume_rejected: bool,
}

impl SymbolicExecutor {
    /// Records a `JUMPDEST` snapshot on the current frame when bytecode may contain a
    /// `loopInvariant` call or when automatic CHC loop verification is active.
    pub(super) fn record_loop_header_snapshot_if_needed(
        &mut self,
        code: &SymCode,
        state: &mut PathState,
        jumpdest_pc: usize,
    ) {
        if self.loop_invariant.is_inductive_active()
            || self.equivalence.is_some()
            || self.summary_extraction.is_some()
        {
            return;
        }
        if !self.loop_invariant.is_chc_enabled() && !self.code_has_loop_invariant(code) {
            return;
        }
        if let Some(candidates) = self.loop_header_candidates_for_code(code)
            && !candidates.contains(&jumpdest_pc)
        {
            return;
        }
        let mut snapshot = state.clone();
        // `state.pc` was already incremented past `JUMPDEST` before `step` runs; store the
        // `JUMPDEST` PC itself so resuming from the snapshot executes from the loop header.
        snapshot.pc = jumpdest_pc;
        snapshot.frame.loop_header_snapshots.clear();
        let snapshots = &mut state.frame.loop_header_snapshots;
        if let Some(pos) = snapshots.iter().position(|(pc, _)| *pc == jumpdest_pc) {
            snapshots.remove(pos);
        } else if snapshots.len() >= MAX_HEADER_SNAPSHOTS {
            snapshots.remove(0);
        }
        snapshots.push((jumpdest_pc, Arc::new(snapshot)));
    }

    /// Returns whether `code` contains the 4-byte selector of `loopInvariant(bool)`.
    fn code_has_loop_invariant(&mut self, code: &SymCode) -> bool {
        let key = code.bytes().clone();
        if let Some(&present) = self.loop_invariant.selector_present.get(&key) {
            return present;
        }
        let selector = Vm::loopInvariantCall::SELECTOR;
        let present = code
            .bytes()
            .as_concrete_slice()
            .is_some_and(|bytes| bytes.windows(4).any(|window| window == selector));
        self.loop_invariant.selector_present.insert(key, present);
        present
    }

    /// Returns the cached set of `JUMPDEST` PCs in `code` that are referenced by a later `PUSH`
    /// immediate (candidate loop headers reached by backward jumps), or `None` when `code` is not
    /// concrete.
    fn loop_header_candidates_for_code(&mut self, code: &SymCode) -> Option<Arc<HashSet<usize>>> {
        let key = code.bytes().clone();
        if let Some(cached) = self.loop_invariant.loop_header_candidates.get(&key) {
            return cached.clone();
        }
        let computed = code.bytes().as_concrete_slice().map(|bytes| {
            let mut jumpdests = HashSet::<usize>::default();
            let mut candidates = HashSet::<usize>::default();
            let mut pc = 0usize;
            while pc < bytes.len() {
                let op = bytes[pc];
                if op == opcode::JUMPDEST {
                    jumpdests.insert(pc);
                    pc += 1;
                } else if (opcode::PUSH1..=opcode::PUSH32).contains(&op) {
                    let len = usize::from(op - opcode::PUSH0);
                    let end = (pc + 1 + len).min(bytes.len());
                    if len <= std::mem::size_of::<usize>() && pc + 1 + len <= bytes.len() {
                        let mut value = 0usize;
                        for &byte in &bytes[pc + 1..end] {
                            value = (value << 8) | usize::from(byte);
                        }
                        if value < pc && jumpdests.contains(&value) {
                            candidates.insert(value);
                        }
                    }
                    pc = end;
                } else {
                    pc += 1;
                }
            }
            Arc::new(candidates)
        });
        self.loop_invariant.loop_header_candidates.insert(key, computed.clone());
        computed
    }

    /// Intercepts `vm.loopInvariant(bool)` and `svm.loopInvariant(bool)` calls.
    #[expect(clippy::too_many_arguments)]
    pub(super) fn handle_loop_invariant_call(
        &mut self,
        executor: &ExecutorView<'_>,
        code: &SymCode,
        state: &mut PathState,
        worklist: &mut VecDeque<PathState>,
        used_paths: usize,
        call_pc: usize,
        cond_word: SymExpr,
        out_offset: SymExpr,
        out_size: &BoundedCopySize,
    ) -> Result<StepOutcome, SymbolicError> {
        if let Some(ctx) = &mut self.summary_extraction {
            return Err(ctx.abort("loopInvariant in callee summary"));
        }

        let cond = cond_word.nonzero_bool(&mut self.cx);

        // If we are already executing inside an inductive check, capture the evaluated invariant
        // condition and return normally so the inductive loop stepper handles it.
        if let InductiveHook::Inductive { target_call_pc, captured_cond } =
            &mut self.loop_invariant.hook
        {
            if call_pc != *target_call_pc {
                return Err(SymbolicError::Unsupported(
                    "nested loopInvariant call inside inductive loop body",
                ));
            }
            *captured_cond = Some(cond);
            let empty = SymReturnData::empty(&mut self.cx);
            complete_cheatcode_call(&mut self.cx, state, out_offset, out_size, empty)?;
            return Ok(StepOutcome::Continue);
        }

        if self.config.loop_bound.is_some() {
            // Even when `loop_bound` is set, verify the invariant inductively so `loopInvariant`
            // gives unbounded guarantees instead of silently truncating at `loop_bound`.
            trace!(pc = call_pc, "verifying loopInvariant inductively (ignoring loop_bound)");
        }

        if state.storage_hook_active
            || !state.storage_load_hooks.is_empty()
            || !state.storage_store_hooks.is_empty()
            || !state.mapping_storage_store_hooks.is_empty()
        {
            return Err(SymbolicError::Unsupported(
                "loopInvariant with active storage hooks is not supported",
            ));
        }

        // 1. Base case: verify `cond` holds on entry to the loop.
        let not_cond = cond.not(&mut self.cx);
        let (violated_constraints, violated_sat) =
            self.constraints_with_condition(state, not_cond)?;
        if violated_sat {
            debug!(pc = call_pc, "loopInvariant base case violated");
            state.constraints = violated_constraints;
            return Ok(StepOutcome::Failure);
        }

        // 2. Locate the enclosing loop header and analyze its CFG and stack mod-set.
        let (header_state, loop_cfg) =
            self.find_enclosing_loop(code, state, call_pc, true)?.ok_or(
                SymbolicError::Unsupported("loopInvariant outside a statically analyzable loop"),
            )?;

        debug!(
            header_pc = loop_cfg.header_pc,
            call_pc,
            body_pcs = loop_cfg.body_pcs.len(),
            mod_stack = ?loop_cfg.mod_stack,
            "starting inductive loop verification"
        );

        let revert_observable = state.call_depth > 0
            || state.expected_revert.is_some()
            || state.outer_expected_revert
            || state.assume_no_revert_next_call.is_some()
            || state.invariant_predicate
            || self.loop_invariant.reverts_observable;

        // 3. Fixpoint havoc + inductive verification.
        let pre_loop_msize = header_state
            .memory
            .size_word(&mut self.cx)
            .as_const()
            .and_then(|v| usize::try_from(v).ok());
        let mut mod_set = LoopModSet::default();
        let mut converged_result = None;
        for round in 0..MAX_HAVOC_FIXPOINT_ROUNDS {
            self.check_timeout()?;
            let havoc_state = self.build_havoc_state(executor, &header_state, &loop_cfg, &mod_set);
            let round_result = self.run_inductive_round(
                executor,
                code,
                havoc_state,
                &loop_cfg,
                call_pc,
                used_paths,
                pre_loop_msize,
                &mut mod_set,
            )?;
            if !round_result.expanded {
                trace!(
                    round,
                    exits = round_result.post_loop_states.len(),
                    body_reverts = round_result.body_reverts.len(),
                    body_failures = round_result.body_failures.len(),
                    "loopInvariant mod-set converged"
                );
                converged_result = Some(round_result);
                break;
            }
            trace!(
                round,
                mem_ranges = mod_set.mem_ranges.len(),
                storage_slots = mod_set.storage_slots.len(),
                havoc_accounts = mod_set.havoc_storage_accounts.len(),
                "loopInvariant mod-set expanded; re-running inductive round"
            );
        }

        let Some(mut result) = converged_result else {
            return Err(SymbolicError::Unsupported(
                "loopInvariant mod-set did not converge within fixpoint limit",
            ));
        };

        if let Some(mut fail_state) = result.body_failures.into_iter().next() {
            debug!(pc = call_pc, "assertion failure inside loopInvariant body");
            fail_state.from_loop_invariant_havoc = true;
            *state = fail_state;
            return Ok(StepOutcome::Failure);
        }

        let mut next_states = std::mem::take(&mut result.post_loop_states);
        if revert_observable || next_states.is_empty() {
            next_states.extend(result.body_reverts);
        }
        for next in &mut next_states {
            next.from_loop_invariant_havoc = true;
        }

        let Some(mut first_state) = next_states.pop() else {
            if result.saw_assume_rejected && !revert_observable {
                return Ok(StepOutcome::AssumeRejected);
            }
            return Err(SymbolicError::Unsupported("loopInvariant loop has no feasible exit path"));
        };
        let first_outcome = match first_state.pending_loop_outcome.take() {
            None => StepOutcome::Continue,
            Some(PendingLoopOutcome::Halt) => StepOutcome::Halt,
            Some(PendingLoopOutcome::Revert) => StepOutcome::Revert,
        };
        *state = first_state;
        for exit_state in next_states {
            worklist.push_back(exit_state);
        }
        Ok(first_outcome)
    }

    /// Finds the innermost enclosing loop header `H` from `state.frame.loop_header_snapshots`
    /// such that `target_pc` lies on a cycle `H ->* target_pc ->* H` that does not cross any
    /// earlier visited `JUMPDEST`.
    fn find_enclosing_loop(
        &mut self,
        code: &SymCode,
        state: &PathState,
        target_pc: usize,
        allow_cheatcode_calls: bool,
    ) -> Result<Option<(PathState, LoopCfgInfo)>, SymbolicError> {
        let snapshots = &state.frame.loop_header_snapshots;
        let mut last_err = None;
        for idx in (0..snapshots.len()).rev() {
            let (header_pc, header_state) = &snapshots[idx];
            let forbidden_headers = snapshots[..idx]
                .iter()
                .map(|(pc, snap)| (*pc, snap.stack.len()))
                .collect::<HashSet<_>>();
            match self.scan_loop_cfg(
                code,
                *header_pc,
                header_state.stack.as_slice(),
                target_pc,
                &forbidden_headers,
                allow_cheatcode_calls,
            ) {
                Ok(Some(cfg)) => return Ok(Some(((**header_state).clone(), cfg))),
                Ok(None) => {}
                Err(err) => last_err = Some(err),
            }
        }
        if let Some(err) = last_err {
            return Err(err);
        }
        Ok(None)
    }

    /// Runs a sound, joined abstract stack analysis starting from `(start_pc, start_stack)` to
    /// determine whether a branch can be pruned as a post-loop exit or trap-only block without
    /// exploring deep post-loop continuations (such as `forge-std` `assertEq` formatting/logging
    /// helpers) in the exact loop CFG.
    fn analyze_exit_reachability(
        &mut self,
        code: &SymCode,
        header_pc: usize,
        start_pc: usize,
        start_stack: &[AbstractSlot],
        forbidden_headers: &HashSet<(usize, usize)>,
        steps: &mut usize,
    ) -> ExitReachability {
        type ExitKey = (usize, usize, Vec<u64>);

        if start_pc == header_pc {
            return ExitReachability::MayReturnOrDynamic;
        }
        let Ok(init_stack) = start_stack
            .iter()
            .map(|slot| ExitSlot::from_abstract(code, slot))
            .collect::<Result<Vec<_>, _>>()
        else {
            return ExitReachability::MayReturnOrDynamic;
        };
        if forbidden_headers.contains(&(start_pc, init_stack.len())) {
            return ExitReachability::NormalExit;
        }

        let mut table = HashMap::<ExitKey, Vec<ExitSlot>>::default();
        let mut queue = VecDeque::<ExitKey>::new();
        let mut in_queue = HashSet::<ExitKey>::default();
        let mut visited_pcs = HashSet::<usize>::default();
        let mut reaches_normal_exit = false;
        let mut reaches_trap = false;

        let enqueue = |table: &mut HashMap<ExitKey, Vec<ExitSlot>>,
                       queue: &mut VecDeque<ExitKey>,
                       in_queue: &mut HashSet<ExitKey>,
                       pc: usize,
                       stack: Vec<ExitSlot>|
         -> bool {
            let key = (pc, stack.len(), exit_jd_mask(&stack));
            let table_full = table.len() >= MAX_EXIT_ANALYSIS_STATES;
            match table.entry(key.clone()) {
                Entry::Vacant(entry) => {
                    if table_full {
                        return false;
                    }
                    entry.insert(stack);
                    in_queue.insert(key.clone());
                    queue.push_back(key);
                }
                Entry::Occupied(mut entry) => {
                    let existing = entry.get_mut();
                    let mut changed = false;
                    for (dst, src) in existing.iter_mut().zip(stack.iter()) {
                        match dst.join_assign(src) {
                            Ok(c) => changed |= c,
                            Err(()) => return false,
                        }
                    }
                    if changed && in_queue.insert(key.clone()) {
                        queue.push_back(key);
                    }
                }
            }
            true
        };

        if !enqueue(&mut table, &mut queue, &mut in_queue, start_pc, init_stack) {
            return ExitReachability::MayReturnOrDynamic;
        }

        while let Some(key) = queue.pop_front() {
            in_queue.remove(&key);
            *steps += 1;
            if *steps > MAX_EXIT_ANALYSIS_STEPS {
                return ExitReachability::MayReturnOrDynamic;
            }

            let mut pc = key.0;
            let mut stack = table[&key].clone();
            let mut nexts = Vec::<usize>::new();

            // Step straight through one basic block until control flow branches, halts, or hits
            // another `JUMPDEST`/header boundary.
            loop {
                visited_pcs.insert(pc);
                let op = match code.guarded_opcode(&mut self.cx, pc) {
                    Ok(GuardedOpcode::Concrete(op)) => op,
                    Ok(GuardedOpcode::End) => {
                        reaches_normal_exit = true;
                        break;
                    }
                    _ => return ExitReachability::MayReturnOrDynamic,
                };

                let next_pc = match op {
                    opcode::STOP | opcode::RETURN | opcode::SELFDESTRUCT => {
                        reaches_normal_exit = true;
                        break;
                    }
                    opcode::REVERT | opcode::INVALID => {
                        reaches_trap = true;
                        break;
                    }
                    opcode::PUSH0..=opcode::PUSH32 => {
                        let len = usize::from(op - opcode::PUSH0);
                        let word = code.push_data_word(&mut self.cx, pc + 1, len);
                        let slot = if let Some(dest) =
                            word.as_const().and_then(|v| usize::try_from(v).ok())
                        {
                            match code.is_valid_jumpdest(dest) {
                                Ok(true) => ExitSlot::JumpDests(vec![dest]),
                                Ok(false) => ExitSlot::Top,
                                Err(_) => return ExitReachability::MayReturnOrDynamic,
                            }
                        } else {
                            ExitSlot::Top
                        };
                        stack.push(slot);
                        pc + 1 + len
                    }
                    opcode::DUP1..=opcode::DUP16 => {
                        let depth = usize::from(op - opcode::DUP1) + 1;
                        let Some(idx) = stack.len().checked_sub(depth) else {
                            reaches_trap = true;
                            break;
                        };
                        let slot = stack[idx].clone();
                        stack.push(slot);
                        pc + 1
                    }
                    opcode::SWAP1..=opcode::SWAP16 => {
                        let depth = usize::from(op - opcode::SWAP1) + 1;
                        let Some(other) = stack.len().checked_sub(depth + 1) else {
                            reaches_trap = true;
                            break;
                        };
                        let top = stack.len() - 1;
                        stack.swap(top, other);
                        pc + 1
                    }
                    opcode::POP => {
                        if stack.pop().is_none() {
                            reaches_trap = true;
                            break;
                        }
                        pc + 1
                    }
                    opcode::JUMP => {
                        let Some(target) = stack.pop() else {
                            reaches_trap = true;
                            break;
                        };
                        match target {
                            ExitSlot::JumpDests(dests) => nexts.extend(dests),
                            ExitSlot::Top => return ExitReachability::MayReturnOrDynamic,
                        }
                        break;
                    }
                    opcode::JUMPI => {
                        let Some(target) = stack.pop() else {
                            reaches_trap = true;
                            break;
                        };
                        if stack.pop().is_none() {
                            reaches_trap = true;
                            break;
                        }
                        nexts.push(pc + 1);
                        match target {
                            ExitSlot::JumpDests(dests) => nexts.extend(dests),
                            ExitSlot::Top => return ExitReachability::MayReturnOrDynamic,
                        }
                        break;
                    }
                    opcode::JUMPDEST => pc + 1,
                    _ => {
                        let Some(info) = OpCode::new(op) else {
                            reaches_trap = true;
                            break;
                        };
                        let inputs = info.inputs() as usize;
                        if stack.len() < inputs {
                            reaches_trap = true;
                            break;
                        }
                        stack.truncate(stack.len() - inputs);
                        stack.extend(std::iter::repeat_n(ExitSlot::Top, info.outputs() as usize));
                        pc + 1
                    }
                };

                if next_pc == header_pc {
                    return ExitReachability::MayReturnOrDynamic;
                }
                if forbidden_headers.contains(&(next_pc, stack.len())) {
                    reaches_normal_exit = true;
                    break;
                }
                match code.is_valid_jumpdest(next_pc) {
                    Ok(true) => {
                        nexts.push(next_pc);
                        break;
                    }
                    Ok(false) => {
                        pc = next_pc;
                    }
                    Err(_) => return ExitReachability::MayReturnOrDynamic,
                }
            }

            for next_pc in nexts {
                if next_pc == header_pc {
                    return ExitReachability::MayReturnOrDynamic;
                }
                if forbidden_headers.contains(&(next_pc, stack.len())) {
                    reaches_normal_exit = true;
                    continue;
                }
                if !enqueue(&mut table, &mut queue, &mut in_queue, next_pc, stack.clone()) {
                    return ExitReachability::MayReturnOrDynamic;
                }
            }
        }

        if reaches_normal_exit {
            ExitReachability::NormalExit
        } else if reaches_trap {
            ExitReachability::TrapOnly { visited_pcs: visited_pcs.into_iter().collect() }
        } else {
            ExitReachability::MayReturnOrDynamic
        }
    }

    /// Runs abstract stack CFG exploration starting at `header_pc` to determine whether
    /// `target_pc` lies in a loop headed by `header_pc`, and computes `body_pcs`,
    /// `trap_only_pcs`, and the exact `mod_stack`.
    fn scan_loop_cfg(
        &mut self,
        code: &SymCode,
        header_pc: usize,
        header_stack: &[SymExpr],
        target_pc: usize,
        forbidden_headers: &HashSet<(usize, usize)>,
        allow_cheatcode_calls: bool,
    ) -> Result<Option<LoopCfgInfo>, SymbolicError> {
        type AbstractState = (usize, Vec<AbstractSlot>);

        let height = header_stack.len();
        let init_stack = header_stack
            .iter()
            .enumerate()
            .map(|(i, expr)| AbstractSlot::Orig(i, expr.as_const()))
            .collect::<Vec<_>>();

        let mut index = HashMap::<AbstractState, usize>::default();
        let mut states = Vec::<AbstractState>::new();
        let mut block_pcs = Vec::<Vec<usize>>::new();
        let mut successors = Vec::<Vec<usize>>::new();
        let mut returns_to_header = Vec::<bool>::new();
        let mut contains_target = Vec::<bool>::new();
        let mut unsupported_state = Vec::<bool>::new();
        let mut dynamic_jump_state = Vec::<bool>::new();
        let mut orig_jump_state = Vec::<bool>::new();
        let mut terminating_trap = Vec::<bool>::new();
        let mut terminating_normal = Vec::<bool>::new();
        let mut pending = VecDeque::new();

        let start = (header_pc, init_stack);
        index.insert(start.clone(), 0);
        states.push(start);
        block_pcs.push(Vec::new());
        successors.push(Vec::new());
        returns_to_header.push(false);
        contains_target.push(false);
        unsupported_state.push(false);
        dynamic_jump_state.push(false);
        orig_jump_state.push(false);
        terminating_trap.push(false);
        terminating_normal.push(false);
        pending.push_back(0usize);

        let mut returning_stacks = Vec::<Vec<AbstractSlot>>::new();
        let mut exit_steps = 0;

        while let Some(current) = pending.pop_front() {
            self.check_timeout()?;
            if states.len() > MAX_LOOP_CFG_STATES {
                return Ok(None);
            }

            let (mut pc, mut stack) = states[current].clone();
            let mut nexts = Vec::new();

            // Execute one basic block straight-line until a branch, jump, halt, `header_pc`,
            // forbidden outer header, or subsequent `JUMPDEST`.
            loop {
                block_pcs[current].push(pc);
                if pc == target_pc {
                    contains_target[current] = true;
                }

                let op = match code.guarded_opcode(&mut self.cx, pc) {
                    Ok(GuardedOpcode::Concrete(op)) => op,
                    Ok(GuardedOpcode::End) => {
                        terminating_normal[current] = true;
                        break;
                    }
                    _ => return Ok(None),
                };

                let next_pc = match op {
                    opcode::STOP | opcode::RETURN => {
                        terminating_normal[current] = true;
                        break;
                    }
                    opcode::REVERT | opcode::INVALID => {
                        terminating_trap[current] = true;
                        break;
                    }
                    opcode::SELFDESTRUCT => {
                        unsupported_state[current] = true;
                        terminating_normal[current] = true;
                        break;
                    }
                    opcode::PUSH0..=opcode::PUSH32 => {
                        let len = usize::from(op - opcode::PUSH0);
                        let word = code.push_data_word(&mut self.cx, pc + 1, len);
                        stack.push(
                            word.as_const().map_or(AbstractSlot::Unknown, AbstractSlot::Const),
                        );
                        pc + 1 + len
                    }
                    opcode::DUP1..=opcode::DUP16 => {
                        let depth = usize::from(op - opcode::DUP1) + 1;
                        let Some(idx) = stack.len().checked_sub(depth) else {
                            terminating_trap[current] = true;
                            break;
                        };
                        let slot = stack[idx].clone();
                        stack.push(slot);
                        pc + 1
                    }
                    opcode::SWAP1..=opcode::SWAP16 => {
                        let depth = usize::from(op - opcode::SWAP1) + 1;
                        let Some(other) = stack.len().checked_sub(depth + 1) else {
                            terminating_trap[current] = true;
                            break;
                        };
                        let top = stack.len() - 1;
                        stack.swap(top, other);
                        pc + 1
                    }
                    opcode::POP => {
                        if stack.pop().is_none() {
                            terminating_trap[current] = true;
                            break;
                        }
                        pc + 1
                    }
                    opcode::JUMP => {
                        let Some(target) = stack.pop() else {
                            terminating_trap[current] = true;
                            break;
                        };
                        if matches!(target, AbstractSlot::Orig(_, _)) {
                            orig_jump_state[current] = true;
                        }
                        if let Some(dest) = target.as_usize() {
                            if code.is_valid_jumpdest(dest).is_ok_and(|valid| valid) {
                                nexts.push(dest);
                            } else {
                                terminating_trap[current] = true;
                            }
                        } else {
                            dynamic_jump_state[current] = true;
                        }
                        break;
                    }
                    opcode::JUMPI => {
                        let Some(target) = stack.pop() else {
                            terminating_trap[current] = true;
                            break;
                        };
                        if matches!(target, AbstractSlot::Orig(_, _)) {
                            orig_jump_state[current] = true;
                        }
                        if stack.pop().is_none() {
                            terminating_trap[current] = true;
                            break;
                        }
                        nexts.push(pc + 1);
                        if let Some(dest) = target.as_usize() {
                            if code.is_valid_jumpdest(dest).is_ok_and(|valid| valid) {
                                nexts.push(dest);
                            }
                        } else {
                            dynamic_jump_state[current] = true;
                        }
                        break;
                    }
                    opcode::JUMPDEST => pc + 1,
                    opcode::AND | opcode::OR | opcode::SHL | opcode::SHR => {
                        let (Some(a), Some(b)) = (stack.pop(), stack.pop()) else {
                            terminating_trap[current] = true;
                            break;
                        };
                        let folded = match (a.as_const(), b.as_const()) {
                            (Some(a), Some(b)) => match op {
                                opcode::AND => Some(a & b),
                                opcode::OR => Some(a | b),
                                opcode::SHL => usize::try_from(a).ok().map(|shift| {
                                    if shift >= 256 { U256::ZERO } else { b << shift }
                                }),
                                opcode::SHR => usize::try_from(a).ok().map(|shift| {
                                    if shift >= 256 { U256::ZERO } else { b >> shift }
                                }),
                                _ => None,
                            },
                            _ => None,
                        };
                        stack.push(folded.map_or(AbstractSlot::Unknown, AbstractSlot::Const));
                        pc + 1
                    }
                    opcode::CALL | opcode::STATICCALL => {
                        let inputs = if op == opcode::CALL { 7 } else { 6 };
                        let Some(target_idx) = stack.len().checked_sub(2) else {
                            terminating_trap[current] = true;
                            break;
                        };
                        let target_is_cheatcode = allow_cheatcode_calls
                            && stack[target_idx].as_const().is_some_and(|word| {
                                let addr = word_to_address(word);
                                addr == CHEATCODE_ADDRESS || addr == SYMBOLIC_VM_COMPAT_ADDRESS
                            });
                        if !target_is_cheatcode {
                            unsupported_state[current] = true;
                        }
                        if stack.len() < inputs {
                            terminating_trap[current] = true;
                            break;
                        }
                        stack.truncate(stack.len() - inputs);
                        stack.push(AbstractSlot::Unknown);
                        pc + 1
                    }
                    opcode::CALLCODE
                    | opcode::DELEGATECALL
                    | opcode::CREATE
                    | opcode::CREATE2
                    | opcode::LOG0..=opcode::LOG4 => {
                        unsupported_state[current] = true;
                        let Some(info) = OpCode::new(op) else {
                            terminating_trap[current] = true;
                            break;
                        };
                        let inputs = info.inputs() as usize;
                        if stack.len() < inputs {
                            terminating_trap[current] = true;
                            break;
                        }
                        stack.truncate(stack.len() - inputs);
                        stack.extend(std::iter::repeat_n(
                            AbstractSlot::Unknown,
                            info.outputs() as usize,
                        ));
                        pc + 1
                    }
                    _ => {
                        let Some(info) = OpCode::new(op) else {
                            terminating_trap[current] = true;
                            break;
                        };
                        let inputs = info.inputs() as usize;
                        if stack.len() < inputs {
                            terminating_trap[current] = true;
                            break;
                        }
                        stack.truncate(stack.len() - inputs);
                        stack.extend(std::iter::repeat_n(
                            AbstractSlot::Unknown,
                            info.outputs() as usize,
                        ));
                        pc + 1
                    }
                };

                if next_pc == header_pc
                    || forbidden_headers.contains(&(next_pc, stack.len()))
                    || code.is_valid_jumpdest(next_pc).is_ok_and(|valid| valid)
                {
                    nexts.push(next_pc);
                    break;
                }
                pc = next_pc;
            }

            let is_branch = nexts.len() > 1;
            for next_pc in nexts {
                if next_pc == header_pc {
                    returning_stacks.push(stack.clone());
                    returns_to_header[current] = true;
                    continue;
                }
                if forbidden_headers.contains(&(next_pc, stack.len())) {
                    terminating_normal[current] = true;
                    continue;
                }

                let next_state = (next_pc, stack.clone());
                if let Some(&next_idx) = index.get(&next_state) {
                    successors[current].push(next_idx);
                    continue;
                }

                // At conditional branches (`JUMPI`), prune post-loop continuations and trap-only
                // blocks before they enter the exact abstract-stack CFG.
                let reachability = if is_branch {
                    self.analyze_exit_reachability(
                        code,
                        header_pc,
                        next_pc,
                        &stack,
                        forbidden_headers,
                        &mut exit_steps,
                    )
                } else {
                    ExitReachability::MayReturnOrDynamic
                };

                let next_idx = states.len();
                if next_idx >= MAX_LOOP_CFG_STATES {
                    return Ok(None);
                }
                index.insert(next_state.clone(), next_idx);
                states.push(next_state);
                successors.push(Vec::new());
                returns_to_header.push(false);
                contains_target.push(false);
                unsupported_state.push(false);
                dynamic_jump_state.push(false);
                orig_jump_state.push(false);
                match reachability {
                    ExitReachability::NormalExit => {
                        block_pcs.push(vec![next_pc]);
                        terminating_trap.push(false);
                        terminating_normal.push(true);
                    }
                    ExitReachability::TrapOnly { visited_pcs } => {
                        block_pcs.push(visited_pcs);
                        terminating_trap.push(true);
                        terminating_normal.push(false);
                    }
                    ExitReachability::MayReturnOrDynamic => {
                        block_pcs.push(Vec::new());
                        terminating_trap.push(false);
                        terminating_normal.push(false);
                        pending.push_back(next_idx);
                    }
                }
                successors[current].push(next_idx);
            }
        }

        if returning_stacks.is_empty() {
            return Ok(None);
        }

        // Backward reachability: find all states that have a non-empty path back to `header_pc`.
        let mut predecessors = vec![Vec::new(); states.len()];
        for (src, nexts) in successors.iter().enumerate() {
            for &dst in nexts {
                predecessors[dst].push(src);
            }
        }
        let mut reaches_header = vec![false; states.len()];
        let mut work = Vec::new();
        for id in 0..states.len() {
            if returns_to_header[id] {
                reaches_header[id] = true;
                work.push(id);
            }
        }
        while let Some(node) = work.pop() {
            for &pred in &predecessors[node] {
                if !std::mem::replace(&mut reaches_header[pred], true) {
                    work.push(pred);
                }
            }
        }

        // Confirm `target_pc` lies on a cycle `header_pc ->* target_pc ->* header_pc`.
        let target_in_loop = (0..states.len()).any(|id| contains_target[id] && reaches_header[id]);
        if !target_in_loop {
            return Ok(None);
        }

        // If any jump on a cycle back to `header_pc` consumed an entry stack slot (`Orig`),
        // execution returned out of an internal helper function and re-entered `header_pc` from a
        // second call site; this `JUMPDEST` is a shared helper, not the enclosing loop header.
        if (0..states.len()).any(|id| reaches_header[id] && orig_jump_state[id]) {
            return Ok(None);
        }

        // Fail closed if any state in the loop (or dynamic jump reachable from the loop) is
        // unsupported or if any returning stack height disagrees with the entry height.
        for id in 0..states.len() {
            if reaches_header[id] && unsupported_state[id] {
                return Err(SymbolicError::Unsupported(
                    "loop body contains unsupported call, create, or effect",
                ));
            }
            if dynamic_jump_state[id] {
                return Err(SymbolicError::Unsupported(
                    "loop contains dynamic jump target that cannot be statically analyzed",
                ));
            }
        }
        for ret_stack in &returning_stacks {
            if ret_stack.len() != height {
                // A shared internal helper function called at different stack depths before and
                // after `target_pc` reaches itself at a different stack height; it is not the
                // enclosing loop header, so let `find_enclosing_loop` continue outward.
                return Ok(None);
            }
        }

        // Compute stack mod-set: every slot index not proven to remain `Orig(idx, _)` on all
        // returning paths.
        let mut mod_stack = Vec::new();
        for slot_idx in 0..height {
            let preserved = returning_stacks.iter().all(
                |ret| matches!(ret[slot_idx], AbstractSlot::Orig(orig, _) if orig == slot_idx),
            );
            if !preserved {
                mod_stack.push(slot_idx);
            }
        }

        let mut body_pcs = HashSet::default();
        body_pcs.insert(header_pc);
        for (id, pcs) in block_pcs.iter().enumerate() {
            if reaches_header[id] {
                body_pcs.extend(pcs.iter().copied());
            }
        }

        // Compute states that can reach a normal exit (anything outside `body_pcs` that is not a
        // pure trap/revert). A non-body PC is `trap_only` if none of its abstract states can reach
        // `header_pc` or a normal termination or a forbidden outer header.
        let mut reaches_non_trap = vec![false; states.len()];
        let mut work = Vec::new();
        for id in 0..states.len() {
            if reaches_header[id] || terminating_normal[id] {
                reaches_non_trap[id] = true;
                work.push(id);
            }
        }
        while let Some(node) = work.pop() {
            for &pred in &predecessors[node] {
                if !std::mem::replace(&mut reaches_non_trap[pred], true) {
                    work.push(pred);
                }
            }
        }
        let mut pc_has_non_trap = HashSet::<usize>::default();
        let mut pc_has_trap = HashSet::<usize>::default();
        for (id, pcs) in block_pcs.iter().enumerate() {
            if reaches_non_trap[id] {
                pc_has_non_trap.extend(pcs.iter().copied());
            } else if terminating_trap[id] || !successors[id].is_empty() {
                pc_has_trap.extend(pcs.iter().copied());
            }
        }
        let trap_only_pcs = pc_has_trap
            .into_iter()
            .filter(|pc| !body_pcs.contains(pc) && !pc_has_non_trap.contains(pc))
            .collect::<HashSet<_>>();

        Ok(Some(LoopCfgInfo { header_pc, body_pcs, trap_only_pcs, mod_stack }))
    }

    /// Builds a havoc'd state at `loop_cfg.header_pc` from `header_state`, assigning fresh
    /// symbolic values to every stack slot, memory range, and storage slot/account in `mod_set`.
    fn build_havoc_state(
        &mut self,
        executor: &ExecutorView<'_>,
        header_state: &PathState,
        loop_cfg: &LoopCfgInfo,
        mod_set: &LoopModSet,
    ) -> PathState {
        let mut havoc = header_state.clone();
        havoc.pc = loop_cfg.header_pc;
        havoc.frame.loop_header_snapshots.clear();
        // Havoc return data at the loop header because earlier iterations (including the
        // `loopInvariant` cheatcode call itself) overwrite the caller's return data buffer.
        let retdata_len = havoc.fresh_word(&mut self.cx, "loop_retdata_len");
        let retdata_arr = self.cx.intern(&format!("loop_retdata_bytes_{}", havoc.next_symbol));
        havoc.next_symbol += 1;
        let retdata_bytes = SymBytes::byte_array(
            &mut self.cx,
            retdata_arr,
            retdata_len.clone(),
            retdata_len.clone(),
        );
        havoc.frame.return_data = SymReturnData { len_word: retdata_len, bytes: retdata_bytes };
        for &slot_idx in &loop_cfg.mod_stack {
            let fresh = havoc.fresh_word(&mut self.cx, "loop_stack");
            havoc.stack.set(slot_idx, fresh);
        }
        for (&offset, &len) in &mod_set.mem_ranges {
            if len == 32 {
                let word = havoc.fresh_word(&mut self.cx, "loop_mem");
                let offset_expr = SymExpr::constant(&mut self.cx, U256::from(offset));
                havoc.memory.store_word_offset(&mut self.cx, offset_expr, word, offset);
            } else {
                let bytes = havoc.fresh_bytes(&mut self.cx, len);
                let bytes = SymBytes::exprs(&mut self.cx, bytes);
                havoc.memory.store_bytes(&mut self.cx, offset, bytes);
            }
        }
        if mod_set.expands_dynamic_msize {
            let loop_msize = havoc.fresh_word(&mut self.cx, "loop_msize");
            let align_mask = SymExpr::constant(&mut self.cx, U256::from(31));
            let aligned =
                SymExpr::binop(&mut self.cx, SymBinOp::And, loop_msize.clone(), align_mask);
            havoc.constraints.push(SymBoolExpr::eq_word_const(&mut self.cx, &aligned, U256::ZERO));
            havoc.constraints.push(SymBoolExpr::cmp_word_const(
                &mut self.cx,
                SymCmpOp::Ule,
                &loop_msize,
                U256::from(executor.memory_limit),
            ));
            havoc.memory.expand_to(&mut self.cx, loop_msize);
        }
        for &address in &mod_set.havoc_storage_accounts {
            let epoch = self.loop_invariant.alloc_havoc_epoch();
            havoc.world.havoc_account_storage(address, epoch);
        }
        for &(address, slot) in &mod_set.storage_slots {
            let fresh = havoc.fresh_word(&mut self.cx, "loop_sload");
            let key = SymExpr::constant(&mut self.cx, slot);
            havoc.world.sstore(address, key, fresh);
        }
        for &(address, slot) in &mod_set.tstorage_slots {
            let fresh = havoc.fresh_word(&mut self.cx, "loop_tload");
            let key = SymExpr::constant(&mut self.cx, slot);
            havoc.world.tstore(address, key, fresh);
        }
        havoc
    }

    /// Executes one fixpoint round of inductive loop verification from `havoc_state`.
    #[expect(clippy::too_many_arguments)]
    fn run_inductive_round(
        &mut self,
        executor: &ExecutorView<'_>,
        code: &SymCode,
        havoc_state: PathState,
        loop_cfg: &LoopCfgInfo,
        call_pc: usize,
        used_paths: usize,
        pre_loop_msize: Option<usize>,
        mod_set: &mut LoopModSet,
    ) -> Result<InductiveRoundResult, SymbolicError> {
        let prev_hook = std::mem::replace(
            &mut self.loop_invariant.hook,
            InductiveHook::Inductive { target_call_pc: call_pc, captured_cond: None },
        );
        let result = self.run_inductive_round_inner(
            executor,
            code,
            havoc_state,
            loop_cfg,
            call_pc,
            used_paths,
            pre_loop_msize,
            mod_set,
        );
        self.loop_invariant.hook = prev_hook;
        result
    }

    #[expect(clippy::too_many_arguments)]
    fn run_inductive_round_inner(
        &mut self,
        executor: &ExecutorView<'_>,
        code: &SymCode,
        havoc_state: PathState,
        loop_cfg: &LoopCfgInfo,
        call_pc: usize,
        used_paths: usize,
        pre_loop_msize: Option<usize>,
        mod_set: &mut LoopModSet,
    ) -> Result<InductiveRoundResult, SymbolicError> {
        let mut queue = VecDeque::new();
        queue.push_back((havoc_state, IndPhase::BeforeInvariant));
        let mut post_loop_states = Vec::new();
        let mut body_reverts = Vec::new();
        let mut body_failures = Vec::new();
        let mut saw_assume_rejected = false;
        let mut expanded = false;
        let mut total_steps = 0usize;
        let mut explored_paths = 0usize;
        let depth_limit = self.config.execution_depth() as usize;

        while let Some((mut state, mut phase)) = queue.pop_front() {
            if !self.deferred_path_is_feasible(&mut state)? {
                continue;
            }
            explored_paths += 1;
            if explored_paths > MAX_INDUCTIVE_PATHS {
                return Err(SymbolicError::Unsupported(
                    "loopInvariant body exceeded inductive path budget",
                ));
            }

            let mut first_step_at_header =
                state.pc == loop_cfg.header_pc && matches!(phase, IndPhase::BeforeInvariant);

            loop {
                self.check_timeout()?;
                total_steps += 1;
                if total_steps > MAX_INDUCTIVE_STEPS || state.depth >= depth_limit {
                    return Err(SymbolicError::Unsupported(
                        "loopInvariant body exceeded inductive step budget",
                    ));
                }

                // Check if execution exited the loop (excluding in-loop trap/panic blocks).
                if !loop_cfg.body_pcs.contains(&state.pc)
                    && !loop_cfg.trap_only_pcs.contains(&state.pc)
                {
                    match phase {
                        IndPhase::BeforeInvariant => {
                            // 0-iteration exits were already explored from the concrete entry
                            // state before `loopInvariant` was reached.
                            break;
                        }
                        IndPhase::AfterInvariant { .. } => {
                            if self
                                .loop_body_has_nonfatal_assertion_failure(executor, &mut state)?
                            {
                                body_failures.push(state);
                            } else {
                                post_loop_states.push(state);
                            }
                            break;
                        }
                    }
                }

                // Detect back-edges returning to `header_pc`.
                if state.pc == loop_cfg.header_pc {
                    if first_step_at_header {
                        first_step_at_header = false;
                    } else {
                        match phase {
                            IndPhase::BeforeInvariant => {
                                return Err(SymbolicError::Unsupported(
                                    "loop back-edge bypassed loopInvariant",
                                ));
                            }
                            IndPhase::AfterInvariant { back_edges } => {
                                if back_edges >= 1 {
                                    return Err(SymbolicError::Unsupported(
                                        "loop iteration reached header twice without re-entering loopInvariant",
                                    ));
                                }
                                phase = IndPhase::AfterInvariant { back_edges: back_edges + 1 };
                            }
                        }
                    }
                }

                let Some(op) = code.opcode(&mut self.cx, state.pc)? else {
                    if matches!(phase, IndPhase::AfterInvariant { .. }) {
                        if self.loop_body_has_nonfatal_assertion_failure(executor, &mut state)? {
                            body_failures.push(state);
                        } else {
                            post_loop_states.push(state);
                        }
                    }
                    break;
                };

                // Record writes and fail closed on unsupported side effects inside the loop.
                if self.observe_inductive_op(&state, op, call_pc, pre_loop_msize, mod_set)? {
                    expanded = true;
                }

                state.depth += 1;
                let mut forks = VecDeque::new();
                let outcome = self.step(executor, code, &mut state, &mut forks, used_paths, op)?;
                self.check_timeout()?;
                for forked in forks {
                    queue.push_back((forked, phase));
                }

                // Handle captured `loopInvariant(cond)` condition if this step ran `call_pc`.
                if let Some(cond) = self.loop_invariant.take_captured_cond() {
                    match phase {
                        IndPhase::BeforeInvariant => {
                            let (assumed_constraints, feasible) =
                                self.constraints_with_condition(&state, cond)?;
                            if !feasible {
                                break;
                            }
                            state.constraints = assumed_constraints;
                            phase = IndPhase::AfterInvariant { back_edges: 0 };
                        }
                        IndPhase::AfterInvariant { back_edges } => {
                            if back_edges != 1 {
                                return Err(SymbolicError::Unsupported(
                                    "loopInvariant reached again without completing a loop iteration",
                                ));
                            }
                            // Inductive step entailment check: `!cond` must be UNSAT!
                            let not_cond = cond.not(&mut self.cx);
                            let (_, violated) =
                                self.constraints_with_condition(&state, not_cond)?;
                            if violated {
                                debug!(
                                    header_pc = loop_cfg.header_pc,
                                    call_pc, "loopInvariant inductive step failed"
                                );
                                return Err(SymbolicError::Unsupported(
                                    "loop invariant is not inductive",
                                ));
                            }
                            // Check non-fatal assertion failures (e.g. `vm.assertTrue` with
                            // `assertions_revert = false`) before pruning this back-edge.
                            if self
                                .loop_body_has_nonfatal_assertion_failure(executor, &mut state)?
                            {
                                body_failures.push(state);
                                break;
                            }
                            // Invariant preserved along this iteration; prune back-edge.
                            break;
                        }
                    }
                }

                if !self.completed_path_is_feasible(executor, &mut state, outcome)? {
                    break;
                }

                match outcome {
                    StepOutcome::Continue => {}
                    StepOutcome::Forked => break,
                    StepOutcome::AssumeRejected => {
                        saw_assume_rejected = true;
                        break;
                    }
                    StepOutcome::Revert => {
                        if matches!(phase, IndPhase::AfterInvariant { .. }) {
                            if state.call_depth == 0
                                && self.loop_body_has_nonfatal_assertion_failure(
                                    executor, &mut state,
                                )?
                            {
                                body_failures.push(state);
                            } else {
                                state.pending_loop_outcome = Some(PendingLoopOutcome::Revert);
                                body_reverts.push(state);
                            }
                        }
                        break;
                    }
                    StepOutcome::Skipped => {
                        return Err(SymbolicError::Unsupported(
                            "vm.skip inside loopInvariant body",
                        ));
                    }
                    StepOutcome::Halt => {
                        if matches!(phase, IndPhase::AfterInvariant { .. }) {
                            if self
                                .loop_body_has_nonfatal_assertion_failure(executor, &mut state)?
                            {
                                body_failures.push(state);
                            } else {
                                state.pending_loop_outcome = Some(PendingLoopOutcome::Halt);
                                post_loop_states.push(state);
                            }
                        }
                        break;
                    }
                    StepOutcome::Failure | StepOutcome::ExceptionalHalt => {
                        if matches!(phase, IndPhase::AfterInvariant { .. }) {
                            body_failures.push(state);
                        }
                        break;
                    }
                }
            }
        }

        Ok(InductiveRoundResult {
            expanded,
            post_loop_states,
            body_reverts,
            body_failures,
            saw_assume_rejected,
        })
    }

    /// Returns whether `state` has a feasible non-fatal assertion failure (either via
    /// `state.assertion_failed` or a satisfiably nonzero `GLOBAL_FAIL_SLOT` on
    /// `CHEATCODE_ADDRESS`), constraining `state` to that failure when detected.
    fn loop_body_has_nonfatal_assertion_failure(
        &mut self,
        executor: &ExecutorView<'_>,
        state: &mut PathState,
    ) -> Result<bool, SymbolicError> {
        if state.invariant_assume {
            return Ok(false);
        }
        if state.assertion_failed {
            return Ok(true);
        }
        self.global_fail_slot_set(executor, state)
    }

    /// Inspects an opcode about to execute inside an inductive loop iteration, recording any
    /// memory or storage writes into `mod_set` and rejecting unsupported effects.
    fn observe_inductive_op(
        &mut self,
        state: &PathState,
        op: u8,
        call_pc: usize,
        pre_loop_msize: Option<usize>,
        mod_set: &mut LoopModSet,
    ) -> Result<bool, SymbolicError> {
        match op {
            opcode::MSTORE | opcode::MSTORE8 => {
                let len = if op == opcode::MSTORE { 32 } else { 1 };
                let offset = state.stack.peek(0)?;
                let Some(offset) = state
                    .constrained_word(&mut self.cx, offset)
                    .and_then(|v| usize::try_from(v).ok())
                else {
                    return Err(SymbolicError::Unsupported(
                        "loopInvariant body writes memory at symbolic offset",
                    ));
                };
                Ok(mod_set.record_mem_write(offset, len))
            }
            opcode::MCOPY | opcode::CALLDATACOPY | opcode::CODECOPY | opcode::RETURNDATACOPY => {
                let offset = state.stack.peek(0)?;
                let size = state.stack.peek(2)?;
                let (Some(offset), Some(size)) = (
                    state
                        .constrained_word(&mut self.cx, offset)
                        .and_then(|v| usize::try_from(v).ok()),
                    state
                        .constrained_word(&mut self.cx, size)
                        .and_then(|v| usize::try_from(v).ok()),
                ) else {
                    return Err(SymbolicError::Unsupported(
                        "loopInvariant body copies memory with symbolic offset or size",
                    ));
                };
                if size > 1024 {
                    return Err(SymbolicError::Unsupported(
                        "loopInvariant body copies large memory region",
                    ));
                }
                Ok(mod_set.record_mem_write(offset, size))
            }
            opcode::EXTCODECOPY => {
                let offset = state.stack.peek(1)?;
                let size = state.stack.peek(3)?;
                let (Some(offset), Some(size)) = (
                    state
                        .constrained_word(&mut self.cx, offset)
                        .and_then(|v| usize::try_from(v).ok()),
                    state
                        .constrained_word(&mut self.cx, size)
                        .and_then(|v| usize::try_from(v).ok()),
                ) else {
                    return Err(SymbolicError::Unsupported(
                        "loopInvariant body copies extcode with symbolic offset or size",
                    ));
                };
                if size > 1024 {
                    return Err(SymbolicError::Unsupported(
                        "loopInvariant body copies large extcode region",
                    ));
                }
                Ok(mod_set.record_mem_write(offset, size))
            }
            opcode::MLOAD | opcode::KECCAK256 => {
                let expands = self.op_may_expand_msize(state, op, pre_loop_msize)?;
                Ok(expands && mod_set.record_dynamic_msize())
            }
            opcode::MSIZE => Err(SymbolicError::Unsupported("loopInvariant body reads MSIZE")),
            opcode::SSTORE => {
                let key = state.stack.peek(0)?;
                let address = state.storage_address;
                if let Some(slot) = state.constrained_word(&mut self.cx, key) {
                    Ok(mod_set.record_storage_slot(address, slot))
                } else {
                    Ok(mod_set.record_havoc_account(address))
                }
            }
            opcode::TSTORE => {
                let key = state.stack.peek(0)?;
                let address = state.storage_address;
                if let Some(slot) = state.constrained_word(&mut self.cx, key) {
                    Ok(mod_set.record_tstorage_slot(address, slot))
                } else {
                    Err(SymbolicError::Unsupported(
                        "loopInvariant body writes symbolic transient storage slot",
                    ))
                }
            }
            opcode::CALL | opcode::STATICCALL => {
                if state.pc == call_pc {
                    return Ok(false);
                }
                // Only allow pure cheatcode assertions or `vm.assume` inside a loop body.
                let target = state.stack.peek(1)?;
                let is_cheatcode = state.constrained_word(&mut self.cx, target).is_some_and(|w| {
                    let addr = word_to_address(w);
                    addr == CHEATCODE_ADDRESS || addr == SYMBOLIC_VM_COMPAT_ADDRESS
                });
                if !is_cheatcode {
                    return Err(SymbolicError::Unsupported(
                        "loopInvariant body performs external CALL",
                    ));
                }
                // Verify the cheatcode selector is a pure assertion or `assume`.
                let in_offset_idx = if op == opcode::CALL { 3 } else { 2 };
                let in_size_idx = if op == opcode::CALL { 4 } else { 3 };
                let in_offset = state.stack.peek(in_offset_idx)?;
                let in_size = state.stack.peek(in_size_idx)?;
                let selector = state
                    .constrained_word(&mut self.cx, in_offset)
                    .and_then(|off| usize::try_from(off).ok())
                    .filter(|_| {
                        state
                            .constrained_word(&mut self.cx, in_size)
                            .is_some_and(|sz| sz >= U256::from(4))
                    })
                    .and_then(|off| state.memory.read_concrete(&mut self.cx, off, 4).ok())
                    .and_then(|bytes| <[u8; 4]>::try_from(bytes).ok());
                let allowed = selector.is_some_and(|sel| {
                    sel == Vm::assumeCall::SELECTOR
                        || sel == Vm::loopInvariantCall::SELECTOR
                        || Vm::VmCalls::name_by_selector(sel)
                            .is_some_and(|name| name.starts_with("assert"))
                });
                if !allowed {
                    return Err(SymbolicError::Unsupported(
                        "unsupported cheatcode inside loopInvariant body",
                    ));
                }
                Ok(false)
            }
            opcode::CALLCODE
            | opcode::DELEGATECALL
            | opcode::CREATE
            | opcode::CREATE2
            | opcode::SELFDESTRUCT
            | opcode::LOG0..=opcode::LOG4 => Err(SymbolicError::Unsupported(
                "loopInvariant body contains unsupported call, create, or log opcode",
            )),
            _ => Ok(false),
        }
    }

    /// Marks that a symbolic `JUMPI` controlling a loop was seen, so the executor knows a CHC
    /// retry pass may help if the run hits `PathLimit` or `DepthLimit`.
    pub(super) fn note_potential_chc_loop(
        &mut self,
        code: &SymCode,
        state: &PathState,
        dest: usize,
        branch_pc: usize,
    ) {
        if self.loop_invariant.chc_candidate_seen
            || self.loop_invariant.chc_enabled
            || self.config.loop_bound.is_some()
            || state.call_depth != 0
            || self.equivalence.is_some()
        {
            return;
        }
        if self.has_chc_loop_cycle(code, branch_pc, dest) {
            self.loop_invariant.chc_candidate_seen = true;
        }
    }

    /// Returns whether either arm of the `JUMPI` at `branch_pc` (with taken destination `dest`)
    /// can reach `branch_pc` again through CHC-allowed opcodes, cached per `(code, branch_pc,
    /// dest)`.
    fn has_chc_loop_cycle(&mut self, code: &SymCode, branch_pc: usize, dest: usize) -> bool {
        let key = (code.bytes().clone(), branch_pc, dest);
        if let Some(&is_loop) = self.loop_invariant.chc_loop_sites.get(&key) {
            return is_loop;
        }
        let is_loop = if self
            .loop_header_candidates_for_code(code)
            .is_some_and(|candidates| candidates.is_empty())
        {
            false
        } else {
            self.scan_chc_loop_cycle(code, branch_pc, dest)
        };
        self.loop_invariant.chc_loop_sites.insert(key, is_loop);
        is_loop
    }

    /// Scans forward from both arms of the `JUMPI` at `branch_pc` with a lightweight abstract
    /// stack of pushed jump destinations to detect whether a back edge closes a cycle to
    /// `branch_pc` through CHC-allowed opcodes.
    fn scan_chc_loop_cycle(&mut self, code: &SymCode, branch_pc: usize, dest: usize) -> bool {
        type Abstract = (usize, Vec<Option<usize>>);
        let starts = [(dest, Vec::new()), (branch_pc + 1, Vec::new())];
        let mut seen = HashSet::<Abstract>::default();
        let mut pending = Vec::new();
        for start in starts {
            if start.0 == branch_pc {
                return true;
            }
            if seen.insert(start.clone()) {
                pending.push(start);
            }
        }
        while let Some((pc, mut stack)) = pending.pop() {
            if seen.len() > MAX_CHC_LOOP_SCAN {
                return false;
            }
            let op = match code.guarded_opcode(&mut self.cx, pc) {
                Ok(GuardedOpcode::Concrete(op)) => op,
                Ok(GuardedOpcode::End) => continue,
                _ => return false,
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
                    }
                    if op == opcode::JUMPI {
                        nexts.push(pc + 1);
                    }
                }
                opcode::JUMPDEST => nexts.push(pc + 1),
                opcode::STOP
                | opcode::RETURN
                | opcode::REVERT
                | opcode::INVALID
                | opcode::SELFDESTRUCT => {}
                _ if is_chc_disallowed_loop_op(op) => {}
                _ => {
                    if let Some(info) = OpCode::new(op) {
                        let inputs = usize::from(info.inputs());
                        let outputs = usize::from(info.outputs());
                        stack.truncate(stack.len().saturating_sub(inputs));
                        stack.resize(stack.len() + outputs, None);
                        nexts.push(pc + 1);
                    }
                }
            }
            let known_from = stack.iter().position(Option::is_some).unwrap_or(stack.len());
            stack.drain(..known_from);
            for next in nexts {
                if next == branch_pc {
                    return true;
                }
                let state = (next, stack.clone());
                if seen.insert(state.clone()) {
                    pending.push(state);
                }
            }
        }
        false
    }

    /// Retries a stateless proof that hit `PathLimit` or `DepthLimit` with automatic CHC loop
    /// verification via Z3 Spacer. Replaces `first` only if the CHC pass proves the test `Safe`.
    pub(super) fn retry_with_chc_loops(
        &mut self,
        input: &SymbolicRunInput<'_>,
        first: SymbolicRunResult,
        completed_paths: usize,
    ) -> SymbolicRunResult {
        if !self.stateless_retry_safe
            || !self.loop_invariant.chc_candidate_seen()
            || !self.loop_invariant.first_pass_had_normal_path
            || input.fuzz_fail_on_revert.is_some()
            || self.config.loop_bound.is_some()
            || self.check_timeout().is_err()
        {
            return first;
        }

        debug!(completed_paths, "retrying unbounded loop proof with Z3 Spacer CHC");
        let deadline = self.deadline;
        self.start_timeout_if_unset();
        self.deferred_incomplete = None;
        self.dropped_paths = 0;
        self.loop_invariant.chc_enabled = true;
        self.loop_invariant.chc_failed_sites.clear();
        let mut chc_paths = 0;
        let chc_result = self.run_inner(input, None, &mut chc_paths);
        self.loop_invariant.chc_enabled = false;
        self.set_deadline(deadline);

        let decided = matches!(chc_result, Ok(SymbolicRunResult::Safe { .. }));
        let mut result = match chc_result {
            Ok(result) if decided => result,
            _ => {
                debug!(chc_paths, "CHC loop verification left the run undecided");
                first
            }
        };
        let (SymbolicRunResult::Safe { stats, .. }
        | SymbolicRunResult::Counterexample { stats, .. }
        | SymbolicRunResult::Incomplete { stats, .. }
        | SymbolicRunResult::Skipped { stats, .. }) = &mut result;
        let extra_paths = if decided { stats.paths } else { chc_paths };
        *stats = self.stats_with_paths(completed_paths + extra_paths);
        result
    }

    /// Attempts to prove safety of a pure/simple unbounded loop at a symbolic `JUMPI` using Z3
    /// Spacer CHC when the automatic CHC retry pass is enabled.
    ///
    /// Returns `Ok(Some(StepOutcome::Halt))` if Z3 Spacer proved every feasible iteration count
    /// safe (with at least one non-reverting exit path), or `Ok(None)` to fall back cleanly to
    /// normal symbolic execution.
    pub(super) fn try_prove_loop_with_chc(
        &mut self,
        executor: &ExecutorView<'_>,
        code: &SymCode,
        state: &mut PathState,
        used_paths: usize,
        branch_pc: usize,
    ) -> Result<Option<StepOutcome>, SymbolicError> {
        if !self.loop_invariant.chc_enabled
            || self.loop_invariant.chc_extracting
            || self.loop_invariant.is_inductive_active()
            || self.summary_extraction.is_some()
            || self.config.loop_bound.is_some()
            || state.call_depth != 0
            || !state.satisfies_branch_target()
            || self.equivalence.is_some()
        {
            return Ok(None);
        }
        let site = (code.bytes().clone(), branch_pc);
        if self.loop_invariant.chc_failed_sites.contains(&site) {
            return Ok(None);
        }

        let (header_state, loop_cfg) = match self.find_enclosing_loop(code, state, branch_pc, false)
        {
            Ok(Some(found)) => found,
            Ok(None) => {
                self.loop_invariant.chc_failed_sites.insert(site);
                return Ok(None);
            }
            Err(err @ SymbolicError::Timeout(_)) => return Err(err),
            Err(err) => {
                debug!(branch_pc, %err, "CHC loop CFG analysis failed; skipping site");
                self.loop_invariant.chc_failed_sites.insert(site);
                return Ok(None);
            }
        };
        if loop_cfg.mod_stack.is_empty() {
            self.loop_invariant.chc_failed_sites.insert(site);
            return Ok(None);
        }

        // Only handle pure-stack arithmetic loops (no memory/storage/call mutations inside the
        // loop) so the CHC transition system is exact and compact.
        let mut havoc_state = header_state.clone();
        havoc_state.pc = loop_cfg.header_pc;
        havoc_state.frame.loop_header_snapshots.clear();

        let mut state_vars = Vec::with_capacity(loop_cfg.mod_stack.len());
        let mut init_values = Vec::with_capacity(loop_cfg.mod_stack.len());
        for &slot_idx in &loop_cfg.mod_stack {
            init_values.push(header_state.stack.as_slice()[slot_idx].clone());
            let fresh = havoc_state.fresh_word(&mut self.cx, "chc_s");
            let Some(sym) = fresh.as_var() else {
                self.loop_invariant.chc_failed_sites.insert(site);
                return Ok(None);
            };
            state_vars.push(sym);
            havoc_state.stack.set(slot_idx, fresh);
        }

        let base_next_symbol = havoc_state.next_symbol;
        let max_param_symbol_id = self.cx.max_symbol_id();

        let saved_deferred = self.deferred_incomplete.take();
        let saved_dropped_paths = self.dropped_paths;
        self.loop_invariant.chc_extracting = true;
        let extracted = (|| -> Result<Option<ChcExtracted>, SymbolicError> {
            let Some(step) = self.extract_chc_loop_step(
                executor,
                code,
                havoc_state,
                &loop_cfg,
                used_paths,
                base_next_symbol,
            )?
            else {
                return Ok(None);
            };
            if step.transitions.is_empty() || step.exits.is_empty() {
                return Ok(None);
            }
            let mut bad_queries = step.in_loop_bad;
            let mut post_ok_paths = 0usize;
            for (exit_state, already_halted) in step.exits {
                let Some((exit_bad, ok_count)) = self.extract_chc_post_loop_bad(
                    executor,
                    code,
                    exit_state,
                    already_halted,
                    used_paths,
                    step.expands_msize,
                )?
                else {
                    return Ok(None);
                };
                bad_queries.extend(exit_bad);
                post_ok_paths += ok_count;
            }
            Ok(Some(ChcExtracted { transitions: step.transitions, bad_queries, post_ok_paths }))
        })();
        self.loop_invariant.chc_extracting = false;
        let extraction_deferred = self.deferred_incomplete.take();
        self.deferred_incomplete = saved_deferred;
        self.dropped_paths = saved_dropped_paths;

        let ChcExtracted { transitions, bad_queries, post_ok_paths } = match extracted {
            Ok(Some(extracted)) if extraction_deferred.is_none() => extracted,
            Ok(_) => {
                self.loop_invariant.chc_failed_sites.insert(site);
                return Ok(None);
            }
            Err(err @ SymbolicError::Timeout(_)) => return Err(err),
            Err(err) => {
                debug!(branch_pc, %err, "CHC loop extraction failed; skipping site");
                self.loop_invariant.chc_failed_sites.insert(site);
                return Ok(None);
            }
        };

        if post_ok_paths == 0 {
            // Every exit path reverted; do not turn RevertAll into Safe.
            self.loop_invariant.chc_failed_sites.insert(site);
            return Ok(None);
        }

        if bad_queries.is_empty() {
            // No failure is reachable from any loop iteration or exit path; every halting exit
            // path has already settled pending cheatcode expectations.
            debug!(header_pc = loop_cfg.header_pc, "CHC loop has no reachable failure paths");
            state.clear_expectations();
            return Ok(Some(StepOutcome::Halt));
        }

        let problem = ChcProblem {
            state_vars,
            max_param_symbol_id,
            init_values,
            init_constraints: header_state.constraints,
            transitions,
            bad_queries,
        };
        match self.solver.solve_chc(&self.cx, &problem) {
            ChcResult::Safe => {
                debug!(
                    header_pc = loop_cfg.header_pc,
                    transitions = problem.transitions.len(),
                    queries = problem.bad_queries.len(),
                    "Z3 Spacer CHC proved unbounded loop safe"
                );
                state.clear_expectations();
                Ok(Some(StepOutcome::Halt))
            }
            ChcResult::Unsafe | ChcResult::Unknown => {
                debug!(
                    header_pc = loop_cfg.header_pc,
                    "Z3 Spacer CHC did not prove loop safe; failing closed"
                );
                self.loop_invariant.chc_failed_sites.insert(site);
                Ok(None)
            }
        }
    }

    /// Returns whether `MLOAD` or `KECCAK256` about to execute on `state` can expand `MSIZE`
    /// beyond `pre_loop_msize`.
    fn op_may_expand_msize(
        &mut self,
        state: &PathState,
        op: u8,
        pre_loop_msize: Option<usize>,
    ) -> Result<bool, SymbolicError> {
        match op {
            opcode::MLOAD => {
                let offset = state.stack.peek(0)?;
                Ok(
                    match state
                        .constrained_word(&mut self.cx, offset)
                        .and_then(|v| usize::try_from(v).ok())
                    {
                        Some(offset) => {
                            let needed = SymMemory::size_after_access(offset, 32);
                            pre_loop_msize.is_none_or(|base| needed > base)
                        }
                        None => true,
                    },
                )
            }
            opcode::KECCAK256 => {
                let offset = state.stack.peek(0)?;
                let size = state.stack.peek(1)?;
                let concrete_size = state.constrained_word(&mut self.cx, size);
                if concrete_size == Some(U256::ZERO) {
                    return Ok(false);
                }
                Ok(
                    match (
                        state
                            .constrained_word(&mut self.cx, offset)
                            .and_then(|v| usize::try_from(v).ok()),
                        concrete_size.and_then(|v| usize::try_from(v).ok()),
                    ) {
                        (Some(offset), Some(size)) => {
                            let needed = SymMemory::size_after_access(offset, size);
                            pre_loop_msize.is_none_or(|base| needed > base)
                        }
                        _ => true,
                    },
                )
            }
            _ => Ok(false),
        }
    }

    /// Explores one symbolic iteration from `havoc_state` at `loop_cfg.header_pc` to extract
    /// back-edge transitions, post-loop exit states, and in-loop failure conditions.
    fn extract_chc_loop_step(
        &mut self,
        executor: &ExecutorView<'_>,
        code: &SymCode,
        havoc_state: PathState,
        loop_cfg: &LoopCfgInfo,
        used_paths: usize,
        base_next_symbol: usize,
    ) -> Result<Option<ChcLoopStep>, SymbolicError> {
        let header_msize = havoc_state.memory.size_word(&mut self.cx);
        let pre_loop_msize = header_msize.as_const().and_then(|v| usize::try_from(v).ok());
        let mut queue = VecDeque::new();
        queue.push_back((havoc_state, true));
        let mut transitions = Vec::new();
        let mut exits = Vec::new();
        let mut in_loop_bad = Vec::new();
        let mut expands_msize = false;
        let mut steps = 0usize;
        let mut paths = 0usize;

        while let Some((mut state, mut at_start)) = queue.pop_front() {
            if !self.deferred_path_is_feasible(&mut state)? {
                continue;
            }
            paths += 1;
            if paths > MAX_CHC_ITER_PATHS {
                return Ok(None);
            }

            loop {
                self.check_timeout()?;
                steps += 1;
                if steps > MAX_CHC_ITER_STEPS {
                    return Ok(None);
                }

                if state.pc == loop_cfg.header_pc {
                    if at_start {
                        at_start = false;
                    } else {
                        if state.next_symbol != base_next_symbol
                            || state.stack.len()
                                < loop_cfg.mod_stack.iter().copied().max().unwrap_or(0) + 1
                        {
                            return Ok(None);
                        }
                        let next_values = loop_cfg
                            .mod_stack
                            .iter()
                            .map(|&idx| state.stack.as_slice()[idx].clone())
                            .collect();
                        let constraints = state.constraints.clone();
                        transitions.push(ChcTransition { constraints, next_values });
                        break;
                    }
                }

                if !loop_cfg.body_pcs.contains(&state.pc)
                    && !loop_cfg.trap_only_pcs.contains(&state.pc)
                {
                    if state.next_symbol != base_next_symbol {
                        return Ok(None);
                    }
                    exits.push((state, false));
                    break;
                }

                let Some(op) = code.opcode(&mut self.cx, state.pc)? else {
                    exits.push((state, true));
                    break;
                };

                // Reject any memory/storage/call/log/create mutations or `MSIZE` reads inside the
                // CHC loop body (allow `MSTORE` inside `trap_only_pcs`, which only encodes
                // Solidity Panic revert payloads immediately before `REVERT`).
                let in_trap = loop_cfg.trap_only_pcs.contains(&state.pc);
                if !in_trap {
                    if is_chc_disallowed_loop_op(op) {
                        return Ok(None);
                    }
                    if !expands_msize && self.op_may_expand_msize(&state, op, pre_loop_msize)? {
                        expands_msize = true;
                    }
                }

                state.depth += 1;
                let mut forks = VecDeque::new();
                let outcome = self.step(executor, code, &mut state, &mut forks, used_paths, op)?;
                self.check_timeout()?;
                if !in_trap
                    && !expands_msize
                    && state.memory.size_word(&mut self.cx) != header_msize
                {
                    expands_msize = true;
                }
                for forked in forks {
                    if !in_trap
                        && !expands_msize
                        && forked.memory.size_word(&mut self.cx) != header_msize
                    {
                        expands_msize = true;
                    }
                    queue.push_back((forked, false));
                }

                if !self.completed_path_is_feasible(executor, &mut state, outcome)? {
                    break;
                }
                match outcome {
                    StepOutcome::Continue => {}
                    StepOutcome::Forked | StepOutcome::AssumeRejected | StepOutcome::Revert => {
                        break;
                    }
                    StepOutcome::Skipped => return Ok(None),
                    StepOutcome::Halt => {
                        exits.push((state, true));
                        break;
                    }
                    StepOutcome::Failure | StepOutcome::ExceptionalHalt => {
                        let constraints = state.constraints.clone();
                        in_loop_bad.push(ChcBadQuery { constraints });
                        break;
                    }
                }
            }
        }

        Ok(Some(ChcLoopStep { transitions, exits, in_loop_bad, expands_msize }))
    }

    /// Symbolically explores post-loop code from `exit_state` to collect all failing path
    /// conditions and verify at least one normal exit path exists.
    fn extract_chc_post_loop_bad(
        &mut self,
        executor: &ExecutorView<'_>,
        code: &SymCode,
        mut exit_state: PathState,
        already_halted: bool,
        used_paths: usize,
        reject_msize: bool,
    ) -> Result<Option<(Vec<ChcBadQuery>, usize)>, SymbolicError> {
        if already_halted {
            if !self.deferred_path_is_feasible(&mut exit_state)? {
                return Ok(Some((Vec::new(), 0)));
            }
            if !self.completed_path_is_feasible(executor, &mut exit_state, StepOutcome::Halt)? {
                return Ok(Some((Vec::new(), 0)));
            }
            if self.global_fail_slot_set(executor, &mut exit_state)?
                || self.legacy_failed(executor, &mut exit_state)?
            {
                return Ok(Some((vec![ChcBadQuery { constraints: exit_state.constraints }], 0)));
            }
            if !exit_state.settle_expectations() {
                return Ok(None);
            }
            return Ok(Some((Vec::new(), 1)));
        }

        let mut queue = VecDeque::new();
        queue.push_back(exit_state);
        let mut bad_queries = Vec::new();
        let mut ok_paths = 0usize;
        let mut steps = 0usize;
        let mut paths = 0usize;
        let depth_limit = self.config.execution_depth() as usize;

        while let Some(mut state) = queue.pop_front() {
            if !self.deferred_path_is_feasible(&mut state)? {
                continue;
            }
            paths += 1;
            if paths > MAX_CHC_POST_PATHS {
                return Ok(None);
            }

            loop {
                self.check_timeout()?;
                steps += 1;
                if steps > MAX_CHC_POST_STEPS || state.depth >= depth_limit {
                    return Ok(None);
                }

                let op = code.opcode(&mut self.cx, state.pc)?;
                if reject_msize && op == Some(opcode::MSIZE) {
                    // The loop body may have expanded `MSIZE` in earlier iterations, which the
                    // stack-only CHC transition system does not carry across iterations.
                    return Ok(None);
                }
                let outcome = match op {
                    Some(op) => {
                        state.depth += 1;
                        let mut forks = VecDeque::new();
                        let outcome =
                            self.step(executor, code, &mut state, &mut forks, used_paths, op)?;
                        self.check_timeout()?;
                        for forked in forks {
                            queue.push_back(forked);
                        }
                        outcome
                    }
                    None => StepOutcome::Halt,
                };

                if !self.completed_path_is_feasible(executor, &mut state, outcome)? {
                    break;
                }
                let outcome = match outcome {
                    StepOutcome::Halt
                        if self.global_fail_slot_set(executor, &mut state)?
                            || self.legacy_failed(executor, &mut state)? =>
                    {
                        StepOutcome::Failure
                    }
                    outcome => outcome,
                };

                match outcome {
                    StepOutcome::Continue => {}
                    StepOutcome::Forked | StepOutcome::AssumeRejected | StepOutcome::Revert => {
                        break;
                    }
                    StepOutcome::Skipped => return Ok(None),
                    StepOutcome::Halt => {
                        if !state.settle_expectations() {
                            return Ok(None);
                        }
                        ok_paths += 1;
                        break;
                    }
                    StepOutcome::Failure | StepOutcome::ExceptionalHalt => {
                        let constraints = state.constraints.clone();
                        bad_queries.push(ChcBadQuery { constraints });
                        break;
                    }
                }
            }
        }

        Ok(Some((bad_queries, ok_paths)))
    }
}

/// Returns whether `op` has side effects or loop-index-dependent reads disallowed inside an
/// automatically CHC-proved pure loop.
const fn is_chc_disallowed_loop_op(op: u8) -> bool {
    matches!(
        op,
        opcode::MSTORE
            | opcode::MSTORE8
            | opcode::MCOPY
            | opcode::MSIZE
            | opcode::CALLDATACOPY
            | opcode::CODECOPY
            | opcode::EXTCODECOPY
            | opcode::RETURNDATACOPY
            | opcode::SLOAD
            | opcode::SSTORE
            | opcode::TLOAD
            | opcode::TSTORE
            | opcode::BLOCKHASH
            | opcode::BLOBHASH
            | opcode::BALANCE
            | opcode::EXTCODESIZE
            | opcode::EXTCODEHASH
            | opcode::CALL
            | opcode::CALLCODE
            | opcode::DELEGATECALL
            | opcode::STATICCALL
            | opcode::CREATE
            | opcode::CREATE2
            | opcode::SELFDESTRUCT
            | opcode::LOG0..=opcode::LOG4
    )
}
