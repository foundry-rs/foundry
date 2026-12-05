//! Tempo access keys authorized by a configurable account's owners (T14, TIP-1111).
//!
//! `cast keychain` commands send from the account in a `0x05` transaction, as `cast send` does.
//! `cast key-authorization sign` signs an inline key authorization: the owners approve
//! `configurable_account_digest(authorization.signature_hash(), account, version)`, and their
//! approvals form its `0x05` signature. An unregistered configurable account supplies its initial
//! configuration with `--tempo.config`.

use crate::tempo::tempo_provider;
use alloy_eips::BlockId;
use alloy_primitives::Address;
use alloy_provider::Provider;
use alloy_signer::Signer;
use clap::Args;
use eyre::{OptionExt, Result, WrapErr};
use foundry_cli::utils::LoadConfig;
use foundry_common::tempo::configurable_account::{
    combine_approvals, detect_configurable_account, initial_approvers, parse_config,
    parse_owner_signature,
};
use foundry_wallets::WalletSigner;
use tempo_primitives::transaction::{
    ConfigurableAccountConfig, KeyAuthorization, PrimitiveSignature, SignedKeyAuthorization,
    configurable_account_digest,
};

/// Sign a key authorization as a Tempo configurable account's owners (T14, TIP-1111).
#[derive(Clone, Debug, Default, Args)]
#[command(next_help_heading = "Configurable account (T14)")]
pub struct ConfigurableAccountArgs {
    /// Sign as this configurable account's owners.
    ///
    /// The authorization is bound to the account and stays valid only while the configuration
    /// does not change. The wallet signer approves as one owner; `--tempo.owner-signature` adds
    /// approvals made elsewhere. The account's own `0x05` transaction or the authorized key's
    /// first transaction can carry it.
    #[arg(long = "tempo.configurable-account", value_name = "ADDRESS")]
    configurable_account: Option<Address>,

    /// Current owner configuration (JSON or file). Supply the initial config for an unregistered
    /// configurable account. It must derive the account before registration or match its onchain
    /// commitment.
    #[arg(
        long = "tempo.config",
        value_name = "CONFIG",
        value_parser = parse_config,
        requires = "configurable_account"
    )]
    config: Option<ConfigurableAccountConfig>,

    /// An owner approval made elsewhere: a hex Tempo primitive signature, a JSON signature or a
    /// WebAuthn assertion, or a file holding one. Owners sign the owner digest with
    /// `cast wallet sign --no-hash <DIGEST>`. Repeat for several owners.
    #[arg(
        long = "tempo.owner-signature",
        value_name = "SIGNATURE",
        value_parser = parse_owner_signature,
        requires = "configurable_account"
    )]
    owner_signatures: Vec<PrimitiveSignature>,
}

impl ConfigurableAccountArgs {
    /// The configurable account whose owners sign, if any.
    pub const fn account(&self) -> Option<Address> {
        self.configurable_account
    }

    /// Signs `authorization`, bound to `account`, with the approvals of `owner` and
    /// `--tempo.owner-signature`.
    pub async fn sign(
        self,
        rpc: &impl LoadConfig,
        account: Address,
        owner: Option<&WalletSigner>,
        authorization: KeyAuthorization,
    ) -> Result<SignedKeyAuthorization> {
        let (_, provider) = tempo_provider(rpc)?;
        let chain_id = provider.get_chain_id().await?;
        eyre::ensure!(
            chain_id == authorization.chain_id,
            "--chain-id {} does not match the RPC's chain {chain_id}, where the configuration \
             of {account} is read",
            authorization.chain_id
        );
        let inner = authorization.signature_hash();

        let mut keys = Vec::new();
        if self.config.is_none() {
            // A fresh 1-of-1, salt-0 account can be derived from an owner's key alone.
            keys.extend(owner.map(Signer::address));
            keys.extend(initial_approvers(account, inner, &self.owner_signatures));
        }
        let config = detect_configurable_account(
            &provider,
            account,
            &keys,
            self.config,
            true,
            BlockId::latest(),
        )
        .await?
        .ok_or_eyre("expected a Tempo configurable account")?;

        let digest = configurable_account_digest(inner, account, config.version);
        let mut approvals = self.owner_signatures;
        if let Some(owner) = owner {
            approvals.push(PrimitiveSignature::Secp256k1(owner.sign_hash(&digest).await?));
        }
        let signature = combine_approvals(account, &config, inner, approvals);
        // Only a command with these options takes approvals made elsewhere.
        let signature = if self.configurable_account.is_some() {
            signature.wrap_err_with(|| {
                format!(
                    "other owners sign the owner digest with `cast wallet sign --no-hash \
                     {digest}`; pass their signatures with --tempo.owner-signature"
                )
            })?
        } else {
            signature?
        };
        Ok(authorization.into_signed(signature))
    }
}
