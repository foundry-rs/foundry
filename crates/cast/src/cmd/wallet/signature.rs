//! Signing and verifying wallet messages with a Tempo configurable account.

use crate::tempo::{CAST_LOCAL_OWNERS_HINT, tempo_provider};
use alloy_primitives::{Address, B256, Bytes};
use clap::Args;
use eyre::{OptionExt, Result, WrapErr};
use foundry_cli::{
    opts::{ConfigurableAccountOpts, RpcOpts, TempoOpts},
    utils::LoadConfig,
};
use foundry_wallets::WalletOpts;
use tempo_contracts::precompiles::{ISignatureVerifier, SIGNATURE_VERIFIER_ADDRESS};
use tempo_primitives::transaction::{PrimitiveSignature, TempoSignature};

#[derive(Debug, Args)]
#[command(
    next_help_heading = "Tempo configurable account",
    mut_arg("tempo_configurable_account", |arg| {
        arg.conflicts_with_all(["browser", "p256", "key_type", "tempo_access_key"])
            .long_help("Sign as this configurable account with its current owner quorum (Tempo T14).")
    }),
    mut_arg("tempo_config", |arg| arg.requires("tempo_configurable_account")),
    mut_arg("tempo_owner", |arg| arg.requires("tempo_configurable_account")),
    // Only `--tempo.configurable-account` selects the account here.
    mut_arg("tempo_eoa", |arg| arg.hide(true))
)]
pub struct ConfigurableSignOpts {
    #[command(flatten)]
    pub(super) opts: ConfigurableAccountOpts,
}

impl ConfigurableSignOpts {
    pub(super) async fn sign(
        self,
        account: Address,
        hash: B256,
        mut wallet: WalletOpts,
        rpc: &RpcOpts,
    ) -> Result<Bytes> {
        if let Some(from) = wallet.from.take() {
            eyre::ensure!(
                from == account,
                "--from {from} does not match the configurable account {account}"
            );
        }
        let (mut signer, _) = wallet.maybe_signer().await?;
        let tempo = TempoOpts { configurable: self.opts, ..Default::default() };
        let signer = tempo
            .configurable_account_signer(
                &rpc.load_config()?,
                &wallet,
                &mut signer,
                CAST_LOCAL_OWNERS_HINT,
            )
            .await?
            .ok_or_eyre("expected a Tempo configurable account")?;
        Ok(signer.sign_hash(hash).await?.to_bytes())
    }
}

/// Verifies ECDSA and post-quantum signatures locally and configurable account approvals against
/// the current commitment.
pub(super) async fn verify(
    address: Address,
    hash: B256,
    signature: Bytes,
    rpc: &RpcOpts,
) -> Result<bool> {
    match TempoSignature::from_bytes(&signature)
        .map_err(eyre::Report::msg)
        .wrap_err("invalid signature")?
    {
        TempoSignature::Primitive(PrimitiveSignature::Secp256k1(sig)) => {
            Ok(sig.recover_address_from_prehash(&hash)? == address)
        }
        TempoSignature::Primitive(
            sig @ (PrimitiveSignature::MlDsa65(_) | PrimitiveSignature::SlhDsa128s(_)),
        ) => Ok(sig.recover_signer(&hash).is_ok_and(|signer| signer == address)),
        TempoSignature::ConfigurableAccount(_) => {
            let (_, provider) = tempo_provider(rpc)?;
            match ISignatureVerifier::new(SIGNATURE_VERIFIER_ADDRESS, provider)
                .verifyConfigurableAccount(address, hash, signature)
                .call()
                .await
            {
                // The verifier reverts when the owner approvals don't sign this hash.
                Err(err)
                    if err.as_decoded_error::<ISignatureVerifier::InvalidSignature>().is_some() =>
                {
                    Ok(false)
                }
                res => res.wrap_err(
                    "could not verify the configurable account signature on the Tempo RPC",
                ),
            }
        }
        _ => eyre::bail!("expected an ECDSA, post-quantum or Tempo configurable account signature"),
    }
}
