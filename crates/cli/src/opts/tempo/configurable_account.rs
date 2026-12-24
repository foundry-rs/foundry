use super::TempoOpts;
use crate::utils::get_provider;
use alloy_eips::BlockId;
use alloy_primitives::Address;
use alloy_provider::Provider;
use alloy_signer::Signer;
use clap::Args;
use eyre::{Result, WrapErr};
use foundry_common::{
    provider::ProviderBuilder,
    tempo::{
        active_tempo_hardfork,
        configurable_account::{
            ConfigurableAccountOwnerKey, ConfigurableAccountSigner, detect_configurable_account,
            linked_account, parse_config, stored_owner_keys,
        },
        resolve_tempo_owner_key,
    },
};
use foundry_config::{Chain, Config, NamedChain};
use foundry_wallets::{WalletOpts, WalletSigner, utils::maybe_get_keystore_path};
use std::sync::Arc;
use tempo_alloy::TempoNetwork;
use tempo_primitives::transaction::ConfigurableAccountConfig;

/// CLI options that select a Tempo configurable account (T14) signer and its owner keys.
#[derive(Clone, Debug, Default, Args)]
pub struct ConfigurableAccountOpts {
    /// Sign as this Tempo configurable account (T14), failing unless it is one.
    ///
    /// Not needed for a sender named with `--from` or `--sender`, or linked to the keystore: a
    /// configurable account sender is detected from the chain, and the local owner keys (the
    /// wallet options, `--tempo.owner`, and owner keys in the Tempo Accounts store) sign for it,
    /// as many as reach the threshold. `cast tempo zone withdraw` only looks a sender up on Tempo
    /// L1 when `--from` is not the wallet's key, so an EOA upgraded to a configurable account
    /// names itself here to withdraw.
    #[arg(
        long = "tempo.configurable-account",
        id = "tempo_configurable_account",
        value_name = "ADDRESS"
    )]
    pub account: Option<Address>,

    /// The configuration of the configurable account that signs, instead of rebuilding it from
    /// the chain.
    ///
    /// JSON, inline or in a file, with `salt`, `version`, `threshold` and `owners` (each an
    /// `owner` and a `weight`), as `cast wallet owners --json` prints it. It is checked against
    /// the account's configuration commitment. An account that has not sent its first transaction
    /// yet has none onchain, so it needs this unless it is the 1-of-1 account of a local key.
    #[arg(long = "tempo.config", id = "tempo_config", value_name = "CONFIG")]
    pub config: Option<String>,

    /// An owner key of the configurable account that signs, in addition to the wallet options.
    ///
    /// Repeat for several owners. Takes the forms of `--tempo.sponsor-signer`: `env://VAR`,
    /// `keystore://PATH`, `account://NAME`, `ledger://`, `trezor://`, `aws://`, `gcp://`,
    /// `turnkey://`, `azure://`, or `private-key://KEY`. Post-quantum owners (T15) are
    /// `ml-dsa-65://KEY` or `slh-dsa-128s://KEY`, or `ml-dsa-65+env://VAR` or
    /// `slh-dsa-128s+env://VAR` for a key in an environment variable.
    #[arg(long = "tempo.owner", id = "tempo_owner", value_name = "SIGNER")]
    pub owners: Vec<String>,

    /// Sign with the key itself instead of the Tempo configurable account linked to its keystore.
    ///
    /// On a Tempo chain where T14 is active, a keystore that `cast wallet new` created for a
    /// configurable account signs as that account unless `--from`, `--sender` or this flag
    /// names the key.
    #[arg(
        long = "tempo.eoa",
        id = "tempo_eoa",
        alias = "eoa",
        conflicts_with = "tempo_configurable_account"
    )]
    pub eoa: bool,
}

impl ConfigurableAccountOpts {
    /// Returns whether the options select a configurable account.
    pub const fn is_set(&self) -> bool {
        self.account.is_some() || self.config.is_some() || !self.owners.is_empty()
    }

    /// Returns the configurable account linked to the keystore of `wallet` by `cast wallet new`,
    /// and its owner key, unless `--from` or `--tempo.eoa` selects the key.
    pub fn linked_account(&self, wallet: &WalletOpts) -> Result<Option<(Address, Address)>> {
        if self.eoa || wallet.from.is_some() {
            return Ok(None);
        }
        match maybe_get_keystore_path(
            wallet.keystore_path.as_deref(),
            wallet.keystore_account_name.as_deref(),
        )? {
            Some(path) => linked_account(&path),
            None => Ok(None),
        }
    }

    /// Returns whether the signer may be a configurable account, without querying the chain: the
    /// options select one, `--from` names a sender other than the wallet's key `local`, or the
    /// wallet's keystore is linked to one.
    pub fn may_select(&self, wallet: &WalletOpts, local: Option<&WalletSigner>) -> Result<bool> {
        Ok(self.is_set()
            || wallet.from.is_some_and(|from| local.is_none_or(|key| key.address() != from))
            || self.linked_account(wallet)?.is_some())
    }

    /// Resolves the `--tempo.owner` keys.
    pub async fn owner_keys(&self) -> Result<Vec<ConfigurableAccountOwnerKey>> {
        let mut owners = Vec::with_capacity(self.owners.len());
        for spec in &self.owners {
            owners.push(Box::pin(resolve_tempo_owner_key(spec)).await?);
        }
        Ok(owners)
    }
}

impl TempoOpts {
    /// Returns whether the configurable account options select the sender.
    pub const fn has_configurable_account_options(&self) -> bool {
        self.configurable.is_set() || self.configurable_access_key.is_some()
    }

    /// Detects a configurable account sender and selects the local owners that sign for it,
    /// taking `signer` when it is one of them.
    ///
    /// The sender is `--tempo.configurable-account`, else `--from`, else the account linked to
    /// the signer's keystore (see [`ConfigurableAccountOpts::linked_account`]) when T14 is active,
    /// else the signer's address. It is a configurable account when the chain says so (see
    /// [`detect_configurable_account`]), or `--tempo.config` gives its configuration. Its owners
    /// are taken from `signer`, `--tempo.owner` and the Tempo Accounts store. Fails with `hint`
    /// when the local owners do not reach the threshold.
    ///
    /// With `--tempo.configurable-access-key`, that account signs as an access key of `--from`
    /// instead (see [`ConfigurableAccountSigner::with_parent`]).
    ///
    /// Returns `None`, and leaves `signer` in place, for a sender that is not a configurable
    /// account, and before T14.
    pub async fn configurable_account_signer(
        &self,
        config: &Config,
        wallet: &WalletOpts,
        signer: &mut Option<WalletSigner>,
        hint: &str,
    ) -> Result<Option<ConfigurableAccountSigner>> {
        let provider = ProviderBuilder::<TempoNetwork>::from_config(config)?.build()?;
        let signers = signer.take().map(Arc::new).into_iter().collect::<Vec<_>>();
        let linked = self.configurable.linked_account(wallet)?;
        let owners = self
            .configurable_account_owners(
                &provider,
                wallet.from,
                linked,
                &signers,
                BlockId::latest(),
            )
            .await?;
        let Some((account, config, keys)) = owners else {
            // Only a configurable account keeps the signer.
            *signer = signers.into_iter().next().and_then(Arc::into_inner);
            return Ok(None);
        };
        let account = ConfigurableAccountSigner::new(account, config, keys, hint)?;
        Ok(Some(match self.configurable_access_key.and(wallet.from) {
            Some(parent) => account.with_parent(parent),
            None => account,
        }))
    }

    /// Detects a configurable account sender as [`Self::configurable_account_signer`] does, at
    /// `block`, and returns the account, its configuration there and the local keys: `signers`,
    /// the `--tempo.owner` keys, and its owner keys in the Tempo Accounts store. The first two may
    /// include keys that are not owners, and the owners among them may not reach the threshold.
    ///
    /// With `--tempo.configurable-access-key`, the returned account is that access key, and
    /// `from` is the account it signs for, which must be given.
    pub async fn configurable_account_owners<P: Provider<TempoNetwork>>(
        &self,
        provider: &P,
        from: Option<Address>,
        linked: Option<(Address, Address)>,
        signers: &[Arc<WalletSigner>],
        block: BlockId,
    ) -> Result<Option<(Address, ConfigurableAccountConfig, Vec<ConfigurableAccountOwnerKey>)>>
    {
        let from = match self.configurable_access_key {
            Some(key) => {
                let parent = from.ok_or_else(|| {
                    eyre::eyre!(
                        "--tempo.configurable-access-key needs the account it signs for: pass \
                         --from"
                    )
                })?;
                eyre::ensure!(parent != key, "a configurable account cannot be its own access key");
                Some(key)
            }
            None => from,
        };
        if let (Some(account), Some(from)) = (self.configurable.account, from) {
            eyre::ensure!(
                account == from,
                "--tempo.configurable-account {account} does not match the sender {from}"
            );
        }
        let only_signer = match signers {
            [signer] => Some(signer.address()),
            _ => None,
        };
        let explicit = self.configurable.account.or(from);
        // A linked account only replaces its own owner key as the implicit sender.
        let linked = linked
            .filter(|(_, owner)| explicit.is_none() && only_signer == Some(*owner))
            .map(|(account, _)| account);
        let Some(mut account) = explicit.or(only_signer) else {
            eyre::ensure!(
                !self.has_configurable_account_options(),
                "configurable account options need a sender: pass --from or \
                 --tempo.configurable-account"
            );
            return Ok(None);
        };
        let config = self.configurable.config.as_deref().map(parse_config).transpose()?;

        let mut owners = signers
            .iter()
            .cloned()
            .map(ConfigurableAccountOwnerKey::Wallet)
            .chain(self.configurable.owner_keys().await?)
            .collect::<Vec<_>>();
        let keys = owners.iter().map(|owner| owner.address()).collect::<Vec<_>>();
        let required = self.has_configurable_account_options();
        let mut detected = None;
        if let Some(linked) = linked {
            // Before T14 the linked account does not exist yet, and the key sends as before.
            detected =
                detect_configurable_account(provider, linked, &keys, config.clone(), false, block)
                    .await
                    .wrap_err_with(|| {
                        format!(
                            "could not check the configurable account {linked} linked to the \
                         keystore; pass --from {account} or --tempo.eoa to send from the key"
                        )
                    })?;
            if detected.is_some() {
                account = linked;
            }
        }
        if detected.is_none() {
            detected =
                detect_configurable_account(provider, account, &keys, config, required, block)
                    .await?;
        }
        let Some(config) = detected else { return Ok(None) };

        let chain_id = provider.get_chain_id().await?;
        owners.extend(stored_owner_keys(chain_id, &config));
        Ok(Some((account, config, owners)))
    }

    /// Returns whether the keystore of `wallet` is linked to a configurable account and the RPC
    /// serves Tempo, for a `chain` that does not identify as Tempo.
    ///
    /// The chain ID of a local Tempo node such as Anvil does not identify it, so the RPC is asked,
    /// unless another network is configured. Other wallets and known public chains cost no request.
    pub async fn linked_account_on_tempo(
        &self,
        config: &Config,
        wallet: &WalletOpts,
        chain: Chain,
    ) -> Result<bool> {
        // An unreadable link only fails on Tempo, where the account is resolved.
        if matches!(self.configurable.linked_account(wallet), Ok(None)) {
            return Ok(false);
        }
        let other_network = config.networks.has_network_selection()
            && !config.networks.execution_network().is_tempo();
        let local_or_unknown =
            matches!(chain.named(), None | Some(NamedChain::Dev | NamedChain::AnvilHardhat));
        Ok(local_or_unknown
            && !other_network
            && !config.eth_rpc_curl
            && active_tempo_hardfork(&get_provider(config)?).await.is_ok())
    }

    /// Returns whether a configurable account sender can be detected: on Tempo and not with
    /// `--curl`, which would print the lookup. Fails when configurable account options are given.
    pub fn configurable_accounts_supported(&self, is_tempo: bool, curl: bool) -> Result<bool> {
        if is_tempo && !curl {
            return Ok(true);
        }
        if self.has_configurable_account_options() {
            eyre::bail!(if curl {
                "Tempo configurable accounts cannot be combined with --curl"
            } else {
                "Tempo configurable accounts require a Tempo network"
            });
        }
        Ok(false)
    }
}
