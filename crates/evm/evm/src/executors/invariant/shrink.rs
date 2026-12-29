use crate::executors::{
    EarlyExit, EvmError, Executor, RawCallResult, RawFailure,
    campaign::{CampaignCallKind, apply_block_delay, execute_invariant_replay_tx},
    invariant::{
        IInvariantTest, call_after_invariant_function, call_invariant_function,
        error::{handler_edge_fingerprint, snapshot_edge_fingerprint},
        result::did_fail_on_assert,
    },
};
use alloy_json_abi::Function;
use alloy_primitives::{Address, B256, Bytes, I256, Selector, U256, map::HashSet};
use alloy_sol_types::SolCall;
use foundry_common::ContractsByAddress;
use foundry_config::InvariantConfig;
use foundry_evm_core::{constants::MAGIC_ASSUME, decode::RevertDecoder, evm::FoundryEvmNetwork};
use foundry_evm_fuzz::{BaseCounterExample, BasicTxDetails, invariant::InvariantContract};
use indicatif::ProgressBar;
use proptest::bits::{BitSetLike, VarBitSet};
use std::{borrow::Cow, cell::Cell, fmt::Write, hash::Hash, ops::Range, time::Instant};

const LIVE_SHRINK_SEQUENCE_EDGE_CALLS: usize = 16;

/// Shrinker for a call sequence failure.
/// Iterates sequence call sequence top down and removes calls one by one.
/// If the failure is still reproducible with removed call then moves to the next one.
/// If the failure is not reproducible then restore removed call and moves to next one.
#[derive(Debug)]
pub struct SequenceShrink {
    /// Length of call sequence to be shrunk.
    call_sequence_len: usize,
    /// Call ids contained in current shrunk sequence.
    included_calls: VarBitSet,
}

impl SequenceShrink {
    pub fn new(call_sequence_len: usize) -> Self {
        Self { call_sequence_len, included_calls: VarBitSet::saturated(call_sequence_len) }
    }

    /// Return candidate shrink sequence to be tested, by removing ids from original sequence.
    pub fn current(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.call_sequence_len).filter(|&call_id| self.included_calls.test(call_id))
    }

    pub fn contains(&self, call_idx: usize) -> bool {
        self.included_calls.test(call_idx)
    }

    pub fn included_count(&self) -> usize {
        self.included_calls.count()
    }

    pub fn apply<T: Clone>(&self, calls: &[T]) -> Vec<T> {
        self.current().map(|idx| calls[idx].clone()).collect()
    }

    pub fn apply_with_accumulated_delay<T, D, A>(
        &self,
        calls: &[T],
        mut delay: D,
        mut apply_delay: A,
    ) -> Vec<T>
    where
        T: Clone,
        D: FnMut(&T) -> (Option<U256>, Option<U256>),
        A: FnMut(T, U256, U256) -> T,
    {
        let mut result = Vec::new();
        let mut accumulated_warp = U256::ZERO;
        let mut accumulated_roll = U256::ZERO;

        for (idx, call) in calls.iter().enumerate() {
            let (warp, roll) = delay(call);
            accumulated_warp += warp.unwrap_or(U256::ZERO);
            accumulated_roll += roll.unwrap_or(U256::ZERO);

            if self.contains(idx) {
                result.push(apply_delay(call.clone(), accumulated_warp, accumulated_roll));
                accumulated_warp = U256::ZERO;
                accumulated_roll = U256::ZERO;
            }
        }

        result
    }

    fn remove(&mut self, call_idx: usize) {
        self.included_calls.clear(call_idx);
    }

    fn restore(&mut self, call_idx: usize) {
        self.included_calls.set(call_idx);
    }

    /// Advance to the next call index, wrapping around to 0 at the end.
    const fn next_index(&self, call_idx: usize) -> usize {
        if call_idx + 1 == self.call_sequence_len { 0 } else { call_idx + 1 }
    }
}

/// How `run_shrink_loop` handles a predicate error.
#[derive(Clone, Copy)]
enum ShrinkErrorPolicy {
    /// "Bug still present" — keep the call removed (legacy `shrink_sequence` behavior).
    KeepRemoved,
    /// "Bug gone" — restore the call. Used by handler shrink so a replay error never
    /// produces a sequence that no longer reproduces the anchor.
    RestoreRemoved,
}

/// Attempt counters collected while trying shrink candidates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShrinkRunStats {
    pub attempts: usize,
    pub accepted: usize,
}

/// Shared shrink attempt driver.
///
/// Candidate generation stays with each shrinker; this type only centralizes limit enforcement
/// and the "accept when the candidate still reproduces the bug" accounting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShrinkRun {
    max_attempts: usize,
    /// When to stop trying candidates, for a run with a time budget.
    deadline: Option<Instant>,
    stats: ShrinkRunStats,
}

impl ShrinkRun {
    pub const fn new(max_attempts: usize) -> Self {
        Self { max_attempts, deadline: None, stats: ShrinkRunStats { attempts: 0, accepted: 0 } }
    }

    /// Also stops trying candidates at `deadline`, if set.
    pub const fn with_deadline(mut self, deadline: Option<Instant>) -> Self {
        self.deadline = deadline;
        self
    }

    pub fn can_try(&self) -> bool {
        self.stats.attempts < self.max_attempts && !deadline_passed(self.deadline)
    }

    pub const fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    pub const fn remaining_attempts(&self) -> usize {
        self.max_attempts - self.stats.attempts
    }

    pub const fn finish(self) -> ShrinkRunStats {
        self.stats
    }

    pub fn try_candidate(&mut self, still_fails: impl FnOnce() -> bool) -> bool {
        self.try_candidate_decision(|| Some(still_fails())).unwrap_or(false)
    }

    fn try_candidate_decision(&mut self, decide: impl FnOnce() -> Option<bool>) -> Option<bool> {
        if !self.can_try() {
            return None;
        }

        let accepted = decide()?;
        self.stats.attempts += 1;
        if accepted {
            self.stats.accepted += 1;
        }
        Some(accepted)
    }
}

/// Returns whether `deadline` is set and has passed.
pub fn deadline_passed(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|deadline| Instant::now() >= deadline)
}

/// Returns `executor`, or with a `deadline` a copy whose executions stop at it, for replaying
/// shrink candidates that the deadline must not wait for.
fn candidate_executor<'a, FEN: FoundryEvmNetwork>(
    executor: &'a Executor<FEN>,
    early_exit: &EarlyExit,
    deadline: Option<Instant>,
) -> Cow<'a, Executor<FEN>> {
    let Some(deadline) = deadline else { return Cow::Borrowed(executor) };
    let mut executor = executor.clone();
    executor.inspector_mut().set_execution_deadline(early_exit.clone(), deadline);
    Cow::Owned(executor)
}

/// Returns whether replays that stop at `early_exit` and `deadline` may have been cancelled by now,
/// so that their results can't be trusted. Without a `deadline` they always run to their end.
pub fn candidates_cancelled(early_exit: &EarlyExit, deadline: Option<Instant>) -> bool {
    deadline.is_some() && (early_exit.should_stop() || deadline_passed(deadline))
}

/// Shared key set for shrinkers that need to skip duplicate concrete replays.
#[derive(Clone, Debug)]
pub struct ShrinkCandidateKeys<K> {
    seen: HashSet<K>,
}

impl<K: Eq + Hash> ShrinkCandidateKeys<K> {
    pub fn new(initial: K) -> Self {
        Self { seen: HashSet::<_>::from_iter([initial]) }
    }

    pub fn insert(&mut self, key: K) -> bool {
        self.seen.insert(key)
    }
}

/// Options controlling how `check_sequence` evaluates a candidate call sequence.
#[derive(Clone, Copy)]
pub struct CheckSequenceOptions<'a> {
    pub accumulate_warp_roll: bool,
    pub fail_on_revert: bool,
    pub expect_assertion_failure: bool,
    pub call_after_invariant: bool,
    pub rd: Option<&'a RevertDecoder>,
}

/// Concrete failure site observed while replaying a sequence through [`check_sequence`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckSequenceFailureSite {
    SequenceCall { target: Address, selector: Selector, fingerprint: B256 },
    Invariant { target: Address, selector: Selector, fingerprint: B256 },
    AfterInvariant { target: Address, selector: Selector, fingerprint: B256 },
}

/// Outcome from replaying an invariant call sequence through [`check_sequence`].
#[derive(Clone, Debug)]
pub struct CheckSequenceOutcome {
    pub success: bool,
    pub replayed_entirely: bool,
    pub reason: Option<String>,
    pub calls_count: usize,
    pub reverts: usize,
    pub failure_site: Option<CheckSequenceFailureSite>,
    /// Whether replay stopped on an assertion in a sequence call rather than a plain revert or
    /// terminal invariant check.
    pub sequence_assertion_failure: bool,
    /// Innermost reverter for a sequence assertion, used to recognize legacy handler identities.
    pub sequence_reverter: Option<Address>,
    /// Observable outcome of the failing call, see [`RawCallResult::raw_failure`].
    pub raw_failure: Option<RawFailure>,
    /// Value-independent identity of the failing call, see [`RawCallResult::failure_identity`].
    pub failure_identity: Option<B256>,
}

impl CheckSequenceOutcome {
    /// Outcome of a replay that passed after the calls counted in `counters`.
    const fn passed(counters: &ReplayCounters, replayed_entirely: bool) -> Self {
        Self {
            success: true,
            replayed_entirely,
            reason: None,
            calls_count: counters.calls_executed,
            reverts: counters.reverts,
            failure_site: None,
            sequence_assertion_failure: false,
            sequence_reverter: None,
            raw_failure: None,
            failure_identity: None,
        }
    }

    /// Outcome of a replay that failed at `site` with `call_result`, whose failure `reason`
    /// explains.
    fn failed<FEN: FoundryEvmNetwork>(
        counters: &ReplayCounters,
        replayed_entirely: bool,
        site: CheckSequenceFailureSite,
        call_result: RawCallResult<FEN>,
        reason: impl FnOnce(RawCallResult<FEN>) -> Option<String>,
    ) -> Self {
        Self {
            success: false,
            failure_site: Some(site),
            raw_failure: call_result.raw_failure(),
            failure_identity: call_result.failure_identity,
            reason: reason(call_result),
            ..Self::passed(counters, replayed_entirely)
        }
    }
}

pub struct ShrunkSequence {
    pub calls: Vec<BasicTxDetails>,
    pub result: Option<CheckSequenceOutcome>,
}

/// Result of a strict handler-bug replay: anchor asserts, no earlier call asserts, and the
/// recomputed edge fingerprint identifies which path the assertion took.
#[derive(Clone, Debug, Default)]
pub struct HandlerReplayOutcome {
    pub anchor_asserted: bool,
    /// Top-level fuzzed handler target used as the canonical failure identity.
    pub handler_target: Address,
    /// Innermost reverting frame, retained to recognize legacy persisted identities.
    pub reverter: Address,
    pub selector: Selector,
    pub revert_reason: Option<String>,
    /// Normalized via `handler_edge_fingerprint` so callers can compare directly.
    pub anchor_fingerprint: B256,
}

/// Resets the progress bar before each shrink. `position = Some((i, N))` renders
/// `[i/N] Shrink: <label>` for multi-invariant campaigns.
pub fn reset_shrink_progress(
    config: &InvariantConfig,
    progress: Option<&ProgressBar>,
    label: &str,
    position: Option<(usize, usize)>,
) -> String {
    let message = match position {
        Some((current, total)) if total > 1 => {
            format!(" [{current}/{total}] Shrink: {label}")
        }
        _ => format!(" Shrink: {label}"),
    };
    if let Some(progress) = progress {
        progress.set_length(config.shrink_run_limit as u64);
        progress.reset();
        progress.set_message(message.clone());
    }
    message
}

/// Live shrink progress display. The progress bar itself is owned by forge's test runner; this
/// type only formats the transient message shown while invariant shrinking is active.
pub(crate) struct ShrinkProgress<'a> {
    progress: Option<&'a ProgressBar>,
    message: String,
    identified_contracts: Option<&'a ContractsByAddress>,
    show_solidity: bool,
}

impl<'a> ShrinkProgress<'a> {
    pub(crate) fn new(
        config: &InvariantConfig,
        progress: Option<&'a ProgressBar>,
        label: &str,
        position: Option<(usize, usize)>,
        identified_contracts: Option<&'a ContractsByAddress>,
        show_solidity: bool,
    ) -> Self {
        let message = reset_shrink_progress(config, progress, label, position);
        Self { progress, message, identified_contracts, show_solidity }
    }

    fn inc(&self) {
        if let Some(progress) = self.progress {
            progress.inc(1);
        }
    }

    fn update(
        &self,
        calls: &[BasicTxDetails],
        shrinker: &SequenceShrink,
        accumulate_warp_roll: bool,
    ) {
        let Some(progress) = self.progress else {
            return;
        };
        if progress.is_hidden() {
            return;
        }

        let sequence = build_shrunk_sequence(calls, shrinker, accumulate_warp_roll);
        let message = format_shrink_progress_message(
            &self.message,
            &sequence,
            self.identified_contracts,
            self.show_solidity,
        );
        progress.set_message(message);
    }
}

fn format_shrink_progress_message(
    phase: &str,
    sequence: &[BasicTxDetails],
    identified_contracts: Option<&ContractsByAddress>,
    show_solidity: bool,
) -> String {
    let mut message = String::with_capacity(phase.len() + sequence.len().min(32) * 96);
    message.push_str(phase);
    write!(message, "\n\t[Sequence] (shrunk: {})", sequence.len()).unwrap();

    if sequence.len() <= LIVE_SHRINK_SEQUENCE_EDGE_CALLS * 2 {
        for tx in sequence {
            push_shrink_progress_call(&mut message, tx, identified_contracts, show_solidity);
        }
        return message;
    }

    for tx in &sequence[..LIVE_SHRINK_SEQUENCE_EDGE_CALLS] {
        push_shrink_progress_call(&mut message, tx, identified_contracts, show_solidity);
    }
    writeln!(
        message,
        "\n\t\t... {} call(s) omitted ...",
        sequence.len() - LIVE_SHRINK_SEQUENCE_EDGE_CALLS * 2
    )
    .unwrap();
    for tx in &sequence[sequence.len() - LIVE_SHRINK_SEQUENCE_EDGE_CALLS..] {
        push_shrink_progress_call(&mut message, tx, identified_contracts, show_solidity);
    }
    message
}

fn push_shrink_progress_call(
    message: &mut String,
    tx: &BasicTxDetails,
    identified_contracts: Option<&ContractsByAddress>,
    show_solidity: bool,
) {
    let empty_contracts;
    let identified_contracts = if let Some(identified_contracts) = identified_contracts {
        identified_contracts
    } else {
        empty_contracts = ContractsByAddress::default();
        &empty_contracts
    };

    let call =
        BaseCounterExample::from_invariant_call(tx, identified_contracts, None, show_solidity)
            .to_string();
    for line in call.lines() {
        message.push('\n');
        message.push_str(line);
    }
}

/// Applies accumulated warp/roll to a call, returning a modified copy.
fn apply_warp_roll(mut result: BasicTxDetails, warp: U256, roll: U256) -> BasicTxDetails {
    if warp > U256::ZERO {
        result.warp = Some(warp);
    }
    if roll > U256::ZERO {
        result.roll = Some(roll);
    }
    result
}

/// Builds the final shrunk sequence from the shrinker state.
///
/// When `accumulate_warp_roll` is enabled, warp/roll from removed calls is folded into the next
/// kept call so the final sequence remains reproducible.
fn build_shrunk_sequence(
    calls: &[BasicTxDetails],
    shrinker: &SequenceShrink,
    accumulate_warp_roll: bool,
) -> Vec<BasicTxDetails> {
    if !accumulate_warp_roll {
        return shrinker.apply(calls);
    }

    shrinker.apply_with_accumulated_delay(calls, |call| (call.warp, call.roll), apply_warp_roll)
}

/// Shared sequence shrinker. Tries to drop each call; `predicate` decides whether the candidate
/// should be accepted, rejected, or skipped without spending a replay attempt. It also receives
/// the first index the candidate removes: every kept call before it is unchanged.
///
/// With `drop_blocks`, first tries to drop blocks of kept calls, halving the block size down to two
/// calls, then drops single calls. Stops when every kept call was tried once since the last
/// accepted removal: the sequence is then a fixpoint and further passes would replay the same
/// rejected candidates.
pub fn shrink_sequence_by_removing<P, S, A>(
    calls_len: usize,
    run: &mut ShrinkRun,
    drop_blocks: bool,
    mut should_stop: S,
    mut on_attempt: A,
    mut predicate: P,
) -> SequenceShrink
where
    P: FnMut(&SequenceShrink, usize) -> Option<bool>,
    S: FnMut() -> bool,
    A: FnMut(),
{
    let mut shrinker = SequenceShrink::new(calls_len);
    let mut try_removing = |run: &mut ShrinkRun, shrinker: &mut SequenceShrink, block: &[usize]| {
        for &idx in block {
            shrinker.remove(idx);
        }
        let decision = run.try_candidate_decision(|| predicate(shrinker, block[0]));
        if decision.is_some() {
            on_attempt();
        }
        if decision != Some(true) {
            for &idx in block {
                shrinker.restore(idx);
            }
        }
        decision == Some(true)
    };

    let mut chunk = if drop_blocks { calls_len / 2 } else { 0 };
    while chunk >= 2 && run.can_try() && !should_stop() {
        let kept = shrinker.current().collect::<Vec<_>>();
        let mut accepted_block = false;
        for block in kept.chunks(chunk) {
            if !run.can_try() || should_stop() {
                break;
            }
            accepted_block |= try_removing(run, &mut shrinker, block);
        }
        // The first levels cost a few attempts. Once a level has eight or more blocks and none
        // can go, the needed calls are dense and single removals are the cheaper path.
        if !accepted_block && kept.len() / chunk >= 8 {
            break;
        }
        chunk /= 2;
    }

    let mut call_idx = 0;
    // Kept calls tried without an accepted removal since the last change.
    let mut unchanged_candidates = 0usize;

    while run.can_try() && !should_stop() && unchanged_candidates < shrinker.included_count() {
        if shrinker.contains(call_idx) {
            if try_removing(run, &mut shrinker, &[call_idx]) {
                unchanged_candidates = 0;
                if shrinker.included_count() == 1 {
                    break;
                }
            } else {
                unchanged_candidates += 1;
            }
        }

        call_idx = shrinker.next_index(call_idx);
    }

    shrinker
}

/// Shared shrink loop driver. Tries to drop each call; `predicate` returns whether the
/// candidate still triggers the bug.
#[expect(clippy::too_many_arguments)]
fn run_shrink_loop<P>(
    config: &InvariantConfig,
    calls: &[BasicTxDetails],
    progress: &ShrinkProgress<'_>,
    accumulate_warp_roll: bool,
    early_exit: &EarlyExit,
    deadline: Option<Instant>,
    error_policy: ShrinkErrorPolicy,
    mut predicate: P,
) -> SequenceShrink
where
    P: FnMut(&SequenceShrink, usize) -> eyre::Result<bool>,
{
    let mut run = ShrinkRun::new(config.shrink_run_limit as usize).with_deadline(deadline);
    let initial = SequenceShrink::new(calls.len());
    progress.update(calls, &initial, accumulate_warp_roll);

    let shrinker = shrink_sequence_by_removing(
        calls.len(),
        &mut run,
        true,
        || early_exit.should_stop(),
        || progress.inc(),
        |shrinker, first_removed| {
            progress.update(calls, shrinker, accumulate_warp_roll);
            let decision = predicate(shrinker, first_removed);
            // A cancelled candidate is discarded, and the last confirmed sequence stays.
            if candidates_cancelled(early_exit, deadline) {
                return None;
            }
            match decision {
                Ok(bug_still_present) => Some(bug_still_present),
                Err(_) => Some(matches!(error_policy, ShrinkErrorPolicy::KeepRemoved)),
            }
        },
    );
    progress.update(calls, &shrinker, accumulate_warp_roll);
    let stats = run.finish();
    trace!(
        target: "forge::test",
        attempts = stats.attempts,
        accepted = stats.accepted,
        "shrink finished"
    );
    shrinker
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn shrink_sequence<FEN: FoundryEvmNetwork>(
    config: &InvariantConfig,
    invariant_contract: &InvariantContract<'_>,
    target_invariant: &Function,
    calls: &[BasicTxDetails],
    expect_assertion_failure: bool,
    executor: &Executor<FEN>,
    rd: Option<&RevertDecoder>,
    progress: &ShrinkProgress<'_>,
    early_exit: &EarlyExit,
    deadline: Option<Instant>,
) -> eyre::Result<ShrunkSequence> {
    trace!(target: "forge::test", "Shrinking sequence of {} calls.", calls.len());

    let target_address = invariant_contract.address;
    let calldata: Bytes = target_invariant.selector().into();
    // With the budget spent, keep the recorded sequence without starting another replay.
    let unshrunk = || ShrunkSequence { calls: calls.to_vec(), result: None };
    if config.shrink_run_limit == 0 || deadline_passed(deadline) {
        return Ok(unshrunk());
    }
    let candidates = candidate_executor(executor, early_exit, deadline);
    // Special case test: the invariant is *unsatisfiable* - it took 0 calls to
    // break the invariant -- consider emitting a warning.
    let (_, success) = call_invariant_function(&candidates, target_address, calldata.clone())?;
    if candidates_cancelled(early_exit, deadline) {
        return Ok(unshrunk());
    }
    if !success {
        return Ok(ShrunkSequence { calls: vec![], result: None });
    }

    let accumulate_warp_roll = config.has_delay();
    let options = CheckSequenceOptions {
        accumulate_warp_roll,
        fail_on_revert: config.fail_on_revert,
        expect_assertion_failure,
        call_after_invariant: invariant_contract.call_after_invariant,
        rd,
    };
    let mut sequence = Vec::with_capacity(calls.len());
    let mut last_result = None;
    let mut last_result_matches_shrinker = true;
    let mut replay = PrefixReplay::new(
        &candidates,
        calls,
        CheckSequencePolicy {
            options,
            test_address: target_address,
            calldata: calldata.clone(),
            identify: None,
            between_calls: Vec::new(),
            checks_between_calls: false,
        },
    );
    let shrinker = run_shrink_loop(
        config,
        calls,
        progress,
        accumulate_warp_roll,
        early_exit,
        deadline,
        // Preserve legacy invariant-shrink behavior: errors during candidate evaluation
        // do not roll back the removal.
        ShrinkErrorPolicy::KeepRemoved,
        |shrinker, first_removed| {
            sequence.clear();
            sequence.extend(shrinker.current());
            let result = replay.check(&sequence, first_removed).inspect_err(|_| {
                last_result_matches_shrinker = false;
            })?;
            // Bug still present iff the invariant predicate did not pass. `run_shrink_loop`
            // discards the result of a cancelled replay.
            let bug_still_present = !result.success;
            if bug_still_present && !candidates_cancelled(early_exit, deadline) {
                last_result = Some(result);
                last_result_matches_shrinker = true;
            }
            Ok(bug_still_present)
        },
    );

    let shrunk = build_shrunk_sequence(calls, &shrinker, accumulate_warp_roll);
    let result = if last_result_matches_shrinker {
        last_result
    } else if candidates_cancelled(early_exit, deadline) {
        None
    } else {
        match check_sequence(
            executor.clone(),
            &shrunk,
            &(0..shrunk.len()).collect::<Vec<_>>(),
            target_address,
            calldata,
            CheckSequenceOptions { accumulate_warp_roll: false, ..options },
        ) {
            Ok(result) => Some(result),
            Err(err) => {
                trace!(target: "forge::test", %err, "failed to recompute shrunk replay metrics");
                None
            }
        }
    };

    Ok(ShrunkSequence { calls: shrunk, result })
}

/// Checks if the given call sequence breaks the invariant.
///
/// Used in shrinking phase for checking candidate sequences and in replay failures phase to test
/// persisted failures.
/// Returns the result of invariant check (and afterInvariant call if needed) and if sequence was
/// entirely applied, plus the concrete failure site when replay fails.
///
/// When `options.accumulate_warp_roll` is enabled, warp/roll from removed calls is folded into the
/// next kept call so the candidate sequence stays representable as a concrete counterexample.
pub fn check_sequence<FEN: FoundryEvmNetwork>(
    executor: Executor<FEN>,
    calls: &[BasicTxDetails],
    sequence: &[usize],
    test_address: Address,
    calldata: Bytes,
    options: CheckSequenceOptions<'_>,
) -> eyre::Result<CheckSequenceOutcome> {
    let policy = CheckSequencePolicy {
        options,
        test_address,
        calldata,
        identify: None,
        between_calls: Vec::new(),
        checks_between_calls: false,
    };
    PrefixReplay::new(&executor, calls, policy).check(sequence, 0)
}

/// Replays the candidates of a failing sequence's minimizer, reusing the state after the calls a
/// candidate shares with the previous one.
///
/// Every call skips cheatcodes with effects outside the EVM, as when recording failure identities,
/// but recording them steps every instruction, so only the call that failed at the expected site
/// records its identity and provenance: the last call for a sequence call, or the final checks.
///
/// The campaign also checks the invariants between calls, and those checks can have such effects
/// as well. With `between_calls`, the replay runs these checks between calls, unless
/// `checks_between_calls` is false, and before the final checks, unless the failure is at a
/// sequence call, so that skipping their effects leaves the failure unidentified too.
pub struct CandidateReplay<'a, FEN: FoundryEvmNetwork> {
    replay: PrefixReplay<'a, FEN, CheckSequencePolicy<'a>>,
    /// Whether the latest replay skipped a cheatcode with effects outside the EVM.
    pub skipped_host_effects: bool,
}

impl<'a, FEN: FoundryEvmNetwork> CandidateReplay<'a, FEN> {
    pub fn new(
        executor: &'a mut Executor<FEN>,
        test_address: Address,
        calldata: Bytes,
        options: CheckSequenceOptions<'a>,
        site: CheckSequenceFailureSite,
        between_calls: Vec<Bytes>,
        checks_between_calls: bool,
    ) -> Self {
        executor.inspector_mut().collect_failure_identity(true);
        executor.inspector_mut().pause_failure_identity(true);
        let policy = CheckSequencePolicy {
            options,
            test_address,
            calldata,
            identify: Some(site),
            between_calls,
            checks_between_calls,
        };
        Self { replay: PrefixReplay::new(executor, &[], policy), skipped_host_effects: false }
    }

    /// Replays `calls` from the first call that differs from the previous candidate.
    pub fn check(&mut self, calls: Vec<BasicTxDetails>) -> eyre::Result<CheckSequenceOutcome> {
        let replay = &mut self.replay;
        // The last call records its identity, so it never comes from the cached state.
        let first_changed = replay
            .calls
            .iter()
            .zip(&calls)
            .take_while(|(a, b)| a == b)
            .count()
            .min(calls.len().saturating_sub(1));
        replay.calls = Cow::Owned(calls);
        let outcome = replay.check(&(0..replay.calls.len()).collect::<Vec<_>>(), first_changed);
        // Copies of the executor share whether a replay skipped such an effect, which leaves later
        // calls unidentified, so after one did, the next candidate starts over without it.
        self.skipped_host_effects = replay.initial.inspector().take_skipped_host_effects();
        if self.skipped_host_effects {
            replay.reset();
        }
        outcome
    }
}

/// Records the failure identity, paused by [`CandidateReplay::new`], and the provenance of the
/// calls `executor` runs next.
fn identify_failure<FEN: FoundryEvmNetwork>(executor: &mut Executor<FEN>) {
    executor.inspector_mut().pause_failure_identity(false);
    executor.inspector_mut().collect_failure_provenance(true);
}

/// Counters carried across the calls of one sequence replay.
#[derive(Clone, Copy, Default)]
struct ReplayCounters {
    /// Warp and roll of removed calls, waiting for the next kept call.
    warp: U256,
    roll: U256,
    calls_executed: usize,
    reverts: usize,
}

/// What a sequence replay does with each kept call and with the final state.
trait ReplayPolicy<FEN: FoundryEvmNetwork> {
    type Outcome: Clone;

    /// Whether warp/roll of removed calls is folded into the next kept call.
    fn accumulate_warp_roll(&self) -> bool;

    /// Prepares `executor` to run the kept call `idx` of `sequence`. An error stops the replay.
    fn before_call(
        &self,
        _executor: &mut Executor<FEN>,
        _sequence: &[usize],
        _idx: usize,
    ) -> eyre::Result<()> {
        Ok(())
    }

    /// Classifies one replayed call of `sequence`. Returns the outcome when the call stops the
    /// replay. The decision for a call that is not the last kept call must not depend on the
    /// calls after it, because [`PrefixReplay`] reuses it for later candidates.
    fn on_call(
        &self,
        calls: &[BasicTxDetails],
        sequence: &[usize],
        idx: usize,
        call_result: RawCallResult<FEN>,
        counters: &mut ReplayCounters,
    ) -> Option<Self::Outcome>;

    /// Builds the outcome once every kept call ran.
    fn finish(
        &self,
        executor: &mut Executor<FEN>,
        counters: &ReplayCounters,
    ) -> eyre::Result<Self::Outcome>;
}

/// Replays the kept calls of `calls[range]` on `executor`. `kept` holds the kept indices inside
/// the range in order. Returns the outcome of the call that stopped the replay, if any.
fn replay_kept_calls<FEN: FoundryEvmNetwork, P: ReplayPolicy<FEN>>(
    executor: &mut Executor<FEN>,
    calls: &[BasicTxDetails],
    sequence: &[usize],
    kept: &[usize],
    range: Range<usize>,
    counters: &mut ReplayCounters,
    policy: &P,
) -> eyre::Result<Option<P::Outcome>> {
    // Fast path: no warp/roll accumulation → iterate only kept indices (O(k)) and pass
    // `&calls[idx]` directly to skip the per-call `BasicTxDetails` clone.
    if !policy.accumulate_warp_roll() {
        for &idx in kept {
            policy.before_call(executor, sequence, idx)?;
            let (_, call_result) = execute_invariant_replay_tx(executor, &calls[idx])?;
            if let Some(outcome) = policy.on_call(calls, sequence, idx, call_result, counters) {
                return Ok(Some(outcome));
            }
        }
        return Ok(None);
    }

    // Accumulating path: must scan the full range so warp/roll from skipped txs lands on the
    // next kept tx as a concrete delta.
    let mut kept = kept.iter().peekable();
    for idx in range {
        let tx = &calls[idx];
        counters.warp += tx.warp.unwrap_or(U256::ZERO);
        counters.roll += tx.roll.unwrap_or(U256::ZERO);
        if kept.peek() != Some(&&idx) {
            continue;
        }
        kept.next();

        let executed = apply_warp_roll(tx.clone(), counters.warp, counters.roll);
        policy.before_call(executor, sequence, idx)?;
        let (_, call_result) = execute_invariant_replay_tx(executor, &executed)?;
        counters.warp = U256::ZERO;
        counters.roll = U256::ZERO;
        if let Some(outcome) = policy.on_call(calls, sequence, idx, call_result, counters) {
            return Ok(Some(outcome));
        }
    }
    Ok(None)
}

/// Replays the calls that a run of shrink candidates share.
///
/// Candidates arrive in index order and keep every call before their first removed index, so the
/// state after those calls is the same for all of them. The cache executes the shared calls once,
/// and a candidate replays only the calls from its first removed index on. A candidate that removes
/// a call before the cached position starts again from the initial executor.
struct PrefixReplay<'a, FEN: FoundryEvmNetwork, P: ReplayPolicy<FEN>> {
    initial: &'a Executor<FEN>,
    calls: Cow<'a, [BasicTxDetails]>,
    policy: P,
    executor: Executor<FEN>,
    /// Calls before this index are replayed on `executor`.
    position: usize,
    counters: ReplayCounters,
    /// Outcome of a replayed call that stopped the sequence; later calls never run.
    stopped: Option<P::Outcome>,
}

impl<'a, FEN: FoundryEvmNetwork, P: ReplayPolicy<FEN>> PrefixReplay<'a, FEN, P> {
    fn new(initial: &'a Executor<FEN>, calls: &'a [BasicTxDetails], policy: P) -> Self {
        Self {
            initial,
            calls: Cow::Borrowed(calls),
            policy,
            executor: initial.clone(),
            position: 0,
            counters: ReplayCounters::default(),
            stopped: None,
        }
    }

    fn reset(&mut self) {
        self.executor = self.initial.clone();
        self.position = 0;
        self.counters = ReplayCounters::default();
        self.stopped = None;
    }

    /// Checks `sequence`, whose kept calls before `first_removed` match the previous candidate.
    fn check(&mut self, sequence: &[usize], first_removed: usize) -> eyre::Result<P::Outcome> {
        if first_removed < self.position {
            self.reset();
        }
        // The last kept call can get a candidate-specific decision, so it is never shared.
        let shared_end = sequence.last().map_or(0, |&last| first_removed.min(last));
        if self.stopped.is_none() && self.position < shared_end {
            let start = sequence.partition_point(|&idx| idx < self.position);
            let end = sequence.partition_point(|&idx| idx < shared_end);
            let advanced = replay_kept_calls(
                &mut self.executor,
                &self.calls,
                sequence,
                &sequence[start..end],
                self.position..shared_end,
                &mut self.counters,
                &self.policy,
            );
            match advanced {
                Ok(stopped) => {
                    self.stopped = stopped;
                    self.position = shared_end;
                }
                Err(err) => {
                    // The cached state is partly advanced; the next candidate starts over.
                    self.reset();
                    return Err(err);
                }
            }
        }
        if let Some(outcome) = &self.stopped {
            return Ok(outcome.clone());
        }

        let mut executor = self.executor.clone();
        let mut counters = self.counters;
        let rest = &sequence[sequence.partition_point(|&idx| idx < self.position)..];
        if let Some(outcome) = replay_kept_calls(
            &mut executor,
            &self.calls,
            sequence,
            rest,
            self.position..self.calls.len(),
            &mut counters,
            &self.policy,
        )? {
            return Ok(outcome);
        }
        self.policy.finish(&mut executor, &counters)
    }
}

/// Replay policy of [`check_sequence`]: stops on a sequence call that fails, then checks the
/// invariant.
struct CheckSequencePolicy<'a> {
    options: CheckSequenceOptions<'a>,
    test_address: Address,
    calldata: Bytes,
    /// Site whose failing call records its failure identity and provenance, see
    /// [`CandidateReplay`].
    identify: Option<CheckSequenceFailureSite>,
    /// Calldata of the invariant checks run between calls and before the final checks, see
    /// [`CandidateReplay`].
    between_calls: Vec<Bytes>,
    /// Whether `between_calls` run between calls as well as before the final checks, as in a
    /// campaign whose `check_interval` is not 0.
    checks_between_calls: bool,
}

impl CheckSequencePolicy<'_> {
    /// Runs the checks of `between_calls` on discarded copies of `executor`, except the checked
    /// invariant itself before the final checks, which run it.
    fn check_between_calls<FEN: FoundryEvmNetwork>(
        &self,
        executor: &Executor<FEN>,
        before_final: bool,
    ) -> eyre::Result<()> {
        for calldata in &self.between_calls {
            if before_final && *calldata == self.calldata {
                continue;
            }
            let (result, _) =
                call_invariant_function(executor, self.test_address, calldata.clone())?;
            // A cancelled check may not have reached its effects outside the EVM.
            if result.execution_cancelled {
                eyre::bail!("invariant check cancelled");
            }
        }
        Ok(())
    }
}

impl<FEN: FoundryEvmNetwork> ReplayPolicy<FEN> for CheckSequencePolicy<'_> {
    type Outcome = CheckSequenceOutcome;

    fn accumulate_warp_roll(&self) -> bool {
        self.options.accumulate_warp_roll
    }

    fn before_call(
        &self,
        executor: &mut Executor<FEN>,
        sequence: &[usize],
        idx: usize,
    ) -> eyre::Result<()> {
        // The checks before the first call see the same state for every candidate, which the
        // campaign checked as well.
        if self.checks_between_calls && sequence.first() != Some(&idx) {
            self.check_between_calls(executor, false)?;
        }
        if matches!(self.identify, Some(CheckSequenceFailureSite::SequenceCall { .. }))
            && sequence.last() == Some(&idx)
        {
            identify_failure(executor);
        }
        Ok(())
    }

    fn on_call(
        &self,
        calls: &[BasicTxDetails],
        _sequence: &[usize],
        idx: usize,
        call_result: RawCallResult<FEN>,
        counters: &mut ReplayCounters,
    ) -> Option<CheckSequenceOutcome> {
        let options = &self.options;
        counters.calls_executed += 1;
        // Ignore calls reverted with `MAGIC_ASSUME`. This is needed to handle failed
        // scenarios that are replayed with a modified version of test driver (that use
        // new `vm.assume` cheatcodes).
        if call_result.result.as_ref() == MAGIC_ASSUME {
            return None;
        }
        if call_result.reverted {
            counters.reverts += 1;
        }
        if did_fail_on_assert(&call_result, &call_result.state_changeset) {
            let target = calls[idx].call_details.target;
            let site = sequence_call_site(target, &calls[idx], &call_result);
            return Some(CheckSequenceOutcome {
                sequence_assertion_failure: true,
                sequence_reverter: call_result.reverter.or(Some(target)),
                ..CheckSequenceOutcome::failed(counters, false, site, call_result, |call_result| {
                    assertion_failure_reason(call_result, options.rd)
                })
            });
        }
        if call_result.reverted && options.fail_on_revert {
            if options.expect_assertion_failure {
                return Some(CheckSequenceOutcome::passed(counters, false));
            }
            let site = sequence_call_failure_site(&calls[idx], &call_result);
            return Some(CheckSequenceOutcome::failed(
                counters,
                false,
                site,
                call_result,
                |call_result| call_failure_reason(call_result, options.rd),
            ));
        }
        None
    }

    fn finish(
        &self,
        executor: &mut Executor<FEN>,
        counters: &ReplayCounters,
    ) -> eyre::Result<CheckSequenceOutcome> {
        match self.identify {
            // The checks after the failing call only skip effects outside the EVM. A replay that
            // reaches them did not fail at that call, so it is rejected without the checks between
            // calls.
            Some(CheckSequenceFailureSite::SequenceCall { .. }) => {
                executor.inspector_mut().pause_failure_identity(true);
                executor.inspector_mut().collect_failure_provenance(false);
            }
            Some(_) => {
                self.check_between_calls(executor, true)?;
                identify_failure(executor);
            }
            None => {}
        }
        // Unlike optimization mode we intentionally do not apply trailing warp/roll before the
        // invariant call: those delays would not be representable in the final shrunk sequence.
        finish_sequence_check(
            executor,
            self.test_address,
            self.calldata.clone(),
            &self.options,
            counters,
        )
    }
}

fn finish_sequence_check<FEN: FoundryEvmNetwork>(
    executor: &Executor<FEN>,
    test_address: Address,
    calldata: Bytes,
    options: &CheckSequenceOptions<'_>,
    counters: &ReplayCounters,
) -> eyre::Result<CheckSequenceOutcome> {
    let handle_terminal_failure =
        |call_result: RawCallResult<FEN>, site_kind: TerminalFailureSite| {
            let should_ignore_failure = options.expect_assertion_failure
                && !executor.has_global_failure(&call_result.state_changeset)
                && !did_fail_on_assert(&call_result, &call_result.state_changeset);

            if should_ignore_failure {
                return CheckSequenceOutcome::passed(counters, true);
            }

            let site = terminal_failure_site(site_kind, test_address, &calldata, &call_result);
            CheckSequenceOutcome::failed(counters, true, site, call_result, |call_result| {
                // Terminal calls follow the live rule: a revert after a caught assertion wins.
                call_failure_reason(call_result, options.rd).or_else(|| {
                    options.expect_assertion_failure.then(|| "assertion failed".to_string())
                })
            })
        };

    let (invariant_result, success) =
        call_invariant_function(executor, test_address, calldata.clone())?;
    if !success {
        return Ok(handle_terminal_failure(invariant_result, TerminalFailureSite::Invariant));
    }

    // Check the `afterInvariant` function if it is declared.
    if options.call_after_invariant {
        let (after_invariant_result, success) =
            call_after_invariant_function(executor, test_address)?;
        if !success {
            return Ok(handle_terminal_failure(
                after_invariant_result,
                TerminalFailureSite::AfterInvariant,
            ));
        }
    }

    Ok(CheckSequenceOutcome::passed(counters, true))
}

#[derive(Clone, Copy)]
pub(super) enum TerminalFailureSite {
    Invariant,
    AfterInvariant,
}

pub(super) fn sequence_call_failure_site<FEN: FoundryEvmNetwork>(
    call: &BasicTxDetails,
    call_result: &RawCallResult<FEN>,
) -> CheckSequenceFailureSite {
    let target = call_result.reverter.unwrap_or(call.call_details.target);
    sequence_call_site(target, call, call_result)
}

/// Failure site of the sequence `call`, attributed to `target`.
fn sequence_call_site<FEN: FoundryEvmNetwork>(
    target: Address,
    call: &BasicTxDetails,
    call_result: &RawCallResult<FEN>,
) -> CheckSequenceFailureSite {
    let selector = selector_from_calldata(&call.call_details.calldata);
    let fingerprint =
        handler_edge_fingerprint(snapshot_edge_fingerprint(call_result), target, selector);
    CheckSequenceFailureSite::SequenceCall { target, selector, fingerprint }
}

pub(super) fn terminal_failure_site<FEN: FoundryEvmNetwork>(
    kind: TerminalFailureSite,
    target: Address,
    calldata: &Bytes,
    call_result: &RawCallResult<FEN>,
) -> CheckSequenceFailureSite {
    let target = call_result.reverter.unwrap_or(target);
    let selector = match kind {
        TerminalFailureSite::Invariant => selector_from_calldata(calldata),
        TerminalFailureSite::AfterInvariant => {
            Selector::from(IInvariantTest::afterInvariantCall::SELECTOR)
        }
    };
    let fingerprint =
        handler_edge_fingerprint(snapshot_edge_fingerprint(call_result), target, selector);
    match kind {
        TerminalFailureSite::Invariant => {
            CheckSequenceFailureSite::Invariant { target, selector, fingerprint }
        }
        TerminalFailureSite::AfterInvariant => {
            CheckSequenceFailureSite::AfterInvariant { target, selector, fingerprint }
        }
    }
}

fn selector_from_calldata(calldata: &Bytes) -> Selector {
    calldata.get(..4).map(Selector::from_slice).unwrap_or_default()
}

fn call_failure_reason<FEN: FoundryEvmNetwork>(
    mut call_result: RawCallResult<FEN>,
    rd: Option<&RevertDecoder>,
) -> Option<String> {
    // A caught `vm.assert*` failure only explains a call that did not revert.
    let failed_assertion = call_result.failed_assertion.take().filter(|_| !call_result.reverted);
    match call_result.into_evm_error(rd) {
        EvmError::Execution(err) => Some(failed_assertion.unwrap_or(err.reason)),
        _ => None,
    }
}

fn assertion_failure_reason<FEN: FoundryEvmNetwork>(
    mut call_result: RawCallResult<FEN>,
    rd: Option<&RevertDecoder>,
) -> Option<String> {
    if let Some(message) = call_result.failed_assertion.take() {
        return Some(message);
    }
    call_failure_reason(call_result, rd).or_else(|| Some("assertion failed".to_string()))
}

/// Shrinks an optimization witness while preserving the best value seen during replay.
/// Warp and roll of removed calls move to the next kept call.
/// Returns the shrunk sequence and its value, which can exceed `target_value`.
#[expect(clippy::too_many_arguments)]
pub(crate) fn shrink_sequence_value<FEN: FoundryEvmNetwork>(
    config: &InvariantConfig,
    invariant_contract: &InvariantContract<'_>,
    target_invariant: &Function,
    calls: &[BasicTxDetails],
    executor: &Executor<FEN>,
    target_value: I256,
    targets: &[Address],
    progress: &ShrinkProgress<'_>,
    early_exit: &EarlyExit,
    deadline: Option<Instant>,
) -> eyre::Result<(Vec<BasicTxDetails>, I256)> {
    trace!(target: "forge::test", "Shrinking optimization sequence of {} calls for target value {}.", calls.len(), target_value);

    let target_address = invariant_contract.address;
    let calldata: Bytes = target_invariant.selector().into();

    // With the budget spent, keep the recorded witness and score without another replay.
    if deadline_passed(deadline) {
        return Ok((calls.to_vec(), target_value));
    }
    let candidates = candidate_executor(executor, early_exit, deadline);

    // Candidates replay only up to their last kept call: the returned witness drops the delays of
    // removed trailing calls, so its value must not count them.
    // Campaigns score only after a call, so an empty witness must match the target exactly.
    let empty_value = check_sequence_value(
        candidates.clone().into_owned(),
        &[],
        &[],
        target_address,
        calldata.clone(),
        config.fail_on_revert,
        targets,
    );
    if candidates_cancelled(early_exit, deadline) {
        return Ok((calls.to_vec(), target_value));
    }
    if empty_value? == Some(target_value) {
        return Ok((vec![], target_value));
    }

    let replay_failed = Cell::new(false);
    let mut replay_error = None;
    let mut best = target_value;
    let mut run = ShrinkRun::new(config.shrink_run_limit as usize).with_deadline(deadline);
    let initial = SequenceShrink::new(calls.len());
    progress.update(calls, &initial, true);
    let mut sequence = Vec::with_capacity(calls.len());

    let shrinker = shrink_sequence_by_removing(
        calls.len(),
        &mut run,
        // Dropping a block whose calls cancel out keeps the score but can discard a call that
        // raises it once a single removal drops the call that lowered it.
        false,
        || early_exit.should_stop() || replay_failed.get(),
        || progress.inc(),
        |shrinker, _| {
            progress.update(calls, shrinker, true);
            sequence.clear();
            sequence.extend(shrinker.current());
            if sequence.is_empty() {
                return Some(false);
            }
            let value = check_sequence_value(
                candidates.clone().into_owned(),
                &calls[..=sequence[sequence.len() - 1]],
                &sequence,
                target_address,
                calldata.clone(),
                config.fail_on_revert,
                targets,
            );
            // A cancelled replay is discarded.
            if candidates_cancelled(early_exit, deadline) {
                return None;
            }
            match value {
                Ok(Some(value)) if value >= best => {
                    best = value;
                    Some(true)
                }
                Ok(_) => Some(false),
                Err(err) => {
                    replay_error = Some(err);
                    replay_failed.set(true);
                    None
                }
            }
        },
    );
    progress.update(calls, &shrinker, true);
    if let Some(err) = replay_error {
        return Err(err);
    }

    Ok((build_shrunk_sequence(calls, &shrinker, true), best))
}

/// Replays a handler-bug sequence and returns whether the anchor still asserts on the same
/// path. Rejects sequences with a pre-anchor assertion (would be a different bug).
pub fn replay_handler_failure_sequence<FEN: FoundryEvmNetwork>(
    executor: Executor<FEN>,
    calls: &[BasicTxDetails],
    sequence: &[usize],
    accumulate_warp_roll: bool,
    rd: Option<&RevertDecoder>,
) -> eyre::Result<HandlerReplayOutcome> {
    let policy = HandlerReplayPolicy { accumulate_warp_roll, rd };
    PrefixReplay::new(&executor, calls, policy).check(sequence, 0)
}

/// Replay policy of [`replay_handler_failure_sequence`]: stops on the anchor, the last kept call,
/// or on an earlier assertion.
struct HandlerReplayPolicy<'a> {
    accumulate_warp_roll: bool,
    rd: Option<&'a RevertDecoder>,
}

impl<FEN: FoundryEvmNetwork> ReplayPolicy<FEN> for HandlerReplayPolicy<'_> {
    type Outcome = HandlerReplayOutcome;

    fn accumulate_warp_roll(&self) -> bool {
        self.accumulate_warp_roll
    }

    fn on_call(
        &self,
        calls: &[BasicTxDetails],
        sequence: &[usize],
        idx: usize,
        call_result: RawCallResult<FEN>,
        _counters: &mut ReplayCounters,
    ) -> Option<HandlerReplayOutcome> {
        // Rejected calls cannot reproduce a handler bug, even if an assertion failed
        // before the assumption. Match the live campaign and ordinary sequence replay.
        if call_result.result.as_ref() == MAGIC_ASSUME {
            return None;
        }
        let asserted = did_fail_on_assert(&call_result, &call_result.state_changeset);
        if sequence.last() == Some(&idx) {
            let snapshot = snapshot_edge_fingerprint(&call_result);
            let anchor = &calls[idx];
            // Handler failures are identified by the top-level fuzzed call. The innermost
            // reverter can instead be a nested callee or the cheatcode address.
            let handler_target = anchor.call_details.target;
            let reverter = call_result.reverter.unwrap_or(handler_target);
            let selector = selector_from_calldata(&anchor.call_details.calldata);
            let fingerprint = handler_edge_fingerprint(snapshot, handler_target, selector);
            let reason =
                if asserted { assertion_failure_reason(call_result, self.rd) } else { None };
            return Some(HandlerReplayOutcome {
                anchor_asserted: asserted,
                handler_target,
                reverter,
                selector,
                revert_reason: reason,
                anchor_fingerprint: fingerprint,
            });
        }
        // Pre-anchor assertion = different bug; reject.
        asserted.then(HandlerReplayOutcome::default)
    }

    fn finish(
        &self,
        _executor: &mut Executor<FEN>,
        _counters: &ReplayCounters,
    ) -> eyre::Result<HandlerReplayOutcome> {
        Ok(HandlerReplayOutcome::default())
    }
}

/// Shrinks a handler-bug sequence to the shortest prefix that still asserts on the anchor
/// AND keeps the same edge fingerprint (so we don't change bug identity).
pub(crate) fn shrink_handler_sequence<FEN: FoundryEvmNetwork>(
    config: &InvariantConfig,
    calls: &[BasicTxDetails],
    expected_fingerprint: B256,
    executor: &Executor<FEN>,
    progress: &ShrinkProgress<'_>,
    early_exit: &EarlyExit,
    deadline: Option<Instant>,
) -> eyre::Result<Vec<BasicTxDetails>> {
    if calls.is_empty() {
        return Ok(vec![]);
    }
    trace!(target: "forge::test", "Shrinking handler sequence of {} calls.", calls.len());
    let accumulate_warp_roll = config.has_delay();
    let mut sequence = Vec::with_capacity(calls.len());
    let candidates = candidate_executor(executor, early_exit, deadline);
    let mut replay = PrefixReplay::new(
        &candidates,
        calls,
        HandlerReplayPolicy { accumulate_warp_roll, rd: None },
    );
    let same_failure = |outcome: HandlerReplayOutcome| {
        outcome.anchor_asserted && outcome.anchor_fingerprint == expected_fingerprint
    };
    let shrinker = run_shrink_loop(
        config,
        calls,
        progress,
        accumulate_warp_roll,
        early_exit,
        deadline,
        ShrinkErrorPolicy::RestoreRemoved,
        |shrinker, first_removed| {
            sequence.clear();
            sequence.extend(shrinker.current());
            replay.check(&sequence, first_removed).map(same_failure)
        },
    );

    if shrinker.included_count() == calls.len() {
        return Ok(calls.to_vec());
    }
    let shrunk = build_shrunk_sequence(calls, &shrinker, accumulate_warp_roll);
    // The early exit cancels these replays even without a deadline. Every removal the shrinker
    // kept was confirmed before, so the shrunk sequence is then kept without starting the
    // verifying replay, which would not be cancelled before its first poll.
    let cancelled = || early_exit.should_stop() || deadline_passed(deadline);
    if cancelled() {
        return Ok(shrunk);
    }

    // Verify shrunk repro; fall back to original on any failure, unless the verification was
    // cancelled.
    sequence.clear();
    sequence.extend(shrinker.current());
    let verified = replay_handler_failure_sequence(
        candidates.as_ref().clone(),
        calls,
        &sequence,
        accumulate_warp_roll,
        None,
    )
    .is_ok_and(same_failure);
    if verified || cancelled() { Ok(shrunk) } else { Ok(calls.to_vec()) }
}

/// Executes a call sequence and returns the optimization value (int256) from the invariant
/// function. Used during shrinking for optimization mode.
///
/// Returns `None` if the invariant call fails or doesn't return a valid int256, or if the campaign
/// would not have scored the sequence or would have failed the test: a kept call is rejected by
/// `vm.assume`, fails an assertion, or fails its handler gate with `fail_on_revert`, or the last
/// kept call fails its handler gate.
/// Unlike `check_sequence`, this applies warp/roll from ALL calls (including removed ones).
///
/// `targets` are the campaign's fuzz targets, whose `failed()` the handler gate checks under legacy
/// assertions.
pub fn check_sequence_value<FEN: FoundryEvmNetwork>(
    mut executor: Executor<FEN>,
    calls: &[BasicTxDetails],
    sequence: &[usize],
    test_address: Address,
    calldata: Bytes,
    fail_on_revert: bool,
    targets: &[Address],
) -> eyre::Result<Option<I256>> {
    let mut accumulated_warp = U256::ZERO;
    let mut accumulated_roll = U256::ZERO;
    let mut seq_iter = sequence.iter().peekable();
    let mut last_call_scored = true;
    // Contracts created during a run also become targets; include the ones the sequence calls.
    let mut gate_targets = Vec::new();
    if executor.legacy_assertions() {
        gate_targets.extend_from_slice(targets);
        for tx in calls {
            if !gate_targets.contains(&tx.call_details.target) {
                gate_targets.push(tx.call_details.target);
            }
        }
    }

    for (idx, tx) in calls.iter().enumerate() {
        accumulated_warp += tx.warp.unwrap_or(U256::ZERO);
        accumulated_roll += tx.roll.unwrap_or(U256::ZERO);

        if seq_iter.peek() == Some(&&idx) {
            seq_iter.next();

            let tx_with_accumulated =
                apply_warp_roll(tx.clone(), accumulated_warp, accumulated_roll);
            let (kind, call_result) =
                execute_invariant_replay_tx(&mut executor, &tx_with_accumulated)?;
            // Campaigns sample the score only after a call that passes the handler gate.
            last_call_scored =
                handlers_succeeded(&executor, test_address, &gate_targets, &call_result);
            // Campaigns drop rejected calls. A failed gate stops them under `fail_on_revert`, and
            // an assertion failure, even a caught one that passes the gate, is a handler bug that
            // fails the test in any configuration.
            if kind == CampaignCallKind::AssumptionRejected
                || did_fail_on_assert(&call_result, &call_result.state_changeset)
                || (!last_call_scored && fail_on_revert)
            {
                return Ok(None);
            }

            accumulated_warp = U256::ZERO;
            accumulated_roll = U256::ZERO;
        }
    }
    if !last_call_scored {
        return Ok(None);
    }

    // Apply any remaining accumulated warp/roll before calling invariant.
    apply_block_delay(&mut executor, accumulated_warp, accumulated_roll);

    let (inv_result, success) = call_invariant_function(&executor, test_address, calldata)?;

    if success
        && inv_result.result.len() >= 32
        && let Some(value) = I256::try_from_be_slice(&inv_result.result[..32])
    {
        return Ok(Some(value));
    }

    Ok(None)
}

/// Mirrors the campaign's handler gate, which checks `failed()` on every target, and not the test
/// contract, under legacy assertions.
fn handlers_succeeded<FEN: FoundryEvmNetwork>(
    executor: &Executor<FEN>,
    test_address: Address,
    targets: &[Address],
    call_result: &RawCallResult<FEN>,
) -> bool {
    if call_result.reverted {
        return false;
    }
    let changeset = &call_result.state_changeset;
    if !executor.legacy_assertions() {
        return executor.is_success_handler_gate(test_address, false, Cow::Borrowed(changeset));
    }
    targets
        .iter()
        .all(|&address| executor.is_success_handler_gate(address, false, Cow::Borrowed(changeset)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executors::ExecutorBuilder;
    use alloy_json_abi::JsonAbi;
    use alloy_primitives::hex;
    use alloy_sol_types::{Revert, SolError};
    use evm2::bytecode::Bytecode;
    use foundry_cheatcodes::{CheatsConfig, Vm};
    use foundry_evm_core::{constants::CHEATCODE_ADDRESS, evm::EthEvmNetwork};
    use foundry_evm_fuzz::CallDetails;
    use std::{
        sync::{Arc, mpsc},
        time::Duration,
    };

    fn tx(warp: Option<u64>, roll: Option<u64>) -> BasicTxDetails {
        BasicTxDetails {
            warp: warp.map(U256::from),
            roll: roll.map(U256::from),
            sender: Address::ZERO,
            call_details: CallDetails {
                target: Address::ZERO,
                calldata: Bytes::new(),
                value: None,
                gas_price: None,
                gas_starvation: None,
            },
        }
    }

    fn tx_with_calldata(byte: u8) -> BasicTxDetails {
        BasicTxDetails {
            warp: None,
            roll: None,
            sender: Address::ZERO,
            call_details: CallDetails {
                target: Address::ZERO,
                calldata: Bytes::from(vec![byte]),
                value: None,
                gas_price: None,
                gas_starvation: None,
            },
        }
    }

    #[test]
    fn build_shrunk_sequence_accumulates_removed_delay_into_next_kept_call() {
        let calls = vec![tx(Some(3), Some(5)), tx(Some(7), Some(11)), tx(Some(13), Some(17))];
        let mut shrinker = SequenceShrink::new(calls.len());
        shrinker.remove(0);

        let shrunk = build_shrunk_sequence(&calls, &shrinker, true);

        assert_eq!(shrunk.len(), 2);
        assert_eq!(shrunk[0].warp, Some(U256::from(10)));
        assert_eq!(shrunk[0].roll, Some(U256::from(16)));
        assert_eq!(shrunk[1].warp, Some(U256::from(13)));
        assert_eq!(shrunk[1].roll, Some(U256::from(17)));
    }

    #[test]
    fn build_shrunk_sequence_does_not_move_trailing_delay_backward() {
        let calls = vec![tx(Some(3), Some(5)), tx(Some(7), Some(11))];
        let mut shrinker = SequenceShrink::new(calls.len());
        shrinker.remove(1);

        let shrunk = build_shrunk_sequence(&calls, &shrinker, true);

        assert_eq!(shrunk.len(), 1);
        assert_eq!(shrunk[0].warp, Some(U256::from(3)));
        assert_eq!(shrunk[0].roll, Some(U256::from(5)));
    }

    #[test]
    fn check_sequence_value_applies_trailing_delay_before_invariant() {
        let mut executor = crate::executors::test_executor(
            ExecutorBuilder::<EthEvmNetwork>::default()
                .inspectors(|stack| stack.cheatcodes(Arc::new(CheatsConfig::default())))
                .gas_limit(1 << 24),
            Default::default(),
        );
        // Returns `(block.number << 128) + block.timestamp`.
        let test_address = Address::repeat_byte(0x11);
        let code = hex!("4360801b420160005260206000f3");
        executor.set_code(test_address, Bytecode::new_raw(Bytes::from(code))).unwrap();
        let block_value =
            |timestamp: U256, number: U256| I256::from_raw((number << 128) + timestamp);
        let calls = [tx(Some(3), Some(5)), tx(Some(7), Some(11))];
        let block = executor.evm_env().block;

        // Removed calls still contribute their delays to the invariant check, whether the
        // cheatcode block mirrors the environment, is unset, or overrides it.
        let delayed =
            Some(block_value(block.timestamp + U256::from(10), block.number + U256::from(16)));
        let mut cheatcode_block = block;
        cheatcode_block.timestamp = U256::from(1000);
        cheatcode_block.number = U256::from(2000);
        let cases = [
            (&[0][..], None, delayed),
            (&[], None, delayed),
            (&[], Some(None), delayed),
            (
                &[],
                Some(Some(cheatcode_block)),
                Some(block_value(U256::from(1010), U256::from(2016))),
            ),
        ];
        for (sequence, cheatcode_block, expected) in cases {
            let mut executor = executor.clone();
            if let Some(block) = cheatcode_block {
                executor.inspector_mut().cheatcodes.as_mut().unwrap().block = block;
            }
            let value = check_sequence_value(
                executor,
                &calls,
                sequence,
                test_address,
                Bytes::new(),
                false,
                &[],
            )
            .unwrap();
            assert_eq!(value, expected);
        }
    }

    #[test]
    fn shrink_run_counts_attempts_and_accepts() {
        let mut run = ShrinkRun::new(2);

        assert_eq!(run.remaining_attempts(), 2);
        assert!(!run.try_candidate(|| false));
        assert!(run.try_candidate(|| true));

        let mut called_after_limit = false;
        assert!(!run.try_candidate(|| {
            called_after_limit = true;
            true
        }));

        assert!(!called_after_limit);
        let stats = run.finish();
        assert_eq!(stats.attempts, 2);
        assert_eq!(stats.accepted, 1);
    }

    #[test]
    fn shrink_candidate_keys_skip_duplicates() {
        let mut candidates = ShrinkCandidateKeys::new("initial");

        assert!(!candidates.insert("initial"));
        assert!(candidates.insert("first"));
        assert!(!candidates.insert("first"));
        assert!(candidates.insert("second"));
    }

    #[test]
    fn shrink_loop_keep_removed_treats_candidate_error_as_still_failing() {
        let config = InvariantConfig { shrink_run_limit: 1, ..Default::default() };
        let early_exit = EarlyExit::new(false);
        let calls = vec![tx(None, None), tx(None, None)];
        let progress = ShrinkProgress::new(&config, None, "test", None, None, false);

        let shrinker = run_shrink_loop(
            &config,
            &calls,
            &progress,
            false,
            &early_exit,
            None,
            ShrinkErrorPolicy::KeepRemoved,
            |_, _| Err(eyre::eyre!("candidate replay failed")),
        );

        assert_eq!(shrinker.current().collect::<Vec<_>>(), vec![1]);
    }

    #[test]
    fn shrink_loop_stops_at_deadline() {
        let calls = vec![tx(None, None); 4];
        let early_exit = EarlyExit::new(false);
        let config = InvariantConfig::default();
        let attempts = |deadline| {
            let progress = ShrinkProgress::new(&config, None, "test", None, None, false);
            let mut attempts = 0;
            run_shrink_loop(
                &config,
                &calls,
                &progress,
                false,
                &early_exit,
                deadline,
                ShrinkErrorPolicy::RestoreRemoved,
                |_, _| {
                    attempts += 1;
                    Ok(false)
                },
            );
            attempts
        };

        assert!(attempts(None) > 0);
        // A passed deadline stops shrinking however many attempts `shrink_run_limit` leaves.
        assert_eq!(attempts(Some(Instant::now())), 0);
    }

    #[test]
    fn shrink_loop_discards_candidate_finished_after_deadline() {
        let config = InvariantConfig::default();
        let early_exit = EarlyExit::new(false);
        let calls = vec![tx(None, None); 4];
        let progress = ShrinkProgress::new(&config, None, "test", None, None, false);
        let deadline = Instant::now() + std::time::Duration::from_millis(50);

        // Under `KeepRemoved` an error would accept the removal, like a cancelled replay can.
        let shrinker = run_shrink_loop(
            &config,
            &calls,
            &progress,
            false,
            &early_exit,
            Some(deadline),
            ShrinkErrorPolicy::KeepRemoved,
            |_, _| {
                std::thread::sleep(std::time::Duration::from_millis(100));
                Err(eyre::eyre!("cancelled replay"))
            },
        );

        assert_eq!(shrinker.current().collect::<Vec<_>>(), vec![0, 1, 2, 3]);
    }

    #[test]
    fn candidate_executor_cancels_execution_at_deadline() {
        let mut executor = crate::executors::test_executor(
            ExecutorBuilder::<EthEvmNetwork>::default().gas_limit(1 << 24),
            Default::default(),
        );
        let target = Address::repeat_byte(0x11);
        // JUMPDEST; PUSH1 0; JUMP loops until gas runs out.
        executor
            .set_code(target, Bytecode::new_raw(Bytes::from_static(&[0x5b, 0x60, 0x00, 0x56])))
            .unwrap();
        let early_exit = EarlyExit::new(false);

        let candidates = candidate_executor(&executor, &early_exit, Some(Instant::now()));
        let result = candidates
            .call_raw(foundry_evm_core::constants::CALLER, target, Bytes::new(), U256::ZERO)
            .unwrap();
        assert!(result.execution_cancelled);

        // Without a deadline candidates run on the executor itself, uncancelled.
        let candidates = candidate_executor(&executor, &early_exit, None);
        assert!(matches!(candidates, Cow::Borrowed(_)));
    }

    #[test]
    fn shrink_discards_checks_cancelled_by_early_exit() {
        let mut executor = crate::executors::test_executor(
            ExecutorBuilder::<EthEvmNetwork>::default().gas_limit(1 << 24),
            Default::default(),
        );
        // JUMPDEST; PUSH1 0; JUMP loops until the early exit.
        let looping = Address::repeat_byte(0x11);
        executor
            .set_code(looping, Bytecode::new_raw(Bytes::from_static(&[0x5b, 0x60, 0x00, 0x56])))
            .unwrap();
        // Empty calldata sets slot zero. Otherwise the call succeeds unless slot zero is set, in
        // which case it calls `looping` and reverts.
        let test_address = Address::repeat_byte(0x22);
        let mut code = hex!("3660095760015f55005b5f54601057005b5f5f5f5f5f73").to_vec();
        code.extend_from_slice(looping.as_slice());
        code.extend_from_slice(&hex!("5af15f5ffd"));
        executor.set_code(test_address, Bytecode::new_raw(code.into())).unwrap();
        let mut call = tx(None, None);
        call.call_details.target = test_address;
        let calls = [call.clone(), call];

        let invariant = Function::parse("invariant()").unwrap();
        let abi = JsonAbi::new();
        let invariant_contract =
            InvariantContract::new(test_address, "test", vec![(&invariant, false)], 0, false, &abi);
        let config = InvariantConfig::default();
        let progress = ShrinkProgress::new(&config, None, "test", None, None, false);
        // The early exit cancels the check without calls if slot zero is already set, and the check
        // of the first candidate otherwise.
        for (slot_zero, optimize) in [(1, false), (0, false), (1, true), (0, true)] {
            executor.set_storage_slot(test_address, U256::ZERO, U256::from(slot_zero)).unwrap();
            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            executor.inspector_mut().set_early_exit_test_gate(entered_tx, release_rx, 0);
            let early_exit = EarlyExit::new(false);
            let interrupt = early_exit.clone();
            let handle = std::thread::spawn(move || {
                entered_rx.recv_timeout(Duration::from_secs(30)).unwrap();
                interrupt.record_ctrl_c();
                release_tx.send(()).unwrap();
            });
            let deadline = Some(Instant::now() + Duration::from_secs(60));
            let shrunk = if optimize {
                let (shrunk, value) = shrink_sequence_value(
                    &config,
                    &invariant_contract,
                    &invariant,
                    &calls,
                    &executor,
                    I256::ONE,
                    &[],
                    &progress,
                    &early_exit,
                    deadline,
                )
                .unwrap();
                assert_eq!(value, I256::ONE);
                shrunk
            } else {
                let shrunk = shrink_sequence(
                    &config,
                    &invariant_contract,
                    &invariant,
                    &calls,
                    false,
                    &executor,
                    None,
                    &progress,
                    &early_exit,
                    deadline,
                )
                .unwrap();
                assert!(shrunk.result.is_none());
                shrunk.calls
            };
            handle.join().unwrap();
            assert_eq!(shrunk, calls);
        }
    }

    #[test]
    fn handler_shrink_keeps_candidate_confirmed_before_cancellation() {
        let mut executor = crate::executors::test_executor(
            ExecutorBuilder::<EthEvmNetwork>::default()
                .inspectors(|stack| stack.cheatcodes(Arc::new(CheatsConfig::default())))
                .gas_limit(1 << 24),
            Default::default(),
        );
        let handler = Address::repeat_byte(0x11);
        // Empty calldata is a no-op. Otherwise the calldata is forwarded to the cheatcode address
        // when it is 36 bytes long (`vm.sleep`) or slot zero is set, and a 36-byte call then sets
        // slot zero.
        let mut code =
            hex!("3615604557366024146000541715604557366000600037600060003660006000").to_vec();
        code.push(0x73);
        code.extend_from_slice(CHEATCODE_ADDRESS.as_slice());
        code.extend_from_slice(&hex!("5af150366024141560455760016000555b00"));
        executor.set_code(handler, Bytecode::new_raw(code.into())).unwrap();
        let call = |calldata: Vec<u8>| {
            let mut call = tx(None, None);
            call.call_details.target = handler;
            call.call_details.calldata = calldata.into();
            call
        };
        let sleep = Duration::from_millis(500);
        let noop = call(vec![]);
        // A call to the cheatcode address itself runs `vm.sleep` before any cancellation poll.
        let mut pause =
            call(Vm::sleepCall { duration: U256::from(sleep.as_millis()) }.abi_encode());
        pause.call_details.target = CHEATCODE_ADDRESS;
        let arm = call(Vm::sleepCall { duration: U256::ZERO }.abi_encode());
        let boom = call(Vm::assertTrue_1Call { condition: false, err: "boom".into() }.abi_encode());
        let mut calls = vec![noop; 9];
        calls[4] = pause;
        calls[5] = arm;
        calls[8] = boom;
        let all = (0..calls.len()).collect::<Vec<_>>();
        let full =
            replay_handler_failure_sequence(executor.clone(), &calls, &all, false, None).unwrap();
        assert!(full.anchor_asserted);

        // Dropping the first four calls replays one sleep and is confirmed. A later candidate
        // replays the sleep again, during which the deadline passes or the early exit fires.
        let config = InvariantConfig::default();
        let progress = ShrinkProgress::new(&config, None, "test", None, None, false);
        for timed in [true, false] {
            let early_exit = EarlyExit::new(false);
            executor.inspector_mut().set_early_exit(early_exit.clone());
            let start = Instant::now();
            let deadline = timed.then(|| start + 2 * sleep);
            let interrupt = early_exit.clone();
            let handle = std::thread::spawn(move || {
                if !timed {
                    std::thread::sleep(sleep + sleep / 2);
                    interrupt.record_ctrl_c();
                }
            });
            let shrunk = shrink_handler_sequence(
                &config,
                &calls,
                full.anchor_fingerprint,
                &executor,
                &progress,
                &early_exit,
                deadline,
            )
            .unwrap();
            handle.join().unwrap();
            assert_eq!(shrunk, calls[4..]);
            // A verifying replay after the cancellation would sleep again.
            assert!(start.elapsed() < 2 * sleep + sleep / 2);
        }
    }

    #[test]
    fn sequence_shrinker_skips_duplicate_candidates_without_spending_attempts() {
        let mut run = ShrinkRun::new(2);
        let mut seen = Vec::new();

        let shrinker = shrink_sequence_by_removing(
            2,
            &mut run,
            true,
            || false,
            || {},
            |shrinker, _| {
                let candidate = shrinker.current().collect::<Vec<_>>();
                if seen.contains(&candidate) {
                    None
                } else {
                    seen.push(candidate);
                    Some(false)
                }
            },
        );

        assert_eq!(shrinker.current().collect::<Vec<_>>(), vec![0, 1]);
        let stats = run.finish();
        assert_eq!(stats.attempts, 2);
        assert_eq!(stats.accepted, 0);
    }

    #[test]
    fn sequence_shrinker_reports_first_removed_index() {
        let mut run = ShrinkRun::new(100);
        let mut accepted = (0..6).collect::<Vec<_>>();
        let mut candidates = Vec::new();

        shrink_sequence_by_removing(
            6,
            &mut run,
            true,
            || false,
            || {},
            |shrinker, first_removed| {
                let candidate = shrinker.current().collect::<Vec<_>>();
                let removed = accepted.iter().copied().filter(|idx| !candidate.contains(idx));
                assert_eq!(removed.min(), Some(first_removed));
                assert!(
                    accepted
                        .iter()
                        .take_while(|&&idx| idx < first_removed)
                        .all(|idx| candidate.contains(idx))
                );
                candidates.push(candidate.clone());
                // Keep calls 1 and 4: block and single candidates both report the first removed
                // call.
                let still_fails = candidate.contains(&1) && candidate.contains(&4);
                if still_fails {
                    accepted = candidate;
                }
                Some(still_fails)
            },
        );

        assert_eq!(accepted, vec![1, 4]);
        assert!(candidates.len() > 2);
    }

    #[test]
    fn shrink_progress_message_renders_current_sequence() {
        let calls = vec![tx_with_calldata(1), tx_with_calldata(2)];

        let message =
            format_shrink_progress_message(" Shrink: invariant_live", &calls, None, false);

        assert!(message.contains(" Shrink: invariant_live"));
        assert!(message.contains("[Sequence] (shrunk: 2)"));
        assert!(message.contains("calldata=0x01 args=[]"));
        assert!(message.contains("calldata=0x02 args=[]"));
    }

    #[test]
    fn shrink_progress_message_omits_middle_of_large_sequence() {
        let calls = (0..(LIVE_SHRINK_SEQUENCE_EDGE_CALLS * 2 + 3))
            .map(|idx| tx_with_calldata(idx as u8))
            .collect::<Vec<_>>();

        let message =
            format_shrink_progress_message(" Shrink: invariant_live", &calls, None, false);

        assert!(message.contains("[Sequence] (shrunk: 35)"));
        assert!(message.contains("... 3 call(s) omitted ..."));
        assert_eq!(message.matches("sender=").count(), LIVE_SHRINK_SEQUENCE_EDGE_CALLS * 2);
        assert!(message.contains("calldata=0x00 args=[]"));
        assert!(message.contains("calldata=0x22 args=[]"));
    }

    #[test]
    fn handler_replay_rejects_assumption_after_caught_assertion() {
        let mut executor = crate::executors::test_executor(
            ExecutorBuilder::<EthEvmNetwork>::default()
                .inspectors(|stack| stack.cheatcodes(Arc::new(CheatsConfig::default())))
                .gas_limit(1 << 24),
            Default::default(),
        );
        let handler = Address::repeat_byte(0x11);
        let assertion =
            Vm::assertTrue_1Call { condition: false, err: "custom reason".into() }.abi_encode();
        let assumption = Vm::assumeCall { condition: false }.abi_encode();
        // Four-byte calldata prepares slot zero. Otherwise, catch the assertion revert, assume
        // slot zero is set, and bubble the assumption's return data. The anchor's EVM path is
        // identical whether assume accepts or rejects; only the native cheatcode result differs.
        let mut code = hex!("366004146000573660006000376000600060").to_vec();
        code.push(assertion.len() as u8);
        code.extend_from_slice(&hex!("6000600073"));
        code.extend_from_slice(CHEATCODE_ADDRESS.as_slice());
        code.extend_from_slice(&hex!("5af15060005460"));
        code.push((assertion.len() + 4) as u8);
        code.extend_from_slice(&hex!("526000600060"));
        code.push(assumption.len() as u8);
        code.push(0x60);
        code.push(assertion.len() as u8);
        code.extend_from_slice(&hex!("600073"));
        code.extend_from_slice(CHEATCODE_ADDRESS.as_slice());
        code.extend_from_slice(&hex!("5af1503d600060003e3d6000fd"));
        code[5] = code.len() as u8;
        code.extend_from_slice(&hex!("5b600160005500"));
        executor.set_code(handler, Bytecode::new_raw(code.into())).unwrap();
        let mut calldata = assertion;
        calldata.extend_from_slice(&assumption);
        let mut call = tx(None, None);
        call.call_details.target = handler;
        call.call_details.calldata = calldata.into();
        let mut prepare = call.clone();
        prepare.call_details.calldata = Bytes::from_static(&[1, 2, 3, 4]);
        let calls = [prepare, call];

        let (kind, result) = execute_invariant_replay_tx(&mut executor.clone(), &calls[1]).unwrap();
        assert_eq!(kind, CampaignCallKind::AssumptionRejected);
        assert!(result.failed_assertion.is_some());
        let full = replay_handler_failure_sequence(executor.clone(), &calls, &[0, 1], false, None)
            .unwrap();
        assert!(full.anchor_asserted);
        let replay =
            replay_handler_failure_sequence(executor.clone(), &calls, &[1], false, None).unwrap();

        let config = InvariantConfig::default();
        let progress = ShrinkProgress::new(&config, None, "test", None, None, false);
        let shrunk = shrink_handler_sequence(
            &config,
            &calls,
            full.anchor_fingerprint,
            &executor,
            &progress,
            &EarlyExit::new(false),
            None,
        )
        .unwrap();
        assert_eq!(shrunk, calls);
        assert!(!replay.anchor_asserted);
    }

    #[test]
    fn terminal_replay_reports_revert_after_caught_assertion() {
        let mut executor = crate::executors::test_executor(
            ExecutorBuilder::<EthEvmNetwork>::default()
                .inspectors(|stack| stack.cheatcodes(Arc::new(CheatsConfig::default())))
                .gas_limit(1 << 24),
            Default::default(),
        );
        let test_address = Address::repeat_byte(0x11);
        let assertion =
            Vm::assertTrue_1Call { condition: false, err: "assert message".into() }.abi_encode();
        let revert = Revert::from("revert message").abi_encode();
        let (a, r) = (assertion.len() as u16, revert.len() as u16);
        // Calls the assertion and ignores its result, then reverts with another reason. Both
        // payloads are appended after the 59-byte code.
        let mut code = vec![0x61];
        code.extend_from_slice(&a.to_be_bytes());
        code.extend_from_slice(&hex!("61003b6000396000600061"));
        code.extend_from_slice(&a.to_be_bytes());
        code.extend_from_slice(&hex!("6000600073"));
        code.extend_from_slice(CHEATCODE_ADDRESS.as_slice());
        code.extend_from_slice(&hex!("5af15061"));
        code.extend_from_slice(&r.to_be_bytes());
        code.push(0x61);
        code.extend_from_slice(&(59 + a).to_be_bytes());
        code.extend_from_slice(&hex!("60003961"));
        code.extend_from_slice(&r.to_be_bytes());
        code.extend_from_slice(&hex!("6000fd"));
        assert_eq!(code.len(), 59);
        code.extend_from_slice(&assertion);
        code.extend_from_slice(&revert);
        executor.set_code(test_address, Bytecode::new_raw(code.into())).unwrap();

        let rd = RevertDecoder::new();
        let outcome = check_sequence(
            executor,
            &[],
            &[],
            test_address,
            Bytes::new(),
            CheckSequenceOptions {
                accumulate_warp_roll: false,
                fail_on_revert: true,
                expect_assertion_failure: true,
                call_after_invariant: false,
                rd: Some(&rd),
            },
        )
        .unwrap();
        assert!(!outcome.success);
        assert_eq!(outcome.reason.as_deref(), Some("revert message"));
    }
}
