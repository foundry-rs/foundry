use super::{
    auth::{confirm_and_build, confirm_and_build_with_tempo_wallet},
    wallet::configurable_account,
};
use crate::{
    tempo,
    tx::{self, CastTxBuilder},
};
use alloy_consensus::{SignableTransaction, Signed};
use alloy_eips::Encodable2718;
use alloy_ens::NameOrAddress;
use alloy_network::{Ethereum, EthereumWallet, Network, NetworkTransactionBuilder};
use alloy_primitives::{Address, U256, hex};
use alloy_provider::Provider;
use alloy_signer::{Signature, Signer};
use clap::Parser;
use eyre::Result;
use foundry_cli::{
    json::{print_json_success, print_scalar},
    opts::{EthereumOpts, TransactionOpts},
    utils::{LoadConfig, get_chain, resolve_lane},
};
use foundry_common::{FoundryTransactionBuilder, provider::ProviderBuilder, shell};
use foundry_config::{Chain, Config};
use foundry_wallets::WalletSigner;
use serde_json::json;
use std::{path::PathBuf, str::FromStr};
use tempo_alloy::{TempoNetwork, accounts::TempoAccountsWallet};
use tempo_primitives::transaction::configurable_account_digest;

#[cfg(feature = "base")]
use base_common_network::Base;

/// CLI arguments for `cast mktx`.
#[derive(Debug, Parser)]
pub struct MakeTxArgs {
    /// The destination of the transaction.
    ///
    /// If not provided, you must use `cast mktx --create`.
    #[arg(value_parser = NameOrAddress::from_str)]
    to: Option<NameOrAddress>,

    /// The signature of the function to call, or raw `0x`-prefixed calldata (used without `ARGS`).
    sig: Option<String>,

    /// The arguments of the function to call.
    #[arg(allow_negative_numbers = true)]
    args: Vec<String>,

    #[command(subcommand)]
    command: Option<MakeTxSubcommands>,

    #[command(flatten)]
    tx: TransactionOpts,

    /// Skip the EIP-7702 authorization disclosure confirmation.
    #[arg(long)]
    force: bool,

    /// The path of blob data to be sent.
    #[arg(
        long,
        value_name = "BLOB_DATA_PATH",
        conflicts_with = "legacy",
        requires = "blob",
        help_heading = "Transaction options"
    )]
    path: Option<PathBuf>,

    #[command(flatten)]
    eth: EthereumOpts,

    /// Generate a raw RLP-encoded unsigned transaction.
    ///
    /// Relaxes the wallet requirement.
    #[arg(long)]
    raw_unsigned: bool,

    /// Also print the digest that the owners of the Tempo configurable account `--from` sign.
    ///
    /// Prints the unsigned transaction and the digest, separated by a tab. Each owner signs the
    /// digest with `cast wallet sign --no-hash <DIGEST>` (or a passkey in a browser), and
    /// `cast wallet assemble` combines the signatures into the signed transaction.
    ///
    /// Gas estimation models the largest owner quorum the account accepts (at most eight
    /// approvals), each a maximum-size WebAuthn signature. An account that is not registered yet
    /// needs `--tempo.config` to estimate registration gas, or an explicit `--gas-limit`.
    #[arg(long = "tempo.digest", requires_all = ["raw_unsigned", "from"])]
    tempo_digest: bool,

    /// Call `eth_signTransaction` using the `--from` argument or $ETH_FROM as sender
    #[arg(long, requires = "from", conflicts_with = "raw_unsigned")]
    ethsign: bool,

    /// Generate a raw signed transaction using the provided 65-byte signature.
    #[arg(
        long,
        value_name = "SIGNATURE",
        requires = "from",
        conflicts_with_all = ["raw_unsigned", "ethsign"]
    )]
    signature: Option<Signature>,
}

#[derive(Debug, Parser)]
pub enum MakeTxSubcommands {
    /// Use to deploy raw contract bytecode.
    #[command(name = "--create")]
    Create {
        /// The initialization bytecode of the contract to deploy.
        code: String,

        /// The signature of the constructor.
        sig: Option<String>,

        /// The constructor arguments.
        #[arg(allow_negative_numbers = true)]
        args: Vec<String>,
    },
}

impl MakeTxArgs {
    pub async fn run(self) -> Result<()> {
        if self.tx.tempo.sponsor_url.is_some() {
            eyre::bail!(
                "--sponsor-url is not supported by cast mktx; use --tempo.sponsor with \
                 --tempo.sponsor-signer or --tempo.sponsor-sig"
            );
        }
        // Tempo rejects keychain transactions whose first call is a CREATE.
        eyre::ensure!(
            self.tx.tempo.configurable_access_key.is_none()
                || !matches!(self.command, Some(MakeTxSubcommands::Create { .. })),
            "--tempo.configurable-access-key cannot deploy: Tempo access keys cannot sign CREATE"
        );

        let config = self.eth.load_config()?;
        let (network, chain, signer, access_key) =
            tempo::resolve_transaction_network_and_signer_with_config(
                &self.tx.tempo,
                &self.eth,
                &config,
            )
            .await?;
        eyre::ensure!(
            !self.tempo_digest || network.is_tempo(),
            "--tempo.digest requires a Tempo network"
        );
        // `cast wallet assemble` cannot rebuild a sponsored transaction from its signing encoding,
        // which omits the sponsor signature.
        eyre::ensure!(
            !self.tempo_digest || !self.tx.tempo.has_sponsor_submission(),
            "--tempo.digest does not support sponsored transactions"
        );
        if network.is_tempo() {
            return self.run_generic::<TempoNetwork>(config, signer, access_key, chain).await;
        }

        #[cfg(feature = "base")]
        if network.is_base() {
            super::validate_base_transaction_options(&self.tx)?;
            return self.run_generic::<Base>(config, signer, None, chain).await;
        }

        self.run_generic::<Ethereum>(config, signer, None, chain).await
    }

    async fn run_generic<N: Network>(
        self,
        config: Config,
        pre_resolved_signer: Option<WalletSigner>,
        pre_resolved_access_key: Option<TempoAccountsWallet>,
        chain: Option<Chain>,
    ) -> Result<()>
    where
        N::TxEnvelope: From<Signed<N::UnsignedTx>>,
        N::UnsignedTx: SignableTransaction<Signature>,
        N::TransactionRequest: FoundryTransactionBuilder<N>,
    {
        let Self {
            to,
            mut sig,
            mut args,
            command,
            mut tx,
            force,
            path,
            eth,
            raw_unsigned,
            tempo_digest,
            ethsign,
            signature,
        } = self;
        let has_session = tx.tempo.session_id()?.is_some();

        let print_sponsor_hash = tx.tempo.print_sponsor_hash;
        let sponsor_fee_payer = tx.tempo.sponsor;
        let expires_at = tx.tempo.resolve_expires();
        let tempo_sponsor =
            if print_sponsor_hash { None } else { tx.tempo.sponsor_config().await? };

        let blob_data = path.map(std::fs::read).transpose()?;

        let code = if let Some(MakeTxSubcommands::Create {
            code,
            sig: constructor_sig,
            args: constructor_args,
        }) = command
        {
            sig = constructor_sig;
            args = constructor_args;
            Some(code)
        } else {
            None
        };

        let provider = ProviderBuilder::<N>::from_config(&config)?.build()?;
        // The provider is not consulted for fee tokens in `--curl` mode.
        let fee_provider = (!config.eth_rpc_curl).then_some(&provider);

        // Populate `tx.tempo.nonce_key` from `--tempo.lane` before the options are cloned into
        // the builder.
        let resolved_lane = resolve_lane(&mut tx.tempo, &config.root)?;
        let lane = resolved_lane.as_ref();

        let is_create = code.is_some();
        let chain = get_chain(chain.or(config.chain), &provider).await?;
        let mut tx_builder = CastTxBuilder::for_chain(&provider, tx.clone(), &config, chain)
            .await?
            .with_to(to)
            .await?
            .with_code_sig_and_args(code, sig, args)
            .await?
            .with_blob_data(blob_data)?;
        let chain = tx_builder.chain();
        let (mut signer, access_key) = if has_session || pre_resolved_access_key.is_some() {
            tempo::resolve_session_or_wallet_signer(&tx.tempo, &eth.wallet, chain.id()).await?
        } else {
            (pre_resolved_signer, None)
        };
        // A configurable account sender is signed by its local owners, and a post-quantum sender by
        // its key. Unsigned and externally signed transactions take the sender as given, and
        // `--tempo.digest` resolves its owner quorum.
        let account_signer =
            if access_key.is_some() || raw_unsigned || ethsign || signature.is_some() {
                let mut options = tx.tempo.clone();
                if tempo_digest {
                    options.configurable.config = None;
                }
                tempo::ensure_no_account_signer(
                    &options,
                    "--raw-unsigned, --ethsign, --signature or a Tempo access key",
                )?;
                None
            } else {
                tempo::resolve_account_signer::<N>(&tx.tempo, &config, &eth.wallet, &mut signer)
                    .await?
            };
        if let Some(account) = &account_signer {
            if is_create {
                account.ensure_can_create()?;
            }
            account.prepare_request::<N>(tx_builder.tx_mut());
        }

        // If --tempo.print-sponsor-hash was passed, build the tx, print the hash, and exit.
        if print_sponsor_hash {
            // Resolve the actual sender because the sponsor hash commits to it. Tempo access-key
            // transactions must also be prepared before hashing so a pending authorization is
            // included in the digest.
            let (mut tx, from) = if let Some(access_key) = access_key {
                let Some((tx, prepared)) =
                    confirm_and_build_with_tempo_wallet(tx_builder, &access_key, force, None)
                        .await?
                else {
                    return Ok(());
                };
                (tx, prepared.account())
            } else if let Some(account) = &account_signer {
                let Some(tx) =
                    confirm_and_build(tx_builder, account.sender(), force, None, false).await?
                else {
                    return Ok(());
                };
                (tx, account.sender())
            } else {
                let signer = match signer {
                    Some(signer) => signer,
                    None => eth.wallet.signer().await?,
                };
                let Some(tx) = confirm_and_build(tx_builder, &signer, force, None, false).await?
                else {
                    return Ok(());
                };
                (tx, signer.address())
            };
            let hash = tempo::sponsor_hash(fee_provider, &mut tx, from, sponsor_fee_payer).await?;
            return print_scalar(format!("{hash:?}"));
        }

        tempo::print_expires(expires_at)?;

        if raw_unsigned {
            // Without a sender the nonce cannot be fetched.
            // See: <https://github.com/foundry-rs/foundry/issues/11110>
            if eth.wallet.from.is_none() && tx.nonce.is_none() {
                eyre::bail!(
                    "Missing required parameters for raw unsigned transaction. When --from is not provided, you must specify: --nonce"
                );
            }
            if tempo_sponsor.is_some() && eth.wallet.from.is_none() {
                eyre::bail!(
                    "--tempo.sponsor requires --from for --raw-unsigned because the sponsor digest commits to the sender"
                );
            }

            // Use zero address as placeholder for unsigned transactions
            let from = eth.wallet.from.unwrap_or(Address::ZERO);
            let digest_version = if tempo_digest {
                let (version, spec) = configurable_account::digest_context(&eth, from, &tx).await?;
                // A `0x05` signature only signs Tempo transactions.
                if tx_builder.tx_mut().nonce_key().is_none() {
                    tx_builder.tx_mut().set_nonce_key(U256::ZERO);
                }
                if let Some(spec) = spec {
                    tx_builder.tx_mut().set_configurable_account_simulation(spec);
                }
                Some(version)
            } else {
                None
            };
            let Some(mut tx) = confirm_and_build(tx_builder, from, force, lane, false).await?
            else {
                return Ok(());
            };
            tempo::apply_fee_payment::<N, _>(tempo_sponsor.as_ref(), fee_provider, &mut tx, from)
                .await?;
            let unsigned = tx.build_unsigned()?;
            let raw = hex::encode_prefixed(unsigned.encoded_for_signing());
            let Some(version) = digest_version else { return print_scalar(raw) };
            let digest = configurable_account_digest(unsigned.signature_hash(), from, version);
            if shell::is_json() {
                return print_json_success(json!({
                    "unsigned_tx": raw,
                    "digest": digest,
                    "account": from,
                    "version": version,
                }));
            }
            sh_status!("Owner digest: {digest}")?;
            sh_status!(
                "Each owner signs it with `cast wallet sign --no-hash {digest}`, adding `--p256` \
                 for a raw P-256 owner or `--key-type` for a post-quantum owner"
            )?;
            sh_println!("{raw}\t{digest}")?;
            return Ok(());
        }

        if let Some(signature) = signature {
            let signature = signature.normalized_s();
            let from = eth.wallet.from.expect("required by clap");
            let Some(mut tx) = confirm_and_build(tx_builder, from, force, lane, false).await?
            else {
                return Ok(());
            };
            tempo::apply_fee_payment::<N, _>(tempo_sponsor.as_ref(), fee_provider, &mut tx, from)
                .await?;

            let tx = tx.build_unsigned()?;
            let recovered = signature.recover_address_from_prehash(&tx.signature_hash())?;
            if recovered != from {
                eyre::bail!(
                    "The provided signature recovers to {recovered}, which does not match the specified sender {from}"
                );
            }

            let tx = N::TxEnvelope::from(tx.into_signed(signature));
            return print_scalar(hex::encode_prefixed(tx.encoded_2718()));
        }

        if ethsign {
            // Use "eth_signTransaction" to sign the transaction only works if the node/RPC has
            // unlocked accounts.
            let Some(mut tx) =
                confirm_and_build(tx_builder, config.sender, force, lane, true).await?
            else {
                return Ok(());
            };
            tempo::apply_fee_payment::<N, _>(
                tempo_sponsor.as_ref(),
                fee_provider,
                &mut tx,
                config.sender,
            )
            .await?;
            return print_scalar(provider.sign_transaction(tx).await?);
        }

        // Default to using the local signer.
        let signed_tx = if let Some(access_key) = access_key {
            let Some((mut tx, prepared)) =
                confirm_and_build_with_tempo_wallet(tx_builder, &access_key, force, lane).await?
            else {
                return Ok(());
            };
            tempo::apply_fee_payment::<N, _>(
                tempo_sponsor.as_ref(),
                fee_provider,
                &mut tx,
                prepared.account(),
            )
            .await?;
            tx.sign_with_tempo_wallet(&prepared).await?
        } else if let Some(account) = &account_signer {
            let from = account.sender();
            let Some(mut tx) = confirm_and_build(tx_builder, from, force, lane, false).await?
            else {
                return Ok(());
            };
            tempo::apply_fee_payment::<N, _>(tempo_sponsor.as_ref(), fee_provider, &mut tx, from)
                .await?;
            tx.sign_with_tempo_account(account).await?
        } else {
            let (signer, from) = tx::resolve_send_signer(signer, &eth).await?;
            let Some(mut tx) = confirm_and_build(tx_builder, &signer, force, lane, false).await?
            else {
                return Ok(());
            };
            tempo::apply_fee_payment::<N, _>(tempo_sponsor.as_ref(), fee_provider, &mut tx, from)
                .await?;
            tx.build(&EthereumWallet::new(signer)).await?.encoded_2718()
        };

        print_scalar(hex::encode_prefixed(signed_tx))
    }
}
