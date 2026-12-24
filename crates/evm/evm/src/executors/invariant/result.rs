use super::{
    InvariantFailures, InvariantFuzzError, InvariantMetrics, InvariantTest, InvariantTestRun,
    LiveInvariantStats, call_after_invariant_function, call_invariant_function,
    error::{InvariantRunCtx, record_handler_assertion_bug},
    failure_provenance,
    passed::PassedChecks,
    shrink::TerminalFailureSite,
};
use crate::executors::{Executor, RawCallResult};
use alloy_json_abi::Function;
use alloy_primitives::{Address, B256, I256, Selector};
use alloy_sol_types::{Panic, PanicKind, Revert, SolError};
use evm2::{evm::PendingState, interpreter::InstrStop};
use eyre::Result;
use foundry_config::InvariantConfig;
use foundry_evm_core::{decode::ASSERTION_FAILED_PREFIX, evm::FoundryEvmNetwork};
use foundry_evm_coverage::HitMaps;
use foundry_evm_fuzz::{
    BasicTxDetails,
    invariant::{FuzzRunIdentifiedContracts, InvariantContract},
};
use foundry_evm_traces::CallTraceArena;
use proptest::test_runner::TestError;
use std::{borrow::Cow, collections::HashMap, time::Instant};

/// The outcome of an invariant fuzz test
#[derive(Debug, Default)]
pub struct InvariantFuzzTestResult {
    /// Errors recorded per invariant.
    pub errors: HashMap<String, InvariantFuzzError>,
    /// Handler-side assertion bugs, keyed by `(reverter, selector)` site (deduped per
    /// handler function). Each entry is [`InvariantFuzzError::HandlerAssertion`].
    pub handler_errors: HashMap<(Address, Selector), InvariantFuzzError>,
    /// Number of completed invariant runs.
    pub runs: usize,
    /// Number of completed fuzzed calls across all invariant runs.
    pub calls: usize,
    /// Number of reverted fuzz calls
    pub reverts: usize,
    /// The entire inputs of the last run of the invariant campaign, used for
    /// replaying the run for collecting traces.
    pub last_run_inputs: Vec<BasicTxDetails>,
    /// Additional traces used for gas report construction.
    pub gas_report_traces: Vec<Vec<CallTraceArena>>,
    /// The coverage info collected during the invariant test runs.
    pub line_coverage: Option<HitMaps>,
    /// Fuzzed selectors metrics collected during the invariant test runs.
    pub metrics: HashMap<String, InvariantMetrics>,
    /// Number of failed replays from persisted corpus.
    pub failed_corpus_replays: usize,
    /// Actual number of workers used for this logical campaign.
    pub workers: usize,
    /// Common fork block for all recorded failures, if they agree on one.
    pub fork_block_number: Option<u64>,
    /// For optimization mode (int256 return): the best (maximum) value achieved.
    /// None means standard invariant check mode.
    pub optimization_best_value: Option<I256>,
    /// For optimization mode: the call sequence that produced the best value.
    pub optimization_best_sequence: Vec<BasicTxDetails>,
    /// For optimization mode: failures of the invariant in its initial state, reported only when
    /// the campaign finds no value.
    pub optimization_preflight_errors: HashMap<String, InvariantFuzzError>,
    /// Whether fail-fast or Ctrl-C stopped the campaign before its timeout or planned runs.
    pub interrupted: bool,
    /// Counters for the optional live symbolic worker.
    pub symbolic_live: Option<LiveInvariantStats>,
    /// When shrinking this campaign's failures must stop, for a timed campaign.
    pub shrink_deadline: Option<Instant>,
}

impl InvariantFuzzTestResult {
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn new(
        errors: HashMap<String, InvariantFuzzError>,
        handler_errors: HashMap<(Address, Selector), InvariantFuzzError>,
        runs: usize,
        calls: usize,
        reverts: usize,
        last_run_inputs: Vec<BasicTxDetails>,
        gas_report_traces: Vec<Vec<CallTraceArena>>,
        line_coverage: Option<HitMaps>,
        metrics: HashMap<String, InvariantMetrics>,
        failed_corpus_replays: usize,
        workers: usize,
        optimization_best_value: Option<I256>,
        optimization_best_sequence: Vec<BasicTxDetails>,
    ) -> Self {
        let mut failure_blocks = errors
            .values()
            .chain(handler_errors.values())
            .map(InvariantFuzzError::fork_block_number);
        let fork_block_number = failure_blocks
            .next()
            .flatten()
            .filter(|first| failure_blocks.all(|block| block == Some(*first)));

        Self {
            errors,
            handler_errors,
            runs,
            calls,
            reverts,
            last_run_inputs,
            gas_report_traces,
            line_coverage,
            metrics,
            failed_corpus_replays,
            workers,
            fork_block_number,
            optimization_best_value,
            optimization_best_sequence,
            optimization_preflight_errors: HashMap::default(),
            interrupted: false,
            symbolic_live: None,
            shrink_deadline: None,
        }
    }
}

/// Given the executor state, asserts that no invariant has been broken. Otherwise, it fills the
/// external `invariant_failures.failed_invariant` map and returns a generic error.
/// Either returns the call result if successful, or nothing if there was an error.
pub(crate) fn invariant_preflight_check<FEN: FoundryEvmNetwork>(
    invariant_contract: &InvariantContract<'_>,
    invariant_config: &InvariantConfig,
    targeted_contracts: &FuzzRunIdentifiedContracts,
    executor: &Executor<FEN>,
    calldata: &[BasicTxDetails],
    invariant_failures: &mut InvariantFailures,
) -> Result<()> {
    assert_invariants(
        invariant_contract,
        invariant_config,
        targeted_contracts,
        executor,
        calldata,
        invariant_failures,
        &mut PassedChecks::default(),
    )?;
    Ok(())
}

/// Returns true if this call failed due to a Solidity assertion:
/// - `Panic(0x01)`, or
/// - legacy invalid opcode assert behavior.
pub(crate) fn is_assertion_failure<FEN: FoundryEvmNetwork>(
    call_result: &RawCallResult<FEN>,
) -> bool {
    if !call_result.reverted {
        return false;
    }

    is_assert_panic(call_result.result.as_ref())
        || matches!(call_result.exit_reason, Some(InstrStop::InvalidFEOpcode))
        || is_revert_assertion_failure(call_result.result.as_ref())
}

fn is_assert_panic(data: &[u8]) -> bool {
    Panic::abi_decode(data).is_ok_and(|panic| panic == PanicKind::Assert.into())
}

fn is_revert_assertion_failure(data: &[u8]) -> bool {
    Revert::abi_decode(data).is_ok_and(|revert| revert.reason.contains(ASSERTION_FAILED_PREFIX))
}

/// Returns whether the current fuzz call should be treated as an assertion failure.
///
/// This covers Solidity `assert`, legacy invalid-opcode assertions, any failed `vm.assert*`
/// (whatever its message, and even if the call reverted afterwards or caught the assertion
/// revert), and the `GLOBAL_FAIL_SLOT` written by legacy `fail()`.
pub fn did_fail_on_assert<FEN: FoundryEvmNetwork>(
    call_result: &RawCallResult<FEN>,
    state_changeset: &PendingState,
) -> bool {
    is_assertion_failure(call_result)
        || call_result.failed_assertion.is_some()
        || call_result.has_state_snapshot_failure
        || Executor::<FEN>::has_pending_global_failure(state_changeset)
}

/// Given the executor state, asserts that no invariant has been broken. Otherwise, it fills the
/// external `invariant_failures.failed_invariant` map. Skips the checks that would repeat one of
/// `passed_checks`.
///
/// Returns the first newly-broken invariant in declaration order (if any), so callers can
/// attribute the failure event without re-scanning `invariant_failures.errors` afterwards.
pub(crate) fn assert_invariants<'a, FEN: FoundryEvmNetwork>(
    invariant_contract: &InvariantContract<'a>,
    invariant_config: &InvariantConfig,
    targeted_contracts: &FuzzRunIdentifiedContracts,
    executor: &Executor<FEN>,
    calldata: &[BasicTxDetails],
    invariant_failures: &mut InvariantFailures,
    passed_checks: &mut PassedChecks<FEN>,
) -> Result<(Option<&'a Function>, bool)> {
    let mut inner_sequence = None;
    let mut first_broken: Option<&'a Function> = None;
    let ctx = InvariantRunCtx {
        contract: invariant_contract,
        config: invariant_config,
        targeted_contracts,
        calldata,
    };

    passed_checks.start(executor);
    for (idx, (invariant, fail_on_revert)) in invariant_contract.invariant_fns.iter().enumerate() {
        // We only care about invariants which we haven't broken yet.
        if invariant_failures.has_failure(invariant)
            || passed_checks.repeats(idx, invariant_contract, executor)
        {
            continue;
        }

        let calldata = invariant_contract.invariant_calldata(idx);
        let (mut call_result, success) =
            call_invariant_function(executor, invariant_contract.address, calldata.clone())?;
        if call_result.execution_cancelled {
            return Ok((first_broken, true));
        }
        if success {
            passed_checks.record(idx, call_result);
        } else {
            call_result.failure_provenance =
                failure_provenance(executor, invariant_config, |executor| {
                    call_invariant_function(executor, invariant_contract.address, calldata)
                        .ok()
                        .map(|(result, _)| result)
                });
            let inner_sequence =
                inner_sequence.get_or_insert_with(|| invariant_inner_sequence(executor));
            let case = ctx.failed_case(
                invariant,
                *fail_on_revert,
                false,
                call_result,
                inner_sequence,
                Some(TerminalFailureSite::Invariant),
            );
            invariant_failures.record_failure(invariant, InvariantFuzzError::BrokenInvariant(case));
            if first_broken.is_none() {
                first_broken = Some(*invariant);
            }
        }
    }

    Ok((first_broken, false))
}

/// Helper function to initialize invariant inner sequence.
fn invariant_inner_sequence<FEN: FoundryEvmNetwork>(
    executor: &Executor<FEN>,
) -> Vec<Option<BasicTxDetails>> {
    let mut seq = vec![];
    if let Some(fuzzer) = &executor.inspector().fuzzer
        && let Some(call_generator) = &fuzzer.call_generator
    {
        seq.extend(call_generator.last_sequence.read().iter().cloned());
    }
    seq
}

/// Outcome of a per-call invariant check.
#[derive(Debug)]
pub(crate) struct ContinueOutcome {
    /// Whether the invariant campaign should keep running after this call.
    pub continues: bool,
    /// Whether an invariant or optimization call was halted by cancellation.
    pub cancelled: bool,
}

/// Returns if invariant test can continue and last successful call result of the invariant test
/// function (if it can continue).
///
/// For optimization mode (int256 return), tracks the max value but never fails on invariant.
/// For check mode, asserts the invariant and fails if broken.
///
/// `handler_target` / `handler_selector` identify the just-executed call, used to
/// attribute handler-side assertion failures.
///
/// `should_check` is true when `check_interval` puts a check on this call.
#[allow(clippy::too_many_arguments)]
pub(crate) fn can_continue<'a, FEN: FoundryEvmNetwork>(
    invariant_contract: &InvariantContract<'a>,
    invariant_test: &mut InvariantTest,
    invariant_run: &mut InvariantTestRun<FEN>,
    invariant_config: &InvariantConfig,
    call_result: RawCallResult<FEN>,
    state_changeset: &PendingState,
    handler_target: Address,
    handler_selector: Selector,
    assertion_failure: bool,
    should_check: bool,
    pre_merge_edges_hash: Option<B256>,
) -> Result<ContinueOutcome> {
    let is_optimization = invariant_contract.is_optimization();

    // Use the handler-gate variant so a stale committed `GLOBAL_FAIL_SLOT` from a
    // previously-recorded handler bug doesn't poison this gate (which would otherwise silently
    // skip every subsequent `assert_invariants` evaluation under `assertions_revert = false`).
    // Handler bugs are tracked separately in `failures.broken_handlers`.
    let handlers_succeeded = || {
        if !invariant_run.executor.legacy_assertions() {
            return invariant_run.executor.is_success_handler_gate(
                invariant_contract.address,
                false,
                Cow::Borrowed(state_changeset),
            );
        }

        invariant_test.targeted_contracts.targets().keys().all(|address| {
            invariant_run.executor.is_success_handler_gate(
                *address,
                false,
                Cow::Borrowed(state_changeset),
            )
        })
    };

    // Classify assertion failures first, so a caught `vm.assert*` that leaves no revert or fail
    // slot is recorded as a handler assertion bug.
    if !assertion_failure && !call_result.reverted && handlers_succeeded() {
        if let Some(traces) = call_result.traces {
            invariant_run.run_traces.push(traces);
        }

        if is_optimization {
            // Optimization mode: call invariant and track max value, never fail. A check that
            // repeats an earlier one returns a value this run already tracks.
            let anchor = invariant_contract.anchor_idx;
            invariant_run.passed_checks.start(&invariant_run.executor);
            if !invariant_run.passed_checks.repeats(
                anchor,
                invariant_contract,
                &invariant_run.executor,
            ) {
                let (inv_result, success) = call_invariant_function(
                    &invariant_run.executor,
                    invariant_contract.address,
                    invariant_contract.anchor_calldata(),
                )?;
                if inv_result.execution_cancelled {
                    return Ok(ContinueOutcome { continues: true, cancelled: true });
                }
                if success {
                    if inv_result.result.len() >= 32
                        && let Some(value) = I256::try_from_be_slice(&inv_result.result[..32])
                    {
                        // Track the best value and its prefix length for this run
                        // (used for corpus persistence — materialized once at run end).
                        if invariant_run.optimization_value.is_none_or(|prev| value > prev) {
                            invariant_run.optimization_value = Some(value);
                            invariant_run.optimization_prefix_len = invariant_run.inputs.len();
                        }
                    }
                    invariant_run.passed_checks.record(anchor, inv_result);
                }
            }
        } else {
            // Check mode: assert invariants and fail if broken.
            let (_, cancelled) = assert_invariants(
                invariant_contract,
                invariant_config,
                &invariant_test.targeted_contracts,
                &invariant_run.executor,
                &invariant_run.inputs,
                &mut invariant_test.test_data.failures,
                &mut invariant_run.passed_checks,
            )?;
            if cancelled {
                return Ok(ContinueOutcome { continues: true, cancelled: true });
            }
        }
    } else {
        let is_assert_failure = assertion_failure;
        let reverted = call_result.reverted;

        if reverted {
            invariant_test.test_data.failures.reverts += 1;
        }

        if is_assert_failure {
            // Handler-side assertion: deduped by `(reverter, selector)` site, shortest
            // sequence wins on collision.
            record_handler_assertion_bug(
                invariant_contract,
                invariant_config,
                &invariant_test.targeted_contracts,
                &mut invariant_test.test_data.failures,
                &mut invariant_run.inputs,
                handler_target,
                handler_selector,
                pre_merge_edges_hash,
                call_result,
                reverted,
                is_optimization,
            );

            // No invariant predicate broke; `broken = None`.
            let continues = invariant_test
                .test_data
                .failures
                .can_continue(invariant_contract.invariant_fns.len());
            return Ok(ContinueOutcome { continues, cancelled: false });
        }

        // Non-assertion revert: per-invariant `fail_on_revert` still marks affected
        // invariants as broken.
        let failing_invariants: Vec<_> = invariant_contract
            .invariant_fns
            .iter()
            .filter(|(invariant, fail_on_revert)| {
                *fail_on_revert && !invariant_test.test_data.failures.has_failure(invariant)
            })
            .collect();

        if let Some((first_invariant, _)) = failing_invariants.first() {
            // Build a base case_data attributed to the first failing invariant; clone it for
            // each subsequent broken invariant, retagging name/selector/`fail_on_revert` so
            // every recorded failure points at its own invariant body.
            let base = InvariantRunCtx {
                contract: invariant_contract,
                config: invariant_config,
                targeted_contracts: &invariant_test.targeted_contracts,
                calldata: &invariant_run.inputs,
            }
            .failed_case(
                first_invariant,
                invariant_config.fail_on_revert,
                is_assert_failure,
                call_result,
                &[],
                None,
            );

            for (invariant, fail_on_revert) in failing_invariants {
                let mut data = base.clone();
                data.fail_on_revert = *fail_on_revert;
                data.calldata = invariant.selector().into();
                data.test_error = TestError::Fail(
                    format!("{}, reason: {}", invariant.name, data.revert_reason).into(),
                    invariant_run.inputs.clone(),
                );
                // Handler asserts go to `broken_handlers` above; `BrokenInvariant` arm kept
                // for non-handler-routed assertion paths.
                invariant_test.test_data.failures.record_failure(
                    invariant,
                    if is_assert_failure {
                        InvariantFuzzError::BrokenInvariant(data)
                    } else {
                        InvariantFuzzError::Revert(data)
                    },
                );
            }
        }

        if reverted && !is_optimization && !invariant_config.has_delay() {
            // If we don't fail the test on revert, remove the reverted call from inputs.
            // Delay-enabled campaigns keep reverted calls so their warp/roll contribution can be
            // replayed.
            invariant_run.inputs.pop();
        }

        // A reverted call changes nothing that an invariant can read, unless the campaign has
        // delays: then its warp/roll stays. So with `check_interval = 1` and no delay, the check
        // after the last successful call still covers it. In every other case the state since
        // the last check is unchecked, so a revert on a check must not skip it.
        if reverted
            && should_check
            && !is_optimization
            && (invariant_config.check_interval != 1 || invariant_config.has_delay())
        {
            let (_, cancelled) = assert_invariants(
                invariant_contract,
                invariant_config,
                &invariant_test.targeted_contracts,
                &invariant_run.executor,
                &invariant_run.inputs,
                &mut invariant_test.test_data.failures,
                &mut invariant_run.passed_checks,
            )?;
            if cancelled {
                return Ok(ContinueOutcome { continues: true, cancelled: true });
            }
        }
    }

    let continues =
        invariant_test.test_data.failures.can_continue(invariant_contract.invariant_fns.len());
    Ok(ContinueOutcome { continues, cancelled: false })
}

/// Given the executor state, asserts conditions within `afterInvariant` function.
///
/// Returns `Some(anchor)` if the hook failed (so the caller can record the failure event
/// without re-scanning the failures map), or `None` if the hook succeeded.
pub(crate) fn assert_after_invariant<'a, FEN: FoundryEvmNetwork>(
    invariant_contract: &InvariantContract<'a>,
    invariant_test: &mut InvariantTest,
    invariant_run: &InvariantTestRun<FEN>,
    invariant_config: &InvariantConfig,
) -> Result<(Option<&'a Function>, bool)> {
    let executor = &invariant_run.executor;
    let (mut call_result, success) =
        call_after_invariant_function(executor, invariant_contract.address)?;
    if call_result.execution_cancelled {
        return Ok((None, true));
    }
    // Fail the test case if `afterInvariant` doesn't succeed.
    if success {
        return Ok((None, false));
    }
    call_result.failure_provenance = failure_provenance(executor, invariant_config, |executor| {
        call_after_invariant_function(executor, invariant_contract.address)
            .ok()
            .map(|(result, _)| result)
    });
    // `afterInvariant` failures are contract-wide (no specific invariant body executed),
    // so attribute to the campaign anchor.
    let anchor = invariant_contract.anchor();
    let mut case_data = InvariantRunCtx {
        contract: invariant_contract,
        config: invariant_config,
        targeted_contracts: &invariant_test.targeted_contracts,
        calldata: &invariant_run.inputs,
    }
    .failed_case(
        anchor,
        invariant_config.fail_on_revert,
        false,
        call_result,
        &[],
        Some(TerminalFailureSite::AfterInvariant),
    );
    case_data.after_invariant = true;
    invariant_test
        .test_data
        .failures
        .record_failure(anchor, InvariantFuzzError::BrokenInvariant(case_data));
    Ok((Some(anchor), false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executors::{EarlyExit, ExecutorBuilder};
    use alloy_dyn_abi::JsonAbiExt;
    use alloy_primitives::{Bytes, U256};
    use alloy_sol_types::SolCall;
    use evm2::bytecode::Bytecode;
    use foundry_cheatcodes::{CheatsConfig, Vm::expectRevert_0Call};
    use foundry_config::Config;
    use foundry_evm_core::{
        constants::{CALLER, CHEATCODE_ADDRESS},
        evm::EthEvmNetwork,
        opts::EvmOpts,
    };
    use foundry_evm_fuzz::invariant::TargetedContracts;
    use std::sync::Arc;

    fn panic_payload(code: u8) -> Bytes {
        let mut payload = vec![0_u8; 36];
        payload[..4].copy_from_slice(&[0x4e, 0x48, 0x7b, 0x71]);
        payload[35] = code;
        payload.into()
    }

    #[test]
    fn cancellation_does_not_record_call_end_rewrite_as_invariant_failure() {
        let cheats_config =
            Arc::new(CheatsConfig::new(&Config::default(), EvmOpts::default(), None, None, false));
        let mut executor = crate::executors::test_executor(
            ExecutorBuilder::<EthEvmNetwork>::default()
                .inspectors(|stack| stack.cheatcodes(cheats_config))
                .gas_limit(1 << 24),
            Default::default(),
        );
        let invariant_address = Address::repeat_byte(0x11);
        executor
            .set_code(
                invariant_address,
                Bytecode::new_raw(Bytes::from_static(&[0x5b, 0x60, 0x00, 0x56])),
            )
            .unwrap();
        let expect_result = executor
            .transact_raw(
                CALLER,
                CHEATCODE_ADDRESS,
                expectRevert_0Call {}.abi_encode().into(),
                U256::ZERO,
            )
            .unwrap();
        assert!(!expect_result.reverted);

        let early_exit = EarlyExit::new(false);
        executor.inspector_mut().set_early_exit(early_exit.clone());
        early_exit.record_ctrl_c();

        let invariant = Function::parse("invariant_ok() view returns (bool)").unwrap();
        let mut abi = alloy_json_abi::JsonAbi::new();
        abi.functions.entry(invariant.name.clone()).or_default().push(invariant.clone());
        let invariant_contract = InvariantContract::new(
            invariant_address,
            "InvariantTest",
            vec![(&invariant, false)],
            0,
            false,
            &abi,
        );

        let (_, success) = call_invariant_function(
            &executor.clone(),
            invariant_address,
            invariant.abi_encode_input(&[]).unwrap().into(),
        )
        .unwrap();
        assert!(!success, "pending expectRevert should rewrite the interrupted call");

        let targets = FuzzRunIdentifiedContracts::new(TargetedContracts::new(), false);
        let mut failures = InvariantFailures::new();
        let broken = assert_invariants(
            &invariant_contract,
            &InvariantConfig::default(),
            &targets,
            &executor,
            &[],
            &mut failures,
            &mut PassedChecks::default(),
        )
        .unwrap();

        assert!(broken.0.is_none());
        assert!(broken.1);
        assert_eq!(failures.invariant_count(), 0);
    }

    #[test]
    fn detects_assert_panic_code() {
        let call_result = RawCallResult::<EthEvmNetwork> {
            reverted: true,
            result: panic_payload(0x01),
            ..Default::default()
        };
        assert!(is_assertion_failure(&call_result));
    }

    #[test]
    fn ignores_non_assert_panic_code() {
        let call_result = RawCallResult::<EthEvmNetwork> {
            reverted: true,
            result: panic_payload(0x11),
            ..Default::default()
        };
        assert!(!is_assertion_failure(&call_result));
    }

    #[test]
    fn detects_legacy_invalid_opcode_assert() {
        let call_result = RawCallResult::<EthEvmNetwork> {
            reverted: true,
            exit_reason: Some(InstrStop::InvalidFEOpcode),
            ..Default::default()
        };
        assert!(is_assertion_failure(&call_result));
    }

    #[test]
    fn detects_assertion_failure_revert_reason() {
        let call_result = RawCallResult::<EthEvmNetwork> {
            reverted: true,
            result: Revert { reason: format!("{ASSERTION_FAILED_PREFIX}: expected") }
                .abi_encode()
                .into(),
            ..Default::default()
        };
        assert!(is_assertion_failure(&call_result));
    }

    #[test]
    fn ignores_empty_cheatcode_revert() {
        let call_result = RawCallResult::<EthEvmNetwork> {
            reverted: true,
            result: Bytes::new(),
            reverter: Some(CHEATCODE_ADDRESS),
            ..Default::default()
        };
        assert!(!is_assertion_failure(&call_result));
    }
}
