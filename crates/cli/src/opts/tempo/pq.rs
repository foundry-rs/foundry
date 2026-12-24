use super::{TempoOpts, session::ExplicitSignerOpts};
use eyre::{OptionExt, Result};
use foundry_common::{
    provider::ProviderBuilder,
    tempo::{
        is_tempo_hardfork_active,
        pq::{PqAccountSigner, PqSigningKey},
    },
};
use foundry_config::Config;
use foundry_evm::hardfork::TempoHardfork;
use foundry_wallets::WalletOpts;
use tempo_alloy::TempoNetwork;

impl TempoOpts {
    /// Resolves the `--tempo.pq-key` signer: the key's own account, or its access key signer when
    /// `--from` names another account.
    ///
    /// Fails when another option selects a signer, instead of ignoring one of them, with `--curl`,
    /// and before T15.
    pub async fn pq_account_signer(
        &self,
        config: &Config,
        wallet: &WalletOpts,
    ) -> Result<Option<PqAccountSigner>> {
        let Some(uri) = &self.pq_key else { return Ok(None) };
        eyre::ensure!(
            !wallet.has_explicit_signer(),
            "--tempo.pq-key cannot be combined with explicit wallet signer options"
        );
        eyre::ensure!(
            self.session_id()?.is_none(),
            "--tempo.pq-key cannot be combined with --tempo.session/TEMPO_SESSION_ID"
        );
        eyre::ensure!(!config.eth_rpc_curl, "--tempo.pq-key cannot be combined with --curl");
        // The error must not repeat the key.
        let key = PqSigningKey::from_uri(uri)?.ok_or_eyre(
            "unsupported --tempo.pq-key; expected ml-dsa-65://KEY, slh-dsa-128s://KEY, \
             ml-dsa-65+env://VAR, or slh-dsa-128s+env://VAR",
        )?;
        let provider = ProviderBuilder::<TempoNetwork>::from_config(config)?.build()?;
        eyre::ensure!(
            is_tempo_hardfork_active(&provider, TempoHardfork::T15).await?,
            "--tempo.pq-key requires the Tempo T15 hardfork"
        );
        Ok(Some(PqAccountSigner::new(key, wallet.from)))
    }
}
