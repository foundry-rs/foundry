//! Worker-local call execution policy shared by stateless and invariant fuzz campaigns.

use super::{Executor, RawCallResult};
use alloy_network::TransactionBuilder;
use alloy_primitives::{TxKind, U256};
use evm2::registry::HandlerError;
use eyre::{Result, eyre};
use foundry_evm_core::{
    backend::TransactionValidationError,
    constants::MAGIC_ASSUME,
    evm::{BlockEnvFor, FoundryEvmNetwork},
};
use foundry_evm_fuzz::BasicTxDetails;

/// The small set of execution policies which differ between fuzzing modes.
#[derive(Clone, Copy, Debug)]
pub(crate) enum FuzzCampaignMode {
    /// Stateless calls never mutate the worker executor.
    Stateless,
    /// Accepted invariant calls mutate it and predicates run at the configured cadence.
    Invariant { check_interval: u32, optimization: bool },
}

/// Classification produced by the common call loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CampaignCallKind {
    Accepted,
    AssumptionRejected,
}

pub(crate) enum CampaignEvent<'a, FEN: FoundryEvmNetwork> {
    Feedback(&'a mut RawCallResult<FEN>),
    Check { result: &'a mut Option<RawCallResult<FEN>>, kind: CampaignCallKind, should_check: bool },
    Advance,
    Next { discarded: bool, depth: u32 },
    PostCheck,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CampaignControl {
    Continue,
    Stop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CampaignSequenceOutcome {
    Complete,
    Cancelled,
    Stopped,
}

/// Concrete worker-local campaign execution policy.
pub(crate) struct FuzzCampaign {
    mode: FuzzCampaignMode,
}

impl FuzzCampaign {
    pub(crate) const fn new(mode: FuzzCampaignMode) -> Self {
        Self { mode }
    }

    /// Drives one concrete sequence, including execution, classification, and lifecycle events.
    pub(crate) fn run_sequence<S, FEN, Parts, Depth, Stop, Event>(
        &self,
        state: &mut S,
        run_depth: u32,
        mut parts: Parts,
        mut depth: Depth,
        mut should_stop: Stop,
        mut on_event: Event,
    ) -> Result<CampaignSequenceOutcome>
    where
        FEN: FoundryEvmNetwork,
        Parts: for<'a> FnMut(&'a mut S) -> (&'a mut Executor<FEN>, &'a mut BasicTxDetails),
        Depth: FnMut(&S) -> u32,
        Stop: FnMut(&S) -> bool,
        Event: for<'a> FnMut(&mut S, CampaignEvent<'a, FEN>) -> Result<CampaignControl>,
    {
        let outcome = loop {
            if depth(state) >= run_depth {
                break CampaignSequenceOutcome::Complete;
            }
            if should_stop(state) {
                return Ok(CampaignSequenceOutcome::Cancelled);
            }
            let current_depth = depth(state);
            let last_call = current_depth == run_depth - 1;
            let (mut result, block_snapshot) = {
                let (executor, tx) = parts(state);
                let snapshot = matches!(self.mode, FuzzCampaignMode::Invariant { .. })
                    .then(|| BlockSnapshot::for_delayed_call(executor, tx))
                    .flatten();
                let result = match self.mode {
                    FuzzCampaignMode::Stateless => executor.call_raw(
                        tx.sender,
                        tx.call_details.target,
                        tx.call_details.calldata.clone(),
                        tx.call_details.value.unwrap_or_default(),
                    )?,
                    FuzzCampaignMode::Invariant { .. } => execute_invariant_tx(executor, tx)?,
                };
                (result, snapshot)
            };
            if result.execution_cancelled {
                if let Some(snapshot) = block_snapshot {
                    let (executor, _) = parts(state);
                    snapshot.restore(executor);
                }
                return Ok(CampaignSequenceOutcome::Cancelled);
            }
            on_event(state, CampaignEvent::Feedback(&mut result))?;
            let kind = match self.mode {
                FuzzCampaignMode::Invariant { .. } => {
                    let (executor, _) = parts(state);
                    transition_invariant_call(executor, &mut result, block_snapshot)
                }
                FuzzCampaignMode::Stateless => {
                    if result.result.as_ref() == MAGIC_ASSUME {
                        CampaignCallKind::AssumptionRejected
                    } else {
                        CampaignCallKind::Accepted
                    }
                }
            };
            let discarded = kind == CampaignCallKind::AssumptionRejected;
            let should_check = match self.mode {
                FuzzCampaignMode::Stateless => true,
                FuzzCampaignMode::Invariant { optimization: true, .. } => true,
                FuzzCampaignMode::Invariant { check_interval: 0, .. } => last_call,
                FuzzCampaignMode::Invariant { check_interval, .. } => {
                    check_interval == 1
                        || (current_depth + 1).is_multiple_of(check_interval)
                        || last_call
                }
            };
            let mut result = Some(result);
            if on_event(state, CampaignEvent::Check { result: &mut result, kind, should_check })?
                == CampaignControl::Stop
            {
                break CampaignSequenceOutcome::Stopped;
            }
            if !discarded {
                on_event(state, CampaignEvent::Advance)?;
            }
            let next_depth = depth(state);
            on_event(state, CampaignEvent::Next { discarded, depth: next_depth })?;
        };
        on_event(state, CampaignEvent::PostCheck)?;
        Ok(outcome)
    }
}

struct BlockSnapshot<FEN: FoundryEvmNetwork> {
    env: BlockEnvFor<FEN>,
    cheatcode: Option<BlockEnvFor<FEN>>,
}

impl<FEN: FoundryEvmNetwork> BlockSnapshot<FEN> {
    fn for_delayed_call(executor: &Executor<FEN>, tx: &BasicTxDetails) -> Option<Self> {
        let has_delay = tx.warp.is_some_and(|delay| !delay.is_zero())
            || tx.roll.is_some_and(|delay| !delay.is_zero());
        has_delay.then(|| Self::new(executor))
    }

    fn new(executor: &Executor<FEN>) -> Self {
        Self {
            env: executor.evm_env().block,
            cheatcode: executor.inspector().cheatcodes.as_ref().and_then(|c| c.block),
        }
    }

    fn restore(self, executor: &mut Executor<FEN>) {
        executor.evm_env_mut().block = self.env;
        if let Some(cheatcodes) = executor.inspector_mut().cheatcodes.as_mut() {
            cheatcodes.block = self.cheatcode;
        }
    }
}

fn transition_invariant_call<FEN: FoundryEvmNetwork>(
    executor: &mut Executor<FEN>,
    result: &mut RawCallResult<FEN>,
    block_snapshot: Option<BlockSnapshot<FEN>>,
) -> CampaignCallKind {
    if result.result.as_ref() == MAGIC_ASSUME {
        if let Some(snapshot) = block_snapshot {
            snapshot.restore(executor);
        }
        CampaignCallKind::AssumptionRejected
    } else {
        executor.commit(result);
        CampaignCallKind::Accepted
    }
}

/// Executes and commits one invariant replay call with live campaign semantics.
pub(super) fn execute_invariant_replay_tx<FEN: FoundryEvmNetwork>(
    executor: &mut Executor<FEN>,
    tx: &BasicTxDetails,
) -> Result<(CampaignCallKind, RawCallResult<FEN>)> {
    execute_invariant_replay_tx_with(executor, tx, |_, _| ())
        .map(|(kind, result, ())| (kind, result))
}

/// Like [`execute_invariant_replay_tx`], and runs `inspect` on the call result before the call is
/// committed, so the executor still holds the state the call ran on.
pub(super) fn execute_invariant_replay_tx_with<FEN: FoundryEvmNetwork, T>(
    executor: &mut Executor<FEN>,
    tx: &BasicTxDetails,
    inspect: impl FnOnce(&Executor<FEN>, &mut RawCallResult<FEN>) -> T,
) -> Result<(CampaignCallKind, RawCallResult<FEN>, T)> {
    let block_snapshot = BlockSnapshot::for_delayed_call(executor, tx);
    let mut result = execute_invariant_tx(executor, &mut tx.clone())?;
    if result.execution_cancelled {
        if let Some(snapshot) = block_snapshot {
            snapshot.restore(executor);
        }
        return Err(eyre!("invariant replay call was cancelled"));
    }
    let inspected = inspect(executor, &mut result);
    let kind = transition_invariant_call(executor, &mut result, block_snapshot);
    Ok((kind, result, inspected))
}

pub(super) fn execute_invariant_tx<FEN: FoundryEvmNetwork>(
    executor: &mut Executor<FEN>,
    tx: &mut BasicTxDetails,
) -> Result<RawCallResult<FEN>> {
    apply_block_delay(executor, tx.warp.unwrap_or_default(), tx.roll.unwrap_or_default());
    let value = match tx.call_details.value {
        Some(requested) if !requested.is_zero() => requested.min(executor.get_balance(tx.sender)?),
        _ => U256::ZERO,
    };
    // Persist exactly what was sent so replay, shrinking, and corpus entries do not claim an
    // unavailable value was executed.
    tx.call_details.value = (!value.is_zero()).then_some(value);
    let (mut evm_env, mut tx_request) = executor.prepare_call_env(
        tx.sender,
        TxKind::Call(tx.call_details.target),
        tx.call_details.calldata.clone(),
        value,
    );
    // Executions are fee-less, so the call reads its fuzzed gas price through the cheatcode
    // override, which is restored for the invariant checks and later calls. A `vm.txGasPrice`
    // override wins, so the call then records no gas price it did not read.
    let fork_id = executor.backend().active_fork_id();
    let restored_gas_price = tx.call_details.gas_price.and_then(|price| {
        let cheats = executor.inspector_mut().cheatcodes.as_mut()?;
        let overridden = cheats
            .env_overrides
            .get(fork_id)
            .is_some_and(|overrides| overrides.gas_price_override().is_some());
        (!overridden).then(|| cheats.gas_price.replace(price.into()))
    });
    if restored_gas_price.is_none() {
        tx.call_details.gas_price = None;
    }
    // The network rejects a transaction whose gas limit is below its intrinsic gas or, from
    // Prague, the EIP-7623 calldata floor. Large fuzzed arrays or network-specific charges reach
    // them under a low `call_gas_limit` or project `gas_limit`, and the error would abort the
    // campaign, so the call runs again with the gas the network requires. Intrinsic gas is checked
    // before the floor, so at most two retries are needed.
    let mut result = executor.call_with_env(evm_env, tx_request.clone());
    for _ in 0..2 {
        let Err(error) = &result else { break };
        let Some(
            &(HandlerError::IntrinsicGasTooLow { required, .. }
            | HandlerError::GasLimitBelowFloor { required, .. }),
        ) = error.chain().find_map(|cause| {
            cause.downcast_ref::<HandlerError>().or_else(|| {
                cause.downcast_ref::<TransactionValidationError>().map(|error| &error.error)
            })
        })
        else {
            break;
        };
        tx_request.set_gas_limit(required);
        evm_env.block.gas_limit = evm_env.block.gas_limit.max(U256::from(required));
        result = executor.call_with_env(evm_env, tx_request.clone());
    }
    if let Some(gas_price) = restored_gas_price {
        if let Some(cheats) = executor.inspector_mut().cheatcodes.as_mut() {
            cheats.gas_price = gas_price;
        }
        // A committed call persists the cheatcode state it ran with.
        if let Ok(result) = &mut result
            && let Some(cheats) = result.cheatcodes.as_mut()
        {
            cheats.gas_price = gas_price;
        }
    }
    result.map_err(|error| eyre!("Could not make raw evm call: {error}"))
}

/// Advances the execution block environment and the cheatcode block override by an invariant
/// call's warp and roll delays.
pub(super) fn apply_block_delay<FEN: FoundryEvmNetwork>(
    executor: &mut Executor<FEN>,
    warp: U256,
    roll: U256,
) {
    if warp.is_zero() && roll.is_zero() {
        return;
    }
    let needs_cheatcode_block = executor
        .inspector()
        .cheatcodes
        .as_ref()
        .is_some_and(|cheatcodes| cheatcodes.block.is_none());
    let block_env = {
        let block_env = &mut executor.evm_env_mut().block;
        block_env.timestamp += warp;
        block_env.number += roll;
        needs_cheatcode_block.then_some(*block_env)
    };
    if let Some(cheatcodes) = executor.inspector_mut().cheatcodes.as_mut() {
        if let Some(block) = cheatcodes.block.as_mut() {
            block.timestamp += warp;
            block.number += roll;
        } else {
            cheatcodes.block = Some(block_env.unwrap());
        }
    }
}
