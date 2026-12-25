//! Parent-chain selection and correlated withdrawal settlement.

use super::abi::IZonePortal;
use alloy_consensus::BlockHeader;
use alloy_network::BlockResponse;
use alloy_primitives::{Address, B256, keccak256};
use alloy_provider::{Provider, RootProvider};
use alloy_rpc_types::{BlockNumberOrTag, Filter};
use alloy_sol_types::SolEvent;
use clap::Parser;
use eyre::{Result, ensure, eyre};
use foundry_common::sh_status;
use std::time::Duration;
use tempo_alloy::TempoNetwork;
use tempo_contracts::zones::{IZoneOutbox, ZONE_OUTBOX_ADDRESS};

/// L1 connection options, deliberately separate from the authenticated zone RPC.
#[derive(Debug, Parser)]
pub(super) struct L1Args {
    /// Override the public mainnet or Moderato RPC inferred from the zone chain ID.
    ///
    /// Withdrawals also read a configurable account sender's configuration from it.
    #[arg(long, env = "L1_RPC_URL")]
    l1_rpc_url: Option<String>,
    /// Zone portal on Tempo L1. Required for --wait-l1 and Earn callback builders.
    #[arg(long, env = "L1_PORTAL_ADDRESS")]
    portal: Option<Address>,
}

impl L1Args {
    pub(super) fn portal(&self) -> Result<Address> {
        self.portal.ok_or_else(|| eyre!("--portal is required for L1 operations"))
    }

    pub(super) async fn provider(
        &self,
        zone_chain_id: u64,
        zone_id: u32,
    ) -> Result<RootProvider<TempoNetwork>> {
        let portal = self.portal()?;
        let url = self.parent_rpc_url(zone_chain_id, zone_id).await?;
        let provider = RootProvider::<TempoNetwork>::new_http(url.parse()?);
        ensure!(
            IZonePortal::new(portal, &provider).zoneId().call().await? == zone_id,
            "--portal does not belong to --zone-id"
        );
        Ok(provider)
    }

    /// Returns the RPC URL of the zone's parent chain, after checking that it serves that chain.
    pub(super) async fn parent_rpc_url(&self, zone_chain_id: u64, zone_id: u32) -> Result<String> {
        let parent = parent_chain(zone_chain_id, zone_id)?;
        let url = match &self.l1_rpc_url {
            Some(url) => url.clone(),
            None => public_rpc(parent)?.to_string(),
        };
        let provider = RootProvider::<TempoNetwork>::new_http(url.parse()?);
        ensure!(
            provider.get_chain_id().await? == parent,
            "L1 RPC chain ID does not match the zone's parent chain"
        );
        Ok(url)
    }
}

// Chain ID allocation mirrored from zones/crates/primitives/src/constants.rs at a1c15e9f.
fn parent_chain(chain: u64, zone: u32) -> Result<u64> {
    ensure!(zone != 0, "--zone-id must be nonzero");
    let (parent, decoded_zone) = match chain {
        421_700_000..1_424_310_000 => (4217, chain - 421_700_000),
        1_424_310_000..2_147_483_648 => (42431, chain - 1_424_310_000),
        _ if chain >= 1 << 32 => (chain >> 32, chain & 0xffff_ffff),
        _ => return Err(eyre!("invalid zone chain ID: {chain}")),
    };
    ensure!(decoded_zone == u64::from(zone), "--zone-id does not match --zone-chain-id");
    ensure!(parent <= (1 << 20) - 2, "invalid parent chain ID");
    ensure!(chain < 1 << 32 || !matches!(parent, 4217 | 42431), "noncanonical zone chain ID");
    Ok(parent)
}

/// Returns the chain ID of zone `zone` on the Tempo chain `parent`, the inverse of
/// [`parent_chain`].
pub(super) fn zone_chain_id(parent: u64, zone: u32) -> Result<u64> {
    let chain = match parent {
        4217 => 421_700_000 + u64::from(zone),
        42431 => 1_424_310_000 + u64::from(zone),
        _ => (parent << 32) | u64::from(zone),
    };
    ensure!(
        parent_chain(chain, zone).ok() == Some(parent),
        "zone {zone} on chain {parent} has no valid zone chain ID"
    );
    Ok(chain)
}

fn public_rpc(parent: u64) -> Result<&'static str> {
    match parent {
        4217 => Ok("https://rpc.tempo.xyz"),
        42431 => Ok("https://rpc.moderato.tempo.xyz"),
        _ => Err(eyre!("no public RPC for parent chain {parent}; supply --l1-rpc-url")),
    }
}

fn sender_tag(sender: Address, tx_hash: B256, nonce: u64) -> B256 {
    let mut bytes = [0u8; 60];
    bytes[..20].copy_from_slice(sender.as_slice());
    bytes[20..52].copy_from_slice(tx_hash.as_slice());
    bytes[52..].copy_from_slice(&nonce.to_be_bytes());
    keccak256(bytes)
}

pub(super) async fn wait_for_withdrawal(
    zone: &impl Provider<TempoNetwork>,
    l1: &impl Provider<TempoNetwork>,
    portal: Address,
    mut from_block: u64,
    zone_block: u64,
    zone_hash: B256,
) -> Result<B256> {
    let logs = zone
        .get_logs(
            &Filter::new()
                .address(ZONE_OUTBOX_ADDRESS)
                .event_signature(IZoneOutbox::WithdrawalRequested::SIGNATURE_HASH)
                .from_block(zone_block)
                .to_block(zone_block),
        )
        .await?;
    let requested = logs
        .iter()
        .filter(|log| log.transaction_hash == Some(zone_hash))
        .find_map(|log| IZoneOutbox::WithdrawalRequested::decode_log(&log.inner).ok())
        .ok_or_else(|| eyre!("withdrawal request event missing from {zone_hash}"))?;
    let tag = sender_tag(requested.sender, zone_hash, requested.fallbackNonce);
    // TIP-1150 pays a queued plain withdrawal in installments, each emitting its own
    // `WithdrawalProcessed`, and can return the unpaid rest to the zone in one failed event.
    // The totals span polls, so scan only finalized blocks: a reorg could otherwise move an
    // installment already counted into a later block and count it twice.
    let (mut delivered, mut returned) = (0u128, 0u128);
    loop {
        let head = l1
            .get_block_by_number(BlockNumberOrTag::Finalized)
            .await?
            .ok_or_else(|| eyre!("L1 RPC returned no finalized block"))?
            .header()
            .number();
        if head >= from_block {
            // Bound each query for public RPC providers and advance through historical ranges.
            let end = head.min(from_block.saturating_add(999));
            let logs = l1
                .get_logs(
                    &Filter::new()
                        .address(portal)
                        .event_signature(IZonePortal::WithdrawalProcessed::SIGNATURE_HASH)
                        .topic1(requested.to)
                        .topic2(tag)
                        .from_block(from_block)
                        .to_block(end),
                )
                .await?;
            for log in logs {
                let event = IZonePortal::WithdrawalProcessed::decode_log(&log.inner)?;
                if !log.removed
                    && event.senderTag == tag
                    && event.to == requested.to
                    && event.token == requested.token
                {
                    let hash = log
                        .transaction_hash
                        .ok_or_else(|| eyre!("L1 event missing transaction hash"))?;
                    if event.callbackSuccess {
                        delivered = delivered.saturating_add(event.amount);
                    } else {
                        returned = returned.saturating_add(event.amount);
                    }
                    if delivered.saturating_add(returned) < requested.amount {
                        let _ = sh_status!(
                            "Received {delivered} of {} on L1 in {hash}; waiting for queued installments.",
                            requested.amount
                        );
                        continue;
                    }
                    ensure!(
                        returned == 0,
                        "L1 delivery failed in {hash} after {delivered} of {} was delivered; \
                         a refund of {returned} was queued for the zone fallback recipient",
                        requested.amount
                    );
                    return Ok(hash);
                }
            }
            from_block = end + 1;
            if end < head {
                continue;
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::Bytes;
    use alloy_provider::{ProviderBuilder, mock::Asserter};
    use alloy_rpc_types::Log;
    use tempo_alloy::rpc::TempoHeaderResponse;
    use tempo_primitives::TempoHeader;

    #[test]
    fn parent_chain_and_public_defaults() {
        assert_eq!(
            public_rpc(parent_chain(421_700_007, 7).unwrap()).unwrap(),
            "https://rpc.tempo.xyz"
        );
        assert_eq!(
            public_rpc(parent_chain(1_424_310_003, 3).unwrap()).unwrap(),
            "https://rpc.moderato.tempo.xyz"
        );
        assert_eq!(parent_chain((31337 << 32) | 2, 2).unwrap(), 31337);
        assert!(public_rpc(31337).is_err());
        for (chain, zone) in
            [(421_700_007, 8), (1_424_310_000, 0), (1 << 31, 1), ((4217 << 32) | 1, 1)]
        {
            assert!(parent_chain(chain, zone).is_err());
        }
        assert_eq!(zone_chain_id(4217, 7).unwrap(), 421_700_007);
        assert_eq!(zone_chain_id(42431, 3).unwrap(), 1_424_310_003);
        assert_eq!(zone_chain_id(31337, 2).unwrap(), (31337 << 32) | 2);
        for (parent, zone) in [(4217, 0), (4217, 1_002_610_000), (1 << 20, 1), (1 << 32, 1)] {
            assert!(zone_chain_id(parent, zone).is_err());
        }
    }

    #[test]
    fn sender_tag_binds_transaction_and_nonce() {
        let sender = Address::repeat_byte(0x11);
        let hash = B256::repeat_byte(0x22);
        let expected =
            keccak256([sender.as_slice(), hash.as_slice(), &3u64.to_be_bytes()].concat());
        assert_eq!(sender_tag(sender, hash, 3), expected);
        assert_ne!(sender_tag(sender, hash, 3), sender_tag(sender, hash, 4));
        assert_ne!(sender_tag(sender, hash, 3), sender_tag(sender, B256::ZERO, 3));
    }
    #[tokio::test]
    async fn wait_checks_delivery_result_and_ignores_other_transactions() {
        let last_hash = B256::repeat_byte(0x11);
        let failed = |delivered, returned| {
            format!(
                "L1 delivery failed in {last_hash} after {delivered} of 7 was delivered; a refund \
                 of {returned} was queued for the zone fallback recipient"
            )
        };
        // TIP-1150 pays a queued withdrawal in installments and may return the unpaid rest.
        // The wait starts at L1 block 10 and reads payouts only up to the finalized block.
        let cases = [
            (10, vec![(7, true)], Some(Ok(()))),
            (10, vec![(7, false)], Some(Err(failed(0, 7)))),
            (10, vec![(3, true), (4, true)], Some(Ok(()))),
            (10, vec![(3, true), (4, false)], Some(Err(failed(3, 4)))),
            (10, vec![(3, true)], None),
            (10, vec![], None),
            (9, vec![(7, true)], None),
        ];
        for (finalized, payouts, expected) in cases {
            let zone_hash = B256::repeat_byte(1);
            let portal = Address::repeat_byte(3);
            let request = IZoneOutbox::WithdrawalRequested {
                withdrawalIndex: 0,
                sender: Address::repeat_byte(4),
                token: Address::repeat_byte(5),
                to: Address::repeat_byte(6),
                amount: 7,
                fee: 0,
                memo: B256::ZERO,
                gasLimit: 0,
                fallbackNonce: 8,
                data: Bytes::new(),
                revealTo: Bytes::new(),
            };
            let request_log = Log {
                inner: alloy_primitives::Log {
                    address: ZONE_OUTBOX_ADDRESS,
                    data: request.encode_log_data(),
                },
                transaction_hash: Some(zone_hash),
                ..Default::default()
            };
            let mut unrelated = request_log.clone();
            unrelated.transaction_hash = Some(B256::ZERO);
            let zone_responses = Asserter::new();
            zone_responses.push_success(&vec![unrelated, request_log]);
            let zone = ProviderBuilder::new()
                .network::<TempoNetwork>()
                .connect_mocked_client(zone_responses);
            let processed = |amount, success, hash| Log {
                inner: alloy_primitives::Log {
                    address: portal,
                    data: IZonePortal::WithdrawalProcessed {
                        to: request.to,
                        senderTag: sender_tag(request.sender, zone_hash, 8),
                        token: request.token,
                        amount,
                        callbackSuccess: success,
                    }
                    .encode_log_data(),
                },
                transaction_hash: Some(hash),
                ..Default::default()
            };
            let l1_responses = Asserter::new();
            let block = alloy_rpc_types::Block::<(), _>::empty(TempoHeaderResponse {
                inner: alloy_rpc_types::Header {
                    hash: B256::ZERO,
                    inner: TempoHeader {
                        inner: alloy_consensus::Header { number: finalized, ..Default::default() },
                        ..Default::default()
                    },
                    total_difficulty: None,
                    size: None,
                },
                timestamp_millis: 0,
            });
            l1_responses.push_success(&block);
            let mut removed = processed(7, true, B256::repeat_byte(2));
            removed.removed = true;
            let mut unrelated = processed(7, true, B256::repeat_byte(2));
            unrelated.inner.data.topics_mut()[2] = B256::ZERO;
            let mut logs = vec![removed, unrelated];
            // Each installment lands in its own L1 transaction; the last one settles the wait.
            for (i, &(amount, success)) in payouts.iter().enumerate() {
                let hash = B256::repeat_byte(0x10 + (payouts.len() - i) as u8);
                logs.push(processed(amount, success, hash));
            }
            l1_responses.push_success(&logs);
            let l1 = ProviderBuilder::new()
                .network::<TempoNetwork>()
                .connect_mocked_client(l1_responses);
            let result = tokio::time::timeout(
                Duration::from_millis(100),
                wait_for_withdrawal(&zone, &l1, portal, 10, 20, zone_hash),
            )
            .await;
            match expected {
                Some(Ok(())) => assert_eq!(result.unwrap().unwrap(), last_hash),
                Some(Err(message)) => {
                    assert_eq!(result.unwrap().unwrap_err().to_string(), message)
                }
                None => assert!(
                    result.is_err(),
                    "partial, unrelated or removed payouts must not complete the wait"
                ),
            }
        }
    }
}
