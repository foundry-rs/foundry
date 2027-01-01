use crate::{
    cmd::{
        auth::{confirm_and_build, confirm_and_build_with_tempo_wallet},
        confirm_continue,
        tip20::iso4217_warning_message,
    },
    tempo::{self, RelayFeeTokenGuard, SponsorRelayConnector},
    tx::{self, CastTxBuilder, CastTxSender, SendTxOpts, TxParams, apply_poll_interval},
};
use alloy_consensus::{SignableTransaction, Signed};
use alloy_ens::NameOrAddress;
use alloy_network::{
    Ethereum, EthereumWallet, Network, NetworkTransactionBuilder, TransactionBuilder,
};
use alloy_primitives::{Address, B256, hex};
use alloy_provider::{Provider, ProviderBuilder as AlloyProviderBuilder};
use alloy_signer::{Signature, Signer};
use clap::Parser;
use eyre::{Result, eyre};
use foundry_cli::{
    opts::TransactionOpts,
    utils::{LoadConfig, get_chain, resolve_lane},
};
use foundry_common::{
    FoundryTransactionBuilder,
    fmt::{UIfmt, UIfmtReceiptExt},
    provider::ProviderBuilder,
    tempo::{
        PATH_USD_ADDRESS, TempoAccountSigner, explain_access_key_error, maybe_print_fee_token,
        resolve_and_set_fee_token,
    },
};
use foundry_config::{Chain, Config};
use foundry_wallets::{WalletSigner, wallet_browser::signer::BrowserSigner};
use std::{path::PathBuf, str::FromStr};
use tempo_alloy::{TempoNetwork, accounts::TempoAccountsWallet};
use tempo_contracts::precompiles::{TIP20_FACTORY_ADDRESS, is_iso4217_currency};
use tempo_primitives::transaction::FEE_PAYER_SIGNATURE_MARKER;
use url::Url;

#[cfg(feature = "base")]
use base_common_network::Base;

/// CLI arguments for `cast send`.
#[derive(Debug, Parser)]
pub struct SendTxArgs {
    /// The destination of the transaction.
    ///
    /// If not provided, you must use cast send --create.
    #[arg(value_parser = NameOrAddress::from_str)]
    to: Option<NameOrAddress>,

    /// The signature of the function to call.
    sig: Option<String>,

    /// The arguments of the function to call.
    #[arg(allow_negative_numbers = true)]
    args: Vec<String>,

    /// Raw hex-encoded data for the transaction. Used instead of `SIG` and `ARGS`.
    #[arg(
        long,
        conflicts_with_all = &["sig", "args"]
    )]
    data: Option<String>,

    #[command(flatten)]
    send_tx: SendTxOpts,

    #[command(subcommand)]
    command: Option<SendTxSubcommands>,

    /// Send via `eth_sendTransaction` using the `--from` argument or $ETH_FROM as sender
    #[arg(long, requires = "from")]
    unlocked: bool,

    /// Skip confirmation prompts (e.g. non-ISO 4217 currency warnings).
    #[arg(long)]
    force: bool,

    /// Relative percentage to multiply the gas estimate by.
    #[arg(long, value_name = "PERCENT", help_heading = "Transaction options")]
    gas_estimate_multiplier: Option<u64>,

    #[command(flatten)]
    tx: TransactionOpts,

    /// The path of blob data to be sent.
    #[arg(
        long,
        value_name = "BLOB_DATA_PATH",
        conflicts_with = "legacy",
        requires = "blob",
        help_heading = "Transaction options"
    )]
    path: Option<PathBuf>,
}

#[derive(Debug, Parser)]
pub enum SendTxSubcommands {
    /// Use to deploy raw contract bytecode.
    #[command(name = "--create")]
    Create {
        /// The bytecode of the contract to deploy.
        code: String,

        /// The signature of the function to call.
        sig: Option<String>,

        /// The arguments of the function to call.
        #[arg(allow_negative_numbers = true)]
        args: Vec<String>,
    },
}

impl SendTxArgs {
    /// Creates a `cast send` invocation for pre-encoded contract calldata.
    pub(crate) fn contract_call(
        to: NameOrAddress,
        data: Vec<u8>,
        send_tx: SendTxOpts,
        tx: TxParams,
    ) -> Self {
        Self::calldata(to, hex::encode_prefixed(data), send_tx, tx.into_transaction_opts(), false)
    }

    /// Creates a `cast send` invocation for hex-encoded calldata.
    const fn calldata(
        to: NameOrAddress,
        data: String,
        send_tx: SendTxOpts,
        tx: TransactionOpts,
        force: bool,
    ) -> Self {
        Self {
            to: Some(to),
            sig: None,
            args: Vec::new(),
            data: Some(data),
            send_tx,
            command: None,
            unlocked: false,
            force,
            gas_estimate_multiplier: None,
            tx,
            path: None,
        }
    }

    pub async fn run(self) -> Result<()> {
        // Tempo rejects keychain transactions whose first call is a CREATE.
        eyre::ensure!(
            self.tx.tempo.configurable_access_key.is_none()
                || !matches!(self.command, Some(SendTxSubcommands::Create { .. })),
            "--tempo.configurable-access-key cannot deploy: Tempo access keys cannot sign CREATE"
        );
        if self.to.is_none() && matches!(self.command, Some(SendTxSubcommands::Create { .. })) {
            if !self.tx.auth.is_empty() {
                eyre::bail!(
                    "EIP-7702 transactions can't be CREATE transactions and require a destination address"
                );
            }
            if self.path.is_some() {
                eyre::bail!(
                    "EIP-4844 transactions can't be CREATE transactions and require a destination address"
                );
            }
        }

        let config = self.send_tx.eth.load_config()?;
        let (network, chain, signer, tempo_access_key) =
            tempo::resolve_transaction_network_and_signer_with_config(
                &self.tx.tempo,
                &self.send_tx.eth,
                &config,
            )
            .await?;
        let config = Some(config);

        if network.is_tempo() {
            return self
                .run_generic_inner::<TempoNetwork>(
                    config,
                    signer,
                    tempo_access_key,
                    None,
                    None,
                    chain,
                )
                .await;
        }

        #[cfg(feature = "base")]
        if network.is_base() {
            super::validate_base_transaction_options(&self.tx)?;
            return self.run_generic_inner::<Base>(config, signer, None, None, None, chain).await;
        }

        self.run_generic_inner::<Ethereum>(config, signer, None, None, None, chain).await
    }

    /// Sends hex-encoded calldata `data` to `to` from the Tempo account that `account` signs for,
    /// as `cast send` sends from one. The caller resolves `account`.
    pub(crate) async fn send_with_account_signer(
        to: Address,
        data: String,
        send_tx: SendTxOpts,
        tx: TransactionOpts,
        force: bool,
        account: TempoAccountSigner,
    ) -> Result<()> {
        Self::calldata(NameOrAddress::Address(to), data, send_tx, tx, force)
            .run_generic_inner::<TempoNetwork>(None, None, None, None, Some(account), None)
            .await
    }

    /// Runs a contract call with an already resolved browser signer and the caller's config, if
    /// it loaded one.
    pub(crate) async fn run_generic_with_browser<N: Network>(
        self,
        config: Option<Config>,
        browser: BrowserSigner<N>,
    ) -> Result<()>
    where
        N::TxEnvelope: From<Signed<N::UnsignedTx>>,
        N::UnsignedTx: SignableTransaction<Signature>,
        N::TransactionRequest: FoundryTransactionBuilder<N>,
        N::ReceiptResponse: UIfmt + UIfmtReceiptExt,
    {
        self.run_generic_inner::<N>(config, None, None, Some(browser), None, None).await
    }

    /// Sends the transaction with the caller's config, if it loaded one.
    pub(crate) async fn run_generic<N: Network>(
        self,
        config: Option<Config>,
        pre_resolved_signer: Option<WalletSigner>,
        access_key: Option<TempoAccountsWallet>,
    ) -> Result<()>
    where
        N::TxEnvelope: From<Signed<N::UnsignedTx>>,
        N::UnsignedTx: SignableTransaction<Signature>,
        N::TransactionRequest: FoundryTransactionBuilder<N>,
        N::ReceiptResponse: UIfmt + UIfmtReceiptExt,
    {
        self.run_generic_inner::<N>(config, pre_resolved_signer, access_key, None, None, None).await
    }

    /// Sends the transaction. `config` and `chain` are what the caller already loaded and resolved,
    /// which are otherwise loaded and read from the config or the RPC.
    async fn run_generic_inner<N: Network>(
        self,
        config: Option<Config>,
        mut pre_resolved_signer: Option<WalletSigner>,
        mut access_key: Option<TempoAccountsWallet>,
        pre_resolved_browser: Option<BrowserSigner<N>>,
        pre_resolved_account: Option<TempoAccountSigner>,
        chain: Option<Chain>,
    ) -> Result<()>
    where
        N::TxEnvelope: From<Signed<N::UnsignedTx>>,
        N::UnsignedTx: SignableTransaction<Signature>,
        N::TransactionRequest: FoundryTransactionBuilder<N>,
        N::ReceiptResponse: UIfmt + UIfmtReceiptExt,
    {
        let Self {
            to,
            mut sig,
            mut args,
            data,
            send_tx,
            mut tx,
            command,
            unlocked,
            force,
            gas_estimate_multiplier,
            path,
        } = self;

        let has_session = tx.tempo.session_id()?.is_some();
        if has_session && unlocked {
            eyre::bail!("--tempo.session/TEMPO_SESSION_ID cannot be combined with --unlocked");
        }
        tempo::ensure_session_not_browser(&tx.tempo, send_tx.browser.browser)?;
        let browser_wallet = send_tx.browser.browser || pre_resolved_browser.is_some();
        tx.tempo.ensure_browser_compatible(browser_wallet)?;

        let print_sponsor_hash = tx.tempo.print_sponsor_hash;
        let sponsor_url = tx.tempo.sponsor_url.clone();
        let sponsor_fee_payer = tx.tempo.sponsor;
        let expires_at =
            tx.tempo.resolve_expires().or_else(|| tx.tempo.default_sponsor_url_valid_before());
        let gas_limit_estimated = tx.gas_limit.is_none();
        let tempo_sponsor = if print_sponsor_hash || sponsor_url.is_some() {
            None
        } else {
            tx.tempo.sponsor_config().await?
        };

        let blob_data = path.map(std::fs::read).transpose()?;

        sig = data.or(sig);

        let code = if let Some(SendTxSubcommands::Create {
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

        // Validate ISO 4217 currency code for TIP20Factory createToken calls.
        if let Some(to_addr) = &to {
            let is_factory = match to_addr {
                NameOrAddress::Address(addr) => *addr == TIP20_FACTORY_ADDRESS,
                NameOrAddress::Name(name) => {
                    Address::from_str(name).ok() == Some(TIP20_FACTORY_ADDRESS)
                }
            };

            if !force
                && is_factory
                && let Some(sig_str) = &sig
                && sig_str.starts_with("createToken")
                && let Some(currency) = args.get(2)
                && !is_iso4217_currency(currency)
            {
                sh_warn!("{}", iso4217_warning_message(currency))?;
                if !confirm_continue()? {
                    return Ok(());
                }
            }
        }

        let config = match config {
            Some(config) => config,
            None => send_tx.eth.load_config()?,
        };
        let provider = ProviderBuilder::<N>::from_config(&config)?.build()?;
        // The provider is not consulted for fee tokens in `--curl` mode.
        let fee_provider = (!config.eth_rpc_curl).then_some(&provider);

        // An unsponsored sender's fee token is resolved while building the transaction, alongside
        // its nonce and fees, unless the request is only rendered as `curl`. A browser wallet
        // sends a standard EVM transaction, which pins no fee token.
        let build_resolves_fee_token =
            !config.eth_rpc_curl && !tx.tempo.is_sponsored() && !browser_wallet;

        let resolved_lane = resolve_lane(&mut tx.tempo, &config.root)?;
        let lane = resolved_lane.as_ref();

        let mut chain = chain.or(config.chain);
        if has_session || access_key.is_some() {
            let chain = *chain.insert(get_chain(chain, &provider).await?);
            access_key =
                tempo::resolve_session_or_wallet_signer(&tx.tempo, &send_tx.eth.wallet, chain.id())
                    .await?
                    .1;
        }

        let externally_signed = unlocked || browser_wallet;
        tempo::set_access_key_id(&mut tx.tempo, access_key.as_ref(), externally_signed)?;

        // A configurable account sender signs with its owners, and a post-quantum sender with its
        // key, which the RPC, a browser wallet or an access key cannot do.
        let (account_signer, chain) = if let Some(account) = pre_resolved_account {
            (Some(account), get_chain(chain, &provider).await?)
        } else if access_key.is_some() || externally_signed {
            tempo::ensure_no_account_signer(&tx.tempo, "--unlocked, --browser or an access key")?;
            (None, get_chain(chain, &provider).await?)
        } else {
            // Detection does not depend on the chain, so a chain that is not known yet is
            // requested at the same time.
            tokio::try_join!(
                tempo::resolve_account_signer::<N>(
                    &tx.tempo,
                    &config,
                    &send_tx.eth.wallet,
                    &mut pre_resolved_signer,
                ),
                get_chain(chain, &provider),
            )?
        };
        if let Some(account) = &account_signer
            && code.is_some()
        {
            account.ensure_can_create()?;
        }

        let mut builder = CastTxBuilder::for_chain(&provider, tx, &config, chain)
            .await?
            .with_gas_estimate_multiplier(gas_estimate_multiplier)
            .with_to(to)
            .await?
            .with_code_sig_and_args(code, sig, args)
            .await?
            .with_blob_data(blob_data)?;
        if build_resolves_fee_token {
            builder = builder.with_fee_token_resolution();
        }
        apply_poll_interval(&provider, send_tx.poll_interval, chain.id());
        if let Some(account) = &account_signer {
            account.prepare_request::<N>(builder.tx_mut());
        }

        // If --tempo.print-sponsor-hash was passed, build the tx, print the hash, and exit.
        if print_sponsor_hash {
            // The sponsor hash commits to the sender, so resolve the actual sender first.
            let (mut tx, from) = if let Some(ak) = &access_key {
                let Some((tx, prepared)) =
                    confirm_and_build_with_tempo_wallet(builder, ak, force, None).await?
                else {
                    return Ok(());
                };
                (tx, prepared.account())
            } else if let Some(account) = &account_signer {
                let Some(tx) =
                    confirm_and_build(builder, account.sender(), force, None, false).await?
                else {
                    return Ok(());
                };
                (tx, account.sender())
            } else {
                let signer = pre_resolved_signer.as_ref().ok_or_else(|| {
                    eyre!("--tempo.print-sponsor-hash requires a signer (e.g. --private-key)")
                })?;
                let Some(tx) = confirm_and_build(builder, signer, force, None, false).await? else {
                    return Ok(());
                };
                (tx, signer.address())
            };
            let hash = tempo::sponsor_hash(fee_provider, &mut tx, from, sponsor_fee_payer).await?;
            if foundry_common::shell::is_json() {
                sh_println!("{}", serde_json::json!({ "sponsor_hash": format!("{hash:?}") }))?;
            } else {
                sh_println!("{hash:?}")?;
            }
            return Ok(());
        }

        tempo::print_expires(expires_at)?;

        // Without a sponsor the fee token is resolved for the sender while building, or else while
        // sending.
        let send_opts = SendOptions::new(&send_tx, &config);
        let fee_send_opts = if build_resolves_fee_token {
            send_opts.with_resolved_fee_token()
        } else {
            send_opts.resolving_fee_token(tempo_sponsor.is_none(), &config)
        };

        // --sponsor-url is valid with local signers and Tempo access keys. Bail early rather than
        // silently ignoring it in signing paths that cannot produce a raw transaction locally.
        if let Some(url) = &sponsor_url {
            validate_sponsor_url(url)?;
            if unlocked {
                eyre::bail!("--sponsor-url cannot be combined with --unlocked");
            }
            if send_tx.browser.browser {
                eyre::bail!("--sponsor-url cannot be combined with --browser");
            }
        }

        // Launch a browser signer if one was not already resolved by the caller.
        let browser = if let Some(browser) = pre_resolved_browser {
            Some(browser)
        } else {
            send_tx.browser.run::<N>().await?
        };

        // Case 1:
        // Default to sending via eth_sendTransaction if the --unlocked flag is passed.
        // This should be the only way this RPC method is used as it requires a local node
        // or remote RPC with unlocked accounts.
        if unlocked && browser.is_none() {
            // Switch chain if the current chain id is not the one specified in the config.
            if let Some(config_chain) = config.chain {
                let config_chain_id = config_chain.id();
                if config_chain_id != provider.get_chain_id().await? {
                    sh_warn!("Switching to chain {}", config_chain)?;
                    provider
                        .raw_request::<_, ()>(
                            "wallet_switchEthereumChain".into(),
                            [serde_json::json!({
                                "chainId": format!("{config_chain_id:#x}"),
                            })],
                        )
                        .await?;
                }
            }

            let Some(mut tx_request) =
                confirm_and_build(builder, config.sender, force, lane, false).await?
            else {
                return Ok(());
            };
            tempo::maybe_attach_sponsor(
                tempo_sponsor.as_ref(),
                fee_provider,
                &mut tx_request,
                config.sender,
            )
            .await?;

            cast_send(provider, tx_request, &fee_send_opts).await?;
        // Case 2:
        // Browser wallet signs and sends the transaction in one step.
        } else if let Some(browser) = browser {
            let from = browser.address();
            let Some(mut tx_request) =
                confirm_and_build(builder.with_browser_wallet(), from, force, lane, false).await?
            else {
                return Ok(());
            };
            foundry_common::tempo::ensure_browser_request::<N>(&tx_request)?;
            if chain.id() != browser.chain_id() {
                sh_warn!("Switching browser wallet to chain {}", chain)?;
                browser.switch_chain(chain.id()).await?;
            }

            tx_request.prep_for_submission();
            let tx_hash = browser.send_transaction_via_browser(tx_request).await?;
            send_opts.print_tx_result(&provider, tx_hash).await?;
        // Case 3: Tempo access-key wallet.
        } else if let Some(ak) = access_key {
            let Some((mut tx_request, prepared)) =
                confirm_and_build_with_tempo_wallet(builder, &ak, force, lane).await?
            else {
                return Ok(());
            };
            tempo::maybe_attach_sponsor(
                tempo_sponsor.as_ref(),
                fee_provider,
                &mut tx_request,
                prepared.account(),
            )
            .await?;
            if let Some(sponsor_url) = sponsor_url.as_deref() {
                let (prepared, send_opts) = (&prepared, &send_opts);
                send_via_sponsor_relay(
                    &provider,
                    tx_request,
                    sponsor_url,
                    gas_limit_estimated,
                    gas_estimate_multiplier,
                    |relay, tx| async move {
                        let relay =
                            AlloyProviderBuilder::<_, _, N>::default().connect_with(&relay).await?;
                        cast_send_with_tempo_wallet(&relay, tx, prepared, send_opts).await
                    },
                )
                .await?;
            } else {
                cast_send_with_tempo_wallet(&provider, tx_request, &prepared, &fee_send_opts)
                    .await?;
            }
        // Case 4: a Tempo configurable account signed by its local owners, or a post-quantum key.
        } else if let Some(account) = account_signer {
            let from = account.sender();
            let Some(mut tx_request) = confirm_and_build(builder, from, force, lane, false).await?
            else {
                return Ok(());
            };
            if let Some(sponsor_url) = sponsor_url.as_deref() {
                let (account, send_opts) = (&account, &send_opts);
                send_via_sponsor_relay(
                    &provider,
                    tx_request,
                    sponsor_url,
                    gas_limit_estimated,
                    gas_estimate_multiplier,
                    |relay, tx| async move {
                        let relay =
                            AlloyProviderBuilder::<_, _, N>::default().connect_with(&relay).await?;
                        cast_send_with_account_signer(&relay, tx, account, send_opts).await
                    },
                )
                .await?;
            } else {
                tempo::maybe_attach_sponsor(
                    tempo_sponsor.as_ref(),
                    fee_provider,
                    &mut tx_request,
                    from,
                )
                .await?;
                cast_send_with_account_signer(&provider, tx_request, &account, &fee_send_opts)
                    .await?;
            }
        // Case 5: a local signer.
        // If we cannot successfully instantiate a local signer, then we will assume we don't have
        // enough information to sign and we must bail.
        } else {
            let (signer, from) = tx::resolve_send_signer(pre_resolved_signer, &send_tx.eth).await?;
            let Some(mut tx_request) =
                confirm_and_build(builder, &signer, force, lane, false).await?
            else {
                return Ok(());
            };
            if let Some(sponsor_url) = sponsor_url {
                // Sign locally, ask the sponsor service for a fee-payer signature, then submit the
                // fully-sponsored tx to the regular RPC.
                let (wallet, send_opts) = (&EthereumWallet::from(signer), &send_opts);
                send_via_sponsor_relay(
                    &provider,
                    tx_request,
                    &sponsor_url,
                    gas_limit_estimated,
                    gas_estimate_multiplier,
                    |relay, tx| async move {
                        let provider = AlloyProviderBuilder::<_, _, N>::default()
                            .wallet(wallet.clone())
                            .connect_with(&relay)
                            .await?;
                        cast_send(provider, tx, send_opts).await
                    },
                )
                .await?;
            } else {
                tempo::maybe_attach_sponsor(
                    tempo_sponsor.as_ref(),
                    fee_provider,
                    &mut tx_request,
                    from,
                )
                .await?;
                let provider = AlloyProviderBuilder::<_, _, N>::default()
                    .wallet(EthereumWallet::from(signer))
                    .connect_provider(&provider);
                cast_send(provider, tx_request, &fee_send_opts).await?;
            }
        }

        Ok(())
    }
}

/// How a transaction is submitted and its result reported.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SendOptions {
    /// Only print the transaction hash instead of waiting for the receipt.
    cast_async: bool,
    /// Submit with the synchronous RPC methods and print the returned receipt.
    sync: bool,
    confirmations: u64,
    timeout: u64,
    /// How the Tempo fee token is handled before sending.
    fee_token: FeeTokenMode,
}

/// How [`cast_send`] handles the Tempo fee token of a transaction before sending it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FeeTokenMode {
    /// Leave the fee token as built, e.g. when a sponsor already selected it, and print it
    /// without querying the provider.
    AsBuilt,
    /// Resolve a missing fee token for the sender, querying the provider for the stored fee token
    /// and its symbol.
    Resolve,
    /// Resolve a missing fee token for the sender without querying the provider, e.g. when the
    /// request is only rendered as `curl`.
    ResolveOffline,
    /// Leave the fee token that building resolved for the sender (see
    /// [`CastTxBuilder::with_fee_token_resolution`]), and print it, querying the provider for its
    /// symbol.
    Resolved,
}

impl FeeTokenMode {
    /// Whether the provider may be queried for the stored fee token and its symbol.
    const fn queries_provider(self) -> bool {
        matches!(self, Self::Resolve | Self::Resolved)
    }
}

impl SendOptions {
    /// Submission options from the CLI flags and config, without fee token resolution.
    pub(crate) fn new(send_tx: &SendTxOpts, config: &Config) -> Self {
        Self {
            cast_async: send_tx.cast_async,
            sync: send_tx.sync,
            confirmations: send_tx.confirmations,
            timeout: send_tx.timeout.unwrap_or(config.transaction_timeout),
            fee_token: FeeTokenMode::AsBuilt,
        }
    }

    /// Resolves the sender's fee token before sending when `resolve` is set, querying the RPC
    /// unless the request is only rendered as `curl`.
    pub(crate) const fn resolving_fee_token(self, resolve: bool, config: &Config) -> Self {
        let fee_token = if !resolve {
            FeeTokenMode::AsBuilt
        } else if config.eth_rpc_curl {
            FeeTokenMode::ResolveOffline
        } else {
            FeeTokenMode::Resolve
        };
        Self { fee_token, ..self }
    }

    /// Keeps the fee token that building resolved for the sender, see
    /// [`CastTxBuilder::with_fee_token_resolution`].
    pub(crate) const fn with_resolved_fee_token(self) -> Self {
        Self { fee_token: FeeTokenMode::Resolved, ..self }
    }

    /// Prints the hash of a submitted transaction, or its receipt unless `--async` was passed.
    pub(crate) async fn print_tx_result<N: Network, P: Provider<N>>(
        &self,
        provider: P,
        tx_hash: B256,
    ) -> Result<()>
    where
        N::TransactionRequest: FoundryTransactionBuilder<N>,
        N::ReceiptResponse: UIfmt + UIfmtReceiptExt,
    {
        CastTxSender::new(provider)
            .print_tx_result(tx_hash, self.cast_async, self.confirmations, self.timeout)
            .await
    }

    /// Prints a sync receipt, or the hash / polled receipt of a pending transaction.
    pub(crate) async fn print_send_result<N: Network, P: Provider<N>>(
        &self,
        provider: P,
        tx_hash: B256,
        receipt: Option<String>,
    ) -> Result<B256>
    where
        N::TransactionRequest: FoundryTransactionBuilder<N>,
        N::ReceiptResponse: UIfmt + UIfmtReceiptExt,
    {
        match receipt {
            Some(receipt) => sh_println!("{receipt}")?,
            None => self.print_tx_result(provider, tx_hash).await?,
        }
        Ok(tx_hash)
    }

    async fn resolve_and_print_fee_token<N: Network, P: Provider<N>>(
        &self,
        provider: &P,
        tx: &mut N::TransactionRequest,
    ) -> Result<()>
    where
        N::TransactionRequest: FoundryTransactionBuilder<N>,
    {
        let provider = self.fee_token.queries_provider().then_some(provider);
        match self.fee_token {
            FeeTokenMode::AsBuilt | FeeTokenMode::Resolved => {
                maybe_print_fee_token(provider, tx.fee_token()).await
            }
            FeeTokenMode::Resolve | FeeTokenMode::ResolveOffline => {
                tempo::resolve_and_print_fee_token(provider, tx, None).await
            }
        }
    }
}

/// Sends a transaction through `provider`, which signs it (a wallet-filled provider or an
/// unlocked RPC account).
pub(crate) async fn cast_send<N: Network, P: Provider<N>>(
    provider: P,
    mut tx: N::TransactionRequest,
    opts: &SendOptions,
) -> Result<B256>
where
    N::TransactionRequest: FoundryTransactionBuilder<N>,
    N::ReceiptResponse: UIfmt + UIfmtReceiptExt,
{
    opts.resolve_and_print_fee_token(&provider, &mut tx).await?;
    let (tx_hash, receipt) = if opts.sync {
        // JSON envelope not supported: N::ReceiptResponse is generic over Display but not
        // Serialize; adding Serialize would ripple across all network-generic callers.
        let (tx_hash, receipt) = CastTxSender::new(&provider).send_sync(tx).await?;
        (tx_hash, Some(receipt))
    } else {
        (*CastTxSender::new(&provider).send(tx).await?.tx_hash(), None)
    };
    opts.print_send_result(provider, tx_hash, receipt).await
}

/// Sends a raw transaction using the RPC method selected by `sync`.
pub(crate) async fn cast_send_raw<N: Network, P: Provider<N>>(
    provider: &P,
    raw_tx: &[u8],
    sync: bool,
) -> Result<(B256, Option<String>)>
where
    N::TransactionRequest: FoundryTransactionBuilder<N>,
    N::ReceiptResponse: UIfmt + UIfmtReceiptExt,
{
    if sync {
        let (tx_hash, receipt) = CastTxSender::new(provider).send_raw_sync(raw_tx).await?;
        Ok((tx_hash, Some(receipt)))
    } else {
        Ok((*provider.send_raw_transaction(raw_tx).await?.tx_hash(), None))
    }
}

/// Signs a prepared transaction with a Tempo wallet and sends it as a raw transaction.
pub(crate) async fn cast_send_with_tempo_wallet<N: Network, P: Provider<N>>(
    provider: &P,
    mut tx: N::TransactionRequest,
    wallet: &TempoAccountsWallet,
    opts: &SendOptions,
) -> Result<B256>
where
    N::TransactionRequest: FoundryTransactionBuilder<N>,
    N::ReceiptResponse: UIfmt + UIfmtReceiptExt,
{
    opts.resolve_and_print_fee_token(provider, &mut tx).await?;
    let raw_tx = tx.sign_with_tempo_wallet(wallet).await?;
    let (tx_hash, receipt) =
        cast_send_raw(provider, &raw_tx, opts.sync).await.map_err(explain_access_key_error)?;
    opts.print_send_result(provider, tx_hash, receipt).await
}

/// Signs a prepared transaction as a Tempo configurable account or with a post-quantum key and
/// sends it as a raw transaction.
pub(crate) async fn cast_send_with_account_signer<N: Network, P: Provider<N>>(
    provider: &P,
    mut tx: N::TransactionRequest,
    account: &TempoAccountSigner,
    opts: &SendOptions,
) -> Result<B256>
where
    N::TransactionRequest: FoundryTransactionBuilder<N>,
    N::ReceiptResponse: UIfmt + UIfmtReceiptExt,
{
    opts.resolve_and_print_fee_token(provider, &mut tx).await?;
    let access_key = tx.key_id().is_some();
    let raw_tx = tx.sign_with_tempo_account(account).await?;
    let (tx_hash, receipt) = cast_send_raw(provider, &raw_tx, opts.sync)
        .await
        .map_err(|err| if access_key { explain_access_key_error(err) } else { err })?;
    opts.print_send_result(provider, tx_hash, receipt).await
}

/// Sends `tx` with `send`, which signs it and submits it through the sponsor relay connector it
/// is given. The relay at `sponsor_url` adds its fee payer signature and selects the fee token, so
/// `send` must not resolve one.
///
/// When `gas_limit_estimated`, the gas limit of `tx` was estimated for its fee token, or the
/// sender's when it names none, and the relay must sign with that token: otherwise the transaction
/// is not broadcast but estimated for the relay's token with `gas_estimate_multiplier` and sent
/// again, and a relay that then changes its token fails the send.
async fn send_via_sponsor_relay<N, P, F, Fut>(
    provider: &P,
    mut tx: N::TransactionRequest,
    sponsor_url: &str,
    gas_limit_estimated: bool,
    gas_estimate_multiplier: Option<u64>,
    mut send: F,
) -> Result<()>
where
    N: Network,
    P: Provider<N>,
    N::TransactionRequest: FoundryTransactionBuilder<N>,
    F: FnMut(SponsorRelayConnector, N::TransactionRequest) -> Fut,
    Fut: Future<Output = Result<B256>>,
{
    let mut guard = if gas_limit_estimated {
        // Without a fee token the node estimated with the sender's, and PathUSD for an unpriced
        // request without a preference.
        let estimated = match tx.fee_token() {
            Some(fee_token) => fee_token,
            None => resolve_and_set_fee_token(Some(provider), &mut tx.clone(), tx.from())
                .await?
                .unwrap_or(PATH_USD_ADDRESS),
        };
        Some(RelayFeeTokenGuard::new(estimated))
    } else {
        None
    };
    let mut estimated_again = false;
    loop {
        let mut sponsored = tx.clone();
        sponsored.set_fee_payer_signature(FEE_PAYER_SIGNATURE_MARKER);
        let relay = tempo::sponsor_relay_connector(provider, sponsor_url, guard.clone())?;
        let Err(err) = send(relay, sponsored).await else { return Ok(()) };
        let Some((estimated, relay_fee_token)) =
            guard.as_ref().and_then(|guard| Some((guard.estimated(), guard.refused_fee_token()?)))
        else {
            return Err(err);
        };
        let Some(fee_token) = relay_fee_token.filter(|_| !estimated_again) else {
            eyre::bail!(
                "the sponsor relay at {sponsor_url} signed with fee token {} after the gas was \
                 estimated for {estimated}; pass --gas-limit to send it anyway",
                relay_fee_token.map_or_else(|| "none".to_string(), |token| token.to_string())
            );
        };
        sh_status!("The sponsor relay pays with fee token {fee_token}; estimating gas for it")?;
        tx.set_fee_token(fee_token);
        tx.reset_gas_limit();
        let gas_limit =
            tx::estimate_sponsored_gas_limit(provider, tx.clone(), gas_estimate_multiplier).await?;
        tx.set_gas_limit(gas_limit);
        guard = Some(RelayFeeTokenGuard::new(fee_token));
        estimated_again = true;
    }
}

/// Validates that a sponsor URL uses https:// (localhost/127.0.0.1 may use http://).
pub(crate) fn validate_sponsor_url(raw: &str) -> Result<()> {
    let url = Url::parse(raw)
        .map_err(|e| eyre::eyre!("--sponsor-url is not a valid URL ({raw}): {e}"))?;
    match url.scheme() {
        "https" => Ok(()),
        "http" if matches!(url.host_str(), Some("localhost" | "127.0.0.1")) => Ok(()),
        "http" => eyre::bail!(
            "--sponsor-url must use https:// for non-local endpoints (got {raw}). \
             The sponsor relay is a trusted third party; use an encrypted channel."
        ),
        _ => eyre::bail!(
            "--sponsor-url must start with https:// (got {raw}). \
             The sponsor relay is a trusted third party; use an encrypted channel."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_json_rpc::{RequestPacket, ResponsePacket};
    use alloy_provider::mock::Asserter;
    use alloy_rpc_client::RpcClient;
    use alloy_rpc_types::TransactionRequest;
    use alloy_transport::{TransportError, TransportFut, mock::MockTransport};
    use foundry_wallets::utils::create_local_signer;
    use std::{
        sync::{Arc, Mutex},
        task::{Context, Poll},
    };
    use tempo_alloy::rpc::TempoTransactionRequest;
    use tower::Service;

    #[derive(Clone)]
    struct RecordingTransport {
        inner: MockTransport,
        methods: Arc<Mutex<Vec<String>>>,
    }

    impl Service<RequestPacket> for RecordingTransport {
        type Response = ResponsePacket;
        type Error = TransportError;
        type Future = TransportFut<'static>;

        fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            self.inner.poll_ready(cx)
        }

        fn call(&mut self, req: RequestPacket) -> Self::Future {
            if let RequestPacket::Single(req) = &req {
                self.methods.lock().unwrap().push(req.method().to_string());
            }
            self.inner.call(req)
        }
    }

    #[test]
    fn test_validate_sponsor_url() {
        // accepted
        assert!(validate_sponsor_url("https://sponsor.tempo.xyz/tp_abc").is_ok());
        assert!(validate_sponsor_url("http://localhost:8545").is_ok());
        assert!(validate_sponsor_url("http://127.0.0.1:8545").is_ok());

        // rejected
        assert!(validate_sponsor_url("http://sponsor.tempo.xyz").is_err());
        assert!(validate_sponsor_url("not-a-url").is_err());
        // bypass attempts that fooled the old starts_with check
        assert!(validate_sponsor_url("http://localhost.evil.com").is_err());
        assert!(validate_sponsor_url("http://127.0.0.1.evil.com").is_err());
    }

    #[tokio::test]
    async fn tempo_wallet_sync_send_uses_sync_rpc_method() {
        let asserter = Asserter::new();
        let tx_hash = B256::repeat_byte(0x11);
        asserter.push_success(&serde_json::json!({
            "type": "0x76",
            "status": "0x1",
            "cumulativeGasUsed": "0x5208",
            "logs": [],
            "logsBloom": format!("0x{}", "00".repeat(256)),
            "transactionHash": tx_hash,
            "transactionIndex": "0x0",
            "blockHash": B256::repeat_byte(0x22),
            "blockNumber": "0x1",
            "gasUsed": "0x5208",
            "effectiveGasPrice": "0x1",
            "from": Address::ZERO,
            "to": Address::ZERO,
            "contractAddress": null,
            "feeToken": Address::repeat_byte(0x55),
            "feePayer": Address::ZERO,
        }));
        let methods = Arc::new(Mutex::new(Vec::new()));
        let transport =
            RecordingTransport { inner: MockTransport::new(asserter), methods: methods.clone() };
        let provider = AlloyProviderBuilder::new_with_network::<TempoNetwork>()
            .connect_client(RpcClient::new(transport, true));
        let root = Address::repeat_byte(0x33);
        let access_key = create_local_signer(
            "0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d",
        )
        .unwrap();
        let wallet =
            TempoAccountsWallet::from_secp256k1(root, access_key, None).with_chain_id(4217);
        let tx = TempoTransactionRequest {
            inner: TransactionRequest {
                to: Some(Address::repeat_byte(0x44).into()),
                nonce: Some(0),
                gas: Some(100_000),
                max_fee_per_gas: Some(1),
                max_priority_fee_per_gas: Some(1),
                chain_id: Some(4217),
                ..Default::default()
            },
            ..Default::default()
        };

        let opts = SendOptions {
            cast_async: false,
            sync: true,
            confirmations: 1,
            timeout: 1,
            fee_token: FeeTokenMode::AsBuilt,
        };
        let actual_hash = cast_send_with_tempo_wallet(&provider, tx, &wallet, &opts).await.unwrap();

        assert_eq!(actual_hash, tx_hash);
        assert_eq!(methods.lock().unwrap().as_slice(), ["eth_sendRawTransactionSync"]);
    }
}
