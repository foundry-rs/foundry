use std::str::FromStr;

use crate::cmd::rpc_provider;
use alloy_eips::BlockId;
use alloy_ens::NameOrAddress;
use alloy_network::BlockResponse;
use alloy_primitives::{I256, aliases::U80};
use alloy_provider::Provider;
use alloy_sol_types::sol;
use clap::Parser;
use eyre::{Result, WrapErr};
use foundry_cli::{
    json::{JsonMessage, print_json_success_with_warnings},
    opts::RpcOpts,
    utils::parse_uint,
};
use foundry_common::{provider::BlockNotFound, shell};
use serde::Serialize;

sol! {
    #[sol(rpc)]
    interface AggregatorV3Interface {
        function decimals() external view returns (uint8);
        function description() external view returns (string);
        function getRoundData(uint80 roundId) external view returns (
            uint80 roundId,
            int256 answer,
            uint256 startedAt,
            uint256 updatedAt,
            uint80 answeredInRound
        );
        function latestRoundData() external view returns (
            uint80 roundId,
            int256 answer,
            uint256 startedAt,
            uint256 updatedAt,
            uint80 answeredInRound
        );
    }
}

/// Arguments for `cast price-feed`.
#[derive(Debug, Clone, Parser)]
pub struct PriceFeedArgs {
    /// The feed (proxy or aggregator) address.
    #[arg(value_parser = NameOrAddress::from_str)]
    feed: NameOrAddress,

    /// Read this round with getRoundData instead of the latest round.
    ///
    /// A proxy numbers rounds as (phaseId << 64) | aggregatorRoundId, as in the round IDs this
    /// command prints.
    #[arg(long, value_parser = parse_uint::<U80>)]
    round: Option<U80>,

    /// Fail when the answer is older than this many seconds at the queried block, such as the
    /// feed's heartbeat.
    #[arg(long, value_name = "SECONDS")]
    max_age: Option<u64>,

    /// The block height to query at.
    #[arg(long, short = 'B')]
    block: Option<BlockId>,

    #[command(flatten)]
    rpc: RpcOpts,
}

#[derive(Serialize)]
struct PriceFeedRound {
    feed: String,
    description: Option<String>,
    decimals: u8,
    round_id: String,
    answer: String,
    price: String,
    started_at: String,
    updated_at: String,
    answered_in_round: String,
    /// Seconds between updatedAt and the queried block's timestamp.
    age: i128,
    block: u64,
    block_timestamp: u64,
}

impl PriceFeedArgs {
    pub async fn run(self) -> Result<()> {
        let Self { feed, round, max_age, block, rpc } = self;
        let provider = rpc_provider(&rpc)?;
        let feed = feed.resolve(&provider).await?;

        // Pin every call to the block whose timestamp the age is measured against.
        let requested = block.unwrap_or_default();
        let header = provider
            .get_block(requested)
            .await?
            .ok_or_else(|| BlockNotFound(format!("block {requested} not found")))?
            .header()
            .clone();
        let block = if requested.is_pending() || requested.is_hash() {
            requested
        } else {
            BlockId::hash(header.hash)
        };

        let aggregator = AggregatorV3Interface::new(feed, &provider);
        let decimals = aggregator.decimals().block(block);
        let description = aggregator.description().block(block);
        let (decimals, description) = tokio::join!(decimals.call(), description.call());
        let decimals = decimals.wrap_err_with(|| format!("decimals() failed on {feed}"))?;
        let (round_id, answer, started_at, updated_at, answered_in_round) = match round {
            Some(round) => {
                let r = aggregator
                    .getRoundData(round)
                    .block(block)
                    .call()
                    .await
                    .wrap_err_with(|| format!("getRoundData({round}) failed on {feed}"))?;
                (r.roundId, r.answer, r.startedAt, r.updatedAt, r.answeredInRound)
            }
            None => {
                let r = aggregator
                    .latestRoundData()
                    .block(block)
                    .call()
                    .await
                    .wrap_err_with(|| format!("latestRoundData() failed on {feed}"))?;
                (r.roundId, r.answer, r.startedAt, r.updatedAt, r.answeredInRound)
            }
        };

        if updated_at.is_zero() {
            eyre::bail!("round {round_id} of {feed} is not complete: updatedAt is 0");
        }
        let age = i128::from(header.timestamp) - i128::try_from(updated_at).unwrap_or(i128::MAX);
        if let Some(max_age) = max_age
            && age > i128::from(max_age)
        {
            eyre::bail!("answer of {feed} is {age} seconds old, more than --max-age {max_age}");
        }

        let mut warnings = Vec::new();
        let description = description
            .inspect_err(|_| {
                warnings.push(JsonMessage::warning(
                    "price_feed.no_description",
                    format!("description() failed on {feed}"),
                ))
            })
            .ok();
        if answer <= I256::ZERO {
            warnings.push(JsonMessage::warning(
                "price_feed.non_positive_answer",
                format!("answer {answer} is not positive"),
            ));
        }
        if answered_in_round < round_id {
            warnings.push(JsonMessage::warning(
                "price_feed.carried_over_answer",
                format!(
                    "answer was carried over from round {answered_in_round} into round {round_id}"
                ),
            ));
        }
        if age < 0 {
            warnings.push(JsonMessage::warning(
                "price_feed.future_update",
                format!("updatedAt {updated_at} is after the block timestamp {}", header.timestamp),
            ));
        }

        let info = PriceFeedRound {
            feed: feed.to_string(),
            description,
            decimals,
            round_id: round_id.to_string(),
            answer: answer.to_string(),
            price: format_answer(answer, decimals),
            started_at: started_at.to_string(),
            updated_at: updated_at.to_string(),
            answered_in_round: answered_in_round.to_string(),
            age,
            block: header.number,
            block_timestamp: header.timestamp,
        };

        if shell::is_json() {
            return print_json_success_with_warnings(info, warnings);
        }
        for warning in &warnings {
            sh_warn!("{}", warning.message)?;
        }
        let PriceFeedRound { price, round_id, updated_at, age, description, .. } = info;
        let description = description.unwrap_or_default();
        sh_println!("{price}\t{round_id}\t{updated_at}\t{age}\t{description}")
    }
}

/// Formats a feed answer as a decimal number with exactly `decimals` fractional digits.
fn format_answer(answer: I256, decimals: u8) -> String {
    let decimals = usize::from(decimals);
    let digits = format!("{:0>width$}", answer.unsigned_abs(), width = decimals + 1);
    let (int, frac) = digits.split_at(digits.len() - decimals);
    let sign = if answer.is_negative() { "-" } else { "" };
    if frac.is_empty() { format!("{sign}{int}") } else { format!("{sign}{int}.{frac}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_answers_with_feed_decimals() {
        let answer = |s: &str| I256::from_dec_str(s).unwrap();
        assert_eq!(format_answer(answer("200012345678"), 8), "2000.12345678");
        assert_eq!(format_answer(answer("-5"), 8), "-0.00000005");
        assert_eq!(format_answer(answer("0"), 2), "0.00");
        assert_eq!(format_answer(answer("1234"), 0), "1234");
        assert_eq!(format_answer(I256::MIN, 0), I256::MIN.to_string());
        assert_eq!(format_answer(answer("1"), 80), format!("0.{}1", "0".repeat(79)));
    }
}
