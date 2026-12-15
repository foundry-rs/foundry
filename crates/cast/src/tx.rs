use crate::traces::identifier::SignaturesIdentifier;
use alloy_consensus::{SidecarBuilder, SimpleCoder};
use alloy_dyn_abi::ErrorExt;
use alloy_ens::NameOrAddress;
use alloy_json_abi::Function;
use alloy_network::{Network, ReceiptResponse, TransactionBuilder};
use alloy_primitives::{Address, B256, Bytes, TxHash, TxKind, U64, U256, hex};
use alloy_provider::{PendingTransactionBuilder, Provider};
use alloy_rpc_types::{AccessList, Authorization, TransactionInputKind};
use alloy_signer::Signer;
use alloy_transport::TransportError;
use clap::{Args, builder::RangedU64ValueParser};
use eyre::{Result, WrapErr};
use foundry_cli::{
    opts::{CliAuthorizationList, EthereumOpts, TempoOpts, TransactionOpts},
    utils::{
        self, apply_gas_estimate_multiplier, gas_cap_hardfork, parse_ether_value,
        parse_function_args, parse_uint,
    },
};
use foundry_common::{
    FoundryTransactionBuilder, TransactionReceiptWithRevertReason,
    fmt::*,
    get_pretty_receipt_w_reason_attr,
    provider::{
        fee::{estimate_eip1559_fees, resolve_broadcast_eip1559_fees},
        set_chain_poll_interval,
    },
    shell,
    tempo::{
        ensure_expiring_nonce_discriminator_active, estimate_sponsored_gas,
        explain_fee_allowance_error, inferred_fee_token, is_tempo_hardfork_active, lane_nonce,
        resolve_and_set_fee_token,
    },
};
use foundry_config::{Chain, Config, Eip1559FeeEstimatePreset};
use foundry_evm::decode::RevertDecoder;
use foundry_wallets::{BrowserWalletOpts, WalletOpts, WalletSigner};
use itertools::Itertools;
use std::{fmt::Write, marker::PhantomData, str::FromStr, sync::Mutex, time::Duration};
use tempo_alloy::{accounts::TempoAccountsWallet, chainspec::hardfork::TempoHardfork};
use tempo_primitives::transaction::TEMPO_EXPIRING_NONCE_KEY;

#[derive(Debug, Clone, Args)]
pub struct SendTxOpts {
    /// Only print the transaction hash and exit immediately.
    #[arg(id = "async", long = "async", alias = "cast-async", env = "CAST_ASYNC")]
    pub cast_async: bool,

    /// Wait for transaction receipt synchronously instead of polling.
    /// Note: uses `eth_sendTransactionSync` or `eth_sendRawTransactionSync`, which may not be
    /// supported by all clients.
    #[arg(long, conflicts_with = "async")]
    pub sync: bool,

    /// The number of confirmations until the receipt is fetched.
    #[arg(long, default_value = "1")]
    pub confirmations: u64,

    /// Timeout for sending the transaction.
    #[arg(long, env = "ETH_TIMEOUT")]
    pub timeout: Option<u64>,

    /// Polling interval for transaction receipts (in seconds).
    #[arg(long, alias = "poll-interval", env = "ETH_POLL_INTERVAL", value_parser = poll_interval_parser())]
    pub poll_interval: Option<u64>,

    /// Ethereum options
    #[command(flatten)]
    pub eth: EthereumOpts,

    /// Browser wallet options
    #[command(flatten)]
    pub browser: BrowserWalletOpts,
}

/// Alloy stores the interval in milliseconds and Tokio requires a nonzero period.
pub(crate) fn poll_interval_parser() -> RangedU64ValueParser {
    RangedU64ValueParser::new().range(1..=u64::MAX / 1_000)
}

/// Sets a provider's receipt polling to `--poll-interval` (in seconds) when one was given, and
/// otherwise to the block time of `chain_id`.
pub(crate) fn apply_poll_interval<N: Network>(
    provider: &impl Provider<N>,
    interval: Option<u64>,
    chain_id: u64,
) {
    match interval {
        Some(interval) => provider.client().set_poll_interval(Duration::from_secs(interval)),
        None => set_chain_poll_interval(provider, chain_id),
    }
}

/// Transaction options shared across cast commands that submit on-chain transactions.
#[derive(Debug, Clone, Args)]
#[command(next_help_heading = "Transaction options")]
pub struct TxParams {
    /// Gas limit for the transaction.
    #[arg(long, env = "ETH_GAS_LIMIT", value_parser = parse_uint::<U256>)]
    pub gas_limit: Option<U256>,

    /// Gas price for legacy transactions, or max fee per gas for EIP1559 transactions, either
    /// specified in wei, or as a string with a unit type.
    ///
    /// Examples: 1ether, 10gwei, 0.01ether
    #[arg(
        long,
        env = "ETH_GAS_PRICE",
        value_parser = parse_ether_value,
        value_name = "PRICE"
    )]
    pub gas_price: Option<U256>,

    /// Max priority fee per gas for EIP1559 transactions.
    #[arg(
        long,
        env = "ETH_PRIORITY_GAS_PRICE",
        value_parser = parse_ether_value,
        value_name = "PRICE"
    )]
    pub priority_gas_price: Option<U256>,

    /// Nonce for the transaction.
    #[arg(long, value_parser = parse_uint::<U64>)]
    pub nonce: Option<U64>,

    #[command(flatten)]
    pub tempo: TempoOpts,
}

impl TxParams {
    pub(crate) fn apply<N: Network>(&self, tx: &mut N::TransactionRequest, legacy: bool)
    where
        N::TransactionRequest: FoundryTransactionBuilder<N>,
    {
        self.clone().into_transaction_opts().apply::<N>(tx, legacy);
    }

    /// Converts the shared compact transaction options into the full `cast send` options.
    pub(crate) fn into_transaction_opts(self) -> TransactionOpts {
        TransactionOpts {
            gas_limit: self.gas_limit,
            gas_price: self.gas_price,
            priority_gas_price: self.priority_gas_price,
            value: None,
            nonce: self.nonce,
            legacy: false,
            blob: false,
            eip4844: false,
            blob_gas_price: None,
            auth: Vec::new(),
            access_list: None,
            tempo: self.tempo,
        }
    }
}

/// Different sender kinds used by [`CastTxBuilder`].
pub enum SenderKind<'a> {
    /// An address without signer. Used for read-only calls and transactions sent through unlocked
    /// accounts.
    Address(Address),
    /// A reference to a signer.
    Signer(&'a WalletSigner),
    /// An owned signer.
    OwnedSigner(Box<WalletSigner>),
}

impl SenderKind<'_> {
    /// Resolves the name to an Ethereum Address.
    pub fn address(&self) -> Address {
        match self {
            Self::Address(addr) => *addr,
            Self::Signer(signer) => signer.address(),
            Self::OwnedSigner(signer) => signer.address(),
        }
    }

    /// Resolves the sender from the wallet options.
    ///
    /// Returns `from` when set, unless a Tempo access key is set or an address-based authorization
    /// needs a signer. Otherwise returns the configured signer (or Tempo wallet account), falling
    /// back to the zero address.
    pub async fn from_wallet_opts(
        opts: WalletOpts,
        authorizations: &[CliAuthorizationList],
    ) -> Result<Self> {
        Ok(Self::from_wallet_opts_with_access_key(opts, authorizations).await?.0)
    }

    /// [`Self::from_wallet_opts`], also returning the Tempo access key that signs for the sender
    /// when the wallet options select one.
    pub async fn from_wallet_opts_with_access_key(
        mut opts: WalletOpts,
        authorizations: &[CliAuthorizationList],
    ) -> Result<(Self, Option<TempoAccountsWallet>)> {
        let from = opts.from.take();
        if let Some(from) = from
            && opts.tempo_access_key.is_none()
            && !authorizations.iter().any(|auth| matches!(auth, CliAuthorizationList::Address(_)))
        {
            return Ok((from.into(), None));
        }
        let (signer, tempo_wallet) = foundry_common::tempo::maybe_signer(&opts, None).await?;
        Ok(if let Some(signer) = signer {
            (signer.into(), None)
        } else if let Some(tempo_wallet) = tempo_wallet {
            (tempo_wallet.account().into(), Some(tempo_wallet))
        } else {
            (from.unwrap_or_default().into(), None)
        })
    }

    /// Returns the signer if available.
    pub fn as_signer(&self) -> Option<&WalletSigner> {
        match self {
            Self::Signer(signer) => Some(signer),
            Self::OwnedSigner(signer) => Some(signer.as_ref()),
            Self::Address(_) => None,
        }
    }
}

impl From<Address> for SenderKind<'_> {
    fn from(addr: Address) -> Self {
        Self::Address(addr)
    }
}

impl<'a> From<&'a WalletSigner> for SenderKind<'a> {
    fn from(signer: &'a WalletSigner) -> Self {
        Self::Signer(signer)
    }
}

impl From<WalletSigner> for SenderKind<'_> {
    fn from(signer: WalletSigner) -> Self {
        Self::OwnedSigner(Box::new(signer))
    }
}

/// Resolves the sender of a read-only request: the browser wallet address when `--browser` is
/// set, otherwise the wallet options. Also returns whether the browser wallet was used, and the
/// Tempo access key of a session or the wallet options that signs for the sender.
pub(crate) async fn read_only_sender<N: Network>(
    browser: &BrowserWalletOpts,
    wallet: WalletOpts,
    tx: &TransactionOpts,
    chain_id: u64,
) -> Result<(SenderKind<'static>, bool, Option<TempoAccountsWallet>)> {
    crate::tempo::ensure_session_not_browser(&tx.tempo, browser.browser)?;
    if let Some(session) = tx.tempo.session_signer_for_wallet(&wallet, chain_id)? {
        crate::tempo::ensure_no_configurable_account(&tx.tempo, "a Tempo session")?;
        return Ok((session.access_key.account().into(), false, Some(session.access_key)));
    }

    Ok(match browser.run::<N>().await? {
        Some(browser) => (browser.address().into(), true, None),
        None => {
            let (sender, access_key) =
                SenderKind::from_wallet_opts_with_access_key(wallet, &tx.auth).await?;
            (sender, false, access_key.map(|access_key| access_key.with_chain_id(chain_id)))
        }
    })
}

/// Validates that `sender` can resolve every EIP-7702 authorization.
pub(crate) fn validate_authorizations(
    authorizations: &[CliAuthorizationList],
    sender: &SenderKind<'_>,
) -> Result<()> {
    let address_auth_count = authorizations
        .iter()
        .filter(|auth| matches!(auth, CliAuthorizationList::Address(_)))
        .count();
    if address_auth_count > 1 {
        eyre::bail!(
            "Multiple address-based authorizations provided. Only one address can be specified; \
             use pre-signed authorizations (hex-encoded) for multiple authorizations."
        );
    }
    if address_auth_count == 1 && sender.as_signer().is_none() {
        eyre::bail!(
            "No signer available to sign authorization. \
             Provide a pre-signed authorization (hex-encoded) instead."
        );
    }

    Ok(())
}

/// Resolves the sending signer, falling back to the wallet options, and validates it against an
/// explicit `--from`.
pub(crate) async fn resolve_send_signer(
    pre_resolved: Option<WalletSigner>,
    eth: &EthereumOpts,
) -> Result<(WalletSigner, Address)> {
    let signer = match pre_resolved {
        Some(signer) => signer,
        None => eth.wallet.signer().await?,
    };
    let from = signer.address();
    validate_from_address(eth.wallet.from, from)?;
    Ok((signer, from))
}

/// Prevents a misconfigured hwlib from sending a transaction that defies user-specified --from
pub fn validate_from_address(
    specified_from: Option<Address>,
    signer_address: Address,
) -> Result<()> {
    if let Some(specified_from) = specified_from
        && specified_from != signer_address
    {
        eyre::bail!(
                "\
The specified sender via CLI/env vars does not match the sender configured via
the hardware wallet's HD Path.
Please use the `--hd-path <PATH>` parameter to specify the BIP32 Path which
corresponds to the sender, or let foundry automatically detect it by not specifying any sender address."
            );
    }
    Ok(())
}

/// Initial state.
#[derive(Debug)]
pub struct InitState;

/// State with known [TxKind].
#[derive(Debug)]
pub struct ToState {
    to: Option<Address>,
}

/// State with known input for the transaction.
#[derive(Debug)]
pub struct InputState {
    kind: TxKind,
    input: Vec<u8>,
    func: Option<Function>,
}

pub struct CastTxSender<N, P> {
    provider: P,
    _phantom: PhantomData<N>,
}

impl<N: Network, P: Provider<N>> CastTxSender<N, P>
where
    N::TransactionRequest: FoundryTransactionBuilder<N>,
    N::ReceiptResponse: UIfmt + UIfmtReceiptExt,
{
    /// Creates a new Cast instance responsible for sending transactions.
    pub const fn new(provider: P) -> Self {
        Self { provider, _phantom: PhantomData }
    }

    /// Sends a transaction and waits for receipt synchronously
    pub async fn send_sync(&self, tx: N::TransactionRequest) -> Result<(B256, String)> {
        let receipt = self.provider.send_transaction_sync(tx).await?;
        self.finish(receipt, None).await
    }

    /// Sends a transaction and returns the pending transaction handle.
    pub async fn send(&self, tx: N::TransactionRequest) -> Result<PendingTransactionBuilder<N>> {
        Ok(self.provider.send_transaction(tx).await?)
    }

    /// Sends a raw RLP-encoded transaction and waits for its receipt synchronously.
    pub async fn send_raw_sync(&self, raw_tx: &[u8]) -> Result<(B256, String)> {
        let receipt = self.provider.send_raw_transaction_sync(raw_tx).await?;
        self.finish(receipt, None).await
    }

    /// Prints the transaction hash (if async) or waits for the receipt and prints it.
    ///
    /// This is the shared "output" path used by both the normal send flow and the browser wallet
    /// flow (which sends the transaction out-of-band and only has a tx hash).
    pub async fn print_tx_result(
        &self,
        tx_hash: B256,
        cast_async: bool,
        confs: u64,
        timeout: u64,
    ) -> Result<()> {
        if cast_async {
            sh_println!("{tx_hash:#x}")?;
        } else {
            let receipt = self.sent_tx_receipt(tx_hash, confs, timeout).await?;
            sh_println!("{receipt}")?;
        }
        Ok(())
    }

    /// Waits for the receipt of a transaction that was already sent, and formats it.
    ///
    /// On failure the error names the hash, so that the transaction can be looked up instead of
    /// sent again.
    pub async fn sent_tx_receipt(&self, tx_hash: B256, confs: u64, timeout: u64) -> Result<String> {
        self.receipt(format!("{tx_hash:#x}"), None, confs, Some(timeout), false)
            .await
            .wrap_err_with(|| {
                format!("transaction {tx_hash:#x} was sent, but waiting for its receipt failed")
            })
    }

    /// Fetches the receipt of `tx_hash`, polling for it unless `cast_async` is set, and formats
    /// it (or the requested `field`).
    pub async fn receipt(
        &self,
        tx_hash: String,
        field: Option<String>,
        confs: u64,
        timeout: Option<u64>,
        cast_async: bool,
    ) -> Result<String> {
        let tx_hash = TxHash::from_str(&tx_hash).wrap_err("invalid tx hash")?;
        let receipt = match self.provider.get_transaction_receipt(tx_hash).await? {
            Some(receipt) if cast_async || confs <= 1 => receipt,
            Some(_) => self.confirm_mined(tx_hash, confs, timeout).await?,
            None if cast_async => eyre::bail!("tx not found: {tx_hash:?}"),
            None => self.pending_receipt(tx_hash, confs, timeout).await?,
        };
        Ok(self.finish(receipt, field).await?.1)
    }

    /// Waits for a pending transaction to be mined and confirmed `confs` times.
    async fn pending_receipt(
        &self,
        tx_hash: TxHash,
        confs: u64,
        timeout: Option<u64>,
    ) -> Result<N::ReceiptResponse> {
        Ok(PendingTransactionBuilder::<N>::new(self.provider.root().clone(), tx_hash)
            .with_required_confirmations(confs)
            .with_timeout(timeout.map(Duration::from_secs))
            .get_receipt()
            .await?)
    }

    /// Waits until an already-mined transaction has `confs` confirmations.
    ///
    /// The pending transaction watcher only sees blocks mined after it starts, so it cannot
    /// confirm a transaction that is already mined: this polls the chain head and receipt
    /// instead. A reorg may move the transaction to an earlier or later block, or remove it.
    /// Its current inclusion must have enough confirmations, within the same timeout.
    async fn confirm_mined(
        &self,
        tx_hash: TxHash,
        confs: u64,
        timeout: Option<u64>,
    ) -> Result<N::ReceiptResponse> {
        let confirm = async {
            let mut poll = tokio::time::interval(self.provider.client().poll_interval());
            loop {
                poll.tick().await;
                let head = self.provider.get_block_number().await?;
                if let Some(receipt) = self.provider.get_transaction_receipt(tx_hash).await?
                    && let Some(mined) = receipt.block_number()
                    && head >= mined.saturating_add(confs - 1)
                {
                    break Ok(receipt);
                }
            }
        };
        match timeout {
            Some(timeout) => tokio::time::timeout(Duration::from_secs(timeout), confirm)
                .await
                .map_err(|_| eyre::eyre!("transaction was not confirmed within the timeout"))?,
            None => confirm.await,
        }
    }

    /// Attaches the revert reason (best effort) and formats the receipt.
    async fn finish(
        &self,
        receipt: N::ReceiptResponse,
        field: Option<String>,
    ) -> Result<(B256, String)> {
        let mut receipt = TransactionReceiptWithRevertReason::<N> { receipt, revert_reason: None };
        let tx_hash = receipt.receipt.transaction_hash();
        let _ = receipt.update_revert_reason(&self.provider).await;
        let formatted = if let Some(field) = field {
            get_pretty_receipt_w_reason_attr(&receipt, &field)
                .ok_or_else(|| eyre::eyre!("invalid receipt field: {field}"))?
        } else if shell::is_json() {
            // to_value first to sort json object keys
            serde_json::to_value(&receipt)?.to_string()
        } else {
            receipt.pretty()
        };
        Ok((tx_hash, formatted))
    }
}

/// Builder type constructing generic TransactionRequest from cast send/mktx inputs.
///
/// It is implemented as a stateful builder with expected state transition of [InitState] ->
/// [ToState] -> [InputState].
#[derive(Debug)]
pub struct CastTxBuilder<N: Network, P, S> {
    inner: TxBuilderInner<N, P>,
    state: S,
}

/// The state-independent part of [`CastTxBuilder`].
#[derive(Debug)]
struct TxBuilderInner<N: Network, P> {
    provider: P,
    tx: N::TransactionRequest,
    /// Whether the transaction should be sent as a legacy transaction.
    legacy: bool,
    blob: bool,
    /// Whether the blob transaction should use EIP-4844 (legacy) format instead of EIP-7594.
    eip4844: bool,
    /// Whether to fill gas, fees and nonce. Set to `false` for read-only calls
    /// (eth_call, eth_estimateGas, eth_createAccessList).
    fill: bool,
    /// Whether the filled transaction will be submitted through a browser wallet.
    browser: bool,
    /// The preset used when estimating EIP-1559 fees.
    eip1559_fee_estimate: Eip1559FeeEstimatePreset,
    /// Optional percentage applied to provider gas estimates.
    gas_estimate_multiplier: Option<u64>,
    /// Whether a Tempo fee payer will sponsor the transaction.
    sponsored: bool,
    /// The Tempo fee payer sponsoring the transaction, whose fee token the gas estimate runs with.
    /// `None` when it is not known, or the RPC must not be queried for it.
    sponsor: Option<Address>,
    /// Whether to resolve the sender's Tempo fee token while filling, see
    /// [`CastTxBuilder::with_fee_token_resolution`].
    resolve_fee_token: bool,
    auth: Vec<CliAuthorizationList>,
    chain: Chain,
    etherscan_api_key: Option<String>,
    etherscan_api_url: Option<String>,
    access_list: Option<Option<AccessList>>,
}

impl<N: Network, P, S> CastTxBuilder<N, P, S> {
    /// Returns the resolved chain for this builder.
    pub const fn chain(&self) -> Chain {
        self.inner.chain
    }

    /// Returns the Etherscan API key and URL resolved for this builder's chain.
    pub(crate) fn etherscan_api(&self) -> (Option<&str>, Option<&str>) {
        (self.inner.etherscan_api_key.as_deref(), self.inner.etherscan_api_url.as_deref())
    }

    /// Returns the transaction request being built.
    pub(crate) const fn tx_mut(&mut self) -> &mut N::TransactionRequest {
        &mut self.inner.tx
    }

    /// Marks this transaction as destined for browser wallet submission.
    pub const fn with_browser_wallet(mut self) -> Self {
        self.inner.browser = true;
        self
    }

    /// Applies a percentage multiplier to provider gas estimates.
    pub const fn with_gas_estimate_multiplier(mut self, multiplier: Option<u64>) -> Self {
        self.inner.gas_estimate_multiplier = multiplier;
        self
    }

    /// Resolves the Tempo fee token the sender pays with while filling, as sending an unsponsored
    /// transaction does, so that callers do not resolve it again. The lookup runs alongside the
    /// nonce and fee requests when those are concurrent, and a fee token it resolves is only set
    /// after gas estimation. Ignored for sponsored transactions, whose fee payer selects the fee
    /// token.
    pub const fn with_fee_token_resolution(mut self) -> Self {
        self.inner.resolve_fee_token = true;
        self
    }

    /// Returns whether this builder contains any EIP-7702 authorizations.
    pub(crate) const fn has_auth(&self) -> bool {
        !self.inner.auth.is_empty()
    }

    /// Validates that the configured sender can resolve all EIP-7702 authorizations.
    pub(crate) fn validate_auth(&self, sender: &SenderKind<'_>) -> Result<()> {
        validate_authorizations(&self.inner.auth, sender)
    }

    /// Returns whether building this request will disclose an EIP-7702 authorization to an RPC
    /// endpoint.
    pub(crate) fn will_disclose_auth_during_build(&self) -> bool {
        // Generating an access list or estimating gas sends the authorization-bearing request
        // to the RPC.
        self.has_auth()
            && (matches!(self.inner.access_list, Some(None))
                || (self.inner.fill && self.inner.tx.gas_limit().is_none()))
    }

    fn with_state<S2>(self, state: S2) -> CastTxBuilder<N, P, S2> {
        CastTxBuilder { inner: self.inner, state }
    }
}

impl<N: Network, P: Provider<N>> CastTxBuilder<N, P, InitState>
where
    N::TransactionRequest: FoundryTransactionBuilder<N>,
{
    /// Creates a new instance of [CastTxBuilder] filling transaction with fields present in
    /// provided [TransactionOpts].
    pub async fn new(provider: P, tx_opts: TransactionOpts, config: &Config) -> Result<Self> {
        let chain = utils::get_chain(config.chain, &provider).await?;
        Self::for_chain(provider, tx_opts, config, chain).await
    }

    /// Creates a builder like [`Self::new`] for a `chain` the caller already resolved from
    /// `config` or the provider, without requesting the chain ID again.
    pub async fn for_chain(
        provider: P,
        tx_opts: TransactionOpts,
        config: &Config,
        chain: Chain,
    ) -> Result<Self> {
        let mut tx = N::TransactionRequest::default();

        let etherscan_config = config.get_etherscan_config_with_chain(Some(chain)).ok().flatten();
        let etherscan_api_key = etherscan_config.as_ref().map(|c| c.key.clone());
        let etherscan_api_url = etherscan_config.map(|c| c.api_url);
        // mark it as legacy if requested or the chain is legacy and no 7702 is provided.
        let legacy = tx_opts.legacy || (chain.is_legacy() && tx_opts.auth.is_empty());

        tx_opts.apply::<N>(&mut tx, legacy);
        // The curl transport answers every request with a placeholder, so there is nothing to
        // check against.
        if !config.eth_rpc_curl {
            ensure_expiring_nonce_discriminator_active(&provider, &tx).await?;
        }

        Ok(Self {
            inner: TxBuilderInner {
                provider,
                tx,
                legacy,
                blob: tx_opts.blob,
                eip4844: tx_opts.eip4844,
                fill: true,
                browser: false,
                eip1559_fee_estimate: config.eip1559_fee_estimate,
                gas_estimate_multiplier: None,
                sponsored: tx_opts.tempo.is_sponsored(),
                sponsor: tx_opts.tempo.sponsor.filter(|_| !config.eth_rpc_curl),
                resolve_fee_token: false,
                chain,
                etherscan_api_key,
                etherscan_api_url,
                auth: tx_opts.auth,
                access_list: tx_opts.access_list,
            },
            state: InitState,
        })
    }

    /// Sets [TxKind] for this builder and changes state to [ToState].
    pub async fn with_to(self, to: Option<NameOrAddress>) -> Result<CastTxBuilder<N, P, ToState>> {
        let to = match to {
            Some(to) => Some(to.resolve(&self.inner.provider).await?),
            None => None,
        };
        Ok(self.with_state(ToState { to }))
    }
}

impl<N: Network, P: Provider<N>> CastTxBuilder<N, P, ToState>
where
    N::TransactionRequest: FoundryTransactionBuilder<N>,
{
    /// Accepts user-provided code, sig and args params and constructs calldata for the transaction.
    /// If code is present, input will be set to code + encoded constructor arguments. If no code is
    /// present, input is set to just provided arguments.
    pub async fn with_code_sig_and_args(
        self,
        code: Option<String>,
        sig: Option<String>,
        args: Vec<String>,
    ) -> Result<CastTxBuilder<N, P, InputState>> {
        let to = self.state.to;
        let (mut args, func) = if let Some(sig) = sig {
            let (key, url) = self.etherscan_api();
            parse_function_args(&sig, args, to, self.chain(), &self.inner.provider, key, url)
                .await?
        } else {
            (Vec::new(), None)
        };

        let input = if let Some(code) = &code {
            let mut code = hex::decode(code)?;
            code.append(&mut args);
            code
        } else {
            args
        };

        // We only allow user to omit the recipient address if transaction is an EIP-7702 tx
        // without a value. The sender is used as the destination in that case, see `build`.
        if to.is_none()
            && code.is_none()
            && (!self.has_auth() || self.inner.tx.value().is_some_and(|v| !v.is_zero()))
        {
            eyre::bail!("Must specify a recipient address or contract code to deploy");
        }
        if to.is_none() && code.is_some() && self.has_auth() {
            eyre::bail!(
                "EIP-7702 transactions can't be CREATE transactions and require a destination address"
            );
        }

        Ok(self.with_state(InputState { kind: to.into(), input, func }))
    }
}

impl<N: Network, P: Provider<N>> CastTxBuilder<N, P, InputState>
where
    N::TransactionRequest: FoundryTransactionBuilder<N>,
{
    /// Builds the TransactionRequest. Fills gas, fees and nonce unless [`raw`](Self::raw) was
    /// called.
    pub async fn build(
        self,
        sender: impl Into<SenderKind<'_>>,
    ) -> Result<(N::TransactionRequest, Option<Function>)> {
        self.inner.build(self.state, &sender.into(), None).await
    }

    /// Builds a transaction that will be signed by a Tempo access key.
    ///
    /// The access-key id is set before gas estimation. If the access key needs on-chain
    /// provisioning, its authorization is embedded before access-list/gas estimation and before
    /// any sponsor digest can be computed.
    pub async fn build_with_tempo_wallet(
        self,
        wallet: &TempoAccountsWallet,
    ) -> Result<(N::TransactionRequest, Option<Function>, TempoAccountsWallet)> {
        let mut prepared = wallet.clone();
        let (tx, func) =
            self.inner.build(self.state, &wallet.account().into(), Some(&mut prepared)).await?;
        Ok((tx, func, prepared))
    }

    /// Populates the blob sidecar for the transaction if any blob data was provided.
    pub fn with_blob_data(mut self, blob_data: Option<Vec<u8>>) -> Result<Self> {
        let Some(blob_data) = blob_data else { return Ok(self) };

        let mut coder = SidecarBuilder::<SimpleCoder>::default();
        coder.ingest(&blob_data);
        if self.inner.eip4844 {
            self.inner.tx.set_blob_sidecar_4844(coder.build_4844()?);
        } else {
            self.inner.tx.set_blob_sidecar_7594(coder.build_7594()?);
        }
        Ok(self)
    }

    /// Skips gas, fee and nonce filling. Use for read-only calls
    /// (eth_call, eth_estimateGas, eth_createAccessList).
    pub const fn raw(mut self) -> Self {
        self.inner.fill = false;
        self
    }
}

impl<N: Network, P: Provider<N>> TxBuilderInner<N, P>
where
    N::TransactionRequest: FoundryTransactionBuilder<N>,
{
    async fn build(
        mut self,
        state: InputState,
        sender: &SenderKind<'_>,
        tempo_wallet: Option<&mut TempoAccountsWallet>,
    ) -> Result<(N::TransactionRequest, Option<Function>)> {
        let fill = self.fill;
        let from = sender.address();

        // An EIP-7702 transaction can't be a CREATE. If the recipient was omitted, the sender
        // itself is the destination, which is the common case for self-delegation.
        let kind = match state.kind {
            TxKind::Create if !self.auth.is_empty() => TxKind::Call(from),
            kind => kind,
        };
        self.tx.set_kind(kind);
        // We set both fields to the same value because some nodes only accept the legacy
        // `data` field: https://github.com/foundry-rs/foundry/issues/7764#issuecomment-2210453249
        self.tx.set_input_kind(state.input, TransactionInputKind::Both);
        if !from.is_zero() {
            self.tx.set_from(from);
        }
        self.tx.set_chain_id(self.chain.id());
        // For batch transactions with calls, clear `to` and `value` so the node correctly
        // identifies this as an AA batch transaction. The `calls` field determines the actual
        // targets. If `to` is set, `build_aa()` would add a spurious extra call.
        self.tx.clear_batch_to();

        // Read-only calls do not need a nonce unless it is required to sign an authorization.
        // Avoid an otherwise unused `eth_getTransactionCount` request for raw transactions.
        let resolve_in_parallel = fill && self.auth.is_empty() && tempo_wallet.is_none();
        let resolve_fee_token = fill && self.resolve_fee_token && !self.sponsored;
        let (tx_nonce, fee_token) = if resolve_in_parallel {
            let fees_are_complete = if self.legacy {
                self.tx.gas_price().is_some()
            } else {
                matches!(
                    (self.tx.max_fee_per_gas(), self.tx.max_priority_fee_per_gas()),
                    (Some(max_fee), Some(priority_fee)) if priority_fee <= max_fee
                )
            } && (!self.blob || self.tx.max_fee_per_blob_gas().is_some());
            // Without a given nonce, the concurrent estimate leaves it to the node, which fills the
            // sender's protocol nonce, while a Tempo nonce lane's intrinsic gas depends on the
            // lane's own nonce.
            let gas_request = (fees_are_complete
                && self.access_list.is_none()
                && self.tx.gas_limit().is_none()
                && (self.tx.nonce().is_some()
                    || self.tx.nonce_key().is_none_or(|key| key.is_zero())))
            .then(|| self.gas_estimation_request());
            // The fee token only depends on fields that are final before filling, since this path
            // requires no EIP-7702 authorizations and no Tempo wallet key authorization, except
            // that a token inferred from the calls must cover the gas limit and fees; without
            // those it is resolved once they are filled.
            let fee_token_request = (resolve_fee_token
                && ((fees_are_complete && self.tx.gas_limit().is_some())
                    || inferred_fee_token::<N>(&self.tx).is_none()))
            .then(|| self.tx.clone());
            let (blob, legacy, browser, eip1559_fee_estimate, gas_estimate_multiplier) = (
                self.blob,
                self.legacy,
                self.browser,
                self.eip1559_fee_estimate,
                self.gas_estimate_multiplier,
            );
            let (sponsored, sponsor) = (self.sponsored, self.sponsor);
            let Self { provider, tx, .. } = &mut self;
            let provider = &*provider;
            let (tx_nonce, (), gas_limit, fee_token) = tokio::try_join!(
                Self::resolve_nonce(provider, from, tx.nonce(), tx.nonce_key()),
                Self::fill_fees(provider, tx, blob, legacy, browser, eip1559_fee_estimate),
                async {
                    match gas_request {
                        Some(request) => Self::estimate_gas(
                            provider,
                            request,
                            gas_estimate_multiplier,
                            sponsored,
                            sponsor,
                        )
                        .await
                        .map(Some),
                        None => Ok(None),
                    }
                },
                async {
                    let Some(mut request) = fee_token_request else { return Ok(None) };
                    let provider = provider as &dyn Provider<N>;
                    resolve_and_set_fee_token(Some(provider), &mut request, None).await.map(Some)
                },
            )?;
            if let Some(gas_limit) = gas_limit {
                self.tx.set_gas_limit(gas_limit);
            }
            (Some(tx_nonce), fee_token)
        } else if fill || !self.auth.is_empty() {
            let tx_nonce =
                Self::resolve_nonce(&self.provider, from, self.tx.nonce(), self.tx.nonce_key())
                    .await?;
            (Some(tx_nonce), None)
        } else {
            (None, None)
        };
        if let Some(tx_nonce) = tx_nonce {
            if fill {
                self.tx.set_nonce(tx_nonce);
            }
            self.resolve_auth(sender, tx_nonce).await?;
        }
        if let Some(wallet) = tempo_wallet {
            *wallet = self.tx.prepare_with_tempo_wallet(&self.provider, wallet).await?;
        }
        if fill && !resolve_in_parallel {
            Self::fill_fees(
                &self.provider,
                &mut self.tx,
                self.blob,
                self.legacy,
                self.browser,
                self.eip1559_fee_estimate,
            )
            .await?;
        }
        // Fetch the access list from the provider if `--access-list` was passed without a value.
        let access_list = match self.access_list.take() {
            None => None,
            Some(None) => Some(self.provider.create_access_list(&self.tx).await?.access_list),
            Some(Some(access_list)) => Some(access_list),
        };
        if let Some(access_list) = access_list {
            self.tx.set_access_list(access_list);
        }
        if fill && self.tx.gas_limit().is_none() {
            let estimated = Self::estimate_gas(
                &self.provider,
                self.gas_estimation_request(),
                self.gas_estimate_multiplier,
                self.sponsored,
                self.sponsor,
            )
            .await?;
            self.tx.set_gas_limit(estimated);
        }
        // A resolved fee token can make the request a Tempo AA transaction, so it is only set once
        // the gas was estimated, as when sending resolves it.
        if let Some(Some(fee_token)) = fee_token {
            self.tx.set_fee_token(fee_token);
        } else if resolve_fee_token && fee_token.is_none() {
            let provider = &self.provider as &dyn Provider<N>;
            resolve_and_set_fee_token(Some(provider), &mut self.tx, None).await?;
        }

        Ok((self.tx, state.func))
    }

    /// Resolves the transaction nonce. Returns the existing nonce or fetches one from the provider.
    ///
    /// A Tempo nonce key other than the protocol key `0` selects a 2D nonce lane with its own
    /// counter in the Nonce Manager precompile. From T1 on, the expiring nonce key has no counter:
    /// its nonce is a discriminator that defaults to `0`. Before T1 it is an ordinary lane.
    async fn resolve_nonce(
        provider: &P,
        from: Address,
        nonce: Option<u64>,
        nonce_key: Option<U256>,
    ) -> Result<u64> {
        if let Some(nonce) = nonce {
            return Ok(nonce);
        }
        match nonce_key {
            Some(TEMPO_EXPIRING_NONCE_KEY)
                if !matches!(
                    is_tempo_hardfork_active(provider, TempoHardfork::T1).await,
                    Ok(false)
                ) =>
            {
                Ok(0)
            }
            Some(nonce_key) if !nonce_key.is_zero() => lane_nonce(provider, from, nonce_key).await,
            _ => Ok(provider.get_transaction_count(from).await?),
        }
    }

    /// Parses the passed --auth values and sets the authorization list on the transaction.
    ///
    /// If a signer is available in `sender`, address-based auths will be signed.
    /// If no signer is available, all auths must be pre-signed.
    async fn resolve_auth(&mut self, sender: &SenderKind<'_>, tx_nonce: u64) -> Result<()> {
        if self.auth.is_empty() {
            return Ok(());
        }
        validate_authorizations(&self.auth, sender)?;

        let mut signed_auths = Vec::with_capacity(self.auth.len());
        for auth in std::mem::take(&mut self.auth) {
            signed_auths.push(match auth {
                CliAuthorizationList::Address(address) => {
                    let signer =
                        sender.as_signer().expect("address-based authorization requires a signer");
                    let authority = signer.address();
                    // Authorizations apply after the transaction's nonce. Only a protocol-nonce
                    // transaction bumps the sender's account nonce first; a Tempo nonce lane or
                    // expiring nonce leaves it unchanged.
                    let nonce = if authority == sender.address()
                        && self.tx.nonce_key().is_none_or(|key| key.is_zero())
                    {
                        tx_nonce + 1
                    } else {
                        self.provider.get_transaction_count(authority).await?
                    };
                    let auth =
                        Authorization { chain_id: U256::from(self.chain.id()), nonce, address };
                    let signature = signer.sign_hash(&auth.signature_hash()).await?;
                    auth.into_signed(signature)
                }
                CliAuthorizationList::Signed(auth) => auth,
            });
        }
        self.tx.set_authorization_list(signed_auths);
        Ok(())
    }

    /// Fills gas price, EIP-1559 fees, and blob fees from the provider.
    ///
    /// Only fills values that haven't been explicitly set by the user.
    async fn fill_fees(
        provider: &P,
        tx: &mut N::TransactionRequest,
        blob: bool,
        legacy: bool,
        browser: bool,
        eip1559_fee_estimate: Eip1559FeeEstimatePreset,
    ) -> Result<()> {
        if blob && tx.max_fee_per_blob_gas().is_none() {
            tx.set_max_fee_per_blob_gas(provider.get_blob_base_fee().await?)
        }
        fill_transaction_gas_fees(provider, tx, legacy, browser, eip1559_fee_estimate).await
    }

    /// Estimate tx gas from provider call. Tries to decode custom error if execution reverted.
    ///
    /// A transaction a fee payer sponsors is estimated with the fee token `sponsor` pays with, when
    /// known, see [`estimate_sponsored_gas`].
    async fn estimate_gas(
        provider: &P,
        request: N::TransactionRequest,
        multiplier: Option<u64>,
        sponsored: bool,
        sponsor: Option<Address>,
    ) -> Result<u64> {
        let chain_id = request.chain_id();
        let estimated = if sponsored {
            // The sponsored estimate reads the hardfork, which the cap reuses.
            match estimate_sponsored_gas(provider, request.clone(), sponsor, None).await {
                Ok((estimated, resolved)) => Ok((
                    estimated,
                    gas_cap_hardfork(provider, chain_id, multiplier, resolved).await,
                )),
                Err(err) => Err(err),
            }
        } else {
            let estimate = async { provider.estimate_gas(request.clone()).await };
            let cap_hardfork =
                async { Ok(gas_cap_hardfork(provider, chain_id, multiplier, None).await) };
            // The hardfork only caps a successful estimate, so a failed one returns without it.
            tokio::try_join!(estimate, cap_hardfork)
        };
        let err = match estimated {
            Ok((estimated, hardfork)) => {
                return apply_gas_estimate_multiplier(estimated, multiplier, chain_id, hardfork);
            }
            Err(err) => err,
        };
        if !sponsored
            && let Some(explanation) = explain_fee_allowance_error(provider, &request, &err).await
        {
            return Err(
                eyre::Report::new(err).wrap_err(format!("Failed to estimate gas: {explanation}"))
            );
        }
        // If execution reverted with code 3 during provider gas estimation then try to decode
        // custom errors and append it to the error message.
        if let TransportError::ErrorResp(payload) = &err
            && payload.code == 3
            && let Some(data) = &payload.data
            && let Ok(data) = serde_json::from_str::<Bytes>(data.get())
            && let Ok(Some(decoded_error)) = decode_custom_error(&data, false).await
        {
            let message = format!("Failed to estimate gas: {err}: {decoded_error}");
            return Err(err).wrap_err(message);
        }
        let message = format!("Failed to estimate gas: {err}");
        Err(err).wrap_err(message)
    }

    /// Returns the request to estimate gas with, which models a browser wallet's signature.
    fn gas_estimation_request(&self) -> N::TransactionRequest {
        if self.browser { self.tx.browser_wallet_gas_estimation_request() } else { self.tx.clone() }
    }
}

/// Estimates the gas limit of `request` the way [`CastTxBuilder`] fills it, for a transaction a
/// Tempo fee payer signs afterwards when `sponsored`.
pub(crate) async fn estimate_gas_limit<N: Network, P: Provider<N>>(
    provider: &P,
    request: N::TransactionRequest,
    multiplier: Option<u64>,
    sponsored: bool,
) -> Result<u64>
where
    N::TransactionRequest: FoundryTransactionBuilder<N>,
{
    TxBuilderInner::<N, P>::estimate_gas(provider, request, multiplier, sponsored, None).await
}

/// Fills gas price or EIP-1559 fee fields from the provider and validates the final pair.
pub(crate) async fn fill_transaction_gas_fees<N: Network, P: Provider<N>>(
    provider: &P,
    tx: &mut N::TransactionRequest,
    legacy: bool,
    browser: bool,
    eip1559_fee_estimate: Eip1559FeeEstimatePreset,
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
        let mut estimate = estimate_eip1559_fees(provider, eip1559_fee_estimate).await?;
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

/// Custom errors decoded by this process, by revert data, so a later decoding finds them even when
/// the signature cache could not be written.
static DECODED_ERRORS: Mutex<Vec<(Vec<u8>, String)>> = Mutex::new(Vec::new());

/// Tries to decode a custom error name and inputs from revert data.
///
/// When `offline`, only the local signature cache and errors decoded earlier are searched.
pub(crate) async fn decode_custom_error(data: &[u8], offline: bool) -> Result<Option<String>> {
    let decoded =
        DECODED_ERRORS.lock().unwrap().iter().find(|(d, _)| d == data).map(|(_, e)| e.clone());
    if decoded.is_some() {
        return Ok(decoded);
    }
    let Some(selector) = data.get(..4) else { return Ok(None) };
    let Some(known_error) =
        SignaturesIdentifier::new(offline)?.identify_error(selector.try_into().unwrap()).await
    else {
        return Ok(None);
    };
    let mut decoded_error = known_error.name.clone();
    if !known_error.inputs.is_empty()
        && let Ok(error) = known_error.decode_error(data)
    {
        write!(decoded_error, "({})", format_tokens(&error.body).format(", "))?;
    }
    DECODED_ERRORS.lock().unwrap().push((data.to_vec(), decoded_error.clone()));
    Ok(Some(decoded_error))
}

/// Decodes revert data as a known error, else as a custom error found by signature lookup.
pub(crate) async fn decode_revert(data: &[u8], offline: bool) -> Option<String> {
    match RevertDecoder::new().maybe_decode_known(data) {
        Some(decoded) => Some(decoded),
        None => decode_custom_error(data, offline).await.ok().flatten(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_chains::NamedChain;
    use alloy_json_rpc::{RequestPacket, ResponsePacket};
    use alloy_network::{AnyNetwork, Ethereum, NetworkTransactionBuilder};
    use alloy_provider::{ProviderBuilder, mock::Asserter};
    use alloy_rpc_client::RpcClient;
    use alloy_sol_types::SolValue;
    use alloy_transport::{TransportFut, mock::MockTransport};
    use clap::Parser;
    use std::{
        collections::HashMap,
        sync::Arc,
        task::{Context, Poll},
    };
    use tempo_alloy::TempoNetwork;
    use tokio::{sync::Barrier, time::timeout};
    use tower::Service;

    /// Answers each request with the next response queued for its method, holding requests to
    /// `barrier_methods` until all of them are in flight together.
    #[derive(Clone)]
    struct BarrierTransport {
        responses: Arc<HashMap<&'static str, MockTransport>>,
        barrier_methods: &'static [&'static str],
        barrier: Arc<Barrier>,
        /// The method and params of every request, in the order they were made.
        requests: Arc<Mutex<Vec<(String, serde_json::Value)>>>,
    }

    impl BarrierTransport {
        fn new(
            responses: &[(&'static str, serde_json::Value)],
            barrier_methods: &'static [&'static str],
        ) -> Self {
            let mut queues = HashMap::new();
            for (method, response) in responses {
                queues.entry(*method).or_insert_with(Asserter::new).push_success(response);
            }
            Self {
                responses: Arc::new(
                    queues
                        .into_iter()
                        .map(|(method, queue)| (method, MockTransport::new(queue)))
                        .collect(),
                ),
                barrier_methods,
                barrier: Arc::new(Barrier::new(barrier_methods.len())),
                requests: Default::default(),
            }
        }
    }

    impl Service<RequestPacket> for BarrierTransport {
        type Response = ResponsePacket;
        type Error = TransportError;
        type Future = TransportFut<'static>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, req: RequestPacket) -> Self::Future {
            let RequestPacket::Single(request) = &req else { panic!("unexpected batch request") };
            let method = request.method();
            let params = request.params().map_or(serde_json::Value::Null, |params| {
                serde_json::from_str(params.get()).unwrap()
            });
            self.requests.lock().unwrap().push((method.to_string(), params));
            let barrier = self.barrier_methods.contains(&method).then(|| self.barrier.clone());
            let mut inner = self
                .responses
                .get(method)
                .unwrap_or_else(|| panic!("unexpected {method} request"))
                .clone();
            Box::pin(async move {
                if let Some(barrier) = barrier {
                    barrier.wait().await;
                }
                inner.call(req).await
            })
        }
    }

    /// A successful receipt of a transfer mined in block 5.
    fn mined_receipt(tx_hash: TxHash) -> serde_json::Value {
        serde_json::json!({
            "type": "0x2",
            "status": "0x1",
            "cumulativeGasUsed": "0x5208",
            "logs": [],
            "logsBloom": format!("0x{}", "00".repeat(256)),
            "transactionHash": tx_hash,
            "transactionIndex": "0x0",
            "blockHash": B256::repeat_byte(0x05),
            "blockNumber": "0x5",
            "gasUsed": "0x5208",
            "effectiveGasPrice": "0x1",
            "from": Address::repeat_byte(0x22),
            "to": TO,
            "contractAddress": null
        })
    }

    #[tokio::test]
    async fn receipt_of_mined_tx_waits_for_confirmations() {
        for (inclusion, heads) in [(5u64, vec![5, 6, 7]), (4, vec![6]), (7, vec![7, 8, 9])] {
            let tx_hash = B256::repeat_byte(0xaa);
            let asserter = Asserter::new();
            asserter.push_success(&mined_receipt(tx_hash));
            // Confirm the current inclusion, even if a reorg moved it earlier or later.
            let mut receipt = mined_receipt(tx_hash);
            receipt["blockNumber"] = serde_json::json!(U64::from(inclusion));
            receipt["blockHash"] = serde_json::json!(B256::repeat_byte(inclusion as u8));
            for head in heads {
                asserter.push_success(&U64::from(head));
                asserter.push_success(&receipt);
            }
            let provider = ProviderBuilder::<_, _, AnyNetwork>::default().connect_client(
                RpcClient::mocked(asserter.clone()).with_poll_interval(Duration::from_millis(1)),
            );
            let sender = CastTxSender::new(&provider);

            let block = sender
                .receipt(format!("{tx_hash:#x}"), Some("blockNumber".into()), 3, Some(5), false)
                .await
                .unwrap();

            assert_eq!(block, inclusion.to_string());
            assert!(asserter.read_q().is_empty(), "returned before the third confirmation");
        }
    }

    #[tokio::test]
    async fn receipt_of_mined_tx_times_out_without_confirmations() {
        let tx_hash = B256::repeat_byte(0xaa);
        let asserter = Asserter::new();
        asserter.push_success(&mined_receipt(tx_hash));
        for _ in 0..10_000 {
            asserter.push_success(&U64::from(5));
            asserter.push_success(&mined_receipt(tx_hash));
        }
        let provider = ProviderBuilder::<_, _, AnyNetwork>::default().connect_client(
            RpcClient::mocked(asserter).with_poll_interval(Duration::from_millis(1)),
        );
        let sender = CastTxSender::new(&provider);

        let err =
            sender.receipt(format!("{tx_hash:#x}"), None, 3, Some(1), false).await.unwrap_err();

        assert_eq!(err.to_string(), "transaction was not confirmed within the timeout");
    }

    #[tokio::test]
    async fn receipt_of_remined_tx_times_out_without_confirmations() {
        for disappears in [false, true] {
            let tx_hash = B256::repeat_byte(0xaa);
            let asserter = Asserter::new();
            asserter.push_success(&mined_receipt(tx_hash));
            asserter.push_success(&U64::from(7));
            if disappears {
                asserter.push_success(&serde_json::Value::Null);
                asserter.push_success(&U64::from(7));
            }
            // The old inclusion has three confirmations, but the new one has only one.
            let mut remined = mined_receipt(tx_hash);
            remined["blockNumber"] = serde_json::json!("0x7");
            remined["blockHash"] = serde_json::json!(B256::repeat_byte(0x07));
            asserter.push_success(&remined);
            for _ in 0..10_000 {
                asserter.push_success(&U64::from(7));
                asserter.push_success(&remined);
            }
            let provider = ProviderBuilder::<_, _, AnyNetwork>::default().connect_client(
                RpcClient::mocked(asserter).with_poll_interval(Duration::from_millis(1)),
            );
            let sender = CastTxSender::new(&provider);

            let err =
                sender.receipt(format!("{tx_hash:#x}"), None, 3, Some(1), false).await.unwrap_err();

            assert_eq!(err.to_string(), "transaction was not confirmed within the timeout");
        }
    }

    const TO: Address = Address::repeat_byte(0x11);

    /// Builds a transaction to [`TO`] from the given `cast send` style arguments.
    async fn builder<P: Provider<Ethereum>>(
        provider: P,
        args: &[&str],
    ) -> CastTxBuilder<Ethereum, P, InputState> {
        let config = Config { chain: Some(Chain::mainnet()), ..Default::default() };
        let opts = TransactionOpts::parse_from([&["test"], args].concat());
        CastTxBuilder::new(provider, opts, &config)
            .await
            .unwrap()
            .with_to(Some(TO.into()))
            .await
            .unwrap()
            .with_code_sig_and_args(None, None, Vec::new())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn filled_build_applies_multiplier_to_concurrent_gas_estimate() {
        let transport = BarrierTransport::new(
            &[
                ("eth_getTransactionCount", serde_json::json!(U64::from(100))),
                ("eth_estimateGas", serde_json::json!(U64::from(100))),
            ],
            &["eth_getTransactionCount", "eth_estimateGas"],
        );
        let requests = transport.requests.clone();
        let provider = ProviderBuilder::new_with_network::<Ethereum>()
            .connect_client(RpcClient::new(transport, true));

        let builder = builder(&provider, &["--legacy", "--gas-price", "1"])
            .await
            .with_gas_estimate_multiplier(Some(150));
        let (tx, _) = timeout(Duration::from_secs(1), builder.build(Address::repeat_byte(0x22)))
            .await
            .expect("nonce and gas requests were not in flight together")
            .unwrap();

        assert_eq!(tx.nonce, Some(100));
        assert_eq!(tx.gas_price, Some(1));
        assert_eq!(tx.gas, Some(150));
        let mut methods =
            requests.lock().unwrap().iter().map(|(method, _)| method.clone()).collect::<Vec<_>>();
        methods.sort();
        assert_eq!(methods, ["eth_estimateGas", "eth_getTransactionCount"]);
    }

    /// Builds a transaction to [`TO`] on Tempo mainnet from the given `cast send` style arguments.
    async fn tempo_builder<P: Provider<TempoNetwork>>(
        provider: P,
        args: &[&str],
    ) -> CastTxBuilder<TempoNetwork, P, InputState> {
        let config = Config { chain: Some(Chain::from_id(4217)), ..Default::default() };
        let opts = TransactionOpts::parse_from([&["test"], args].concat());
        CastTxBuilder::new(provider, opts, &config)
            .await
            .unwrap()
            .with_to(Some(TO.into()))
            .await
            .unwrap()
            .with_code_sig_and_args(None, None, Vec::new())
            .await
            .unwrap()
    }

    /// On a Tempo chain the nonce, the fees and the sender's fee token are requested together, and
    /// the fee token is only set after gas was estimated without it, as when sending resolves it.
    #[tokio::test]
    async fn tempo_build_resolves_fee_token_with_nonce_and_fees() {
        let token = Address::repeat_byte(0x42);
        let fee_history = serde_json::json!({
            "oldestBlock": "0x1",
            "baseFeePerGas": ["0x4a817c800", "0x4a817c800"],
            "gasUsedRatio": [0.5],
            "reward": [["0x1"]],
        });
        let transport = BarrierTransport::new(
            &[
                ("eth_getTransactionCount", serde_json::json!("0x5")),
                ("eth_feeHistory", fee_history),
                ("eth_call", serde_json::json!(Bytes::from(token.abi_encode()))),
                ("eth_estimateGas", serde_json::json!("0x5208")),
            ],
            &["eth_getTransactionCount", "eth_feeHistory", "eth_call"],
        );
        let requests = transport.requests.clone();
        let provider = ProviderBuilder::new_with_network::<TempoNetwork>()
            .connect_client(RpcClient::new(transport, true));

        let builder = tempo_builder(&provider, &[]).await.with_fee_token_resolution();
        let (tx, _) = timeout(Duration::from_secs(1), builder.build(Address::repeat_byte(0x22)))
            .await
            .expect("nonce, fee and fee token requests were not in flight together")
            .unwrap();

        assert_eq!(tx.nonce(), Some(5));
        assert_eq!(tx.gas_limit(), Some(21_000));
        assert_eq!(tx.fee_token, Some(token));
        let requests = requests.lock().unwrap();
        let (_, estimate) =
            requests.iter().find(|(method, _)| method == "eth_estimateGas").unwrap();
        assert!(estimate[0]["feeToken"].is_null());
    }

    /// A browser wallet send estimates gas with the WebAuthn signature it will carry, also when its
    /// fees are given and the estimate runs alongside the nonce lookup.
    #[tokio::test]
    async fn tempo_browser_concurrent_estimate_models_webauthn() {
        let transport = BarrierTransport::new(
            &[
                ("eth_getTransactionCount", serde_json::json!("0x5")),
                ("eth_estimateGas", serde_json::json!("0x5208")),
            ],
            &["eth_getTransactionCount", "eth_estimateGas"],
        );
        let requests = transport.requests.clone();
        let provider = ProviderBuilder::new_with_network::<TempoNetwork>()
            .connect_client(RpcClient::new(transport, true));

        let args = ["--gas-price", "1", "--priority-gas-price", "1"];
        let builder = tempo_builder(&provider, &args).await.with_browser_wallet();
        timeout(Duration::from_secs(1), builder.build(Address::repeat_byte(0x22)))
            .await
            .expect("nonce and gas requests were not in flight together")
            .unwrap();

        let requests = requests.lock().unwrap();
        let (_, estimate) =
            requests.iter().find(|(method, _)| method == "eth_estimateGas").unwrap();
        assert_eq!(estimate[0]["keyType"], "webAuthn");
    }

    /// A Tempo nonce lane transaction estimates its gas with the lane's nonce, even when its fees
    /// are given and the estimate could otherwise run alongside the nonce lookup.
    #[tokio::test]
    async fn tempo_nonce_lane_estimate_uses_lane_nonce() {
        let transport = BarrierTransport::new(
            &[
                ("eth_call", serde_json::json!(Bytes::from(7u64.abi_encode()))),
                ("eth_estimateGas", serde_json::json!("0x5208")),
            ],
            &[],
        );
        let requests = transport.requests.clone();
        let provider = ProviderBuilder::new_with_network::<TempoNetwork>()
            .connect_client(RpcClient::new(transport, true));

        let args = ["--tempo.nonce-key", "42", "--gas-price", "1", "--priority-gas-price", "1"];
        let (tx, _) =
            tempo_builder(&provider, &args).await.build(Address::repeat_byte(0x22)).await.unwrap();

        assert_eq!(tx.nonce(), Some(7));
        let requests = requests.lock().unwrap();
        let methods = requests.iter().map(|(method, _)| method.as_str()).collect::<Vec<_>>();
        assert_eq!(methods, ["eth_call", "eth_estimateGas"]);
        assert_eq!(requests[1].1[0]["nonce"], "0x7");
    }

    /// A nonce lane transaction with a given nonce estimates its gas with that nonce, alongside the
    /// fee token lookup.
    #[tokio::test]
    async fn tempo_nonce_lane_with_nonce_estimates_concurrently() {
        let token = Address::repeat_byte(0x42);
        let transport = BarrierTransport::new(
            &[
                ("eth_call", serde_json::json!(Bytes::from(token.abi_encode()))),
                ("eth_estimateGas", serde_json::json!("0x5208")),
            ],
            &["eth_call", "eth_estimateGas"],
        );
        let requests = transport.requests.clone();
        let provider = ProviderBuilder::new_with_network::<TempoNetwork>()
            .connect_client(RpcClient::new(transport, true));

        let args = [
            "--tempo.nonce-key",
            "42",
            "--nonce",
            "3",
            "--gas-price",
            "1",
            "--priority-gas-price",
            "1",
        ];
        let builder = tempo_builder(&provider, &args).await.with_fee_token_resolution();
        let (tx, _) = timeout(Duration::from_secs(1), builder.build(Address::repeat_byte(0x22)))
            .await
            .expect("fee token and gas requests were not in flight together")
            .unwrap();

        assert_eq!(tx.nonce(), Some(3));
        assert_eq!(tx.fee_token, Some(token));
        let requests = requests.lock().unwrap();
        let (_, estimate) =
            requests.iter().find(|(method, _)| method == "eth_estimateGas").unwrap();
        assert_eq!(estimate[0]["nonce"], "0x3");
        assert!(estimate[0]["feeToken"].is_null());
    }

    #[tokio::test]
    async fn browser_submission_resolves_type_after_tempo_fee_token() {
        let asserter = Asserter::new();
        let token = Address::repeat_byte(0x42);
        asserter.push_success(&token.abi_encode());
        let provider =
            ProviderBuilder::new_with_network::<TempoNetwork>().connect_mocked_client(asserter);
        let chain = Chain::from_id(4217);
        let config = Config { chain: Some(chain), ..Default::default() };
        let opts = TransactionOpts::parse_from([
            "test",
            "--gas-limit",
            "21000",
            "--nonce",
            "0",
            "--gas-price",
            "1",
            "--priority-gas-price",
            "1",
        ]);
        let (mut tx, _) = CastTxBuilder::new(&provider, opts, &config)
            .await
            .unwrap()
            .with_browser_wallet()
            .with_to(Some(TO.into()))
            .await
            .unwrap()
            .with_code_sig_and_args(None, None, Vec::new())
            .await
            .unwrap()
            .build(Address::repeat_byte(0x22))
            .await
            .unwrap();
        assert_eq!(tx.inner.transaction_type, None);
        assert_eq!(tx.fee_token, None);

        // Fee resolution happens after building and can change the submission type to Tempo AA.
        resolve_and_set_fee_token(Some(&provider), &mut tx, None).await.unwrap();
        tx.prep_for_submission();
        assert_eq!(tx.inner.transaction_type, Some(0x76));
        assert_eq!(tx.fee_token, Some(token));
    }

    // A sponsored estimate on a chain without a known schedule reads the hardfork once, for both
    // the fee payer marker and the gas cap, so a failure of a second lookup cannot drop the cap.
    #[tokio::test]
    async fn sponsored_estimate_caps_gas_with_the_marker_hardfork() {
        let asserter = Asserter::new();
        asserter.push_success(&serde_json::json!({ "active": "T14", "schedule": [] }));
        asserter.push_success(&U64::from(24_461_632));
        let provider = ProviderBuilder::new_with_network::<TempoNetwork>()
            .connect_mocked_client(asserter.clone());
        let mut request = <TempoNetwork as Network>::TransactionRequest::default();
        request.set_chain_id(31337);

        let gas = TxBuilderInner::<TempoNetwork, _>::estimate_gas(
            &provider,
            request,
            Some(130),
            true,
            None,
        )
        .await
        .unwrap();

        assert_eq!(gas, 30_000_000);
        assert!(asserter.read_q().is_empty());
    }

    // The gas cap only applies to a successful estimate, so an estimation error must not wait for
    // the hardfork lookup that runs alongside it.
    #[tokio::test]
    async fn failed_estimate_does_not_wait_for_gas_cap_hardfork() {
        #[derive(Clone)]
        struct StalledForkSchedule(MockTransport);

        impl Service<RequestPacket> for StalledForkSchedule {
            type Response = ResponsePacket;
            type Error = TransportError;
            type Future = TransportFut<'static>;

            fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
                self.0.poll_ready(cx)
            }

            fn call(&mut self, req: RequestPacket) -> Self::Future {
                match &req {
                    RequestPacket::Single(req) if req.method() == "tempo_forkSchedule" => {
                        Box::pin(std::future::pending())
                    }
                    _ => self.0.call(req),
                }
            }
        }

        let asserter = Asserter::new();
        asserter.push_failure_msg("execution reverted");
        let provider = ProviderBuilder::new_with_network::<TempoNetwork>().connect_client(
            RpcClient::new(StalledForkSchedule(MockTransport::new(asserter)), true),
        );
        let mut request = <TempoNetwork as Network>::TransactionRequest::default();
        request.set_chain_id(31337);

        let err = timeout(
            Duration::from_secs(1),
            TxBuilderInner::<TempoNetwork, _>::estimate_gas(
                &provider,
                request,
                Some(130),
                false,
                None,
            ),
        )
        .await
        .expect("the estimation error waited for the hardfork lookup")
        .unwrap_err();

        assert!(err.to_string().starts_with("Failed to estimate gas: "), "{err}");
    }

    #[tokio::test]
    async fn raw_build_skips_nonce_request() {
        // No responses are queued, so any RPC request would fail this test. In particular, this
        // guards against restoring the unused `eth_getTransactionCount` request.
        let provider =
            ProviderBuilder::new_with_network::<Ethereum>().connect_mocked_client(Asserter::new());
        builder(&provider, &[]).await.raw().build(Address::repeat_byte(0x22)).await.unwrap();
    }

    #[tokio::test]
    async fn detects_auth_rpc_disclosure() {
        let provider =
            ProviderBuilder::new_with_network::<Ethereum>().connect_mocked_client(Asserter::new());
        let auth = TO.to_string();

        let no_auth = builder(&provider, &["--gas-limit", "21000"]).await.raw();
        assert!(!no_auth.has_auth());
        assert!(!no_auth.will_disclose_auth_during_build());

        let rpc_call = builder(&provider, &["--auth", &auth, "--gas-limit", "21000"]).await.raw();
        assert!(rpc_call.has_auth());
        assert!(!rpc_call.will_disclose_auth_during_build());

        let generated_access_list = builder(&provider, &["--auth", &auth, "--access-list"]).await;
        assert!(generated_access_list.raw().will_disclose_auth_during_build());

        let explicit_access_list =
            builder(&provider, &["--auth", &auth, "--access-list", "[]"]).await;
        assert!(!explicit_access_list.raw().will_disclose_auth_during_build());

        let estimated_gas = builder(&provider, &["--auth", &auth]).await;
        assert!(estimated_gas.will_disclose_auth_during_build());
    }

    #[test]
    fn tx_params_parses_gas_price_units() {
        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            tx: TxParams,
        }

        let cli =
            Cli::try_parse_from(["test", "--gas-price", "10gwei", "--priority-gas-price", "2gwei"])
                .unwrap();
        assert_eq!(cli.tx.gas_price, Some(U256::from(10_000_000_000u64)));
        assert_eq!(cli.tx.priority_gas_price, Some(U256::from(2_000_000_000u64)));

        let cli = Cli::try_parse_from(["test", "--gas-price", "100", "--priority-gas-price", "2"])
            .unwrap();
        assert_eq!(cli.tx.gas_price, Some(U256::from(100)));
        assert_eq!(cli.tx.priority_gas_price, Some(U256::from(2)));
    }

    #[test]
    fn poll_interval_flag_overrides_chain_block_time() {
        let provider =
            foundry_common::provider::ProviderBuilder::<AnyNetwork>::new("https://rpc.example")
                .build()
                .unwrap();
        let tempo = NamedChain::Tempo as u64;

        apply_poll_interval(&provider, Some(5), tempo);
        assert_eq!(provider.client().poll_interval(), Duration::from_secs(5));

        apply_poll_interval(&provider, None, tempo);
        assert_eq!(provider.client().poll_interval(), Duration::from_millis(300));
    }
}
