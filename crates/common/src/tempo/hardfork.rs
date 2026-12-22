//! Tempo hardfork activation queries.

use super::{fee_token_balance, keeps_fee_token_unset, resolve_and_set_fee_token};
use crate::{FoundryTransactionBuilder, provider::is_rpc_method_not_found};
use alloy_network::{Network, TransactionBuilder};
use alloy_primitives::{Address, U256};
use alloy_provider::Provider;
use alloy_rpc_types::BlockId;
use alloy_transport::{TransportError, TransportErrorKind};
use eyre::Result;
use serde::Deserialize;
use tempo_alloy::{chainspec::hardfork::TempoHardfork, rpc::ForkSchedule};
use tempo_primitives::transaction::{FEE_PAYER_SIGNATURE_MARKER, TEMPO_EXPIRING_NONCE_KEY};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AnvilNodeInfo {
    hard_fork: Option<String>,
    network: Option<String>,
}

/// Returns whether `hardfork` is active at the head of the chain behind `provider`.
///
/// Queries `tempo_forkSchedule` and falls back to `anvil_nodeInfo` for older Anvil nodes, which do
/// not serve the fork schedule. When the active hardfork is newer than the ones this build knows,
/// the schedule still tells whether `hardfork` is active. Fails when neither source tells.
pub async fn is_tempo_hardfork_active<N: Network, P: Provider<N>>(
    provider: &P,
    hardfork: TempoHardfork,
) -> Result<bool> {
    let schedule = match fork_schedule(provider).await {
        Ok(schedule) => schedule,
        Err(err) => return Ok(anvil_hardfork_or(provider, err).await? >= hardfork),
    };
    match active_hardfork(&schedule) {
        Ok(active) => Ok(active >= hardfork),
        Err(err) => schedule
            .schedule
            .iter()
            .find(|fork| fork.name.parse().ok() == Some(hardfork))
            .map(|fork| fork.active)
            .ok_or_else(|| err.into()),
    }
}

/// Returns the Tempo hardfork active on the RPC, falling back to `anvil_nodeInfo` for nodes that
/// do not serve the fork schedule.
pub async fn active_tempo_hardfork<N: Network, P: Provider<N>>(
    provider: &P,
) -> Result<TempoHardfork> {
    match fork_schedule(provider).await {
        Ok(schedule) => Ok(active_hardfork(&schedule)?),
        Err(err) => Ok(anvil_hardfork_or(provider, err).await?),
    }
}

/// Fails when `tx` carries a non-zero expiring nonce and the chain is known to predate T12.
///
/// TIP-1106 turns the nonce of an expiring nonce transaction into an opaque discriminator from
/// T12 on. Earlier hardforks reject any value other than zero. When the active hardfork cannot be
/// determined the check is skipped and validation is left to the node.
pub async fn ensure_expiring_nonce_discriminator_active<N: Network, P: Provider<N>>(
    provider: &P,
    tx: &N::TransactionRequest,
) -> Result<()>
where
    N::TransactionRequest: FoundryTransactionBuilder<N>,
{
    if tx.nonce_key() == Some(TEMPO_EXPIRING_NONCE_KEY)
        && let Some(nonce) = tx.nonce().filter(|nonce| *nonce != 0)
        && matches!(is_tempo_hardfork_active(provider, TempoHardfork::T12).await, Ok(false))
    {
        eyre::bail!(
            "expiring nonce transactions must use nonce 0 before the Tempo T12 hardfork, got nonce {nonce}; non-zero expiring nonce discriminators (TIP-1106) are not active on this chain"
        );
    }
    Ok(())
}

/// Estimates the gas of `request`, a transaction a fee payer will sponsor, at `block`, or at the
/// node's default block when `None`.
///
/// The estimate is unpriced: a node caps a priced estimate by the gas the sender's fee token
/// balance pays for, and a sponsored sender need not hold any.
///
/// A node estimates the request as if the sender paid, and the fee token it resolves for that
/// warms storage the transaction may touch too, so a request naming no fee token is estimated with
/// the one `sponsor`, when known, pays with: its stored preference, or else a fallback fee token of
/// the active hardfork. The protocol charges the first fallback token whose balance covers the
/// fee, which an unpriced estimate cannot tell, so the request is estimated with every fallback
/// token the sponsor holds, or the first one when it holds none, and the largest estimate wins.
/// Only the estimate names the fallback token, so the sponsor digest of the transaction does not
/// depend on balances.
///
/// From T14 a fee payer signature costs one cold account access: the fee payer's account is read
/// to check that its root key is not retired. The sponsor signs after estimation, because its
/// signature commits to the gas limit, so the request carries [`FEE_PAYER_SIGNATURE_MARKER`] in its
/// place, for which a Tempo node adds that access to the estimate. Before T14 nodes do not handle
/// the marker, so it is not set there and when the hardfork is unknown.
///
/// Also returns the hardfork it read from the node, if it read one, so callers can reuse it.
pub async fn estimate_sponsored_gas<N: Network, P: Provider<N>>(
    provider: &P,
    mut request: N::TransactionRequest,
    sponsor: Option<Address>,
    block: Option<BlockId>,
) -> Result<(u64, Option<TempoHardfork>), TransportError>
where
    N::TransactionRequest: FoundryTransactionBuilder<N>,
{
    let (hardfork, fee_tokens) =
        mark_sponsored_gas_estimation(provider, &mut request, sponsor).await;
    if fee_tokens.is_empty() {
        return Ok((provider.estimate_gas(request).block_opt(block).await?, hardfork));
    }
    let mut gas = 0;
    for fee_token in fee_tokens {
        request.set_fee_token(fee_token);
        gas = gas.max(provider.estimate_gas(request.clone()).block_opt(block).await?);
    }
    Ok((gas, hardfork))
}

/// Prepares `request` for [`estimate_sponsored_gas`]: unprices it, gives it the stored fee token
/// of `sponsor` and the fee payer signature marker. Returns the hardfork it read and the fallback
/// fee tokens to estimate with, which is empty when the request keeps its fee token.
pub(super) async fn mark_sponsored_gas_estimation<N: Network, P: Provider<N>>(
    provider: &P,
    request: &mut N::TransactionRequest,
    sponsor: Option<Address>,
) -> (Option<TempoHardfork>, Vec<Address>)
where
    N::TransactionRequest: FoundryTransactionBuilder<N>,
{
    request.reset_gas_fees();
    let sponsor_without_token = match sponsor {
        Some(sponsor) => {
            let resolved = resolve_and_set_fee_token(Some(provider), request, Some(sponsor)).await;
            matches!(resolved, Ok(None)).then_some(sponsor)
        }
        None => None,
    };
    let Ok(hardfork) = active_tempo_hardfork(provider).await else { return (None, Vec::new()) };
    let fee_tokens = match sponsor_without_token {
        Some(sponsor) if request.is_tempo_aa() && !keeps_fee_token_unset::<N>(request) => {
            held_fallback_fee_tokens(provider, hardfork, sponsor).await
        }
        _ => Vec::new(),
    };
    if request.fee_payer_signature().is_none() && hardfork >= TempoHardfork::T14 {
        request.set_fee_payer_signature(FEE_PAYER_SIGNATURE_MARKER);
    }
    (Some(hardfork), fee_tokens)
}

/// Returns the fallback fee tokens of `hardfork` that `account` holds, in the order the protocol
/// tries them, or the first one when it holds none or a balance cannot be read.
pub async fn held_fallback_fee_tokens<N: Network, P: Provider<N>>(
    provider: &P,
    hardfork: TempoHardfork,
    account: Address,
) -> Vec<Address> {
    let fallback_tokens = hardfork.fallback_fee_tokens();
    let mut held = Vec::new();
    if fallback_tokens.len() > 1 {
        for &token in fallback_tokens {
            if fee_token_balance(provider, token, account).await > U256::ZERO {
                held.push(token);
            }
        }
    }
    if held.is_empty() {
        held.push(fallback_tokens[0]);
    }
    held
}

async fn fork_schedule<N: Network, P: Provider<N>>(
    provider: &P,
) -> Result<ForkSchedule, TransportError> {
    provider.raw_request("tempo_forkSchedule".into(), ()).await
}

/// Returns the active hardfork of `schedule`, or an error when this build does not know it.
fn active_hardfork(schedule: &ForkSchedule) -> Result<TempoHardfork, TransportError> {
    schedule.active.parse().map_err(TransportErrorKind::custom)
}

/// Returns the hardfork `anvil_nodeInfo` reports if `err` says that the node does not serve the
/// fork schedule, otherwise `err`.
async fn anvil_hardfork_or<N: Network, P: Provider<N>>(
    provider: &P,
    err: TransportError,
) -> Result<TempoHardfork, TransportError> {
    if is_rpc_method_not_found(&err)
        && let Ok(Some(hardfork)) = anvil_tempo_hardfork(provider).await
    {
        return Ok(hardfork);
    }
    Err(err)
}

async fn anvil_tempo_hardfork<N: Network, P: Provider<N>>(
    provider: &P,
) -> Result<Option<TempoHardfork>, TransportError> {
    let info = provider.raw_request::<_, AnvilNodeInfo>("anvil_nodeInfo".into(), ()).await?;
    Ok(hardfork_from_anvil_node_info(&info))
}

fn hardfork_from_anvil_node_info(info: &AnvilNodeInfo) -> Option<TempoHardfork> {
    if info.network.as_deref() != Some("tempo") {
        return None;
    }
    info.hard_fork.as_deref()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_json_rpc::ErrorPayload;
    use alloy_provider::{ProviderBuilder, mock::Asserter};
    use tempo_alloy::{TempoNetwork, rpc::TempoTransactionRequest};

    fn mocked_provider(asserter: Asserter) -> impl Provider<TempoNetwork> {
        ProviderBuilder::new().network::<TempoNetwork>().connect_mocked_client(asserter)
    }

    #[tokio::test]
    async fn tempo_fork_schedule_detects_t3_activation() {
        for (active, expected) in [("T2", false), ("T3", true), ("T13", true), ("T14", true)] {
            let asserter = Asserter::new();
            asserter.push_success(&serde_json::json!({ "active": active, "schedule": [] }));
            let provider = mocked_provider(asserter);
            assert_eq!(
                is_tempo_hardfork_active(&provider, TempoHardfork::T3).await.unwrap(),
                expected
            );
        }
    }

    #[tokio::test]
    async fn tempo_fork_schedule_rejects_unknown_hardfork() {
        let asserter = Asserter::new();
        asserter.push_success(&serde_json::json!({ "active": "FutureFork", "schedule": [] }));
        let provider = mocked_provider(asserter);
        assert!(is_tempo_hardfork_active(&provider, TempoHardfork::T3).await.is_err());
    }

    #[tokio::test]
    async fn tempo_fork_schedule_answers_for_known_hardforks_below_an_unknown_one() {
        for (hardfork, expected) in [
            (TempoHardfork::T3, Some(true)),
            (TempoHardfork::T4, Some(false)),
            (TempoHardfork::T5, None),
        ] {
            let asserter = Asserter::new();
            asserter.push_success(&serde_json::json!({
                "active": "FutureFork",
                "schedule": [
                    { "name": "T3", "activationTime": 0, "active": true },
                    { "name": "T4", "activationTime": 100, "active": false },
                    { "name": "FutureFork", "activationTime": 1, "active": true },
                ],
            }));
            let provider = mocked_provider(asserter);
            assert_eq!(is_tempo_hardfork_active(&provider, hardfork).await.ok(), expected);
        }
    }

    #[test]
    fn hardfork_from_anvil_node_info_requires_tempo_network() {
        let info = |network: &str, hard_fork: &str| AnvilNodeInfo {
            network: Some(network.to_string()),
            hard_fork: Some(hard_fork.to_string()),
        };
        assert_eq!(hardfork_from_anvil_node_info(&info("tempo", "T3")), Some(TempoHardfork::T3));
        assert_eq!(hardfork_from_anvil_node_info(&info("tempo", "T11")), Some(TempoHardfork::T11));
        assert_eq!(hardfork_from_anvil_node_info(&info("tempo", "FutureFork")), None);
        assert_eq!(hardfork_from_anvil_node_info(&info("ethereum", "T3")), None);
    }

    #[tokio::test]
    async fn anvil_node_info_fallback_detects_hardfork_activation() {
        let asserter = Asserter::new();
        for _ in 0..2 {
            asserter.push_failure(ErrorPayload {
                code: -32601,
                message: "Method not found".into(),
                data: None,
            });
            asserter.push_success(&serde_json::json!({ "network": "tempo", "hardFork": "T3" }));
        }
        let provider =
            ProviderBuilder::new().network::<TempoNetwork>().connect_mocked_client(asserter);
        assert!(is_tempo_hardfork_active(&provider, TempoHardfork::T3).await.unwrap());
        assert!(!is_tempo_hardfork_active(&provider, TempoHardfork::T4).await.unwrap());
    }

    #[tokio::test]
    async fn expiring_nonce_discriminator_requires_t12_when_hardfork_is_known() {
        let request = |nonce_key, nonce| {
            let mut tx = TempoTransactionRequest::default();
            tx.set_nonce_key(nonce_key);
            tx.set_nonce(nonce);
            tx
        };
        let discriminator = request(TEMPO_EXPIRING_NONCE_KEY, 7);

        // `None` leaves the mock without a response, so any hardfork query fails.
        for (tx, active, accepted) in [
            (&discriminator, Some("T11"), false),
            (&discriminator, Some("T12"), true),
            (&discriminator, Some("FutureFork"), true),
            (&discriminator, None, true),
            (&request(TEMPO_EXPIRING_NONCE_KEY, 0), None, true),
            (&request(U256::from(1), 7), None, true),
        ] {
            let asserter = Asserter::new();
            if let Some(active) = active {
                asserter.push_success(&serde_json::json!({ "active": active, "schedule": [] }));
            }
            let provider = mocked_provider(asserter);
            let result = ensure_expiring_nonce_discriminator_active(&provider, tx).await;
            assert_eq!(
                result.is_ok(),
                accepted,
                "nonce {:?} at {active:?}: {result:?}",
                tx.nonce()
            );
        }
    }
}
