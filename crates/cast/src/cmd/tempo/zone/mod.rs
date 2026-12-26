//! Deposits to Tempo L1 portals and authenticated zone withdrawals.

use crate::tempo::{require_hardfork, tempo_provider};
use alloy_network::primitives::ReceiptResponse;
use alloy_primitives::{Address, B256, Bytes, U256};
use alloy_provider::{PendingTransactionBuilder, Provider, ProviderBuilder};
use alloy_rpc_types::BlockId;
use clap::Parser;
use eyre::{Result, WrapErr, ensure};
use foundry_cli::{
    json::print_scalar,
    opts::{ConfigurableAccountOpts, RpcOpts},
    utils::LoadConfig,
};
use foundry_common::{sh_status, shell};
use foundry_config::Config;
use foundry_wallets::{WalletOpts, WalletSigner};
use signer::ZoneSigner;
use std::{sync::Arc, time::Duration};
use tempo_alloy::{TempoNetwork, chainspec::hardfork::TempoHardfork, rpc::TempoTransactionReceipt};
use tempo_contracts::{
    precompiles::{ITIP20, PATH_USD_ADDRESS},
    zones::{IZoneOutbox, ZONE_OUTBOX_ADDRESS, ZonePortal},
};

mod auth;
mod earn;
mod encryption;
mod l1;
mod signer;

// Mirrored from zones/crates/primitives and zones/crates/precompiles at a1c15e9f.
const MAX_CALLBACK_GAS_LIMIT: u64 = 10_000_000;
const MAX_CALLBACK_DATA_SIZE: usize = 1024;

/// Tempo zone operations.
#[derive(Debug, Parser)]
pub struct ZoneArgs {
    #[command(subcommand)]
    command: ZoneSubcommand,
}

#[derive(Debug, Parser)]
enum ZoneSubcommand {
    /// Encrypt a deposit and submit it to a portal on Tempo L1.
    ///
    /// --rpc-url selects the L1 RPC. The receipt confirms L1 submission, not zone completion.
    Deposit(DepositArgs),
    /// Request a withdrawal using the authenticated zone RPC.
    ///
    /// --rpc-url selects the zone RPC. The receipt confirms the request, not L1 settlement.
    Withdraw(WithdrawArgs),
    /// Build encrypted callbacks for the scoped Earn router.
    Earn(earn::EarnArgs),
}

#[derive(Debug, Parser)]
struct TransferArgs {
    /// TIP-20 token address on the source chain.
    #[arg(long, default_value_t = PATH_USD_ADDRESS)]
    token: Address,
    /// Amount in the token's smallest units.
    #[arg(long)]
    amount: u128,
    /// Destination address. Defaults to the sender.
    #[arg(long)]
    to: Option<Address>,
    /// Transfer memo.
    #[arg(long, default_value_t = B256::ZERO)]
    memo: B256,
    /// Approve the required amount (including withdrawal fees) if allowance is insufficient.
    #[arg(long)]
    approve: bool,
    #[command(flatten)]
    rpc: RpcOpts,
    #[command(flatten)]
    wallet: WalletOpts,
    #[command(flatten, next_help_heading = "Configurable account (T14)")]
    configurable_account: ConfigurableAccountOpts,
}

#[derive(Debug, Parser)]
struct DepositArgs {
    /// Zone portal address on Tempo L1.
    #[arg(long, env = "L1_PORTAL_ADDRESS")]
    portal: Address,
    /// Tempo L1 refund recipient if the deposit fails. Defaults to the sender.
    #[arg(long)]
    refund_recipient: Option<Address>,
    /// Hide the recipient and memo with a TIP-1196 symmetric deposit code (T15).
    ///
    /// Requests the code from the zone RPC the portal publishes and checks that it commits to the
    /// recipient and memo before depositing. If the sequencer does not open the deposit, it
    /// refunds to --refund-recipient.
    #[arg(long)]
    symmetric: bool,
    #[command(flatten)]
    transfer: TransferArgs,
}

#[derive(Debug, Parser)]
struct WithdrawArgs {
    /// Zone ID used to scope the RPC authorization token.
    #[arg(long, env = "ZONE_ID")]
    zone_id: u32,
    /// Zone chain ID used to sign the RPC authorization token before connecting.
    #[arg(long, env = "ZONE_CHAIN_ID")]
    zone_chain_id: u64,
    /// L1 callback gas limit. Zero disables the callback.
    #[arg(long, default_value_t = 0)]
    callback_gas_limit: u64,
    /// Zone recipient for bounced withdrawals if L1 execution fails. Defaults to the sender.
    #[arg(long)]
    fallback_recipient: Option<Address>,
    /// Data passed to the L1 receiver's withdrawal callback, without a function selector.
    #[arg(long, default_value = "0x")]
    callback_data: Bytes,
    /// Compressed secp256k1 key for revealing the withdrawal sender.
    #[arg(long, default_value = "0x")]
    reveal_to: Bytes,
    /// Reveal the sender's organization ID to the L1 withdrawal callback (T15).
    ///
    /// The ID becomes public on Tempo. Requires a nonzero --callback-gas-limit. The outbox records
    /// the ID only while the zone enforces ZoneIdentity. Otherwise the callback reads 0, and a
    /// router that serves a single organization rejects the deposit.
    // From T15, the outbox rejects a nonempty `revealTo` (TIP-1202).
    #[arg(long, conflicts_with = "reveal_to")]
    reveal_org: bool,
    /// Wait for successful L1 delivery, including callback execution. Does not wait for a return
    /// deposit.
    #[arg(long)]
    wait_l1: bool,
    /// Maximum seconds to wait for L1 settlement after zone inclusion.
    #[arg(long, default_value_t = 180, value_parser = clap::value_parser!(u64).range(1..))]
    wait_timeout: u64,
    #[command(flatten)]
    l1: l1::L1Args,
    #[command(flatten)]
    transfer: TransferArgs,
}

impl ZoneArgs {
    pub async fn run(self) -> Result<()> {
        match self.command {
            ZoneSubcommand::Deposit(args) => args.run().await,
            ZoneSubcommand::Withdraw(args) => args.run().await,
            ZoneSubcommand::Earn(args) => args.run().await,
        }
    }
}

impl TransferArgs {
    /// Checks the transfer and returns the wallet's key, if any.
    async fn local_signer(&self) -> Result<Option<WalletSigner>> {
        ensure!(!self.rpc.curl, "zone operations do not support --curl");
        ensure!(self.amount > 0, "amount must be greater than zero");
        Ok(self.wallet.maybe_signer().await?.0)
    }

    /// Resolves the sender from the wallet's key `local`, detecting a configurable account on
    /// the Tempo L1 that `l1` connects to.
    async fn signer(
        &self,
        local: Option<WalletSigner>,
        l1: Option<&Config>,
    ) -> Result<Arc<ZoneSigner>> {
        let signer = ZoneSigner::resolve(&self.wallet, &self.configurable_account, local, l1);
        Ok(Arc::new(signer.await?))
    }

    async fn ensure_allowance(
        &self,
        provider: &impl Provider<TempoNetwork>,
        signer: &ZoneSigner,
        spender: Address,
        amount: u128,
        gas_price: Option<u128>,
    ) -> Result<()> {
        let sender = signer.address();
        let token = ITIP20::new(self.token, provider);
        let amount = U256::from(amount);
        if token.allowance(sender, spender).from(sender).call().await? < amount {
            ensure!(
                self.approve,
                "insufficient token allowance for {spender}; use --approve to approve the deposit or withdrawal amount"
            );
            sh_status!("Approving {} for {}", amount, spender)?;
            let mut approval =
                token.approve(spender, amount).from(sender).map(|tx| signer.prepare(tx));
            if let Some(gas_price) = gas_price {
                approval = approval.max_fee_per_gas(gas_price).max_priority_fee_per_gas(0);
            }
            let receipt = submitted_receipt("token approval", approval.send().await?).await?;
            ensure!(receipt.status(), "token approval reverted: {}", receipt.transaction_hash());
        }
        Ok(())
    }
}

impl DepositArgs {
    async fn run(self) -> Result<()> {
        let (config, provider) = tempo_provider(&self.transfer.rpc)?;
        let local = self.transfer.local_signer().await?;
        let signer = self.transfer.signer(local, Some(&config)).await?;
        let sender = signer.address();
        let provider = ProviderBuilder::new_with_network::<TempoNetwork>()
            .wallet(signer.clone())
            .connect_provider(provider);
        let to = self.transfer.to.unwrap_or(sender);
        let refund_recipient = self.refund_recipient.unwrap_or(sender);
        let portal = ZonePortal::new(self.portal, &provider);
        let deposit = if self.symmetric {
            require_hardfork(
                &provider,
                TempoHardfork::T15,
                "symmetric zone deposits require the Tempo T15 hardfork",
            )
            .await?;
            let zone_id = portal.zoneId().call().await?;
            let zone_chain_id = l1::zone_chain_id(provider.get_chain_id().await?, zone_id)?;
            let url = portal.rpcUrl().call().await?;
            ensure!(
                !url.is_empty(),
                "portal {} publishes no zone RPC URL to request a deposit code from",
                self.portal
            );
            let payload =
                encryption::request_symmetric_code(&url, zone_chain_id, to, self.transfer.memo)
                    .await?;
            portal
                .depositSymmetric(
                    self.transfer.token,
                    self.transfer.amount,
                    payload,
                    refund_recipient,
                )
                .from(sender)
                .into_transaction_request()
        } else {
            let block = provider.get_block_number().await?;
            let key = portal
                .encryptionKeyAtBlock(block)
                .block(BlockId::number(block))
                .call()
                .await
                .wrap_err("failed to fetch portal encryption key")?;
            let payload = encryption::encrypt_deposit(
                key.x,
                key.yParity,
                to,
                self.transfer.memo,
                sender,
                self.portal,
                key.keyIndex,
            )?;
            portal
                .deposit(
                    self.transfer.token,
                    self.transfer.amount,
                    key.keyIndex,
                    payload,
                    refund_recipient,
                )
                .from(sender)
                .into_transaction_request()
        };
        self.transfer
            .ensure_allowance(&provider, &signer, self.portal, self.transfer.amount, None)
            .await?;
        let pending = provider.send_transaction(signer.prepare(deposit)).await?;
        let receipt = submitted_receipt("deposit", pending).await?;
        ensure!(receipt.status(), "deposit reverted: {}", receipt.transaction_hash());
        let _ = sh_status!("Deposit submitted on L1; zone processing is asynchronous.");
        print_receipt(&receipt)
    }
}

impl WithdrawArgs {
    async fn run(self) -> Result<()> {
        validate_callback(&self.callback_data, self.callback_gas_limit)?;
        ensure!(
            !self.reveal_org || self.callback_gas_limit > 0,
            "--reveal-org requires a nonzero --callback-gas-limit"
        );
        ensure!(self.zone_id != 0, "--zone-id must be nonzero");
        ensure!(self.zone_chain_id != 0, "--zone-chain-id must be nonzero");
        if !self.reveal_to.is_empty() {
            ensure!(
                self.reveal_to.len() == 33
                    && k256::PublicKey::from_sec1_bytes(&self.reveal_to).is_ok(),
                "--reveal-to must be a compressed secp256k1 public key"
            );
        }
        // The zone RPC needs the token before it answers, so a configurable account sender is
        // detected on Tempo L1, whose commitments zones follow (TIP-1154). Only a sender that may
        // be one queries L1, so that a plain key does not reveal itself to a public L1 RPC.
        let local = self.transfer.local_signer().await?;
        let configurable = &self.transfer.configurable_account;
        let l1 = if configurable.may_select(&self.transfer.wallet, local.as_ref())? {
            let url =
                self.l1.parent_rpc_url(self.zone_chain_id, self.zone_id).await.wrap_err(
                    "could not check the sender on the zone's Tempo L1; pass --l1-rpc-url",
                )?;
            Some(Config { eth_rpc_url: Some(url), ..Default::default() })
        } else {
            None
        };
        let signer = self.transfer.signer(local, l1.as_ref()).await?;
        let sender = signer.address();
        let token = auth::sign_token(&signer, self.zone_id, self.zone_chain_id)
            .await
            .wrap_err("wallet could not sign zone RPC authorization")?;
        let mut config = self.transfer.rpc.load_config()?;
        let headers = config.eth_rpc_headers.get_or_insert_default();
        headers.retain(|header| {
            !header
                .split_once(':')
                .is_some_and(|(name, _)| name.trim().eq_ignore_ascii_case(auth::HEADER))
        });
        headers.push(format!("{}: {token}", auth::HEADER));
        let provider =
            foundry_common::provider::ProviderBuilder::<TempoNetwork>::from_config(&config)?
                .build()?;
        let provider = ProviderBuilder::new_with_network::<TempoNetwork>()
            .wallet(signer.clone())
            .connect_provider(provider);
        let chain_id = match provider.get_chain_id().await {
            Ok(chain_id) => chain_id,
            // The zone answers a rejected token with a bare 401 or 403.
            Err(err)
                if err
                    .as_transport_err()
                    .and_then(|err| err.as_http_error())
                    .is_some_and(|err| matches!(err.status, 401 | 403)) =>
            {
                let hint = match &*signer {
                    ZoneSigner::ConfigurableAccount(_) => format!(
                        "zone RPC rejected the authorization of {sender}; if its configuration \
                         changed recently on Tempo L1, retry once the zone follows it"
                    ),
                    ZoneSigner::Wallet(_) => format!(
                        "zone RPC rejected the authorization of {sender}; if it is a Tempo \
                         configurable account, pass --tempo.configurable-account {sender}"
                    ),
                };
                return Err(eyre::Report::new(err).wrap_err(hint));
            }
            Err(err) => return Err(err.into()),
        };
        ensure!(chain_id == self.zone_chain_id, "zone RPC chain ID differs from --zone-chain-id");
        // Snapshot L1 before submitting, so fast settlement cannot be missed.
        let wait = if self.wait_l1 {
            let l1_provider = self.l1.provider(self.zone_chain_id, self.zone_id).await?;
            let from_block = l1_provider.get_block_number().await?;
            Some((l1_provider, from_block))
        } else {
            None
        };
        let outbox = IZoneOutbox::new(ZONE_OUTBOX_ADDRESS, &provider);
        let fee =
            outbox.calculateWithdrawalFee(self.callback_gas_limit).from(sender).call().await?;
        let total = self
            .transfer
            .amount
            .checked_add(fee)
            .ok_or_else(|| eyre::eyre!("withdrawal amount plus fee exceeds uint128"))?;
        // Use the private RPC's gas-price quote without requiring fee-history support.
        let gas_price = provider.get_gas_price().await?;
        self.transfer
            .ensure_allowance(&provider, &signer, ZONE_OUTBOX_ADDRESS, total, Some(gas_price))
            .await?;
        let request = IZoneOutbox::requestWithdrawal_1Call {
            token: self.transfer.token,
            to: self.transfer.to.unwrap_or(sender),
            amount: self.transfer.amount,
            memo: self.transfer.memo,
            gasLimit: self.callback_gas_limit,
            zoneFallbackRecipient: self.fallback_recipient.unwrap_or(sender),
            data: self.callback_data,
            revealTo: self.reveal_to,
            revealOrg: self.reveal_org,
        };
        // Zones have the `revealOrg` overload only from T15, so other requests keep the original.
        let request = if self.reveal_org {
            outbox.call_builder(&request).clear_decoder()
        } else {
            outbox
                .call_builder(&IZoneOutbox::requestWithdrawal_0Call::from(request))
                .clear_decoder()
        };
        let pending = request
            .max_fee_per_gas(gas_price)
            .max_priority_fee_per_gas(0)
            .from(sender)
            .map(|tx| signer.prepare(tx))
            .send()
            .await?;
        let receipt = submitted_receipt("withdrawal", pending).await?;
        ensure!(receipt.status(), "withdrawal reverted: {}", receipt.transaction_hash());
        let hash = receipt.transaction_hash();
        if let Some((l1_provider, from_block)) = wait {
            let _ = sh_status!("Withdrawal requested: {hash}; waiting for L1 delivery.");
            let result = l1::wait_for_withdrawal(
                &provider,
                &l1_provider,
                self.l1.portal()?,
                from_block,
                receipt.block_number().ok_or_else(|| eyre::eyre!("missing zone receipt block"))?,
                hash,
            );
            let l1_hash = tokio::time::timeout(Duration::from_secs(self.wait_timeout), result)
                .await
                .wrap_err_with(|| {
                    format!(
                        "L1 wait timed out; withdrawal {hash} is already submitted; do not resubmit"
                    )
                })?
                .wrap_err_with(|| format!("L1 wait failed for submitted withdrawal {hash}"))?;
            let _ = sh_status!("Withdrawal delivered on L1: {l1_hash}");
        } else {
            let _ = sh_status!("Withdrawal requested on the zone; L1 settlement is asynchronous.");
        }
        print_receipt(&receipt)
    }
}

async fn submitted_receipt(
    action: &str,
    pending: PendingTransactionBuilder<TempoNetwork>,
) -> Result<TempoTransactionReceipt> {
    let hash = *pending.tx_hash();
    let receipt = pending.with_timeout(Some(Duration::from_secs(120))).get_receipt();
    tokio::time::timeout(Duration::from_secs(120), receipt)
        .await
        .wrap_err_with(|| {
            format!("{action} {hash} was submitted; receipt polling timed out; do not resubmit")
        })?
        .wrap_err_with(|| {
            format!("{action} {hash} was submitted; receipt polling failed; do not resubmit")
        })
}

fn validate_callback(data: &Bytes, gas_limit: u64) -> Result<()> {
    ensure!(
        data.is_empty() || gas_limit > 0,
        "--callback-data requires a nonzero --callback-gas-limit"
    );
    ensure!(
        data.len() <= MAX_CALLBACK_DATA_SIZE,
        "--callback-data exceeds the protocol limit of {MAX_CALLBACK_DATA_SIZE} bytes"
    );
    ensure!(
        gas_limit <= MAX_CALLBACK_GAS_LIMIT,
        "--callback-gas-limit exceeds the protocol limit of {MAX_CALLBACK_GAS_LIMIT}"
    );
    Ok(())
}

fn print_receipt(receipt: &(impl ReceiptResponse + serde::Serialize)) -> Result<()> {
    if shell::is_json() {
        foundry_common::sh_println!("{}", serde_json::to_string(receipt)?)?;
        Ok(())
    } else {
        print_scalar(receipt.transaction_hash())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::tempo::{TempoArgs, TempoSubcommand};
    use alloy_primitives::b256;
    use alloy_sol_types::{SolCall, SolEvent};

    #[test]
    fn zone_commands_accept_cast_keystore_wallets() {
        for args in [
            vec![
                "tempo",
                "zone",
                "deposit",
                "--portal",
                "0x1111111111111111111111111111111111111111",
                "--amount",
                "1000000",
                "--account",
                "zone-test",
                "--password-file",
                "/tmp/password",
                "--approve",
            ],
            vec![
                "tempo",
                "zone",
                "withdraw",
                "--zone-id",
                "42",
                "--zone-chain-id",
                "1337",
                "--amount",
                "1000000",
                "--account",
                "zone-test",
                "--password-file",
                "/tmp/password",
                "--approve",
            ],
        ] {
            let tempo = TempoArgs::try_parse_from(args).unwrap();
            assert!(matches!(tempo.command, TempoSubcommand::Zone(_)));
        }
    }

    #[test]
    fn callback_limits_match_zone_protocol() {
        assert!(validate_callback(&Bytes::from(vec![0; 1024]), 10_000_000).is_ok());
        assert!(validate_callback(&Bytes::from(vec![0; 1025]), 10_000_000).is_err());
        assert!(validate_callback(&Bytes::new(), 10_000_001).is_err());
        assert!(validate_callback(&Bytes::from_static(&[1]), 0).is_err());
    }

    #[test]
    fn parses_settlement_wait() {
        assert!(
            TempoArgs::try_parse_from([
                "tempo",
                "zone",
                "withdraw",
                "--zone-id",
                "42",
                "--zone-chain-id",
                "1337",
                "--amount",
                "1",
                "--wait-l1",
            ])
            .is_ok()
        );
    }

    #[test]
    fn zone_abi_selectors() {
        assert_eq!(ZonePortal::depositCall::SELECTOR, [0x03, 0xdd, 0x6f, 0x34]);
        assert_eq!(ZonePortal::encryptionKeyAtBlockCall::SELECTOR, [0x39, 0xdc, 0x01, 0x5d]);
        assert_eq!(
            ZonePortal::WithdrawalProcessed::SIGNATURE_HASH,
            b256!("0x65042ea6dad60c26f055e80ec401b3437c854ed586a0704d305bb4e9ea4518cf")
        );
        assert_eq!(IZoneOutbox::requestWithdrawal_0Call::SELECTOR, [0xb3, 0xb2, 0x00, 0xaa]);
        assert_eq!(IZoneOutbox::requestWithdrawal_1Call::SELECTOR, [0xaf, 0x89, 0xd0, 0x17]);
        assert_eq!(IZoneOutbox::calculateWithdrawalFeeCall::SELECTOR, [0x7b, 0x9c, 0x9a, 0xa4]);
    }
}
