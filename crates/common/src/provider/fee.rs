//! EIP-1559 fee estimation with configurable presets.
//!
//! Estimates `maxFeePerGas` and `maxPriorityFeePerGas` from `eth_feeHistory`,
//! where the chosen [`Eip1559FeeEstimatePreset`] selects the reward percentile
//! used for the priority fee and the multiplier applied to the base fee.

use super::BlockNotFound;
use crate::FoundryTransactionBuilder;
use alloy_consensus::BlockHeader;
use alloy_eips::BlockNumberOrTag;
use alloy_network::{BlockResponse, Network, TransactionBuilder};
use alloy_provider::{Provider, utils::Eip1559Estimation};
use eyre::{Result, WrapErr};
use foundry_config::Eip1559FeeEstimatePreset;
use tempo_alloy::chainspec::constants::gas::TEMPO_T7_BASE_FEE_CAP;

/// The number of past blocks sampled from `eth_feeHistory` for fee estimation.
const FEE_HISTORY_BLOCKS: u64 = 10;

/// The minimum priority fee to provide, in wei.
const MIN_PRIORITY_FEE: u128 = 1;

/// Gas used ratio below which a block is treated as near-empty and its reward is
/// dropped from sampling, so one-off tips in otherwise idle blocks do not
/// dominate the cross-block median on low-traffic chains. Local heuristic: there
/// is no protocol-defined utilization threshold for priority-fee estimation.
const MIN_GAS_USED_RATIO: f64 = 0.1;

/// The resolved EIP-1559 fees together with the base fee they were derived from.
///
/// The base fee is surfaced so callers can present a fee breakdown (max fee /
/// priority fee / base fee) instead of a single, easily-misread "gas price".
#[derive(Clone, Copy, Debug)]
pub struct ResolvedEip1559Fees {
    /// `maxFeePerGas`.
    pub max_fee_per_gas: u128,
    /// `maxPriorityFeePerGas`.
    pub max_priority_fee_per_gas: u128,
    /// The base fee of the latest block the estimate was derived from.
    pub base_fee_per_gas: u128,
}

impl ResolvedEip1559Fees {
    /// Returns the max fee and priority fee as an [`Eip1559Estimation`], dropping
    /// the base fee.
    pub const fn estimation(&self) -> Eip1559Estimation {
        Eip1559Estimation {
            max_fee_per_gas: self.max_fee_per_gas,
            max_priority_fee_per_gas: self.max_priority_fee_per_gas,
        }
    }

    /// Adapts fees from [`estimate_eip1559_fees`] to Tempo's fee market.
    ///
    /// Under TIP-1067 the base fee prices congestion and a tip does not buy earlier inclusion, so
    /// the tip is zero, as the node suggests, unless `preset` is
    /// [`Eip1559FeeEstimatePreset::Aggressive`]. Tempo reserves `gas_limit * maxFeePerGas` from
    /// the fee token before execution, so the base-fee buffer stops at [`TEMPO_T7_BASE_FEE_CAP`],
    /// which the base fee never exceeds. The fixed base fee before T7 is above the cap and needs
    /// no buffer.
    pub fn for_tempo(self, preset: Eip1559FeeEstimatePreset) -> Self {
        let max_priority_fee_per_gas = if preset == Eip1559FeeEstimatePreset::Aggressive {
            self.max_priority_fee_per_gas
        } else {
            0
        };
        let base_fee_buffer = self
            .max_fee_per_gas
            .saturating_sub(self.max_priority_fee_per_gas)
            .min(TEMPO_T7_BASE_FEE_CAP.into())
            .max(self.base_fee_per_gas);
        Self {
            max_fee_per_gas: base_fee_buffer.saturating_add(max_priority_fee_per_gas),
            max_priority_fee_per_gas,
            base_fee_per_gas: self.base_fee_per_gas,
        }
    }

    /// Replaces the tip in both `maxPriorityFeePerGas` and `maxFeePerGas`.
    const fn set_tip(&mut self, tip: u128) {
        self.max_fee_per_gas =
            self.max_fee_per_gas.saturating_sub(self.max_priority_fee_per_gas).saturating_add(tip);
        self.max_priority_fee_per_gas = tip;
    }
}

/// Estimates EIP-1559 fees for `provider` using the given `preset`.
///
/// `preset` controls the reward percentile sampled for the priority fee and the
/// base-fee multiplier used to build `maxFeePerGas`.
pub async fn estimate_eip1559_fees<P, N>(
    provider: &P,
    preset: Eip1559FeeEstimatePreset,
) -> Result<ResolvedEip1559Fees>
where
    P: Provider<N>,
    N: Network,
{
    let fee_history = provider
        .get_fee_history(
            FEE_HISTORY_BLOCKS,
            BlockNumberOrTag::Latest,
            &[preset.reward_percentile()],
        )
        .await
        .wrap_err("Failed to fetch fee history for EIP-1559 estimation")?;

    // Use the base fee of the latest mined block. If the fee history omits or
    // zeroes it, read it from the latest block header; if that is also absent the
    // chain does not support EIP-1559, so error instead of guessing.
    let base_fee_per_gas = match fee_history.latest_block_base_fee() {
        Some(base_fee) if base_fee != 0 => base_fee,
        _ => provider
            .get_block_by_number(BlockNumberOrTag::Latest)
            .await
            .wrap_err("Failed to fetch latest block for EIP-1559 base fee")?
            .ok_or_else(|| BlockNotFound("Latest block not found".into()))?
            .header()
            .as_ref()
            .base_fee_per_gas()
            .ok_or_else(|| {
                eyre::eyre!(
                    "Chain does not appear to support EIP-1559; try adding --legacy to your command."
                )
            })?
            .into(),
    };

    let max_priority_fee_per_gas = estimate_priority_fee(
        fee_history.reward.as_deref().unwrap_or_default(),
        &fee_history.gas_used_ratio,
    );

    let (num, den) = preset.base_fee_multiplier();
    let max_fee_per_gas = base_fee_per_gas
        .checked_mul(num)
        .map_or(u128::MAX, |scaled| scaled / den)
        .saturating_add(max_priority_fee_per_gas);

    Ok(ResolvedEip1559Fees { max_fee_per_gas, max_priority_fee_per_gas, base_fee_per_gas })
}

/// Applies, in order, the optional `browser_suggested_tip`, `priority_gas_price` and
/// `with_gas_price` overrides to estimated EIP-1559 fees.
///
/// A tip, suggested or overridden, replaces the estimated tip in `maxFeePerGas` too, so the
/// base-fee buffer stays the same. `with_gas_price` sets `maxFeePerGas` itself. Errors if the
/// result has `maxPriorityFeePerGas` above `maxFeePerGas`.
pub fn resolve_broadcast_eip1559_fees(
    mut fees: ResolvedEip1559Fees,
    with_gas_price: Option<u128>,
    priority_gas_price: Option<u128>,
    browser_suggested_tip: Option<u128>,
) -> Result<ResolvedEip1559Fees> {
    if let Some(suggested_tip) = browser_suggested_tip
        && suggested_tip > fees.max_priority_fee_per_gas
    {
        fees.set_tip(suggested_tip);
    }

    if let Some(max_priority_fee_per_gas) = priority_gas_price {
        fees.set_tip(max_priority_fee_per_gas);
    }

    if let Some(max_fee_per_gas) = with_gas_price {
        fees.max_fee_per_gas = max_fee_per_gas;
    }

    if fees.max_priority_fee_per_gas > fees.max_fee_per_gas {
        eyre::bail!(
            "maxPriorityFeePerGas ({}) cannot be higher than maxFeePerGas ({})",
            fees.max_priority_fee_per_gas,
            fees.max_fee_per_gas,
        );
    }

    Ok(fees)
}

/// Estimates the priority fee as the median of the non-zero per-block rewards,
/// never returning less than [`MIN_PRIORITY_FEE`].
///
/// Rewards from blocks below [`MIN_GAS_USED_RATIO`] are dropped first so one-off
/// tips in idle blocks do not dominate the median. If that empties the sample
/// but at least half the blocks still carry a tip, the unfiltered median is used
/// instead, so chronically light chains do not collapse to [`MIN_PRIORITY_FEE`].
/// The filter is skipped when `gas_used_ratio` does not line up with `rewards`
/// (e.g. `gasUsedRatio: null`, which alloy deserializes as an empty vec).
fn estimate_priority_fee(rewards: &[Vec<u128>], gas_used_ratio: &[f64]) -> u128 {
    let apply_filter = gas_used_ratio.len() == rewards.len();
    let non_zero_rewards = |filtered: bool| {
        rewards
            .iter()
            .enumerate()
            .filter(|(i, _)| {
                !filtered
                    || (gas_used_ratio[*i].is_finite() && gas_used_ratio[*i] >= MIN_GAS_USED_RATIO)
            })
            .filter_map(|(_, reward)| reward.first().copied())
            .filter(|reward| *reward > 0)
            .collect::<Vec<_>>()
    };

    let mut rewards = non_zero_rewards(apply_filter);
    // If every sampled block is near-empty but tipping is the norm across the
    // sample (at least half the blocks carry a tip), fall back to the unfiltered
    // non-zero median; a one-off tip on an idle chain (#13885) stays excluded.
    if apply_filter && rewards.is_empty() {
        let unfiltered = non_zero_rewards(false);
        if unfiltered.len() * 2 >= gas_used_ratio.len() {
            rewards = unfiltered;
        }
    }
    if rewards.is_empty() {
        return MIN_PRIORITY_FEE;
    }

    rewards.sort_unstable();

    let n = rewards.len();
    // `midpoint` avoids overflow when averaging the two middle values.
    let median =
        if n % 2 == 0 { rewards[n / 2 - 1].midpoint(rewards[n / 2]) } else { rewards[n / 2] };

    std::cmp::max(median, MIN_PRIORITY_FEE)
}

/// Fills gas price or EIP-1559 fee fields from the provider and validates the final pair.
///
/// With `suggest_legacy`, a failed EIP-1559 fee estimate suggests retrying with `--legacy`.
pub async fn fill_transaction_gas_fees<N: Network, P: Provider<N>>(
    provider: &P,
    tx: &mut N::TransactionRequest,
    legacy: bool,
    browser: bool,
    eip1559_fee_estimate: Eip1559FeeEstimatePreset,
    suggest_legacy: bool,
) -> Result<()>
where
    N::TransactionRequest: FoundryTransactionBuilder<N>,
{
    if legacy {
        if tx.gas_price().is_none() {
            tx.set_gas_price(provider.get_gas_price().await?);
        }
        return Ok(());
    }

    if tx.max_fee_per_gas().is_none() || tx.max_priority_fee_per_gas().is_none() {
        let estimate = estimate_eip1559_fees(provider, eip1559_fee_estimate).await;
        let mut estimate = if suggest_legacy {
            estimate.wrap_err(
                "Failed to estimate EIP1559 fees. This chain might not support EIP1559, try adding --legacy to your command.",
            )?
        } else {
            estimate?
        };
        // Only a Tempo network's request type pays fees in a fee token.
        let tempo = tx.supports_fee_token();
        if tempo {
            estimate = estimate.for_tempo(eip1559_fee_estimate);
        }

        // Only honor the browser-suggested tip when the user has not pinned a
        // priority fee and the preset sends a tip; `resolve_broadcast_eip1559_fees` ignores a
        // lower tip.
        let browser_suggested_tip = if browser
            && tx.max_priority_fee_per_gas().is_none()
            && (!tempo || eip1559_fee_estimate == Eip1559FeeEstimatePreset::Aggressive)
        {
            provider.get_max_priority_fee_per_gas().await.ok()
        } else {
            None
        };

        // The user's `--gas-price`/`--priority-gas-price` are already set on `tx`; passing them
        // builds `maxFeePerGas` from the tip that is sent.
        let estimate = resolve_broadcast_eip1559_fees(
            estimate,
            tx.max_fee_per_gas(),
            tx.max_priority_fee_per_gas(),
            browser_suggested_tip,
        )?;
        tx.set_max_fee_per_gas(estimate.max_fee_per_gas);
        tx.set_max_priority_fee_per_gas(estimate.max_priority_fee_per_gas);
    }

    if let (Some(max_fee), Some(priority)) = (tx.max_fee_per_gas(), tx.max_priority_fee_per_gas()) {
        eyre::ensure!(
            priority <= max_fee,
            "max priority fee per gas ({priority}) cannot exceed max fee per gas ({max_fee})"
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_provider::{ProviderBuilder, mock::Asserter};
    use alloy_rpc_types::FeeHistory;

    /// A gas used ratio above [`MIN_GAS_USED_RATIO`].
    const BUSY: f64 = 0.5;

    #[test]
    fn priority_fee_median_of_busy_blocks() {
        // Empty rewards -> minimum priority fee.
        assert_eq!(estimate_priority_fee(&[], &[]), MIN_PRIORITY_FEE);
        assert_eq!(estimate_priority_fee(&[vec![0], vec![0]], &[BUSY, BUSY]), MIN_PRIORITY_FEE);

        // Median of non-zero rewards from busy blocks.
        assert_eq!(estimate_priority_fee(&[vec![1], vec![3], vec![5]], &[BUSY, BUSY, BUSY]), 3);
        assert_eq!(estimate_priority_fee(&[vec![2], vec![4]], &[BUSY, BUSY]), 3);
    }

    #[test]
    fn priority_fee_ignores_near_empty_blocks() {
        // Rewards from blocks below MIN_GAS_USED_RATIO are dropped.
        let rewards = vec![vec![0u128], vec![41_000_000_000_000u128], vec![0u128]];
        let ratios = vec![0.0, 0.001, 0.0];
        assert_eq!(estimate_priority_fee(&rewards, &ratios), MIN_PRIORITY_FEE);

        // Only busy blocks are sampled -> median of [2, 3] = 2.
        let rewards = vec![vec![500u128], vec![2u128], vec![800u128], vec![3u128], vec![999u128]];
        let ratios = vec![0.01, BUSY, 0.03, 0.7, 0.02];
        assert_eq!(estimate_priority_fee(&rewards, &ratios), 2);

        // The threshold is inclusive.
        assert_eq!(estimate_priority_fee(&[vec![10], vec![20]], &[0.1, 0.09]), 10);

        // NaN/infinite ratios fail the filter; the fallback restores the median.
        assert_eq!(estimate_priority_fee(&[vec![5], vec![6]], &[f64::NAN, f64::INFINITY]), 5);
    }

    #[test]
    fn priority_fee_falls_back_when_tipping_is_the_norm() {
        // Light chain, every block tipped: fallback keeps the median.
        let rewards = vec![vec![1_000u128]; 10];
        let ratios = vec![0.05; 10];
        assert_eq!(estimate_priority_fee(&rewards, &ratios), 1_000);

        // Exactly half the blocks tip -> `>=` is inclusive, fallback fires.
        let rewards = vec![vec![0u128], vec![10u128], vec![0u128], vec![20u128]];
        let ratios = vec![0.01; 4];
        assert_eq!(estimate_priority_fee(&rewards, &ratios), 15);

        // One-off tip on an idle chain (#13885): under half tip, no fallback.
        let mut rewards = vec![vec![0u128]; 10];
        rewards[3] = vec![41_000_000_000_000u128];
        let ratios = vec![0.01; 10];
        assert_eq!(estimate_priority_fee(&rewards, &ratios), MIN_PRIORITY_FEE);
    }

    #[test]
    fn priority_fee_skips_filter_on_length_mismatch() {
        // A mismatched `gas_used_ratio` (e.g. `gasUsedRatio: null`) disables the
        // filter, so the unfiltered non-zero median is used.
        assert_eq!(estimate_priority_fee(&[vec![7], vec![9], vec![11]], &[BUSY]), 9);
        assert_eq!(estimate_priority_fee(&[vec![7]], &[BUSY, BUSY, BUSY]), 7);
        assert_eq!(estimate_priority_fee(&[vec![2], vec![4]], &[]), 3);
    }

    /// Drives the public async estimator so `gas_used_ratio` wiring is covered.
    #[tokio::test]
    async fn estimate_filters_near_empty_block_outliers() {
        let base = 20_000_000_000u128; // 20 gwei
        let big = 41_000_000_000_000u128; // outlier tip in near-empty blocks
        let fee_history = FeeHistory {
            base_fee_per_gas: vec![base; 11],
            gas_used_ratio: vec![0.001; 10],
            base_fee_per_blob_gas: vec![1; 11],
            blob_gas_used_ratio: vec![0.0; 10],
            oldest_block: 1,
            reward: Some(vec![
                vec![0u128],
                vec![big],
                vec![0u128],
                vec![big],
                vec![0u128],
                vec![big],
                vec![0u128],
                vec![0u128],
                vec![0u128],
                vec![0u128],
            ]),
        };

        let asserter = Asserter::new();
        asserter.push_success(&fee_history);
        let provider = ProviderBuilder::new_with_network::<alloy_network::Ethereum>()
            .connect_mocked_client(asserter);

        let fees =
            estimate_eip1559_fees(&provider, Eip1559FeeEstimatePreset::Market).await.unwrap();

        // Near-empty outliers are dropped -> min priority, max_fee = 2 * base + min.
        assert_eq!(fees.base_fee_per_gas, base);
        assert_eq!(fees.max_priority_fee_per_gas, MIN_PRIORITY_FEE);
        assert_eq!(fees.max_fee_per_gas, 40_000_000_001);
    }

    fn fees(max: u128, priority: u128) -> ResolvedEip1559Fees {
        ResolvedEip1559Fees {
            max_fee_per_gas: max,
            max_priority_fee_per_gas: priority,
            base_fee_per_gas: 100,
        }
    }

    #[test]
    fn resolve_overrides_rebuild_max_fee_from_tip() {
        // No overrides: passthrough.
        let r = resolve_broadcast_eip1559_fees(fees(300, 50), None, None, None).unwrap();
        assert_eq!((r.max_fee_per_gas, r.max_priority_fee_per_gas), (300, 50));

        // `--with-gas-price` sets max; `--priority-gas-price` replaces the tip in both.
        let r = resolve_broadcast_eip1559_fees(fees(300, 50), Some(500), None, None).unwrap();
        assert_eq!((r.max_fee_per_gas, r.max_priority_fee_per_gas), (500, 50));
        let r = resolve_broadcast_eip1559_fees(fees(300, 50), None, Some(80), None).unwrap();
        assert_eq!((r.max_fee_per_gas, r.max_priority_fee_per_gas), (330, 80));
        let r = resolve_broadcast_eip1559_fees(fees(300, 50), None, Some(0), None).unwrap();
        assert_eq!((r.max_fee_per_gas, r.max_priority_fee_per_gas), (250, 0));
        let r = resolve_broadcast_eip1559_fees(fees(300, 50), Some(500), Some(80), None).unwrap();
        assert_eq!((r.max_fee_per_gas, r.max_priority_fee_per_gas), (500, 80));

        // Invalid when the pinned max is below the tip.
        let err =
            resolve_broadcast_eip1559_fees(fees(300, 50), Some(300), Some(400), None).unwrap_err();
        assert!(err.to_string().contains("cannot be higher than maxFeePerGas"));
    }

    #[test]
    fn tempo_fees_drop_tip_and_cap_base_fee_buffer() {
        let cap = u128::from(TEMPO_T7_BASE_FEE_CAP);
        let estimate = |base: u128, tip: u128| ResolvedEip1559Fees {
            max_fee_per_gas: base * 2 + tip,
            max_priority_fee_per_gas: tip,
            base_fee_per_gas: base,
        };
        let pair =
            |fees: ResolvedEip1559Fees| (fees.max_fee_per_gas, fees.max_priority_fee_per_gas);

        // Moderato's 0.6 gwei base fee with a 2 gwei tip estimated from fee history.
        let moderato = estimate(600_000_000, 2_000_000_000);
        assert_eq!(pair(moderato.for_tempo(Eip1559FeeEstimatePreset::Market)), (1_200_000_000, 0));
        assert_eq!(pair(moderato.for_tempo(Eip1559FeeEstimatePreset::Low)), (1_200_000_000, 0));
        assert_eq!(
            pair(moderato.for_tempo(Eip1559FeeEstimatePreset::Aggressive)),
            (3_200_000_000, 2_000_000_000)
        );

        // The buffer stops at the TIP-1067 cap.
        assert_eq!(pair(estimate(cap, 1).for_tempo(Eip1559FeeEstimatePreset::Market)), (cap, 0));
        assert_eq!(
            pair(estimate(cap / 4 * 3, 7).for_tempo(Eip1559FeeEstimatePreset::Aggressive)),
            (cap + 7, 7)
        );
        // The fixed base fee before T7 is above the cap.
        let fixed = 20_000_000_000;
        assert_eq!(
            pair(estimate(fixed, 1).for_tempo(Eip1559FeeEstimatePreset::Market)),
            (fixed, 0)
        );
    }

    #[test]
    fn resolve_browser_tip_raises_both_caps_by_delta() {
        // Higher tip raises priority to the tip and max by the same delta.
        let r = resolve_broadcast_eip1559_fees(fees(300, 50), None, None, Some(120)).unwrap();
        assert_eq!((r.max_fee_per_gas, r.max_priority_fee_per_gas), (370, 120)); // 300 + (120 - 50)

        // Lower tip is ignored; max saturates instead of overflowing.
        let r = resolve_broadcast_eip1559_fees(fees(300, 50), None, None, Some(10)).unwrap();
        assert_eq!((r.max_fee_per_gas, r.max_priority_fee_per_gas), (300, 50));
        let r = resolve_broadcast_eip1559_fees(fees(u128::MAX, 50), None, None, Some(120)).unwrap();
        assert_eq!((r.max_fee_per_gas, r.max_priority_fee_per_gas), (u128::MAX, 120));
    }

    #[test]
    fn market_preset_max_fee_formula() {
        // Market preset: max_fee = base_fee * 2 + priority_fee.
        let preset = Eip1559FeeEstimatePreset::Market;
        let (num, den) = preset.base_fee_multiplier();
        let base_fee = 2_000_000_000u128; // 2 gwei
        let priority = estimate_priority_fee(&[vec![100], vec![300]], &[BUSY, BUSY]);
        let max_fee = base_fee.saturating_mul(num) / den + priority;
        assert_eq!(max_fee, base_fee * 2 + priority);
    }
}
